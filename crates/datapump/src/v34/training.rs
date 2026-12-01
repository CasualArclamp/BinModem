//! Phases 3 and 4 of the start-up (11.3 and 11.4): each end trains its
//! receiver on the other's signal, the two ask each other with J for the
//! constellation to train with next, train again, and settle what data mode
//! will be in MP sequences.
//!
//! From the answer modem, with the call modem's side beneath it (Figures 19
//! and 20):
//!
//! ```text
//! answer  INFO1a, 70 ms, S S' PP TRN J J J ...            S S' TRN     MP MP' E
//! call                          S S' PP TRN J J J ... J J' TRN   MP MP' E
//! ```
//!
//! S' is S-bar. Every change is set off by hearing the other end: the call
//! modem starts its S on hearing the answer modem's J, the answer modem falls
//! silent on hearing the call modem's S-bar, starts phase 4 on hearing its J,
//! and the call modem ends its J with J' on hearing the answer modem's S-bar
//! again. So each step waits a round trip, and the timers of 11.3.2 and 11.4.2
//! all count one or two of them.
//!
//! MD, the manufacturer-defined signal a modem may train its echo canceller
//! with, is never sent from here -- INFO1 says so -- but a far end that sends
//! one is waited out.
//!
//! Data mode can go back to MP without going back to the start (11.6 and
//! 11.7): either end sends S, S-bar and, for a new rate, TRN, then both swap
//! MP sequences at four points and send E and B1 again. A rate renegotiation
//! comes out at new rates, and a cleardown -- MP asking for nothing either
//! way -- ends the call.
//!
//! ```text
//! initiating  data S S' TRN MP MP MP MP' MP' E B1 data
//! responding  data             S S' TRN MP' MP' E B1 data
//! ```

use std::collections::VecDeque;

use dsp::Complex;

use super::constellation::Point;
use super::data::{Acquired, Acquirer, Channel, Decoder, Encoder, Params, Refinder};
use super::frame::Framing;
use super::info::{Info0, Info1a, Info1c, SymbolRate};
use super::link::{self, Deframer, LinkReport, Message};
use super::mp::{Coefficient, Finder, Found, Mp, Trellis};
use super::phase2::{self, Role};
use super::probe;
use super::qam::{Band, Transmitter};
use super::receiver::{self, Heard, Receiver, Reference};
use super::signals::{self, J_FOUR, J_PRIME, J_SIXTEEN, Reader, Sender, Size};
use super::trellis::Code;
use crate::v32::Mode;

/// How phases 3 and 4 are going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    /// Both ends have sent E, but no data mode could be set up between the
    /// two MPs -- no rate both ends enable.
    Done,
    /// In data mode: B1 has arrived, at these rates in bit/s.
    Connected { transmit: u32, receive: u32 },
    /// Data mode was up and the two ends are back at MP: a rate renegotiation
    /// or a cleardown, from either end.
    Retraining,
    /// A cleardown is over, and with it the call.
    ClearedDown,
    Failed(&'static str),
}

/// What phase 2 settled, as far as phases 3 and 4 need it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub role: Role,
    /// This end's transmitter.
    pub transmit: Band,
    pub pre_emphasis: u8,
    pub power_reduction: u8,
    /// The far end's transmitter, which this end's receiver listens to.
    pub receive: Band,
    /// The far end's MD, in 35 ms steps.
    pub far_md: u8,
    /// Seconds.
    pub round_trip: f64,
    /// Whether the far end's INFO0 set the CME bit, which stretches phase 4's
    /// wait for E to thirty seconds.
    pub far_cme: bool,
    /// Whether both ends have the 1664-point constellation rates above 28 800
    /// need.
    pub wide: bool,
}

impl Settings {
    /// From the INFO sequences: INFO1c is what the call modem found of the
    /// answer modem's transmitter, INFO1a what the answer modem found of the
    /// call modem's and the symbol rates both ways.
    pub fn new(role: Role, far: &Info0, info1c: &Info1c, info1a: &Info1a, round_trip: f64, wide: bool) -> Self {
        let towards_call = info1c.probed[info1a.answer_to_call.index() as usize];
        let towards_answer = info1a.probed;
        let call_band = Band::new(info1a.call_to_answer, towards_answer.high_carrier);
        let answer_band = Band::new(info1a.answer_to_call, towards_call.high_carrier);
        match role {
            Role::Call => Self {
                role,
                transmit: call_band,
                pre_emphasis: towards_answer.pre_emphasis,
                power_reduction: info1a.min_power_reduction,
                receive: answer_band,
                far_md: info1a.md_length,
                round_trip,
                far_cme: far.cme,
                wide,
            },
            Role::Answer => Self {
                role,
                transmit: answer_band,
                pre_emphasis: towards_call.pre_emphasis,
                power_reduction: info1c.min_power_reduction,
                receive: call_band,
                far_md: info1c.md_length,
                round_trip,
                far_cme: far.cme,
                wide,
            },
        }
    }
}

/// What this end's MP asks of the far end's transmitter past the rates: the
/// trellis code, non-linear encoding and the constellation shaping
/// (Table 20, bits 29:30, 32 and 33). Each is the receiving modem's choice:
/// "The encoder shall be selected by the receiving modem during Phase 4"
/// (9.6.3.2), and M "is selected during Phase 4" (9.2).
///
/// None leaves the choice to [`Asks::choose`]. Some forces it, for a test or
/// for a far end whose transmitter is known to send one of them wrongly. The
/// environment sets them as [`Asks::from_env`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Asks {
    pub trellis: Option<Trellis>,
    pub non_linear: Option<bool>,
    pub expanded: Option<bool>,
    /// Whether this end's MP is a Type 1 with precoding coefficients for the
    /// noise its equaliser leaves (9.6.2, Table 21). None is yes.
    pub precoding: Option<bool>,
    /// Whether this end's MP enables the 200 bit/s auxiliary channel (8.3,
    /// Table 20 bit 50). None is yes: the two ends' link reports ride on it
    /// (see [`link`]). "Auxiliary channel is used only if both modems set
    /// this bit to 1." The modem layer always says, from S75, which is off
    /// unless set: one server modem stopped answering V.42 with the bit on
    /// in this end's MP alone.
    pub auxiliary: Option<bool>,
    /// Whether this end changes its own receive rate and transmit level by
    /// what the link reports say, when the far end sends them. None is yes.
    pub automatic: Option<bool>,
    /// The highest data rate in either direction, as a multiple of 2400 (1 is
    /// 2400 bit/s, 14 is 33 600), that this end's MP allows. None is no limit
    /// other than the line. The data rate each way is the lower of the two
    /// MPs' (see [`negotiate`]), so this end alone sets a ceiling both ways.
    pub max_rate: Option<u8>,
}

/// The data rate, as a multiple of 2400, from which this end asks for
/// non-linear encoding: 28 800, where the constellations reach 512 points
/// and more (Table 10). 9.7's encoder moves the outer points out, where a
/// codec's companding and the line's other non-linear distortion do the
/// most harm (3.7: "improving distortion immunity near the perimeter of a
/// signal constellation"). At the lower rates the constellation is small and
/// its outer points are no closer than its inner ones.
pub const NON_LINEAR_FROM: u8 = 12;

impl Asks {
    /// From `BINMODEM_V34_TRELLIS` (16, 32 or 64), and
    /// `BINMODEM_V34_NONLINEAR`, `BINMODEM_V34_EXPANDED`,
    /// `BINMODEM_V34_PRECODING`, `BINMODEM_V34_AUXILIARY` and
    /// `BINMODEM_V34_AUTOMATIC` (0 or 1).
    /// Anything else, or nothing, is None.
    pub fn from_env() -> Self {
        let flag = |name: &str| match std::env::var(name).ok().as_deref().map(str::trim) {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        };
        let trellis = match std::env::var("BINMODEM_V34_TRELLIS").ok().as_deref().map(str::trim) {
            Some("16") => Some(Trellis::States16),
            Some("32") => Some(Trellis::States32),
            Some("64") => Some(Trellis::States64),
            _ => None,
        };
        Self {
            trellis,
            non_linear: flag("BINMODEM_V34_NONLINEAR"),
            expanded: flag("BINMODEM_V34_EXPANDED"),
            precoding: flag("BINMODEM_V34_PRECODING"),
            auxiliary: flag("BINMODEM_V34_AUXILIARY"),
            automatic: flag("BINMODEM_V34_AUTOMATIC"),
            max_rate: None,
        }
    }

    /// What to ask for when receiving at no more than `receive` times 2400
    /// on `rate`; `wide` is whether both ends have the 1664-point
    /// constellation. The trellis code, non-linear encoding, and expanded
    /// shaping, in that order.
    ///
    /// - The trellis code: 64 states. Its free distance is five times the
    ///   uncoded one, against four for the 16-state and 32-state codes (see
    ///   `trellis`'s tests), about a decibel more coding gain, and the
    ///   decoder here decodes all three.
    /// - Non-linear encoding from [`NON_LINEAR_FROM`].
    /// - Expanded shaping wherever the far transmitter has the points for it.
    ///   It gives shaping gain the minimum constellation does not (9.2: "a
    ///   larger value which allows the achievement of shaping gain"). With
    ///   the 1664-point constellation at both ends, every row of Table 10
    ///   fits. Without it, only where the expanded constellation is no larger
    ///   than the minimum one at 28 800, which a far end without it still
    ///   has to send.
    pub fn choose(&self, rate: SymbolRate, receive: u8, wide: bool) -> (Trellis, bool, bool) {
        let trellis = self.trellis.unwrap_or(Trellis::States64);
        let non_linear = self.non_linear.unwrap_or(receive >= NON_LINEAR_FROM);
        let fits = || {
            if wide {
                return true;
            }
            let points = |primary: u8, expanded: bool| {
                Framing::new(rate, u32::from(primary) * 2400, false, expanded).map_or(usize::MAX, |f| f.l)
            };
            let most = points(probe::ceiling(rate).min(12), false);
            points(receive, true) <= most
        };
        let expanded = self.expanded.unwrap_or_else(fits);
        (trellis, non_linear, expanded)
    }
}

/// How often this end sends a link report, in seconds. A report and its
/// framing take about 1.1 s of the auxiliary channel's 200 bit/s, which
/// leaves room for side channel bytes between them.
pub const REPORT_EVERY: f64 = 2.0;

/// How old the far end's last report may be, in seconds, and still count:
/// three reports' worth.
pub const FAR_FRESH: f64 = 3.0 * REPORT_EVERY;

/// The automatic actions (see `docs/design/v34-link-reports.md`).
///
/// No action within [`HOLD`] of the start of data mode or of the last rate
/// renegotiation, either end's, and no downward one within [`HOLD_DOWN`].
pub const HOLD: f64 = 20.0;
pub const HOLD_DOWN: f64 = 4.0;

/// Up a rate when the decoder's signal to noise has been at least this far
/// above what the next rate up needs for [`UP_AFTER`] seconds.
pub const UP_MARGIN_DB: f64 = 1.0;
pub const UP_AFTER: f64 = 10.0;

/// Down a rate when the decoder's signal to noise has been short of what the
/// receive rate needs by more than this, at [`SHORT_LOOKS`] looks in a row;
/// or when the
/// decoder has lost its place, or error control has seen damaged frames,
/// since the last look, with less than [`TROUBLE_MARGIN_DB`] to spare.
///
/// Three decibels: the rates the MPs choose sit at the edge of the same
/// allowance, and a call whose margin reads a decibel or two short of it in
/// data mode still decodes without an error.
pub const DOWN_MARGIN_DB: f64 = -3.0;

/// Looks in a row with the margin short that call for a rate down: six
/// seconds of it, past the few that an echo canceller takes to settle again
/// after the line or the far end's echo changes.
pub const SHORT_LOOKS: u32 = 3;

/// Looks in a row with the decoder losing its place or damaged frames, and
/// a thin margin, that call for a rate down. An echo canceller that has to
/// find the echo again leaves a look or two of errors and then none.
pub const TROUBLED_LOOKS: u32 = 2;

/// The margin, in dB, under which the decoder losing its place or damaged
/// frames count as the rate being too fast for the line.
pub const TROUBLE_MARGIN_DB: f64 = 1.0;

/// Damaged error control frames between two looks that count as trouble.
pub const DOWN_FRAME_ERRORS: u16 = 3;

/// The far end's received level, against its own transmit level, above
/// which this end lowers its transmit power, and below which it gives back a
/// reduction it made, in dB. The gap between them stops the level from
/// moving back and forth.
pub const LOUDEST_DB: f64 = probe::LOUDEST_DB;
pub const QUIETEST_DB: f64 = -30.0;

/// A received sample this far from zero or further, the same as the one
/// before it, is taken to be clipped: a flat top at full scale. A shaped
/// V.34 signal at this modem's own level has peaks past this already, but
/// never two the same in a row.
pub const CLIP: f64 = 0.99;

/// The signal to noise, in dB, that receiving at `rate` times 2400 at `baud`
/// symbols a second needs, by the same allowance [`Modem::make_mp`] and
/// phase 2's projections make.
fn snr_needed(rate: u8, baud: f64) -> f64 {
    let bits = f64::from(rate) * 2400.0 / baud;
    10.0 * ((2f64.powf(bits) - 1.0) * 10f64.powf(0.6)).log10()
}

/// The fastest rate, as a multiple of 2400, that `snr_db` carries at `baud`,
/// within `ceiling`.
fn rate_for(snr_db: f64, baud: f64, ceiling: u8) -> u8 {
    let snr = 10f64.powf(snr_db.min(60.0) / 10.0);
    let bits = (1.0 + snr / 10f64.powf(0.6)).log2();
    ((bits * baud / 2400.0).floor() as u8).clamp(1, ceiling)
}

/// The times the link reports go and the automatic actions wait, in
/// seconds: [`REPORT_EVERY`], [`HOLD`], [`HOLD_DOWN`] and [`UP_AFTER`] unless
/// a test wants them shorter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timing {
    pub report_every: f64,
    pub hold: f64,
    pub hold_down: f64,
    pub up_after: f64,
}

impl Default for Timing {
    fn default() -> Self {
        Self { report_every: REPORT_EVERY, hold: HOLD, hold_down: HOLD_DOWN, up_after: UP_AFTER }
    }
}

/// What the link reports have this end do, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A renegotiation to receive faster.
    Up,
    /// A renegotiation to receive slower, before the line forces a retrain.
    Down,
    /// A renegotiation to send at a new power reduction, in dB.
    Level(u8),
}

/// The link reports and the automatic actions, for one call.
#[derive(Debug, Clone, Default)]
struct Linking {
    deframer: Deframer,
    /// Side channel bytes come.
    side_in: Vec<u8>,
    /// When the next report goes, in samples, and its number.
    report_due: u64,
    sequence: u8,
    /// The last report this end sent, and the far end's last, with when it
    /// came.
    ours: Option<LinkReport>,
    far: Option<(LinkReport, u64)>,
    /// The received level, as a mean square, and samples at full scale since
    /// the last report.
    power: f64,
    clipped: u32,
    last_sample: f64,
    /// From whoever runs this: the echo canceller's return loss, error
    /// control's damaged frames, and retrains, for the reports.
    echo_loss_db: Option<f64>,
    frame_errors: u64,
    retrains: u32,
    /// For the actions: when data mode last began after a change, the
    /// counts at the last look, looks in a row short of the rate, and since
    /// when the margin has been enough to go up.
    settled_at: u64,
    strays_seen: u32,
    errors_seen: u64,
    short: u32,
    troubled: u32,
    room_since: Option<u64>,
    /// Actions taken, the last one, and a power reduction waiting for the
    /// renegotiation that brings it in.
    actions: u32,
    last_action: Option<Action>,
    pending_reduction: Option<u8>,
    timing: Timing,
}

/// The least prediction gain, in decibels, for which this end's MP gives the
/// far end precoding coefficients other than zero. Under it the noise is as
/// good as white, and precoding would only widen what the far end sends.
pub const PRECODING_GAIN_DB: f64 = 0.5;

/// The most that the sizes of the real and imaginary parts of the three
/// coefficients may add up to. 9.6.2: "The coefficients shall be constrained
/// such that the absolute value of the real and imaginary components of y(n)
/// always satisfy abs[yr,i(n)] <= 255." A point of the superconstellation is
/// at most 45 out (Figure 5), and the precoder moves it by at most 2w, w
/// being 2 at most (9-29); so x(n) is at most 47 out, p(n) at most this times
/// 47, and y(n) at most 47 more than that. Four keeps y(n) within 235.
pub const MOST_COEFFICIENTS: f64 = 4.0;

/// h(1), h(2) and h(3) as MP carries them (Table 21): 16-bit two's
/// complement, 14 bits after the point, "in the half-open interval (-2, 2)",
/// and scaled down together if need be to keep within
/// [`MOST_COEFFICIENTS`].
pub fn coefficients(h: [dsp::Complex; 3]) -> [Coefficient; 3] {
    let sum: f64 = h.iter().map(|c| c.re.abs() + c.im.abs()).sum();
    let scale = if sum > MOST_COEFFICIENTS { MOST_COEFFICIENTS / sum } else { 1.0 };
    let fixed = |v: f64| (v * scale * 16384.0).round().clamp(-32767.0, 32767.0) as i16;
    h.map(|c| (fixed(c.re), fixed(c.im)))
}

/// "70 ± 5 ms" of silence between INFO1a and the answer modem's S
/// (11.3.1.2.1).
const SILENCE_BEFORE_S: f64 = 0.070;

/// How long this end sends TRN for in phase 3: "at least 512T", and not
/// more than a round trip and two seconds with MD. The two real modems this
/// was checked against sent 1.1 and 1.9 s; a far receiver that trains slowly
/// is better served by more than the least.
const PHASE3_TRN: f64 = 1.0;

/// A round trip this long or longer goes through a network, and the echo
/// canceller looks for a reflection from its far end, in seconds.
pub const NETWORK_ECHO: f64 = 0.1;

/// On a network line, how much longer than the round trip this end's TRN of
/// phase 3 is, in seconds. The echo of TRN comes back one round trip after
/// TRN starts, and the canceller can only find and learn it from then on. A
/// TRN of 1 s on a SIP trunk with a round trip of 1 s gave it nothing.
const PHASE3_TRN_PAST_ROUND_TRIP: f64 = 1.0;

/// The longest TRN this end sends in phase 3, in seconds: the two real
/// modems sent up to 1.9 s, and one sent 2.6 s on a SIP trunk.
///
/// This was 2 s. A SIP trunk whose round trip went from 1.05 s to 1.17 s
/// (live-1796039986) then left 0.83 s of TRN's echo where there had been
/// 0.95 s, the canceller found no reflection in four calls of five, and the
/// far end came in at 28 dB in phase 4 where the cancelled calls had 33.
const MOST_PHASE3_TRN: f64 = 3.0;

/// How long this end sends TRN for in phase 3, in seconds, on a line with
/// this round trip.
fn phase3_trn(round_trip: f64) -> f64 {
    if round_trip >= NETWORK_ECHO {
        (round_trip + PHASE3_TRN_PAST_ROUND_TRIP).clamp(PHASE3_TRN, MOST_PHASE3_TRN)
    } else {
        PHASE3_TRN
    }
}

/// The least TRN there is in either phase.
const LEAST_TRN: usize = 512;

/// Phase 4's TRN from the call modem: "may continue sending TRN for up to
/// 2000 ms" (11.4.1.1.2); the answer modem's may run a round trip longer.
const MOST_TRN: f64 = 2.0;

