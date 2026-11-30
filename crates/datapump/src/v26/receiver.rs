//! The V.26 receiver: line samples in, bits out, with no training sequence.
//!
//! The chain is V.22 bis's (`v22bis::Receiver`), at 1200 baud on 1800 Hz:
//! a fixed mixer, the matched root raised cosine, Gardner timing, gain
//! control, a decision-directed carrier loop, and a symbol-spaced equaliser
//! that starts blind on the constant-modulus rule and goes over to its
//! decisions once the eye is open. Every point the four codings put on the
//! line has the same magnitude, which is the case the constant-modulus rule
//! is best at.
//!
//! The data is in the change of phase from one symbol to the next, so the
//! carrier loop may settle on any of four quarter turns and nothing is lost.
//! Alternative B turns by an odd number of eighths each symbol, so each of
//! its symbols sits on the other of two square lattices from the one before.
//! The receiver turns each symbol back by one eighth more than the one before
//! it, which puts every symbol on one lattice; the change it then measures is
//! the coded change less one eighth.
//!
//! A burst is believed when its level stands 12 dB clear of the quiet line
//! before it, and over when it falls 12 dB below its own loudest. A
//! half-duplex burst ends with a stretch of binary ones (`v26::bis`), and the
//! receiver holds back its last few symbols until it knows they were not the
//! burst dying away: what was still held when the burst ended is dropped.

use std::collections::VecDeque;

use dsp::filter::OnePole;
use dsp::{ComplexFir, Equalizer, Gardner, Nco, rrc_taps};

use super::{BAUD, CARRIER, Coding, ROLLOFF};
use crate::v32::{Mode as ScramblerMode, Scrambler};

/// The quietest a burst may be, in the matched filter's units: sixty
/// decibels under full scale. Only a floor; the line's own noise sets the
/// real threshold.
const CARRIER_FLOOR: f64 = 1.0e-3;
/// A burst stands this far above the quiet line before it: 12 dB.
const ABOVE_QUIET: f64 = 4.0;
/// And is over when it falls this far below its own loudest: 12 dB, though
/// never below the middle, in decibels, of the burst and the quiet line.
const BELOW_LOUDEST: f64 = 0.25;
/// How fast the loudest is forgotten.
const LOUDEST_SECONDS: f64 = 1.0;
/// How fast the quiet line's level is followed down and up, while there is
/// no burst.
const QUIET_FALL_SECONDS: f64 = 0.05;
const QUIET_RISE_SECONDS: f64 = 0.5;
/// Symbols after a burst is believed before its bits are: the timing loop,
/// the carrier loop and gain control settle in this many. The shortest
/// synchronizing signal of the family, V.26 ter's, is 32 reversals and 32
/// symbols of scrambled ones (2.7), and V.26 bis's is 78 symbols or more
/// (Table 3/V.26 bis, a): 65 ms).
const SETTLE: u64 = 40;
/// The last settling symbols, whose decisions say whether the burst is a
/// signal at all, and the mean miss above which it is not: at unit radius,
/// a signal 10 dB above the noise misses by about 0.3, and noise by 0.5 or
/// more.
const JUDGED: u64 = 16;
const HISS_MISS: f64 = 0.42;
/// How often to look again at a line that was put aside as no burst, for as
/// long as it stays loud against the quiet line before it. What was put
/// aside need not be hiss: a tone is put aside too, and on a call that
/// automode is answering, one offer's tone gives way to the next offer's
/// signal at the same level, with no quiet between them to start a burst on.
const RETRY_SECONDS: f64 = 0.1;
/// A burst that ends can be followed at once by the next from the same far
/// end, at the same level: V.26 ter's scrambled zeros come 25 ms after its
/// echo cancellation sequence (6.3.1.3.1 b). In 25 ms the level does not fall
/// far, and the quiet line can be anywhere -- a burst put aside at its start
/// leaves it at the burst's own level -- so the next burst need not stand 12
/// dB clear of it. For this long after a burst ends, a line that comes back
/// to within 3 dB of that burst's loudest is a burst again.
const RETURN_SECONDS: f64 = 0.5;
const RETURN_LEVEL: f64 = 0.7;
/// A burst that fails its judgement with its level this far above where it
/// began -- 6 dB -- started under it, and is judged again at once.
const RISEN: f64 = 2.0;
/// The decisions' mean miss, at unit radius, past which a settled burst is
/// lost: worse than the judgement a burst has to pass to begin with.
const LOST_MISS: f64 = 0.5;
/// Symbols held back, and dropped if the burst ends under them.
const HOLD_BACK: usize = 8;
/// Symbols before the equaliser may adapt.
const EQUALISER_WAIT: u64 = 24;

