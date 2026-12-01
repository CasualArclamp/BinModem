//! Hearing phases 3 and 4: the far end's QAM brought back to points.
//!
//! Three jobs, one after another.
//!
//! Hunting for S. S alternates two points, so it repeats every two symbols
//! and nothing else V.34 sends does; S-bar is S turned half a revolution. A
//! half-symbol sample set against the one two symbols before it is the same
//! throughout S and its opposite across the change to S-bar, whatever the
//! timing and the carrier's phase, so the change can be found before anything
//! has been trained.
//!
//! Training. What follows S-bar is known from its first symbol: PP, a
//! sequence chosen for exactly this, and TRN, which is scrambled ones from a
//! scrambler started at zero -- so it is as known as PP is. Checked against
//! two real modems, a Conexant softmodem's recording and a modem answering a
//! call over VoIP: each one's TRN is the zero-started scrambler's, symbol for
//! symbol, from the symbol after PP. With the sequence known, the equaliser is
//! solved for outright by least squares over a few hundred symbols, trying
//! each alignment of the sequence either side of where S-bar put it and
//! keeping the best. No adaptive equaliser converging from nothing, and no
//! blind stage.
//!
//! Tracking. From there the equaliser, the carrier's phase and the symbol
//! timing are carried along by the decisions: the equaliser by normalised
//! least mean squares, the phase by a second-order loop, and the timing by
//! keeping the equaliser's weight where training left it. A sound card
//! talking to a VoIP call runs a hundred parts per million off the far end's
//! clock, which is a third of a symbol a second, and an equaliser left to
//! absorb that would walk off its own end in seconds.
//!
//! The equaliser samples twice a symbol. That makes it indifferent to where in
//! the symbol the sampling falls, which is why a timing loop has so little to
//! do: it only has to stop the drift, not find the eye.
//!
//! Slips. A VoIP call's jitter buffer now and then plays twenty milliseconds
//! of made-up audio, or drops twenty, and everything after it arrives that
//! much later or earlier -- 69 symbols at 3429 a second, and a carrier turned
//! by whatever 20 ms of 1959 Hz comes to. The first live call to reach phase 4
//! had two in two seconds. No loop follows a jump like that, and a loop that
//! tries learns garbage: so a sudden rise in the decisions' error holds every
//! loop still, and once there is clean signal again the receiver reads the
//! last few dozen symbols afresh from the raw samples at each fraction of a
//! symbol either side, and takes up again at whichever reads back as the
//! constellation.
//!
//! Half-duplex (clause 12) trains the same way in its phase 3, on S, S-bar, PP
//! and a TRN of four or sixteen points, and then again before every page on
//! PP alone, which B1 and the page follow straight away (12.5). Between the
//! two come seconds of the control channel, a different signal on other
//! carriers, and nothing of the carrier's phase or of where the symbols fall
//! survives that: so the equaliser is solved for on PP from nothing, as phase
//! 3's was, and the receiver comes out of it on B1's first symbol.

use std::collections::VecDeque;

use dsp::{Complex, least_squares};

use super::constellation::Point;
use super::data::Warp;
use super::qam::{Band, ROLLOFF};
use super::signals::{self, Size};
use crate::v32::Mode;

/// Taps of the interpolating low-pass filter, and the fractional positions its
/// table is made for.
const FILTER_TAPS: usize = 64;
const FILTER_PHASES: usize = 256;

/// Equaliser taps either side of the centre, in half symbols: 31 taps,
/// fifteen and a half symbols of the line's memory.
const REACH: usize = 15;

/// Half-symbol samples kept for training: 0.6 s at 3429 symbols a second.
const KEPT: usize = 4096;

/// Symbols of PP not trained on while the line's memory fills.
const PP_SKIPPED: usize = 48;

/// How much of TRN goes into training after PP, and how much of it when TRN
/// comes alone. Both well inside the 512 symbols TRN is sent for at least.
const TRN_AFTER_PP: usize = 64;
const TRN_ALONE: usize = 384;

/// Symbols of TRN left out of the alignment search when it comes alone, while
/// the line's memory of S-bar clears.
const TRN_SKIPPED: usize = 16;

/// Half symbols either side of where S-bar puts the training sequence that
/// the search tries.
const SEARCH: i64 = 8;

/// The same for a second try further into TRN, after the first found nothing
/// that fitted: wide enough for a jitter buffer's slip of twenty milliseconds
/// and more to have come in between.
const WIDE_SEARCH: i64 = 200;

/// Signal to noise below which training on the known sequence is taken to
/// have trained on the wrong one.
const KNOWN_ENOUGH: f64 = 12.0;

/// Least signal a half-symbol sample has to carry to be S: 37 dB under the
/// nominal level.
const AUDIBLE: f64 = 4e-4;

/// Mixed-down samples kept for reading again after a slip: a second at
/// 16 kHz.
const HISTORY: usize = 16_384;

/// Symbols read afresh to find where the signal went after a slip, and how
/// often to look while it is lost.
const RESYNC_WINDOW: usize = 48;
const RESYNC_EVERY: usize = 32;

/// How long the signal has been lost, in symbols, before a resync is tried
/// less often, and how often then: every 128 symbols after 512, and every
/// 512 after 2048.
///
/// A slip is found on the first tries after it, once the window is past the
/// jump, and an echo that drifts under the canceller on one of the first
/// fifty: with two sound card clocks 21 ppm apart, tries up to 1632 symbols
/// after the loss found the signal again, and the data was lost without
/// them. A signal that stays lost longer is lost to something a resync
/// cannot mend, and on a dense grid with a far end that precodes one try
/// costs 15 ms of a processor. Tried every 32 symbols without end, 107
/// times a second, that was three times what the audio allows: on
/// live-1796032839 the echo moved, the far end came in at 28 dB where
/// 31 200 bit/s wants 33, and the modem fell seconds behind its line until
/// the call ended. Every 512 symbols is a tenth of a processor.
const RESYNC_SLOWER: [(usize, usize); 2] = [(512, 128), (2048, 512)];

/// Threads a resync on a dense grid reads its timings on, at most. The
/// timings are independent, and a try on one thread holds the audio up for
/// 15 ms, with the first tries after a loss 9 ms apart.
const RESYNC_THREADS: usize = 8;

/// Whether a resync is due, `lost` symbols after the signal was lost.
fn resync_due(lost: usize) -> bool {
    let every = RESYNC_SLOWER.iter().rev().find(|(after, _)| lost >= *after).map_or(RESYNC_EVERY, |(_, every)| *every);
    lost.is_multiple_of(every)
}

/// Fractions of a half symbol tried either side, when looking.
const RESYNC_STEPS: usize = 8;

/// Symbols between the copies of the loops kept for putting back, and how
/// many are kept: enough to reach back past a far end's symbols that were
/// read as the wrong constellation for a hundred and fifty symbols before
/// anything could tell.
const EARLIER_EVERY: u64 = 16;
const EARLIER_KEPT: usize = 24;

/// Symbols a resync on a dense grid is judged over, all of them after the
/// jump that made it necessary.
const DENSE_WINDOW: usize = 64;

/// Steps a half symbol is tried in, either side, by a resync on a dense grid;
/// the phase steps, in degrees, it turns through a quarter in; and the finer
/// steps of a half symbol it then tries either side of the best.
const DENSE_STEPS: usize = 16;
const DENSE_DEGREES: f64 = 1.5;
const DENSE_FINE: usize = 64;

/// Normalised least-mean-squares step.
const STEP: f64 = 0.02;

/// Carrier loop gains, a symbol at a time.
const PHASE_GAIN: f64 = 0.04;
const FREQUENCY_GAIN: f64 = 4e-4;

/// Timing loop gains: how much of each symbol's timing error is taken out of
/// the sampling at once, and how much goes into its rate. A second-order loop
/// critically damped a few hundred symbols wide: quick enough that the
/// equaliser, which takes the best part of a thousand symbols to move, is
/// never the one following the drift.
const TIMING_GAIN: f64 = 0.01;
const DRIFT_GAIN: f64 = 1.25e-5;

/// The decisions' errors kept for [`Receiver::noise_prediction`]: about a
/// third of a second, which phase 4's TRN has time for once the receiver is
/// trained.
const NOISE_KEPT: usize = 1024;

/// The fewest errors [`Receiver::noise_prediction`] works from.
pub const NOISE_LEAST: usize = 256;

/// The precoding coefficients for the noise a linear equaliser leaves: h(1),
/// h(2) and h(3) of 9.6.2 such that e(n) + h(1) e(n - 1) + h(2) e(n - 2) +
/// h(3) e(n - 3) is white, by the Levinson-Durbin recursion on the errors'
/// autocorrelation. With them, the prediction gain in decibels: how much
/// less noise there is after the whitening than before it.
///
/// `r` is r(0) to r(3), r(m) the mean of e(n) times the conjugate of
/// e(n - m). None if r(0) is zero or the recursion is unstable.
pub fn whitening(r: [Complex; 4]) -> Option<([Complex; 3], f64)> {
    let mut a: Vec<Complex> = Vec::new();
    let mut energy = r[0].re;
    if energy <= 0.0 {
        return None;
    }
    for m in 1..=3 {
        let mut sum = r[m];
        for (j, aj) in a.iter().enumerate() {
            sum += *aj * r[m - 1 - j];
        }
        let k = sum.scale(-1.0 / energy);
        if k.norm_sqr() >= 1.0 {
            return None;
        }
        let before = a.clone();
        for (j, aj) in a.iter_mut().enumerate() {
            *aj += k * before[m - 2 - j].conj();
        }
        a.push(k);
        energy *= 1.0 - k.norm_sqr();
    }
    Some(([a[0], a[1], a[2]], 10.0 * (r[0].re / energy.max(1e-30)).log10()))
}

/// What the decisions that keep the loops going are made against.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Slicer {
    /// Four or sixteen points: phases 3 and 4.
    Points(Size),
    /// Every odd grid point out to `limit`, a unit-power symbol being `scale`
    /// grid units: data mode, whose trellis decoder makes the real decisions
    /// some symbols later than the loops can wait.
    Grid { scale: f64, limit: i32 },
    /// The same grid, for a far end whose points are bent by 9.7's non-linear
    /// encoder: each received point is unbent before it is decided, and the
    /// decision bent back to where the far end put it. Decided against the
    /// straight grid, the outer points of a shaped signal land between grid
    /// points and drag the loops with them.
    BentGrid { scale: f64, limit: i32, warp: Warp },
}

/// The odd integer `2 * round(half) + 1`, held to `-limit..=limit`.
///
/// The clamp is done before the value is an integer. A receiver that hears a
/// signal it is not trained on gets samples far off the grid, past what an
/// `i32` holds, and each must still give a point on the grid.
fn odd_within(half: f64, limit: i32) -> i32 {
    let bound = f64::from(limit);
    let odd = 2.0 * half.round() + 1.0;
    if odd.is_nan() { 1.min(limit) } else { odd.clamp(-bound, bound) as i32 }
}

impl Slicer {
    /// The nearest point to `z`, on the grid and at unit power.
    fn decide(self, z: Complex) -> (Point, Complex) {
        match self {
            Self::Points(size) => decide(z, size),
            Self::Grid { scale, limit } => {
                let odd = |v: f64| odd_within((v * scale - 1.0) / 2.0, limit);
                let point = (odd(z.re), odd(z.im));
                (point, Complex::new(f64::from(point.0), f64::from(point.1)).scale(1.0 / scale))
            }
            Self::BentGrid { scale, limit, warp } => {
                let straight = warp.unbend(z.scale(scale));
                let odd = |v: f64| odd_within((v - 1.0) / 2.0, limit);
                let point = (odd(straight.re), odd(straight.im));
                let target = warp.bend(Complex::new(f64::from(point.0), f64::from(point.1)));
                (point, target.scale(1.0 / scale))
            }
        }
    }

    /// The least squared distance between two of its points at unit power.
    fn min_distance_squared(self) -> f64 {
        match self {
            Self::Points(size) => min_distance_squared(size),
            Self::Grid { scale, .. } | Self::BentGrid { scale, .. } => (2.0 / scale).powi(2),
        }
    }

    /// Mean squared error past which the signal is taken to be lost.
    ///
    /// Four or sixteen points are far apart, and a lost signal's error is most
    /// of the way to the next point. A dense grid is another matter: every
    /// sample lands within half a step of some point whatever it is, so the
    /// error of pure garbage is only a sixth of a step squared -- a slicer on
    /// data mode's 832 points reads noise at 28 dB. Half that is the line.
    fn lost_level(self) -> f64 {
        match self {
            Self::Points(_) => 0.25 * self.min_distance_squared(),
            Self::Grid { .. } | Self::BentGrid { .. } => self.min_distance_squared() / 12.0,
        }
    }

    /// The recent error past which the signal is lost, given what it settles
    /// to: well past it for four or sixteen points, whose garbage is far off,
    /// and only twice it on a grid, whose garbage on a 33 dB line reads a mere
    /// three times the noise.
    fn lost_threshold(self, settled: f64) -> f64 {
        match self {
            Self::Points(_) => (8.0 * settled).max(self.lost_level()),
            Self::Grid { .. } | Self::BentGrid { .. } => (2.0 * settled).max(self.lost_level()),
        }
    }

    /// The error a resync's best reading has to come under to be believed.
    fn found_level(self, settled: f64) -> f64 {
        match self {
            Self::Points(_) => (4.0 * settled).max(0.0625 * self.min_distance_squared()),
            // Garbage is a sixth of a step squared here, and not far above a
            // locked signal at the rates this is used for, so the bar is close.
            Self::Grid { .. } | Self::BentGrid { .. } => (2.0 * settled).max(0.4 * self.min_distance_squared() / 6.0),
        }
    }

    /// Symbols a resync reads, and over which lost is judged: a dense grid's
    /// errors are small enough either way that it takes more of them.
    fn window(self) -> (usize, usize) {
        match self {
            Self::Points(_) => (RESYNC_WINDOW, 8),
            Self::Grid { .. } | Self::BentGrid { .. } => (4 * RESYNC_WINDOW, 32),
        }
    }
}

