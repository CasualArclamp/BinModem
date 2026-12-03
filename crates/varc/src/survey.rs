//! The survey of a wide line: what all of its band passes, and how quiet
//! it is, measured before any modulation runs.
//!
//! The handshake of [`crate::hello`] is in the voice band, and its line
//! probe is seven tones for a line of 8 kHz. A sound card at 192 kHz has a
//! band of 96 kHz, and until this there was nothing that looked at any of
//! it: the single-carrier modes were built for one band and used it,
//! whatever the card passed. This looks at all of it, once, straight after
//! the handshake.
//!
//! - **A comb.** The band of each direction, nought to half its rate, is
//!   cut into 256 slots. The caller sends a tone in every fourth slot from
//!   the first, the answerer in every fourth from the third, and nobody
//!   sends in the even ones. So both ends send at once, on one pair of
//!   wires as on two, and neither's tones land on the other's.
//! - **What is measured.** In the far end's slots, how loud each tone
//!   arrives: the line's gain there. In the even slots, what there is with
//!   nobody sending: the noise, and with it whatever the line makes of the
//!   tones that is not the tones, since the second harmonic of a slot and
//!   the sum of any two fall in even slots.
//! - **No clock is needed.** A tone is the same tone whenever it is looked
//!   at. Each end sends for a second from the end of its handshake and
//!   listens for that second; the two seconds overlap by all but the
//!   fraction that the last message took to cross.
//!
//! - **Then each end says what it chose.** What an end measured is what
//!   it wants the far end to send with, and the handshake is over. So
//!   after its second each end sends one tone in eight of its comb, and
//!   which eighth is the choice: a number from nought to seven. The far
//!   end sees seven-eighths of the comb go out and which eighth is left.
//!
//! The level is the modulation's own, so the ratio of the two in a slot is
//! what a signal that filled the whole band at that level would have
//! there.

use dsp::Fft;
use std::f64::consts::{PI, TAU};

/// Slots the band of a direction is cut into, nought to half its rate.
pub const SLOTS: usize = 256;

/// The highest slot a tone is sent in: 0.48 of the rate. Above it is the
/// converter's own filter and nothing else.
const TOP: usize = 246;

/// How long each end sends its comb and listens for the other's, in
/// seconds.
pub const SECONDS: f64 = 1.0;

/// Looks with the far end's comb in them that an end waits for past its
/// second, and how long it waits for them at the most, in seconds. The
/// end that sent the handshake's last message starts before the other by
/// as long as that message took, which can be most of a second.
const ENOUGH: usize = 6;
const LONGEST: f64 = 2.0;

/// Bins either side of a slot's own that are counted with it: the main
/// lobe of the window.
const LOBE: usize = 4;

/// How far above the even slots the far end's slots have to stand, in the
/// middle of the band, for a stretch of line to be taken as its comb.
const PRESENT: f64 = 20.0;

/// How many things an end can say with its comb after the survey.
pub const CHOICES: usize = 8;

/// How much of what arrives in the far end's slots has to be in one
/// eighth of them for that eighth to be what the far end chose.
const CHOSEN: f64 = 0.9;

/// Looks in a row that have to say the same choice.
const AGREED: usize = 3;

/// The slots an end sends in.
fn sends(calling: bool) -> impl Iterator<Item = usize> {
    (if calling { 1 } else { 3 }..=TOP).step_by(4)
}

/// One end of a survey: its comb going out, and its ear for the far end's.
#[derive(Debug)]
pub struct Survey {
    calling: bool,
    /// One period of this end's comb, at the rate it is sent at.
    period: Vec<f64>,
    at: usize,
    /// The rate the far end's comb is counted in, and the rate it is heard
    /// at, which is that or a whole number of times it.
    rate: f64,
    fs: f64,
    /// The amplitude of one of the far end's tones as it was sent.
    sent: f64,
    window: Vec<f64>,
    window_power: f64,
    fft: Fft,
    held: Vec<f64>,
    heard: usize,
    /// Each stretch looked at: the power in each slot.
    looks: Vec<Vec<f64>>,
    /// Once this end has said its choice: what each look since made of
    /// the far end's.
    votes: Option<Vec<Option<u8>>>,
    level: f64,
    /// Looks so far that had the far end's comb in them.
    clear: usize,
}