/// The four points every coding lands on, once alternative B's extra eighth
/// has been taken out.
fn slice(p: (f64, f64)) -> u8 {
    if p.0.abs() >= p.1.abs() {
        if p.0 >= 0.0 { 0 } else { 2 }
    } else if p.1 >= 0.0 {
        1
    } else {
        3
    }
}

fn point(quarter: u8) -> (f64, f64) {
    match quarter & 3 {
        0 => (1.0, 0.0),
        1 => (0.0, 1.0),
        2 => (-1.0, 0.0),
        _ => (0.0, -1.0),
    }
}

/// V.26 receiver.
#[derive(Debug)]
pub struct Receiver {
    coding: Coding,
    descrambler: Option<Scrambler>,
    sps: f64,
    nco: Nco,
    matched: ComplexFir,
    gardner: Gardner,
    countdown: f64,
    previous: (f64, f64),
    envelope: OnePole,
    quiet: f64,
    quiet_fall: f64,
    quiet_rise: f64,
    loudest: f64,
    loudest_decay: f64,
    present: bool,
    since_present: u64,
    agc: OnePole,
    phase: f64,
    frequency: f64,
    equalizer: Equalizer,
    /// Eighths to turn the next symbol back by, for alternative B.
    skew: u8,
    quarter: Option<u8>,
    held: VecDeque<Vec<bool>>,
    bits: Vec<bool>,
    last_point: (f64, f64),
    error: OnePole,
    /// The decisions' misses over the settling symbols of this burst, for
    /// telling a burst from hiss.
    settling_miss: f64,
    /// Whether the line is this end's own just now, and not to be judged.
    muted: bool,
    /// Whether what is on the line is to be learned as the quiet line.
    learning: bool,
    /// Phase changes the coding never makes, since the receiver was made.
    invalid: u64,
    /// Whether something loud was put aside as no burst, and is still on
    /// the line: see [`RETRY_SECONDS`].
    retrying: bool,
    /// The loudest of the burst that ended last, and the time since, in
    /// samples, while [`RETURN_SECONDS`] lasts.
    returning: Option<(f64, f64)>,
    return_for: f64,
    since_retry: f64,
    retry_after: f64,
    /// The level a burst was believed at.
    started_at: f64,
}

impl Receiver {
    pub fn new(coding: Coding, fs: f64) -> Self {
        let sps = fs / BAUD;
        let symbol_rate = BAUD;
        Self {
            coding,
            descrambler: None,
            sps,
            nco: Nco::new(CARRIER, fs),
            matched: ComplexFir::new(rrc_taps(sps, ROLLOFF, 8)),
            gardner: Gardner::new(sps, 0.1),
            countdown: sps / 2.0,
            previous: (0.0, 0.0),
            envelope: OnePole::new(0.003, fs),
            quiet: CARRIER_FLOOR / ABOVE_QUIET,
            quiet_fall: 1.0 / (QUIET_FALL_SECONDS * fs),
            quiet_rise: 1.0 / (QUIET_RISE_SECONDS * fs),
            loudest: 0.0,
            loudest_decay: (-1.0 / (LOUDEST_SECONDS * fs)).exp(),
            present: false,
            since_present: 0,
            agc: OnePole::starting_at(1.0, 0.030, symbol_rate),
            phase: 0.0,
            frequency: 0.0,
            equalizer: Equalizer::new(11, 1.0),
            skew: 0,
            quarter: None,
            held: VecDeque::new(),
            bits: Vec::new(),
            last_point: (0.0, 0.0),
            error: OnePole::starting_at(1.0, 0.050, symbol_rate),
            settling_miss: 0.0,
            muted: false,
            learning: false,
            invalid: 0,
            retrying: false,
            returning: None,
            return_for: RETURN_SECONDS * fs,
            since_retry: 0.0,
            retry_after: RETRY_SECONDS * fs,
            started_at: 0.0,
        }
    }

    pub fn coding(&self) -> Coding {
        self.coding
    }

    /// Decode with another coding from the next symbol on: V.26 ter's
    /// operating sequence selects its rate at 1200 bit/s and then changes.
    pub fn set_coding(&mut self, coding: Coding) {
        self.coding = coding;
    }

    /// Descramble with the far end's polynomial (V.26 ter clause 5).
    pub fn set_descrambler(&mut self, mode: Option<ScramblerMode>) {
        self.descrambler = mode.map(Scrambler::new);
    }