/// A training sequence, known from its first symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reference {
    /// PP, and then TRN at four points: duplex phase 3 (10.1.3.6, 10.1.3.8),
    /// trained on PP and TRN's first 64 symbols together.
    PpThenTrn,
    /// PP, and then TRN at the size given: half-duplex phase 3, whose TRN is
    /// four or sixteen points as INFOh's bit 30 asks, and may be any length
    /// INFOh's bits 15 to 21 ask for, none included (10.2.3.4, 12.3.2.2).
    ///
    /// Trained on PP alone, as a page's resynchronisation is, and TRN then
    /// followed from its first symbol. With the far clock off this one's, the
    /// timing moves across the window, and TRN's rows at its end fit worst,
    /// sixteen points' worse than four's: at 50 ppm, PP with 64 symbols of TRN
    /// trained 0.2 to 0.8 dB short of PP alone at four points, and 1.2 to 1.7
    /// dB short at sixteen. With the clocks together all of them come within
    /// about a tenth of a decibel of each other.
    PpThenTrnAt(Size),
    /// PP alone: half-duplex's resynchronisation before a page, whose PP runs
    /// straight into B1 and the page (12.5.1, 12.5.2). The first symbol made
    /// after training is B1's first.
    ///
    /// Solved for from nothing, as phase 3 was. The taps kept through `idle`
    /// would be no use until the timing had been found again to a fraction of
    /// a symbol and the carrier's phase with it, and PP alone comes to what
    /// phase 3 trained to anyway, give or take half a decibel.
    ///
    /// Nothing known follows PP, so there is no second try further in: an S-bar
    /// that PP does not follow was not a page's, and the receiver hunts again
    /// from just after it. And what follows is data mode, whose grid only the
    /// caller knows, so the slicer is left for it to set.
    Pp,
    /// TRN alone, at the size given: phase 4.
    Trn(Size),
}

impl Reference {
    /// The constellation of the sequence's TRN, and of what the receiver
    /// decides against after it; none for PP alone.
    fn trn(self) -> Option<Size> {
        match self {
            Self::PpThenTrn => Some(Size::Four),
            Self::PpThenTrnAt(size) | Self::Trn(size) => Some(size),
            Self::Pp => None,
        }
    }
}

/// What the receiver has to report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Heard {
    /// S, sure enough to have learned its template. Said once a hunt.
    S,
    /// S, and then the change to S-bar. `at` is the half-symbol sample S-bar
    /// is reckoned to start at, give or take one.
    Reversal { at: u64 },
    /// Trained, with the signal to noise the training left.
    Trained { snr_db: f64 },
    /// Nothing trained: the sequence was not where S-bar said. After PP alone
    /// the receiver is hunting again already, from just after that S-bar, and
    /// what it hears there follows this.
    Untrained,
    Symbol(Symbol),
}

/// One symbol, equalised.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Symbol {
    /// The point, scaled so the constellation in use has unit mean power.
    pub point: Complex,
    /// The nearest point of that constellation, on the grid of Figure 5.
    pub decided: Point,
    /// Squared distance from it, at the same scale.
    pub error: f64,
}

#[derive(Debug, Clone)]
enum Mode3 {
    Idle,
    Hunting(Hunt),
    Collecting { reference: Reference, far: Mode, start: u64, second: bool },
    Trained,
}

/// An equaliser training came to.
#[derive(Debug, Clone)]
struct Solution {
    taps: Vec<Complex>,
    /// The carrier's turn a symbol, and its phase at the first symbol after
    /// the window.
    turn: f64,
    rotation: f64,
    /// The half-symbol sample the sequence's first symbol is centred on, and
    /// the symbol after the window.
    origin: u64,
    end: usize,
    mse: f64,
}

/// Looks for S and its change to S-bar in half-symbol samples.
///
/// S is found by each sample matching the one two symbols before it. Its
/// change to S-bar is not found that way, because the change is not sharp:
/// the far end's pulse and this end's filter spread it across a symbol or two,
/// and a modem on the far side of a VoIP call smeared it over the whole two
/// symbols that comparison looks back. So once S is sure, its four samples are
/// learned as a template, and S-bar is the template turned round.
#[derive(Debug, Clone, Default)]
struct Hunt {
    /// The last four samples: two symbols.
    recent: VecDeque<Complex>,
    /// The last eight correlations with two symbols before, and powers.
    correlations: VecDeque<(Complex, f64)>,
    held: usize,
    /// S's four half-symbol samples, averaged, once it is sure.
    template: [Complex; 4],
    armed: bool,
    /// The last four samples against the template, and the template's power.
    matches: VecDeque<(f64, f64)>,
    lapsed: usize,
}

impl Hunt {
    /// Halves of S in a row before its template is trusted: twenty symbols.
    const HELD: usize = 40;

    fn feed(&mut self, half: Complex, index: u64) -> Option<Hunted> {
        let phase = (index % 4) as usize;
        if self.armed {
            let t = self.template[phase];
            self.matches.push_back(((half * t.conj()).re, t.norm_sqr()));
            if self.matches.len() > 4 {
                self.matches.pop_front();
            }
            let (along, power) = self.matches.iter().fold((0.0, 0.0), |(a, p), &(x, y)| (a + x, p + y));
            let ratio = along / power.max(1e-12);
            if self.matches.len() == 4 && ratio < -0.5 {
                // The first of the four that turned it.
                return Some(Hunted::Reversal(index.saturating_sub(3)));
            }
            if ratio > 0.5 {
                self.template[phase] = self.template[phase].scale(0.9) + half.scale(0.1);
                self.lapsed = 0;
            } else {
                self.lapsed += 1;
                if self.lapsed > 24 {
                    *self = Self::default();
                }
            }
            self.recent.push_back(half);
            if self.recent.len() > 4 {
                self.recent.pop_front();
            }
            return None;
        }
        if self.recent.len() == 4 {
            let before = self.recent[0];
            let c = half * before.conj();
            let p = (half.norm_sqr() + before.norm_sqr()) / 2.0;
            self.correlations.push_back((c, p));
            if self.correlations.len() > 8 {
                self.correlations.pop_front();
            }
            let (sum_c, sum_p) =
                self.correlations.iter().fold((Complex::ZERO, 0.0), |(sc, sp), &(c, p)| (sc + c, sp + p));
            let s_like = sum_c.re > 0.7 * sum_p && sum_p / self.correlations.len() as f64 > AUDIBLE;
            if s_like {
                self.held += 1;
                // Averaged over the last stretch of S, weighted to the newest.
                self.template[phase] = self.template[phase].scale(0.8) + half.scale(0.2);
            } else {
                self.held = 0;
                self.template = [Complex::ZERO; 4];
            }
            if self.held >= Self::HELD {
                self.armed = true;
                self.lapsed = 0;
                self.matches.clear();
                self.recent.pop_front();
                self.recent.push_back(half);
                return Some(Hunted::S);
            }
            self.recent.pop_front();
        }
        self.recent.push_back(half);
        None
    }
}

/// What a hunt came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hunted {
    S,
    Reversal(u64),
}

/// The nearest point to `z` with the far end's precoding allowed for: the
/// channel `h` put in from `past`, the last three symbols as they were taken
/// to have been sent, newest first, which this moves on by one. The point,
/// and where it would have arrived. See [`Receiver::set_precoded_grid`].
fn precoded_decision(slicer: Slicer, h: &[Complex; 3], past: &mut [Complex; 3], z: Complex) -> (Point, Complex) {
    let (scale, limit, warp) = match slicer {
        Slicer::Grid { scale, limit } => (scale, limit, None),
        Slicer::BentGrid { scale, limit, warp } => (scale, limit, Some(warp)),
        Slicer::Points(_) => return slicer.decide(z),
    };
    let arrived = z.scale(scale);
    let flat = warp.map_or(arrived, |warp| warp.unbend(arrived));
    let mut added = Complex::ZERO;
    for (x, c) in past.iter().zip(h.iter()) {
        added += *x * *c;
    }
    // The precoder moves a point by as much as it takes off, to the
    // nearest 2w: with coefficients of a quarter and symbols forty units
    // out that is ten units, and more than `limit` has room for.
    let reach = h.iter().map(|c| c.re.abs() + c.im.abs()).sum::<f64>() * f64::from(limit);
    let limit = limit + 2 * (reach / 2.0).ceil() as i32;
    let odd = |v: f64| odd_within((v - 1.0) / 2.0, limit);
    let y = flat + added;
    let point = (odd(y.re), odd(y.im));
    let sent = Complex::new(f64::from(point.0), f64::from(point.1)) - added;
    *past = [sent, past[0], past[1]];
    (point, warp.map_or(sent, |warp| warp.bend(sent)).scale(1.0 / scale))
}

/// The far end's signal, one end of phases 3 and 4.
#[derive(Debug, Clone)]
pub struct Receiver {
    band: Band,
    /// Mixer phase, as a fraction of a turn, and its step a sample.
    phase: f64,
    step: f64,
    /// Mixed-down samples, newest last, and the index of the oldest.
    history: VecDeque<Complex>,
    history_first: u64,
    /// Samples taken in.
    taken: u64,
    /// Where the next half-symbol sample falls, in samples since the start.
    due: f64,
    /// Samples a half symbol, nominally, and the timing loop's correction to
    /// it as a fraction.
    half: f64,
    drift: f64,
    table: Vec<f64>,

    halves: VecDeque<Complex>,
    /// When each of them was taken, in samples.
    times: VecDeque<f64>,
    /// Index of the first sample in `halves`, and of the next to be made.
    first: u64,
    made: u64,

    mode: Mode3,
    heard: VecDeque<Heard>,

    taps: Vec<Complex>,
    /// The half-symbol sample the next symbol is centred on.
    next_symbol: u64,
    size: Size,
    slicer: Slicer,
    /// Where the far end precodes (9.6.2): the coefficients it was sent, and
    /// the last three symbols as they were taken to have been sent, in grid
    /// units, newest first. See [`Self::set_precoded_grid`].
    precoded: Option<([Complex; 3], [Complex; 3])>,
    /// Carrier phase to take out of the next symbol, and its turn a symbol,
    /// in radians.
    rotation: f64,
    turn: f64,
    /// Mean squared size of the equaliser output's rate of change, a half
    /// symbol at a time, which turns an error into a timing error.
    slope: f64,
    /// Mean squared error of the decisions.
    error: f64,
    trained_snr: f64,
    /// The last symbol, equalised.
    last: Complex,
    /// Whether anything has trained this receiver yet.
    ever_trained: bool,
    /// The last few symbols' squared errors, and what they come to when all is
    /// well.
    recent: VecDeque<f64>,
    settled: f64,
    /// Symbols since the error jumped, while every loop is held.
    lost: Option<usize>,
    /// Slips found and followed.
    slips: u32,
    /// The half-symbol samples' mean power, slowly: whether anything is
    /// arriving at all.
    power: f64,
    /// Everything the timing loop has moved the clock by, in samples, and
    /// copies of the loops as they were while the signal was being followed.
    timed: f64,
    earlier: VecDeque<Loops>,
    /// The decisions' errors at the equaliser's output, newest last, while
    /// they were trusted: for [`Self::noise_prediction`].
    noise: VecDeque<Complex>,
}

/// The loops at one symbol, for putting back.
#[derive(Debug, Clone)]
struct Loops {
    symbol: u64,
    taps: Vec<Complex>,
    rotation: f64,
    turn: f64,
    drift: f64,
    slope: f64,
    timed: f64,
    settled: f64,
    error: f64,
}

impl Receiver {
    pub fn new(band: Band, fs: f64) -> Self {
        let baud = band.baud();
        let cutoff = (0.5 * baud * (1.0 + ROLLOFF) + 300.0).min(0.45 * fs);
        let mut table = vec![0.0; FILTER_PHASES * FILTER_TAPS];
        for ph in 0..FILTER_PHASES {
            let row = &mut table[ph * FILTER_TAPS..(ph + 1) * FILTER_TAPS];
            for (i, tap) in row.iter_mut().enumerate() {
                let tau = ph as f64 / FILTER_PHASES as f64 + (FILTER_TAPS / 2) as f64 - 1.0 - i as f64;
                let x = 2.0 * cutoff * tau / fs;
                let sinc = if x.abs() < 1e-12 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
                let edge = (FILTER_TAPS / 2) as f64;
                let taper = if tau.abs() >= edge { 0.0 } else { kaiser(tau / edge, 8.0) };
                *tap = sinc * taper;
            }
            let sum: f64 = row.iter().sum();
            for tap in row.iter_mut() {
                *tap /= sum;
            }
        }
        let mut taps = vec![Complex::ZERO; 2 * REACH + 1];
        taps[REACH] = Complex::ONE;
        Self {
            band,
            phase: 0.0,
            step: band.carrier() / fs,
            history: VecDeque::with_capacity(HISTORY),
            history_first: 0,
            taken: 0,
            due: FILTER_TAPS as f64,
            half: fs / baud / 2.0,
            drift: 0.0,
            table,
            halves: VecDeque::with_capacity(KEPT),
            times: VecDeque::with_capacity(KEPT),
            first: 0,
            made: 0,
            mode: Mode3::Idle,
            heard: VecDeque::new(),
            taps,
            next_symbol: 0,
            size: Size::Four,
            slicer: Slicer::Points(Size::Four),
            precoded: None,
            rotation: 0.0,
            turn: 0.0,
            slope: 1.0,
            error: 1.0,
            trained_snr: 0.0,
            last: Complex::ZERO,
            ever_trained: false,
            recent: VecDeque::new(),
            settled: 1.0,
            lost: None,
            slips: 0,
            power: 0.0,
            timed: 0.0,
            earlier: VecDeque::new(),
            noise: VecDeque::with_capacity(NOISE_KEPT),
        }
    }

    pub fn band(&self) -> Band {
        self.band
    }

    /// Look for S and the change to S-bar.
    pub fn hunt(&mut self) {
        self.mode = Mode3::Hunting(Hunt::default());
        self.noise.clear();
    }

