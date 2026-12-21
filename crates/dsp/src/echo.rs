//! Echo cancellation.
//!
//! A modem on a two-wire line hears itself. The hybrid transformer that joins
//! the one pair of the line to the separate transmit and receive paths inside
//! the modem is never perfectly balanced, so some of what is transmitted comes
//! straight back; and the network beyond adds further reflections wherever the
//! impedance changes, arriving tens of milliseconds later. Twelve decibels of
//! near return is ordinary, against a far signal twenty down, which leaves a
//! modem listening to itself eight decibels louder than to the thing it is
//! trying to hear.
//!
//! V.22bis escapes this by putting the two directions in different bands: the
//! filter that selects the far channel discards the echo along with it, and
//! nothing here is needed. From V.32 onwards both directions occupy the same
//! band at the same time, no filter can tell them apart, and the echo has to be
//! subtracted instead.
//!
//! Subtracting it is possible because, uniquely among the things on the line,
//! the echo is of a signal we know exactly: we sent it. What is unknown is only
//! what the line did to it on the way back, and that is a filter, which can be
//! learned by trying one and seeing what is left.
//!
//! There are two of them, and they are nowhere near each other. The hybrid
//! reflects at once; the network reflects from wherever the impedance
//! changes, which on a long connection is tens of milliseconds away. So the
//! canceller is in two pieces, and the second cannot be placed until
//! something has found out where to place it.
//!
//! And on a sound card neither stays where it was found. A cable looped from
//! a sound card's output to its input crosses two clocks a few parts per
//! million apart, so what comes back arrives a little later, or a little
//! earlier, every second; and now and then the card drops a sample, repeats
//! one or runs dry, and moves all of it at once. A canceller that learned the
//! echo during training is, a few seconds into the data, cancelling where it
//! used to be. [`EchoCanceller::follow_drift`] is for that.

use std::collections::VecDeque;
use std::f64::consts::PI;
use std::sync::OnceLock;

use crate::fft::Fft;

/// Guards the division when the line is silent.
const FLOOR: f64 = 1.0e-9;

/// How quickly the return-loss meters follow the signal. About a millisecond
/// at the rates used here, which is long enough to average a symbol and short
/// enough to follow a signal starting.
const POWER_TRACK: f64 = 0.01;

/// The first lag a run of taps may start at and follow drift. Runs that
/// start before it stay where training put them (see
/// [`Segment::first_retimed`]).
///
/// The lags under it are the hybrid's, inside a millisecond, and nothing
/// that drifts can arrive that soon: drift is a sound card's two clocks
/// disagreeing, and its buffering alone is longer than this. They are also
/// the lags the interpolator cannot serve, because it reads [`HALF`] samples
/// either side of the point it is asked for and the newest of those would be
/// in the future.
const FIRST_RETIMED: usize = 17;

/// The interpolator reads this many samples either side of the point it
/// interpolates: thirty-two taps.
const HALF: usize = 16;

/// Fractions of a sample the interpolator is tabulated at. Rounding to the
/// nearest of them is at worst 1/2048 of a sample out, which at the top of
/// the band is 64 dB down: far below anything the delay loop can hold.
const PHASES: usize = 1024;

/// Kaiser's window parameter for the interpolator. Measured over 300 to
/// 3400 Hz at every fraction of a sample, 8 leaves the worst error 82 dB down,
/// and 6 would leave it at 64. The band above 3400 Hz, where a wider window
/// would do worse, carries nothing a modem sends.
const KAISER: f64 = 8.0;

/// The delay loop's proportional and integral gains, per sample, at 16 kHz.
///
/// All three pairs are critically damped, and the loop goes through them in
/// turn. The far end is noise to this loop, as loud as the echo on a cable,
/// and a wide loop lets more of it in: what it leaves under the far end is
/// about twice the loop bandwidth over the sample rate, three times over for
/// how narrow the band is. So 8 Hz pulls in from training's delay and a
/// drift of nothing in half a second, but settles only 25 dB under the far
/// end; 1.5 Hz settles at 32, and 0.25 Hz at 40.
///
/// The last is not luxury. What is left over a second is the delay's error
/// over that second, and a narrow loop's error changes slowly, so a minute
/// holds a few seconds of it at three times its usual size: at 1.5 Hz those
/// reached 25 dB under the far end, and at 0.5 Hz 28. Nor can the loop go
/// there at once. Each gear hands the next a rate only as good as its own
/// noise allows, tens of ppm from 8 Hz and a few from 1.5 Hz, and a narrow
/// loop takes seconds to work a wrong rate off: straight from 8 Hz to
/// 0.5 Hz, a 100 ppm cable spent its fourth second 21 dB under.
const FAST: (f64, f64) = (1.6e-3, 6.4e-7);
const SLOW: (f64, f64) = (3.0e-4, 2.25e-8);
const SLOWEST: (f64, f64) = (5.0e-5, 6.25e-10);

/// Updates made at 8 Hz once switched on, half a second's worth, and then at
/// 1.5 Hz, three seconds'.
///
/// The fast gear may not run at all: it is only for a line that is still
/// ours (see [`OURS`]), and a far end already talking at the end of training
/// leaves the slow one to pull the rate in from nothing. A second and a half
/// of that was too little at 100 ppm either way: what it left the slowest
/// gear to work off put the fourth second 19 and 20 dB under the far end,
/// where three seconds' puts it at 27 and 29.
const FAST_AT_FIRST: u32 = 8_000;
const SLOW_AT_FIRST: u32 = 48_000;

/// What is left may be this much of the echo estimate for the line still to
/// count as ours, with nothing on it but our own echo and what the canceller
/// leaves of it: 10 dB under. A far end talking is as loud as the echo on a
/// cable, and seldom less than 10 dB under it anywhere.
const OURS: f64 = 0.1;

/// Updates made after a jump with the delay at 1.5 Hz, 200 ms.
///
/// Only the delay: a slip moves the echo and not the clocks, so the rate is
/// left learning as slowly as it was. And not at 8 Hz, whose own noise is
/// enough to put a 50 ms window over 23 dB under the far end. A slip moves
/// the echo by whole samples, which the search finds exactly, and what this
/// is for is only the little the delay may have been out when it was held.
const REALIGN_AFTER_JUMP: u32 = 3_200;

/// The two meters of what is left, as fractions per sample: 5 ms and 125 ms.
const QUICK: f64 = 1.0 / 80.0;
const STEADY: f64 = 1.0 / 2_000.0;

/// Samples spent measuring before the loop may act, whenever it starts: one
/// steady time constant, so that the steady meter starts from a mean of what
/// is left rather than from nothing.
const WARM: u32 = 2_000;

/// How far the quick meter may rise over the steady one before the loop is
/// held. A slipped sample on a cable adds about half the echo's power to what
/// is left, which with the far end as loud as the echo is well over this.
const WORSE: f64 = 1.25;

/// How long what is left must stay risen for the hold to be believed:
/// 10 ms. Less, and it was the far end louder for a moment; a hold on every
/// such moment, searched, held the loop still for a quarter of the time.
const HELD_BEFORE_SEARCH: usize = 160;

/// What a jump search looks at: the first 30 ms of a believed hold. The hold
/// began after what was left rose, which was after the fault, so all of it is
/// the echo where it has gone to.
const SEARCH_WINDOW: usize = 480;

/// Furthest a jump is looked for, either way: 30 ms, which covers a sound
/// card running dry for a buffer or two.
const SEARCH_REACH: usize = 480;

/// How much better a shift must explain what arrives before it is believed.
const BETTER: f64 = 0.8;

/// Weakest echo estimate worth following, against what arrives: 40 dB down.
/// A four-wire line has nothing to follow, and nor has a VoIP call, whose
/// network returns nothing measurable of what we send.
const AUDIBLE: f64 = 1.0e-4;

/// Weakest echo estimate the loop can follow, against what is left once it
/// is cancelled: 15 dB down.
///
/// The loop reads the delay through the far end, and how badly depends on
/// how loud the echo is against it. At 15 dB under the far end the reading
/// wanders by a fifth of a sample at 1.5 Hz, which it can still be pulled
/// back from. Much further down it is noise with nothing to pull it
/// anywhere. Retiming once reached the band-limited tail of a hybrid's own
/// taps, 30 dB under the far end on a line that did not drift at all, and
/// following that had the delay walk a thousand samples in twenty seconds.
const HEARABLE: f64 = 0.03;

/// Fastest drift believed, in samples per sample: a thousand parts per
/// million, ten times what the worst pair of sound-card clocks manage. A
/// loop that has lost what it was following reads noise, and its rate walks
/// with it; this is where the walk stops.
const MOST_DRIFT: f64 = 1.0e-3;

/// How far under its own mean the echo estimate may fall with the loop still
/// learning from it: a quarter. Below that we are not sending, or not much,
/// and what is left is not ours to explain.
const SENDING: f64 = 0.25;

/// The retimed taps' output, kept for the interpolator: 32 taps, one more
/// either side for the two half-sample points the loop's slope is taken
/// between, and one for rounding to the next sample.
const RING: usize = 2 * HALF + 2;

/// Reference kept beyond the taps while following, for the jump search: a
/// window and its reach either side, the interpolator's width, and a jump's
/// worth of headroom so that a jump is never taken to a delay whose samples
/// have been let go.
const HISTORY_SPARE: usize = SEARCH_WINDOW + 2 * SEARCH_REACH + 2 * HALF + 2;

/// One run of taps, and how far back from the present it begins.
#[derive(Debug, Clone)]
struct Segment {
    offset: usize,
    taps: Vec<f64>,
    /// Energy currently inside this run, kept exactly rather than averaged.
    energy: f64,
}

impl Segment {
    fn new(offset: usize, taps: usize) -> Self {
        Self {
            offset,
            taps: vec![0.0; taps],
            energy: 0.0,
        }
    }

    /// How far back the last of these taps reaches.
    fn end(&self) -> usize {
        self.offset + self.taps.len()
    }

    /// The part of the echo this run accounts for.
    fn echo(&self, history: &VecDeque<f64>) -> f64 {
        self.taps
            .iter()
            .enumerate()
            .map(|(i, t)| t * history[self.offset + i])
            .sum()
    }

    /// Take in the sample that has just entered the window and let go of the
    /// one that has just left it, so the energy stays exact.
    fn shift(&mut self, history: &VecDeque<f64>) {
        let entering = history[self.offset];
        let leaving = history[self.end()];
        self.energy += entering * entering - leaving * leaving;
        self.energy = self.energy.max(0.0);
    }

    fn adapt(&mut self, history: &VecDeque<f64>, gain: f64) {
        for (i, tap) in self.taps.iter_mut().enumerate() {
            *tap += gain * history[self.offset + i];
        }
    }

    /// Count the energy from scratch, for when the window has just been placed
    /// somewhere it has never been.
    fn recount(&mut self, history: &VecDeque<f64>) {
        self.energy = (self.offset..self.end())
            .map(|i| history[i] * history[i])
            .sum();
    }

    /// The first of these taps that follows drift, as an index into them:
    /// all of them or none.
    ///
    /// A run is one filter, learned whole, and least mean squares on a
    /// band-limited reference spreads what it learns across all of it. Split
    /// one and retime half, and the two halves pull apart as the delay
    /// moves. The near run of a cable canceller, which has nothing to model,
    /// learned misadjustment in two parts 36 and 32 dB down that largely
    /// cancelled each other; retimed from lag 17 on, they stopped cancelling,
    /// and cost 2 dB on a 20 ppm cable in a minute. So the near run, which
    /// starts at the hybrid, stays as trained, and a run that starts where a
    /// sound card's echo can be follows the drift whole.
    fn first_retimed(&self) -> usize {
        if self.offset >= FIRST_RETIMED {
            0
        } else {
            self.taps.len()
        }
    }

    /// The first retimed tap that can be read `shift` samples from its own
    /// lag without reading the future. The ones before it have been carried
    /// inside the interpolator's reach by an echo arriving earlier than it
    /// was learned, and read nothing.
    fn first_readable(&self, shift: i64) -> usize {
        let past = (-shift - self.offset as i64).max(0) as usize;
        self.first_retimed().max(past).min(self.taps.len())
    }

    /// The taps that stay where training put them, applied to the reference.
    fn unretimed_echo(&self, history: &VecDeque<f64>) -> f64 {
        (0..self.first_retimed())
            .map(|i| self.taps[i] * history[self.offset + i])
            .sum()
    }

    /// The retimed taps applied to the reference as it was `shift` samples
    /// behind their own lags, `from` samples ago.
    fn retimed_echo(&self, history: &VecDeque<f64>, from: usize, shift: i64) -> f64 {
        let start = self.offset as i64 + shift + from as i64;
        (self.first_readable(shift)..self.taps.len())
            .map(|i| self.taps[i] * history[(start + i as i64) as usize])
            .sum()
    }
}