/// What a survey found, by the slots the far end sent in.
#[derive(Debug, Clone, PartialEq)]
pub struct Surveyed {
    /// The middle of each slot, in hertz.
    pub hz: Vec<f64>,
    /// How much of each tone arrived, in decibels: the line's gain.
    pub gain_db: Vec<f64>,
    /// The noise at each slot, in decibels below full scale in one hertz.
    pub noise_db: Vec<f64>,
    /// Signal to noise at each slot, in decibels, of a signal at the
    /// modulation's level that filled the whole band.
    pub snr_db: Vec<f64>,
    /// The width of the band one slot of these stands for, in hertz.
    pub each_hz: f64,
}

impl Survey {
    /// A survey for the end that is `calling` or is not. It sends at
    /// `fs_out` a comb counted in `send_hz`, at `level` root mean square,
    /// and hears at `fs` a comb counted in `hear_hz` that the far end sent
    /// at `far_level`.
    pub fn new(calling: bool, fs: f64, hear_hz: f64, fs_out: f64, send_hz: f64, level: f64, far_level: f64) -> Self {
        let times = (fs_out / send_hz).round().max(1.0) as usize;
        let slots: Vec<usize> = sends(calling).collect();
        let amplitude = level * (2.0 / slots.len() as f64).sqrt();
        let period = comb(&slots, amplitude, 2 * SLOTS * times);
        // A sixth of a second at a look, so that slots are sixteen bins
        // apart and more, and the window's skirts are below the noise of a
        // line good for 75 dB.
        let size = ((fs / 6.0) as usize).next_power_of_two();
        let window: Vec<f64> = (0..size)
            .map(|n| {
                let x = TAU * n as f64 / size as f64;
                0.35875 - 0.48829 * x.cos() + 0.14128 * (2.0 * x).cos() - 0.01168 * (3.0 * x).cos()
            })
            .collect();
        let far = sends(!calling).count();
        Self {
            calling,
            period,
            at: 0,
            rate: hear_hz,
            fs,
            sent: far_level * (2.0 / far as f64).sqrt(),
            window_power: window.iter().map(|w| w * w).sum(),
            window,
            fft: Fft::new(size),
            held: Vec::with_capacity(size),
            heard: 0,
            looks: Vec::new(),
            votes: None,
            level,
            clear: 0,
        }
    }

    /// From now on send only the eighth of the comb that says `choice`,
    /// and listen for which eighth the far end sends. What the survey
    /// found is to be asked for before this.
    pub fn choose(&mut self, choice: u8) {
        let all: Vec<usize> = sends(self.calling).collect();
        let slots: Vec<usize> =
            all.iter().copied().enumerate().filter(|(i, _)| i % CHOICES == usize::from(choice) % CHOICES).map(|(_, s)| s).collect();
        // Each tone twice as tall as it was: an eighth of the tones, and
        // half the power.
        let amplitude = 2.0 * self.level * (2.0 / all.len() as f64).sqrt();
        self.period = comb(&slots, amplitude, self.period.len());
        self.at = 0;
        self.votes = Some(Vec::new());
        self.held.clear();
    }

    /// What the far end chose, once enough looks in a row have said so.
    pub fn chosen(&self) -> Option<u8> {
        let votes = self.votes.as_ref()?;
        let last = votes.len().checked_sub(AGREED).map(|from| &votes[from..])?;
        last.iter().all(|vote| vote.is_some() && *vote == last[0]).then_some(last[0]).flatten()
    }

    /// What one look makes of the far end's choice.
    fn vote(&self, look: &[f64]) -> Option<u8> {
        let far: Vec<usize> = sends(!self.calling).collect();
        let mut by = [0.0; CHOICES];
        for (i, &slot) in far.iter().enumerate() {
            by[i % CHOICES] += look[slot];
        }
        let total: f64 = by.iter().sum();
        let (most, power) = by.iter().copied().enumerate().max_by(|a, b| a.1.total_cmp(&b.1))?;
        // The even slots, as much of them as an eighth of the comb is.
        let even: f64 = (2..=TOP).step_by(2).map(|s| look[s]).sum::<f64>() / (TOP / 2) as f64 * (far.len() / CHOICES) as f64;
        (power > CHOSEN * total && power > PRESENT * even).then_some(most as u8)
    }

    /// The next sample of this end's comb.
    pub fn say(&mut self) -> f64 {
        let out = self.period[self.at];
        self.at = (self.at + 1) % self.period.len();
        out
    }