    /// Stop listening while this end has the line, and start again.
    ///
    /// A half-duplex end hears its own carrier while it sends. Muted, the
    /// receiver drops any burst it had and takes nothing in, and the quiet
    /// line it measured before is kept: zeros in its place would teach it
    /// that the line is silent, and the first hiss after would look like a
    /// burst.
    pub fn mute(&mut self, muted: bool) {
        self.muted = muted;
        if muted && self.present {
            self.lose();
        }
    }

    /// Take what is on the line as the quiet line, while it lasts.
    ///
    /// V.26 ter's echo cancellation sequence is sent while the far end is
    /// silent (6.3.1.3), so what the receiver hears through it is what the
    /// canceller leaves of this end's own signal. That is the quiet line
    /// for as long as this end sends, and a far signal has to stand clear
    /// of it. Learning, the receiver follows it up and down quickly, and
    /// believes no burst.
    pub fn learn(&mut self, learning: bool) {
        self.learning = learning;
        if learning && self.present {
            self.lose();
        }
    }

    /// Feed one line sample.
    pub fn feed(&mut self, sample: f64) {
        let sample = if self.muted { 0.0 } else { sample };
        let (cos, sin) = self.nco.step();
        let filtered = self.matched.process((sample * cos, -sample * sin));
        self.detect(filtered);
        if self.muted {
            // The timing loop is held too: fed nothing for seconds, its
            // measure of the symbols' power runs down to nothing, and it
            // thrashes on whatever comes back.
            self.previous = filtered;
            return;
        }

        let previous = std::mem::replace(&mut self.previous, filtered);
        let before = self.countdown;
        self.countdown -= 1.0;
        if self.countdown > 0.0 {
            return;
        }
        let mu = before.clamp(0.0, 1.0);
        let at = (previous.0 + mu * (filtered.0 - previous.0), previous.1 + mu * (filtered.1 - previous.1));
        self.countdown += self.gardner.interval();
        if let Some(symbol) = self.gardner.feed(at) {
            self.on_symbol(symbol);
        }
    }

    /// Whether a burst is on the line, judged against the quiet line before
    /// it and its own loudest.
    fn detect(&mut self, filtered: (f64, f64)) {
        let level = self.envelope.process((filtered.0 * filtered.0 + filtered.1 * filtered.1).sqrt());
        if self.muted {
            return;
        }
        if self.learning {
            self.quiet += self.quiet_fall * (level - self.quiet);
            return;
        }
        self.loudest = level.max(self.loudest * self.loudest_decay);
        if self.present {
            let off = (self.loudest * self.quiet).sqrt().min(0.5 * self.loudest).max(BELOW_LOUDEST * self.loudest);
            if level < off.max(CARRIER_FLOOR * 0.56) {
                self.lose();
                // Remembered for a while: see `RETURN_SECONDS`.
                self.returning = Some((self.loudest, 0.0));
            }
        } else {
            let rate = if level < self.quiet { self.quiet_fall } else { self.quiet_rise };
            self.quiet += rate * (level - self.quiet);
            let mut start = level > (ABOVE_QUIET * self.quiet).max(CARRIER_FLOOR);
            if let Some((loudest, since)) = self.returning {
                if since >= self.return_for {
                    self.returning = None;
                } else {
                    self.returning = Some((loudest, since + 1.0));
                    start |= level > RETURN_LEVEL * loudest;
                }
            }
            if self.retrying {
                self.since_retry += 1.0;
                if level < 0.5 * self.quiet || level < CARRIER_FLOOR {
                    // The line has gone quieter than what was put aside:
                    // that is over, and the next burst rises out of quiet.
                    self.retrying = false;
                } else if self.since_retry >= self.retry_after {
                    start = true;
                }
            }
            if start {
                self.returning = None;
                self.present = true;
                self.since_present = 0;
                self.since_retry = 0.0;
                self.loudest = level;
                self.started_at = level;
            }
        }
    }

    /// What is on the line is not a burst: it is the quiet line now, and
    /// is looked at again every [`RETRY_SECONDS`] while it lasts.
    fn put_aside(&mut self) {
        self.quiet = self.envelope.value();
        self.retrying = true;
        self.since_retry = 0.0;
        self.lose();
        self.reacquire();
    }

    /// Put the loops back to rest, after something that was not a burst
    /// has had them: the equaliser to its centre tap, the carrier loop to
    /// no offset, and the timing loop to the nominal rate.
    fn reacquire(&mut self) {
        self.equalizer.reset();
        self.frequency = 0.0;
        self.gardner = Gardner::new(self.sps, 0.1);
        self.error.set(1.0);
    }

    /// The burst has gone: drop what was held back, and start the next one
    /// afresh.
    fn lose(&mut self) {
        self.present = false;
        self.held.clear();
        self.quarter = None;
    }