/// TRN symbols of the far end's phase 4 heard before this end is trained
/// enough to send MP, over and above what training itself took.
const HEARD_TRN: usize = 64;

/// Slack on a far end's reply in the recovery timers, for this end's own
/// detection and transmit delays.
const SLACK: f64 = 0.3;

/// Whole MP' sequences sent before E. The recommendation asks only that the
/// one going out be finished, but on a VoIP call one of a jitter buffer's
/// twenty-millisecond slips can swallow a sequence whole -- three of sixteen
/// points' MP' fit in one -- and E after a single MP' is then E after none.
const MP_PRIME_REPEATS: usize = 8;

/// The round trips over the recommendation's own that this end waits for E
/// before giving up. The far end that answered the first call to reach phase 4
/// sent TRN for two and a half seconds of it, and its E came with less than a
/// second to spare; waiting longer costs nothing but the wait.
const E_PATIENCE: f64 = 1.0;

/// Whole MP' sequences the responding end of a cleardown sends before it
/// terminates. 11.7.2.3 has it terminate once it "has sent an MP' sequence",
/// and its MP' follows its S-bar with no TRN (11.7.2.2). But the initiating
/// end's descrambler fills from the first bits after S-bar, and so the first
/// MP' loses its frame sync there whatever the line. A second one is the
/// first the initiating end can read; a third is for a jitter buffer's slip,
/// as with [`MP_PRIME_REPEATS`].
const CLEARDOWN_MP_PRIME: usize = 3;

/// Symbols of S in a row before data mode believes the far end has stopped
/// sending data for a rate renegotiation or a cleardown.
const S_HEARD: usize = 24;

/// Seconds of TRN this end sends in a rate renegotiation before its MP.
///
/// Not for this end's receiver, which is trained already: for the far end's.
/// 11.6 has the procedure "also used to resynchronize the receiver", and a far
/// end that began one for that reason has lost its place in this end's
/// signal and needs a reference to find it again. dialup.world's modem sends
/// only about 140 symbols of TRN of its own. A provider's modem pool
/// (live-1789546478) sends 1.85 s of it every time, and was left unable to
/// read this end at all when this was 256 symbols. It never acknowledged
/// an MP, and a full retrain followed each time.
///
/// Cut short when the far end's MP arrives. 11.6 has TRN sent "until the
/// receiver is prepared to enter data mode. Then the Modulation Parameters
/// (MPs) sequence is sent", so an MP means the far receiver is ready.
///
/// A second still leaves room. An initiator gives up on E 2500 ms and two
/// round trips after its S-bar (11.6.2), and this end's E arrives a little
/// over two round trips plus this long after it, whatever the round trip is.
/// That leaves a margin of about 1.3 s.
const RENEGOTIATION_TRN: f64 = 1.0;

/// How often data mode's signal to noise is sampled, and how many samples
/// are kept, for an MP sent in a renegotiation.
const SNR_EVERY: f64 = 0.1;
const SNR_KEPT: usize = 20;

/// What reading the far end's data costs the trellis a 4D symbol, averaged, in
/// grid units squared, past which the decoder has lost its place: data mode
/// reads a few tenths on the lines V.34 has run over, and a decoder reading
/// from the wrong place well over one.
const STRAYED_COST: f64 = 1.0;

/// 2D symbols of that before looking for the place again: a third of a
/// second or so.
const STRAYED_SYMBOLS: usize = 1000;

/// Superframes in a row a refinder may find nothing near where the frames
/// were before the acquirer is left to look alone.
///
/// A refinder steps a trellis for each of 241 places at every symbol. With
/// 64 states that is a third of a processor, and a signal too poor to
/// decode kept one going without end. The second superframe is for a slip
/// that came after the search began. After that the frames are not near
/// where they were, or cannot be read at all, and the acquirer looks
/// everywhere for a fifth of the work.
const REFINDS: u32 = 2;

/// The far end's 2D symbols, while this end listens for its E, whose average
/// distance from sixteen points is past this -- or which the receiver cannot
/// lock on to as sixteen points at all -- for longer than a slip takes to find
/// again, with a signal there, for a data signal rather than MP.
const UNLIKE_ERROR: f64 = 0.02;
const UNLIKE_SYMBOLS: usize = 150;

/// A retrain's tone is detected when it has stood this long: "for more than
/// 50 ms" (11.5.1.2, 11.5.2.2).
const RETRAIN_TONE_HELD: f64 = 0.055;

/// How far above what sits 150 Hz either side of it the far end's tone has to
/// stand to be a retrain rather than the data or the four-point renegotiation
/// signal it might be mistaken for. A pure tone puts everything at its own
/// frequency; a data or MP signal fills the band and its neighbours alike.
const RETRAIN_TONE_CLEAR: f64 = 6.0;

/// Below this a retrain's tone is not there at all, however clear it stands.
const RETRAIN_TONE_AUDIBLE: f64 = 0.008;

/// The far end's role, whose tone this end listens for.
fn far_role(role: Role) -> Role {
    match role {
        Role::Call => Role::Answer,
        Role::Answer => Role::Call,
    }
}

/// A tone the far end holds to start a retrain (11.5), told from the data or a
/// renegotiation's four-point signal by being a pure tone: all of its energy
/// at one frequency and next to none 150 Hz off it.
#[derive(Debug, Clone)]
pub(crate) struct RetrainWatch {
    on: dsp::ToneDetector,
    below: dsp::ToneDetector,
    above: dsp::ToneDetector,
    held: u64,
    /// How loud the tone has to be, once it has stood long enough, to be a
    /// retrain.
    floor: f64,
    /// Whether the tone standing now has been taken for a retrain already.
    told: bool,
}

impl RetrainWatch {
    /// `far` is the tone the far end sends to start a retrain: Tone A at
    /// 2400 Hz from the answer modem, Tone B at 1200 Hz from the call modem.
    pub(crate) fn new(far: Role, fs: f64) -> Self {
        let freq = match far {
            Role::Call => 1200.0,
            Role::Answer => 2400.0,
        };
        Self {
            on: dsp::ToneDetector::new(freq, 10.0, fs),
            below: dsp::ToneDetector::new(freq - 150.0, 10.0, fs),
            above: dsp::ToneDetector::new(freq + 150.0, 10.0, fs),
            held: 0,
            floor: RETRAIN_TONE_AUDIBLE,
            told: false,
        }
    }

    /// For V.90's analogue modem, whose phase 2 heard the digital modem's
    /// tone B at `level`, if it did: a tone B less than half as loud is not
    /// the digital modem's (see [`phase2::TONE_B_FLOOR`]). With no level,
    /// the same watch as [`Self::new`].
    pub(crate) fn heard_before(mut self, level: Option<f64>) -> Self {
        if let Some(level) = level {
            self.floor = level * phase2::TONE_B_FLOOR;
        }
        self
    }

    /// Hear one sample, and say whether the tone has now stood long enough to
    /// be a retrain.
    ///
    /// The time is counted from when the tone is first audible and clear, and
    /// the floor judged when it is up. By then the detectors have come most
    /// of the way to the tone's level, and a tone B as loud as phase 2's, or
    /// a few decibels under it, is decided at the very sample it would be
    /// with no floor. Counted from when the tone passed the floor, the 55 ms
    /// would begin 17 ms into a tone at phase 2's level rather than 11, and
    /// 25 ms into one 3 dB under it, and the response 9.5.2.2/V.90 asks for
    /// "after detecting Tone B for more than 50 ms" would be that much late.
    pub(crate) fn feed(&mut self, x: f64, fs: f64) -> bool {
        self.on.feed(x);
        self.below.feed(x);
        self.above.feed(x);
        let clear = self.on.amplitude()
            > RETRAIN_TONE_CLEAR * self.below.amplitude().max(self.above.amplitude())
            && self.on.amplitude() > RETRAIN_TONE_AUDIBLE;
        self.held = if clear { self.held + 1 } else { 0 };
        self.told &= self.held > 0;
        let retrain = !self.told && self.held >= (RETRAIN_TONE_HELD * fs) as u64 && self.on.amplitude() > self.floor;
        self.told |= retrain;
        retrain
    }
}

/// What this end sends, and how it moves from one signal to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Segment {
    Silence,
    S,
    SBar,
    Pp,
    Trn,
    J,
    JPrime,
    Mp,
    E,
    /// B1, and data after it.
    Data,
}

/// Symbols for the transmitter, one at a time.
#[derive(Debug, Clone)]
struct Source {
    sender: Sender,
    segment: Segment,
    /// Symbols of the current segment given.
    count: usize,
    /// Bits of a J, J', MP or E still to go.
    queue: VecDeque<bool>,
    /// What follows S-bar: PP in phase 3 and TRN in phase 4.
    after_s_bar: Segment,
    /// The constellation of TRN, MP and E, which the far end's J chose. J
    /// and J' are four points always, and so is phase 3's TRN.
    size: Size,
    /// The segment to change to at the first place the current one can end.
    pending: Option<Segment>,
    /// What this end's J asks for.
    ask: Size,
    mp: Mp,
    /// Whether the MP going out now has the acknowledge bit.
    sending_acknowledged: bool,
    /// Whole MP' sequences sent.
    acknowledged: usize,
    /// Symbols of silence given since the last signal, and how many there
    /// have to be before a change out of it is taken.
    silent: usize,
    hold: usize,
    /// Data mode's encoder, made ready before E goes so that B1 follows it
    /// with nothing between.
    encoder: Option<Encoder>,
    /// Data waiting to go.
    data: VecDeque<bool>,
}

fn grid(point: Point, size: Size) -> Complex {
    Complex::new(f64::from(point.0), f64::from(point.1)).scale(receiver::unit(size))
}

impl Source {
    fn new(mode: Mode, ask: Size) -> Self {
        Self {
            sender: Sender::new(mode),
            segment: Segment::Silence,
            count: 0,
            queue: VecDeque::new(),
            after_s_bar: Segment::Pp,
            size: Size::Four,
            pending: None,
            ask,
            mp: Mp::default(),
            sending_acknowledged: false,
            acknowledged: 0,
            silent: 0,
            hold: 0,
            encoder: None,
            data: VecDeque::new(),
        }
    }

    fn start(&mut self, segment: Segment) {
        self.segment = segment;
        self.count = 0;
        self.silent = 0;
        self.queue.clear();
        match segment {
            // "The scrambler is initialized to zero prior to transmission of
            // the TRN signal" (10.1.3.8).
            Segment::Trn => self.sender.restart(),
            Segment::JPrime => self.queue.extend(J_PRIME),
            Segment::E => self.queue.extend(std::iter::repeat_n(true, signals::E_BITS)),
            _ => {}
        }
    }

    /// Move to `segment` at the next place the current one can end: straight
    /// away from silence or TRN, and at the end of a whole sequence from J or
    /// MP.
    fn change(&mut self, segment: Segment) {
        self.pending = Some(segment);
    }

    /// Bits for one symbol of a differential sequence at `size`.
    fn differential(&mut self, size: Size) -> Complex {
        let bits: Vec<bool> = (0..size.bits()).map(|_| self.queue.pop_front().unwrap_or(true)).collect();
        self.count += 1;
        grid(self.sender.differential(&bits), size)
    }

    fn next(&mut self) -> Complex {
        loop {
            match self.segment {
                Segment::Silence => {
                    if self.silent >= self.hold
                        && let Some(next) = self.pending.take()
                    {
                        self.hold = 0;
                        self.start(next);
                        continue;
                    }
                    self.silent += 1;
                    return Complex::ZERO;
                }
                Segment::S => {
                    if self.count == signals::S_SYMBOLS {
                        self.start(Segment::SBar);
                        continue;
                    }
                    self.count += 1;
                    return grid(signals::s(self.count - 1), Size::Four);
                }
                Segment::SBar => {
                    if self.count == signals::S_BAR_SYMBOLS {
                        let next = self.after_s_bar;
                        self.start(next);
                        continue;
                    }
                    self.count += 1;
                    return grid(signals::s_bar(self.count - 1), Size::Four);
                }
                Segment::Pp => {
                    if self.count == signals::PP_SYMBOLS {
                        self.start(Segment::Trn);
                        continue;
                    }
                    self.count += 1;
                    return signals::pp(self.count - 1).into();
                }
                Segment::Trn => {
                    if let Some(next) = self.pending.take() {
                        self.start(next);
                        continue;
                    }
                    self.count += 1;
                    let size = if self.after_s_bar == Segment::Pp { Size::Four } else { self.size };
                    return grid(self.sender.trn(size), size);
                }
                Segment::J | Segment::Mp => {
                    if self.queue.is_empty() {
                        if self.segment == Segment::Mp && self.count > 0 && self.sending_acknowledged {
                            self.acknowledged += 1;
                        }
                        if let Some(next) = self.pending.take() {
                            self.start(next);
                            continue;
                        }
                        if self.segment == Segment::J {
                            self.queue.extend(self.ask.j());
                        } else {
                            self.queue.extend(self.mp.to_bits());
                            self.sending_acknowledged = self.mp.acknowledge;
                            self.count = self.count.max(1);
                        }
                    }
                    let size = if self.segment == Segment::J { Size::Four } else { self.size };
                    return self.differential(size);
                }
                Segment::JPrime => {
                    if self.queue.is_empty() {
                        self.start(Segment::Trn);
                        continue;
                    }
                    return self.differential(Size::Four);
                }
                Segment::E => {
                    if self.queue.is_empty() {
                        // 11.4.1.1.4 and 11.4.1.2.4: "After sending an E
                        // sequence, the ... modem shall send B1".
                        let next = if self.encoder.is_some() { Segment::Data } else { Segment::Silence };
                        self.start(next);
                        continue;
                    }
                    let size = self.size;
                    return self.differential(size);
                }
                Segment::Data => {
                    // Data stops where it stands for S (11.6.1.1.1, 11.6.1.2.2).
                    if let Some(next) = self.pending.take() {
                        self.start(next);
                        continue;
                    }
                    let Some(encoder) = self.encoder.as_mut() else {
                        self.start(Segment::Silence);
                        continue;
                    };
                    // B1 is one data frame of scrambled ones (10.1.3.1): the
                    // encoder's first data frame takes ones whatever is
                    // waiting.
                    let b1 = encoder.mapping_frames() < encoder.params().framing.p as u64;
                    let data = &mut self.data;
                    self.count += 1;
                    return encoder.next_symbol(&mut || if b1 { true } else { data.pop_front().unwrap_or(true) });
                }
            }
        }
    }
}

/// What the far end's symbols come to.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    J(Size),
    JPrime,
    Mp(Mp),
    E,
}

/// Reads the far end's symbols into bits and picks out J, J', MP and E.
#[derive(Debug, Clone)]
struct Listening {
    reader: Reader,
    size: Size,
    /// Reading TRN, which is not differentially encoded; after the first
    /// symbol that is not scrambled ones, everything is.
    trn: bool,
    /// Symbols let go while the descrambler fills with what it is reading.
    grace: usize,
    /// TRN symbols that descrambled to ones.
    trn_symbols: usize,
    /// The last 32 differentially decoded bits.
    bits: VecDeque<bool>,
    finder: Finder,
    j: Option<Size>,
    mp_found: bool,
    j_prime: bool,
    /// For a test: an E that never arrives, as a slip can make it.
    #[cfg(test)]
    deaf_to_e: bool,
}

impl Listening {
    fn new(far: Mode) -> Self {
        Self {
            reader: Reader::new(far),
            size: Size::Four,
            trn: false,
            grace: 0,
            trn_symbols: 0,
            bits: VecDeque::new(),
            finder: Finder::new(),
            j: None,
            mp_found: false,
            j_prime: false,
            #[cfg(test)]
            deaf_to_e: false,
        }
    }

    /// TRN at `size` from here, from a scrambler this end's descrambler has
    /// not followed.
    fn begin_trn(&mut self, size: Size) {
        self.size = size;
        self.trn = true;
        self.grace = 24 / size.bits() + 1;
        self.trn_symbols = 0;
        self.bits.clear();
    }

    fn symbol(&mut self, point: Point) -> Vec<Event> {
        let mut events = Vec::new();
        if self.trn {
            let before = self.reader.clone();
            let bits = self.reader.trn(point, self.size);
            if self.grace > 0 {
                self.grace -= 1;
                return events;
            }
            if bits.iter().all(|b| *b) {
                self.trn_symbols += 1;
                return events;
            }
            self.reader = before;
            self.trn = false;
        }
        for bit in self.reader.differential(point, self.size) {
            self.bits.push_back(bit);
            if self.bits.len() > 32 {
                self.bits.pop_front();
            }
            match self.finder.feed(bit) {
                Some(Found::Mp(mp)) => {
                    self.mp_found = true;
                    events.push(Event::Mp(mp));
                }
                // Twenty ones could be anything before an MP has been read.
                #[cfg(test)]
                Some(Found::E) if self.deaf_to_e => {}
                Some(Found::E) if self.mp_found => events.push(Event::E),
                _ => {}
            }
        }
        if self.size == Size::Four && self.bits.len() == 32 {
            let (older, newer): (Vec<bool>, Vec<bool>) = (self.bits.range(..16).copied().collect(), self.bits.range(16..).copied().collect());
            if self.j.is_none() {
                for j in [Size::Four, Size::Sixteen] {
                    if older == j.j() && newer == j.j() {
                        self.j = Some(j);
                        events.push(Event::J(j));
                    }
                }
            } else if !self.j_prime && newer == J_PRIME && (older == J_FOUR || older == J_SIXTEEN) {
                self.j_prime = true;
                events.push(Event::JPrime);
            }
        }
        events
    }
}

/// Watches the far end's equalised symbols for S, and then for S turning into
/// S-bar: how a rate renegotiation or a cleardown begins in data mode.
///
/// S is point 0 and point 0 turned a quarter, alternately, so each symbol is a
/// quarter turn from the one before and the same as the one before that --
/// which scrambled data keeps up for a symbol or two and never for twenty-four,
/// even at 4800 where data is four points too. S-bar is S turned half way, so
/// where one becomes the other, two symbols in a row are opposite the ones two
/// before them.
#[derive(Debug, Clone, Default)]
pub struct SWatch {
    last: VecDeque<Complex>,
    run: usize,
    pub heard: bool,
    flips: usize,
    /// Symbols since S was heard.
    pub since: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watched {
    Nothing,
    S,
    SBar,
}

impl SWatch {
    pub fn feed(&mut self, y: Complex) -> Watched {
        self.last.push_back(y);
        if self.last.len() > 3 {
            self.last.pop_front();
        }
        if self.last.len() < 3 {
            return Watched::Nothing;
        }
        let (two_back, one_back) = (self.last[0], self.last[1]);
        // Four points at unit power sit at magnitude one, a squared distance
        // of two from their neighbours.
        let near = |a: Complex, b: Complex| (a - b).norm_sqr() < 0.1;
        let point = (0.6..1.5).contains(&y.norm_sqr());
        let quarter = near(y, one_back * Complex::I) || near(y, -(one_back * Complex::I));
        if !self.heard {
            self.run = if point && quarter && near(y, two_back) { self.run + 1 } else { 0 };
            if self.run >= S_HEARD {
                self.heard = true;
                return Watched::S;
            }
            return Watched::Nothing;
        }
        self.since += 1;
        self.flips = if point && quarter && near(y, -two_back) { self.flips + 1 } else { 0 };
        if self.flips == 2 {
            return Watched::SBar;
        }
        Watched::Nothing
    }
}

/// Where phases 3 and 4 have got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    // The call modem.
    CallAwaitS,
    CallTraining,
    CallAwaitJ,
    CallSendTraining,
    CallAwaitS4,
    CallTraining4,
    CallMp,
    // The answer modem.
    AnswerSendTraining,
    AnswerAwaitS,
    AnswerTraining,
    AnswerAwaitJ,
    AnswerPhase4,
    AnswerMp,
    // Both.
    Data,
    /// Back at MP from data mode, as either end (11.6, 11.7).
    Renegotiation,
    Finished,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::CallAwaitS | Self::AnswerAwaitS => "V.34 phase 3: listening for S",
            Self::CallTraining | Self::AnswerTraining => "V.34 phase 3: training",
            Self::CallAwaitJ | Self::AnswerAwaitJ => "V.34 phase 3: listening for J",
            Self::CallSendTraining | Self::AnswerSendTraining => "V.34 phase 3: sending PP and TRN",
            Self::CallAwaitS4 => "V.34 phase 4: listening for S",
            Self::CallTraining4 | Self::AnswerPhase4 => "V.34 phase 4: training",
            Self::CallMp | Self::AnswerMp => "V.34 phase 4: MP",
            Self::Data => "V.34 data",
            Self::Renegotiation => "V.34 rate renegotiation",
            Self::Finished => "V.34 phase 4 done",
        }
    }
}