    /// The precoding coefficients that would whiten the noise this
    /// equaliser leaves, and the prediction gain they give in decibels (see
    /// [`whitening`]), from the errors of the last [`NOISE_KEPT`] decisions.
    /// None until there are [`NOISE_LEAST`] of them.
    ///
    /// The equaliser here is linear, and makes the channel flat. Where the
    /// line falls away at an edge of the band it lifts the noise there with
    /// the signal, and the noise it leaves is coloured: each error says
    /// something about the next. The far end's precoder, given these
    /// coefficients, takes off each symbol what that colouring adds, and the
    /// trellis decoder sees what is left -- white noise of less power -- with
    /// no decisions fed back (9.6.2).
    /// Signal to noise at each of `frequencies`, in cycles a symbol from the
    /// middle of the band (so -1/2 to 1/2), in dB: from the spectrum of the
    /// noise the equaliser leaves, by its autocorrelation over three lags,
    /// against a signal it has made flat at unit power. None until there are
    /// [`NOISE_LEAST`] errors.
    pub fn noise_spectrum(&self, frequencies: &[f64]) -> Option<Vec<f64>> {
        let n = self.noise.len();
        if n < NOISE_LEAST {
            return None;
        }
        let e: Vec<Complex> = self.noise.iter().copied().collect();
        let mut r = [Complex::ZERO; 4];
        for (m, slot) in r.iter_mut().enumerate() {
            let sum = (m..n).fold(Complex::ZERO, |sum, i| sum + e[i] * e[i - m].conj());
            *slot = sum.scale(1.0 / n as f64);
        }
        Some(
            frequencies
                .iter()
                .map(|&f| {
                    // S(f) = r(0) + 2 Re sum r(m) e^{-j 2 pi f m}, with a
                    // triangular taper on the lags.
                    let mut density = r[0].re;
                    for (m, rm) in r.iter().enumerate().skip(1) {
                        let taper = 1.0 - m as f64 / 4.0;
                        density += 2.0 * taper * (*rm * Complex::from_polar(1.0, -std::f64::consts::TAU * f * m as f64)).re;
                    }
                    -10.0 * density.max(1e-9).log10()
                })
                .collect(),
        )
    }

    /// The decisions' errors kept for [`Self::noise_prediction`].
    pub fn noise_kept(&self) -> usize {
        self.noise.len()
    }

    pub fn noise_prediction(&self) -> Option<([Complex; 3], f64)> {
        let n = self.noise.len();
        if n < NOISE_LEAST {
            return None;
        }
        let e: Vec<Complex> = self.noise.iter().copied().collect();
        let mut r = [Complex::ZERO; 4];
        for (m, slot) in r.iter_mut().enumerate() {
            let mut sum = Complex::ZERO;
            for i in m..n {
                sum += e[i] * e[i - m].conj();
            }
            *slot = sum.scale(1.0 / n as f64);
        }
        whitening(r)
    }

    /// Hunt from half-symbol sample `from`: through the samples already kept,
    /// and then on as they come.
    fn hunt_from(&mut self, from: u64) {
        let mut hunt = Hunt::default();
        for index in from.max(self.first)..self.made {
            match hunt.feed(self.halves[(index - self.first) as usize], index) {
                Some(Hunted::S) => self.heard.push_back(Heard::S),
                Some(Hunted::Reversal(at)) => {
                    self.mode = Mode3::Idle;
                    self.heard.push_back(Heard::Reversal { at });
                    return;
                }
                None => {}
            }
        }
        self.mode = Mode3::Hunting(hunt);
    }

    /// Train on `reference`, which starts sixteen symbols after the S-bar at
    /// half-symbol sample `s_bar`, and is sent by a modem whose scrambler is
    /// `far`'s.
    ///
    /// After a sequence with TRN in it, symbols are decided against TRN's
    /// constellation. After PP alone they are decided against whatever the
    /// slicer was: set the data grid with `set_grid` any time before
    /// `Heard::Trained`, or on hearing it -- the first symbol after PP, which
    /// is B1's first, is not made until the half-symbol sample after that.
    pub fn train(&mut self, reference: Reference, far: Mode, s_bar: u64) {
        let start = s_bar + 2 * signals::S_BAR_SYMBOLS as u64;
        self.mode = Mode3::Collecting { reference, far, start, second: false };
        if let Some(size) = reference.trn() {
            self.size = size;
            self.slicer = Slicer::Points(size);
        }
    }

    /// Stop listening.
    pub fn idle(&mut self) {
        self.mode = Mode3::Idle;
    }

    /// Go on making symbols with the equaliser as training last left it, the
    /// first centred on half-symbol sample `first`. False if nothing has
    /// trained this receiver.
    ///
    /// For a far end whose signal after S-bar is not a training sequence:
    /// V.90's analogue modem sends CPt straight after its S-bar (9.4.2.1),
    /// to a receiver that trained on its phase 3 and has only hunted since.
    /// The carrier is turned on by as many symbols as have gone by.
    pub fn resume(&mut self, first: u64) -> bool {
        if !self.ever_trained {
            return false;
        }
        let gone = first.saturating_sub(self.next_symbol) / 2;
        self.rotation = (self.rotation + self.turn * gone as f64).rem_euclid(std::f64::consts::TAU);
        self.next_symbol = first;
        self.lost = None;
        self.recent.clear();
        self.mode = Mode3::Trained;
        true
    }

    pub fn is_trained(&self) -> bool {
        matches!(self.mode, Mode3::Trained)
    }

    /// The constellation decisions are made against from here on.
    pub fn set_size(&mut self, size: Size) {
        self.size = size;
        self.set_slicer(Slicer::Points(size));
    }

    pub fn size(&self) -> Size {
        self.size
    }

    /// Decide against data mode's grid from here on: `scale` grid units to a
    /// unit-power symbol, out to `limit`.
    pub fn set_grid(&mut self, scale: f64, limit: i32) {
        self.set_slicer(Slicer::Grid { scale, limit });
    }

    /// The same again for a far end that precodes: `h` is h(1), h(2) and h(3)
    /// as the MP it was sent carries them, 14 bits after the point, and this
    /// is called for B1's first symbol, where the precoder's memory is empty.
    ///
    /// A precoded symbol is a point of the grid less what a channel of
    /// 1 + h(1) z^-1 + h(2) z^-2 + h(3) z^-3 would have added to it from the
    /// three before, which with coefficients of a few hundredths and symbols
    /// forty grid units out is a grid step or several. This equaliser makes
    /// the channel flat, so what it puts out is that and not a point, and a
    /// slicer with no memory decides it wrong and takes every loop with it.
    /// So the decision is made with the channel put in from the symbols
    /// already decided, and what the symbol should have been is the point
    /// found less the same.
    pub fn set_precoded_grid(&mut self, scale: f64, limit: i32, warp: Option<Warp>, h: [(i16, i16); 3]) {
        self.set_bent_grid(scale, limit, warp);
        let h = h.map(|(re, im)| Complex::new(f64::from(re), f64::from(im)).scale(1.0 / 16384.0));
        if h.iter().any(|c| c.norm_sqr() > 0.0) {
            self.precoded = Some((h, [Complex::ZERO; 3]));
        }
    }

    /// The nearest point to `z` and where it would have arrived, by the
    /// slicer, or with the far end's precoding allowed for.
    fn decide_tracked(&mut self, z: Complex) -> (Point, Complex) {
        let slicer = self.slicer;
        match self.precoded.as_mut() {
            Some((h, past)) => precoded_decision(slicer, h, past, z),
            None => slicer.decide(z),
        }
    }

    /// What [`Self::decide_tracked`] would make of `zs` in turn, from a
    /// precoding memory of nothing: the targets, and how many at the start
    /// are to be passed over while that memory fills. For a resync, which
    /// reads a window of symbols at a timing it is only trying out.
    fn targets(&self, zs: &[Complex]) -> (Vec<Complex>, usize) {
        match self.precoded {
            Some((h, _)) => {
                let mut past = [Complex::ZERO; 3];
                (zs.iter().map(|z| precoded_decision(self.slicer, &h, &mut past, *z).1).collect(), 3)
            }
            None => (zs.iter().map(|z| self.slicer.decide(*z).1).collect(), 0),
        }
    }


    /// The same, for a far end that uses non-linear encoding (9.7): decided
    /// with the bend taken out (see [`Slicer::BentGrid`]). With no bend, the
    /// plain grid.
    pub fn set_bent_grid(&mut self, scale: f64, limit: i32, warp: Option<Warp>) {
        match warp {
            Some(warp) => self.set_slicer(Slicer::BentGrid { scale, limit, warp }),
            None => self.set_grid(scale, limit),
        }
    }

    /// Decide against `slicer` from here, forgetting what the last one made of
    /// the errors.
    ///
    /// A loss judged against the old constellation is not a loss against the
    /// new one. Data mode's grid judged the few symbols where data runs into
    /// a renegotiation's S as lost, and once the slicer had moved to four
    /// points the count went on: a resync fired on S itself, which reads back
    /// as well an eighth of a half symbol out as it does in step, and TRN
    /// after it came in 25 dB down.
    fn set_slicer(&mut self, slicer: Slicer) {
        self.slicer = slicer;
        self.precoded = None;
        self.lost = None;
        self.recent.clear();
    }

    /// Signal to noise of the decisions, in decibels.
    pub fn snr_db(&self) -> f64 {
        -10.0 * self.error.max(1e-9).log10()
    }

    /// The last symbol, equalised, while trained.
    pub fn last_point(&self) -> Option<Complex> {
        self.is_trained().then_some(self.last)
    }

    /// The signal's power, as the mixed-down half-symbol samples have it.
    pub fn level(&self) -> f64 {
        self.power
    }

    /// Slips found and followed since the start.
    pub fn slips(&self) -> u32 {
        self.slips
    }

    /// Whether the signal has jumped and not been found again yet.
    pub fn is_lost(&self) -> bool {
        self.lost.is_some()
    }

    /// What training left.
    pub fn trained_snr_db(&self) -> f64 {
        self.trained_snr
    }

    /// The far clock's rate against this end's, as the timing loop has it, in
    /// parts per million.
    pub fn drift_ppm(&self) -> f64 {
        self.drift * 1e6
    }

    /// Half-symbol samples made so far.
    pub fn halves(&self) -> u64 {
        self.made
    }

    /// The next thing heard, if there is one.
    pub fn heard(&mut self) -> Option<Heard> {
        self.heard.pop_front()
    }

    pub fn feed(&mut self, sample: f64) {
        let angle = std::f64::consts::TAU * self.phase;
        let mixed = Complex::new(angle.cos(), -angle.sin()).scale(2.0 * sample);
        self.phase += self.step;
        self.phase -= self.phase.floor();
        self.history.push_back(mixed);
        if self.history.len() > HISTORY {
            self.history.pop_front();
            self.history_first += 1;
        }
        self.taken += 1;
        while let Some(value) = self.interpolate(self.due) {
            let at = self.due;
            self.due += self.half * (1.0 + self.drift);
            self.on_half(value, at);
        }
    }

    /// The mixed-down signal at `time` samples, filtered, if every sample the
    /// filter reaches is here.
    fn interpolate(&self, time: f64) -> Option<Complex> {
        let floor = time.floor();
        let mut ph = ((time - floor) * FILTER_PHASES as f64).round() as usize;
        let mut base = floor as i64;
        if ph == FILTER_PHASES {
            ph = 0;
            base += 1;
        }
        let from = base - (FILTER_TAPS / 2) as i64 + 1;
        let to = base + (FILTER_TAPS / 2) as i64;
        if from < self.history_first as i64 || to >= self.taken as i64 {
            return None;
        }
        let offset = (from - self.history_first as i64) as usize;
        let row = &self.table[ph * FILTER_TAPS..(ph + 1) * FILTER_TAPS];
        Some(row.iter().enumerate().fold(Complex::ZERO, |sum, (i, tap)| sum + self.history[offset + i] * *tap))
    }

    fn on_half(&mut self, half: Complex, at: f64) {
        self.power += 0.002 * (half.norm_sqr() - self.power);
        let index = self.made;
        self.made += 1;
        self.halves.push_back(half);
        self.times.push_back(at);
        if self.halves.len() > KEPT {
            self.halves.pop_front();
            self.times.pop_front();
            self.first += 1;
        }
        match &mut self.mode {
            Mode3::Idle => {}
            Mode3::Hunting(hunt) => match hunt.feed(half, index) {
                Some(Hunted::S) => self.heard.push_back(Heard::S),
                Some(Hunted::Reversal(at)) => {
                    self.mode = Mode3::Idle;
                    self.heard.push_back(Heard::Reversal { at });
                }
                None => {}
            },
            Mode3::Collecting { reference, far, start, second } => {
                let (reference, far, start, second) = (*reference, *far, *start, *second);
                let (_, end) = windows(reference, second).1;
                let search = if second { WIDE_SEARCH } else { SEARCH };
                let needed = start + search as u64 + 2 * end as u64 + REACH as u64;
                if self.made > needed {
                    self.finish_training(reference, far, start, second);
                }
            }
            Mode3::Trained => {
                while self.next_symbol + REACH as u64 + 2 <= self.made {
                    if self.next_symbol < self.first + REACH as u64 + 1 {
                        self.next_symbol += 2;
                        continue;
                    }
                    let symbol = self.symbol();
                    self.heard.push_back(Heard::Symbol(symbol));
                    if let Some(lost) = self.lost
                        && lost >= self.slicer.window().0 / 2
                        && resync_due(lost)
                    {
                        self.resync();
                    }
                }
            }
        }
    }

    /// The half-symbol samples around the one at `centre`.
    fn row(&self, centre: u64) -> Option<Vec<Complex>> {
        self.samples(centre, REACH)
    }

    /// The `reach` half-symbol samples either side of `centre`, and it.
    fn samples(&self, centre: u64, reach: usize) -> Option<Vec<Complex>> {
        let from = centre.checked_sub(reach as u64)?.checked_sub(self.first)? as usize;
        let to = from + 2 * reach + 1;
        (to <= self.halves.len()).then(|| self.halves.range(from..to).copied().collect())
    }