    fn on_symbol(&mut self, symbol: (f64, f64)) {
        if !self.present {
            return;
        }
        self.since_present += 1;
        let power = symbol.0 * symbol.0 + symbol.1 * symbol.1;
        // Started from the first symbols of each burst, and fast over them,
        // so that the quiet before it does not set the gain, nor the first
        // symbol, which is still on the shaping pulse's rising edge.
        let mean = if self.since_present == 1 {
            self.agc.set(power.max(1e-12));
            power
        } else if self.since_present <= 16 {
            let fast = self.agc.value() + 0.25 * (power - self.agc.value());
            self.agc.set(fast);
            fast
        } else {
            self.agc.process(power)
        };
        let gain = (1.0 / mean.max(1e-12)).sqrt().min(1e4);

        // Alternative B: one more eighth back each symbol.
        if self.coding == Coding::B {
            self.skew = (self.skew + 1) & 7;
        }
        let turn = std::f64::consts::TAU * (self.phase - f64::from(self.skew) / 8.0);
        let (c, s) = (turn.cos(), turn.sin());
        let p = ((symbol.0 * c - symbol.1 * s) * gain, (symbol.0 * s + symbol.1 * c) * gain);

        // The carrier loop works before the equaliser, as V.22 bis's does.
        let coarse = point(slice(p));
        let error = p.1 * coarse.0 - p.0 * coarse.1;
        // Proportional 0.126 radians a radian and integral 0.0063: a damping
        // of 0.8, and a 7 Hz offset (2.1 degrees a symbol) taken up in a few
        // tens of symbols.
        self.frequency = (self.frequency - 1.0e-3 * error).clamp(-0.02, 0.02);
        self.phase += -0.02 * error + self.frequency;
        self.phase -= self.phase.floor();

        let equalised = self.equalizer.equalize(p);
        let quarter = slice(equalised);
        let decided = point(quarter);
        if self.since_present > EQUALISER_WAIT {
            self.equalizer.adapt(equalised, decided);
        }
        let miss = ((equalised.0 - decided.0).powi(2) + (equalised.1 - decided.1).powi(2)).sqrt();
        self.error.process(miss);
        self.last_point = equalised;
        if self.since_present > SETTLE - JUDGED {
            self.settling_miss += miss;
        }
        if self.since_present == SETTLE {
            // Hiss that rose above the quiet line -- the first noise on a
            // line that was silent, or noise that has grown -- is not a
            // burst: its points land anywhere, and the decisions miss them
            // by half the distance to the next point or more. It becomes
            // the quiet line instead.
            if self.settling_miss / JUDGED as f64 > HISS_MISS && self.envelope.value() > RISEN * self.started_at {
                // Not hiss but a burst that arrived while the receiver was
                // looking at something else -- its own echo, say, which on
                // V.26 ter comes back as the far end starts. It is looked
                // at again, from now.
                self.since_present = 0;
                self.started_at = self.envelope.value();
                self.held.clear();
                self.quarter = None;
                self.reacquire();
                return;
            }
            if self.settling_miss / JUDGED as f64 > HISS_MISS {
                self.put_aside();
                return;
            }
            // A burst: whatever was put aside before it is over. Its
            // decisions so far are where the running miss starts.
            self.retrying = false;
            self.error.set(self.settling_miss / JUDGED as f64);
        }
        if self.since_present == 1 {
            self.settling_miss = 0.0;
        }

        let Some(before) = self.quarter.replace(quarter) else { return };
        let change = (quarter + 4 - before) & 3;
        if !self.coding.makes(change) {
            self.invalid += 1;
        }
        let mut raw = Vec::with_capacity(2);
        self.coding.bits_of(change, &mut raw);
        let bits: Vec<bool> = match self.descrambler.as_mut() {
            Some(d) => raw.iter().map(|&b| d.descramble(b)).collect(),
            None => raw,
        };
        if self.since_present <= SETTLE {
            return;
        }
        if self.error.value() > LOST_MISS {
            // The decisions have stopped holding: the burst is no longer
            // what the loops locked to. On a line that stays loud -- one
            // automode offer giving way to the next, with no quiet between
            // -- nothing else would ever end it. Looked at again soon,
            // with the loops from rest.
            self.put_aside();
            return;
        }
        self.held.push_back(bits);
        while self.held.len() > HOLD_BACK {
            let out = self.held.pop_front().unwrap_or_default();
            self.bits.extend(out);
        }
    }