/// Phases 3 and 4, one end of them.
#[derive(Debug, Clone)]
pub struct Modem {
    settings: Settings,
    fs: f64,
    now: u64,
    stage: Stage,
    status: Status,
    /// A sample to give up at, and what to say.
    deadline: Option<(u64, &'static str)>,
    /// Where it had got to when it gave up.
    stopped_at: &'static str,
    tx: Transmitter,
    source: Source,
    rx: Receiver,
    listening: Listening,
    far_mode: Mode,
    /// Waiting out the far end's MD until this sample.
    md_until: Option<u64>,
    md_waited: bool,
    /// Symbols of phase 3's TRN to send.
    trn_symbols: usize,

    far_asked: Option<Size>,
    phase3_snr: Option<f64>,
    phase4_snr: Option<f64>,
    ours: Option<Mp>,
    far_mp: Option<Mp>,
    far_acknowledged: bool,
    far_e: bool,
    sent_e: bool,

    /// Data mode's decoder, once the far end's E has come.
    decoder: Option<Decoder>,
    /// Bits of the far end's B1 still to come, and how many of them were not
    /// the ones B1 is.
    b1_left: usize,
    b1_errors: usize,
    /// Data received.
    received: Vec<bool>,

    /// The far end's S, in data mode and in a renegotiation this end began.
    s_watch: SWatch,
    /// Whether the far end's S-bar has been heard in this renegotiation, and
    /// so its MP is being listened for.
    far_s_bar: bool,
    /// Whether this end began the renegotiation, and whether it is a
    /// cleardown -- one this end began, or one the far end's MP asks for.
    initiated: bool,
    clearing: bool,
    /// Renegotiations since the call began, either end's.
    renegotiations: u32,
    /// The most this end's MP offers to receive, if less than it could.
    receive_cap: Option<u8>,
    /// Data mode's signal to noise, sampled every [`SNR_EVERY`], newest last,
    /// and when it was last sampled.
    data_snr: VecDeque<f64>,
    data_snr_at: u64,
    /// The precoding coefficients this end's transmitter uses: zero until a
    /// Type 1 MP says otherwise, and kept through a Type 0 one.
    precoding: [super::mp::Coefficient; 3],

    /// Looking for where the far end's data frames are, and the receiver's
    /// slips as last seen, since one is a reason to look.
    acquirer: Option<Acquirer>,
    /// Beside the acquirer after a slip: looks for the frames near where
    /// they were, and is usually sure of them long before the acquirer.
    refinder: Option<Refinder>,
    /// Superframes in a row the refinder has found nothing in.
    refinds: u32,
    /// Times the refinder found the frames before the acquirer did.
    refound: u32,
    slips_seen: u32,
    /// 2D symbols the decoder has cost what a lost place does, in a row.
    strayed: usize,
    /// While listening for E: how far from sixteen points the far end's
    /// symbols are, averaged, for how many symbols in a row too far, and for
    /// how many they have been any way off at all -- which is how far back
    /// the loops were last taught by symbols that were what they seemed.
    unlike: f64,
    unlike_run: usize,
    off_run: usize,
    /// Times the frames were found again.
    found_again: u32,

    /// The far end's retrain tone, watched for whenever a call is up (11.5).
    retrain_watch: RetrainWatch,
    /// Set once a full retrain is called for -- the far end's tone was heard,
    /// or a renegotiation this end began went unanswered (11.6.2) -- so the
    /// start-up above can go back to phase 2. Read once and cleared.
    wants_retrain: bool,
    /// What this end's MP asks of the far end's transmitter.
    asks: Asks,
    /// The precoding coefficients the far end's transmitter uses, as this
    /// end's MPs last gave them: zero until a Type 1 MP goes, and kept
    /// through a Type 0 one (9.6.2, 10.1.3.9).
    receive_precoding: [Coefficient; 3],
    /// The channel the far end's precoder was told of, put back in before
    /// the decoder, while the far end precodes (see [`Channel`]).
    channel: Option<Channel>,
    /// The auxiliary channel's bits: to go, while there is no encoder to take
    /// them, and come.
    auxiliary_out: VecDeque<bool>,
    auxiliary_in: Vec<bool>,
    /// The link reports both ways, and what they have this end do.
    linking: Linking,
    /// The power reduction this end's transmitter makes now, in dB.
    reduction: u8,
}

impl Modem {
    /// Phase 3 from its start: for the answer modem the moment INFO1a has
    /// gone, for the call modem the moment it has arrived.
    pub fn new(settings: Settings, fs: f64) -> Self {
        let (own, far) = match settings.role {
            Role::Call => (Mode::Call, Mode::Answer),
            Role::Answer => (Mode::Answer, Mode::Call),
        };
        // Sixteen points for the far end's phase 4, as both real modems
        // asked of theirs.
        let ask = Size::Sixteen;
        let mut modem = Self {
            settings,
            fs,
            now: 0,
            stage: match settings.role {
                Role::Call => Stage::CallAwaitS,
                Role::Answer => Stage::AnswerSendTraining,
            },
            status: Status::Running,
            deadline: None,
            stopped_at: "",
            tx: Transmitter::new(settings.transmit, settings.pre_emphasis, settings.power_reduction, fs),
            source: Source::new(own, ask),
            rx: Receiver::new(settings.receive, fs),
            listening: Listening::new(far),
            far_mode: far,
            md_until: None,
            md_waited: false,
            trn_symbols: (phase3_trn(settings.round_trip) * settings.transmit.baud()) as usize,
            far_asked: None,
            phase3_snr: None,
            phase4_snr: None,
            ours: None,
            far_mp: None,
            far_acknowledged: false,
            far_e: false,
            sent_e: false,
            decoder: None,
            b1_left: 0,
            b1_errors: 0,
            received: Vec::new(),
            s_watch: SWatch::default(),
            far_s_bar: false,
            initiated: false,
            clearing: false,
            renegotiations: 0,
            receive_cap: None,
            data_snr: VecDeque::with_capacity(SNR_KEPT),
            data_snr_at: 0,
            precoding: [(0, 0); 3],
            acquirer: None,
            refinder: None,
            refinds: 0,
            refound: 0,
            slips_seen: 0,
            strayed: 0,
            unlike: 0.0,
            unlike_run: 0,
            off_run: 0,
            found_again: 0,
            retrain_watch: RetrainWatch::new(far_role(settings.role), fs),
            wants_retrain: false,
            asks: Asks::from_env(),
            receive_precoding: [(0, 0); 3],
            channel: None,
            auxiliary_out: VecDeque::new(),
            auxiliary_in: Vec::new(),
            linking: Linking::default(),
            reduction: settings.power_reduction,
        };
        match settings.role {
            Role::Call => {
                modem.rx.hunt();
                // 11.3.2.1.1: J within 2800 ms and two round trips of INFO1c.
                modem.deadline = Some((modem.samples(2.8 + 2.0 * settings.round_trip + SLACK), "no J from the answer modem"));
            }
            Role::Answer => {
                // Silence, then S. The pulse reaches this many symbols ahead
                // of the line, and they count towards the silence.
                let silence = (SILENCE_BEFORE_S * settings.transmit.baud()).round() as usize;
                modem.source.hold = silence.saturating_sub(Transmitter::lookahead());
                modem.source.after_s_bar = Segment::Pp;
                modem.source.change(Segment::S);
            }
        }
        modem
    }

    fn samples(&self, seconds: f64) -> u64 {
        self.now + (seconds * self.fs).round() as u64
    }

    fn rtd(&self) -> f64 {
        self.settings.round_trip
    }