    fn finish_training(&mut self, reference: Reference, far: Mode, start: u64, second: bool) {
        let known = self.solve_known(reference, far, start, second);
        let enough = |s: &Solution| -10.0 * s.mse.max(1e-9).log10() >= KNOWN_ENOUGH;
        let solution = match (known, reference) {
            (Some(s), _) if enough(&s) => Some(s),
            (known, Reference::Trn(size)) if self.ever_trained && !second => self.reacquire(size, far, start).or(known),
            // PP alone has nothing known after it to try again in, and a fit
            // that is not good enough on the first try is the wrong one.
            (_, Reference::Pp) => None,
            (known, _) => known,
        };
        if !second && reference.trn().is_some() && solution.as_ref().is_none_or(|s| !enough(s)) {
            // Nothing fitted where S-bar said. A slip in the middle of the
            // window spoils a fit that way; so try again further into TRN,
            // searching wide for where it went.
            self.mode = Mode3::Collecting { reference, far, start, second: true };
            return;
        }
        let Some(solution) = solution else {
            self.heard.push_back(Heard::Untrained);
            if reference == Reference::Pp {
                // Not a page's S-bar, or a page's spoilt. A tone within a few
                // hundred hertz of the carrier passes for S, and coming or
                // going for S-bar: an answer modem's 1800 Hz guard tone, heard
                // alone for a few milliseconds where its control channel
                // starts and stops -- dpsk.rs's is -- passed for S at nine of
                // the eleven carriers, and for S-bar at five. The page's own S
                // may have come while this was tried; so hunt again, through
                // what is kept from just after the S-bar tried, and on.
                self.hunt_from(start - 2 * signals::S_BAR_SYMBOLS as u64 + 4);
            } else {
                self.mode = Mode3::Idle;
            }
            return;
        };
        self.taps = solution.taps;
        self.turn = solution.turn;
        self.rotation = solution.rotation;
        self.next_symbol = solution.origin + 2 * solution.end as u64;
        self.error = solution.mse;
        self.trained_snr = -10.0 * solution.mse.max(1e-9).log10();
        if self.trained_snr < 6.0 {
            self.mode = Mode3::Idle;
            self.heard.push_back(Heard::Untrained);
            return;
        }
        self.ever_trained = true;
        self.lost = None;
        self.recent.clear();
        self.settled = solution.mse;
        self.mode = Mode3::Trained;
        self.heard.push_back(Heard::Trained { snr_db: self.trained_snr });
        if reference == Reference::Pp {
            // The loops kept for a rewind were the last page's, on a carrier
            // phase and a timing this signal owes nothing to: a loss early in
            // B1 is to hold the loops still, not to put those back.
            self.earlier.clear();
            // B1 and the page come next, on the caller's grid, which it may
            // only set on hearing this: they are made from the next half-symbol
            // sample on, B1's first symbol first.
            return;
        }
        // Everything already here past the window.
        while self.next_symbol + REACH as u64 + 2 <= self.made {
            let symbol = self.symbol();
            self.heard.push_back(Heard::Symbol(symbol));
        }
    }

    /// The equaliser solved for from the known sequence.
    fn solve_known(&self, reference: Reference, far: Mode, start: u64, second: bool) -> Option<Solution> {
        let ((search_from, search_to), (from, to)) = windows(reference, second);
        let targets = sequence(reference, far, to);
        let deltas: Vec<i64> = if second {
            // Too many places to solve at each, so the samples themselves are
            // set against the sequence first -- on a line with one strong path,
            // as a VoIP call is, that alone points to the place -- and only the
            // few around the best are solved at.
            let mut scored: Vec<(f64, i64)> = (-WIDE_SEARCH..=WIDE_SEARCH)
                .filter_map(|delta| {
                    let origin = start.checked_add_signed(delta)?;
                    let mut sum = Complex::ZERO;
                    for (k, target) in targets.iter().enumerate().take(search_to).skip(search_from) {
                        let index = (origin + 2 * k as u64).checked_sub(self.first)? as usize;
                        sum += *self.halves.get(index)? * target.conj();
                    }
                    Some((sum.norm_sqr(), delta))
                })
                .collect();
            scored.sort_by(|a, b| b.0.total_cmp(&a.0));
            let best = scored.first()?.1;
            (best - 3..=best + 3).collect()
        } else {
            (-SEARCH..=SEARCH).collect()
        };
        // Each alignment either side of where S-bar put the sequence.
        let mut best: Option<(f64, i64, Vec<Complex>)> = None;
        for delta in deltas {
            let Some(origin) = start.checked_add_signed(delta) else { continue };
            let rows: Option<Vec<Vec<Complex>>> = (search_from..search_to).map(|k| self.row(origin + 2 * k as u64)).collect();
            let Some(rows) = rows else { continue };
            let refs: Vec<&[Complex]> = rows.iter().map(Vec::as_slice).collect();
            let wanted = &targets[search_from..search_to];
            let Some(taps) = least_squares(&refs, wanted, ridge(&rows)) else { continue };
            let mse = residual(&rows, wanted, &taps);
            if best.as_ref().is_none_or(|b| mse < b.0) {
                best = Some((mse, delta, taps));
            }
        }
        let (_, delta, taps) = best?;
        let origin = start.saturating_add_signed(delta);
        // How fast the constellation turns, from the rough fit's residual
        // phase early and late in its window.
        let rows: Vec<Vec<Complex>> = (search_from..search_to).filter_map(|k| self.row(origin + 2 * k as u64)).collect();
        let middle = rows.len() / 2;
        let lean = |range: std::ops::Range<usize>| {
            range.fold(Complex::ZERO, |sum, i| sum + apply(&taps, &rows[i]) * targets[search_from + i].conj())
        };
        let (early, late) = (lean(0..middle), lean(middle..rows.len()));
        let turn = (late * early.conj()).arg() / middle.max(1) as f64;
        // The whole window, with the turn put into the targets for the
        // equaliser to follow and the carrier loop to take back out.
        let rows: Option<Vec<Vec<Complex>>> = (from..to).map(|k| self.row(origin + 2 * k as u64)).collect();
        let rows = rows?;
        let turned: Vec<Complex> = (from..to).map(|k| targets[k] * Complex::from_polar(1.0, turn * k as f64)).collect();
        let refs: Vec<&[Complex]> = rows.iter().map(Vec::as_slice).collect();
        let taps = least_squares(&refs, &turned, ridge(&rows))?;
        let mse = residual(&rows, &turned, &taps);
        Some(Solution { taps, turn, rotation: turn * to as f64, origin, end: to, mse })
    }

    /// Phase 4's TRN read with the equaliser the last training left, for a far
    /// end whose TRN does not start from a scrambler at zero after all.
    ///
    /// Nothing about the sequence is assumed but that it is TRN: scrambled
    /// ones, which a descrambler turns back into ones whatever state the
    /// scrambler started in. Every alignment and quarter turn is tried, and the
    /// one whose decisions descramble to ones is the one kept. The line has not
    /// changed since the last training, so the equaliser that training left
    /// still fits it; only where the symbols fall and how the carrier is turned
    /// are new.
    fn reacquire(&self, size: Size, far: Mode, start: u64) -> Option<Solution> {
        let (from, to) = (TRN_SKIPPED, 256);
        let mut best: Option<(f64, Solution)> = None;
        for delta in -SEARCH..=SEARCH {
            let Some(origin) = start.checked_add_signed(delta) else { continue };
            let outputs: Option<Vec<Complex>> =
                (from..to).map(|k| self.row(origin + 2 * k as u64).map(|row| apply(&self.taps, &row))).collect();
            let Some(outputs) = outputs else { continue };
            let power = outputs.iter().map(|y| y.norm_sqr()).sum::<f64>() / outputs.len() as f64;
            if power < 1e-12 {
                continue;
            }
            // A square constellation's fourth power points the opposite way to
            // the real axis on average, which gives the turn to within a
            // quarter.
            let fourth = outputs.iter().fold(Complex::ZERO, |sum, y| sum + *y * *y * *y * *y);
            let base = (fourth.arg() - std::f64::consts::PI) / 4.0;
            for quarter in 0..4 {
                let turned = base + std::f64::consts::FRAC_PI_2 * f64::from(quarter);
                let spin = Complex::from_polar(1.0 / power.sqrt(), -turned);
                let mut reader = signals::Reader::new(far);
                let (mut ones, mut counted, mut squared) = (0usize, 0usize, 0.0);
                for (i, y) in outputs.iter().enumerate() {
                    let z = *y * spin;
                    let (point, target) = decide(z, size);
                    squared += (z - target).norm_sqr();
                    let bits = reader.trn(point, size);
                    if i >= 12 {
                        counted += bits.len();
                        ones += bits.iter().filter(|b| **b).count();
                    }
                }
                let share = ones as f64 / counted.max(1) as f64;
                if best.as_ref().is_none_or(|b| share > b.0) {
                    let taps = self.taps.iter().map(|w| *w * spin).collect();
                    let middle = (from + to) as f64 / 2.0;
                    let solution = Solution {
                        taps,
                        turn: self.turn,
                        rotation: self.turn * (to as f64 - middle),
                        origin,
                        end: to,
                        mse: squared / outputs.len() as f64,
                    };
                    best = Some((share, solution));
                }
            }
        }
        best.filter(|(share, _)| *share > 0.95).map(|(_, solution)| solution)
    }

    /// Equalise, decide and track the symbol at `next_symbol`.
    fn symbol(&mut self) -> Symbol {
        let wide = self.samples(self.next_symbol, REACH + 1).expect("the caller checked the samples are here");
        self.next_symbol += 2;
        let row = &wide[1..wide.len() - 1];
        let y = apply(&self.taps, row);
        // How fast the output is changing: the same filter over the samples'
        // central differences.
        let rate = self
            .taps
            .iter()
            .enumerate()
            .fold(Complex::ZERO, |sum, (i, w)| sum + *w * (wide[i + 2] - wide[i]).scale(0.5));
        let spin = Complex::from_polar(1.0, -self.rotation);
        let z = y * spin;
        let (decided, target) = self.decide_tracked(z);
        let e = z - target;
        let squared = e.norm_sqr();
        // Half the way to the nearest other point, squared: an error past it
        // is more likely a wrong decision than a right one.
        let doubtful = 0.25 * self.slicer.min_distance_squared();
        let (_, judged) = self.slicer.window();
        self.recent.push_back(squared);
        while self.recent.len() > judged {
            self.recent.pop_front();
        }
        let recent = self.recent.iter().sum::<f64>() / self.recent.len() as f64;
        match self.lost {
            None if self.recent.len() == judged && recent > self.slicer.lost_threshold(self.settled) => {
                // The signal has jumped, or gone. Hold everything -- as it was
                // before the symbols that showed it, which every loop has
                // been learning from as though they were right.
                self.lost = Some(0);
                self.rewind(judged as u64 + EARLIER_EVERY);
            }
            Some(n) => self.lost = Some(n + 1),
            None => {}
        }
        self.rotation += self.turn;
        if self.lost.is_none() && squared < doubtful {
            if self.noise.len() == NOISE_KEPT {
                self.noise.pop_front();
            }
            self.noise.push_back(e);
            // The equaliser learns in its own frame, before the carrier is
            // taken out.
            let energy: f64 = row.iter().map(|x| x.norm_sqr()).sum::<f64>() + 1e-9;
            let back = e * spin.conj() * (STEP / energy);
            for (tap, x) in self.taps.iter_mut().zip(row) {
                *tap -= back * x.conj();
            }
            let power = target.norm_sqr().max(0.1);
            let wrong = (z * target.conj()).im / power;
            self.turn += FREQUENCY_GAIN * wrong;
            self.rotation += PHASE_GAIN * wrong;
            // Timing. An output sampled late by a fraction of a half symbol is
            // out by that fraction of its rate of change, so the error's share
            // along the rate of change is how late.
            let rate = rate * spin;
            self.slope += 0.01 * (rate.norm_sqr() - self.slope);
            let late = ((e * rate.conj()).re / self.slope.max(1e-9)).clamp(-0.5, 0.5);
            self.due -= TIMING_GAIN * late * self.half;
            self.timed -= TIMING_GAIN * late * self.half;
            self.drift = (self.drift - DRIFT_GAIN * late).clamp(-0.001, 0.001);
            self.settled += 0.01 * (squared - self.settled);
        }
        let symbol = self.next_symbol / 2;
        if self.lost.is_none() && symbol.is_multiple_of(EARLIER_EVERY) {
            if self.earlier.len() == EARLIER_KEPT {
                self.earlier.pop_front();
            }
            self.earlier.push_back(Loops {
                symbol,
                taps: self.taps.clone(),
                rotation: self.rotation,
                turn: self.turn,
                drift: self.drift,
                slope: self.slope,
                timed: self.timed,
                settled: self.settled,
                error: self.error,
            });
        }
        self.rotation = self.rotation.rem_euclid(std::f64::consts::TAU);
        self.error += 0.01 * (squared - self.error);
        // For a scope. A precoded symbol is no point of the grid as it
        // arrives, and a plot of it is a cloud at any signal to noise. So
        // show the point decided, with the channel put back, and this
        // symbol's own error about it.
        self.last = match (self.precoded.is_some(), self.slicer) {
            (true, Slicer::Grid { scale, .. } | Slicer::BentGrid { scale, .. }) => {
                Complex::new(f64::from(decided.0), f64::from(decided.1)).scale(1.0 / scale) + e
            }
            _ => z,
        };
        Symbol { point: z, decided, error: squared }
    }

    /// Put the loops back as they were at least `back` symbols ago, carrying
    /// the carrier's phase on by the turn as it was then: for when the far
    /// end's symbols have been decided against the wrong constellation, and
    /// every loop has learnt from the decisions.
    pub fn rewind(&mut self, back: u64) {
        let now = self.next_symbol / 2;
        let Some(kept) = self.earlier.iter().rposition(|l| now.saturating_sub(l.symbol) >= back) else { return };
        // The copies after it were made from the loops being put right.
        self.earlier.truncate(kept + 1);
        let loops = self.earlier[kept].clone();
        let elapsed = (now - loops.symbol) as f64;
        self.taps.clone_from(&loops.taps);
        self.turn = loops.turn;
        self.drift = loops.drift;
        self.slope = loops.slope;
        self.rotation = (loops.rotation + loops.turn * elapsed).rem_euclid(std::f64::consts::TAU);
        self.due += loops.timed - self.timed;
        self.timed = loops.timed;
        self.settled = loops.settled;
        self.error = loops.error;
    }