    /// One sample heard.
    pub fn hear(&mut self, x: f64) {
        self.heard += 1;
        self.held.push(x);
        let size = self.window.len();
        if self.held.len() < size {
            return;
        }
        let mut re: Vec<f64> = self.held.iter().zip(&self.window).map(|(x, w)| x * w).collect();
        let mut im = vec![0.0; size];
        self.fft.process(&mut re, &mut im);
        let look: Vec<f64> = (0..=TOP + 1)
            .map(|slot| {
                let bin = (slot as f64 * self.rate / (2 * SLOTS) as f64 / self.fs * size as f64).round() as usize;
                (bin.saturating_sub(LOBE)..=(bin + LOBE).min(size / 2)).map(|b| re[b] * re[b] + im[b] * im[b]).sum()
            })
            .collect();
        match self.votes.is_some() {
            true => {
                let vote = self.vote(&look);
                self.votes.as_mut().expect("just seen").push(vote);
            }
            false => {
                self.clear += usize::from(self.clearness(&look) > PRESENT);
                self.looks.push(look);
            }
        }
        // The next look starts half a look on.
        self.held.drain(..size / 2);
    }

    /// Whether this end has sent and listened for as long as a survey is,
    /// and has seen enough of the far end's comb or waited long enough
    /// for it.
    pub fn done(&self) -> bool {
        let heard = self.heard as f64;
        heard >= SECONDS * self.fs && (self.clear >= ENOUGH || heard >= LONGEST * self.fs)
    }

    /// How far the far end's comb stands clear of the even slots in a
    /// look, in the middle of the band.
    fn clearness(&self, look: &[f64]) -> f64 {
        let middle = |slots: &mut dyn Iterator<Item = usize>| -> f64 { slots.filter(|&s| s > TOP / 8 && s < TOP / 2).map(|s| look[s]).sum() };
        let far = sends(!self.calling).count();
        let even = middle(&mut (2..=TOP).step_by(2)) * far as f64 / (TOP / 2) as f64;
        // No line is clearer than 90 dB; one with no noise at all is not
        // to have its looks told apart by what the arithmetic left.
        (middle(&mut sends(!self.calling)) / even.max(1e-300)).min(1e9)
    }

    /// What was found, or nothing if the far end's comb was not heard: a
    /// far end that sends none.
    pub fn found(&self) -> Option<Surveyed> {
        let far: Vec<usize> = sends(!self.calling).collect();
        // The looks with all of the comb in them and nothing else: a look
        // that the comb started or stopped in, the far end's or the echo
        // of this end's own, has the splash of that in every slot. So the
        // looks are judged by how far the comb stands clear of the even
        // slots, and those near the clearest are the ones kept.
        let clear: Vec<f64> = self.looks.iter().map(|look| self.clearness(look)).collect();
        let clearest = clear.iter().copied().fold(0.0, f64::max);
        let whole: Vec<&Vec<f64>> = self
            .looks
            .iter()
            .zip(&clear)
            .filter(|&(_, &clear)| clear > PRESENT && clear > 0.7 * clearest)
            .map(|(look, _)| look)
            .collect();
        if whole.len() < 2 {
            return None;
        }
        let mean = |slot: usize| whole.iter().map(|look| look[slot]).sum::<f64>() / whole.len() as f64;
        let size = self.window.len() as f64;
        let each_hz = 4.0 * self.rate / (2 * SLOTS) as f64;
        let (mut hz, mut gain_db, mut noise_db, mut snr_db) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for &slot in &far {
            // The noise under a tone is what is in the even slots either
            // side of it; the tone is what is left of its slot.
            let under = 0.5 * (mean(slot - 1) + mean(slot + 1));
            let tone = (mean(slot) - under).max(1e-30);
            // A tone of amplitude a leaves a squared over four times the
            // window's power times the look's length in its lobe; noise of
            // a given power leaves that power times the window's in each
            // bin.
            let arrived = 4.0 * tone / (size * self.window_power);
            let noise_hz = under / (2 * LOBE + 1) as f64 / self.window_power * 2.0 / self.fs;
            hz.push(slot as f64 * self.rate / (2 * SLOTS) as f64);
            gain_db.push(10.0 * (arrived / (self.sent * self.sent)).log10());
            noise_db.push(10.0 * noise_hz.max(1e-30).log10());
            // The tone's power stands for the signal in the four slots
            // between it and the next.
            snr_db.push(10.0 * ((arrived / 2.0) / each_hz / noise_hz.max(1e-30)).log10());
        }
        Some(Surveyed { hz, gain_db, noise_db, snr_db, each_hz })
    }
}