/// The interpolator, one row of 32 taps for each of [`PHASES`] fractions.
///
/// Row `p` reads the point `p / PHASES` of a sample further back than the
/// sample its sixteenth tap sits on. Each row is normalised to unit gain,
/// which keeps the level exactly where it was whatever fraction is asked for.
fn interpolator() -> &'static [[f64; 2 * HALF]] {
    static TABLE: OnceLock<Vec<[f64; 2 * HALF]>> = OnceLock::new();
    TABLE.get_or_init(|| {
        (0..PHASES)
            .map(|p| kaiser_sinc(p as f64 / PHASES as f64))
            .collect()
    })
}

/// The transform a network search correlates with, made once.
fn network_fft() -> &'static Fft {
    static FFT: OnceLock<Fft> = OnceLock::new();
    FFT.get_or_init(|| Fft::new(NETWORK_FFT))
}

/// The same for a search over more than a second (see [`NETWORK_LONG`]).
fn network_long_fft() -> &'static Fft {
    static FFT: OnceLock<Fft> = OnceLock::new();
    FFT.get_or_init(|| Fft::new(NETWORK_LONG_FFT))
}

fn kaiser_sinc(fraction: f64) -> [f64; 2 * HALF] {
    let mut row = [0.0; 2 * HALF];
    if fraction == 0.0 {
        // Exactly the sample, and nothing of its neighbours: a delay that
        // has not moved reads the reference exactly as the plain taps do.
        row[HALF - 1] = 1.0;
        return row;
    }
    let edge = bessel_i0(KAISER);
    for (j, weight) in row.iter_mut().enumerate() {
        // How far this tap's sample is from the point, in samples.
        let t = j as f64 - (HALF - 1) as f64 - fraction;
        let r = t / HALF as f64;
        let window = bessel_i0(KAISER * (1.0 - r * r).max(0.0).sqrt()) / edge;
        *weight = (PI * t).sin() / (PI * t) * window;
    }
    let sum: f64 = row.iter().sum();
    row.iter_mut().for_each(|w| *w /= sum);
    row
}