    /// After a jump, on a dense grid: read the newest symbols again at every
    /// sixteenth of a half symbol either side, turn each reading through a
    /// quarter in steps of a degree and a half, fit its gain and phase to the
    /// decisions by least squares, and take up at the best -- once it has been
    /// tried a little either side, and if it stands clear of the rest.
    ///
    /// All of that because a dense constellation gives nothing less a hold.
    /// 832 points read as noise a sixty-fourth of a symbol out, or a degree
    /// or two turned, or with the equaliser's gain a percent off -- and the
    /// fourth power a resync on sixteen points turns by is near nought for a
    /// constellation shaped round. The live call this was written from had
    /// the equaliser trained on sixteen points 0.9% high for its data.
    fn resync_dense(&mut self) {
        let half = self.half * (1.0 + self.drift);
        let reach = REACH as u64 + 1;
        // Four symbols short of the newest, so that reading them later still
        // has samples to read.
        let Some(last) = self.next_symbol.checked_sub(10) else { return };
        let Some(first_centre) = last.checked_sub(2 * (DENSE_WINDOW as u64 - 1)) else { return };
        let Some(from) = first_centre.checked_sub(reach) else { return };
        if from < self.first || last + reach >= self.made {
            return;
        }
        let start_time = self.times[(from - self.first) as usize];
        let count = (last + reach - from + 1) as usize;
        let outputs_at = |receiver: &Self, moved: f64| -> Option<Vec<Complex>> {
            let read: Vec<Complex> =
                (0..count).map(|m| receiver.interpolate(start_time + m as f64 * half + moved)).collect::<Option<_>>()?;
            Some((0..DENSE_WINDOW).map(|j| apply(&receiver.taps, &read[2 * j + 1..2 * j + 2 + 2 * REACH])).collect())
        };
        // Decided in turn, so that a far end's precoding is allowed for as
        // data mode allows for it: each symbol on its own is no point of the
        // grid then, and every timing would look as wrong as every other.
        let mse = |outputs: &[Complex], c: Complex| {
            let turned: Vec<Complex> = outputs.iter().map(|y| *y * c).collect();
            let (targets, skip) = self.targets(&turned);
            let pairs = turned.iter().zip(&targets).skip(skip);
            pairs.clone().map(|(z, t)| (*z - *t).norm_sqr()).sum::<f64>() / pairs.count().max(1) as f64
        };
        // Gain and phase, least squares against the decisions, a few rounds.
        let fit = |outputs: &[Complex], mut c: Complex| {
            for _ in 0..4 {
                let turned: Vec<Complex> = outputs.iter().map(|y| *y * c).collect();
                let (targets, skip) = self.targets(&turned);
                let (num, den) = outputs.iter().zip(&targets).skip(skip).fold((Complex::ZERO, 0.0), |(num, den), (y, t)| {
                    (num + *t * y.conj(), den + y.norm_sqr())
                });
                if den > 0.0 {
                    c = num.scale(1.0 / den);
                }
            }
            (mse(outputs, c), c)
        };
        let settle = |outputs: &[Complex]| {
            let turns = (90.0 / DENSE_DEGREES) as usize;
            let coarse = (0..turns)
                .map(|q| Complex::from_polar(1.0, -(self.rotation + (q as f64 * DENSE_DEGREES).to_radians())))
                .map(|c| (mse(outputs, c), c))
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map_or(Complex::ONE, |(_, c)| c);
            fit(outputs, coarse)
        };
        // Each timing on its own, so several at once: in the order of the
        // steps all the same, so that the result is what one thread makes.
        let try_step = |step: usize| {
            let moved = (step as f64 / DENSE_STEPS as f64 - 1.0) * half;
            let outputs = outputs_at(self, moved)?;
            let (found, c) = settle(&outputs);
            Some((found, moved, c))
        };
        let steps: Vec<usize> = (0..2 * DENSE_STEPS).collect();
        let threads = std::thread::available_parallelism().map_or(1, usize::from).min(RESYNC_THREADS);
        let tried: Vec<Option<(f64, f64, Complex)>> = if threads < 2 {
            steps.iter().map(|&step| try_step(step)).collect()
        } else {
            std::thread::scope(|scope| {
                let share = steps.len().div_ceil(threads);
                let running: Vec<_> = steps
                    .chunks(share)
                    .map(|chunk| scope.spawn(|| chunk.iter().map(|&step| try_step(step)).collect::<Vec<_>>()))
                    .collect();
                running.into_iter().flat_map(|thread| thread.join().expect("a resync thread panicked")).collect()
            })
        };
        let mut readings = Vec::new();
        let mut best: Option<(f64, f64, Complex)> = None;
        for (found, moved, c) in tried.into_iter().flatten() {
            readings.push(found);
            if best.is_none_or(|b| found < b.0) {
                best = Some((found, moved, c));
            }
        }
        let Some((mut found, mut moved, mut c)) = best else { return };
        let coarse = moved;
        for fine in 1..DENSE_FINE / DENSE_STEPS {
            for sign in [-1.0, 1.0] {
                let tried = coarse + sign * fine as f64 * half / DENSE_FINE as f64;
                let Some(outputs) = outputs_at(self, tried) else { continue };
                let (e, g) = fit(&outputs, c);
                if e < found {
                    (found, moved, c) = (e, tried, g);
                }
            }
        }
        readings.sort_by(f64::total_cmp);
        let wrong = readings[readings.len() / 2];
        if found > self.slicer.found_level(self.settled) || found > 0.6 * wrong {
            return;
        }
        // The gain into the equaliser, and the phase into the carrier's.
        let gain = c.abs();
        for tap in &mut self.taps {
            *tap = tap.scale(gain);
        }
        self.take_up(from, moved, -c.arg(), DENSE_WINDOW);
    }

    /// Carry on from a resync: every half symbol from `from` read again
    /// `moved` samples later, and the carrier's phase `turned` at the middle
    /// of the `window` symbols it was judged over.
    fn take_up(&mut self, from: u64, moved: f64, turned: f64, window: usize) {
        let redo = (from - self.first) as usize;
        let mut keep = self.halves.len();
        for m in redo..self.halves.len() {
            let time = self.times[m] + moved;
            match self.interpolate(time) {
                Some(value) => {
                    self.halves[m] = value;
                    self.times[m] = time;
                }
                None => {
                    keep = m;
                    break;
                }
            }
        }
        if keep < self.halves.len() {
            self.due = self.times[keep] + moved;
            self.halves.truncate(keep);
            self.times.truncate(keep);
            self.made = self.first + keep as u64;
        } else {
            self.due += moved;
        }
        self.rotation = (turned + self.turn * (window as f64 / 2.0)).rem_euclid(std::f64::consts::TAU);
        self.lost = None;
        self.recent.clear();
        self.slips += 1;
    }

    /// After a jump: read the last few dozen symbols again from the raw
    /// samples at each fraction of a half symbol either side, and take up at
    /// whichever reads back as the constellation.
    ///
    /// Only the fraction has to be searched. Where the symbols fall in whole
    /// half symbols does not matter to anything reading them: bits come out
    /// of J, MP and E from the change between one symbol and the next, and a
    /// slip loses or repeats some whichever way the grid is counted. The
    /// carrier's turn is found again from the symbols' fourth power, to within
    /// a quarter -- which the same differential coding does not mind either.
    fn resync(&mut self) {
        if matches!(self.slicer, Slicer::Grid { .. } | Slicer::BentGrid { .. }) {
            self.resync_dense();
            return;
        }
        let half = self.half * (1.0 + self.drift);
        let (window, _) = self.slicer.window();
        // The newest window of symbols that every shift can be read for.
        let reach = REACH as u64 + 1;
        let Some(last) = self.next_symbol.checked_sub(2) else { return };
        let Some(first_centre) = last.checked_sub(2 * (window as u64 - 1)) else { return };
        let Some(from) = first_centre.checked_sub(reach) else { return };
        if from < self.first || last + reach >= self.made {
            return;
        }
        let start_time = self.times[(from - self.first) as usize];
        let count = (last + reach - from + 1) as usize;
        let mut readings = Vec::new();
        let mut best: Option<(f64, f64, f64)> = None;
        for step in 0..2 * RESYNC_STEPS {
            let shift = (step as f64 - RESYNC_STEPS as f64) / RESYNC_STEPS as f64;
            let read: Option<Vec<Complex>> = (0..count).map(|m| self.interpolate(start_time + (m as f64 + shift) * half)).collect();
            let Some(read) = read else { continue };
            let outputs: Vec<Complex> = (0..window)
                .map(|j| apply(&self.taps, &read[2 * j + 1..2 * j + 2 + 2 * REACH]))
                .collect();
            let fourth = outputs.iter().fold(Complex::ZERO, |sum, y| sum + *y * *y * *y * *y);
            let base = (fourth.arg() - std::f64::consts::PI) / 4.0;
            // Of the four turns that fit, the one nearest the turn before.
            let mut turned = (0..4)
                .map(|q| base + std::f64::consts::FRAC_PI_2 * f64::from(q))
                .min_by(|a, b| angle_between(*a, self.rotation).total_cmp(&angle_between(*b, self.rotation)))
                .unwrap_or(base);
            // The fourth power only gets close on a dense constellation; the
            // decisions it then allows take the rest of the way.
            for _ in 0..3 {
                let spin = Complex::from_polar(1.0, -turned);
                let lean = outputs.iter().fold(Complex::ZERO, |sum, y| {
                    let z = *y * spin;
                    sum + z * self.slicer.decide(z).1.conj()
                });
                turned += lean.arg();
            }
            let spin = Complex::from_polar(1.0, -turned);
            let mse = outputs.iter().map(|y| (*y * spin - self.slicer.decide(*y * spin).1).norm_sqr()).sum::<f64>()
                / window as f64;
            readings.push(mse);
            if best.is_none_or(|b| mse < b.0) {
                best = Some((mse, shift, turned));
            }
        }
        let Some((mse, shift, turned)) = best else { return };
        // The shifts that are wrong read as what the signal reads out of step;
        // a real jump found stands clear of them.
        readings.sort_by(f64::total_cmp);
        let wrong = readings.get(readings.len() / 2).copied().unwrap_or(f64::MAX);
        if mse > self.slicer.found_level(self.settled) || mse > 0.6 * wrong {
            return;
        }
        // Found. Everything from the window on is read again on the moved
        // grid, and anything the moved grid needs samples for that have not
        // come yet is made again when they have.
        self.take_up(from, shift * half, turned, window);
    }
}

/// Where training searches for alignment, and the whole window it trains on,
/// as symbol ranges of the reference; for a second try, further into TRN and
/// still inside the 512 symbols it is sent for at least.
///
/// Half-duplex trains on the five of PP's six periods that the alignment is
/// searched over, and nothing else: the window ends with PP, and the first
/// symbol made after it is TRN's first, or B1's.
fn windows(reference: Reference, second: bool) -> ((usize, usize), (usize, usize)) {
    let trn = signals::PP_SYMBOLS;
    match (reference, second) {
        (Reference::PpThenTrn, false) => ((PP_SKIPPED, trn), (PP_SKIPPED, trn + TRN_AFTER_PP)),
        (Reference::PpThenTrnAt(_), false) | (Reference::Pp, _) => ((PP_SKIPPED, trn), (PP_SKIPPED, trn)),
        (Reference::PpThenTrn | Reference::PpThenTrnAt(_), true) => ((trn + 256, trn + 512), (trn + 256, trn + 512)),
        (Reference::Trn(_), false) => ((TRN_SKIPPED, 256), (TRN_SKIPPED, TRN_ALONE)),
        (Reference::Trn(_), true) => ((TRN_ALONE - 64, 512), (TRN_ALONE - 64, 512)),
    }
}

/// The first `length` symbols of a training sequence, at unit mean power.
fn sequence(reference: Reference, far: Mode, length: usize) -> Vec<Complex> {
    let mut sender = signals::Sender::new(far);
    let point = |p: Point, size: Size| Complex::new(f64::from(p.0), f64::from(p.1)).scale(unit(size));
    let pp = if matches!(reference, Reference::Trn(_)) { 0 } else { signals::PP_SYMBOLS };
    (0..length)
        .map(|k| match reference.trn() {
            _ if k < pp => signals::pp(k).into(),
            Some(size) => point(sender.trn(size), size),
            // Nothing trains on PP alone past its end.
            None => Complex::ZERO,
        })
        .collect()
}

/// What a constellation's grid is multiplied by to give it unit mean power:
/// four points at (+-1, +-1) have a mean power of 2, and sixteen out to 3 of
/// 10.
pub fn unit(size: Size) -> f64 {
    match size {
        Size::Four => std::f64::consts::FRAC_1_SQRT_2,
        Size::Sixteen => 1.0 / 10f64.sqrt(),
    }
}

/// The nearest point to `z` of the constellation, on the grid and at unit
/// power.
fn decide(z: Complex, size: Size) -> (Point, Complex) {
    let scale = unit(size);
    let grid = signals::decide((z.re / scale, z.im / scale), size);
    (grid, Complex::new(f64::from(grid.0), f64::from(grid.1)).scale(scale))
}

/// The least squared distance between two points of a constellation at unit
/// mean power: 2 for four points, 0.4 for sixteen.
fn min_distance_squared(size: Size) -> f64 {
    let d = 2.0 * unit(size);
    d * d
}

/// How far apart two angles are, the short way round.
fn angle_between(a: f64, b: f64) -> f64 {
    let d = (a - b).rem_euclid(std::f64::consts::TAU);
    d.min(std::f64::consts::TAU - d)
}

fn apply(taps: &[Complex], row: &[Complex]) -> Complex {
    taps.iter().zip(row).fold(Complex::ZERO, |sum, (w, x)| sum + *w * *x)
}

fn residual(rows: &[Vec<Complex>], targets: &[Complex], taps: &[Complex]) -> f64 {
    rows.iter().zip(targets).map(|(row, &d)| (apply(taps, row) - d).norm_sqr()).sum::<f64>() / rows.len().max(1) as f64
}

/// A ridge a thousandth of the signal's own weight on the diagonal.
fn ridge(rows: &[Vec<Complex>]) -> f64 {
    let energy: f64 = rows.iter().flatten().map(|x| x.norm_sqr()).sum();
    1e-3 * energy / (2 * REACH + 1) as f64
}