    /// The bits recovered so far.
    pub fn take_bits(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.bits)
    }

    /// Whether a burst is on the line now: one whose first symbols the
    /// decisions held to, so that hiss, or a tone, is not called one.
    pub fn carrier(&self) -> bool {
        self.settled()
    }

    /// Whether the burst has been on long enough for its bits to count.
    pub fn settled(&self) -> bool {
        self.present && self.since_present > SETTLE
    }

    /// The last equalised point, for a constellation display.
    pub fn constellation_point(&self) -> (f64, f64) {
        self.last_point
    }

    /// The mean distance from the decisions, at unit radius.
    pub fn residual_error(&self) -> f64 {
        self.error.value()
    }

    /// The level the receiver hears now, and the quiet line it judges a
    /// burst against, in the matched filter's units.
    pub fn levels(&self) -> (f64, f64) {
        (self.envelope.value(), self.quiet)
    }

    /// How many phase changes have arrived that the coding never makes:
    /// 90 degrees at 1200 bit/s on V.26 ter, which is what a tone 300 Hz
    /// off the carrier looks like, or none at all on V.26 bis.
    pub fn invalid_changes(&self) -> u64 {
        self.invalid
    }

    /// Samples per symbol, for anyone timing things in symbols.
    pub fn samples_per_symbol(&self) -> f64 {
        self.sps
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Fill, Transmitter};
    use super::*;

    const FS: f64 = 16_000.0;

    fn bits_of(bytes: &[u8]) -> Vec<bool> {
        bytes.iter().flat_map(|&b| (0..8).rev().map(move |i| b >> i & 1 == 1)).collect()
    }

    fn find(hay: &[bool], needle: &[bool]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    /// A burst: ones to settle on, the data, ones to end on.
    fn burst(coding: Coding, scrambled: bool, hz: f64, noise: f64) -> bool {
        let data: Vec<u8> = (0..200u32).map(|i| (i * 73 + 19) as u8).collect();
        let mut tx = Transmitter::new(coding, FS);
        tx.nco = Nco::new(CARRIER + hz, FS);
        let mut rx = Receiver::new(coding, FS);
        if scrambled {
            tx.set_scrambler(Some(ScramblerMode::Answer));
            rx.set_descrambler(Some(ScramblerMode::Answer));
        }
        tx.push_bits(&[true; 200]);
        tx.push_bits(&bits_of(&data));
        tx.push_bits(&[true; 40]);
        let mut seed = 99u32;
        let mut out = Vec::new();
        for _ in 0..(FS * 0.3) as usize {
            rx.feed(0.0);
        }
        let symbols = (200 + data.len() * 8 + 40) / coding.bits() + 20;
        for _ in 0..(symbols as f64 * FS / BAUD) as usize {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (f64::from(seed >> 8) / f64::from(1u32 << 24) - 0.5) * noise;
            rx.feed(0.1 * tx.next_sample() + n);
            out.extend(rx.take_bits());
        }
        find(&out, &bits_of(&data))
    }

    #[test]
    fn every_coding_comes_back() {
        for coding in [Coding::A, Coding::B, Coding::Bis1200, Coding::Ter1200] {
            for scrambled in [false, true] {
                assert!(burst(coding, scrambled, 0.0, 0.0), "{coding:?} scrambled {scrambled}");
            }
        }
    }

    #[test]
    fn seven_hertz_off_is_accepted() {
        // V.26 clause 4, V.26 bis clause 3, V.26 ter 2.6.
        for coding in [Coding::A, Coding::B, Coding::Bis1200, Coding::Ter1200] {
            for hz in [7.0, -7.0] {
                assert!(burst(coding, true, hz, 0.0), "{coding:?} {hz} Hz");
            }
        }
    }

    #[test]
    fn noise_is_survived() {
        for coding in [Coding::A, Coding::B] {
            assert!(burst(coding, true, 3.0, 0.03), "{coding:?}");
        }
    }

    #[test]
    fn silence_and_hiss_are_not_a_burst() {
        let mut rx = Receiver::new(Coding::A, FS);
        let mut seed = 5u32;
        for _ in 0..FS as usize {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            rx.feed((f64::from(seed >> 8) / f64::from(1u32 << 24) - 0.5) * 0.02);
        }
        assert!(!rx.carrier());
        assert!(rx.take_bits().is_empty());
    }

    #[test]
    fn a_reversal_fill_is_heard_as_a_carrier() {
        let mut tx = Transmitter::new(Coding::A, FS);
        tx.set_fill(Fill::Reversals);
        let mut rx = Receiver::new(Coding::A, FS);
        for _ in 0..(FS * 0.05) as usize {
            rx.feed(0.1 * tx.next_sample());
        }
        assert!(rx.carrier());
    }
}