/// Zeroth-order modified Bessel function of the first kind, for Kaiser's
/// window. The series converges fast for the arguments a window produces.
fn bessel_i0(x: f64) -> f64 {
    let half = x / 2.0;
    let mut term = 1.0;
    let mut sum = 1.0;
    for k in 1..64 {
        let ratio = half / f64::from(k);
        term *= ratio * ratio;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// Where in the ring of retimed output to read a delay `fraction` samples
/// past the whole part, which lies within a sample either way: the ring
/// entry the interpolator starts at, and the row of the table to use.
fn place(fraction: f64) -> (usize, usize) {
    let whole = fraction.floor();
    let mut phase = ((fraction - whole) * PHASES as f64).round() as usize;
    let mut first = (whole as i64 + 1) as usize;
    if phase == PHASES {
        phase = 0;
        first += 1;
    }
    (first, phase)
}

/// The retimed output `fraction` of a sample past the whole delay.
fn interpolate(ring: &VecDeque<f64>, fraction: f64) -> f64 {
    let (first, phase) = place(fraction);
    interpolator()[phase]
        .iter()
        .enumerate()
        .map(|(j, w)| w * ring[first + j])
        .sum()
}

/// Everything the canceller needs to follow an echo that moves.
///
/// The echo moves as a whole: every reflection behind the sound card is
/// behind the same two clocks. So the retimed taps share one delay, a whole
/// number of samples and a fraction, and one loop moves it.
///
/// Sharing one delay is also what makes it cheap. With the taps still, the
/// retimed part is one filter, and a filter and a delay commute: rather than
/// interpolate the reference at every tap, the canceller runs the taps over
/// the reference as it stands and interpolates their output, once. The ring
/// holds that output, computed as far ahead as the taps' own lags allow,
/// which is what the interpolator's look-ahead is paid from.
#[derive(Debug, Clone)]
struct Drift {
    /// The delay beyond the taps' own lags: whole samples, and a fraction
    /// between minus and plus a half.
    whole: i64,
    fraction: f64,
    /// Samples of delay gained per sample: the loop's integrator, and the
    /// difference between the two clocks.
    rate: f64,
    /// Updates still to make at 8 Hz and at 1.5 Hz before the loop settles
    /// at 0.25 Hz, and still to make with the delay alone at 1.5 Hz after a
    /// jump.
    fast: u32,
    slow: u32,
    realigning: u32,
    /// Samples still to spend measuring before acting, and what was left
    /// over them, for the steady meter's first value.
    warming: u32,
    warm_sum: f64,
    /// What is left, over 5 ms and over 125 ms. The steady one stands still
    /// while held, so that it still says what normal was.
    quick: f64,
    steady: f64,
    /// The echo estimate's slope along the delay, over 5 ms: what the loop's
    /// error is divided by, so that it reads in samples.
    slope: f64,
    /// The echo estimate over 125 ms and over 5 ms, and what arrives over
    /// 125 ms, for whether there is anything to follow and whether we are
    /// sending it now.
    echo: f64,
    echo_now: f64,
    heard: f64,
    /// The delay and rate as they were the last time what was left was no
    /// worse than steady, and how long ago that was: what a hold goes back
    /// to, and a jump is measured from.
    before: (i64, f64, f64),
    since_before: u32,
    /// Samples held, while held.
    held: Option<usize>,
    jumps: u32,
    /// The retimed taps' output, newest first. See [`RING`].
    ring: VecDeque<f64>,
    /// Whether the ring was computed from other taps or another whole delay
    /// than the ones there are now, and wants computing again.
    stale: bool,
    /// What the retimed taps have had to explain: what arrived, less what
    /// the unretimed ones took out. Newest first, a search window's worth.
    recent: VecDeque<f64>,
    /// Each retimed tap's own interpolated reference, while the taps learn.
    scratch: Vec<f64>,
    /// The rate is held at nothing: see [`EchoCanceller::hold_drift_rate`].
    rate_held: bool,
    /// Present with the rate held: see [`NetworkGain`].
    network: Option<NetworkGain>,
}

impl Drift {
    fn new() -> Self {
        Self {
            rate_held: false,
            network: None,
            whole: 0,
            fraction: 0.0,
            rate: 0.0,
            fast: FAST_AT_FIRST,
            slow: SLOW_AT_FIRST,
            realigning: 0,
            warming: WARM,
            warm_sum: 0.0,
            quick: 0.0,
            steady: 0.0,
            slope: 0.0,
            echo: 0.0,
            echo_now: 0.0,
            heard: 0.0,
            before: (0, 0.0, 0.0),
            since_before: 0,
            held: None,
            jumps: 0,
            ring: VecDeque::from(vec![0.0; RING]),
            stale: true,
            recent: VecDeque::from(vec![0.0; SEARCH_WINDOW]),
            scratch: Vec::new(),
        }
    }

    /// Reference to keep beyond the taps and the delay, for a search.
    fn spare(&self) -> usize {
        if self.network.is_some() {
            HISTORY_SPARE.max(NETWORK_LONG + 2 * NETWORK_REACH + 2)
        } else {
            HISTORY_SPARE
        }
    }

    /// How far the retimed taps read behind their own lags, in whole samples
    /// and less the interpolator's look-ahead.
    fn shift(&self) -> i64 {
        self.whole - HALF as i64
    }

    /// Take a whole sample off the fraction, or put one on, whenever it
    /// passes a half.
    fn wrap(&mut self) {
        let was = self.whole;
        while self.fraction >= 0.5 {
            self.fraction -= 1.0;
            self.whole += 1;
        }
        while self.fraction < -0.5 {
            self.fraction += 1.0;
            self.whole -= 1;
        }
        if self.whole != was {
            self.stale = true;
        }
    }

    fn remember(&mut self) {
        self.before = (self.whole, self.fraction, self.rate);
        self.since_before = 0;
    }

    /// Back to the delay as it was the last time nothing was wrong, carried
    /// forward at the rate it had then.
    fn go_back(&mut self) {
        let (whole, fraction, rate) = self.before;
        let was = self.whole;
        self.whole = whole;
        self.fraction = fraction + rate * f64::from(self.since_before);
        self.rate = rate;
        if self.whole != was {
            self.stale = true;
        }
        self.wrap();
        self.remember();
    }

    /// Take in one sample's worth of what the canceller did, and move the
    /// delay if there is reason to. True when it is time to look for a jump.
    fn observe(&mut self, left: f64, estimate: f64, slope: f64, received: f64) -> bool {
        let e2 = left * left;
        self.heard += STEADY * (received * received - self.heard);
        self.echo += STEADY * (estimate * estimate - self.echo);
        self.echo_now += QUICK * (estimate * estimate - self.echo_now);
        self.slope += QUICK * (slope * slope - self.slope);
        self.quick += QUICK * (e2 - self.quick);
        self.since_before = self.since_before.saturating_add(1);
        self.coast();

        if self.warming > 0 {
            self.warming -= 1;
            self.warm_sum += e2;
            if self.warming == 0 {
                self.steady = self.warm_sum / f64::from(WARM);
                self.quick = self.steady;
                self.remember();
            }
            return false;
        }

        let worse = self.quick > WORSE * self.steady;
        match self.held {
            Some(held) if held >= HELD_BEFORE_SEARCH => {
                // Believed, and gathering the window, which began with the
                // hold: what was left rose after the fault, so everything
                // since is after it.
                self.held = Some(held + 1);
                return held + 1 >= SEARCH_WINDOW;
            }
            Some(held) if worse => {
                self.held = Some(held + 1);
                if held + 1 == HELD_BEFORE_SEARCH {
                    // Something moved faster than any clock drifts, and has
                    // stayed moved. Whatever the loop did while what was left
                    // rose, it did on a signal that had stopped meaning what
                    // it meant, so it is undone.
                    self.go_back();
                }
                return false;
            }
            // What is left has gone back to normal before the hold was
            // believed: the far end, louder for a moment, and nothing moved.
            Some(_) => self.held = None,
            None => {}
        }

        self.steady += STEADY * (e2 - self.steady);
        if self.quick <= self.steady {
            self.remember();
        }
        // Whether there is an echo here the loop can hear. Against what is
        // heard, there has to be one at all; against what is left, it has to
        // be loud enough that the loop's reading of it is not mostly the far
        // end, or the loop wanders off on noise with nothing to pull it back.
        let followable = self.echo >= AUDIBLE * self.heard && self.echo >= HEARABLE * self.steady;
        if followable && worse {
            self.held = Some(0);
            return false;
        }
        if followable && self.echo_now >= SENDING * self.echo {
            // What is left is the far end, plus the echo's slope times however
            // far out the delay is. Its correlation with the slope, divided by
            // the slope's own power, is that distance in samples.
            let error = -left * slope / (self.slope + FLOOR);
            // 8 Hz only while the line is still ours: once the far end talks
            // over the echo, a loop that wide takes enough of it in to put
            // the rate tens of ppm out, and the delay carries whatever rate
            // it has across any silence. On a 5 ppm cable the answering
            // modem's R1 was read as 5.2 ppm alone on the line; the calling
            // modem's S over the rest of the fast gear made it 75, and the
            // 2 s the answering modem is silent for after R1 put its echo 2.3
            // samples out.
            if self.steady > OURS * self.echo {
                self.fast = 0;
            }
            let (mut kp, ki) = if self.fast > 0 {
                self.fast -= 1;
                FAST
            } else if self.slow > 0 {
                self.slow -= 1;
                SLOW
            } else {
                SLOWEST
            };
            if self.realigning > 0 {
                self.realigning -= 1;
                kp = kp.max(SLOW.0);
            }
            if !self.rate_held {
                self.rate = (self.rate + ki * error).clamp(-MOST_DRIFT, MOST_DRIFT);
            }
            self.fraction += kp * error;
            self.wrap();
        }
        false
    }

    /// Move the delay on by the rate it has. The clocks do not stop for
    /// anything the loop is waiting for: not a hold, not the far end going
    /// quiet, and not the taps learning again.
    fn coast(&mut self) {
        self.fraction += self.rate;
        self.wrap();
    }
}

/// Samples the network echo's gain is measured over: a tenth of a second.
/// Its echo is 18 dB under the far end on a SIP trunk, and over this many
/// samples the measurement still stands five times its noise when the echo
/// the taps expect has gone.
const NETWORK_WINDOW: usize = 1_600;

/// How far a measurement must be from the gain in use to count against it.
///
/// One measurement has noise of 0.15 to 0.2 with the far end talking 16 dB
/// over the echo, and more in V.34's phase 4, where MP repeats. A gain that
/// moved by each measurement carried that noise into what it left: at
/// V.34's 33 600 bit/s, signal to noise fell from 53 dB to between 28 and
/// 48. An echo that has gone reads about one off.
const NETWORK_OFF: f64 = 0.5;

/// Measurements in a row, all off the same way, before the gain moves.
const NETWORK_AGREE: u32 = 4;

/// The most measurements the gain is read over at once: 1.6 s.
///
/// A measurement's noise is the far end against the echo estimate. On
/// NIST's line the echo was 18 dB under the far end, and four
/// measurements were enough. On a V.34 call over a SIP trunk
/// (live-1795942607) it was 25 dB under, a measurement had noise of 0.7,
/// and four in a row came out half a gain off by chance every few seconds:
/// the gain went 0, 1.5, 0.56, 1.45, 0.48 and on with the echo as steady as
/// it was in training, and the far end came in at 28 dB where it had been
/// at 34. So the gain is read over the newest [`NETWORK_AGREE`], twice
/// that, or this many measurements, the fewest that can tell, and only
/// moves when they put the echo [`NETWORK_SIGMAS`] times their own noise
/// away from it. Only those three, as each length tried is one more chance
/// for noise to pass.
const NETWORK_LONGEST: usize = 16;

/// How many times its own noise a reading over several measurements must be
/// away from the gain in use for the gain to move.
const NETWORK_SIGMAS: f64 = 4.0;

/// How much noisier a measurement is than the far end's power over the
/// estimate's would make it, were both white: the two are band-limited, so
/// fewer of their samples are independent than there are samples. On
/// live-1795942607 the spread of the measurements was 1.8 times what their
/// powers predict, and neighbouring measurements were correlated by 0.28,
/// which makes a reading over several of them a quarter noisier again.
const NETWORK_COLOUR: f64 = 2.2;

/// A new gain this close to nothing or to one is taken as that.
const NETWORK_SNAP: f64 = 0.25;

/// The longest a search for a network echo that has moved looks at: one
/// second.
///
/// The far end can talk 23 dB over a network echo. When the echo moves,
/// what is left grows by twice its power, 1 % of the far end, and the jump
/// search that a rise in what is left starts never starts. The gain's
/// readings see it at once: an echo that has moved is not where the taps
/// read it, and the reading falls by the whole gain. So the first reading
/// off that way starts a search, over what arrived from the start of that
/// reading on.
///
/// What the right shift explains grows with the window, and what the wrong
/// ones explain by chance does not. Over a second, on two of these modems
/// with the echo 21 dB under the far end, the right shift explained 80 to
/// 300 times the median shift.
const NETWORK_SEARCH: usize = 16_000;

/// The longest a search looks at when the echo is too weak for a second to
/// tell where it is: four seconds.
///
/// What the right shift explains over the others grows with the window and
/// with the echo's power against the far end's. A second is enough with the
/// echo 21 dB under the far end. On two V.34 calls over a SIP trunk
/// (live-1796034486 and live-1796037102) this end sent 10 dB lower, the echo
/// was that much weaker, and a reading had noise of 2.6 where the other
/// calls had 0.8. The echo moved by 160 samples, the searches saw the new
/// place stand 23 to 30 times over the median, among chance shifts that
/// stood as far, and the far end came in at 28 dB where it had been at 33
/// until the call retrained or slowed down. Four times the window gives the
/// right shift four times the standing, and chance none.
const NETWORK_LONG: usize = 64_000;

/// Past a second, a search every half second.
const NETWORK_LONG_STEP: usize = 8_000;

/// The noise of one reading (see [`NetworkGain`]) past which a second cannot
/// tell, and the search goes on to [`NETWORK_LONG`]. Then no window under a
/// second is believed: at that noise such a window measures the echo's gain
/// to no better than one either way, and a wrong shift passes as often as
/// the right one. With the echo 18 to 25 dB under the far end a reading had
/// noise of 0.15 to 0.8.
const NETWORK_NOISY: f64 = 1.2;

/// With an echo that weak, the shortest window believed, how many times
/// more than the median shift the best must explain, and how many times
/// more than the shift the taps read the echo at now.
///
/// Chance stands higher over a long window of a band-limited signal than
/// [`NETWORK_STANDS`] allows for, and on the live calls the right shift
/// stood no higher than the best of chance: 30 to 47 times over the median
/// from two seconds on, with chance shifts at 25 to 36. What told them apart
/// was the place the echo had left. The right shift explained 17 to 50
/// times what that place did, and more when it explained nothing. On a line
/// model with the echo 31 dB under the far end and still, two searches in a
/// row found the same wrong whole packet standing 24 times over the median,
/// and the canceller went there: it explained 5 and 8 times what the echo's
/// own place did.
const NETWORK_LONG_LEAST: usize = 32_000;
const NETWORK_LONG_STANDS: f64 = 25.0;
const NETWORK_LONG_OVER: f64 = 12.0;

/// The transform a search over [`NETWORK_LONG`] correlates with.
const NETWORK_LONG_FFT: usize = 131_072;

/// The shortest window searched: 0.3 s. V.32bis renegotiates down after
/// about a second of errors, so the search may not wait for a whole second.
/// A search that finds nothing is made again every tenth of a second over a
/// longer window, up to [`NETWORK_SEARCH`].
const NETWORK_FIRST: usize = 4_800;

/// Furthest a network echo is looked for, either way: 100 ms. On live calls
/// to NIST over SIP, the echo moved by 10, 20 and 50 ms in data.
const NETWORK_REACH: usize = 1_600;

/// The transform the search correlates with: the next power of two over a
/// search and its reach either way.
const NETWORK_FFT: usize = 32_768;

/// How many times more the best shift must explain than the median shift.
const NETWORK_STANDS: f64 = 20.0;

/// How many times more the best shift must explain than the best shift
/// away from it (see [`NETWORK_APART`]).
///
/// Chance makes one shift of three thousand stand far over the median, but
/// seldom twice over all the others. With the echo 21 dB under the far end,
/// the right shift was clear by 1.5 to 3.5 after a second, and chance mostly
/// by 1.0 to 1.4.
const NETWORK_CLEAR: f64 = 2.0;

/// The same, among the shifts near whole packets (see [`NETWORK_PACKET`]).
const NETWORK_CLEAR_PACKET: f64 = 1.5;

/// How many times more a shift away from whole packets may explain than the
/// best shift near them, for the one near them still to be believed.
///
/// The shifts near whole packets are a guess at where a jitter buffer puts
/// the echo, and they break a tie. They may not outvote a clearly better
/// shift elsewhere. On a V.34 call over a SIP trunk (live-1795936286), the
/// best whole packet stood 25 times over the median at 1278 samples and was
/// clear of the other packets by 3.2, while the echo was in fact at -364,
/// which stood 51 times over: the canceller jumped to the packet, and the
/// echo came back 22 dB under the far end for the rest of the call. Where
/// the jumps were right, both searches found the same shift.
const NETWORK_PACKET_OUTVOTED: f64 = 1.5;

/// Most the shift the taps read the echo at may explain, over the median,
/// for the echo to count as gone from there. Before the right jumps it
/// explained 0 to 5 times the median. Before the wrong ones, with the echo
/// still there and weak for a moment, it explained 9 to 16 times.
const NETWORK_GONE: f64 = 8.0;

/// Shifts this close to the best are part of the same peak: 2 ms.
const NETWORK_APART: usize = 32;

/// A jitter buffer moves what passes through it by whole packets, and the
/// live steps were whole multiples of 10 ms: 159, 317 and 800 samples. So
/// the search also looks only near those multiples, [`NETWORK_SLACK`]
/// samples either way. Chance has 20 times fewer shifts to choose from
/// there, so the right one is clear of the others sooner.
const NETWORK_PACKET: usize = 160;

/// Shifts this close to another are the same shift: within the peak of a
/// band-limited signal, and of a delay with a fraction in it.
const NETWORK_SLACK: i64 = 3;

/// What a network search found at its best shift. See
/// [`EchoCanceller::search_network`].
#[derive(Debug, Clone, Copy)]
struct Verdict {
    shift: i64,
    stands: f64,
    clear: f64,
    gain: f64,
}

impl Verdict {
    /// Whether this could be where the echo went: a move, clear by `clear`
    /// of the others, and an echo about as loud as the taps expect.
    ///
    /// `spread` is how far the gain's own noise may put it over that: none
    /// with an echo a second can tell.
    fn possible(&self, clear: f64, spread: f64) -> bool {
        self.shift.abs() > NETWORK_SLACK
            && self.stands > NETWORK_STANDS
            && self.clear > clear
            && (0.5..=1.5 + spread).contains(&self.gain)
    }
}

/// With the gain at nothing, how often the echo is looked for anyway: every
/// four seconds. A search can miss, and an echo that a network canceller
/// took out can come back somewhere else.
const NETWORK_RETRY: usize = 64_000;

/// The network echo's gain: how much of what the taps learned is on the line
/// now.
///
/// On a SIP trunk to NIST's time service the echo of this end was 18 dB
/// under the far end while the far end was silent, and gone once it talked:
/// what was left then held minus the estimate, whole. Something in the
/// network takes it out in double talk (an echo canceller of its own, left
/// on by a plain answer tone), and taps held from training put back an echo
/// that is not there. The far end's second training sequence came in at
/// 16.2 dB through them and at 18.9 dB without.
///
/// What is left holds the far end and the echo less the estimate. If the
/// echo is `g` times the estimate, what is left set against the estimate,
/// over the estimate's power, reads `g` less the gain in use; the far end,
/// which has nothing to do with this end's signal, adds only noise. That
/// reading is taken a tenth of a second at a time. The gain holds still
/// until the newest readings, together, put the echo more than
/// [`NETWORK_OFF`] from it and well clear of their own noise (see
/// [`NETWORK_LONGEST`]), and then goes to what they read. With the echo 18
/// dB under the far end it so changes in 0.4 s when the echo goes or comes
/// back; 25 dB under, in 1.6 s; and not for the noise of the far end.
///
/// An echo that moves reads as gone, too. So a reading that puts the echo
/// under the gain also starts a search for it elsewhere: see
/// [`EchoCanceller::search_network`].
#[derive(Debug, Clone)]
struct NetworkGain {
    gain: f64,
    score: f64,
    power: f64,
    count: usize,
    /// What is left, squared, over the measurement now running: the far end,
    /// mostly, which is the measurement's noise.
    left_power: f64,
    /// The newest measurements, newest last: what is left set against the
    /// estimate, the estimate's power, and what was left's power, each
    /// summed over one.
    recent: VecDeque<(f64, f64, f64)>,
    /// Readings in a row that are off the same way.
    agree: u32,
    /// Which way they are off: up when the echo is more than the gain.
    up: bool,
    /// Samples gathered since the echo seemed to move, while it is looked
    /// for elsewhere.
    gathering: Option<usize>,
    /// Where the last search of this gathering found the echo could be. A
    /// shift is believed only when two searches in a row find it: the right
    /// shift stays where it is as the window grows, and chance moves.
    candidate: Option<i64>,
    /// Whether this search has started again on a second reading in a row.
    restarted: bool,
    /// Samples with the gain at nothing since the echo was last looked for.
    idle: usize,
    /// What the network echo's taps have had to explain: what arrived, less
    /// what the near taps took out. Newest first, the longest search's worth.
    heard: VecDeque<f64>,
    /// The noise of the last reading: the far end against the estimate.
    noise: f64,
    /// Neither read nor searched for now (see
    /// [`EchoCanceller::hold_network_search`]).
    held: bool,
}

impl NetworkGain {
    fn new() -> Self {
        Self {
            gain: 1.0,
            score: 0.0,
            power: 0.0,
            count: 0,
            left_power: 0.0,
            recent: VecDeque::with_capacity(NETWORK_LONGEST),
            agree: 0,
            up: false,
            gathering: None,
            candidate: None,
            restarted: false,
            idle: 0,
            heard: VecDeque::from(vec![0.0; NETWORK_LONG]),
            noise: 0.0,
            held: false,
        }
    }

    /// Whether the echo is too weak for a second's search to tell where it
    /// is (see [`NETWORK_NOISY`]).
    fn noisy(&self) -> bool {
        self.noise > NETWORK_NOISY
    }

    /// A gain read from the line, as the gain to use: the echo is on or
    /// off, as a rule, and a reading has noise of its own.
    fn snap(reading: f64) -> f64 {
        if reading < NETWORK_SNAP {
            0.0
        } else if (reading - 1.0).abs() < NETWORK_SNAP {
            1.0
        } else {
            reading.min(1.5)
        }
    }

    /// One sample of what is left and of the estimate, before the gain, and
    /// of what the taps have to explain. When it is time to look for the
    /// echo somewhere else, how many samples back to look over.
    fn feed(&mut self, left: f64, estimate: f64, heard: f64) -> Option<usize> {
        self.heard.pop_back();
        self.heard.push_front(heard);
        if self.held {
            // Nothing gathered, and no reading: both begin again after.
            self.gathering = None;
            self.candidate = None;
            self.idle = 0;
            (self.score, self.power, self.left_power, self.count) = (0.0, 0.0, 0.0, 0);
            return None;
        }
        let look = match self.gathering.as_mut() {
            Some(gathered) => {
                *gathered += 1;
                let window = *gathered;
                let longest = if self.noise > NETWORK_NOISY { NETWORK_LONG } else { NETWORK_SEARCH };
                // A long search that ends with somewhere the echo could be
                // looks twice more, over the newest of what arrived: a
                // shift is believed only when two searches find it, and the
                // next long search is four seconds away. One that ends with
                // nowhere stops there (see `search_network`).
                let last = if longest == NETWORK_LONG { longest + 2 * NETWORK_LONG_STEP } else { longest };
                if window >= last {
                    self.gathering = None;
                }
                let due = if window <= NETWORK_SEARCH {
                    window >= NETWORK_FIRST && (window - NETWORK_FIRST).is_multiple_of(NETWORK_WINDOW)
                } else {
                    (window - NETWORK_SEARCH).is_multiple_of(NETWORK_LONG_STEP)
                };
                (due || window >= last).then_some(window.min(longest))
            }
            None if self.gain == 0.0 => {
                self.idle += 1;
                if self.idle >= NETWORK_RETRY {
                    // Two searches, over the last 0.9 s and the last second.
                    self.begin(NETWORK_SEARCH - 2 * NETWORK_WINDOW);
                }
                None
            }
            None => None,
        };
        self.measure(left, estimate);
        look
    }

    /// Start to look for the echo elsewhere, over what arrived from
    /// `gathered` samples ago on.
    fn begin(&mut self, gathered: usize) {
        self.gathering = Some(gathered);
        self.candidate = None;
        self.idle = 0;
    }

    /// The gain the newest measurements call for, if they can tell: read over
    /// the fewest of them, of [`NETWORK_AGREE`], twice and four times that,
    /// that put the echo more
    /// than [`NETWORK_OFF`] and [`NETWORK_SIGMAS`] times their noise away
    /// from the gain in use.
    fn read_gain(&self) -> Option<f64> {
        let (mut score, mut power, mut left) = (0.0, 0.0, 0.0);
        for (n, &(s, p, l)) in self.recent.iter().rev().enumerate() {
            (score, power, left) = (score + s, power + p, left + l);
            let tried = (n + 1) / NETWORK_AGREE as usize;
            if (n + 1) % NETWORK_AGREE as usize != 0 || !tried.is_power_of_two() || power <= 1e-12 {
                continue;
            }
            let off = score / power;
            let samples = ((n + 1) * NETWORK_WINDOW) as f64;
            let noise = NETWORK_COLOUR * (left / samples / power).sqrt();
            if off.abs() > NETWORK_OFF && off.abs() > NETWORK_SIGMAS * noise {
                return Some(Self::snap(self.gain + off));
            }
        }
        None
    }

    fn measure(&mut self, left: f64, estimate: f64) {
        self.score += left * estimate;
        self.power += estimate * estimate;
        self.left_power += left * left;
        self.count += 1;
        if self.count < NETWORK_WINDOW {
            return;
        }
        if self.recent.len() == NETWORK_LONGEST {
            self.recent.pop_front();
        }
        self.recent.push_back((self.score, self.power, self.left_power));
        if self.power > 1e-12 {
            let off = self.score / self.power;
            let noise = NETWORK_COLOUR * (self.left_power / NETWORK_WINDOW as f64 / self.power).sqrt();
            self.noise = noise;
            if std::env::var_os("ECHO_NET_TRACE").is_some() {
                eprintln!(
                    "echo net: reading off {off:+.2}, gain {:.2}, noise {noise:.2}, agree {}, gathering {:?}",
                    self.gain, self.agree, self.gathering
                );
            }
            if off.abs() > NETWORK_OFF {
                let up = off > 0.0;
                if self.agree == 0 || up != self.up {
                    (self.agree, self.up) = (0, up);
                }
                self.agree += 1;
                // Less echo than the taps expect: it went, or it moved.
                //
                // A second reading in a row starts the search again from the
                // first reading, if the search began on a chance reading
                // before that. Only once in a search: once the gain has come
                // down part of the way, chance makes two more such readings,
                // and each start again threw away what had been found.
                if !up && self.gain > 0.0 {
                    match self.gathering {
                        None => {
                            self.begin(NETWORK_WINDOW);
                            self.restarted = self.agree >= 2;
                        }
                        Some(gathered) if self.agree == 2 && !self.restarted => {
                            if gathered > 2 * NETWORK_WINDOW {
                                self.begin(2 * NETWORK_WINDOW);
                            }
                            self.restarted = true;
                        }
                        Some(_) => {}
                    }
                }
            } else {
                self.agree = 0;
            }
            if let Some(gain) = self.read_gain() {
                // Moved, or left where it was by the snap: either way the
                // measurements behind it are spent.
                if gain != self.gain {
                    self.gain = gain;
                }
                self.recent.clear();
                self.agree = 0;
            }
        }
        self.score = 0.0;
        self.power = 0.0;
        self.left_power = 0.0;
        self.count = 0;
    }
}

/// When a canceller does its work.
///
/// The canceller costs a multiplication for each tap for each sample, and
/// more while it follows drift. On a line with no echo, or with an echo far
/// below the far end's signal, that work changes nothing the receiver can
/// measure. A slow computer has a better use for the time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EchoUse {
    /// Never. What arrives is passed on as it arrived, and the taps learn
    /// nothing.
    Never,
    /// While the echo matters. The canceller trains as usual. After the
    /// training, it rests when its estimate of the echo is this many decibels
    /// or more below what is left of the line, and it stays at rest until the
    /// next training.
    Above(f64),
    /// Always. This is the canceller as it was before it could rest.
    Always,
}

/// The default floor for [`EchoUse::Above`], in decibels.
///
/// An echo this far below the far end's signal is noise below what a G.711
/// path adds (about 38 dB), and below what the densest V.34 constellation
/// needs. At 45 dB it adds less than a decibel to a 38 dB noise floor.
pub const QUIET_ECHO_DB: f64 = 45.0;

/// Samples in one look at how loud the echo estimate is.
const REST_LOOK: usize = 2048;

/// Looks in a row that must find the echo quiet before the canceller rests.
const REST_LOOKS: u32 = 3;

/// The sums of one look: what went out and what was left.
#[derive(Debug, Clone, Copy, Default)]
struct Look {
    sent: f64,
    left: f64,
    count: usize,
    quiet: u32,
}

/// Adaptive canceller for a modem's own echo.
///
/// Adapts by normalised least mean squares: each sample, the taps move along
/// the reference in proportion to what is left over. Normalising by the power
/// of the reference is what makes the step size mean the same thing at every
/// signal level, so one setting works on a loud line and a quiet one.
///
/// The taps come in two runs rather than one. The hybrid's reflection arrives
/// at once and is modelled from the first sample; the network's arrives from
/// wherever the line changes impedance, which on a long connection is tens of
/// milliseconds later, with nothing whatever in between. Spanning both with
/// one continuous filter would mean carrying a thousand taps to model two
/// hundred, and paying for the empty ones twice: once in arithmetic, and once
/// in the adaptation noise every idle tap adds to the residue. Least mean
/// squares also converges more slowly the more taps it carries, and the
/// training segment it has to converge inside is fixed.
#[derive(Debug, Clone)]
pub struct EchoCanceller {
    /// The hybrid's own reflection, which comes back immediately.
    near: Segment,
    /// The network's, placed once something has worked out where it is.
    far: Option<Segment>,
    /// What we transmitted, most recent first, one longer than the taps reach
    /// so that each run can see the sample falling out of its far end.
    history: VecDeque<f64>,
    step: f64,
    adapting: bool,
    /// Running powers of what arrived and what is left, for the return loss.
    heard: f64,
    residue: f64,
    /// Present only while following drift. Without it the canceller is
    /// exactly what it was before it could.
    drift: Option<Box<Drift>>,
    /// When the canceller works, and whether it rests now.
    usage: EchoUse,
    resting: bool,
    /// Set while the reference went by with the taps at rest: the energy
    /// under each run is then out of date.
    cold: bool,
    look: Look,
}

impl EchoCanceller {
    /// `taps` should span the near echo in samples.
    ///
    /// Too short and the tail it cannot reach is left uncancelled; too long
    /// and every extra tap adds its own adaptation noise while modelling
    /// nothing. The near echo of a hybrid arrives within a millisecond or two,
    /// and that is all this is for: a network reflection is a long way behind
    /// it and belongs to [`watch_far_echo`](Self::watch_far_echo).
    ///
    /// `step` between 0 and 2 is stable, but only in theory and only without
    /// noise. Something around a tenth converges in a few thousand samples and
    /// leaves the taps quiet once it has.
    pub fn new(taps: usize, step: f64) -> Self {
        Self {
            near: Segment::new(0, taps),
            far: None,
            history: VecDeque::from(vec![0.0; taps + 1]),
            step,
            adapting: true,
            heard: 0.0,
            residue: 0.0,
            drift: None,
            usage: EchoUse::Always,
            resting: false,
            cold: false,
            look: Look::default(),
        }
    }

    /// Set when the canceller works. See [`EchoUse`].
    ///
    /// A new canceller works always. A change wakes a canceller that rests.
    pub fn set_use(&mut self, usage: EchoUse) {
        if usage != self.usage {
            self.usage = usage;
            self.resting = false;
            self.look = Look::default();
        }
    }

    pub fn echo_use(&self) -> EchoUse {
        self.usage
    }

    /// Whether the canceller passes the line on as it arrives: it is set to
    /// [`EchoUse::Never`], or it found the echo below its floor.
    pub fn is_resting(&self) -> bool {
        self.usage == EchoUse::Never || self.resting
    }

    /// Put a second run of taps `delay` samples back, for a reflection that
    /// arrives from further away than the near ones reach.
    ///
    /// The delay has to come from somewhere, and a modem has two ways of
    /// getting it. V.32's start-up measures the round trip outright (5.4), and
    /// nothing can return later than that. Within that bound the reflection
    /// can be found by [`EchoFinder`], which is the more useful of the two
    /// because a bound is not an address.
    ///
    /// Anything already learned about the near echo is kept.
    ///
    /// While following drift, `delay` is where the reflection is now, as a
    /// finder measures it, and the run goes where the retimed taps will meet
    /// it: the whole samples the echo has drifted by come off.
    pub fn watch_far_echo(&mut self, delay: usize, taps: usize) {
        let delay = match &self.drift {
            Some(drift) => (delay as i64 - drift.whole).max(self.near.end() as i64) as usize,
            None => delay,
        };
        let mut far = Segment::new(delay, taps);
        let reach = self.near.end().max(far.end()) + 1;
        match &self.drift {
            // Never shorter: what [`Self::remember`] kept is what the run
            // learns from at once.
            None => {
                if self.history.len() < reach {
                    self.history.resize(reach, 0.0);
                }
            }
            Some(drift) => {
                let want = reach + drift.whole.max(0) as usize + drift.spare();
                if self.history.len() < want {
                    self.history.resize(want, 0.0);
                }
            }
        }
        far.recount(&self.history);
        self.far = Some(far);
        if let Some(drift) = self.drift.as_mut() {
            drift.stale = true;
        }
    }

    /// Keep at least `samples` of what went out, ahead of a far run of taps
    /// placed later.
    ///
    /// A run placed `delay` back reads what was sent `delay` samples ago. On
    /// a SIP trunk that is a second, and a canceller that kept only its near
    /// taps' worth padded the rest with zeros when the run was placed: the
    /// run then had nothing to learn from for a second, which was all but
    /// the end of the training segment.
    pub fn remember(&mut self, samples: usize) {
        if self.history.len() < samples + 1 {
            self.history.resize(samples + 1, 0.0);
        }
    }

    /// Follow an echo that drifts, or stop.
    ///
    /// For the line a sound card makes, where both directions cross two
    /// clocks that disagree by a few parts per million and the card slips a
    /// sample, or a buffer, now and then. Off, which is how it starts, the
    /// canceller is exactly what it was without it.
    ///
    /// Following, the far run of taps reads the reference through one delay
    /// the canceller measures for itself: a fraction of a sample from a
    /// 32-tap interpolator, and whole samples when the fraction passes a
    /// half. Any run that starts 17 samples back or more does; the near run,
    /// which starts at the hybrid, does not, since nothing that drifts can
    /// arrive that soon. A second-order loop moves the delay, from the
    /// correlation of what is left with the echo estimate's slope along it.
    /// That is one number to learn where least mean squares would have
    /// hundreds, which is what lets it learn through a far end as loud as
    /// the echo: the taps cannot, and are left as training made them.
    ///
    /// A sample dropped or repeated, or a buffer of silence, moves the echo
    /// faster than any clock drifts. What is left jumps, the loop is held,
    /// and once the jump has lasted a search over whole samples either way
    /// finds where the echo went. A search that finds nothing better takes
    /// what is left as the new normal and lets go, which is what a far end
    /// starting to talk, or changing its level, looks like.
    ///
    /// While the taps are adapting the loop learns nothing, and the delay
    /// goes on at the rate it had, which keeps the echo still under taps
    /// learning it again. Once they stop it carries on from there.
    ///
    /// Switching off forgets the delay, and a canceller that had followed one
    /// reads the reference as it arrives again, keeping only as much of it as
    /// the plain canceller keeps.
    pub fn follow_drift(&mut self, on: bool) {
        if on == self.drift.is_some() {
            return;
        }
        if on {
            self.drift = Some(Box::new(Drift::new()));
            self.fit_history();
        } else {
            self.drift = None;
            self.history.truncate(self.span() + 1);
        }
    }

    /// While following, keep the drift rate at nothing: follow only the
    /// fraction of a sample and the jumps.
    ///
    /// For a reflection from the far end of a network, where the echo goes
    /// through the far gateway's clock both ways and comes back at the rate
    /// it went out. What moves it there is a jitter buffer's slip, which is
    /// a jump. A rate the loop learns there is the error of its reading, and
    /// the delay carries it for the rest of the call: on a SIP trunk with a
    /// second of round trip, the answering modem read -3.7 ppm off its own
    /// rate signal, with the far end's S over it, and its echo was most of a
    /// sample out 14 s later and the call retrained.
    pub fn hold_drift_rate(&mut self) {
        if let Some(drift) = self.drift.as_mut() {
            drift.rate_held = true;
            drift.rate = 0.0;
            drift.network = Some(NetworkGain::new());
        }
        self.fit_history();
    }

    /// Follow the drift through a recording of what went out and what came
    /// back, from sample `from` to its end, with the taps held. The
    /// reference before `from` is what the taps read first. After this, the
    /// canceller is where it would be if it had followed the recording as
    /// it came, and the next sample it is given is the one after the
    /// recording.
    ///
    /// For taps fitted to the whole of a training segment over an echo that
    /// moved through it. A loop that starts only at the end of the segment
    /// starts with no rate, and the end that trained may be silent next: an
    /// answer modem in V.34's phase 3 sends nothing for a second after its
    /// TRN. The delay then stands still while the echo moves on. The
    /// segment itself, with nothing on the line but this end's own echo, is
    /// where the loop learns the rate best.
    ///
    /// Nothing is done unless the canceller follows drift and its taps are
    /// held.
    pub fn follow_through(&mut self, transmitted: &[f64], received: &[f64], from: usize) {
        if self.drift.is_none() || self.adapting || transmitted.len() != received.len() {
            return;
        }
        let from = from.min(transmitted.len());
        let start = self.clone();
        self.replay(transmitted, received, from);
        // Again, from the rate the first pass found, and from where that
        // rate puts the echo at the start: the taps are fitted to where it
        // was in the middle.
        let rate = self.drift.as_ref().map_or(0.0, |d| d.rate);
        let length = (transmitted.len() - from) as f64;
        *self = start;
        if let Some(drift) = self.drift.as_mut() {
            drift.rate = rate;
            drift.fraction = -rate * length / 2.0;
            drift.wrap();
        }
        self.replay(transmitted, received, from);
        // The rate is from this end's own echo alone on the line, which is
        // better than the wider gears can learn with the far end over it.
        if let Some(drift) = self.drift.as_mut() {
            drift.fast = 0;
            drift.slow = 0;
        }
    }

    /// One pass of [`Self::follow_through`].
    fn replay(&mut self, transmitted: &[f64], received: &[f64], from: usize) {
        self.fit_history();
        for (k, slot) in self.history.iter_mut().enumerate() {
            *slot = from.checked_sub(k + 1).map_or(0.0, |i| transmitted[i]);
        }
        self.near.recount(&self.history);
        if let Some(far) = self.far.as_mut() {
            far.recount(&self.history);
        }
        if let Some(drift) = self.drift.as_mut() {
            drift.stale = true;
        }
        for (&sent, &heard) in transmitted[from..].iter().zip(&received[from..]) {
            self.process(sent, heard);
        }
    }

    /// How fast the echo is drifting, in parts per million: positive when it
    /// is coming back later and later, which is the input's clock running
    /// fast against the output's. Zero when not following.
    pub fn drift_ppm(&self) -> f64 {
        self.drift.as_ref().map_or(0.0, |d| d.rate * 1.0e6)
    }

    /// How many times the echo has been found to have jumped: a slip or an
    /// underrun each, on a cable. Zero when not following.
    pub fn jumps(&self) -> u32 {
        self.drift.as_ref().map_or(0, |d| d.jumps)
    }

    /// What the canceller has done with the echo since its taps were learned.
    ///
    /// In data mode the far end is in what arrives and in what is left, so
    /// [`Self::echo_return_loss`] reads near 0 dB there whatever the
    /// canceller does. This is what can be said instead.
    pub fn echo_state(&self) -> EchoState {
        EchoState {
            jumps: self.jumps(),
            moved: self.drift.as_ref().map_or(0, |d| d.whole),
            network_gain: self.drift.as_ref().and_then(|d| d.network.as_ref()).map(|n| n.gain),
        }
    }

    /// Whether the delay is being held while something on the line changes
    /// faster than drift can.
    pub fn is_holding(&self) -> bool {
        self.drift.as_ref().is_some_and(|d| d.held.is_some())
    }

    /// Keep enough of the reference for the taps at the delay they have got
    /// to, and for a search from there.
    fn fit_history(&mut self) {
        if let Some(drift) = &self.drift {
            let want = self.span() + 1 + drift.whole.max(0) as usize + drift.spare();
            if self.history.len() < want {
                self.history.resize(want, 0.0);
            }
        }
    }

    /// Where the second run of taps sits, if there is one.
    pub fn far_echo(&self) -> Option<(usize, usize)> {
        self.far.as_ref().map(|f| (f.offset, f.taps.len()))
    }

    /// How far back the canceller can see, in samples.
    pub fn span(&self) -> usize {
        self.near.end().max(self.far.as_ref().map_or(0, Segment::end))
    }

    /// Whether the taps are being updated.
    ///
    /// They should not be while the far end is talking. The canceller is
    /// trying to explain everything it hears as an echo of what it sent, and
    /// what the far end sends cannot be explained that way, so it appears as a
    /// large unexplained residue and drags the taps away from the answer. Real
    /// modems train the canceller during the part of the handshake when the
    /// far end is required to be silent, and hold it still afterwards.
    pub fn set_adapting(&mut self, adapting: bool) {
        self.adapting = adapting;
    }

    pub fn is_adapting(&self) -> bool {
        self.adapting
    }

    /// Fit the taps to a recording of a training segment, by least squares.
    ///
    /// `transmitted` and `received` are the samples that
    /// [`process`](Self::process) was given, in order, over a stretch in
    /// which the far end was silent. The least mean squares rule comes to
    /// the same taps in the end, but not in the time a training segment
    /// lasts. A modem's signal does not fill its band evenly, and the rule
    /// learns the weak parts of the band many times more slowly than the
    /// strong ones: V.34's TRN left it 33 dB down after a second. The
    /// equations it is working towards can be solved outright.
    ///
    /// The taps are replaced only if the new ones leave less of the
    /// recording than the old ones. An echo that drifts while it is recorded
    /// has no one set of taps, and the rule, which followed it, does better
    /// there. Returns how far down each set left the recording, in decibels:
    /// the old taps, then the new. `None`, and nothing done, while following
    /// drift, or if the recording is too short to settle the taps. The first
    /// `skip` samples are history only: they lie under the taps, and what
    /// came back in them is not fitted.
    pub fn fit(&mut self, transmitted: &[f64], received: &[f64], skip: usize) -> Option<(f64, f64)> {
        if self.drift.is_some() || transmitted.len() != received.len() {
            return None;
        }
        let lags: Vec<usize> = (self.near.offset..self.near.end()).chain(self.far.iter().flat_map(|far| far.offset..far.end())).collect();
        let n = lags.len();
        let reach = *lags.last()?;
        // The rows start where every lag has a sample under it.
        let (from, to) = (reach.max(skip), transmitted.len());
        if to < from + 8 * n {
            return None;
        }
        // The sum over the rows of x[m - a] x[m - b] is the sum of
        // x[k] x[k - (b - a)] over a stretch that depends on `a` alone. So
        // one running sum for each difference of lags gives every entry.
        let mut a = vec![crate::Complex::ZERO; n * n];
        let mut differences: Vec<usize> = Vec::new();
        for (j, &lj) in lags.iter().enumerate() {
            for &li in &lags[j..] {
                differences.push(li - lj);
            }
        }
        differences.sort_unstable();
        differences.dedup();
        let mut running = vec![0.0; to + 1];
        for &d in &differences {
            // running[k] is the sum of x[m] x[m - d] for d <= m < k.
            running[..=d].fill(0.0);
            for k in d..to {
                running[k + 1] = running[k] + transmitted[k] * transmitted[k - d];
            }
            for (j, &lj) in lags.iter().enumerate() {
                for (i, &li) in lags.iter().enumerate().skip(j) {
                    if li - lj == d {
                        let sum = running[to - lj] - running[from - lj];
                        a[j * n + i].re = sum;
                        a[i * n + j].re = sum;
                    }
                }
            }
        }
        let mut b = vec![crate::Complex::ZERO; n];
        for (j, &lj) in lags.iter().enumerate() {
            b[j].re = (from..to).map(|m| received[m] * transmitted[m - lj]).sum();
        }
        // A ridge, for the part of the band the signal does not reach: with
        // nothing there to fit, the taps are held small and not left free.
        let ridge = 1e-9 * a[0].re.max(FLOOR);
        for j in 0..n {
            a[j * n + j].re += ridge;
        }
        let solved = crate::solve_hermitian(&a, &b)?;
        let left = |taps: &dyn Fn(usize) -> f64| -> f64 {
            (from..to)
                .map(|m| {
                    let echo: f64 = lags.iter().enumerate().map(|(j, &l)| taps(j) * transmitted[m - l]).sum();
                    (received[m] - echo).powi(2)
                })
                .sum()
        };
        let heard: f64 = received[from..to].iter().map(|x| x * x).sum();
        let near = self.near.taps.len();
        let old = left(&|j| if j < near { self.near.taps[j] } else { self.far.as_ref().map_or(0.0, |far| far.taps[j - near]) });
        let new = left(&|j| solved[j].re);
        let down = |left: f64| 10.0 * (heard.max(FLOOR) / left.max(1e-30)).log10();
        if new < old {
            for (j, tap) in self.near.taps.iter_mut().enumerate() {
                *tap = solved[j].re;
            }
            if let Some(far) = self.far.as_mut() {
                for (j, tap) in far.taps.iter_mut().enumerate() {
                    *tap = solved[near + j].re;
                }
            }
        }
        Some((down(old), down(new)))
    }

    /// Remove our own echo from one received sample.
    ///
    /// `transmitted` is what went out on the line this instant; `received` is
    /// what came back in. Returns what is left once the echo is accounted for,
    /// which is the far end plus whatever the canceller has not learned yet.
    pub fn process(&mut self, transmitted: f64, received: f64) -> f64 {
        let rests = match self.usage {
            EchoUse::Always => false,
            EchoUse::Never => true,
            // Training wakes it: the line can be a different one now.
            EchoUse::Above(_) => self.resting && !self.adapting,
        };
        if rests {
            // Only the reference is kept, for the taps to read when they
            // work again.
            self.history.pop_back();
            self.history.push_front(transmitted);
            self.cold = true;
            self.meter(received, received);
            return received;
        }
        if self.cold {
            self.warm();
        }
        if self.resting {
            self.resting = false;
            self.look = Look::default();
        }
        let left = self.cancel(transmitted, received);
        if let EchoUse::Above(floor) = self.usage
            && !self.adapting
        {
            self.judge(floor, transmitted, left);
        }
        left
    }

    /// Count again what a rest let go out of date.
    fn warm(&mut self) {
        self.cold = false;
        self.near.recount(&self.history);
        if let Some(far) = self.far.as_mut() {
            far.recount(&self.history);
        }
        if let Some(drift) = self.drift.as_mut() {
            drift.stale = true;
        }
    }

    /// Add one sample to the look, and at its end decide whether to rest.
    ///
    /// A look in which this end sent nothing says nothing: there is no echo
    /// of silence. The far end's signal is in what is left, so the rule
    /// compares the echo with the signal it would disturb. Taps that are all
    /// zero, as on a line with no echo, give an echo of zero and rest at
    /// once.
    ///
    /// The echo is not the estimate of this look. It is what the taps make
    /// of a signal as loud as the one that goes out now: the sum of their
    /// squares times the power sent. A far run of taps reads what went out a
    /// round trip ago. On a SIP trunk that is a second, and an end that
    /// began to send less than a second ago has an estimate of zero for an
    /// echo that is on its way. A rule on the estimate then rested the
    /// canceller three looks into the data, and the echo came back whole: a
    /// V.34 call through a 1 s round trip fell from 33 600 to 12 000 bit/s.
    fn judge(&mut self, floor: f64, sent: f64, left: f64) {
        self.look.sent += sent * sent;
        self.look.left += left * left;
        self.look.count += 1;
        if self.look.count < REST_LOOK {
            return;
        }
        let heard = self.look.sent > FLOOR;
        let taps: f64 = self.near.taps.iter().chain(self.far.iter().flat_map(|far| &far.taps)).map(|t| t * t).sum();
        let quiet = taps * self.look.sent <= self.look.left * 10f64.powf(-floor / 10.0);
        let looks = match (heard, quiet) {
            (false, _) => self.look.quiet,
            (true, true) => self.look.quiet + 1,
            (true, false) => 0,
        };
        self.look = Look { quiet: looks, ..Look::default() };
        if looks >= REST_LOOKS {
            self.resting = true;
            self.look = Look::default();
        }
    }

    /// One sample through the taps: the canceller with no rest.
    fn cancel(&mut self, transmitted: f64, received: f64) -> f64 {
        if let Some(mut drift) = self.drift.take() {
            let left = if self.adapting {
                self.learn_retimed(&mut drift, transmitted, received)
            } else {
                self.follow(&mut drift, transmitted, received)
            };
            self.drift = Some(drift);
            self.fit_history();
            return left;
        }

        // Keep the energy under each run exactly, by adding what came in and
        // taking off what fell out the end.
        //
        // A running average of the reference power will not do here, however
        // slowly it moves. It is what the step is divided by, so whenever it
        // reads low the step comes out large, and a signal that is not white
        // spends much of its time away from its own average. Filtering noise
        // to a thousand hertz was enough: the canceller diverged completely,
        // and reported a return loss of minus two hundred decibels.
        self.history.pop_back();
        self.history.push_front(transmitted);
        self.near.shift(&self.history);
        if let Some(far) = self.far.as_mut() {
            far.shift(&self.history);
        }

        let echo = self.near.echo(&self.history)
            + self.far.as_ref().map_or(0.0, |f| f.echo(&self.history));
        let left = received - echo;

        // Track what arrived and what is left, for the return loss.
        self.heard += POWER_TRACK * (received * received - self.heard);
        self.residue += POWER_TRACK * (left * left - self.residue);

        if self.adapting {
            // Normalised least mean squares. The gradient of the squared
            // residue with respect to each tap is the reference at that tap's
            // delay, so moving every tap along its own sample by the same
            // fraction of the residue reduces it.
            //
            // The two runs share one division, by the energy under both of
            // them together. They are one filter with a hole in it rather than
            // two filters, and normalising each by its own energy would let
            // the pair take a step twice the size of the one that is stable.
            let energy = self.near.energy + self.far.as_ref().map_or(0.0, |f| f.energy);
            let gain = self.step * left / (energy + FLOOR);
            self.near.adapt(&self.history, gain);
            if let Some(far) = self.far.as_mut() {
                far.adapt(&self.history, gain);
            }
        }
        left
    }

    /// Take in what went out, as the plain canceller does, keeping each
    /// run's energy exact for whenever it is needed again.
    fn take_in(&mut self, transmitted: f64) {
        self.history.pop_back();
        self.history.push_front(transmitted);
        self.near.shift(&self.history);
        if let Some(far) = self.far.as_mut() {
            far.shift(&self.history);
        }
    }

    fn meter(&mut self, received: f64, left: f64) {
        self.heard += POWER_TRACK * (received * received - self.heard);
        self.residue += POWER_TRACK * (left * left - self.residue);
    }

    /// The taps that stay where training put them, applied to the reference.
    fn unretimed_echo(&self) -> f64 {
        self.near.unretimed_echo(&self.history)
            + self.far.as_ref().map_or(0.0, |f| f.unretimed_echo(&self.history))
    }

    /// The retimed taps' output `from` samples ago, reading `shift` behind
    /// their own lags.
    fn retimed_output(&self, from: usize, shift: i64) -> f64 {
        self.near.retimed_echo(&self.history, from, shift)
            + self
                .far
                .as_ref()
                .map_or(0.0, |f| f.retimed_echo(&self.history, from, shift))
    }

    /// One sample following drift, with the taps held still.
    fn follow(&mut self, drift: &mut Drift, transmitted: f64, received: f64) -> f64 {
        self.take_in(transmitted);
        let shift = drift.shift();
        if drift.stale {
            for (from, slot) in drift.ring.iter_mut().enumerate().take(RING) {
                *slot = self.retimed_output(from, shift);
            }
            drift.stale = false;
        } else {
            drift.ring.pop_back();
            drift.ring.push_front(self.retimed_output(0, shift));
        }

        let unretimed = self.unretimed_echo();
        let estimate = interpolate(&drift.ring, drift.fraction);
        let gain = drift.network.as_ref().map_or(1.0, |n| n.gain);
        // How the estimate changes along time, from half a sample either side
        // of the delay: along the delay, the other way round.
        let slope = interpolate(&drift.ring, drift.fraction - 0.5)
            - interpolate(&drift.ring, drift.fraction + 0.5);
        let left = received - unretimed - gain * estimate;
        self.meter(received, left);
        let look_far = drift.network.as_mut().and_then(|n| n.feed(left, estimate, received - unretimed));

        drift.recent.pop_back();
        drift.recent.push_front(received - unretimed);
        if drift.observe(left, estimate, slope, received) {
            self.search(drift);
        }
        if let Some(window) = look_far {
            self.search_network(drift, window);
        }
        left
    }

    /// One sample while the taps adapt: the delay goes on at the rate it had,
    /// and every retimed tap reads the reference through it.
    ///
    /// The loop learns nothing here, since what is left while the taps learn
    /// is theirs to explain. But the clocks have not stopped, and moving the
    /// delay on at the rate already measured keeps the echo standing still
    /// under the taps, so that they learn it as well as if it did not drift.
    /// Least mean squares cannot keep up with an echo moving under it: on a
    /// 100 ppm cable, the V.32 modem's first training leaves it 29 dB down
    /// where on a still one it reaches 39.
    ///
    /// The ring's shortcut does not hold here. It rests on the taps being one
    /// fixed filter, and while they learn they are a different one every
    /// sample; so each retimed tap has its own sample interpolated, and least
    /// mean squares runs on those exactly as it runs on the reference itself.
    /// It costs thirty-two times as much, for the few seconds of a retrain's
    /// training segment.
    fn learn_retimed(&mut self, drift: &mut Drift, transmitted: f64, received: f64) -> f64 {
        self.take_in(transmitted);
        drift.coast();
        let (first, phase) = place(drift.fraction);
        let row = &interpolator()[phase];
        let shift = drift.shift();

        drift.scratch.clear();
        let mut echo = 0.0;
        let mut energy = 0.0;
        for segment in std::iter::once(&self.near).chain(self.far.as_ref()) {
            let retimed = segment.first_retimed();
            for i in 0..retimed {
                let x = self.history[segment.offset + i];
                echo += segment.taps[i] * x;
                energy += x * x;
            }
            let readable = segment.first_readable(shift);
            for i in retimed..segment.taps.len() {
                let x = if i < readable {
                    0.0
                } else {
                    let start = (segment.offset as i64 + i as i64 + shift) as usize + first;
                    row.iter()
                        .enumerate()
                        .map(|(j, w)| w * self.history[start + j])
                        .sum()
                };
                drift.scratch.push(x);
                echo += segment.taps[i] * x;
                energy += x * x;
            }
        }
        let left = received - echo;
        self.meter(received, left);

        // The same step as the plain canceller's, over the same one division
        // by the energy under every tap, only of the reference each tap reads.
        let gain = self.step * left / (energy + FLOOR);
        let mut retimed_samples = drift.scratch.iter();
        for segment in std::iter::once(&mut self.near).chain(self.far.as_mut()) {
            let retimed = segment.first_retimed();
            for (i, tap) in segment.taps.iter_mut().enumerate() {
                let x = if i < retimed {
                    self.history[segment.offset + i]
                } else {
                    retimed_samples.next().copied().unwrap_or(0.0)
                };
                *tap += gain * x;
            }
        }

        // The taps are not the ones the ring was built from, and what is
        // left while they learn says nothing about the delay: once they stop,
        // it starts again from measuring.
        drift.stale = true;
        drift.held = None;
        drift.warming = WARM;
        drift.warm_sum = 0.0;
        // Nor does it say where the network echo is. What it has to explain
        // is not gathered while the taps learn, so a reading or a search
        // begins again from after they stop.
        if let Some(network) = drift.network.as_mut() {
            network.gathering = None;
            (network.score, network.power, network.count) = (0.0, 0.0, 0);
        }
        left
    }

    /// Look for where the echo has jumped to, over whole samples either way,
    /// and go there if it is clearly better than where it was.
    ///
    /// The estimate is computed once, at the delay held, from a reach before
    /// the window to a reach past the present, and each shift is scored by
    /// how much of the window it leaves unexplained. Shifts that would have
    /// the estimate from the future have it from the taps that reach far
    /// enough back to supply it, which on a cable is all the ones that
    /// matter. About a million multiply-adds, once per fault.
    fn search(&self, drift: &mut Drift) {
        let (first, phase) = place(drift.fraction);
        let row = &interpolator()[phase];
        let shift = drift.shift();
        let window = SEARCH_WINDOW as i64;
        let reach = SEARCH_REACH as i64;

        // The estimate at `a` samples from now reads the taps' output at
        // `v = a - whole - first + 16 - j` for each interpolator tap `j`.
        let earliest = -(window - 1) - reach;
        let lowest = earliest - drift.whole - first as i64 - (HALF as i64 - 1);
        let highest = reach - drift.whole - first as i64 + HALF as i64;
        let output: Vec<f64> = (lowest..=highest)
            .map(|v| {
                std::iter::once(&self.near)
                    .chain(self.far.as_ref())
                    .map(|segment| {
                        let from = segment
                            .first_readable(shift)
                            .max((v - segment.offset as i64).max(0) as usize);
                        (from..segment.taps.len())
                            .map(|i| {
                                let back = (segment.offset + i) as i64 - v;
                                segment.taps[i] * self.history[back as usize]
                            })
                            .sum::<f64>()
                    })
                    .sum()
            })
            .collect();
        let estimate: Vec<f64> = (0..=(reach - earliest) as usize)
            .map(|k| {
                row.iter()
                    .enumerate()
                    .map(|(j, w)| w * output[k + 2 * HALF - 1 - j])
                    .sum()
            })
            .collect();

        let score = |s: i64| -> f64 {
            drift
                .recent
                .iter()
                .enumerate()
                .map(|(w, &heard)| {
                    let e = heard - estimate[(-(w as i64) - s - earliest) as usize];
                    e * e
                })
                .sum()
        };
        let stayed = score(0);
        let (best, least) = (-reach..=reach)
            .filter(|&s| s != 0)
            .map(|s| (s, score(s)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or((0, f64::INFINITY));

        // Believed when it leaves a fifth less than staying put, or when it
        // takes what is left back under the line that started the hold and
        // by at least half of what that line allows over normal.
        //
        // The second is for the smallest jump there is, a sample on a cable.
        // That costs about half the echo's power, and over 30 ms the far end
        // and the echo's own content are not steady enough for a fifth of
        // what is left to be certain: a dropped sample measured 0.85 of
        // staying put, with the sample back leaving 1.06 of normal against
        // staying put's 1.26. What no shift can do is take an eighth of
        // normal away by chance. A wrong one misplaces the whole echo, and
        // with no jump at all, a far end that got louder, every shift leaves
        // more than staying put does.
        let normal = drift.steady * SEARCH_WINDOW as f64;
        let believed = least < BETTER * stayed
            || (least < WORSE * normal && stayed - least > (WORSE - 1.0) / 2.0 * normal);
        if believed {
            if std::env::var_os("ECHO_NET_TRACE").is_some() {
                eprintln!("echo net: CABLE JUMP by {best} to whole {} (least {least:.3e} stayed {stayed:.3e})", drift.whole + best);
            }
            drift.whole += best;
            drift.realigning = REALIGN_AFTER_JUMP;
            drift.jumps += 1;
            drift.stale = true;
        } else {
            // Nothing moved: whatever made what is left louder is on the line
            // and not in the canceller, and is the new normal.
            drift.steady = stayed / SEARCH_WINDOW as f64;
        }
        drift.held = None;
        drift.quick = drift.steady;
        drift.remember();
    }

    /// Look for where a network echo has gone to, over the last `window`
    /// samples and 100 ms either way, and go there if one shift clearly
    /// explains it.
    ///
    /// [`Self::search`] looks over 30 ms. That is enough for a sound card's
    /// slip with the far end as loud as the echo. But a network echo can be
    /// 23 dB under the far end, and 30 ms cannot then tell the right shift
    /// from noise. So this search correlates what the taps had to explain
    /// with the far taps' output at each shift, over up to a second, by FFT.
    /// It takes the best shift of all, or the best near whole packets (see
    /// [`NETWORK_PACKET`]), when all of these are true:
    ///
    /// - the shift is more than [`NETWORK_SLACK`] samples;
    /// - it explains [`NETWORK_STANDS`] times the median shift;
    /// - it explains [`NETWORK_CLEAR`] (or [`NETWORK_CLEAR_PACKET`]) times
    ///   any other shift outside its own peak;
    /// - the echo there is between half and one and a half of what the
    ///   taps expect;
    /// - the shift the taps read the echo at explains less than
    ///   [`NETWORK_GONE`] times the median;
    /// - the last search found the same shift.
    ///
    /// A search that finds the echo still where the taps read it ends the
    /// search.
    fn search_network(&self, drift: &mut Drift, window: usize) {
        let (Some(far), Some(network)) = (self.far.as_ref(), drift.network.as_mut()) else {
            return;
        };
        let window = window.min(NETWORK_LONG);
        let reach = NETWORK_REACH as i64;
        let length = window + 2 * NETWORK_REACH;
        // An echo too weak for a second to tell: a shorter window is not
        // believed, and the gain read over a longer one has noise of its
        // own, a reading's over the root of the readings in the window.
        let noisy = network.noisy();
        let spread = if noisy { network.noise * (NETWORK_WINDOW as f64 / window as f64).sqrt() } else { 0.0 };
        // The far taps' output with the echo `k - reach` samples later than
        // it is held now. The estimate `n` samples ago at shift `s` is entry
        // `n + s + reach`.
        let base = drift.whole - reach + far.offset as i64;
        let output: Vec<f64> = (0..length as i64)
            .map(|k| {
                far.taps
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let back = base + k + i as i64;
                        if back < 0 { 0.0 } else { self.history.get(back as usize).map_or(0.0, |x| t * x) }
                    })
                    .sum()
            })
            .collect();

        // The correlation at each shift: the inverse transform of the
        // product of one transform and the conjugate of the other.
        let (fft, size) =
            if length <= NETWORK_FFT { (network_fft(), NETWORK_FFT) } else { (network_long_fft(), NETWORK_LONG_FFT) };
        let (mut hr, mut hi) = (vec![0.0; size], vec![0.0; size]);
        for (slot, &x) in hr.iter_mut().zip(&network.heard).take(window) {
            *slot = x;
        }
        let (mut or, mut oi) = (vec![0.0; size], vec![0.0; size]);
        or[..length].copy_from_slice(&output);
        fft.process(&mut hr, &mut hi);
        fft.process(&mut or, &mut oi);
        for k in 0..size {
            let (re, im) = (hr[k] * or[k] + hi[k] * oi[k], hr[k] * oi[k] - hi[k] * or[k]);
            // Conjugated, so that the forward transform does the inverse.
            hr[k] = re;
            hi[k] = -im;
        }
        fft.process(&mut hr, &mut hi);

        // The estimate's power at each shift, from running sums.
        let mut sums = vec![0.0; length + 1];
        for (k, x) in output.iter().enumerate() {
            sums[k + 1] = sums[k] + x * x;
        }
        let shifts = 2 * NETWORK_REACH + 1;
        let (explained, gains): (Vec<f64>, Vec<f64>) = (0..shifts)
            .map(|j| {
                let correlation = hr[j] / size as f64;
                let power = sums[j + window] - sums[j];
                if power > 1e-12 { (correlation * correlation / power, correlation / power) } else { (0.0, 0.0) }
            })
            .unzip();
        let mut sorted = explained.clone();
        sorted.sort_by(f64::total_cmp);
        let median = sorted[shifts / 2].max(1e-30);

        // The best of the shifts that `among` lets through: the shift, how
        // far it stands over the median, how clear it is of the best of the
        // others outside its own peak, and the echo's gain there.
        let judge = |among: &dyn Fn(i64) -> bool| -> Option<Verdict> {
            let shift_of = |j: usize| j as i64 - reach;
            let (best, &most) = explained
                .iter()
                .enumerate()
                .filter(|&(j, _)| among(shift_of(j)))
                .max_by(|a, b| a.1.total_cmp(b.1))?;
            let others = explained
                .iter()
                .enumerate()
                .filter(|&(j, _)| among(shift_of(j)) && j.abs_diff(best) > NETWORK_APART)
                .map(|(_, &e)| e)
                .fold(0.0, f64::max);
            Some(Verdict { shift: shift_of(best), stands: most / median, clear: most / others.max(1e-30), gain: gains[best] })
        };
        let packet = |s: i64| {
            let k = (s as f64 / NETWORK_PACKET as f64).round() as i64;
            (s - k * NETWORK_PACKET as i64).abs() <= NETWORK_SLACK
        };
        let Some(any) = judge(&|_| true) else {
            return;
        };
        let packets = judge(&packet);
        if std::env::var_os("ECHO_NET_TRACE").is_some() {
            eprintln!(
                "echo net: search {window}, any {any:?}, packets {packets:?}, at 0 {:.1}x median, gain {:.2}, candidate {:?}",
                explained[NETWORK_REACH] / median, network.gain, network.candidate
            );
        }
        // Still where the taps read it: nothing more to look for.
        let still = |verdict: &Verdict, clear: f64| verdict.shift.abs() <= NETWORK_SLACK && verdict.clear > clear;
        if still(&any, NETWORK_CLEAR) || packets.is_some_and(|v| still(&v, NETWORK_CLEAR_PACKET)) {
            network.gathering = None;
            return;
        }
        // A whole packet that a better shift elsewhere outvotes is no guess.
        let packets = packets.filter(|p| {
            (any.shift - p.shift).abs() <= NETWORK_SLACK || any.stands <= NETWORK_PACKET_OUTVOTED * p.stands
        });
        let possible: Vec<Verdict> = [(Some(any), NETWORK_CLEAR), (packets, NETWORK_CLEAR_PACKET)]
            .into_iter()
            .filter_map(|(verdict, clear)| verdict.filter(|v| v.possible(clear, spread)))
            .filter(|_| explained[NETWORK_REACH] < NETWORK_GONE * median)
            .filter(|v| {
                !noisy
                    || (window >= NETWORK_LONG_LEAST
                        && v.stands > NETWORK_LONG_STANDS
                        && v.stands * median > NETWORK_LONG_OVER * explained[NETWORK_REACH])
            })
            .collect();
        let same = |v: &&Verdict| network.candidate.is_some_and(|c| (c - v.shift).abs() <= NETWORK_SLACK);
        let confirmed = possible.iter().find(same).copied();
        if let Some(first) = possible.first() {
            network.candidate = Some(first.shift);
        }
        // The longest window, and nowhere the echo could be: no more of
        // this search.
        if window >= NETWORK_LONG && network.candidate.is_none() {
            network.gathering = None;
        }
        let Some(Verdict { shift, .. }) = confirmed else {
            return;
        };
        // A weak echo's peak is read to a sample or two, and a sample off
        // leaves most of the echo. What moves an echo by packets moves it
        // by whole ones: a shift within the slack of one is taken as it.
        let packets = (shift as f64 / NETWORK_PACKET as f64).round() as i64 * NETWORK_PACKET as i64;
        let shift = if noisy && (shift - packets).abs() <= NETWORK_SLACK { packets } else { shift };
        if std::env::var_os("ECHO_NET_TRACE").is_some() {
            eprintln!("echo net: JUMP by {shift} to whole {}", drift.whole + shift);
        }
        drift.whole += shift;
        // The echo moved, and its level with the taps did not. A gain read
        // over half a second has noise of a third of itself, and 1.35 of an
        // echo left the far end 1 dB worse until the readings caught up.
        network.gain = 1.0;
        network.agree = 0;
        network.recent.clear();
        network.gathering = None;
        drift.realigning = REALIGN_AFTER_JUMP;
        drift.jumps += 1;
        drift.stale = true;
        drift.held = None;
        drift.quick = drift.steady;
        drift.remember();
    }

    /// Stop reading the network echo's gain and looking for where it went,
    /// or start again.
    ///
    /// For the stretches of a call that are not data: a rate renegotiation
    /// or a retrain. Both ends then send sequences that repeat, MP most of
    /// all, and what this end sent lines up with what the far end sends at
    /// shifts that have nothing to do with an echo. On live-1796037102 two
    /// searches over windows with a renegotiation in them each took such a
    /// shift, 643 and 1119 samples off, and the echo came back until the
    /// next search put it right. A search after the hold looks only at what
    /// arrived after it.
    pub fn hold_network_search(&mut self, hold: bool) {
        if let Some(network) = self.drift.as_mut().and_then(|d| d.network.as_mut()) {
            network.held = hold;
        }
    }

    /// How much of what arrives is being removed, in decibels.
    ///
    /// Meaningful only while the far end is quiet: with both present this
    /// measures the ratio of everything heard to everything left, and the far
    /// end is in both.
    pub fn echo_return_loss(&self) -> f64 {
        if self.heard < FLOOR {
            return 0.0;
        }
        10.0 * (self.heard / (self.residue + FLOOR)).log10()
    }

    /// Restart the return-loss measurement without disturbing the taps.
    pub fn reset_meters(&mut self) {
        self.heard = 0.0;
        self.residue = 0.0;
    }

    /// Forget everything learned.
    pub fn reset(&mut self) {
        self.near.taps.iter_mut().for_each(|t| *t = 0.0);
        self.near.energy = 0.0;
        if let Some(far) = self.far.as_mut() {
            far.taps.iter_mut().for_each(|t| *t = 0.0);
            far.energy = 0.0;
        }
        self.history.iter_mut().for_each(|x| *x = 0.0);
        self.heard = 0.0;
        self.residue = 0.0;
        // Where the echo had drifted to is learned too; following goes on,
        // from nothing.
        if let Some(drift) = self.drift.as_mut() {
            **drift = Drift::new();
        }
    }

    /// How many taps there are, over both runs.
    pub fn len(&self) -> usize {
        self.near.taps.len() + self.far.as_ref().map_or(0, |f| f.taps.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What a canceller has done with its echo since its taps were learned. See
/// [`EchoCanceller::echo_state`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EchoState {
    /// Times the echo was found to have jumped, and followed.
    pub jumps: u32,
    /// How far it has moved in all, in whole samples: positive when it comes
    /// back later.
    pub moved: i64,
    /// How much of a network echo the taps put back now: 1 while the echo is
    /// where they read it, 0 while it seems gone from there. `None` with no
    /// network echo watched.
    pub network_gain: Option<f64>,
}

/// Where a reflection of our own signal is coming back from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reflection {
    /// Delay in samples between sending it and hearing it again.
    pub delay: usize,
    /// How much of what arrives it accounts for, between nothing and one.
    ///
    /// A line that returns a clean copy of what was sent and nothing else
    /// reads one, whatever it attenuates the copy by. Everything else on the
    /// line — the near echo, the far modem, noise — is in the denominator and
    /// not the numerator, so this falls as the reflection becomes a smaller
    /// share of what is heard.
    pub strength: f64,
}

/// Finds how far away a reflection of our own signal is.
///
/// V.32's start-up measures the round trip (5.4) because the echo canceller
/// needs to know where to look, but what that gives is a bound rather than an
/// address: a reflection comes from wherever the line changes impedance, which
/// can be anywhere along it. Guessing has a real cost, because a run of taps
/// placed where the echo is not models nothing at all.
///
/// What settles it is that the signal being reflected is one we know exactly.
/// Comparing what arrives against every delay at once, over a stretch where
/// the far end is silent, leaves the delays that explain nothing hovering
/// around zero and the one that explains the echo standing above them.
///
/// This wants a signal with no pattern in it. The start-up's tones and
/// alternations are periodic, and a periodic reference matches equally well at
/// every delay a whole number of periods away, so it says nothing about which
/// one is right. The training segment is scrambled, and is therefore both the
/// only stretch quiet enough to measure in and the only one with the shape to
/// measure with.
#[derive(Debug, Clone)]
pub struct EchoFinder {
    /// What we transmitted, most recent first, reaching back to the last
    /// candidate delay.
    history: VecDeque<f64>,
    /// How well each candidate explains what is arriving, from `first` up.
    scores: Vec<f64>,
    first: usize,
    /// Energies of the two signals, to put the scores on a scale that depends
    /// neither on how loud the line is nor on how long we have listened.
    reference: f64,
    arriving: f64,
}

impl EchoFinder {
    /// Look for a reflection between `first` and `last` samples back.
    ///
    /// `first` should be past the near taps: the hybrid's reflection is the
    /// loudest thing on the line during training and would win every time, and
    /// it is already covered.
    pub fn new(first: usize, last: usize) -> Self {
        let last = last.max(first);
        Self {
            history: VecDeque::from(vec![0.0; last + 1]),
            scores: vec![0.0; last - first + 1],
            first,
            reference: 0.0,
            arriving: 0.0,
        }
    }

    /// Offer one sample of what went out, before anything that comes back
    /// can be an echo of it worth scoring: on a long line the echo of the
    /// training segment is a round trip behind its start, and what arrives
    /// before then is the echo of something else.
    pub fn remember(&mut self, transmitted: f64) {
        self.history.pop_back();
        self.history.push_front(transmitted);
    }

    /// Offer one sample of what went out and what came back.
    pub fn feed(&mut self, transmitted: f64, received: f64) {
        self.history.pop_back();
        self.history.push_front(transmitted);
        self.reference += transmitted * transmitted;
        self.arriving += received * received;
        for (i, score) in self.scores.iter_mut().enumerate() {
            *score += received * self.history[self.first + i];
        }
    }

    /// The strongest reflection found, if the line carried enough to say.
    pub fn best(&self) -> Option<Reflection> {
        if self.reference < FLOOR || self.arriving < FLOOR {
            return None;
        }
        let scale = (self.reference * self.arriving).sqrt();
        let (i, score) = self
            .scores
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))?;
        Some(Reflection {
            delay: self.first + i,
            strength: score.abs() / scale,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interpolator_reads_between_samples_across_the_band() {
        // The ring holds the retimed taps' output, and a tap whose own lag
        // and the whole delay come to 16 reads it as the reference itself:
        // entry j is the tone j samples ago, and the point wanted is 16 and
        // the fraction back. Every fraction, both ends of the band.
        for f in [300.0, 1800.0, 3400.0] {
            let w = 2.0 * PI * f / 16_000.0;
            let mut worst: f64 = 0.0;
            for k in 0..=200 {
                let fraction = -0.5 + k as f64 / 200.0;
                for start in [0.0, 0.7, 1.9] {
                    let ring: VecDeque<f64> =
                        (0..RING).map(|j| (start - w * j as f64).cos()).collect();
                    let wanted = (start - w * (16.0 + fraction)).cos();
                    worst = worst.max((interpolate(&ring, fraction) - wanted).abs());
                }
            }
            // 64 dB measured at 3400 Hz, where rounding to the nearest of the
            // tabulated fractions is what is left.
            assert!(
                worst < 1.0e-3,
                "{f} Hz read {:.1} dB out between samples",
                20.0 * worst.log10()
            );
        }
    }

    #[test]
    fn a_whole_sample_of_delay_reads_the_sample_itself() {
        // What makes a delay that has not moved cost nothing: the taps read
        // exactly what they would without the interpolator in the way.
        let ring: VecDeque<f64> = (0..RING).map(|j| (j as f64 * 0.37).sin()).collect();
        assert_eq!(interpolate(&ring, 0.0), ring[HALF]);
    }

    /// A line that returns some of what it is given, after a delay and through
    /// a filter: the thing the canceller has to work out.
    struct Path {
        response: Vec<f64>,
        history: VecDeque<f64>,
    }

    impl Path {
        fn new(response: Vec<f64>) -> Self {
            let n = response.len();
            Self {
                response,
                history: VecDeque::from(vec![0.0; n]),
            }
        }

        fn echo(&mut self, x: f64) -> f64 {
            self.history.pop_back();
            self.history.push_front(x);
            self.response
                .iter()
                .zip(self.history.iter())
                .map(|(h, x)| h * x)
                .sum()
        }
    }

    /// Pseudorandom, deterministic, and not periodic over the lengths used
    /// here: an echo canceller learns nothing from a signal that repeats,
    /// because many different filters explain a repeating input equally well.
    fn noise(n: usize) -> Vec<f64> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
            })
            .collect()
    }

    #[test]
    fn a_static_echo_is_learned_and_removed() {
        // A near reflection and a weaker one a little behind it.
        let mut path = Path::new(vec![0.0, 0.0, 0.25, 0.1, -0.05, 0.0, 0.0, 0.02]);
        let mut ec = EchoCanceller::new(16, 0.5);
        let sent = noise(40_000);
        let mut worst_late: f64 = 0.0;
        for (i, &x) in sent.iter().enumerate() {
            let heard = path.echo(x);
            let left = ec.process(x, heard);
            // Judge only once it has had time to converge.
            if i > 30_000 {
                worst_late = worst_late.max(left.abs());
            }
        }
        assert!(
            worst_late < 1.0e-3,
            "residue still {worst_late:.2e} after convergence"
        );
        // 73 dB measured, so the bar is well clear of where it lands.
        assert!(
            ec.echo_return_loss() > 40.0,
            "only {:.1} dB of the echo removed",
            ec.echo_return_loss()
        );
    }

    #[test]
    fn an_echo_beyond_the_taps_is_partly_left_behind() {
        // Honest about the limit: a reflection further back than the filter
        // reaches cannot be cancelled, and shortening the filter is how a
        // canceller fails on a long line rather than something subtle.
        let mut response = vec![0.0; 40];
        response[2] = 0.25;
        response[35] = 0.2;
        let mut path = Path::new(response);
        let mut ec = EchoCanceller::new(8, 0.5);
        let sent = noise(40_000);
        let mut left_energy = 0.0;
        let mut heard_energy = 0.0;
        for (i, &x) in sent.iter().enumerate() {
            let heard = path.echo(x);
            let left = ec.process(x, heard);
            if i > 30_000 {
                left_energy += left * left;
                heard_energy += heard * heard;
            }
        }
        // The near reflection goes, the far one stays: 0.25 against 0.2 leaves
        // rather more than half the power behind.
        let removed = 10.0 * (heard_energy / left_energy).log10();
        assert!(
            (1.0..6.0).contains(&removed),
            "removed {removed:.1} dB, which is not the partial job expected"
        );
    }

    #[test]
    fn holding_the_taps_still_keeps_what_was_learned() {
        let mut path = Path::new(vec![0.0, 0.3, 0.1]);
        let mut ec = EchoCanceller::new(8, 0.5);
        let sent = noise(40_000);
        for &x in &sent[..30_000] {
            let heard = path.echo(x);
            ec.process(x, heard);
        }
        let trained = ec.echo_return_loss();
        assert!(trained > 40.0, "did not converge: {trained:.1} dB");

        // Now the far end speaks, and the canceller is told to stop learning.
        ec.set_adapting(false);
        let far = noise(10_000);
        let mut worst: f64 = 0.0;
        for (i, &x) in sent[30_000..].iter().enumerate() {
            let heard = path.echo(x) + far[i];
            let left = ec.process(x, heard);
            // What is left should be the far end and nothing else.
            worst = worst.max((left - far[i]).abs());
        }
        assert!(
            worst < 1.0e-3,
            "the far end came through distorted by {worst:.2e}"
        );
    }

    #[test]
    fn the_far_end_pulls_the_taps_astray_if_it_is_allowed_to() {
        // The reason set_adapting exists. Left adapting through double talk,
        // the canceller tries to explain the far end as an echo of us, and
        // gets worse at the job it had already learned.
        let response = vec![0.0, 0.3, 0.1];
        let sent = noise(60_000);
        let far = noise(30_000);

        let train = |adapt_through: bool| {
            let mut path = Path::new(response.clone());
            let mut ec = EchoCanceller::new(8, 0.5);
            for &x in &sent[..30_000] {
                let heard = path.echo(x);
                ec.process(x, heard);
            }
            ec.set_adapting(adapt_through);
            for (i, &x) in sent[30_000..].iter().enumerate() {
                let heard = path.echo(x) + far[i % far.len()] * 3.0;
                ec.process(x, heard);
            }
            // Measure afterwards, on the echo alone, with the taps frozen.
            ec.set_adapting(false);
            ec.reset_meters();
            for &x in &sent[..4_000] {
                let heard = path.echo(x);
                ec.process(x, heard);
            }
            ec.echo_return_loss()
        };

        let held = train(false);
        let dragged = train(true);
        assert!(
            held > dragged + 10.0,
            "holding the taps still gave {held:.1} dB against {dragged:.1} dB \
             for adapting through the far end, which is not the difference \
             the guard is there for"
        );
    }

    #[test]
    fn a_band_limited_reference_converges_more_slowly_but_still_converges() {
        // A modem signal is not white. It occupies a few hundred hertz of a
        // four kilohertz band, which means the reference carries no
        // information at all about how the echo path behaves everywhere else,
        // and least mean squares converges along each direction in proportion
        // to how much energy points that way. The taps outside the band drift
        // rather than settle. What matters is that the echo is still removed
        // where the signal actually is, which is the only place it is heard.
        let fs = 16_000.0;
        let mut shape = crate::Fir::new(crate::fir_lowpass(1000.0, 61, fs));
        let reference: Vec<f64> = noise(200_000).iter().map(|&x| shape.process(x)).collect();

        let mut path = Path::new(vec![0.0, 0.0, 0.25, 0.1, -0.05]);
        let mut ec = EchoCanceller::new(16, 0.5);
        for &x in &reference {
            let heard = path.echo(x);
            ec.process(x, heard);
        }
        // 59 dB measured against 73 for white noise: the price of the
        // colouring, and still far more than a modem needs.
        assert!(
            ec.echo_return_loss() > 30.0,
            "only {:.1} dB removed from a band-limited reference",
            ec.echo_return_loss()
        );
    }

    #[test]
    fn nothing_is_learned_from_silence() {
        let mut ec = EchoCanceller::new(8, 0.5);
        for _ in 0..1000 {
            assert_eq!(ec.process(0.0, 0.0), 0.0);
        }
        assert!(ec.near.taps.iter().all(|t| t.abs() < 1.0e-12));
    }

    /// A near reflection off the hybrid and a far one off the network, with
    /// nothing at all in between: what a long connection actually looks like,
    /// and the shape one continuous filter is the wrong answer to.
    fn split_path(far: usize) -> Vec<f64> {
        let mut response = vec![0.0; far + 8];
        response[2] = 0.25;
        response[3] = 0.1;
        response[far] = 0.18;
        response[far + 1] = -0.06;
        response
    }

    #[test]
    fn a_second_run_of_taps_reaches_an_echo_the_first_cannot() {
        const FAR: usize = 500;

        let run = |place: Option<usize>| {
            let mut path = Path::new(split_path(FAR));
            let mut ec = EchoCanceller::new(32, 0.5);
            if let Some(delay) = place {
                ec.watch_far_echo(delay, 32);
            }
            for &x in &noise(120_000) {
                let heard = path.echo(x);
                ec.process(x, heard);
            }
            ec.echo_return_loss()
        };

        // Near taps alone: the reflection they cannot reach is most of what is
        // left, and no amount of adapting will help, because the samples that
        // would explain it fell out of the filter long ago.
        let near_only = run(None);
        assert!(
            near_only < 12.0,
            "near taps alone removed {near_only:.1} dB, which is more than \
             they can reach"
        );

        let both = run(Some(FAR - 8));
        assert!(
            both > 40.0,
            "with the second run placed on it, only {both:.1} dB removed"
        );
    }

    #[test]
    fn the_finder_says_how_far_away_the_reflection_is() {
        const FAR: usize = 640;
        let mut path = Path::new(split_path(FAR));
        let mut finder = EchoFinder::new(128, 1024);
        for &x in &noise(40_000) {
            let heard = path.echo(x);
            finder.feed(x, heard);
        }
        let found = finder.best().expect("nothing found on a line with an echo");
        assert_eq!(
            found.delay, FAR,
            "put the reflection {} samples from where it is",
            found.delay as i64 - FAR as i64
        );
        // 0.52 measured: the far reflection against everything arriving, which
        // includes the near one and is dominated by it.
        assert!(
            found.strength > 0.2,
            "found it, but only {:.2} of what arrives",
            found.strength
        );
    }

    #[test]
    fn the_finder_is_not_distracted_by_the_hybrid() {
        // The near echo is the loudest thing on the line during training and
        // would win every search that could see it. It is also already
        // covered, so the search starts past it.
        let mut path = Path::new(split_path(300));
        let mut finder = EchoFinder::new(64, 512);
        for &x in &noise(40_000) {
            let heard = path.echo(x);
            finder.feed(x, heard);
        }
        assert_eq!(finder.best().map(|f| f.delay), Some(300));
    }

    #[test]
    fn a_silent_line_gives_the_finder_nothing_to_report() {
        let mut finder = EchoFinder::new(16, 64);
        for _ in 0..1000 {
            finder.feed(0.0, 0.0);
        }
        assert_eq!(finder.best(), None);
    }

    #[test]
    fn placing_the_far_taps_keeps_what_the_near_ones_learned() {
        // This happens partway through the training segment, which is the only
        // stretch of the start-up quiet enough to learn anything in. Throwing
        // away the near model to make room for the far one would spend half
        // that stretch twice.
        let near = vec![0.0, 0.0, 0.25, 0.1, -0.05];
        let mut path = Path::new(near.clone());
        let mut ec = EchoCanceller::new(16, 0.5);
        let sent = noise(40_000);
        for &x in &sent {
            let heard = path.echo(x);
            ec.process(x, heard);
        }
        let before = ec.echo_return_loss();
        assert!(before > 40.0, "did not converge: {before:.1} dB");

        ec.watch_far_echo(400, 32);
        ec.set_adapting(false);
        ec.reset_meters();
        let mut path = Path::new(near);
        for &x in &sent[..4_000] {
            let heard = path.echo(x);
            ec.process(x, heard);
        }
        let after = ec.echo_return_loss();
        assert!(
            after > before - 3.0,
            "the near taps went from {before:.1} dB to {after:.1} dB just by \
             putting a second run behind them"
        );
        assert_eq!(ec.far_echo(), Some((400, 32)));
        assert_eq!(ec.span(), 432);
    }
}