/// The Kaiser window at `x` from -1 to 1.
fn kaiser(x: f64, beta: f64) -> f64 {
    bessel_i0(beta * (1.0 - x * x).max(0.0).sqrt()) / bessel_i0(beta)
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x / 2.0;
    for k in 1..50 {
        term *= half / k as f64;
        let add = term * term;
        sum += add;
        if add < sum * 1e-16 {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_whitening_filter_undoes_known_colourings() {
        // An autoregression of order two, e(n) = w(n) - a1 e(n - 1) - a2
        // e(n - 2), has exactly a1 and a2 for its whitening filter, nothing
        // for h(3), and a prediction gain of r(0) over w's power. Its
        // autocorrelation by the Yule-Walker equations.
        let (a1, a2) = (Complex::new(-0.9, 0.3), Complex::new(0.4, -0.1));
        let mut seed = 0x2468_ace1_u32;
        let mut u = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            f64::from(seed) / f64::from(u32::MAX) - 0.5
        };
        let n = 200_000;
        let mut e = vec![Complex::ZERO; n];
        let mut w_power = 0.0;
        for i in 2..n {
            let w = Complex::new(u(), u());
            w_power += w.norm_sqr();
            e[i] = w - a1 * e[i - 1] - a2 * e[i - 2];
        }
        let mut r = [Complex::ZERO; 4];
        for (m, slot) in r.iter_mut().enumerate() {
            let sum = (m..n).fold(Complex::ZERO, |sum, i| sum + e[i] * e[i - m].conj());
            *slot = sum.scale(1.0 / n as f64);
        }
        let (h, gain) = whitening(r).expect("coloured");
        assert!((h[0] - a1).norm_sqr() < 1e-4 && (h[1] - a2).norm_sqr() < 1e-4 && h[2].norm_sqr() < 1e-4, "{h:?}");
        let want = 10.0 * (r[0].re / (w_power / n as f64)).log10();
        assert!((gain - want).abs() < 0.1, "{gain} dB, not {want}");
        // White noise: nothing to gain, and nothing to whiten.
        let (h, gain) = whitening([Complex::ONE, Complex::ZERO, Complex::ZERO, Complex::ZERO]).unwrap();
        assert!(h.iter().all(|c| c.norm_sqr() == 0.0) && gain.abs() < 1e-12);
        assert!(whitening([Complex::ZERO; 4]).is_none());
    }
    use crate::v34::data::{Decoder, Encoder, Params};
    use crate::v34::dpsk;
    use crate::v34::frame::Framing;
    use crate::v34::info::SymbolRate;
    use crate::v34::qam::Transmitter;
    use crate::v34::signals::{J_SIXTEEN, Reader, Sender};
    use crate::v34::trellis::Code;

    const FS: f64 = 16_000.0;

    /// What an answer modem sends in phase 3: S, S-bar, PP, TRN and J.
    fn phase3(band: Band, trn: usize, js: usize) -> Vec<f64> {
        let mut tx = Transmitter::new(band, 0, 0, FS);
        let mut sender = Sender::new(Mode::Answer);
        let mut symbols: VecDeque<Complex> = VecDeque::new();
        let grid = |p: Point, size: Size| Complex::new(f64::from(p.0), f64::from(p.1)).scale(unit(size));
        symbols.extend(std::iter::repeat_n(Complex::ZERO, 400));
        symbols.extend((0..signals::S_SYMBOLS).map(|n| grid(signals::s(n), Size::Four)));
        symbols.extend((0..signals::S_BAR_SYMBOLS).map(|n| grid(signals::s_bar(n), Size::Four)));
        symbols.extend((0..signals::PP_SYMBOLS).map(|n| Complex::from(signals::pp(n))));
        symbols.extend((0..trn).map(|_| grid(sender.trn(Size::Four), Size::Four)));
        let j: Vec<bool> = J_SIXTEEN.repeat(js);
        symbols.extend(sender.sequence(&j, Size::Four).into_iter().map(|p| grid(p, Size::Four)));
        symbols.extend(std::iter::repeat_n(Complex::ZERO, 200));
        let total = symbols.len();
        let mut out = Vec::new();
        while tx.symbols() < total as u64 + 50 {
            out.push(tx.next_sample(|| symbols.pop_front().unwrap_or(Complex::ZERO)));
        }
        out
    }

    /// A clock `ppm` parts per million slow, and the line's loss, noise and
    /// delay.
    fn line(samples: &[f64], ppm: f64, loss_db: f64, noise_db: f64) -> Vec<f64> {
        let mut resampler = dsp::Resampler::new(FS, FS * (1.0 + ppm * 1e-6));
        let mut out = Vec::new();
        for &x in samples {
            resampler.process(x, &mut out);
        }
        let gain = 10f64.powf(-loss_db / 20.0);
        let noise = 10f64.powf(-noise_db / 20.0) * 0.707;
        let mut seed = 0x2545_f491_u32;
        out.iter()
            .map(|x| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                x * gain + (f64::from(seed) / f64::from(u32::MAX) - 0.5) * 3.464 * noise * gain
            })
            .collect()
    }

    struct Heard3 {
        reversal: Option<u64>,
        snr: Option<f64>,
        j: Option<usize>,
        errors: Vec<f64>,
    }

    /// Hear phase 3 as a call modem would: find S-bar, train, and read J.
    fn listen(samples: &[f64], band: Band) -> Heard3 {
        let mut rx = Receiver::new(band, FS);
        rx.hunt();
        let mut reader = Reader::new(Mode::Answer);
        let mut in_trn = true;
        let mut bits: Vec<bool> = Vec::new();
        let mut result = Heard3 { reversal: None, snr: None, j: None, errors: Vec::new() };
        for &x in samples {
            rx.feed(x);
            while let Some(heard) = rx.heard() {
                match heard {
                    Heard::S => {}
                    Heard::Reversal { at } => {
                        result.reversal = Some(at);
                        rx.train(Reference::PpThenTrn, Mode::Answer, at);
                    }
                    Heard::Trained { snr_db } => result.snr = Some(snr_db),
                    Heard::Untrained => panic!("training failed"),
                    Heard::Symbol(symbol) => {
                        result.errors.push(symbol.error);
                        if in_trn {
                            let got = reader.trn(symbol.decided, Size::Four);
                            if got.iter().all(|b| *b) || bits.len() < 46 {
                                bits.extend(got);
                                continue;
                            }
                            in_trn = false;
                        }
                        bits.extend(reader.differential(symbol.decided, Size::Four));
                        let tail = &bits[bits.len().saturating_sub(32)..];
                        if result.j.is_none() && tail.len() == 32 && tail[..16] == J_SIXTEEN && tail[16..] == J_SIXTEEN {
                            result.j = Some(bits.len());
                        }
                    }
                }
            }
        }
        result
    }

    #[test]
    fn a_clean_phase_3_trains_and_its_j_is_read() {
        let band = Band::new(SymbolRate::S3429, false);
        let heard = listen(&line(&phase3(band, 1000, 40), 0.0, 20.0, 50.0), band);
        assert!(heard.reversal.is_some(), "S-bar never found");
        let snr = heard.snr.expect("never trained");
        assert!(snr > 35.0, "trained to {snr:.1} dB");
        assert!(heard.j.is_some(), "no J");
        // The last few hundred symbols are the silence after J.
        let late = &heard.errors[heard.errors.len() / 2..heard.errors.len() - 300];
        let snr_late = -10.0 * (late.iter().sum::<f64>() / late.len() as f64).log10();
        assert!(snr_late > 35.0, "tracked at {snr_late:.1} dB");
    }

    #[test]
    fn a_far_clock_114_ppm_out_is_followed() {
        // The first real call's offset, across three seconds of TRN: a symbol
        // of drift, which an untracked equaliser would not survive.
        let band = Band::new(SymbolRate::S3429, false);
        //
        // Two hundred is as far apart as two clocks V.34 holds to 0.01% can
        // be. Training sees the drift across its few hundred symbols as noise,
        // and the timing loop takes it out of everything after.
        for ppm in [-114.0, 114.0, 200.0] {
            let heard = listen(&line(&phase3(band, 10_000, 40), ppm, 20.0, 45.0), band);
            let snr = heard.snr.expect("never trained");
            assert!(snr > 28.0, "{ppm} ppm trained to {snr:.1} dB");
            assert!(heard.j.is_some(), "{ppm} ppm: no J");
            let late = &heard.errors[heard.errors.len() - 2300..heard.errors.len() - 300];
            let snr_late = -10.0 * (late.iter().sum::<f64>() / late.len() as f64).log10();
            assert!(snr_late > 38.0, "{ppm} ppm tracked at {snr_late:.1} dB");
        }
    }

    #[test]
    fn a_voip_call_at_8_khz_trains_and_reads_j() {
        // A G.711 call carries 8000 samples a second, so everything above
        // 4 kHz is gone and every transition is smeared by the filters either
        // side. The modem answering the first real call over one had its
        // change from S to S-bar spread across two whole symbols.
        let band = Band::new(SymbolRate::S3429, false);
        let sent = phase3(band, 1500, 40);
        let (mut down, mut up) = (dsp::Resampler::new(FS, 8000.0), dsp::Resampler::new(8000.0, FS));
        let (mut narrow, mut back) = (Vec::new(), Vec::new());
        for &x in &sent {
            down.process(x, &mut narrow);
        }
        for &x in &narrow {
            up.process(x, &mut back);
        }
        let heard = listen(&line(&back, 114.0, 15.0, 45.0), band);
        let snr = heard.snr.expect("never trained");
        assert!(snr > 28.0, "trained to {snr:.1} dB");
        assert!(heard.j.is_some(), "no J");
    }

    /// Phase 3 and then phase 4 from one answer modem: TRN in phase 4 at
    /// sixteen points, from a scrambler restarted at zero if `restarted` and
    /// carried on from J if not.
    fn phases_3_and_4(band: Band, restarted: bool) -> Vec<f64> {
        let mut tx = Transmitter::new(band, 0, 0, FS);
        let mut sender = Sender::new(Mode::Answer);
        let grid = |p: Point, size: Size| Complex::new(f64::from(p.0), f64::from(p.1)).scale(unit(size));
        let mut symbols: VecDeque<Complex> = VecDeque::new();
        symbols.extend(std::iter::repeat_n(Complex::ZERO, 400));
        symbols.extend((0..signals::S_SYMBOLS).map(|n| grid(signals::s(n), Size::Four)));
        symbols.extend((0..signals::S_BAR_SYMBOLS).map(|n| grid(signals::s_bar(n), Size::Four)));
        symbols.extend((0..signals::PP_SYMBOLS).map(|n| Complex::from(signals::pp(n))));
        symbols.extend((0..900).map(|_| grid(sender.trn(Size::Four), Size::Four)));
        let j: Vec<bool> = J_SIXTEEN.repeat(20);
        symbols.extend(sender.sequence(&j, Size::Four).into_iter().map(|p| grid(p, Size::Four)));
        symbols.extend(std::iter::repeat_n(Complex::ZERO, 1500));
        symbols.extend((0..signals::S_SYMBOLS).map(|n| grid(signals::s(n), Size::Four)));
        symbols.extend((0..signals::S_BAR_SYMBOLS).map(|n| grid(signals::s_bar(n), Size::Four)));
        if restarted {
            sender.restart();
        }
        symbols.extend((0..1200).map(|_| grid(sender.trn(Size::Sixteen), Size::Sixteen)));
        symbols.extend(std::iter::repeat_n(Complex::ZERO, 200));
        let total = symbols.len();
        let mut out = Vec::new();
        while tx.symbols() < total as u64 + 50 {
            out.push(tx.next_sample(|| symbols.pop_front().unwrap_or(Complex::ZERO)));
        }
        out
    }

    #[test]
    fn phase_4_trains_whether_or_not_its_trn_starts_from_zero() {
        // 10.1.3.8 starts the scrambler at zero before every TRN, and both
        // real modems' phase 3 TRN does. Phase 4's has not been seen on its
        // own -- on the recording it has the call modem's J on top -- so a far
        // end that carried its scrambler on is read too, with what phase 3
        // trained.
        let band = Band::new(SymbolRate::S3429, false);
        for restarted in [true, false] {
            let samples = line(&phases_3_and_4(band, restarted), 114.0, 20.0, 45.0);
            let mut rx = Receiver::new(band, FS);
            rx.hunt();
            let (mut trainings, mut ones, mut read) = (Vec::new(), 0usize, 0usize);
            let mut reader = Reader::new(Mode::Answer);
            let mut phase4 = false;
            for &x in &samples {
                rx.feed(x);
                while let Some(heard) = rx.heard() {
                    match heard {
                        Heard::S => {}
                        Heard::Reversal { at } if !phase4 && trainings.is_empty() => rx.train(Reference::PpThenTrn, Mode::Answer, at),
                        Heard::Reversal { at } => {
                            phase4 = true;
                            rx.train(Reference::Trn(Size::Sixteen), Mode::Answer, at);
                        }
                        Heard::Trained { snr_db } => {
                            trainings.push(snr_db);
                            if trainings.len() == 2 {
                                reader = Reader::new(Mode::Answer);
                            }
                        }
                        Heard::Untrained => panic!("restarted {restarted}: training {} failed", trainings.len() + 1),
                        Heard::Symbol(symbol) => {
                            if trainings.len() == 1 && symbol.error > 0.2 && !phase4 {
                                // Phase 3's J is over and the line has gone quiet.
                                rx.hunt();
                            } else if trainings.len() == 2 && read < 700 {
                                let bits = reader.trn(symbol.decided, Size::Sixteen);
                                read += 1;
                                if read > 12 {
                                    ones += bits.iter().filter(|b| **b).count();
                                }
                            }
                        }
                    }
                }
            }
            assert_eq!(trainings.len(), 2, "restarted {restarted}: trained {trainings:?}");
            assert!(trainings[1] > 25.0, "restarted {restarted}: phase 4 trained to {:.1} dB", trainings[1]);
            assert!(ones > 4 * (read - 12) * 99 / 100, "restarted {restarted}: {ones} ones of {} bits", 4 * (read - 12));
        }
    }

    /// Phase 4 as the call modem hears it: S, S-bar, TRN at sixteen points,
    /// and then MP' after MP' for `seconds`.
    fn phase4_with_mps(band: Band, seconds: f64) -> Vec<f64> {
        let mut tx = Transmitter::new(band, 0, 0, FS);
        let mut sender = Sender::new(Mode::Answer);
        let grid = |p: Point, size: Size| Complex::new(f64::from(p.0), f64::from(p.1)).scale(unit(size));
        let mut symbols: VecDeque<Complex> = VecDeque::new();
        symbols.extend(std::iter::repeat_n(Complex::ZERO, 400));
        symbols.extend((0..signals::S_SYMBOLS).map(|n| grid(signals::s(n), Size::Four)));
        symbols.extend((0..signals::S_BAR_SYMBOLS).map(|n| grid(signals::s_bar(n), Size::Four)));
        sender.restart();
        symbols.extend((0..800).map(|_| grid(sender.trn(Size::Sixteen), Size::Sixteen)));
        let mp = crate::v34::mp::Mp { call_to_answer: 14, answer_to_call: 14, rates: 0x3fff, asymmetric: true, ..Default::default() }
            .acknowledged();
        let bits: Vec<bool> = mp.to_bits().repeat((seconds * band.baud() / 22.0) as usize);
        symbols.extend(sender.sequence(&bits, Size::Sixteen).into_iter().map(|p| grid(p, Size::Sixteen)));
        let total = symbols.len();
        let mut out = Vec::new();
        while tx.symbols() < total as u64 + 50 {
            out.push(tx.next_sample(|| symbols.pop_front().unwrap_or(Complex::ZERO)));
        }
        out
    }

    /// A jitter buffer's slip at sample `at`: twenty milliseconds made up --
    /// the twenty before, faded across both joins as concealment does -- or
    /// twenty dropped.
    fn slip(samples: &mut Vec<f64>, at: usize, inserted: bool) {
        let n = (0.020 * FS) as usize;
        if inserted {
            let fade = 40;
            let mut made: Vec<f64> = samples[at - n..at].to_vec();
            for (i, x) in made.iter_mut().enumerate() {
                let edge = i.min(n - 1 - i);
                if edge < fade {
                    *x *= edge as f64 / fade as f64;
                }
            }
            samples.splice(at..at, made);
        } else {
            samples.drain(at..at + n);
        }
    }

    #[test]
    fn a_voip_slip_either_way_is_found_and_mp_is_read_again() {
        let band = Band::new(SymbolRate::S3429, false);
        let mut sent = phase4_with_mps(band, 4.0);
        // Twenty milliseconds made up at 1.5 s, and twenty dropped at 3 s --
        // the first live call to reach phase 4 had the first kind twice.
        slip(&mut sent, (3.0 * FS) as usize, false);
        slip(&mut sent, (1.5 * FS) as usize, true);
        let samples = line(&sent, 114.0, 15.0, 45.0);
        let mut rx = Receiver::new(band, FS);
        rx.hunt();
        let mut reader = Reader::new(Mode::Answer);
        let mut finder = crate::v34::mp::Finder::new();
        let (mut trn, mut grace) = (true, 12);
        let mut found = Vec::new();
        for (i, &x) in samples.iter().enumerate() {
            rx.feed(x);
            while let Some(heard) = rx.heard() {
                match heard {
                    Heard::S => {}
                    Heard::Reversal { at } => rx.train(Reference::Trn(Size::Sixteen), Mode::Answer, at),
                    Heard::Trained { .. } => {}
                    Heard::Untrained => panic!("did not train"),
                    Heard::Symbol(symbol) => {
                        if trn {
                            let before = reader.clone();
                            let bits = reader.trn(symbol.decided, Size::Sixteen);
                            if grace > 0 {
                                grace -= 1;
                                continue;
                            }
                            if bits.iter().all(|b| *b) {
                                continue;
                            }
                            reader = before;
                            trn = false;
                        }
                        for bit in reader.differential(symbol.decided, Size::Sixteen) {
                            if let Some(crate::v34::mp::Found::Mp(_)) = finder.feed(bit) {
                                found.push(i as f64 / FS);
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(rx.slips(), 2, "slips followed");
        // MP' after MP' between and after the slips, each back within a
        // tenth of a second of the slip. The slips are at 1.5 s and, with
        // the twenty inserted before it, 3.02 s -- and the line delays both.
        let first_after = |t: f64| found.iter().copied().find(|&x| x > t).unwrap_or(f64::MAX);
        let before = found.iter().filter(|&&t| t < 1.49).count();
        assert!(before > 50, "{before} MPs before the first slip");
        assert!(first_after(1.51) < 1.65, "first MP after the insertion at {:.3} s", first_after(1.51));
        assert!(first_after(3.03) < 3.17, "first MP after the drop at {:.3} s", first_after(3.03));
        let after = found.iter().filter(|&&t| t > 3.2).count();
        assert!(after > 100, "{after} MPs after the second slip");
    }

    #[test]
    fn a_slip_in_the_middle_of_training_is_trained_past() {
        // Twenty milliseconds made up in the middle of PP: the first fit finds
        // nothing, and the second, further into TRN, finds the sequence where
        // the slip moved it.
        let band = Band::new(SymbolRate::S3429, false);
        let mut sent = phase3(band, 2000, 40);
        // PP starts 400 silent symbols, S and S-bar in, plus the pulse's
        // lead: about 0.165 s.
        slip(&mut sent, (0.20 * FS) as usize, true);
        let heard = listen(&line(&sent, 114.0, 15.0, 45.0), band);
        let snr = heard.snr.expect("never trained");
        assert!(snr > 25.0, "trained to {snr:.1} dB");
        assert!(heard.j.is_some(), "no J");
    }

    #[test]
    fn every_symbol_rate_and_carrier_trains() {
        for rate in SymbolRate::ALL {
            for high in [false, true] {
                let band = Band::new(rate, high);
                let heard = listen(&line(&phase3(band, 800, 20), 50.0, 10.0, 40.0), band);
                let snr = heard.snr.unwrap_or_else(|| panic!("{rate:?} high {high} never trained"));
                assert!(snr > 28.0, "{rate:?} high {high}: {snr:.1} dB");
                assert!(heard.j.is_some(), "{rate:?} high {high}: no J");
            }
        }
    }

    /// A point of the four- or sixteen-point set at unit mean power.
    fn at_unit(p: Point, size: Size) -> Complex {
        Complex::new(f64::from(p.0), f64::from(p.1)).scale(unit(size))
    }

    /// Symbols out through a transmitter of their own, and its pulse played
    /// out after them: one burst of a half-duplex source, whose symbol clock
    /// and carrier owe nothing to any burst before it.
    fn burst(band: Band, symbols: Vec<Complex>) -> Vec<f64> {
        let mut tx = Transmitter::new(band, 0, 0, FS);
        let total = symbols.len() as u64;
        let mut symbols = VecDeque::from(symbols);
        let mut out = Vec::new();
        while tx.symbols() < total + 2 * Transmitter::lookahead() as u64 {
            out.push(tx.next_sample(|| symbols.pop_front().unwrap_or(Complex::ZERO)));
        }
        out
    }

    /// The start of every burst of the primary channel: 70 ms of silence, S
    /// for 128T, S-bar for 16T and PP (12.3.1.1, 12.5.1).
    fn s_s_bar_pp(band: Band) -> Vec<Complex> {
        let mut symbols = vec![Complex::ZERO; (0.070 * band.baud()) as usize];
        symbols.extend((0..signals::S_SYMBOLS).map(|n| at_unit(signals::s(n), Size::Four)));
        symbols.extend((0..signals::S_BAR_SYMBOLS).map(|n| at_unit(signals::s_bar(n), Size::Four)));
        symbols.extend((0..signals::PP_SYMBOLS).map(|n| Complex::from(signals::pp(n))));
        symbols
    }

    /// Half-duplex phase 3 from a source whose scrambler is `mode`'s: S,
    /// S-bar, PP, and `trn` symbols of TRN at `size` (12.3.1).
    fn hdx_phase3(band: Band, mode: Mode, size: Size, trn: usize) -> Vec<f64> {
        let mut sender = Sender::new(mode);
        let mut symbols = s_s_bar_pp(band);
        symbols.extend((0..trn).map(|_| at_unit(sender.trn(size), size)));
        burst(band, symbols)
    }

    /// Data mode at `primary` bit/s, as a source whose scrambler is `mode`'s
    /// sends it with no precoding.
    fn data_mode(rate: SymbolRate, primary: u32, code: Code, mode: Mode) -> Params {
        let framing = Framing::new(rate, primary, false, false).expect("a rate Table 8 has");
        Params { framing, code, nonlinear: false, precoding: [(0, 0); 3], mode }
    }

    /// A page as the source sends it: S, S-bar and PP, B1 (10.1.3.1), `data`,
    /// and 35 ms of ones to turn off (12.5.1, 12.5.3.1) -- all of it turned
    /// `turn` radians, for a carrier phase of the page's own.
    fn page(band: Band, params: Params, data: &[bool], turn: f64) -> Vec<f64> {
        burst(band, page_symbols(band, params, data, turn))
    }

    /// The same page's symbols, before they go through a transmitter.
    fn page_symbols(band: Band, params: Params, data: &[bool], turn: f64) -> Vec<Complex> {
        let mut symbols = s_s_bar_pp(band);
        let mut encoder = Encoder::new(params);
        for _ in 0..params.framing.symbols_per_data_frame() {
            symbols.push(encoder.next_symbol(&mut || true));
        }
        let (mut next, mut taken) = (data.iter().copied(), 0);
        while taken < data.len() {
            symbols.push(encoder.next_symbol(&mut || {
                taken += 1;
                next.next().unwrap_or(true)
            }));
        }
        for _ in 0..(0.035 * band.baud()).ceil() as usize {
            symbols.push(encoder.next_symbol(&mut || true));
        }
        let spin = Complex::from_polar(1.0, turn);
        symbols.into_iter().map(|s| s * spin).collect()
    }

    /// The control channel between bursts, as far as the primary channel's
    /// receiver is concerned: `seconds` of something else at 600 baud from the
    /// source, on 1200 Hz from a call modem and on 2400 Hz with the guard tone
    /// from an answer modem (10.2.4).
    fn control(side: dpsk::Side, seconds: f64) -> Vec<f64> {
        let mut tx = dpsk::Transmitter::new(side, FS);
        tx.send(&random_bits((seconds * dpsk::BAUD) as usize, 0x0bad_cafe));
        tx.silence();
        let mut out = Vec::new();
        while tx.is_sending() {
            out.push(tx.next_sample());
        }
        out
    }

    fn random_bits(count: usize, mut seed: u32) -> Vec<bool> {
        (0..count)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed & 1 == 1
            })
            .collect()
    }

    /// What a half-duplex recipient made of phase 3 and the pages after it.
    #[derive(Default)]
    struct Heard12 {
        phase3_snr: Option<f64>,
        /// TRN's bits once the descrambler had filled, how many of them were
        /// ones, and the squared error of every TRN symbol made.
        trn_bits: usize,
        trn_ones: usize,
        trn_errors: Vec<f64>,
        /// Trainings on PP alone that found no PP where S-bar said.
        untrained: usize,
        /// For each page: what training on its PP came to, the bits decoded
        /// from the first symbol after PP on, and the squared errors of the
        /// symbols against the data grid.
        page_snrs: Vec<f64>,
        pages: Vec<Vec<bool>>,
        page_errors: Vec<Vec<f64>>,
    }

    /// Hear `samples` as a half-duplex recipient: phase 3 trained on
    /// `phase3`'s reference and TRN read for its length (12.3.2), if there is
    /// a phase 3, and idle once TRN is over by the count; then at each of
    /// `hunts` a hunt for a page's S, training on its PP alone, and data mode
    /// read with `params` from the symbol after PP on (12.5.2).
    fn recipient(samples: &[f64], band: Band, far: Mode, phase3: Option<(Reference, usize)>, hunts: &[usize], params: Option<Params>) -> Heard12 {
        let mut rx = Receiver::new(band, FS);
        let mut heard = Heard12::default();
        let mut reader = Reader::new(far);
        let size = phase3.and_then(|(reference, _)| reference.trn()).unwrap_or(Size::Four);
        let (mut in_phase3, mut trn_left, mut read) = (phase3.is_some(), 0, 0);
        let mut decoder: Option<Decoder> = None;
        let mut hunts = hunts.iter().copied().peekable();
        if in_phase3 {
            rx.hunt();
        }
        for (i, &x) in samples.iter().enumerate() {
            if hunts.next_if_eq(&i).is_some() {
                in_phase3 = false;
                decoder = None;
                rx.hunt();
            }
            rx.feed(x);
            while let Some(event) = rx.heard() {
                match event {
                    Heard::S => {}
                    Heard::Reversal { at } => match phase3 {
                        Some((reference, _)) if in_phase3 => rx.train(reference, far, at),
                        _ => rx.train(Reference::Pp, far, at),
                    },
                    Heard::Trained { snr_db } if in_phase3 => {
                        heard.phase3_snr = Some(snr_db);
                        // What of TRN training took in, if any; the symbols
                        // made from here on are the rest of it.
                        let (reference, trn) = phase3.expect("phase 3");
                        let taken = windows(reference, false).1.1 - signals::PP_SYMBOLS;
                        trn_left = trn - taken;
                        if trn_left == 0 {
                            rx.idle();
                        }
                    }
                    Heard::Trained { snr_db } => {
                        let params = params.expect("pages come with their data mode");
                        let fresh = Decoder::new(params);
                        rx.set_grid(fresh.grid_scale(), fresh.extent());
                        decoder = Some(fresh);
                        heard.page_snrs.push(snr_db);
                        heard.pages.push(Vec::new());
                        heard.page_errors.push(Vec::new());
                    }
                    Heard::Untrained if in_phase3 => panic!("phase 3 did not train"),
                    // The receiver is hunting again already.
                    Heard::Untrained => heard.untrained += 1,
                    Heard::Symbol(symbol) => {
                        if let Some(decoder) = decoder.as_mut() {
                            decoder.feed(symbol.point);
                            heard.pages.last_mut().expect("a page").extend(decoder.take_bits());
                            heard.page_errors.last_mut().expect("a page").push(symbol.error);
                        } else if in_phase3 && trn_left > 0 {
                            let bits = reader.trn(symbol.decided, size);
                            heard.trn_errors.push(symbol.error);
                            // The descrambler fills on the first 23 bits.
                            read += 1;
                            if read > 12 {
                                heard.trn_bits += bits.len();
                                heard.trn_ones += bits.iter().filter(|b| **b).count();
                            }
                            trn_left -= 1;
                            if trn_left == 0 {
                                // 12.3.2.3: TRN is over by the count, and the
                                // control channel is next.
                                rx.idle();
                            }
                        }
                    }
                }
            }
        }
        heard
    }

    /// Signal to noise over squared errors, in decibels.
    fn snr_of(errors: &[f64]) -> f64 {
        -10.0 * (errors.iter().sum::<f64>() / errors.len().max(1) as f64).log10()
    }

    /// Bits a page decoded that are not what went: B1's data frame of ones
    /// first (10.1.3.1), and then `data`.
    fn wrong_bits(params: Params, data: &[bool], got: &[bool]) -> usize {
        let b1 = params.framing.n;
        let sent = std::iter::repeat_n(true, b1).chain(data.iter().copied());
        let wrong = sent.zip(got).filter(|(a, b)| a != *b).count();
        wrong + (b1 + data.len()).saturating_sub(got.len())
    }

    /// The signal to noise of a page's data, from its errors: over the middle
    /// of the symbols B1 and `bits` of data take, and none of what came after.
    fn data_snr(params: Params, bits: usize, errors: &[f64]) -> f64 {
        let f = &params.framing;
        let symbols = (f.n + bits) * f.symbols_per_data_frame() / f.n;
        snr_of(&errors[symbols / 4..(3 * symbols / 4).min(errors.len())])
    }

    /// The fastest data mode each symbol rate has (Table 8).
    fn fastest(rate: SymbolRate) -> u32 {
        match rate {
            SymbolRate::S2400 => 21_600,
            SymbolRate::S2743 | SymbolRate::S2800 => 26_400,
            SymbolRate::S3000 => 28_800,
            SymbolRate::S3200 => 31_200,
            SymbolRate::S3429 => 33_600,
        }
    }

    #[test]
    fn half_duplex_phase_3_trains_on_sixteen_point_trn_as_well_as_on_four() {
        // INFOh's bit 30 asks for TRN at sixteen points (10.2.3.4). Against
        // duplex phase 3's training at four -- PP and 64 symbols of TRN -- with
        // the far clock 50 ppm off this one's, where TRN's rows cost the most.
        for rate in SymbolRate::ALL {
            let band = Band::new(rate, rate == SymbolRate::S3200);
            let trn = 2000;
            let mut results = Vec::new();
            for reference in [Reference::PpThenTrn, Reference::PpThenTrnAt(Size::Four), Reference::PpThenTrnAt(Size::Sixteen)] {
                let sent = hdx_phase3(band, Mode::Call, reference.trn().expect("TRN"), trn);
                let heard = recipient(&line(&sent, 50.0, 10.0, 45.0), band, Mode::Call, Some((reference, trn)), &[], None);
                let trained = heard.phase3_snr.unwrap_or_else(|| panic!("{rate:?} {reference:?} never trained"));
                let made = heard.trn_errors.len();
                assert_eq!(made, trn - windows(reference, false).1.1 + signals::PP_SYMBOLS, "{rate:?} {reference:?}: TRN's symbols");
                assert_eq!(heard.trn_ones, heard.trn_bits, "{rate:?} {reference:?}: TRN not all ones");
                results.push((trained, snr_of(&heard.trn_errors[made / 2..])));
            }
            let [(duplex, duplex_tracked), (four, _), (sixteen, sixteen_tracked)] = results[..] else { unreachable!() };
            assert!(duplex > 40.0, "{rate:?}: duplex phase 3 trained to {duplex:.1} dB");
            assert!(sixteen >= duplex, "{rate:?}: sixteen points trained to {sixteen:.2} dB, duplex's four {duplex:.2} dB");
            assert!((sixteen - four).abs() < 0.1, "{rate:?}: sixteen points {sixteen:.2} dB, four {four:.2} dB");
            // Followed through TRN, sixteen points come out a few tenths of a
            // decibel under four.
            assert!(sixteen_tracked > duplex_tracked - 1.0, "{rate:?}: tracked {sixteen_tracked:.2} dB, duplex's {duplex_tracked:.2} dB");
        }
    }

    #[test]
    fn trn_is_followed_for_as_long_as_infoh_can_ask_and_for_none_at_all() {
        // INFOh's bits 15 to 21 give TRN in steps of 35 ms from none to 127:
        // 4.445 s at the most, which Figures 23 and 24 as corrected allow.
        // All of it is read, from a clock 114 ppm off, and none at all trains
        // as well: training is on PP.
        let band = Band::new(SymbolRate::S3429, true);
        for steps in [127.0, 0.0] {
            let trn = (steps * 0.035 * band.baud()) as usize;
            let mut sent = hdx_phase3(band, Mode::Answer, Size::Sixteen, trn);
            // The 70 ms of silence before the control channel (12.4.1.1).
            sent.extend(std::iter::repeat_n(0.0, (0.070 * FS) as usize));
            let reference = Reference::PpThenTrnAt(Size::Sixteen);
            let heard = recipient(&line(&sent, 114.0, 15.0, 45.0), band, Mode::Answer, Some((reference, trn)), &[], None);
            let trained = heard.phase3_snr.expect("never trained");
            assert!(trained > 35.0, "{steps} steps: trained to {trained:.1} dB");
            assert_eq!(heard.trn_errors.len(), trn, "{steps} steps: TRN's symbols");
            assert_eq!(heard.trn_ones, heard.trn_bits, "{steps} steps: TRN not all ones");
            if trn > 0 {
                let late = snr_of(&heard.trn_errors[trn - 2000..]);
                assert!(late > 40.0, "tracked to {late:.1} dB at the end of TRN");
            }
        }
    }

    #[test]
    fn a_page_resyncs_on_pp_alone_at_every_symbol_rate_and_is_read_from_b1() {
        // Phase 3; three seconds of the control channel, with the receiver
        // idle; and then a page, from a transmitter of its own started a
        // fraction of a symbol off phase 3's clock, on a carrier turned round:
        // nothing phase 3 left of the timing or the phase is any use. The hunt
        // begins half a second before the page, in the control channel -- an
        // answer modem's in one case in three, whose guard tone, alone for a
        // moment at its end, passes for S-bar at three of these carriers.
        for (r, rate) in SymbolRate::ALL.into_iter().enumerate() {
            for (variant, (shift, turn)) in [(0usize, 0.0), (1, 2.2), (3, 4.1)].into_iter().enumerate() {
                let band = Band::new(rate, (r + variant) % 2 == 1);
                let (side, far) = if variant == 1 { (dpsk::Side::Answer, Mode::Answer) } else { (dpsk::Side::Call, Mode::Call) };
                let params = data_mode(rate, fastest(rate), Code::States16, far);
                let data = random_bits(fastest(rate) as usize / 2, 0x1234_5679 + variant as u32);
                let mut sent = hdx_phase3(band, far, Size::Sixteen, 1000);
                sent.extend(control(side, 3.0));
                sent.extend(std::iter::repeat_n(0.0, shift));
                let page_at = sent.len();
                sent.extend(page(band, params, &data, turn));
                sent.extend(std::iter::repeat_n(0.0, FS as usize / 5));
                let hunt = page_at - FS as usize / 2;
                let reference = Reference::PpThenTrnAt(Size::Sixteen);
                let heard = recipient(&line(&sent, 0.0, 10.0, 50.0), band, far, Some((reference, 1000)), &[hunt], Some(params));
                let what = format!("{rate:?} high {} shift {shift} turn {turn}", band.high_carrier);
                let phase3 = heard.phase3_snr.unwrap_or_else(|| panic!("{what}: phase 3 never trained"));
                assert_eq!(heard.page_snrs.len(), 1, "{what}: pages trained");
                let resync = heard.page_snrs[0];
                // PP alone does as well as phase 3 did, from nothing.
                assert!(resync > phase3 - 1.5, "{what}: resync {resync:.1} dB, phase 3 {phase3:.1} dB");
                let errors = &heard.page_errors[0];
                let tracked = data_snr(params, data.len(), errors);
                assert!(tracked > 45.0, "{what}: data at {tracked:.1} dB");
                let wrong = wrong_bits(params, &data, &heard.pages[0]);
                assert_eq!(wrong, 0, "{what}: {wrong} bits wrong of B1 and {}", data.len());
            }
        }
    }

    #[test]
    fn pages_resync_through_noise_a_clock_offset_and_slips_between_them() {
        // Four pages, each after two to four seconds of the control channel
        // with a jitter buffer's slip somewhere in it, over a line 33 dB above
        // its noise and a far clock tens of ppm off: every page trains on its
        // PP alone to about what phase 3 did, 37 dB, and decodes from B1 on
        // without a bit wrong.
        for (rate, primary, ppm) in [(SymbolRate::S3429, 28_800, 40.0), (SymbolRate::S2400, 19_200, -70.0), (SymbolRate::S3000, 24_000, 25.0)] {
            let band = Band::new(rate, false);
            let far = Mode::Call;
            let params = data_mode(rate, primary, Code::States64, far);
            let mut sent = hdx_phase3(band, far, Size::Four, 600);
            let (mut hunts, mut datas) = (Vec::new(), Vec::new());
            for (n, (seconds, inserted, turn)) in [(2.0, true, 0.7), (4.0, false, 3.0), (2.5, true, 5.1), (3.0, false, 1.9)].into_iter().enumerate() {
                let gap = sent.len();
                sent.extend(control(dpsk::Side::Call, seconds));
                slip(&mut sent, gap + (seconds * FS / 2.0) as usize, inserted);
                // Hunting from the end of the control channel, as a recipient
                // that has heard it stop would.
                hunts.push(((sent.len() as f64) * (1.0 + ppm * 1e-6)) as usize);
                let data = random_bits(primary as usize / 3, 77 + n as u32);
                sent.extend(page(band, params, &data, turn));
                datas.push(data);
            }
            sent.extend(std::iter::repeat_n(0.0, FS as usize / 5));
            let reference = Reference::PpThenTrnAt(Size::Four);
            let heard = recipient(&line(&sent, ppm, 20.0, 33.0), band, far, Some((reference, 600)), &hunts, Some(params));
            assert_eq!(heard.page_snrs.len(), datas.len(), "{rate:?} at {ppm} ppm: pages trained {:?}", heard.page_snrs);
            let phase3 = heard.phase3_snr.expect("phase 3 trained");
            for (n, data) in datas.iter().enumerate() {
                let (snr, errors) = (heard.page_snrs[n], &heard.page_errors[n]);
                assert!(snr > 35.0 && snr > phase3 - 1.0, "{rate:?} page {n}: resync {snr:.1} dB, phase 3 {phase3:.1} dB");
                let tracked = data_snr(params, data.len(), errors);
                let wrong = wrong_bits(params, data, &heard.pages[n]);
                assert_eq!(wrong, 0, "{rate:?} at {ppm} ppm, page {n} ({snr:.1} dB, data {tracked:.1} dB): {wrong} bits wrong");
            }
        }
    }

    #[test]
    fn a_receiver_nothing_trained_resyncs_on_a_page_alone() {
        // Nothing kept from before: no taps, no carrier, no timing. PP alone
        // is all a resynchronisation has to go on, and it is enough. And the
        // grid may be set as soon as training begins, rather than once it is
        // done, with the same symbols from B1's first on.
        let band = Band::new(SymbolRate::S3429, true);
        let params = data_mode(SymbolRate::S3429, 33_600, Code::States32, Mode::Answer);
        let data = random_bits(20_000, 5);
        let mut sent = page(band, params, &data, 1.0);
        sent.extend(std::iter::repeat_n(0.0, FS as usize / 5));
        let mut rx = Receiver::new(band, FS);
        rx.hunt();
        let mut decoder = Decoder::new(params);
        let (mut trained, mut bits) = (None, Vec::new());
        for x in line(&sent, -30.0, 10.0, 50.0) {
            rx.feed(x);
            while let Some(heard) = rx.heard() {
                match heard {
                    Heard::S => {}
                    Heard::Reversal { at } => {
                        rx.train(Reference::Pp, Mode::Answer, at);
                        rx.set_grid(decoder.grid_scale(), decoder.extent());
                    }
                    Heard::Trained { snr_db } => trained = Some(snr_db),
                    Heard::Untrained => panic!("did not train"),
                    Heard::Symbol(symbol) => {
                        assert!(trained.is_some(), "a symbol before training");
                        decoder.feed(symbol.point);
                        bits.extend(decoder.take_bits());
                    }
                }
            }
        }
        let trained = trained.expect("never trained");
        assert!(trained > 45.0, "trained to {trained:.1} dB");
        assert_eq!(wrong_bits(params, &data, &bits), 0);
    }

    #[test]
    fn an_s_bar_that_pp_does_not_follow_is_hunted_past() {
        // S and S-bar with no PP after them, and a page close behind, whose S
        // comes while PP is still being looked for where the first S-bar put
        // it. Straight after that S-bar, the page's S-bar is found again in
        // what the receiver kept; 70 ms and more after it, the page's S is
        // found there or as it comes, and its S-bar as it comes.
        for rate in [SymbolRate::S2400, SymbolRate::S3429] {
            for silent in [false, true] {
                let band = Band::new(rate, false);
                let params = data_mode(rate, 14_400, Code::States16, Mode::Call);
                let data = random_bits(10_000, 9);
                let mut symbols: Vec<Complex> = (0..60).map(|n| at_unit(signals::s(n), Size::Four)).collect();
                symbols.extend((0..signals::S_BAR_SYMBOLS).map(|n| at_unit(signals::s_bar(n), Size::Four)));
                let page = page_symbols(band, params, &data, 0.0);
                let skipped = if silent { 0 } else { (0.070 * band.baud()) as usize };
                symbols.extend(&page[skipped..]);
                let mut sent = burst(band, symbols);
                sent.extend(std::iter::repeat_n(0.0, FS as usize / 5));
                let heard = recipient(&line(&sent, 0.0, 10.0, 45.0), band, Mode::Call, None, &[0], Some(params));
                assert_eq!(heard.untrained, 1, "{rate:?} silent {silent}: the first S-bar");
                assert_eq!(heard.page_snrs.len(), 1, "{rate:?} silent {silent}: the page's");
                assert_eq!(wrong_bits(params, &data, &heard.pages[0]), 0, "{rate:?} silent {silent}");
            }
        }
    }

    #[test]
    fn a_precoded_and_stretched_symbol_is_decided_where_it_was_sent() {
        // The loops are steered by how far each symbol is from where the
        // slicer says it should have been. For a far end that precodes and
        // encodes non-linearly that is nowhere near a point of the grid, and
        // a slicer told of both finds every symbol where it was sent.
        let framing = Framing::new(SymbolRate::S3429, 31_200, false, true).expect("a rate Table 8 has");
        let precoding = [(4096, -2048), (-1024, 512), (256, 0)];
        let params = Params { framing, code: Code::States16, nonlinear: true, precoding, mode: Mode::Answer };
        let decoder = Decoder::new(params);
        let (scale, limit, bend) = (decoder.grid_scale(), decoder.extent(), decoder.warp());
        assert!(bend.is_some());
        let symbols: Vec<Complex> = {
            let mut encoder = Encoder::new(params);
            let mut seed = 77u32;
            (0..4000)
                .map(|_| {
                    encoder.next_symbol(&mut || {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        seed & 1 == 1
                    })
                })
                .collect()
        };
        let band = Band::new(SymbolRate::S3429, false);
        let out_by = |rx: &mut Receiver| {
            let total: f64 = symbols.iter().map(|x| (rx.decide_tracked(*x).1 - *x).norm_sqr()).sum();
            (total / symbols.len() as f64).sqrt() * scale
        };
        let mut told = Receiver::new(band, FS);
        told.set_precoded_grid(scale, limit, bend, precoding);
        // The precoder rounds what it takes off to 1/128 of a grid unit.
        let out = out_by(&mut told);
        assert!(out < 0.02, "{out}");
        // And one told only of the grid is out by a good part of the
        // half-step that is as far out as a decision can be.
        let mut plain = Receiver::new(band, FS);
        plain.set_grid(scale, limit);
        assert!(out_by(&mut plain) > 0.5);
    }
}