    /// Whether phase 4 has begun: each end has trained on the other's phase 3
    /// at the symbol rates phase 2 settled, as far as this end can tell.
    pub fn in_phase4(&self) -> bool {
        matches!(self.stage, Stage::CallTraining4 | Stage::CallMp | Stage::AnswerPhase4 | Stage::AnswerMp)
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// What this end's MP is to ask of the far end's transmitter, from the
    /// next MP it makes.
    pub fn set_asks(&mut self, asks: Asks) {
        self.asks = asks;
    }

    pub fn asks(&self) -> Asks {
        self.asks
    }

    /// Whether this end is sending the TRN of phase 3.
    ///
    /// That is the one stretch of the start-up in which the far end is
    /// silent and this end sends a signal with no pattern in it (11.3.1.1,
    /// 11.3.1.2): the answer modem sends its TRN before the call modem has
    /// sent anything, and stops its J when it hears the call modem's S. An
    /// echo canceller trains here and nowhere else.
    pub fn training_echo(&self) -> bool {
        matches!(self.stage, Stage::AnswerSendTraining | Stage::CallSendTraining) && self.source.segment == Segment::Trn
    }

    /// How long this end sends the TRN of phase 3 for, in seconds.
    pub fn training_echo_seconds(&self) -> f64 {
        self.trn_symbols as f64 / self.settings.transmit.baud()
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn phase(&self) -> &'static str {
        match self.status {
            Status::Failed(_) => self.stopped_at,
            Status::ClearedDown => "V.34 cleared down",
            _ if self.stage == Stage::Renegotiation && self.clearing => "V.34 cleardown",
            _ => self.stage.name(),
        }
    }

    /// Rate renegotiations and cleardowns since the call began, from either
    /// end.
    pub fn renegotiations(&self) -> u32 {
        self.renegotiations
    }

    /// Times data mode's frames were found again from the data itself: after
    /// a slip, a decoder that had lost its place, or an E that never came.
    pub fn found_again(&self) -> u32 {
        self.found_again
    }

    /// Of [`Self::found_again`], the times the place was found near where
    /// the frames had been, before a whole superframe was read.
    pub fn refound(&self) -> u32 {
        self.refound
    }

    /// Start a rate renegotiation from data mode (11.6.1.1), offering to
    /// receive no faster than `receive`, a multiple of 2400. False, and
    /// nothing done, outside data mode.
    pub fn renegotiate(&mut self, receive: u8) -> bool {
        if self.stage != Stage::Data {
            return false;
        }
        self.receive_cap = Some(receive);
        self.begin_renegotiation(true);
        true
    }

    /// End the call from data mode the way 11.7.1 does: S, S-bar, and MP
    /// asking for nothing either way until both ends are sending MP'. False,
    /// and nothing done, outside data mode.
    pub fn clear_down(&mut self) -> bool {
        if self.stage != Stage::Data {
            return false;
        }
        self.clearing = true;
        self.begin_renegotiation(true);
        // "transmit signal S-bar for 16T, and send MP sequences requesting
        // zeroes" -- no TRN.
        let ours = self.make_mp();
        self.set_ours(ours);
        self.source.mp = ours;
        self.source.after_s_bar = Segment::Mp;
        true
    }

    /// Back from data mode to S, S-bar and MP (11.6.1.1.1, 11.6.1.2.2).
    ///
    /// The responding end starts on hearing S rather than on S turning into
    /// S-bar, which is the recommendation's cue, and so is some thirty
    /// milliseconds sooner: the first live renegotiation was begun by a far end
    /// that gave up on an answer a round trip and a quarter of a second after
    /// its S-bar, and over VoIP every millisecond of that went on the line.
    fn begin_renegotiation(&mut self, initiating: bool) {
        self.renegotiations += 1;
        if !initiating {
            self.linking.pending_reduction = None;
        }
        self.initiated = initiating;
        self.status = Status::Retraining;
        self.acquirer = None;
        self.refinder = None;
        self.b1_left = 0;
        self.listening = Listening::new(self.far_mode);
        self.far_s_bar = false;
        if initiating {
            // The far end goes on sending data until it hears this end's S,
            // and that data is still data: 104 is clamped on hearing the far
            // end's S (11.6.1.1.2), not before.
            self.s_watch = SWatch::default();
        } else {
            self.clamp();
        }
        self.far_mp = None;
        self.far_acknowledged = false;
        self.far_e = false;
        self.sent_e = false;
        self.ours = None;
        // "The TRN signal and the MP and E sequences are all sent using a
        // 4-point constellation during rate renegotiation."
        self.source.size = Size::Four;
        self.source.after_s_bar = Segment::Trn;
        self.source.acknowledged = 0;
        self.source.sending_acknowledged = false;
        if let Some(mut encoder) = self.source.encoder.take() {
            // Auxiliary bits not yet sent go with the next data mode.
            for bit in encoder.unsent_auxiliary().into_iter().rev() {
                self.auxiliary_out.push_front(bit);
            }
        }
        self.source.change(Segment::S);
        // 11.6.2: E within 2500 ms and two round trips of this end's S-bar if
        // it began, three if it answered; CME makes it thirty seconds.
        let trips = if initiating { 2.0 } else { 3.0 };
        let wait = if self.settings.far_cme { 30.0 } else { 2.5 + (trips + E_PATIENCE) * self.rtd() + SLACK + 0.05 };
        self.deadline = Some((self.samples(wait), "no E in the rate renegotiation"));
        self.enter(Stage::Renegotiation);
    }

    /// The far end's S: clamp 104 and decide against four points.
    fn clamp(&mut self) {
        self.decoder = None;
        self.refinder = None;
        self.channel = None;
        self.rx.set_size(Size::Four);
    }

    /// Look for where the far end's data frames are, from its data.
    ///
    /// Where they were is known when a decoder was reading them, or a
    /// refinder looking for them: then a refinder looks near there too.
    fn search(&mut self) {
        let Some(params) = self.receive_params() else { return };
        let expected = match (self.decoder.as_ref(), self.refinder.as_ref()) {
            (Some(decoder), _) => Some(decoder.position()),
            (None, Some(refinder)) => Some(refinder.expected_now()),
            (None, None) => None,
        };
        if self.decoder.is_none() && self.acquirer.is_none() {
            // From listening for E: the far end's data has been decided as
            // sixteen points since the error first rose, and every loop
            // taught by the decisions.
            self.rx.rewind(self.off_run as u64 + 32);
        }
        let params = self.receive_with(params);
        // With the same parameters as the acquirer, and fed the same points:
        // after the channel, where the far end precodes.
        self.refinder = expected.map(|at| Refinder::new(params, at));
        let acquirer = Acquirer::new(params);
        self.decoder = None;
        self.acquirer = Some(acquirer);
        self.strayed = 0;
        self.unlike = 0.0;
        self.unlike_run = 0;
        self.off_run = 0;
    }

    /// The far end's data, decoded, to where it goes: B1's ones counted, and
    /// everything after them received.
    fn take_decoded(&mut self) {
        let Some(decoder) = self.decoder.as_mut() else { return };
        self.auxiliary_in.extend(decoder.take_auxiliary());
        for bit in decoder.take_bits() {
            if self.b1_left > 0 {
                self.b1_left -= 1;
                self.b1_errors += usize::from(!bit);
            } else {
                self.received.push(bit);
            }
        }
    }

    /// While MP' comes and E is waited for: a far end whose symbols have
    /// stopped being sixteen points, with the receiver locked on to them, has
    /// gone into data mode, and its E was lost -- the second live call to
    /// reach MP' had a VoIP slip land on it.
    fn watch_for_lost_e(&mut self, error: f64) {
        let waiting = matches!(self.stage, Stage::CallMp | Stage::AnswerMp | Stage::Renegotiation)
            && self.far_acknowledged
            && !self.far_e
            && (self.stage != Stage::Renegotiation || self.far_s_bar);
        if !waiting {
            return;
        }
        self.unlike += 0.05 * (error - self.unlike);
        let unlike = self.unlike > UNLIKE_ERROR || self.rx.is_lost();
        self.unlike_run = if unlike && self.rx.level() > 1e-4 { self.unlike_run + 1 } else { 0 };
        // A tenth of the way there is off already.
        self.off_run = if self.unlike > 0.1 * UNLIKE_ERROR || self.rx.is_lost() { self.off_run + 1 } else { 0 };
        if self.unlike_run > UNLIKE_SYMBOLS {
            self.search();
        }
    }

    /// The far end's S turned into S-bar: its TRN or MP is next.
    fn heard_far_s_bar(&mut self) {
        self.far_s_bar = true;
        self.listening = Listening::new(self.far_mode);
        self.listening.begin_trn(Size::Four);
        // Past the rest of S-bar, which the watch heard two symbols of.
        self.listening.grace += signals::S_BAR_SYMBOLS - 2;
    }

    /// The constellation the far end's J asked this end to train it with.
    pub fn far_asked(&self) -> Option<Size> {
        self.far_asked
    }

    /// What this end's J asked for.
    pub fn asked(&self) -> Size {
        self.source.ask
    }

    /// Signal to noise this end's receiver trained to in each phase.
    pub fn phase3_snr(&self) -> Option<f64> {
        self.phase3_snr
    }

    pub fn phase4_snr(&self) -> Option<f64> {
        self.phase4_snr
    }

    /// The decisions' signal to noise now.
    pub fn snr(&self) -> f64 {
        self.rx.snr_db()
    }

    /// The far end's last symbol, equalised, at unit mean power.
    pub fn constellation_point(&self) -> Option<(f64, f64)> {
        self.rx.last_point().map(Into::into)
    }

    /// Points the far end's signal is being decided against: four or sixteen
    /// in training, and data mode's L once B1 has begun.
    ///
    /// Also data mode's L while the frames are looked for again after a
    /// slip: the symbols are still data mode's. The receiver's own size is
    /// what phase 4 left, sixteen, and a scope drawn to it showed the data
    /// zoomed in, as "16QAM", for as long as each search took.
    pub fn constellation_size(&self) -> usize {
        match (self.decoder.as_ref(), self.acquirer.as_ref(), self.rx.size()) {
            (Some(decoder), _, _) => decoder.params().framing.l,
            (None, Some(acquirer), _) => acquirer.points(),
            (None, None, Size::Four) => 4,
            (None, None, Size::Sixteen) => 16,
        }
    }

    /// The largest coordinate those points reach, at the unit mean power
    /// [`Self::constellation_point`] reports them in: 1/sqrt(2) for four,
    /// 3/sqrt(10) for sixteen, and about one and a half for data mode's
    /// shaped hundreds.
    pub fn constellation_peak(&self) -> f64 {
        match (self.decoder.as_ref(), self.acquirer.as_ref(), self.rx.size()) {
            (Some(decoder), _, _) => decoder.peak(),
            (None, Some(acquirer), _) => acquirer.peak(),
            (None, None, Size::Four) => std::f64::consts::FRAC_1_SQRT_2,
            (None, None, Size::Sixteen) => 3.0 / 10f64.sqrt(),
        }
    }

    /// The far clock against this end's, as the receiver's timing loop has
    /// it, in parts per million.
    pub fn drift_ppm(&self) -> f64 {
        self.rx.drift_ppm()
    }

    /// Jumps in the far end's signal the receiver found and followed: a VoIP
    /// jitter buffer's slips.
    pub fn slips(&self) -> u32 {
        self.rx.slips()
    }

    /// The MP this end sends, once it has been made.
    pub fn our_mp(&self) -> Option<Mp> {
        self.ours
    }

    pub fn far_mp(&self) -> Option<Mp> {
        self.far_mp
    }

    /// The data rates each way, as multiples of 2400 bit/s -- this end's
    /// transmitter's and its receiver's -- once both MPs are known.
    pub fn rates(&self) -> Option<(u8, u8)> {
        let far = self.far_mp?;
        let ours = self.our_mp()?;
        let (call, answer) = match self.settings.role {
            Role::Call => (ours, far),
            Role::Answer => (far, ours),
        };
        let (towards_answer, towards_call) = negotiate(&call, &answer);
        Some(match self.settings.role {
            Role::Call => (towards_answer, towards_call),
            Role::Answer => (towards_call, towards_answer),
        })
    }

    fn fail(&mut self, why: &'static str) {
        if std::env::var_os("V34_ECHO_TRACE").is_some() {
            eprintln!("v34 training[{:?}]: failed at {:.3} s in {}: {why}", self.settings.role, self.now as f64 / self.fs, self.stage.name());
        }
        self.stopped_at = self.stage.name();
        self.status = Status::Failed(why);
        self.stage = Stage::Finished;
        self.source.pending = None;
        self.source.start(Segment::Silence);
        self.rx.idle();
    }

    fn enter(&mut self, stage: Stage) {
        if std::env::var_os("V34_ECHO_TRACE").is_some() {
            eprintln!("v34 training[{:?}]: {:.3} s {:?} -> {:?}", self.settings.role, self.now as f64 / self.fs, self.stage, stage);
        }
        self.stage = stage;
    }

    /// Carry phases 3 and 4 one sample further: hear `line`, and say what goes
    /// on it.
    pub fn step(&mut self, line: f64) -> f64 {
        self.now += 1;
        self.rx.feed(line);
        // The received level for the link reports: a mean square over about
        // a second.
        self.linking.power += (line * line - self.linking.power) / self.fs;
        if line.abs() >= CLIP && line == self.linking.last_sample {
            self.linking.clipped += 1;
        }
        self.linking.last_sample = line;
        let live = |status: Status| matches!(status, Status::Running | Status::Connected { .. } | Status::Retraining);
        // The far end's retrain tone can come at any point a call is up: it is
        // how a far end falls back when a renegotiation goes unanswered or the
        // line changes too much for one (11.5). Watched on the raw line, since
        // it is a pure tone and not one of the demodulator's signals.
        if live(self.status) && self.stage != Stage::Finished && self.retrain_watch.feed(line, self.fs) {
            self.wants_retrain = true;
        }
        while let Some(heard) = self.rx.heard() {
            if live(self.status) {
                self.heard(heard);
            }
        }
        if self.stage == Stage::Data && self.now >= self.data_snr_at {
            self.data_snr_at = self.samples(SNR_EVERY);
            if self.data_snr.len() == SNR_KEPT {
                self.data_snr.pop_front();
            }
            self.data_snr.push_back(self.rx.snr_db());
        }
        if live(self.status) {
            if let Some((at, why)) = self.deadline
                && self.now > at
            {
                self.deadline_reached(why);
            } else {
                self.stage_step();
                self.link_step();
                // A new transmit power goes in with this end's TRN in a
                // renegotiation it began: the far end has heard S and S-bar
                // at the old one by then, and trains on the TRN. Changed at
                // S, the far end's data mode did not hear the S at all.
                if self.stage == Stage::Renegotiation
                    && self.source.segment == Segment::Trn
                    && let Some(reduction) = self.linking.pending_reduction.take()
                {
                    self.reduction = reduction;
                    self.tx.set_reduction(reduction);
                }
            }
        }
        let source = &mut self.source;
        self.tx.next_sample(|| source.next())
    }

    /// A deadline came without the signal it waited for. In a rate
    /// renegotiation this end began, 11.6.2 has it "initiate the retrain
    /// procedure" rather than give up -- the far end could not follow the
    /// renegotiation, but the line may still carry a call trained from the
    /// top. Everywhere else the deadline is still the end of the call.
    fn deadline_reached(&mut self, why: &'static str) {
        if self.stage == Stage::Renegotiation && self.initiated && !self.clearing {
            self.wants_retrain = true;
        } else {
            self.fail(why);
        }
    }

    /// Whether phase 2 should be run again (11.5): read once, and cleared, by
    /// the start-up that owns this.
    pub fn take_retrain(&mut self) -> bool {
        std::mem::take(&mut self.wants_retrain)
    }

    /// Ask for a full retrain from data mode (11.5.1.1, 11.5.2.1). False, and
    /// nothing done, outside data mode.
    pub fn start_retrain(&mut self) -> bool {
        if self.stage != Stage::Data {
            return false;
        }
        self.wants_retrain = true;
        true
    }

    fn heard(&mut self, heard: Heard) {
        match heard {
            Heard::S => {}
            Heard::Reversal { at } => self.reversal(at),
            Heard::Trained { snr_db } => {
                match self.stage {
                    Stage::CallTraining => {
                        self.phase3_snr = Some(snr_db);
                        self.enter(Stage::CallAwaitJ);
                    }
                    Stage::AnswerTraining => {
                        self.phase3_snr = Some(snr_db);
                        self.enter(Stage::AnswerAwaitJ);
                        // 11.3.2.2.2: J within 2600 ms and two round trips of
                        // the end of this end's J.
                        self.deadline = Some((self.samples(2.6 + 2.0 * self.rtd() + SLACK), "no J from the call modem"));
                    }
                    Stage::CallTraining4 => self.phase4_snr = Some(snr_db),
                    _ => {}
                }
                let size = self.rx.size();
                self.listening.begin_trn(size);
            }
            Heard::Untrained => self.fail("the far end's training sequence did not train this end"),
            Heard::Symbol(symbol) => {
                if matches!(self.stage, Stage::Data | Stage::Renegotiation) && !self.far_s_bar {
                    match self.s_watch.feed(symbol.point) {
                        Watched::S if self.stage == Stage::Data => self.begin_renegotiation(false),
                        // The far end answering a renegotiation this end began.
                        Watched::S => self.clamp(),
                        Watched::SBar => self.heard_far_s_bar(),
                        // S-bar missed, to a slip or to noise: TRN is surely
                        // under way by now.
                        Watched::Nothing if self.s_watch.heard && self.s_watch.since > signals::S_SYMBOLS + 32 => self.heard_far_s_bar(),
                        Watched::Nothing => {}
                    }
                    if self.stage == Stage::Renegotiation && !self.far_s_bar && self.decoder.is_none() {
                        return;
                    }
                }
                // A slip loses or repeats symbols, and with them the place in
                // the frames.
                if self.rx.slips() != self.slips_seen {
                    self.slips_seen = self.rx.slips();
                    if self.decoder.is_some() || self.acquirer.is_some() {
                        self.search();
                    }
                }
                // Through the far end's channel first, if it precodes: what
                // comes out is a point of the grid and white noise.
                let point = match self.channel.as_mut() {
                    Some(channel) if self.decoder.is_some() || self.acquirer.is_some() => channel.feed(symbol.point),
                    _ => symbol.point,
                };
                if let Some(refinder) = self.refinder.as_mut() {
                    match refinder.feed(point) {
                        Acquired::Searching => {}
                        Acquired::Found(decoder) => {
                            self.refinder = None;
                            self.refinds = 0;
                            self.acquirer = None;
                            self.found_again += 1;
                            self.refound += 1;
                            self.decoder = Some(*decoder);
                            self.take_decoded();
                            return;
                        }
                        // Nothing near there for a superframe. Look near
                        // there again: the slip that moved the frames may
                        // still be to come, as when the decoder strayed
                        // before the receiver found the slip that made it.
                        //
                        // Only [`REFINDS`] times: after that the acquirer,
                        // which looks everywhere, goes on alone.
                        Acquired::Nothing => {
                            let at = refinder.expected_now();
                            let params = *refinder.params();
                            self.refinds += 1;
                            self.refinder = (self.refinds < REFINDS).then(|| Refinder::new(params, at));
                        }
                    }
                }
                if let Some(acquirer) = self.acquirer.as_mut() {
                    match acquirer.feed(point) {
                        Acquired::Searching => {}
                        Acquired::Found(decoder) => {
                            self.acquirer = None;
                            self.refinder = None;
                            self.refinds = 0;
                            self.found_again += 1;
                            // An E that never came was sent all the same: its
                            // data is here. Where its B1 was is not known, and
                            // B1 is ones, which the far end's idle is too.
                            self.far_e = true;
                            self.b1_left = 0;
                            self.decoder = Some(*decoder);
                            self.take_decoded();
                        }
                        Acquired::Nothing if self.decoder.is_none() && self.stage != Stage::Data => {
                            // Not data mode after all: listen for E again.
                            self.acquirer = None;
                            self.refinder = None;
                            // Sixteen points in phase 4, as this end's J asked;
                            // four in a renegotiation.
                            let size = if self.stage == Stage::Renegotiation { Size::Four } else { self.source.ask };
                            self.rx.set_size(size);
                        }
                        Acquired::Nothing => self.search(),
                    }
                    return;
                }
                if let Some(decoder) = self.decoder.as_mut() {
                    decoder.feed(point);
                    let strayed = decoder.path_cost() > STRAYED_COST;
                    self.take_decoded();
                    self.strayed = if strayed { self.strayed + 1 } else { 0 };
                    if self.strayed > STRAYED_SYMBOLS {
                        self.search();
                    }
                    return;
                }
                self.watch_for_lost_e(symbol.error);
                if self.acquirer.is_some() {
                    return;
                }
                for event in self.listening.symbol(symbol.decided) {
                    self.event(event);
                }
            }
        }
    }

    /// The far end's S turning into S-bar.
    fn reversal(&mut self, at: u64) {
        match self.stage {
            Stage::CallAwaitS | Stage::AnswerAwaitS => {
                if self.stage == Stage::AnswerAwaitS {
                    // 11.3.1.2.4: silence, once the current J is whole.
                    self.source.change(Segment::Silence);
                    self.deadline = None;
                }
                if self.settings.far_md > 0 && !self.md_waited {
                    // MD, then S and S-bar again.
                    self.md_waited = true;
                    self.md_until = Some(self.samples(0.035 * f64::from(self.settings.far_md)));
                    self.rx.idle();
                    return;
                }
                self.rx.train(Reference::PpThenTrn, self.far_mode, at);
                self.enter(if self.stage == Stage::CallAwaitS { Stage::CallTraining } else { Stage::AnswerTraining });
            }
            Stage::CallAwaitS4 => {
                // 11.4.1.1.1: the answer modem's S-bar. Stop J with a J', and
                // TRN after it; train on the answer modem's TRN.
                let asked = self.source.ask;
                self.rx.train(Reference::Trn(asked), self.far_mode, at);
                self.source.size = self.far_asked.unwrap_or(Size::Four);
                self.source.after_s_bar = Segment::Trn;
                self.source.change(Segment::JPrime);
                self.enter(Stage::CallTraining4);
                // 11.4.2.1.2: E within 2500 ms and two round trips of J'.
                let wait = if self.settings.far_cme { 30.0 } else { 2.5 + (2.0 + E_PATIENCE) * self.rtd() + SLACK };
                self.deadline = Some((self.samples(wait), "no E from the answer modem"));
            }
            _ => {}
        }
    }

    fn event(&mut self, event: Event) {
        match (self.stage, event) {
            (Stage::CallAwaitJ, Event::J(size)) => {
                // 11.3.1.1.3: "may wait for up to 500 ms" -- and does not, since
                // the answer modem's own wait for S-bar is only 600 ms and a
                // round trip from the start of its J.
                self.far_asked = Some(size);
                self.source.size = size;
                self.source.after_s_bar = Segment::Pp;
                self.source.change(Segment::S);
                self.rx.hunt();
                self.deadline = None;
                self.enter(Stage::CallSendTraining);
            }
            (Stage::AnswerAwaitJ, Event::J(size)) => {
                // 11.3.1.2.6 and 11.4.1.2.1: S, S-bar and TRN at the size asked.
                self.far_asked = Some(size);
                self.source.size = size;
                self.source.after_s_bar = Segment::Trn;
                self.source.change(Segment::S);
                self.enter(Stage::AnswerPhase4);
                // 11.4.2.2.2: E within 2500 ms and three round trips of S-bar.
                let wait = if self.settings.far_cme { 30.0 } else { 2.5 + (3.0 + E_PATIENCE) * self.rtd() + SLACK + 0.05 };
                self.deadline = Some((self.samples(wait), "no E from the call modem"));
            }
            (Stage::AnswerPhase4, Event::JPrime) => {
                // The call modem's TRN, at the size this end asked for.
                let asked = self.source.ask;
                self.rx.set_size(asked);
                self.listening.begin_trn(asked);
            }
            (_, Event::Mp(mp)) => {
                if self.far_mp.is_none() {
                    self.phase4_snr.get_or_insert(self.rx.snr_db());
                }
                if let Some(coefficients) = mp.precoding {
                    self.precoding = coefficients;
                }
                if self.stage == Stage::Renegotiation && mp.call_to_answer == 0 && mp.answer_to_call == 0 {
                    self.clearing = true;
                }
                self.far_mp = Some(mp);
                if mp.acknowledge {
                    self.far_acknowledged = true;
                }
            }
            (_, Event::E) => {
                self.far_e = true;
                // "After receiving a 20-bit E sequence, the modem shall
                // condition its receiver to receive B1" (11.4.1.1.5): the next
                // symbol is B1's first.
                if let Some(params) = self.receive_params() {
                    let decoder = Decoder::new(self.receive_with(params));
                    self.b1_left = params.framing.n;
                    self.decoder = Some(decoder);
                }
            }
            _ => {}
        }
    }

    /// Data mode as this end sends it: at the rate the two MPs came to, with
    /// the trellis code, shaping, non-linear encoding and precoding the far
    /// end's MP asked for.
    fn transmit_params(&self) -> Option<Params> {
        let far = self.far_mp?;
        let (transmit, _) = self.rates()?;
        Some(Params {
            framing: Framing::new(self.settings.transmit.rate, u32::from(transmit) * 2400, self.auxiliary(), far.expanded_shaping)?,
            code: code_of(far.trellis),
            nonlinear: far.non_linear,
            // "Prior to receiving the first MP sequence in Phase 4, the
            // precoding coefficients are initialized to 0. If a Type 0 sequence
            // is received, the precoding coefficients are unaffected."
            precoding: self.precoding,
            mode: own_mode(self.settings.role),
        })
    }

    /// Data mode as the far end sends it: as this end's own MP asked.
    fn receive_params(&self) -> Option<Params> {
        let ours = self.ours?;
        let (_, receive) = self.rates()?;
        Some(Params {
            framing: Framing::new(self.settings.receive.rate, u32::from(receive) * 2400, self.auxiliary(), ours.expanded_shaping)?,
            code: code_of(ours.trellis),
            nonlinear: ours.non_linear,
            precoding: self.receive_precoding,
            mode: self.far_mode,
        })
    }

    /// Whether data mode carries the auxiliary channel: both MPs enable it
    /// (Table 20, bit 50).
    fn auxiliary(&self) -> bool {
        self.ours.is_some_and(|m| m.auxiliary) && self.far_mp.is_some_and(|m| m.auxiliary)
    }

    /// The receiver made ready for data mode as the far end sends it with
    /// `params`, and what the decoder is to be made for.
    ///
    /// A far end asked for non-linear encoding bends its outer points out
    /// (9.7), and one asked to precode sends no points at all through a flat
    /// equaliser (9.6.2): the slicer that keeps the loops going allows for
    /// both. Precoded, the channel the precoder was told of goes back in
    /// before the decoder, which then decodes points of the grid in white
    /// noise, with the bend already out.
    fn receive_with(&mut self, params: Params) -> Params {
        let shown = Decoder::new(params);
        self.rx.set_precoded_grid(shown.grid_scale(), shown.extent(), shown.warp(), params.precoding);
        if params.precoding.iter().any(|&c| c != (0, 0)) {
            let channel = Channel::new(params);
            let plain = channel.decoder_params();
            self.channel = Some(channel);
            plain
        } else {
            self.channel = None;
            params
        }
    }

    /// Bits for the 200 bit/s auxiliary channel (8.3), sent in order once
    /// data mode carries it. Bits given before then wait for it. Without
    /// the channel -- either MP not enabling it -- they are dropped when data
    /// mode begins.
    pub fn send_auxiliary(&mut self, bits: &[bool]) {
        match self.source.encoder.as_mut() {
            Some(encoder) if encoder.params().framing.auxiliary => encoder.send_auxiliary(bits),
            Some(_) => {}
            None => self.auxiliary_out.extend(bits.iter().copied()),
        }
    }

    /// The far end's auxiliary channel bits, taken.
    pub fn take_auxiliary(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.auxiliary_in)
    }

    /// Bytes for the side channel: in [`link::SIDE_DATA`] messages on the
    /// auxiliary channel, between the link reports.
    pub fn send_auxiliary_bytes(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(link::SIDE_DATA_MOST) {
            let bits = link::frame(&Message::side(chunk));
            self.send_auxiliary(&bits);
        }
    }

    /// The far end's side channel bytes, taken.
    pub fn take_auxiliary_bytes(&mut self) -> Vec<u8> {
        self.read_auxiliary();
        std::mem::take(&mut self.linking.side_in)
    }

    /// The auxiliary bits come, read into messages.
    fn read_auxiliary(&mut self) {
        for bit in std::mem::take(&mut self.auxiliary_in) {
            let Some(message) = self.linking.deframer.feed(bit) else { continue };
            match Message::parse(&message) {
                Message::Report(report) => self.linking.far = Some((report, self.now)),
                Message::Side(bytes) => self.linking.side_in.extend(bytes),
                Message::Unknown => {}
            }
        }
    }

    /// The last link report this end sent.
    pub fn link_report(&self) -> Option<LinkReport> {
        self.linking.ours
    }

    /// The far end's last link report, while it is fresh: none from a far
    /// end that does not send them, or has stopped.
    pub fn far_report(&self) -> Option<LinkReport> {
        self.linking
            .far
            .filter(|&(_, at)| self.now.saturating_sub(at) as f64 <= 3.0 * self.linking.timing.report_every * self.fs)
            .map(|(report, _)| report)
    }

    /// Figures for the link reports that this end's start-up has and this
    /// does not: the echo canceller's return loss, error control's damaged
    /// frames since the call began, and retrains.
    pub fn set_link_extras(&mut self, echo_loss_db: Option<f64>, frame_errors: u64, retrains: u32) {
        self.linking.echo_loss_db = echo_loss_db;
        self.linking.frame_errors = frame_errors;
        self.linking.retrains = retrains;
    }

    /// The link reports' and the automatic actions' times.
    pub fn set_timing(&mut self, timing: Timing) {
        self.linking.timing = timing;
    }