/// One period of a comb of `slots`, each of `amplitude`, in Newman's
/// phases: a comb that does not pile up into a peak.
fn comb(slots: &[usize], amplitude: f64, length: usize) -> Vec<f64> {
    let mut period = vec![0.0; length];
    for (i, &slot) in slots.iter().enumerate() {
        let phase = PI * (i * i) as f64 / slots.len() as f64;
        for (n, out) in period.iter_mut().enumerate() {
            *out += amplitude * (TAU * (slot * n) as f64 / length as f64 + phase).sin();
        }
    }
    period
}

impl Surveyed {
    /// What a single carrier of `baud` symbols a second about `carrier`
    /// hertz would have for signal to noise after an equaliser that
    /// flattens the line, in decibels, and what it would carry in bits a
    /// second with a code `gap_db` from the limit.
    ///
    /// The equaliser lifts the noise wherever it lifts the signal, so the
    /// noise that is left is the mean over the band of the noise to the
    /// signal: one poor slot at an edge costs all the symbols something.
    pub fn carries(&self, baud: f64, carrier: f64, gap_db: f64) -> (f64, f64) {
        let (from, to) = (carrier - 0.5 * baud, carrier + 0.5 * baud);
        let used: Vec<usize> = (0..self.hz.len()).filter(|&i| self.hz[i] + 0.5 * self.each_hz > from && self.hz[i] - 0.5 * self.each_hz < to).collect();
        if used.is_empty() || from < 0.0 {
            return (f64::MIN, 0.0);
        }
        // The same power in less band than the comb was spread over.
        let denser = self.each_hz * (SLOTS / 4) as f64 / baud;
        let upside_down = used.iter().map(|&i| 10f64.powf(-self.snr_db[i] / 10.0)).sum::<f64>() / used.len() as f64;
        let snr = denser / upside_down;
        (10.0 * snr.log10(), baud * (1.0 + snr / 10f64.powf(gap_db / 10.0)).log2())
    }

    /// The gain where the line passes most, in decibels: the slot that
    /// nine in ten are below, so that one odd slot is not it.
    pub fn middle_gain_db(&self) -> f64 {
        Self::high(&self.gain_db)
    }

    fn high(of: &[f64]) -> f64 {
        let mut sorted = of.to_vec();
        sorted.sort_by(f64::total_cmp);
        sorted[(9 * sorted.len() / 10).min(sorted.len() - 1)]
    }

    /// The band the line passes, in hertz: the lowest and the highest slot
    /// within `down_db` of the middle, with none further down between.
    pub fn band(&self, down_db: f64) -> (f64, f64) {
        let floor = self.middle_gain_db() - down_db;
        let centre = (0..self.gain_db.len()).max_by(|&a, &b| self.gain_db[a].total_cmp(&self.gain_db[b])).unwrap_or(0);
        let low = (0..=centre).rev().take_while(|&i| self.gain_db[i] >= floor).last().unwrap_or(centre);
        let high = (centre..self.gain_db.len()).take_while(|&i| self.gain_db[i] >= floor).last().unwrap_or(centre);
        (self.hz[low] - 0.5 * self.each_hz, self.hz[high] + 0.5 * self.each_hz)
    }

    /// The signal to noise where the line is best, in decibels, by the
    /// same rule.
    pub fn middle_snr_db(&self) -> f64 {
        Self::high(&self.snr_db)
    }

    /// What the line could carry at the most, in bits a second: Shannon's
    /// limit for a signal at the modulation's level spread evenly over
    /// the slots between `from` and `to` hertz. Narrowing the band puts
    /// the same power in less of it.
    pub fn room(&self, from: f64, to: f64) -> f64 {
        let used: Vec<usize> = (0..self.hz.len()).filter(|&i| self.hz[i] >= from && self.hz[i] <= to).collect();
        if used.is_empty() {
            return 0.0;
        }
        let denser = self.hz.len() as f64 * (SLOTS as f64 / (TOP / 4 * 4) as f64) / used.len() as f64;
        used.iter().map(|&i| self.each_hz * (1.0 + denser * 10f64.powf(self.snr_db[i] / 10.0)).log2()).sum()
    }

    /// The band, between the edges where the line is 20 dB down, that
    /// carries the most by [`Self::room`], and what it carries.
    pub fn best(&self) -> (f64, f64, f64) {
        let (low, high) = self.band(20.0);
        let mut best = (low, high, self.room(low, high));
        let inside: Vec<f64> = self.hz.iter().copied().filter(|&f| f >= low && f <= high).collect();
        for &from in &inside {
            for &to in inside.iter().filter(|&&to| to > from) {
                let room = self.room(from, to);
                if room > best.2 {
                    best = (from - 0.5 * self.each_hz, to + 0.5 * self.each_hz, room);
                }
            }
        }
        best
    }