    /// Automatic actions taken, and the last.
    pub fn automatic_actions(&self) -> (u32, Option<Action>) {
        (self.linking.actions, self.linking.last_action)
    }

    /// The power reduction this end's transmitter makes now, in dB.
    pub fn transmit_reduction(&self) -> u8 {
        self.reduction
    }

    /// The signal to noise the decoder gets, in dB: from what the best path
    /// through the trellis costs, which takes in the far end's precoding;
    /// from the decisions before there is a decoder.
    pub fn decoder_snr(&self) -> f64 {
        match self.decoder.as_ref() {
            Some(d) if d.path_cost() > 0.0 => -10.0 * (d.path_cost() / (2.0 * d.grid_scale().powi(2))).log10(),
            _ => self.rx.snr_db(),
        }
    }

    /// This end's link report now.
    fn make_report(&mut self) -> LinkReport {
        let s = self.settings;
        let baud = s.receive.baud();
        let ceiling = if s.wide { probe::ceiling(s.receive.rate) } else { probe::ceiling(s.receive.rate).min(12) };
        let receive_rate = self.rates().map_or(0, |r| r.1);
        let snr = self.decoder_snr();
        let bands = self.rx.noise_spectrum(&[-1.0 / 3.0, 0.0, 1.0 / 3.0]).unwrap_or_else(|| vec![self.rx.snr_db(); 3]);
        let precoding_gain_db = if self.receive_precoding.iter().any(|&c| c != (0, 0)) {
            (snr - self.rx.snr_db()).max(0.0)
        } else {
            0.0
        };
        let l = &mut self.linking;
        let report = LinkReport {
            sequence: l.sequence,
            snr_db: self.rx.snr_db(),
            band_snr_db: [bands[0], bands[1], bands[2]],
            margin_db: snr - snr_needed(receive_rate.max(1), baud),
            receive_rate,
            best_rate: rate_for(snr, baud, ceiling),
            level_db: 10.0 * (l.power / 0.5).max(1e-12).log10(),
            clipped: l.clipped.min(255) as u8,
            echo_loss_db: l.echo_loss_db,
            drift_ppm: self.rx.drift_ppm(),
            precoding_gain_db,
            strays: self.found_again.min(u32::from(u16::MAX)) as u16,
            frame_errors: (l.frame_errors % 65_536) as u16,
            renegotiations: self.renegotiations.min(255) as u8,
            retrains: l.retrains.min(255) as u8,
        };
        l.sequence = l.sequence.wrapping_add(1);
        l.clipped = 0;
        l.ours = Some(report);
        report
    }

    /// Every [`REPORT_EVERY`] in data mode with the auxiliary channel: send
    /// a report, and look at whether anything is to be done.
    ///
    /// Without the channel there is no report to send, and nothing from the
    /// far end to act on. This end's own reception is looked at all the
    /// same, and a rate it cannot read is taken down: a rate renegotiation
    /// is V.34's own, and any far end answers one. On live-1796034486 a
    /// network echo moved where the canceller did not find it, the far end
    /// came in at 28 dB where 31 200 bit/s wants 33, and nothing was read
    /// for the twelve seconds until the far end retrained.
    fn link_step(&mut self) {
        if self.stage != Stage::Data || self.now < self.linking.report_due {
            return;
        }
        self.linking.report_due = self.samples(self.linking.timing.report_every);
        if !self.has_auxiliary() {
            if self.asks.automatic != Some(false) {
                let report = self.make_report();
                // Not a report anyone was sent: none to show.
                self.linking.ours = None;
                // Only down: the rest wants the far end's fresh report.
                if let Some(Action::Down) = self.decide(&report, &report, false) {
                    self.act(Action::Down, &report);
                }
            }
            return;
        }
        self.read_auxiliary();
        // A report whose last is still going out would only queue behind it
        // and arrive old: this one waits for the next turn.
        let waiting = self.source.encoder.as_ref().map_or(0, Encoder::auxiliary_waiting);
        if waiting > 64 {
            return;
        }
        let report = self.make_report();
        let bits = link::frame(&report.to_message());
        self.send_auxiliary(&bits);
        // Only with a far end that has sent a report in this call, which says
        // it is one of these modems. Its last report need not be fresh for
        // this end to step its own receive rate down: when the line gets
        // worse, the reports are lost with the rest.
        if self.asks.automatic != Some(false)
            && let Some((last, _)) = self.linking.far
        {
            let fresh = self.far_report();
            if let Some(action) = self.decide(&report, &fresh.unwrap_or(last), fresh.is_some()) {
                self.act(action, &report);
            }
        }
    }

    /// What the reports call for, if anything. Only with the far end's
    /// reports coming, which says it is one of these modems.
    fn decide(&mut self, ours: &LinkReport, far: &LinkReport, fresh: bool) -> Option<Action> {
        let (now, fs, found_again, reduction) = (self.now, self.fs, self.found_again, self.reduction);
        let decoder_snr = self.decoder_snr();
        let baud = self.settings.receive.baud();
        let l = &mut self.linking;
        let t = l.timing;
        let since = now.saturating_sub(l.settled_at) as f64 / fs;
        // Trouble since the last look: the decoder lost its place, or error
        // control saw damaged frames.
        let strayed = found_again > l.strays_seen;
        let damaged = l.frame_errors.saturating_sub(l.errors_seen) >= u64::from(DOWN_FRAME_ERRORS);
        l.strays_seen = found_again;
        l.errors_seen = l.frame_errors;
        l.short = if ours.margin_db < DOWN_MARGIN_DB { l.short + 1 } else { 0 };
        // A stray or damaged frames with the margin there are an impulse or
        // an echo that moved, which a slower rate would not have stopped.
        let thin = ours.margin_db < TROUBLE_MARGIN_DB;
        l.troubled = if (strayed || damaged) && thin { l.troubled + 1 } else { 0 };
        if since >= t.hold_down && ours.receive_rate > 1 && (l.short >= SHORT_LOOKS || l.troubled >= TROUBLED_LOOKS) {
            return Some(Action::Down);
        }
        if since < t.hold || !fresh {
            l.room_since = None;
            return None;
        }
        // The far end's level, as it receives this end.
        if (far.level_db > LOUDEST_DB + 1.0 || far.clipped > 0) && reduction < probe::MOST_REDUCTION {
            let over = if far.clipped > 0 { 3.0 } else { far.level_db - LOUDEST_DB };
            return Some(Action::Level((reduction + over.ceil() as u8).min(probe::MOST_REDUCTION)));
        }
        if far.level_db < QUIETEST_DB && far.clipped == 0 && reduction > 0 {
            let under = (QUIETEST_DB - far.level_db).ceil() as u8;
            return Some(Action::Level(reduction.saturating_sub(under.max(1))));
        }
        // Room to go up, held for long enough.
        let next = ours.receive_rate + 1;
        let room = ours.best_rate >= next && decoder_snr - snr_needed(next, baud) >= UP_MARGIN_DB;
        if !room {
            l.room_since = None;
            return None;
        }
        let from = *l.room_since.get_or_insert(now);
        ((now - from) as f64 / fs >= t.up_after - 1e-9).then_some(Action::Up)
    }

    /// Start the renegotiation an action calls for.
    fn act(&mut self, action: Action, ours: &LinkReport) {
        let current = ours.receive_rate.max(1);
        let receive = match action {
            Action::Up => ours.best_rate,
            Action::Down => ours.best_rate.min(current - 1).max(1),
            Action::Level(reduction) => {
                self.linking.pending_reduction = Some(reduction);
                current
            }
        };
        if self.renegotiate(receive) {
            self.linking.actions += 1;
            self.linking.last_action = Some(action);
        }
    }

    /// Whether data mode is carrying the auxiliary channel.
    pub fn has_auxiliary(&self) -> bool {
        self.source.encoder.as_ref().is_some_and(|e| e.params().framing.auxiliary)
    }

    /// Data received, taken.
    pub fn take_bits(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.received)
    }

    /// Data to send.
    pub fn send_bits(&mut self, bits: &[bool]) {
        self.source.data.extend(bits.iter().copied());
    }

    /// Data waiting to go, less what the next mapping frame will take at
    /// once. A mapping frame's bits all go into the encoder together -- 79 of
    /// them at 33 600 -- and whatever is feeding this has to have that many
    /// ready or the frame is made up with idle ones, which in the middle of an
    /// HDLC frame is an abort.
    pub fn pending_bits(&self) -> usize {
        let frame = self.source.encoder.as_ref().map_or(0, |e| e.params().framing.b);
        self.source.data.len().saturating_sub(frame)
    }

    /// Bits of the far end's B1 that were not ones.
    pub fn b1_errors(&self) -> usize {
        self.b1_errors
    }

    /// What the far end's data costs the trellis decoder a 4D symbol, in grid
    /// units squared: about the noise when all is well.
    pub fn path_cost(&self) -> Option<f64> {
        self.decoder.as_ref().map(Decoder::path_cost)
    }

    /// Whether the far end's signal is there to be demodulated.
    pub fn carrier(&self) -> bool {
        matches!(self.status, Status::Connected { .. } | Status::Retraining) && self.rx.level() > 1e-4
    }

    /// The MP this end sends: what it can take and give.
    fn make_mp(&self) -> Mp {
        let s = &self.settings;
        let wide_cap = |rate: u8| if s.wide { rate } else { rate.min(12) };
        // What this end's receiver could take, by the signal to noise it
        // trained to, with the same allowance phase 2's projections make.
        // The coefficients that would whiten what the equaliser leaves, and
        // the gain the decoder gets from them, which is signal to noise this
        // end's receiver has on top of what its decisions read.
        let (precoding, gain) = self.precoding_to_ask();
        let snr = 10f64.powf((self.mp_snr_db() + gain).min(60.0) / 10.0);
        let bits = (1.0 + snr / 10f64.powf(0.6)).log2();
        let receive = ((bits * s.receive.baud() / 2400.0).floor() as u8).clamp(1, probe::ceiling(s.receive.rate));
        let receive = self.receive_cap.map_or(receive, |cap| receive.min(cap.max(1)));
        let ceiling = |rate: u8| self.asks.max_rate.map_or(rate, |most| rate.min(most.max(1)));
        let receive = ceiling(receive);
        let transmit = ceiling(probe::ceiling(s.transmit.rate));
        let (trellis, non_linear, expanded_shaping) = self.asks.choose(s.receive.rate, wide_cap(receive), s.wide);
        let (call_to_answer, answer_to_call) = match s.role {
            _ if self.clearing && self.initiated => (0, 0),
            Role::Call => (transmit, receive),
            Role::Answer => (receive, transmit),
        };
        Mp {
            call_to_answer: wide_cap(call_to_answer),
            answer_to_call: wide_cap(answer_to_call),
            auxiliary: self.asks.auxiliary.unwrap_or(true),
            trellis,
            non_linear,
            expanded_shaping,
            acknowledge: false,
            rates: Mp::rates_up_to(14),
            asymmetric: true,
            precoding,
        }
    }

    /// The MP this end sends from now on. A Type 1 sets the coefficients the
    /// far end precodes with from the start of its next data mode; a Type 0
    /// leaves them (10.1.3.9: "If a Type 0 sequence is received, the
    /// precoding coefficients are unaffected").
    fn set_ours(&mut self, ours: Mp) {
        if let Some(h) = ours.precoding {
            self.receive_precoding = h;
        }
        self.ours = Some(ours);
    }

    /// The precoding coefficients this end's next MP gives, and the
    /// prediction gain they bring. None -- a Type 0 MP, which leaves the far
    /// end's coefficients as they are -- when precoding is turned off. Zero
    /// when the receiver's noise is white enough not to be worth it, or there
    /// is not yet enough of it to say.
    fn precoding_to_ask(&self) -> (Option<[Coefficient; 3]>, f64) {
        if self.asks.precoding == Some(false) {
            return (None, 0.0);
        }
        match self.rx.noise_prediction() {
            Some((h, gain)) if gain >= PRECODING_GAIN_DB => (Some(coefficients(h)), gain),
            _ => (Some([(0, 0); 3]), 0.0),
        }
    }

    /// The signal to noise an MP's receive rate is chosen by.
    ///
    /// In phase 4, what the receiver reads now: it has just trained. In a
    /// renegotiation, the median of what data mode read over its last couple
    /// of seconds. The reading at the moment the MP is made is the wrong
    /// figure there, because the far end's S and S-bar have just arrived.
    /// A receiver in data mode takes each phase reversal as a jump and reads
    /// badly for a few tenths of a second after one. In live-1789546478, that
    /// reading was 7 dB on a 38 dB line, so the MP asked for 4800 bit/s and
    /// the far end sent at 4800 from then on.
    fn mp_snr_db(&self) -> f64 {
        if self.stage != Stage::Renegotiation || self.data_snr.is_empty() {
            return self.rx.snr_db();
        }
        let mut readings: Vec<f64> = self.data_snr.iter().copied().collect();
        readings.sort_by(f64::total_cmp);
        readings[readings.len() / 2]
    }

    fn stage_step(&mut self) {
        if let Some(until) = self.md_until
            && self.now >= until
        {
            self.md_until = None;
            self.rx.hunt();
        }
        let baud = self.settings.transmit.baud();
        match self.stage {
            Stage::AnswerSendTraining => {
                if self.source.segment == Segment::Trn && self.source.count >= self.trn_symbols {
                    self.source.change(Segment::J);
                }
                if self.source.segment == Segment::J {
                    // 11.3.2.2.1: S-bar within 600 ms and a round trip of J.
                    self.rx.hunt();
                    self.deadline = Some((self.samples(0.6 + self.rtd() + SLACK), "no S from the call modem"));
                    self.enter(Stage::AnswerAwaitS);
                }
            }
            Stage::CallSendTraining => {
                if self.source.segment == Segment::Trn && self.source.count >= self.trn_symbols {
                    self.source.change(Segment::J);
                }
                if self.source.segment == Segment::J {
                    // Hunt for the answer modem's S from nothing, as the
                    // answer modem does for the call modem's. On one pair of
                    // wires the receiver heard this end's own phase 3 while
                    // the canceller learned it, and would follow that.
                    self.rx.hunt();
                    // 11.4.2.1.1: the answer modem's S-bar within 600 ms and a
                    // round trip of this end's J.
                    self.deadline = Some((self.samples(0.6 + self.rtd() + SLACK), "no S from the answer modem in phase 4"));
                    self.enter(Stage::CallAwaitS4);
                }
            }
            Stage::CallTraining4 => {
                // 11.4.1.1.2: TRN for 512T at least, then MP once trained, and
                // not past two seconds of TRN whatever.
                let sent = if self.source.segment == Segment::Trn { self.source.count } else { 0 };
                // With precoding, long enough as well for the noise the
                // equaliser leaves to be measured for its coefficients.
                let measured = self.asks.precoding == Some(false) || self.rx.noise_kept() >= receiver::NOISE_LEAST;
                let trained = self.rx.is_trained() && self.listening.trn_symbols >= HEARD_TRN && measured;
                if sent >= LEAST_TRN && (trained || sent as f64 >= MOST_TRN * baud) {
                    let ours = self.make_mp();
                    self.set_ours(ours);
                    self.source.mp = ours;
                    self.source.change(Segment::Mp);
                    self.enter(Stage::CallMp);
                }
            }
            Stage::AnswerPhase4 => {
                // 11.4.1.2.2: MP after 512T of the call modem's TRN, and not
                // past two seconds and a round trip of this end's.
                let sent = if self.source.segment == Segment::Trn { self.source.count } else { 0 };
                let heard = self.listening.j_prime && self.listening.trn_symbols + self.listening.grace >= LEAST_TRN;
                if sent >= LEAST_TRN && (heard || sent as f64 >= (MOST_TRN + self.rtd()) * baud) {
                    let ours = self.make_mp();
                    self.set_ours(ours);
                    self.source.mp = ours;
                    self.source.change(Segment::Mp);
                    self.enter(Stage::AnswerMp);
                }
            }
            Stage::CallMp | Stage::AnswerMp => self.exchange_mp(),
            Stage::Renegotiation => {
                // TRN until the far end's MP says its receiver is ready, and
                // no longer than RENEGOTIATION_TRN either way. A cleardown's
                // MP is the far end asking for none at all (11.7.2.2).
                let enough = self.far_mp.is_some() || self.source.count as f64 >= RENEGOTIATION_TRN * baud;
                if self.ours.is_none() && self.source.segment == Segment::Trn && enough {
                    let ours = self.make_mp();
                    self.set_ours(ours);
                    self.source.mp = ours;
                    self.source.change(Segment::Mp);
                }
                if self.ours.is_some() {
                    self.exchange_mp();
                }
            }
            Stage::CallAwaitS
            | Stage::CallTraining
            | Stage::CallAwaitJ
            | Stage::CallAwaitS4
            | Stage::AnswerAwaitS
            | Stage::AnswerTraining
            | Stage::AnswerAwaitJ
            | Stage::Data
            | Stage::Finished => {}
        }
    }

    /// MP, MP', E and B1: the end of phase 4, and of a renegotiation.
    fn exchange_mp(&mut self) {
        if self.far_mp.is_some()
            && !self.source.mp.acknowledge
            && let Some(ours) = self.ours
        {
            // "complete sending the current MP sequence and then send
            // MP' sequences" -- which the next repetition is.
            self.source.mp = ours.acknowledged();
        }
        if self.clearing && self.cleared() {
            self.status = Status::ClearedDown;
            self.deadline = None;
            self.source.pending = None;
            self.source.start(Segment::Silence);
            self.rx.idle();
            self.enter(Stage::Finished);
            return;
        }
        if !self.clearing && !self.sent_e && self.source.acknowledged >= MP_PRIME_REPEATS && (self.far_acknowledged || self.far_e) {
            self.source.encoder = self.transmit_params().map(Encoder::new);
            if let Some(encoder) = self.source.encoder.as_mut() {
                let waiting: Vec<bool> = self.auxiliary_out.drain(..).collect();
                encoder.send_auxiliary(&waiting);
            }
            self.source.change(Segment::E);
            self.sent_e = true;
        }
        if self.sent_e && self.far_e {
            if self.decoder.is_some() && self.source.encoder.is_some() {
                // 11.4.1.1.5: "After receiving B1, the modem shall
                // unclamp Circuit 104, turn on Circuit 109, and begin
                // demodulating data."
                if self.b1_left == 0 && self.source.segment == Segment::Data {
                    if let Some((transmit, receive)) = self.rates() {
                        self.status = Status::Connected {
                            transmit: u32::from(transmit) * 2400,
                            receive: u32::from(receive) * 2400,
                        };
                    }
                    self.deadline = None;
                    // Listening for the next renegotiation's S.
                    self.s_watch = SWatch::default();
                    self.far_s_bar = false;
                    self.receive_cap = None;
                    // The link reports: the first a report's time from now,
                    // the answer end's half a report later than the call
                    // end's, so that the two do not look at the same moment.
                    let offset = if self.settings.role == Role::Answer { 1.5 } else { 1.0 };
                    self.linking.report_due = self.samples(offset * self.linking.timing.report_every);
                    self.linking.settled_at = self.now;
                    self.linking.short = 0;
                    self.linking.troubled = 0;
                    self.linking.room_since = None;
                    self.linking.strays_seen = self.found_again;
                    self.linking.errors_seen = self.linking.frame_errors;
                    self.enter(Stage::Data);
                }
            } else {
                // No data mode between these MPs. Done once E is not
                // just asked for but on the line: the pulse carries
                // symbols a way ahead of the sample going out.
                let flushed = self.source.segment == Segment::Silence && self.source.silent > 2 * Transmitter::lookahead();
                if flushed {
                    self.status = Status::Done;
                    self.deadline = None;
                    self.enter(Stage::Finished);
                }
            }
        }
    }