    /// One line for a person to read.
    pub fn told(&self) -> String {
        let (low, high) = self.band(3.0);
        let (from, to, room) = self.best();
        let quiet = self.noise_db.iter().copied().fold(f64::MAX, f64::min);
        format!(
            "the whole line probed: it passes {} to {} within 3 dB and is {:.0} dB down at its best; {:.0} dB of signal to noise there, and the noise at its least is {:.0} dB below full scale in a hertz; {} to {} could carry {:.0} bit/s at the most",
            hertz(low.max(0.0)),
            hertz(high),
            -self.middle_gain_db(),
            self.middle_snr_db(),
            -quiet,
            hertz(from.max(0.0)),
            hertz(to),
            room
        )
    }
}

fn hertz(f: f64) -> String {
    if f >= 10_000.0 { format!("{:.1} kHz", f / 1000.0) } else { format!("{f:.0} Hz") }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Noise(u64);
    impl Noise {
        fn uniform(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        }
        fn gaussian(&mut self) -> f64 {
            (-2.0 * self.uniform().ln()).sqrt() * (TAU * self.uniform()).cos()
        }
    }

    /// Two ends across a line: a gain, a low-pass of one pole at `corner`
    /// hertz if there is one, noise at `sigma`, and `echo` of each end's
    /// own comb on top of what it hears. The answerer starts `late`
    /// seconds after the caller.
    fn across(fs: f64, gain: f64, corner: Option<f64>, sigma: f64, echo: f64, late: f64) -> (Option<Surveyed>, Option<Surveyed>) {
        let level = 0.1;
        let mut caller = Survey::new(true, fs, fs, fs, fs, level, level);
        let mut host = Survey::new(false, fs, fs, fs, fs, level, level);
        let mut noise = Noise(3);
        let pole = corner.map_or(0.0, |hz| (-TAU * hz / fs).exp());
        let (mut to_host, mut to_caller) = (0.0, 0.0);
        let wait = (late * fs) as usize;
        for n in 0..((SECONDS + late) * fs) as usize + 8 {
            let from_caller = if caller.done() { 0.0 } else { caller.say() };
            let from_host = if n < wait || host.done() { 0.0 } else { host.say() };
            to_host = pole * to_host + (1.0 - pole) * gain * from_caller;
            to_caller = pole * to_caller + (1.0 - pole) * gain * from_host;
            if !caller.done() {
                caller.hear(to_caller + echo * from_caller + sigma * noise.gaussian());
            }
            if n >= wait && !host.done() {
                host.hear(to_host + echo * from_host + sigma * noise.gaussian());
            }
        }
        (caller.found(), host.found())
    }

    #[test]
    fn a_flat_line_is_found_flat_and_its_noise_is_measured() {
        // A signal of 0.1 in noise of 0.0001, each over the whole band:
        // 60 dB, less the 6 dB of the line's own loss.
        for fs in [48_000.0, 192_000.0] {
            let (caller, host) = across(fs, 0.5, None, 1e-4, 0.0, 0.0);
            for found in [caller.expect("heard"), host.expect("heard")] {
                assert!((found.middle_gain_db() + 6.0).abs() < 0.3, "gain {:.2} dB", found.middle_gain_db());
                assert!((found.middle_snr_db() - 54.0).abs() < 1.5, "{:.1} dB", found.middle_snr_db());
                for (hz, snr) in found.hz.iter().zip(&found.snr_db) {
                    assert!((snr - 54.0).abs() < 4.0, "{snr:.1} dB at {hz:.0} Hz");
                }
                let (low, high) = found.band(3.0);
                assert!(low < 0.01 * fs && high > 0.47 * fs, "{low:.0} to {high:.0} Hz");
                // Noise of 1e-8 over half the rate.
                let expected = 10.0 * (1e-8 / (fs / 2.0)).log10();
                assert!((found.noise_db[10] - expected).abs() < 2.0, "{:.1} against {expected:.1}", found.noise_db[10]);
            }
        }
    }

    #[test]
    fn a_line_that_rolls_off_has_its_edge_found() {
        // One pole at 30 kHz on a card at 192 kHz: 3 dB down there.
        let (caller, _) = across(192_000.0, 1.0, Some(30_000.0), 1e-5, 0.0, 0.0);
        let found = caller.expect("heard");
        let (_, high) = found.band(3.0);
        // The pole is in samples, which puts the 3 dB point at 32.7 kHz.
        assert!((high - 32_700.0).abs() < 5_000.0, "3 dB down at {high:.0} Hz");
        // And the band worth using stops short of the top.
        let (_, to, room) = found.best();
        assert!(to > 30_000.0 && room > 1_000_000.0, "to {to:.0} Hz, {room:.0} bit/s");
    }

    #[test]
    fn an_end_hears_the_far_comb_through_its_own_echo_and_a_late_start() {
        // One pair of wires: each end's own comb comes back as loud as
        // the far end's, and the answerer starts a third of a second late.
        let (caller, host) = across(192_000.0, 0.4, None, 1e-4, 0.4, 0.3);
        for found in [caller.expect("heard"), host.expect("heard")] {
            assert!((found.middle_gain_db() + 8.0).abs() < 0.3, "gain {:.2} dB", found.middle_gain_db());
            assert!((found.middle_snr_db() - 52.0).abs() < 1.5, "{:.1} dB", found.middle_snr_db());
        }
    }

    #[test]
    fn a_far_end_that_sends_no_comb_is_found_out() {
        let fs = 48_000.0;
        let mut caller = Survey::new(true, fs, fs, fs, fs, 0.1, 0.1);
        let mut noise = Noise(9);
        while !caller.done() {
            // Its own echo and noise, and nothing of a far end.
            let own = caller.say();
            caller.hear(0.5 * own + 0.01 * noise.gaussian());
        }
        assert_eq!(caller.found(), None);
    }

    #[test]
    fn the_comb_keeps_its_level_and_does_not_pile_up() {
        let mut survey = Survey::new(true, 192_000.0, 192_000.0, 192_000.0, 192_000.0, 0.2, 0.2);
        let said: Vec<f64> = (0..4096).map(|_| survey.say()).collect();
        let power = said.iter().map(|x| x * x).sum::<f64>() / said.len() as f64;
        let peak = said.iter().fold(0.0f64, |a, x| a.max(x.abs()));
        assert!((power.sqrt() - 0.2).abs() < 0.002, "level {:.4}", power.sqrt());
        assert!(peak < 0.2 * 2.2, "peak {peak:.3}");
    }

    #[test]
    fn each_end_hears_what_the_other_chose() {
        let fs = 96_000.0;
        for (says, hears, late) in [(0u8, 7u8, 0.0), (3, 1, 0.6), (5, 5, 0.3)] {
            let mut caller = Survey::new(true, fs, fs, fs, fs, 0.1, 0.1);
            let mut host = Survey::new(false, fs, fs, fs, fs, 0.1, 0.1);
            let mut noise = Noise(9);
            let wait = (late * fs) as usize;
            let (mut caller_chose, mut host_chose) = (false, false);
            for n in 0..(3.0 * fs) as usize {
                let from_caller = caller.say();
                let from_host = if n < wait { 0.0 } else { host.say() };
                // One pair of wires: each hears its own comb as loud as
                // the other's.
                caller.hear(0.5 * from_host + 0.5 * from_caller + 1e-4 * noise.gaussian());
                if n >= wait {
                    host.hear(0.5 * from_caller + 0.5 * from_host + 1e-4 * noise.gaussian());
                }
                if caller.done() && !caller_chose {
                    assert!(caller.found().is_some());
                    caller.choose(says);
                    caller_chose = true;
                }
                if host.done() && !host_chose {
                    assert!(host.found().is_some());
                    host.choose(hears);
                    host_chose = true;
                }
                // Nobody hears a choice in the whole comb.
                if !host_chose {
                    assert_eq!(caller.chosen(), None, "at {n}");
                }
            }
            assert_eq!(caller.chosen(), Some(hears));
            assert_eq!(host.chosen(), Some(says));
        }
    }

    #[test]
    fn a_carrier_is_worth_less_where_the_line_is_poor_at_an_edge() {
        let (found, _) = across(96_000.0, 0.5, Some(30_000.0), 1e-5, 0.0, 0.0);
        let found = found.unwrap();
        let (narrow, _) = found.carries(32_000.0, 21_000.0, 6.0);
        let (wide, _) = found.carries(40_000.0, 22_000.0, 6.0);
        assert!(narrow > wide + 1.0, "{narrow} {wide}");
    }
}