    /// Whether a cleardown has gone as far as 11.7 takes it: the responding
    /// end once it has the initiating end's MP and has sent its MP' back
    /// [`CLEARDOWN_MP_PRIME`] times, the initiating end once it is both
    /// sending and receiving MP'.
    fn cleared(&self) -> bool {
        if self.initiated {
            self.source.acknowledged >= 1 && self.far_acknowledged
        } else {
            self.source.acknowledged >= CLEARDOWN_MP_PRIME && self.far_mp.is_some()
        }
    }
}

/// The trellis code an MP asks for.
fn code_of(trellis: Trellis) -> Code {
    match trellis {
        Trellis::States16 => Code::States16,
        Trellis::States32 => Code::States32,
        Trellis::States64 => Code::States64,
    }
}

/// The scrambler of this end's own transmitter.
fn own_mode(role: Role) -> Mode {
    match role {
        Role::Call => Mode::Call,
        Role::Answer => Mode::Answer,
    }
}

/// The data rates both ways, as multiples of 2400 -- call to answer, then
/// answer to call -- from the call modem's MP and the answer modem's
/// (11.4.1.1.3, 11.4.1.2.3).
///
/// Each is the fastest rate both ends enable that is no faster than either
/// end's limit for that direction; unless either end wants symmetric rates,
/// in which case both are the fastest no faster than any of the four limits.
pub fn negotiate(call: &Mp, answer: &Mp) -> (u8, u8) {
    let enabled = call.rates & answer.rates;
    let fastest = |limit: u8| (1..=limit.min(14)).rev().find(|r| enabled >> (r - 1) & 1 == 1).unwrap_or(0);
    if call.asymmetric && answer.asymmetric {
        (
            fastest(call.call_to_answer.min(answer.call_to_answer)),
            fastest(call.answer_to_call.min(answer.answer_to_call)),
        )
    } else {
        let limit = call.call_to_answer.min(call.answer_to_call).min(answer.call_to_answer).min(answer.answer_to_call);
        let rate = fastest(limit);
        (rate, rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v34::info::{Probed, SymbolRate};

    const FS: f64 = 16_000.0;

    fn settings(role: Role, round_trip: f64) -> Settings {
        let far = Info0 { constellation_1664: true, ..Info0::default() };
        let probed = Probed { high_carrier: false, pre_emphasis: 2, max_rate: 14 };
        let info1c = Info1c { probed: [probed; 6], ..Info1c::default() };
        let info1a = Info1a {
            min_power_reduction: 0,
            additional_power_reduction: 0,
            md_length: 0,
            probed: Probed { high_carrier: false, pre_emphasis: 1, max_rate: 14 },
            answer_to_call: SymbolRate::S3429,
            call_to_answer: SymbolRate::S3200,
            frequency_offset: None,
        };
        Settings::new(role, &far, &info1c, &info1a, round_trip, true)
    }

    /// Two ends of phases 3 and 4 on a line with a delay each way, a loss,
    /// noise, and the answer end's clock off the call end's.
    fn call(one_way: f64, noise_db: f64, ppm: f64, seconds: f64) -> (Modem, Modem) {
        let (caller, answerer, _, _) = call_with_data(one_way, noise_db, ppm, seconds, &[], &[]);
        (caller, answerer)
    }

    /// Two ends joined by a line: a delay each way, a loss, noise, and the
    /// answer end's clock `ppm` off the call end's.
    struct Link {
        caller: Modem,
        answerer: Modem,
        to_answer: VecDeque<f64>,
        to_call: VecDeque<f64>,
        loss: f64,
        noise: f64,
        /// What the line does to each way's signal before the noise is
        /// added: nothing, or a low-pass filter.
        shape: Option<(dsp::filter::Cascade, dsp::filter::Cascade)>,
        seed: u32,
        up: dsp::Resampler,
        down: dsp::Resampler,
        into_answer: VecDeque<f64>,
        out_of_answer: VecDeque<f64>,
        buffer: Vec<f64>,
        /// Samples of the call end's clock so far.
        n: usize,
        /// Data each end received.
        at_call: Vec<bool>,
        at_answer: Vec<bool>,
    }

    impl Link {
        fn new(one_way: f64, noise_db: f64, ppm: f64) -> Self {
            let delay = ((one_way * FS) as usize).max(1);
            let loss = 10f64.powf(-15.0 / 20.0);
            Self {
                caller: Modem::new(settings(Role::Call, 2.0 * one_way), FS),
                answerer: Modem::new(settings(Role::Answer, 2.0 * one_way), FS),
                to_answer: std::iter::repeat_n(0.0, delay).collect(),
                to_call: std::iter::repeat_n(0.0, delay).collect(),
                loss,
                noise: 10f64.powf(-noise_db / 20.0) * 0.707 * loss,
                shape: None,
                seed: 0x1234_5678,
                // The answer end's samples are taken `ppm` apart from the
                // call end's by resampling both ways.
                up: dsp::Resampler::new(FS, FS * (1.0 + ppm * 1e-6)),
                down: dsp::Resampler::new(FS * (1.0 + ppm * 1e-6), FS),
                into_answer: VecDeque::new(),
                out_of_answer: VecDeque::new(),
                buffer: Vec::new(),
                n: 0,
                at_call: Vec::new(),
                at_answer: Vec::new(),
            }
        }

        /// The same line falling away above `fc` each way: an eighth-order
        /// Butterworth low-pass, the noise added after it. A flat equaliser
        /// lifts the noise at the top of the band with the signal there.
        fn low_pass(mut self, fc: f64) -> Self {
            self.shape = Some((dsp::filter::butter_lowpass(8, fc, FS), dsp::filter::butter_lowpass(8, fc, FS)));
            self
        }

        fn rand(&mut self) -> f64 {
            self.seed ^= self.seed << 13;
            self.seed ^= self.seed >> 17;
            self.seed ^= self.seed << 5;
            (f64::from(self.seed) / f64::from(u32::MAX) - 0.5) * 3.464
        }

        /// One sample of the call end's clock.
        fn step(&mut self) {
            let mut towards_call = self.to_call.pop_front().unwrap();
            if let Some((to_call, _)) = self.shape.as_mut() {
                towards_call = to_call.process(towards_call);
            }
            let heard_by_call = towards_call * self.loss + self.noise * self.rand();
            let from_call = self.caller.step(heard_by_call);
            self.to_answer.push_back(from_call);
            self.buffer.clear();
            self.up.process(self.to_answer.pop_front().unwrap(), &mut self.buffer);
            self.into_answer.extend(self.buffer.iter().copied());
            while let Some(mut x) = self.into_answer.pop_front() {
                if let Some((_, to_answer)) = self.shape.as_mut() {
                    x = to_answer.process(x);
                }
                let noise = self.noise * self.rand();
                let from_answer = self.answerer.step(x * self.loss + noise);
                self.buffer.clear();
                self.down.process(from_answer, &mut self.buffer);
                self.out_of_answer.extend(self.buffer.iter().copied());
            }
            self.to_call.push_back(self.out_of_answer.pop_front().unwrap_or(0.0));
            self.at_answer.extend(self.answerer.take_bits());
            self.at_call.extend(self.caller.take_bits());
            self.n += 1;
        }

        /// Steps until `done` says so or `seconds` have gone, whichever is
        /// first; true if `done` did.
        fn run_until(&mut self, seconds: f64, mut done: impl FnMut(&Self) -> bool) -> bool {
            let end = self.n + (seconds * FS) as usize;
            while self.n < end {
                self.step();
                if done(self) {
                    return true;
                }
            }
            false
        }

        fn end(&mut self, role: Role) -> &mut Modem {
            match role {
                Role::Call => &mut self.caller,
                Role::Answer => &mut self.answerer,
            }
        }

        fn both_connected(&self) -> bool {
            let up = |m: &Modem| matches!(m.status(), Status::Connected { .. });
            up(&self.caller) && up(&self.answerer)
        }

        /// A VoIP jitter buffer's slip on the way to `towards`: the next
        /// twenty milliseconds never arrive, or arrive twice.
        fn slip(&mut self, towards: Role, dropped: bool) {
            let n = (0.020 * FS) as usize;
            let queue = match towards {
                Role::Call => &mut self.to_call,
                Role::Answer => &mut self.to_answer,
            };
            if dropped {
                queue.drain(..n);
            } else {
                let again: Vec<f64> = queue.iter().take(n).copied().collect();
                for x in again.into_iter().rev() {
                    queue.push_front(x);
                }
            }
        }
    }

    /// The same, and once both ends are in data mode `from_call` and
    /// `from_answer` sent for half a second; what each end received after its
    /// B1 comes back too.
    fn call_with_data(
        one_way: f64,
        noise_db: f64,
        ppm: f64,
        seconds: f64,
        call_data: &[bool],
        answer_data: &[bool],
    ) -> (Modem, Modem, Vec<bool>, Vec<bool>) {
        let mut link = Link::new(one_way, noise_db, ppm);
        let ended = |m: &Modem| matches!(m.status(), Status::Failed(_) | Status::Done);
        let connected = link.run_until(seconds, |l| l.both_connected() || ended(&l.caller) || ended(&l.answerer));
        if connected && link.both_connected() {
            link.caller.send_bits(call_data);
            link.answerer.send_bits(answer_data);
            // Half a second and the round trip: long enough for the data to
            // cross.
            link.run_until(0.5 + 2.0 * one_way, |_| false);
        }
        (link.caller, link.answerer, link.at_call, link.at_answer)
    }

    /// The same with both ends' MPs asking for `asks`.
    fn call_with_asks(asks: Asks, call_data: &[bool], answer_data: &[bool]) -> (Modem, Modem, Vec<bool>, Vec<bool>) {
        let one_way = 0.030;
        let mut link = Link::new(one_way, 45.0, 60.0);
        link.caller.set_asks(asks);
        link.answerer.set_asks(asks);
        let ended = |m: &Modem| matches!(m.status(), Status::Failed(_) | Status::Done);
        let connected = link.run_until(14.0, |l| l.both_connected() || ended(&l.caller) || ended(&l.answerer));
        if connected && link.both_connected() {
            link.caller.send_bits(call_data);
            link.answerer.send_bits(answer_data);
            link.run_until(0.5 + 2.0 * one_way, |_| false);
        }
        (link.caller, link.answerer, link.at_call, link.at_answer)
    }

    fn check_connected(caller: &Modem, answerer: &Modem) {
        for m in [caller, answerer] {
            println!(
                "{:?}: {} at {:.2} s, phase 3 {:?} dB, phase 4 {:?} dB, now {:.1} dB, drift {:.1} ppm, rates {:?}, far {:?}",
                m.settings().role,
                m.phase(),
                m.now as f64 / FS,
                m.phase3_snr(),
                m.phase4_snr(),
                m.snr(),
                m.drift_ppm(),
                m.rates(),
                m.far_mp()
            );
        }
        assert!(matches!(caller.status(), Status::Connected { .. }), "call modem stuck at {}", caller.phase());
        assert!(matches!(answerer.status(), Status::Connected { .. }), "answer modem stuck at {}", answerer.phase());
        // Each end's B1 arrived as the ones it is.
        assert_eq!((caller.b1_errors(), answerer.b1_errors()), (0, 0));
        // Each end asked for sixteen points and was given them.
        assert_eq!(caller.far_asked(), Some(Size::Sixteen));
        assert_eq!(answerer.far_asked(), Some(Size::Sixteen));
        // Each end read the other's MP, and ended on its MP'.
        let (call_mp, answer_mp) = (caller.our_mp().unwrap(), answerer.our_mp().unwrap());
        assert_eq!(caller.far_mp(), Some(answer_mp.acknowledged()));
        assert_eq!(answerer.far_mp(), Some(call_mp.acknowledged()));
        // And the two ends agree on the rates.
        let (call_tx, call_rx) = caller.rates().unwrap();
        let (answer_tx, answer_rx) = answerer.rates().unwrap();
        assert_eq!((call_tx, call_rx), (answer_rx, answer_tx));
        for m in [caller, answerer] {
            assert!(m.phase3_snr().unwrap() > 25.0, "{:?} phase 3 at {:?}", m.settings().role, m.phase3_snr());
        }
    }

    #[test]
    fn two_ends_train_and_exchange_mp_on_a_short_line() {
        let (caller, answerer) = call(0.010, 45.0, 0.0, 12.0);
        check_connected(&caller, &answerer);
        // A clean line: 33 600 from call to answer is the call modem's own
        // ceiling at 3200 symbols a second, 31 200.
        let (call_tx, call_rx) = caller.rates().unwrap();
        assert_eq!(call_tx, 13, "call to answer at 3200 symbols a second");
        assert_eq!(call_rx, 14, "answer to call at 3429");
    }

    #[test]
    fn a_voip_round_trip_and_a_clock_114_ppm_out_are_survived() {
        let (caller, answerer) = call(0.580, 45.0, 114.0, 25.0);
        check_connected(&caller, &answerer);
    }

    #[test]
    fn data_crosses_both_ways_once_connected() {
        // A pattern each way that no idle line of ones could be mistaken for.
        let from_call: Vec<bool> = (0..6000).map(|i| (i * 37 + 11) % 7 < 3).collect();
        let from_answer: Vec<bool> = (0..6000).map(|i| (i * 13 + 5) % 5 < 2).collect();
        let (caller, answerer, at_call, at_answer) = call_with_data(0.030, 45.0, 60.0, 14.0, &from_call, &from_answer);
        check_connected(&caller, &answerer);
        let contains = |haystack: &[bool], needle: &[bool]| haystack.windows(needle.len()).any(|w| w == needle);
        assert!(contains(&at_answer, &from_call), "the answer end did not receive the call end's data ({} bits)", at_answer.len());
        assert!(contains(&at_call, &from_answer), "the call end did not receive the answer end's data ({} bits)", at_call.len());
    }

    /// Every trellis code, with non-linear encoding on and off and with
    /// expanded shaping, asked for by both ends: each end's MP carries what
    /// it asked, the far transmitter sends with it, the decoder reads with
    /// it, and data crosses both ways bit for bit at 31 200 and 33 600.
    #[test]
    fn data_crosses_both_ways_with_each_trellis_code_and_option() {
        let (from_call, from_answer) = (pattern(6000, 37), pattern(6000, 13));
        let mut cases = Vec::new();
        for trellis in [Trellis::States16, Trellis::States32, Trellis::States64] {
            for (non_linear, expanded) in [(false, false), (true, true)] {
                cases.push((trellis, non_linear, expanded));
            }
        }
        cases.push((Trellis::States64, true, false));
        cases.push((Trellis::States32, false, true));
        for (trellis, non_linear, expanded) in cases {
            let asks = Asks { trellis: Some(trellis), non_linear: Some(non_linear), expanded: Some(expanded), ..Asks::default() };
            let (caller, answerer, at_call, at_answer) = call_with_asks(asks, &from_call, &from_answer);
            let case = format!("{trellis:?}, non-linear {non_linear}, expanded {expanded}");
            check_connected(&caller, &answerer);
            for m in [&caller, &answerer] {
                let ours = m.our_mp().unwrap();
                assert_eq!((ours.trellis, ours.non_linear, ours.expanded_shaping), (trellis, non_linear, expanded), "{case}");
                // The decoder at work and the encoder at work, not only
                // what the MPs say they should be. A decoder after the far
                // end's channel has the bend taken out before it, so its own
                // parameters say none; what it was made from says.
                let decoder = *m.decoder.as_ref().expect("no decoder").params();
                assert_eq!((decoder.code, decoder.framing.expanded), (code_of(trellis), expanded), "{case}");
                let rx = m.receive_params().unwrap();
                let tx = *m.source.encoder.as_ref().expect("no encoder").params();
                for p in [rx, tx] {
                    assert_eq!((p.code, p.nonlinear, p.framing.expanded), (code_of(trellis), non_linear, expanded), "{case}");
                }
            }
            assert!(contains(&at_answer, &from_call), "{case}: call to answer lost ({} bits)", at_answer.len());
            assert!(contains(&at_call, &from_answer), "{case}: answer to call lost ({} bits)", at_call.len());
        }
    }

    /// A line that falls away above 2900 Hz each way, with noise 36 dB
    /// under the signal added after it: each end's equaliser lifts the noise
    /// at the top of the band, and the noise it leaves is coloured. With
    /// precoding, each end's MP is a Type 1 with the coefficients that whiten
    /// it, the far transmitter precodes with them, and this end's decoder
    /// sees less noise at the same rate. Left to choose, each end asks for a
    /// rate no lower than without. Data crosses bit for bit every time.
    #[test]
    fn precoding_gives_each_end_its_prediction_gain_and_data_crosses() {
        let (from_call, from_answer) = (pattern(6000, 37), pattern(6000, 13));
        // (role, precoding, capped, noise at unit power, gain predicted, rate received)
        let mut runs = Vec::new();
        for capped in [true, false] {
            for precoding in [false, true] {
                let case = format!("precoding {precoding}, capped {capped}");
                let asks = Asks { precoding: Some(precoding), ..Asks::default() };
                let one_way = 0.030;
                let mut link = Link::new(one_way, 36.0, 60.0).low_pass(2900.0);
                for m in [&mut link.caller, &mut link.answerer] {
                    m.set_asks(asks);
                    if capped {
                        m.receive_cap = Some(11);
                    }
                }
                assert!(link.run_until(16.0, Link::both_connected), "{case}: stuck at {} and {}", link.caller.phase(), link.answerer.phase());
                link.caller.send_bits(&from_call);
                link.answerer.send_bits(&from_answer);
                link.run_until(0.5 + 2.0 * one_way, |_| false);
                assert!(contains(&link.at_answer, &from_call), "{case}: call to answer lost");
                assert!(contains(&link.at_call, &from_answer), "{case}: answer to call lost");
                // The scope's points are points of the grid with the
                // symbol's error about them, precoded or not: how far each
                // is from the nearest, in grid units squared, is the noise
                // and not the two thirds that anywhere at all comes to.
                let scale = Decoder::new(*link.answerer.source.encoder.as_ref().expect("no encoder").params()).grid_scale();
                let mut shown = Vec::new();
                link.run_until(0.3, |l| {
                    shown.extend(l.caller.constellation_point());
                    false
                });
                let off = |v: f64| {
                    let v = v * scale;
                    v - (2.0 * ((v - 1.0) / 2.0).round() + 1.0)
                };
                let out = shown.iter().map(|&(re, im)| off(re).powi(2) + off(im).powi(2)).sum::<f64>() / shown.len() as f64;
                assert!(out < 0.4, "{case}: the scope's points are {out:.3} grid units squared from the grid");
                for (m, far) in [(&link.caller, &link.answerer), (&link.answerer, &link.caller)] {
                    let role = m.settings().role;
                    let ours = m.our_mp().unwrap();
                    let decoder = m.decoder.as_ref().unwrap_or_else(|| panic!("{case}: {role:?} has no decoder"));
                    let far_encoder = far.source.encoder.as_ref().expect("no encoder");
                    if precoding {
                        // A Type 1, with coefficients other than zero, and the
                        // far transmitter using them.
                        let h = ours.precoding.expect("a Type 0 MP");
                        assert!(h.iter().any(|&c| c != (0, 0)), "{case}: {role:?}: {h:?}");
                        assert_eq!(far_encoder.params().precoding, h, "{case}: {role:?}");
                        assert!(m.channel.is_some(), "{case}: {role:?}: no channel put back in");
                    } else {
                        assert_eq!(ours.precoding, None, "{case}: {role:?}");
                        assert_eq!(far_encoder.params().precoding, [(0, 0); 3], "{case}: {role:?}");
                    }
                    // The decoder's noise at unit signal power: its cost a 4D
                    // symbol is in grid units squared, over two 2D symbols.
                    let unit = decoder.path_cost() / (2.0 * decoder.grid_scale().powi(2));
                    let gain = m.rx.noise_prediction().map_or(0.0, |p| p.1);
                    runs.push((role, precoding, capped, unit, gain, m.rates().unwrap().1));
                }
            }
        }
        println!("{runs:?}");
        let find = |role: Role, precoding: bool, capped: bool| *runs.iter().find(|r| r.0 == role && r.1 == precoding && r.2 == capped).unwrap();
        for role in [Role::Call, Role::Answer] {
            let (plain, precoded) = (find(role, false, true), find(role, true, true));
            assert_eq!((plain.5, precoded.5), (11, 11), "{role:?}");
            let gain = plain.4;
            let less = 10.0 * (plain.3 / precoded.3).log10();
            assert!(gain > 1.0, "{role:?}: only {gain:.1} dB to gain");
            assert!(less > 0.5 * gain, "{role:?}: the decoder's noise came down {less:.1} dB of the {gain:.1} predicted");
            assert!(find(role, true, false).5 >= find(role, false, false).5, "{role:?}: a lower rate precoded");
        }
    }

    /// The auxiliary channel when both ends' MPs enable it: bytes cross each
    /// way beside the data, and the data is as it was. When only one end's
    /// does, neither uses it, and the data crosses all the same.
    #[test]
    fn the_auxiliary_channel_carries_bytes_both_ways_when_both_ends_enable_it() {
        let (from_call, from_answer) = (pattern(6000, 37), pattern(6000, 13));
        let (side_from_call, side_from_answer) = (b"from the call end".to_vec(), b"and back from the answer end".to_vec());
        for (call_on, answer_on) in [(true, true), (true, false), (false, false)] {
            let case = format!("call {call_on}, answer {answer_on}");
            let one_way = 0.030;
            let mut link = Link::new(one_way, 45.0, 60.0);
            link.caller.set_asks(Asks { auxiliary: Some(call_on), ..Asks::default() });
            link.answerer.set_asks(Asks { auxiliary: Some(answer_on), ..Asks::default() });
            // Given before data mode, so it waits for it.
            link.caller.send_auxiliary_bytes(&side_from_call);
            assert!(link.run_until(16.0, Link::both_connected), "{case}: stuck at {} and {}", link.caller.phase(), link.answerer.phase());
            link.answerer.send_auxiliary_bytes(&side_from_answer);
            link.caller.send_bits(&from_call);
            link.answerer.send_bits(&from_answer);
            // 28 characters at 20 a second, and the round trip.
            link.run_until(1.8 + 2.0 * one_way, |_| false);
            let both = call_on && answer_on;
            for m in [&link.caller, &link.answerer] {
                assert_eq!(m.our_mp().unwrap().auxiliary, if m.settings().role == Role::Call { call_on } else { answer_on }, "{case}");
                assert_eq!(m.has_auxiliary(), both, "{case}");
                assert_eq!(m.decoder.as_ref().unwrap().params().framing.auxiliary, both, "{case}");
            }
            let (at_answer, at_call) = (link.answerer.take_auxiliary_bytes(), link.caller.take_auxiliary_bytes());
            if both {
                assert_eq!(at_answer, side_from_call, "{case}");
                assert_eq!(at_call, side_from_answer, "{case}");
            } else {
                assert!(at_answer.is_empty() && at_call.is_empty(), "{case}: {at_answer:?} {at_call:?}");
            }
            assert!(contains(&link.at_answer, &from_call), "{case}: call to answer lost");
            assert!(contains(&link.at_call, &from_answer), "{case}: answer to call lost");
        }
    }

    /// Times short enough for a test: a report every second and a half, and
    /// holds of a few seconds.
    fn quick() -> Timing {
        Timing { report_every: 1.5, hold: 6.0, hold_down: 3.0, up_after: 4.5 }
    }

    /// A link whose two ends send each other link reports on the auxiliary
    /// channel, connected.
    fn reporting_link(automatic: bool) -> Link {
        let mut link = Link::new(0.030, 45.0, 60.0);
        for m in [&mut link.caller, &mut link.answerer] {
            m.set_asks(Asks { automatic: Some(automatic), ..Asks::default() });
            m.set_timing(quick());
        }
        assert!(link.run_until(16.0, Link::both_connected), "stuck at {} and {}", link.caller.phase(), link.answerer.phase());
        link
    }

    /// Data both ways, and whether it came through whole.
    fn data_crosses(link: &mut Link) -> bool {
        let (from_call, from_answer) = (pattern(3000, 37), pattern(3000, 13));
        link.at_call.clear();
        link.at_answer.clear();
        link.caller.send_bits(&from_call);
        link.answerer.send_bits(&from_answer);
        link.run_until(0.8, |_| false);
        contains(&link.at_answer, &from_call) && contains(&link.at_call, &from_answer)
    }

    /// Each end sends a link report every second and a half on the auxiliary
    /// channel, and
    /// each end has the other's: what the far end says of its own
    /// reception is what it sent, to the steps the message carries. The data
    /// is as it was. With the channel off at one end, neither end has a far
    /// report, and nothing is done.
    #[test]
    fn each_end_has_the_far_ends_link_report_and_the_data_is_whole() {
        let mut link = reporting_link(true);
        link.run_until(6.5, |_| false);
        for (m, far) in [(&link.caller, &link.answerer), (&link.answerer, &link.caller)] {
            let role = m.settings().role;
            let got = m.far_report().unwrap_or_else(|| panic!("{role:?}: no far report"));
            let sent = far.link_report().expect("the far end sent none");
            assert!(got.sequence >= 1, "{role:?}: {got:?}");
            // The report came a moment after it was made: the same, unless a
            // newer one is on its way.
            if got.sequence == sent.sequence {
                assert!((got.snr_db - sent.snr_db).abs() <= 0.125, "{role:?}: {got:?} {sent:?}");
                assert!((got.level_db - sent.level_db).abs() <= 0.25, "{role:?}");
            }
            // What the far end says matches what this end sees of the line:
            // 45 dB of noise each way, 15 dB of loss, data at a fast rate.
            assert!((got.snr_db - far.snr()).abs() < 3.0, "{role:?}: {got:?} against {}", far.snr());
            assert!((got.level_db + 15.0).abs() < 1.5, "{role:?}: level {}", got.level_db);
            assert_eq!(got.receive_rate, far.rates().unwrap().1, "{role:?}");
            assert!(got.margin_db > 3.0 && got.best_rate >= got.receive_rate, "{role:?}: {got:?}");
            assert!(got.band_snr_db.iter().all(|&b| (b - got.snr_db).abs() < 6.0), "{role:?}: {got:?}");
            assert_eq!((got.clipped, got.strays, got.renegotiations), (0, 0, 0), "{role:?}");
            assert!((got.drift_ppm.abs() - 60.0).abs() < 10.0, "{role:?}: drift {}", got.drift_ppm);
            assert_eq!(m.automatic_actions().0, 0, "{role:?}");
        }
        assert!(data_crosses(&mut link), "the data did not come through with the reports beside it");

        let mut link = Link::new(0.030, 45.0, 60.0);
        link.caller.set_asks(Asks { auxiliary: Some(false), ..Asks::default() });
        link.caller.set_timing(quick());
        link.answerer.set_timing(quick());
        assert!(link.run_until(16.0, Link::both_connected));
        link.run_until(5.0, |_| false);
        for m in [&link.caller, &link.answerer] {
            assert!(!m.has_auxiliary());
            assert_eq!(m.far_report(), None);
            assert_eq!(m.link_report(), None, "a report with nowhere to go");
        }
        assert!(data_crosses(&mut link));
    }

    /// The same rise in noise with no auxiliary channel, as with a far end
    /// that is not one of these modems: there are no reports, and an end
    /// still sees its own margin go and renegotiates down. Nothing takes the
    /// rate up again, which wants the far end's reports. With the automatic
    /// actions off, nothing is done.
    #[test]
    fn the_rate_follows_noise_down_without_the_auxiliary_channel() {
        for automatic in [true, false] {
            let mut link = Link::new(0.030, 45.0, 60.0);
            for m in [&mut link.caller, &mut link.answerer] {
                m.set_asks(Asks { automatic: Some(automatic), auxiliary: Some(false), ..Asks::default() });
                m.set_timing(quick());
            }
            assert!(link.run_until(16.0, Link::both_connected), "stuck at {} and {}", link.caller.phase(), link.answerer.phase());
            let before = (link.caller.rates().unwrap(), link.answerer.rates().unwrap());
            link.run_until(7.0, |_| false);
            for m in [&link.caller, &link.answerer] {
                assert!(!m.has_auxiliary());
                assert_eq!(m.automatic_actions().0, 0, "an action on a quiet line");
                assert_eq!(m.link_report(), None, "a report with no channel to send it on");
            }
            link.noise *= 10f64.powf(16.0 / 20.0);
            let down = |l: &Link| [&l.caller, &l.answerer].iter().any(|m| matches!(m.automatic_actions().1, Some(Action::Down)));
            if !automatic {
                assert!(!link.run_until(12.0, down), "an action with the automatic actions off");
                continue;
            }
            assert!(link.run_until(12.0, down), "no renegotiation down: {:?} {:?}", link.caller.automatic_actions(), link.answerer.automatic_actions());
            assert!(link.run_until(6.0, Link::both_connected), "stuck after going down: {} {}", link.caller.phase(), link.answerer.phase());
            let lowered = (link.caller.rates().unwrap(), link.answerer.rates().unwrap());
            assert!(lowered.0.1 < before.0.1 && lowered.1.1 < before.1.1, "{before:?} to {lowered:?}");
            link.run_until(2.0, |_| false);
            assert!(data_crosses(&mut link), "the data at the lower rates");
        }
    }

    /// Noise that rises by 16 dB and falls again. An end sees its own margin
    /// go, and renegotiates down before the line calls for a retrain; each
    /// end's MP in that renegotiation asks for what its receiver can take,
    /// so both directions come down. When the noise falls, and has stayed
    /// down past the holds, an end renegotiates up again, and both
    /// directions go up. The data comes through at each rate.
    #[test]
    fn the_rate_follows_noise_down_and_up_again() {
        let mut link = reporting_link(true);
        let before = (link.caller.rates().unwrap(), link.answerer.rates().unwrap());
        link.run_until(7.0, |_| false);
        assert_eq!(link.caller.automatic_actions().0, 0, "an action on a quiet line");
        let quiet = link.noise;
        link.noise = quiet * 10f64.powf(16.0 / 20.0);
        // One end's renegotiation down is enough for both directions: each
        // end's MP in it asks for what its own receiver can take now.
        let down = |l: &Link| [&l.caller, &l.answerer].iter().any(|m| matches!(m.automatic_actions().1, Some(Action::Down)));
        assert!(link.run_until(12.0, down), "no renegotiation down: {:?} {:?}", link.caller.automatic_actions(), link.answerer.automatic_actions());
        assert!(link.run_until(6.0, Link::both_connected), "stuck after going down: {} {}", link.caller.phase(), link.answerer.phase());
        let lowered = (link.caller.rates().unwrap(), link.answerer.rates().unwrap());
        assert!(lowered.0.1 < before.0.1 && lowered.1.1 < before.1.1, "{before:?} to {lowered:?}");
        for m in [&link.caller, &link.answerer] {
            assert!(!m.wants_retrain, "{:?} asked for a retrain", m.settings().role);
        }
        link.run_until(2.0, |_| false);
        assert!(data_crosses(&mut link), "the data at the lower rates");
        link.noise = quiet;
        let up = |l: &Link| [&l.caller, &l.answerer].iter().any(|m| matches!(m.automatic_actions().1, Some(Action::Up)));
        assert!(link.run_until(30.0, up), "no renegotiation up: {:?} {:?}", link.caller.automatic_actions(), link.answerer.automatic_actions());
        assert!(link.run_until(6.0, Link::both_connected));
        let raised = (link.caller.rates().unwrap(), link.answerer.rates().unwrap());
        assert!(raised.0.1 > lowered.0.1 && raised.1.1 > lowered.1.1, "{lowered:?} to {raised:?}");
        link.run_until(2.0, |_| false);
        assert!(data_crosses(&mut link), "the data at the higher rates again");
    }

    /// A line with 6 dB of gain: each end's report says the other end arrives
    /// too loud, and once the hold is over each end lowers its own transmit power
    /// at a renegotiation of its own, at the same rate. The far end then
    /// reports it at or under this end's own level, and the data is whole.
    #[test]
    fn each_end_turns_its_power_down_when_the_far_end_says_it_is_too_loud() {
        let mut link = Link::new(0.030, 45.0, 60.0);
        link.loss = 10f64.powf(6.0 / 20.0);
        link.noise = 10f64.powf(-45.0 / 20.0) * 0.707 * link.loss;
        for m in [&mut link.caller, &mut link.answerer] {
            m.set_timing(quick());
        }
        assert!(link.run_until(16.0, Link::both_connected), "stuck at {} and {}", link.caller.phase(), link.answerer.phase());
        let lowered = |l: &Link| l.caller.transmit_reduction() > 0 && l.answerer.transmit_reduction() > 0;
        assert!(link.run_until(25.0, lowered), "power as it was: {:?} {:?}", link.caller.automatic_actions(), link.answerer.automatic_actions());
        assert!(link.run_until(6.0, Link::both_connected));
        link.run_until(3.0, |_| false);
        for (m, far) in [(&link.caller, &link.answerer), (&link.answerer, &link.caller)] {
            let role = m.settings().role;
            assert_eq!(m.automatic_actions().1, Some(Action::Level(6)), "{role:?}");
            assert_eq!(m.automatic_actions().0, 1, "{role:?}: more than one step");
            let heard = far.link_report().unwrap();
            assert!(heard.level_db <= LOUDEST_DB + 1.0, "{role:?}: still {} dB at the far end", heard.level_db);
        }
        assert!(data_crosses(&mut link));
    }

    /// With the automatic actions turned off, the reports still go both
    /// ways, and nothing is done about them.
    #[test]
    fn with_the_automatic_actions_off_the_reports_change_nothing() {
        let mut link = reporting_link(false);
        // Room to go up, were anything to act on it: a rate capped low.
        assert!(link.caller.renegotiate(8));
        assert!(link.run_until(6.0, Link::both_connected));
        link.run_until(12.0, |_| false);
        for m in [&link.caller, &link.answerer] {
            assert!(m.far_report().is_some());
            assert_eq!(m.automatic_actions(), (0, None));
            assert_eq!((m.renegotiations(), m.transmit_reduction()), (1, 0));
        }
        assert_eq!(link.caller.rates().unwrap().1, 8, "the cap stood");
    }

    /// A ceiling in one end's asks holds both directions to it, at the
    /// start-up and through a renegotiation, and lifting it lets the next
    /// renegotiation go back up.
    #[test]
    fn a_rate_ceiling_in_one_end_holds_both_ways() {
        let mut link = Link::new(0.010, 36.0, 0.0);
        link.caller.set_asks(Asks { max_rate: Some(9), ..link.caller.asks() });
        assert!(link.run_until(16.0, Link::both_connected), "stuck at {} and {}", link.caller.phase(), link.answerer.phase());
        assert_eq!(link.caller.rates().unwrap(), (9, 9));
        assert_eq!(link.answerer.rates().unwrap(), (9, 9));
        link.caller.set_asks(Asks { max_rate: Some(5), ..link.caller.asks() });
        assert!(link.caller.renegotiate(5));
        link.run_until(0.5, |_| false);
        assert!(link.run_until(6.0, Link::both_connected));
        assert_eq!(link.caller.rates().unwrap(), (5, 5));
        link.caller.set_asks(Asks { max_rate: None, ..link.caller.asks() });
        assert!(link.caller.renegotiate(14));
        link.run_until(0.5, |_| false);
        assert!(link.run_until(6.0, Link::both_connected));
        let (up, down) = link.caller.rates().unwrap();
        assert!(up > 9 && down > 9, "{up} {down}");
        assert!(data_crosses(&mut link));
    }

    #[test]
    fn coefficients_fit_mp_and_keep_y_within_255() {
        let c = |re: f64, im: f64| dsp::Complex::new(re, im);
        assert_eq!(coefficients([c(0.5, -0.25), c(0.0, 0.125), c(-1.0, 0.0)]), [(8192, -4096), (0, 2048), (-16384, 0)]);
        // Over the limit together: scaled down to it, in proportion.
        let big = coefficients([c(1.9, 1.9), c(1.0, 0.0), c(0.0, -0.2)]);
        let sum: f64 = big.iter().map(|&(re, im)| (f64::from(re).abs() + f64::from(im).abs()) / 16384.0).sum();
        assert!((sum - MOST_COEFFICIENTS).abs() < 1e-3, "{big:?} adds to {sum}");
        assert!(big.iter().all(|&(re, im)| re > -32768 && im > -32768));
    }

    #[test]
    fn the_mp_is_a_type_1_unless_precoding_is_turned_off() {
        let mut modem = Modem::new(settings(Role::Call, 0.1), FS);
        modem.set_asks(Asks::default());
        // No noise read yet: a Type 1 of zeros.
        assert_eq!(modem.make_mp().precoding, Some([(0, 0); 3]));
        modem.set_asks(Asks { precoding: Some(false), ..Asks::default() });
        assert_eq!(modem.make_mp().precoding, None);
        // The auxiliary channel is enabled unless told otherwise: the link
        // reports ride on it.
        assert!(modem.make_mp().auxiliary);
        modem.set_asks(Asks { auxiliary: Some(false), ..Asks::default() });
        assert!(!modem.make_mp().auxiliary);
    }

    #[test]
    fn mp_asks_for_64_states_and_for_non_linear_encoding_and_expanded_shaping_where_they_help() {
        let asks = Asks::default();
        // The best code, non-linear encoding from 28 800, and expanded
        // shaping on every row of Table 10 when both ends have 1664 points.
        assert_eq!(asks.choose(SymbolRate::S3429, 14, true), (Trellis::States64, true, true));
        assert_eq!(asks.choose(SymbolRate::S3429, 12, true), (Trellis::States64, true, true));
        assert_eq!(asks.choose(SymbolRate::S3429, 11, true), (Trellis::States64, false, true));
        assert_eq!(asks.choose(SymbolRate::S2400, 4, true), (Trellis::States64, false, true));
        // Without them, expanded only where it fits in what 28 800 needs:
        // at 3000 symbols a second 28 800 is 1152 points minimum and 1408
        // expanded, while 26 400 expanded is 832.
        assert!(!asks.choose(SymbolRate::S3000, 12, false).2);
        assert!(asks.choose(SymbolRate::S3000, 11, false).2);
        // At 2800, 26 400 is the top row: 1024 points minimum, 1280 expanded.
        assert!(!asks.choose(SymbolRate::S2800, 11, false).2);
        assert!(asks.choose(SymbolRate::S2800, 10, false).2);
        // What is forced is asked for whatever the rate.
        let forced = Asks { trellis: Some(Trellis::States16), non_linear: Some(false), expanded: Some(false), ..Asks::default() };
        assert_eq!(forced.choose(SymbolRate::S3429, 14, true), (Trellis::States16, false, false));
        let forced = Asks { trellis: Some(Trellis::States32), non_linear: Some(true), expanded: Some(true), ..Asks::default() };
        assert_eq!(forced.choose(SymbolRate::S3000, 4, false), (Trellis::States32, true, true));
    }

    #[test]
    fn the_mp_made_carries_what_is_asked() {
        let mut modem = Modem::new(settings(Role::Call, 0.1), FS);
        modem.set_asks(Asks::default());
        let mp = modem.make_mp();
        assert_eq!((mp.trellis, mp.expanded_shaping), (Trellis::States64, true));
        let asks = Asks { trellis: Some(Trellis::States32), non_linear: Some(false), expanded: Some(false), ..Asks::default() };
        modem.set_asks(asks);
        let mp = modem.make_mp();
        assert_eq!((mp.trellis, mp.non_linear, mp.expanded_shaping), (Trellis::States32, false, false));
        assert_eq!(modem.asks(), asks);
    }

    /// A pattern no idle line of ones could be mistaken for.
    fn pattern(length: usize, step: usize) -> Vec<bool> {
        (0..length).map(|i| (i * step + 11) % 7 < 3).collect()
    }

    fn contains(haystack: &[bool], needle: &[bool]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn either_end_renegotiates_the_rate_and_data_crosses_at_the_new_one() {
        for initiator in [Role::Call, Role::Answer] {
            let mut link = Link::new(0.030, 45.0, 60.0);
            assert!(link.run_until(20.0, Link::both_connected), "never connected: {}", link.caller.phase());
            let before = link.caller.rates().unwrap();
            // The initiating end offers to receive no faster than 19 200.
            assert!(link.end(initiator).renegotiate(8));
            assert_eq!(link.end(initiator).status(), Status::Retraining);
            // The far end hears S, both are back at MP, and both come out.
            let answered = link.run_until(1.0, |l| l.caller.status() == Status::Retraining && l.answerer.status() == Status::Retraining);
            assert!(answered, "{initiator:?} began, and the other end never answered");
            assert!(link.run_until(6.0, Link::both_connected), "{initiator:?}: stuck at {} and {}", link.caller.phase(), link.answerer.phase());
            let (call_tx, call_rx) = link.caller.rates().unwrap();
            let (answer_tx, answer_rx) = link.answerer.rates().unwrap();
            assert_eq!((call_tx, call_rx), (answer_rx, answer_tx), "{initiator:?}");
            let slowed = match initiator {
                Role::Call => call_rx,
                Role::Answer => answer_rx,
            };
            assert_eq!(slowed, 8, "{initiator:?}: was {before:?}");
            // The other way is as fast as it was.
            let kept = match initiator {
                Role::Call => call_tx,
                Role::Answer => answer_tx,
            };
            assert_eq!(kept, if initiator == Role::Call { before.0 } else { before.1 }, "{initiator:?}");
            for m in [&link.caller, &link.answerer] {
                assert_eq!(m.renegotiations(), 1);
                assert_eq!(m.b1_errors(), 0, "{:?}", m.settings().role);
            }
            // And data goes both ways at the new rates.
            let (from_call, from_answer) = (pattern(4000, 37), pattern(4000, 13));
            link.at_call.clear();
            link.at_answer.clear();
            link.caller.send_bits(&from_call);
            link.answerer.send_bits(&from_answer);
            link.run_until(0.8, |_| false);
            assert!(contains(&link.at_answer, &from_call), "{initiator:?}: call to answer lost");
            assert!(contains(&link.at_call, &from_answer), "{initiator:?}: answer to call lost");
            // Again from the other end: the end that answered the first one
            // is listening for S as it was before it.
            let other = if initiator == Role::Call { Role::Answer } else { Role::Call };
            assert!(link.end(other).renegotiate(6));
            assert!(link.run_until(1.0, |l| l.caller.status() == Status::Retraining && l.answerer.status() == Status::Retraining), "{other:?} began a second, and it was not heard");
            assert!(link.run_until(6.0, Link::both_connected), "second: stuck at {} and {}", link.caller.phase(), link.answerer.phase());
            for m in [&link.caller, &link.answerer] {
                assert_eq!(m.renegotiations(), 2);
            }
            let received = |m: &Modem| m.rates().map(|r| r.1);
            assert_eq!(received(link.end(other)), Some(6), "{other:?}");
        }
    }

    /// A renegotiation the far end begins to resynchronise its receiver, as a
    /// provider's modem did in live-1789546478: nothing about the line has
    /// changed, so neither rate should. This end's receiver reads badly for a
    /// few tenths of a second after the far end's S and S-bar arrive, and
    /// worse if a slip lands in them. An MP made from that reading asked for
    /// 4800 bit/s on a 38 dB line.
    #[test]
    fn a_renegotiation_the_far_end_begins_keeps_what_data_mode_could_carry() {
        for slipped in [false, true] {
            let mut link = Link::new(0.030, 45.0, 60.0);
            assert!(link.run_until(20.0, Link::both_connected), "never connected");
            // Long enough in data mode for its readings to fill.
            link.run_until(2.5, |_| false);
            let before = link.answerer.rates().unwrap();
            // The call end asks for nothing lower: a resynchronisation.
            assert!(link.caller.renegotiate(14));
            let heard = link.run_until(1.0, |l| l.answerer.status() == Status::Retraining);
            assert!(heard, "the answer end never heard S");
            if slipped {
                link.slip(Role::Answer, true);
            }
            assert!(link.run_until(8.0, Link::both_connected), "slipped {slipped}: stuck at {}", link.answerer.phase());
            let ours = link.answerer.ours.expect("no MP");
            assert_eq!(ours.call_to_answer, before.1, "slipped {slipped}: the answer end's MP asked for less than data mode carried");
            assert_eq!(link.answerer.rates(), Some(before), "slipped {slipped}");
        }
    }

    /// 11.6.2: a modem that began a rate renegotiation and does not get an E
    /// back "shall initiate the retrain procedure" -- the far end could not
    /// follow the renegotiation, but the line may carry a call trained from
    /// scratch. It asks for a retrain rather than dropping the call.
    #[test]
    fn a_renegotiation_that_goes_unanswered_asks_for_a_retrain() {
        let mut link = Link::new(0.030, 45.0, 60.0);
        assert!(link.run_until(20.0, Link::both_connected), "never connected");
        assert!(link.caller.renegotiate(8));
        // The far end is gone: nothing comes back. The call end sends its S,
        // S-bar, TRN and MP into silence and never hears an E.
        let mut wanted = false;
        for _ in 0..(12.0 * FS) as usize {
            link.caller.step(0.0);
            if link.caller.take_retrain() {
                wanted = true;
                break;
            }
            assert!(!matches!(link.caller.status(), Status::Failed(_)), "it gave up instead of retraining");
        }
        assert!(wanted, "the unanswered renegotiation never asked for a retrain");
    }

    #[test]
    fn a_renegotiation_survives_a_voip_round_trip() {
        let mut link = Link::new(0.570, 45.0, 100.0);
        assert!(link.run_until(30.0, Link::both_connected), "never connected: {}", link.caller.phase());
        assert!(link.answerer.renegotiate(10));
        assert!(link.run_until(1.0, |l| l.caller.status() == Status::Retraining), "the call end never heard S");
        assert!(link.run_until(10.0, Link::both_connected), "stuck at {} and {}", link.caller.phase(), link.answerer.phase());
        assert_eq!(link.answerer.rates().map(|r| r.1), Some(10));
    }

    #[test]
    fn a_slip_in_data_mode_costs_only_the_data_in_flight() {
        for (towards, dropped) in [(Role::Call, true), (Role::Answer, false), (Role::Answer, true)] {
            let mut link = Link::new(0.040, 45.0, 60.0);
            assert!(link.run_until(20.0, Link::both_connected), "never connected");
            link.run_until(0.5, |_| false);
            link.slip(towards, dropped);
            let found = |l: &Link| match towards {
                Role::Call => l.caller.found_again(),
                Role::Answer => l.answerer.found_again(),
            };
            let refound = |l: &Link| match towards {
                Role::Call => l.caller.refound(),
                Role::Answer => l.answerer.refound(),
            };
            let before = link.n as f64 / FS;
            assert!(link.run_until(2.0, |l| found(l) == 1), "{towards:?} dropped {dropped}: the frames were not found again");
            // Found near where they were, and well inside the superframe of
            // 224 ms a search from nothing reads.
            assert_eq!(refound(&link), 1, "{towards:?} dropped {dropped}: found by a search from nothing");
            let took = link.n as f64 / FS - before;
            assert!(took < 0.2, "{towards:?} dropped {dropped}: {took:.3} s from the slip to the frames");
            assert!(link.both_connected(), "{towards:?} dropped {dropped}: {} and {}", link.caller.phase(), link.answerer.phase());
            let (from_call, from_answer) = (pattern(4000, 37), pattern(4000, 13));
            link.at_call.clear();
            link.at_answer.clear();
            link.caller.send_bits(&from_call);
            link.answerer.send_bits(&from_answer);
            link.run_until(1.0, |_| false);
            assert!(contains(&link.at_answer, &from_call), "{towards:?} dropped {dropped}: call to answer lost after the slip");
            assert!(contains(&link.at_call, &from_answer), "{towards:?} dropped {dropped}: answer to call lost after the slip");
        }
    }

    #[test]
    fn an_e_that_never_arrives_is_found_from_the_data_after_it() {
        let mut link = Link::new(0.030, 45.0, 0.0);
        link.caller.listening.deaf_to_e = true;
        assert!(link.run_until(25.0, Link::both_connected), "stuck at {} and {}", link.caller.phase(), link.answerer.phase());
        assert_eq!(link.caller.found_again(), 1);
        assert_eq!(link.answerer.found_again(), 0);
        let (from_call, from_answer) = (pattern(4000, 37), pattern(4000, 13));
        link.at_call.clear();
        link.at_answer.clear();
        link.caller.send_bits(&from_call);
        link.answerer.send_bits(&from_answer);
        link.run_until(1.0, |_| false);
        assert!(contains(&link.at_answer, &from_call), "call to answer lost");
        assert!(contains(&link.at_call, &from_answer), "answer to call lost");
    }

    #[test]
    fn a_cleardown_from_either_end_ends_the_call_at_both() {
        for initiator in [Role::Call, Role::Answer] {
            let mut link = Link::new(0.030, 45.0, 0.0);
            assert!(link.run_until(20.0, Link::both_connected), "never connected");
            assert!(link.end(initiator).clear_down());
            let over = |l: &Link| l.caller.status() == Status::ClearedDown && l.answerer.status() == Status::ClearedDown;
            assert!(link.run_until(4.0, over), "{initiator:?}: at {:?} and {:?}", link.caller.status(), link.answerer.status());
            assert_eq!(link.caller.phase(), "V.34 cleared down");
        }
    }

    #[test]
    fn s_is_heard_in_data_and_its_turn_to_s_bar_is_found() {
        let unit = |p: Point| Complex::new(f64::from(p.0), f64::from(p.1)).scale(receiver::unit(Size::Four));
        // Scrambled four-point data -- data mode at 4800 -- is never S.
        let mut watch = SWatch::default();
        let mut seed = 99u32;
        for _ in 0..200_000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let quarters = seed >> 16 & 3;
            let y = unit(signals::s(0)) * [Complex::ONE, Complex::I, -Complex::ONE, -Complex::I][quarters as usize];
            assert_eq!(watch.feed(y), Watched::Nothing);
        }
        // S turned any way at all, then S-bar.
        for turn in [Complex::ONE, Complex::I, -Complex::ONE, -Complex::I] {
            let mut watch = SWatch::default();
            let mut heard = None;
            for n in 0..signals::S_SYMBOLS {
                if watch.feed(unit(signals::s(n)) * turn) == Watched::S {
                    heard.get_or_insert(n);
                }
            }
            assert_eq!(heard, Some(S_HEARD + 1), "S turned {turn:?}");
            let turned = (0..signals::S_BAR_SYMBOLS).position(|n| watch.feed(unit(signals::s_bar(n)) * turn) == Watched::SBar);
            assert_eq!(turned, Some(1), "S-bar turned {turn:?}");
        }
    }

    #[test]
    fn a_far_end_that_never_speaks_is_given_up_on() {
        let mut caller = Modem::new(settings(Role::Call, 1.0), FS);
        for _ in 0..(6.0 * FS) as usize {
            caller.step(0.0);
        }
        assert_eq!(caller.status(), Status::Failed("no J from the answer modem"));
        // On a round trip of 1 s the TRN of phase 3 is 2 s, and the wait
        // for S starts after it.
        let mut answerer = Modem::new(settings(Role::Answer, 1.0), FS);
        for _ in 0..(5.0 * FS) as usize {
            answerer.step(0.0);
        }
        assert_eq!(answerer.status(), Status::Failed("no S from the call modem"));
    }

    #[test]
    fn rates_follow_both_ends_limits() {
        let call = Mp { call_to_answer: 14, answer_to_call: 10, rates: Mp::rates_up_to(14), asymmetric: true, ..Mp::default() };
        let answer = Mp { call_to_answer: 12, answer_to_call: 14, rates: Mp::rates_up_to(14) & !(1 << 11), asymmetric: true, ..Mp::default() };
        // 12 is not enabled at the answer end, so call to answer steps down to
        // 11; answer to call is the call end's limit of 10.
        assert_eq!(negotiate(&call, &answer), (11, 10));
        let symmetric = Mp { asymmetric: false, ..answer };
        assert_eq!(negotiate(&call, &symmetric), (10, 10));
    }

    /// When a watch for tone B takes a tone for a retrain, in seconds from the
    /// tone's start, and how many times: 70 ms of silence, which a digital
    /// modem's retrain opens with (9.5.1.1/V.90), 1200 Hz at `amplitude` for
    /// 200 ms, and silence again.
    fn tone_b_taken(watch: &mut RetrainWatch, amplitude: f64) -> (Option<f64>, usize) {
        let silence = (0.070 * FS) as usize;
        let tone = (0.200 * FS) as usize;
        let mut nco = dsp::Nco::new(1200.0, FS);
        let (mut first, mut times) = (None, 0);
        for i in 0..silence + tone + silence {
            let x = if (silence..silence + tone).contains(&i) { amplitude * nco.step().1 } else { 0.0 };
            if watch.feed(x, FS) {
                first.get_or_insert((i - silence) as f64 / FS);
                times += 1;
            }
        }
        (first, times)
    }

    /// How soon after it begins a tone switched on from silence is taken for
    /// a retrain, with or without a level: "for more than 50 ms"
    /// (9.5.2.2/V.90), and 66 ms in the event. The 55 ms are counted from
    /// when the tone stands clear of what is 150 Hz either side of it, and a
    /// tone's switch-on splashes there for its first 11 ms. The live beep
    /// was taken 66.5 ms in (live-1790032877, 35.3445 to 35.411 s).
    const TAKEN_BY: f64 = 0.070;

    /// The server's tone B as a live call's phase 2 heard it, 5339 of 32768,
    /// and the softphone's beep that call took for its retrain, 10 dB under
    /// it (live-1790032877). Knowing the level, the watch lets the beep go
    /// by, and takes a tone B at the level or a little under it at the very
    /// sample it would have without.
    #[test]
    fn a_tone_b_well_under_the_one_phase_2_heard_is_not_a_retrain() {
        let level = 5339.0 / 32768.0;
        let down = |db: f64| level * 10f64.powf(-db / 20.0);
        let watch = || RetrainWatch::new(Role::Call, FS).heard_before(Some(level));
        assert_eq!(tone_b_taken(&mut watch(), down(10.0)), (None, 0), "10 dB down");
        for db in [0.0, 3.0] {
            let (at, times) = tone_b_taken(&mut watch(), down(db));
            let at = at.unwrap_or_else(|| panic!("{db} dB down was never taken for tone B"));
            assert!(at > 0.050 && at <= TAKEN_BY, "{db} dB down: taken {:.1} ms in", at * 1e3);
            assert_eq!(times, 1, "{db} dB down");
            assert_eq!(tone_b_taken(&mut RetrainWatch::new(Role::Call, FS), down(db)).0, Some(at), "{db} dB down");
        }
    }

    /// With no level from phase 2 the watch is the one V.34 and the digital
    /// modem use, sample for sample: anything audible and clear for 55 ms is
    /// a retrain, however quiet, and is told once.
    #[test]
    fn with_no_level_from_phase_2_the_watch_is_as_it_was() {
        // The watch as it was before it knew of levels.
        struct Before {
            on: dsp::ToneDetector,
            below: dsp::ToneDetector,
            above: dsp::ToneDetector,
            held: u64,
        }
        let level = 5339.0 / 32768.0;
        for db in [0.0, 3.0, 10.0, 20.0] {
            let (at, times) = tone_b_taken(&mut RetrainWatch::new(Role::Call, FS).heard_before(None), level * 10f64.powf(-db / 20.0));
            let at = at.unwrap_or_else(|| panic!("{db} dB down was never taken for tone B"));
            assert!(at > 0.050, "{db} dB down: taken {:.1} ms in", at * 1e3);
            assert_eq!(times, 1, "{db} dB down");
        }
        // Tones of every length either side of the 55 ms, loud and quiet, on
        // the frequency and off it, over a little noise, at both ends' tones.
        for (far, freq) in [(Role::Call, 1200.0), (Role::Answer, 2400.0)] {
            let mut watch = RetrainWatch::new(far, FS).heard_before(None);
            let detector = |f: f64| dsp::ToneDetector::new(f, 10.0, FS);
            let mut before = Before { on: detector(freq), below: detector(freq - 150.0), above: detector(freq + 150.0), held: 0 };
            let mut seed = 0x2545_f491u32;
            let mut taken = Vec::new();
            for (n, &(ms, amplitude, off)) in
                [(40.0, 0.2, 0.0), (54.0, 0.1, 0.0), (56.0, 0.1, 0.0), (80.0, 0.009, 0.0), (300.0, 0.3, 0.0), (120.0, 0.2, 60.0), (200.0, 0.05, 0.0)]
                    .iter()
                    .enumerate()
            {
                let mut nco = dsp::Nco::new(freq + off, FS);
                taken.push(false);
                for i in 0..((ms + 100.0) * FS / 1000.0) as usize {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    let noise = (f64::from(seed) / f64::from(u32::MAX) - 0.5) * 1e-3;
                    let x = noise + if (i as f64) < ms * FS / 1000.0 { amplitude * nco.step().1 } else { 0.0 };
                    for d in [&mut before.on, &mut before.below, &mut before.above] {
                        d.feed(x);
                    }
                    let clear = before.on.amplitude() > RETRAIN_TONE_CLEAR * before.below.amplitude().max(before.above.amplitude())
                        && before.on.amplitude() > 0.008;
                    before.held = if clear { before.held + 1 } else { 0 };
                    let was = before.held == (RETRAIN_TONE_HELD * FS) as u64;
                    assert_eq!(watch.feed(x, FS), was, "{far:?}: tone {n}, sample {i}");
                    taken[n] |= was;
                }
            }
            // Some taken and some not, or the comparison proves little.
            assert!(taken.contains(&true) && taken.contains(&false), "{far:?}: {taken:?}");
        }
    }
}
