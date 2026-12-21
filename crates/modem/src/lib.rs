//! A modem: the whole of one, from `ATD` to samples on the line.
//!
//! Everything below this has been built and tested on its own. A data pump
//! turns bits into a waveform and back; a handshake gets two of them to agree;
//! V.42 makes the resulting bit stream reliable; an AT interpreter turns what
//! a terminal types into requests. None of that is a modem until something
//! decides when each of them applies, which is what this does.
//!
//! The states are V.250's, and there are only four that matter. In *command*
//! state the terminal is talking to the modem and what it types is parsed. In
//! *handshaking* the line is up but the two ends have not agreed anything yet,
//! and the terminal is told nothing until they do. In *data* state everything
//! the terminal types goes down the line and everything arriving comes back
//! up, and nothing is parsed at all. *Online command* state is the odd one:
//! the connection is still there but the terminal has escaped back to talking
//! to the modem, which is how a caller hangs up without dropping carrier
//! first.
//!
//! The escape is the well-known three plusses, and the reason it needs a
//! second of quiet either side is that otherwise a file containing them would
//! drop the call carrying it.

use at::escape::EscapeDetector;
use at::result::ResultCode;
use at::{Action, Interpreter};
use datapump::AsyncBits;
use dsp::dtmf;
use datapump::bell103;
use datapump::bell202;
use datapump::bell212;
use datapump::hst;
use datapump::k56;
use datapump::v21;
use datapump::v22bis;
use datapump::v23;
use datapump::v26;
use datapump::v32;
use datapump::v33;
use datapump::v34;
use datapump::v90;
pub use datapump::v92::hold;

use datapump::v91;
use datapump::x2;
pub use datapump::v92::memo::Recognized;
pub mod bbs;
mod automode;
mod faxcall;
pub mod memos;
mod varc;
pub use varc::VarcMode;

pub use faxcall::FaxCall;

use datapump::v8 as v8line;
use datapump::v8bis;
use v8::{Access, CallFunction, Modulation, Modulations, Pcm, PcmRole};
use ec::stack::Phase;
use ec::xid::Compression;
use ec::{Params, Role as EcRole, Stack};

/// Whether this end wants PCM upstream: a V.92 server offers it in its INFO1d,
/// and a V.92 caller asks for it with a Table 18 INFO1a when that offer is
/// there (9.3).
///
/// Off by default while V.92's Phases 3 and 4 are new: with it off the server
/// clears bit 70, the caller sends V.90's Table 10 whatever the server said,
/// and the call is V.90 in every particular. `BINMODEM_V92_PCM_UP=1` turns it
/// on, at either end; both have to have it for PCM to go up.
/// The S-parameter that offers U.S. Robotics x2 (`at::registers`).
const X2_REGISTER: u8 = 70;
/// The S-parameter that offers K56flex (`at::registers`).
const K56_REGISTER: u8 = 71;
/// Seconds a K56flex server waits for CRd from the start of its CRe.
const K56_PATIENCE: f64 = 2.0;

/// The S-register that enables the V.34 auxiliary channel in this end's MP.
const V34_AUXILIARY_REGISTER: u8 = 75;

/// The S-register that lets a V.34 call act on the far end's link reports.
const V34_AUTOMATIC_REGISTER: u8 = 76;

fn v92_pcm_upstream_wanted() -> bool {
    match std::env::var("BINMODEM_V92_PCM_UP") {
        Ok(v) => matches!(v.trim(), "1" | "yes" | "on" | "true"),
        Err(_) => false,
    }
}

/// When a V.92 call uses the short start-up (V.92 9.2 and 9.4; V.250's +PQC
/// and +PSS say the same three things in two commands).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuickConnect {
    /// Never: no QC1a is sent and none is answered.
    Off,
    /// On a recognised connection: a QC1a is answered, and one is sent when
    /// a memo of an earlier V.92 call to the same place is in hand (see
    /// [`Modem::set_quick_memo`]).
    #[default]
    Recognized,
    /// A QC1a is sent on every V.92 call, memo or none.
    Always,
}

/// `BINMODEM_V92_QC` when the modem is made: `0` or `off` for never,
/// `always` for every call, anything else or nothing for recognised
/// connections only.
fn v92_quick_connect_wanted() -> QuickConnect {
    match std::env::var("BINMODEM_V92_QC").as_deref().map(str::trim) {
        Ok("0" | "off" | "no" | "false") => QuickConnect::Off,
        Ok("always" | "2") => QuickConnect::Always,
        _ => QuickConnect::Recognized,
    }
}

/// What an HST call is doing, for a front panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HstStatus {
    /// The forward channel's rate and the back channel's, in bit/s.
    pub forward: u32,
    pub back: u32,
    /// Whether this end is sending on the forward channel just now.
    pub sending_fast: bool,
    /// Whether the session is past the answer tone.
    pub started: bool,
    /// Whether MNP is up.
    pub linked: bool,
    /// Whether the forward channel is training or being handed over.
    pub training: bool,
    /// Frames this end has had to send again, so far.
    pub retransmitted: u64,
    /// Where the call has got, in words.
    pub phase: &'static str,
}

/// `BINMODEM_V92_TONEQ_MS` when a call is placed: end TONEq after that many
/// milliseconds even while ANSpcm goes on, as a test (see
/// [`v8line::Modem::with_toneq_cap`]). Unset, empty or not a number: TONEq
/// lasts until ANSpcm stops, as 9.2.1.3/V.92 has it.
fn v92_toneq_cap() -> Option<f64> {
    let ms: f64 = std::env::var("BINMODEM_V92_TONEQ_MS").ok()?.trim().parse().ok()?;
    (ms.is_finite() && ms > 0.0).then_some(ms / 1000.0)
}

/// How long after a quick connect's hand-over the analogue modem waits for
/// the far end's INFO0d or tone B, beyond the round trip: 9.4.2.2.2/V.92's
/// 2500 ms, which it gives the tone B reversal after INFO0a.
///
/// Sized against a 60 s budget: NetZero's POPs hang up on a call that has
/// not connected within 60 s of answering. In live-1795315036 the hand-over
/// came 8.8 s into the call, so with its 0.85 s round trip the CM goes out
/// at about 12.2 s; a full start-up from V.8 reaches phase 3 about 10 s after
/// its CM, which leaves the rest of the minute for phases 3 and 4. Waiting
/// for phase 2's own 20 s limit instead put the CM at about 29 s, and a call
/// that then needed a V.90 retrain as well would not have fitted.
const QUICK_PHASE2_WAIT: f64 = 2.5;

/// The round trip to allow for when the memo has none (an unmeasured one,
/// from `BINMODEM_V92_QC=always`): about the longest the international SIP
/// routes to US servers have shown.
const QUICK_ROUND_TRIP: f64 = 1.5;

/// How long CM goes on, beyond the round trip, after a quick connect the far
/// end never followed into Phase 2: two CMs for it to answer (8.2.2) and two
/// JMs for this end to believe (8.1.2), about 0.4 s each, with room to spare.
/// Short for the same 60 s budget as [`QUICK_PHASE2_WAIT`]: a far end that
/// answers no CM either is hung up on about 8.3 s after the hand-over
/// (17.1 s into live-1795315036), so a redial still has time to work.
const QUICK_RESCUE_PATIENCE: f64 = 4.0;

/// Which end of the call this modem is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Calling,
    Answering,
}

/// What the modem is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// On hook. The line is not connected and nothing is transmitted.
    Command,
    /// Off hook, negotiating. V.250 has the terminal hear nothing until this
    /// ends, one way or the other.
    Handshaking,
    /// Connected, and everything the terminal types goes down the line.
    Data,
    /// Connected, but the terminal has escaped back to talking to the modem.
    OnlineCommand,
}

/// Why a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The terminal asked, with `ATH`.
    LocalRequest,
    /// The terminal typed something while the call was being placed, which
    /// V.250 5.6.1 makes an instruction to give up on it.
    Aborted,
    /// The far end went away.
    CarrierLost,
    /// The handshake never completed.
    NoAnswer,
    /// The terminal asked for compression and the far end would not.
    NoCompression,
    /// The terminal asked for error control and there was none to be had.
    ///
    /// V.250 Table 20: an `<orig_fbk>` of 2 or above means "if error control
    /// not established, disconnect". A connection the DTE said it would not
    /// accept unprotected is not one to hand it anyway.
    NoErrorControl,
}

/// The line side, whichever modulation is in use.
///
/// The two are shaped alike on purpose: a sample in, a sample out, a status,
/// and bits either way. What sits above them has no business knowing which is
/// which, and the only place that decides is `+MS`.
#[derive(Debug)]
enum Pump {
    /// V.22bis: two directions in two halves of the band, 1200 or 2400 bit/s.
    V22bis(Box<v22bis::handshake::Modem>),
    /// V.32: both directions in the whole band at once, 4800 or 9600 bit/s,
    /// with the echo canceller that makes that possible.
    V32(Box<v32::startup::Modem>),
    /// Bell 103 or V.21: 300 bit/s, two tones a direction, and nothing else
    /// at all. Which of the two is in the modem's `Plan`.
    Bell103(Box<bell103::Modem>),
    /// Bell 212A: V.22's 1200 bit/s DPSK behind Bell's own handshake, and a
    /// Bell 103 inside it for a far end that is one.
    Bell212(Box<bell212::Modem>),
    /// Bell 202: 1200 bit/s FSK on one band, the two ends taking turns.
    Bell202(Box<bell202::Modem>),
    /// V.23: 1200 or 600 bit/s FSK one way and 75 bit/s back, or the
    /// forward channel both ways, one end at a time.
    V23(Box<v23::Modem>),
    /// V.26 on four wires, or V.26 bis half duplex: four-phase DPSK at
    /// 1200 baud on 1800 Hz.
    V26(Box<v26::Modem>),
    /// V.26 ter: the same signal both ways at once, by echo cancellation.
    V26ter(Box<v26::ter::Modem>),
    /// V.34: the line probed and ranged in phase 2, both receivers trained
    /// and data mode's parameters exchanged in phases 3 and 4, and data after.
    V34(Box<v34::startup::Modem>),
    /// V.90's analogue modem: V.34 upstream and codewords downstream, after
    /// V.90's own phase 2 -- or V.34 in both directions, if the far end turns
    /// out not to be a V.90 server after all.
    V90(Box<v90::startup::Analogue>),
    /// V.90's digital modem, answering: codewords downstream at exactly the
    /// levels the far end's encoder turns back into them, and V.34 upstream.
    V90Server(Box<v90::server::Line>),
    /// V.33: 14 400 or 12 000 on a four-wire leased circuit, each end
    /// sending all the time, with no echo canceller and no answer tone.
    V33(Box<v33::Modem>),
    /// U.S. Robotics x2's client, calling: V.34's phase 2, then x2 if the
    /// server's INFO0a says it is an x2 server, and V.34 to the end if not.
    X2(Box<x2::analogue::Line>),
    /// The K56flex client, calling: V.34's phase 2 with INFO1c saying
    /// K56flex, then K56flex if the server's INFO1a says it back.
    K56(Box<k56::client::Line>),
    /// V.91: codewords both ways, both ends on a digital path.
    V91(Box<v91::line::Line>),
}

impl Pump {
    /// The same answering pump with its answer tone already behind it, for
    /// automode's offers after ANSam.
    fn past_answer_tone(self) -> Self {
        match self {
            Self::V32(m) => Self::V32(Box::new(m.past_answer_tone())),
            Self::V22bis(m) => Self::V22bis(Box::new(m.past_answer_tone())),
            Self::Bell212(m) => Self::Bell212(Box::new(m.past_billing())),
            Self::V23(m) => Self::V23(Box::new(m.past_answer_tone())),
            Self::V26ter(m) => Self::V26ter(Box::new(m.past_answer_tone())),
            other => other,
        }
    }

    /// Whether an answering pump offered by automode has heard the caller
    /// answer its offer.
    fn heard_caller(&self) -> bool {
        match self {
            Self::V32(m) => !matches!(m.phase(), "answer tone" | "AC" | "AC (retrain)"),
            Self::V22bis(m) => !matches!(m.phase(), "answer tone" | "unscrambled ones"),
            Self::Bell212(m) => !matches!(m.phase(), "billing delay" | "answer tone"),
            // The caller's carrier at mark, not only its carrier: on two
            // wires this end's own 1650 Hz comes back, and a little of it
            // reaches the 980 and 1180 Hz band. It reads far off mark there.
            Self::Bell103(m) => m.carrier() && m.level() > 0.5,
            Self::V23(m) => m.heard_caller(),
            Self::V26ter(m) => m.heard_caller(),
            _ => true,
        }
    }

    fn step(&mut self, line: f64) -> f64 {
        match self {
            Self::V22bis(m) => m.step(line),
            Self::V32(m) => m.step(line),
            Self::Bell103(m) => m.step(line),
            Self::Bell212(m) => m.step(line),
            Self::Bell202(m) => m.step(line),
            Self::V23(m) => m.step(line),
            Self::V26(m) => m.step(line),
            Self::V26ter(m) => m.step(line),
            Self::V34(m) => m.step(line),
            Self::V90(m) => m.step(line),
            Self::V90Server(m) => m.step(line),
            Self::V33(m) => m.step(line),
            Self::X2(m) => m.step(line),
            Self::K56(m) => m.step(line),
            Self::V91(m) => m.step(line),
        }
    }

    /// Whether the handshake is still going, has finished, or has given up.
    fn status(&self) -> Progress {
        match self {
            Self::V22bis(m) => match m.status() {
                v22bis::handshake::Status::Negotiating => Progress::Negotiating,
                v22bis::handshake::Status::Connected(r) => {
                    Progress::both_ways(r.bits_per_second())
                }
                v22bis::handshake::Status::Failed => Progress::Failed,
            },
            Self::V32(m) => match m.status() {
                v32::startup::Status::Negotiating => Progress::Negotiating,
                v32::startup::Status::Retraining => Progress::Retraining,
                v32::startup::Status::Connected(rate) => Progress::both_ways(rate),
                v32::startup::Status::Failed => Progress::Failed,
            },
            Self::Bell103(m) => match m.status() {
                bell103::Status::Negotiating => Progress::Negotiating,
                bell103::Status::Connected(rate) => Progress::both_ways(rate),
                bell103::Status::Failed => Progress::Failed,
            },
            Self::Bell212(m) => match m.status() {
                bell212::Status::Negotiating => Progress::Negotiating,
                bell212::Status::Connected(rate) => Progress::both_ways(rate),
                bell212::Status::Failed => Progress::Failed,
            },
            Self::Bell202(m) => match m.status() {
                bell202::Status::Negotiating => Progress::Negotiating,
                bell202::Status::Connected(rate) => Progress::both_ways(rate),
                bell202::Status::Failed => Progress::Failed,
            },
            // V.23 is the other modulation here whose rates differ each way:
            // 1200 or 600 forward and 75 back.
            Self::V23(m) => match m.status() {
                v23::Status::Negotiating => Progress::Negotiating,
                v23::Status::Connected { receive, transmit } => Progress::Connected { receive, transmit },
                v23::Status::Failed => Progress::Failed,
            },
            Self::V26(m) => match m.status() {
                v26::Status::Negotiating => Progress::Negotiating,
                v26::Status::Connected(rate) => Progress::both_ways(rate),
                v26::Status::Failed => Progress::Failed,
            },
            Self::V26ter(m) => match m.status() {
                v26::Status::Negotiating => Progress::Negotiating,
                v26::Status::Connected(rate) => Progress::both_ways(rate),
                v26::Status::Failed => Progress::Failed,
            },
            // Rates can differ each way, and V.34 is the one modulation here
            // where they do: each end asks for what it can receive (MP, 10.1.3),
            // so a line that is worse one way round settles two rates.
            Self::V34(m) => match m.status() {
                v34::startup::Status::Running => Progress::Negotiating,
                v34::startup::Status::Connected { receive, transmit } => {
                    Progress::Connected { receive, transmit }
                }
                // A rate renegotiation keeps the call up as a V.32bis retrain
                // does; a cleardown is the far end hanging up politely.
                v34::startup::Status::Retraining => Progress::Retraining,
                v34::startup::Status::Done
                | v34::startup::Status::ClearedDown
                | v34::startup::Status::Failed(_) => Progress::Failed,
            },
            Self::V90(m) => match m.status() {
                v90::startup::Status::Running => Progress::Negotiating,
                v90::startup::Status::Connected { receive, transmit } => Progress::Connected { receive, transmit },
                v90::startup::Status::Retraining => Progress::Retraining,
                v90::startup::Status::ClearedDown | v90::startup::Status::Failed(_) => Progress::Failed,
            },
            Self::V90Server(m) => match m.status() {
                v90::startup::Status::Running => Progress::Negotiating,
                v90::startup::Status::Connected { receive, transmit } => Progress::Connected { receive, transmit },
                v90::startup::Status::Retraining => Progress::Retraining,
                v90::startup::Status::ClearedDown | v90::startup::Status::Failed(_) => Progress::Failed,
            },
            Self::V33(m) => match m.status() {
                v33::Status::Negotiating => Progress::Negotiating,
                v33::Status::Connected(rate) => Progress::both_ways(rate),
                v33::Status::Retraining => Progress::Retraining,
                v33::Status::Failed => Progress::Failed,
            },
            Self::X2(m) => match m.status() {
                x2::analogue::LineStatus::Running => Progress::Negotiating,
                x2::analogue::LineStatus::Connected { receive, transmit } => Progress::Connected { receive, transmit },
                x2::analogue::LineStatus::Retraining => Progress::Retraining,
                x2::analogue::LineStatus::Failed(_) => Progress::Failed,
            },
            Self::K56(m) => match m.status() {
                k56::client::LineStatus::Running => Progress::Negotiating,
                k56::client::LineStatus::Connected { receive, transmit } => Progress::Connected { receive, transmit },
                k56::client::LineStatus::Retraining => Progress::Retraining,
                k56::client::LineStatus::Failed(_) => Progress::Failed,
            },
            Self::V91(m) => match m.status() {
                v91::modem::Status::Running => Progress::Negotiating,
                v91::modem::Status::Connected { receive, transmit, .. } => Progress::Connected { receive, transmit },
                v91::modem::Status::Retraining => Progress::Retraining,
                v91::modem::Status::ClearedDown | v91::modem::Status::Failed(_) => Progress::Failed,
            },
        }
    }

    /// How long the line takes there and back, where the start-up measured it.
    ///
    /// V.32 does in 5.4's counter/timer and V.34 in phase 2's ranging, both
    /// before a bit of data has crossed, and V.26 ter in its echo
    /// cancellation sequence. V.22bis and Bell 103 have nothing to
    /// measure it with.
    fn round_trip_ms(&self) -> Option<u32> {
        match self {
            Self::V32(m) => Some((m.round_trip() as f64 * 1000.0 / v32::BAUD).round() as u32),
            Self::V34(m) => m.phase2().round_trip().map(|s| (s * 1000.0).round() as u32),
            Self::V90(m) => m.round_trip().map(|s| (s * 1000.0).round() as u32),
            Self::V90Server(m) => m.modem().round_trip().map(|s| (s * 1000.0).round() as u32),
            Self::X2(m) => m.round_trip().map(|s| (s * 1000.0).round() as u32),
            Self::K56(m) => m.round_trip().map(|s| (s * 1000.0).round() as u32),
            Self::V91(_) => None,
            Self::V22bis(m) => m.round_trip().map(|s| (s * 1000.0).round() as u32),
            // A leased circuit has no round trip that anything measures.
            Self::Bell103(_) | Self::Bell212(_) | Self::Bell202(_) | Self::V33(_) => None,
            Self::V26ter(m) => m.round_trip().map(|s| (s * 1000.0).round() as u32),
            Self::V23(_) | Self::V26(_) => None,
        }
    }

    fn carrier(&self) -> bool {
        match self {
            Self::V22bis(m) => m.carrier(),
            // V.32's start-up measures the line rather than watching a
            // carrier detector, but once connected the receiver has one and it
            // is the only thing that will notice the far end hanging up.
            // Answering `true` here meant a V.32 call never ended: the near end
            // went back to command state and the far end sat in data for ever,
            // waiting for a carrier that had gone before it started waiting.
            Self::V32(m) => m.carrier(),
            Self::Bell103(m) => m.carrier(),
            Self::Bell212(m) => m.carrier(),
            Self::Bell202(m) => m.carrier(),
            Self::V23(m) => m.carrier(),
            Self::V26(m) => m.carrier(),
            Self::V26ter(m) => m.carrier(),
            Self::V34(m) => m.carrier(),
            Self::V90(m) => m.carrier(),
            Self::V90Server(m) => m.modem().carrier(),
            Self::V33(m) => m.carrier(),
            Self::X2(m) => m.carrier(),
            Self::K56(m) => m.carrier(),
            Self::V91(m) => !matches!(m.status(), v91::modem::Status::Failed(_) | v91::modem::Status::ClearedDown),
        }
    }

    fn take_bits(&mut self) -> Vec<bool> {
        match self {
            Self::V22bis(m) => m.take_bits(),
            Self::V32(m) => m.take_bits(),
            Self::Bell103(m) => m.take_bits(),
            Self::Bell212(m) => m.take_bits(),
            Self::Bell202(m) => m.take_bits(),
            Self::V23(m) => m.take_bits(),
            Self::V26(m) => m.take_bits(),
            Self::V26ter(m) => m.take_bits(),
            Self::V34(m) => m.take_bits(),
            Self::V90(m) => m.take_bits(),
            Self::V90Server(m) => m.modem_mut().take_bits(),
            Self::V33(m) => m.take_bits(),
            Self::X2(m) => m.take_bits(),
            Self::K56(m) => m.take_bits(),
            Self::V91(m) => m.modem_mut().take_bits(),
        }
    }

    fn send_bits(&mut self, bits: &[bool]) {
        match self {
            Self::V22bis(m) => m.send_bits(bits),
            Self::V32(m) => m.send_bits(bits),
            Self::Bell103(m) => m.send_bits(bits),
            Self::Bell212(m) => m.send_bits(bits),
            Self::Bell202(m) => m.send_bits(bits),
            Self::V23(m) => m.send_bits(bits),
            Self::V26(m) => m.send_bits(bits),
            Self::V26ter(m) => m.send_bits(bits),
            Self::V34(m) => m.send_bits(bits),
            Self::V90(m) => m.send_bits(bits),
            Self::V90Server(m) => m.modem_mut().send_bits(bits),
            Self::V33(m) => m.send_bits(bits),
            Self::X2(m) => m.send_bits(bits),
            Self::K56(m) => m.send_bits(bits),
            Self::V91(m) => m.modem_mut().send_bits(bits),
        }
    }

    /// Whether the pump has anything to send bits into right now.
    ///
    /// A V.34 retrain (11.5) takes data mode away while it runs phase 2
    /// again: the pump holds nothing and accepts nothing until it is back.
    /// Feeding one that cannot take them never ends, and every bit handed
    /// over is lost.
    fn accepts_bits(&self) -> bool {
        match self {
            Self::V34(m) => m.accepts_bits(),
            Self::V90(m) => m.accepts_bits(),
            Self::V90Server(m) => m.modem().accepts_bits(),
            Self::X2(m) => m.accepts_bits(),
            Self::K56(m) => m.accepts_bits(),
            Self::V91(m) => m.modem().connected(),
            Self::V22bis(_)
            | Self::V32(_)
            | Self::Bell103(_)
            | Self::Bell212(_)
            | Self::Bell202(_)
            | Self::V23(_)
            | Self::V26(_)
            | Self::V26ter(_)
            | Self::V33(_) => true,
        }
    }

    /// How much the pump wants queued before it has enough to be going on
    /// with.
    ///
    /// 64 bits is enough for every pump whose transmitter takes one bit at a
    /// time, and it is what bounds how far ahead of the line the stack above
    /// runs. The V.92 downstream does not take one at a time: one fill encodes
    /// eight data frames of six symbols, so it wants 272 bits at 45333 bit/s
    /// at once, and a queue that is only 64 deep is refilled with the idle
    /// pattern for the other 208 (see `v92::digital::Modem::fill_bits`). The
    /// stack is never told, so the bits it handed down arrive on the line in
    /// 64-bit pieces with 208 bits of ones between them -- and a V.42 ADP,
    /// which has to arrive as a run of async characters, arrives as no
    /// pattern at all. No far end can detect that, and this one did not.
    fn fill_bits(&self) -> usize {
        /// The queue depth every pump but V.92's downstream wants.
        const REFILL_BITS: usize = 64;
        match self {
            Self::V90Server(m) => m.modem().fill_bits().max(REFILL_BITS),
            // And V.92's upstream the same way: one data frame's K bits at a
            // time (6.4.1), more than 64 at the faster rates.
            Self::V90(m) => m.fill_bits().max(REFILL_BITS),
            _ => REFILL_BITS,
        }
    }

    fn pending_bits(&self) -> usize {
        match self {
            Self::V22bis(m) => m.pending_bits(),
            Self::V32(m) => m.pending_bits(),
            Self::Bell103(m) => m.pending_bits(),
            Self::Bell212(m) => m.pending_bits(),
            Self::Bell202(m) => m.pending_bits(),
            Self::V23(m) => m.pending_bits(),
            Self::V26(m) => m.pending_bits(),
            Self::V26ter(m) => m.pending_bits(),
            Self::V34(m) => m.pending_bits(),
            Self::V90(m) => m.pending_bits(),
            Self::V90Server(m) => m.modem().pending_bits(),
            Self::V33(m) => m.pending_bits(),
            Self::X2(m) => m.pending_bits(),
            Self::K56(m) => m.pending_bits(),
            Self::V91(m) => m.modem().pending_bits(),
        }
    }

    /// The point the receiver last decided on, where the modulation has one.
    ///
    /// Frequency shift keying does not: what it decides is which of two tones
    /// arrived, and a scope for that is an eye rather than a constellation.
    fn constellation_point(&self) -> Option<(f64, f64)> {
        match self {
            Self::V22bis(m) => Some(m.constellation_point()),
            Self::V32(m) => Some(m.constellation_point()),
            Self::V34(m) => m.constellation_point(),
            // Downstream has no plane to plot, and until V.90 is settled the
            // upstream's training is V.34's own.
            // Downstream is PCM: each sample against the next.
            Self::V90(m) if m.is_v90() => m.pair(),
            Self::V90(m) => m.v34().constellation_point(),
            // Upstream is V.34's, and that is what this end reads.
            Self::V90Server(m) => m.modem().constellation_point(),
            // Downstream is PCM, as V.90's: each sample against the next.
            Self::X2(m) => match m.x2() {
                Some(x) => x.pair(),
                None => m.v34().and_then(|v| v.constellation_point()),
            },
            Self::K56(m) => match m.k56() {
                Some(k) => k.pair(),
                None => m.v34().and_then(|v| v.constellation_point()),
            },
            Self::V91(_) => None,
            Self::Bell212(m) => m.constellation_point(),
            Self::V33(m) => Some(m.constellation_point()),
            Self::V26(m) => Some(m.constellation_point()),
            Self::V26ter(m) => Some(m.constellation_point()),
            Self::Bell103(_) | Self::Bell202(_) | Self::V23(_) => None,
        }
    }

    /// Discriminator output for the modulations whose scope is that eye, where
    /// `+1` is a mark and `-1` a space.
    fn discriminator(&self) -> Option<f64> {
        match self {
            Self::Bell103(m) => Some(m.level()),
            Self::Bell212(m) => m.level(),
            Self::Bell202(m) => Some(m.level()),
            Self::V23(m) => Some(m.level()),
            _ => None,
        }
    }

    /// Characters the line lost, where the pump is the one that frames them.
    fn line_framing_errors(&self) -> Option<u64> {
        match self {
            Self::Bell103(m) => Some(m.framing_errors()),
            Self::Bell212(m) => m.framing_errors(),
            Self::Bell202(m) => Some(m.framing_errors()),
            Self::V23(m) => Some(m.framing_errors()),
            // The synchronous pumps hand up a bit stream and have no idea
            // where a character begins, so the framing is done above them and
            // the count belongs there.
            _ => None,
        }
    }

    /// The discriminator reading at the centre of each recovered bit.
    fn take_symbol(&mut self) -> Option<f64> {
        match self {
            Self::Bell103(m) => m.take_symbol(),
            Self::Bell212(m) => m.take_symbol(),
            Self::Bell202(m) => m.take_symbol(),
            Self::V23(m) => m.take_symbol(),
            _ => None,
        }
    }

    /// Mean distance from the decisions being made, which is how well the
    /// receiver is doing.
    fn residual_error(&self) -> Option<f64> {
        match self {
            Self::V22bis(m) => Some(m.residual_error()),
            Self::Bell212(m) => m.residual_error(),
            Self::V32(m) => Some(m.residual_error()),
            Self::V33(m) => Some(m.residual_error()),
            // V.34 keeps its error as a power in decibels; as a distance it
            // is the root of that.
            Self::V34(m) => m.snr_db().map(|db| 10f64.powf(-db / 20.0)),
            Self::V26(m) => Some(m.residual_error()),
            Self::V26ter(m) => Some(m.residual_error()),
            Self::Bell103(_) | Self::Bell202(_) | Self::V23(_) | Self::V90(_) | Self::V90Server(_) | Self::X2(_) | Self::K56(_) | Self::V91(_) => None,
        }
    }

    /// How far the receiver is missing by, as a fraction of the distance
    /// between neighbouring points.
    ///
    /// The residual error on its own is not comparable between rates: the same
    /// number is a comfortable lock at 4800 and a receiver reading noise at
    /// 14 400, where the points are a sixth as far apart. Divided by the gap it
    /// means one thing everywhere -- half is the decision boundary, and V.32bis
    /// 7 begins a retrain well before that.
    ///
    /// Only V.32, which is the only pump here that knows its own spacing.
    fn reception(&self) -> Option<f64> {
        match self {
            Self::V32(m) => Some(m.residual_error() / m.point_spacing()),
            Self::V33(m) => Some(m.residual_error() / m.point_spacing()),
            Self::V22bis(_)
            | Self::Bell103(_)
            | Self::Bell212(_)
            | Self::Bell202(_)
            | Self::V23(_)
            | Self::V26(_)
            | Self::V26ter(_)
            | Self::V34(_)
            | Self::V90(_)
            | Self::V90Server(_)
            | Self::X2(_)
            | Self::K56(_)
            | Self::V91(_) => None,
        }
    }

    /// How many states the modulation has, for a scope to size itself by.
    fn states(&self) -> usize {
        match self {
            Self::V22bis(m) => match m.status() {
                v22bis::handshake::Status::Connected(v22bis::Rate::Bps2400) => 16,
                _ => 4,
            },
            // Four during the whole start-up and at 4800. Above that it
            // depends on the rate and, at 9600, on which of the two
            // modulations the rate exchange settled on.
            Self::V32(m) => match m.status() {
                v32::startup::Status::Connected(rate) => {
                    v32::constellation_size(rate, m.coding())
                }
                _ => 4,
            },
            Self::Bell103(_) | Self::Bell202(_) | Self::V23(_) => 2,
            Self::V26(_) | Self::V26ter(_) => 4,
            Self::Bell212(m) if m.is_bell103() => 2,
            Self::Bell212(_) => 4,
            // Phase 3's TRN and J are four points, phase 4 is sixteen, and
            // data mode is however many hundred its rate and shaping make.
            Self::V34(m) => m.constellation_size().unwrap_or(2),
            Self::V90(m) if m.is_v90() => m.points(),
            Self::V90(m) => m.v34().constellation_size().unwrap_or(2),
            Self::V90Server(m) => m.modem().constellation_size().unwrap_or(2),
            Self::V33(m) => m.constellation_size(),
            Self::X2(m) => match m.x2() {
                Some(x) => x.points(),
                None => m.v34().and_then(|v| v.constellation_size()).unwrap_or(2),
            },
            Self::K56(m) => match m.k56() {
                Some(k) => k.points(),
                None => m.v34().and_then(|v| v.constellation_size()).unwrap_or(2),
            },
            Self::V91(_) => 2,
        }
    }

    /// Short name for the signal shape, as a faceplate would print it.
    fn shape(&self) -> &'static str {
        match self {
            Self::V22bis(_) | Self::V32(_) | Self::V33(_) => match self.states() {
                // A trellis code carries one bit fewer than its alphabet
                // suggests; the extra one is the encoder's, so the name says
                // coded rather than a larger alphabet.
                512 => "512TCM",
                256 => "256TCM",
                128 => "128TCM",
                64 => "64TCM",
                32 => "32TCM",
                16 => match self {
                    // Sixteen points is either V.32 2.4.1.1's uncoded 9600 or
                    // V.32bis 2.3.4's coded 7200, and they are not the same
                    // signal at all.
                    Self::V32(m) if m.coding() == v32::Coding::Trellis => "16TCM",
                    _ => "16QAM",
                },
                _ => "4PSK",
            },
            Self::Bell103(_) | Self::Bell202(_) | Self::V23(_) => "2FSK",
            Self::V26(_) | Self::V26ter(_) => "DPSK",
            Self::Bell212(m) if m.is_bell103() => "2FSK",
            Self::Bell212(_) => "4PSK",
            Self::V34(m) => match m.constellation_size() {
                Some(4) => "4PSK",
                Some(16) => "16QAM",
                Some(_) => "QAM",
                None => "DPSK",
            },
            Self::V90(m) if m.is_v90() => "PCM",
            Self::V90(m) => match m.v34().constellation_size() {
                Some(4) => "4PSK",
                Some(16) => "16QAM",
                Some(_) => "QAM",
                None => "DPSK",
            },
            // V.92's upstream is PCM too, and is drawn the same way.
            Self::V90Server(m) if m.modem().is_v92() => "PCM",
            Self::X2(m) if m.is_x2() => "PCM",
            Self::K56(m) if m.is_k56() => "PCM",
            Self::K56(m) => match m.v34().and_then(|v| v.constellation_size()) {
                Some(4) => "4PSK",
                Some(16) => "16QAM",
                Some(_) => "QAM",
                None => "DPSK",
            },
            Self::X2(m) => match m.v34().and_then(|v| v.constellation_size()) {
                Some(4) => "4PSK",
                Some(16) => "16QAM",
                Some(_) => "QAM",
                None => "DPSK",
            },
            Self::V91(_) => "PCM",
            Self::V90Server(m) => match m.modem().constellation_size() {
                Some(4) => "4PSK",
                Some(16) => "16QAM",
                Some(_) => "QAM",
                None => "DPSK",
            },
        }
    }

    /// The name of the modulation itself.
    fn standard(&self) -> &'static str {
        match self {
            Self::V22bis(_) => "V.22bis",
            // The two names are one modulation with two ceilings, so which of
            // them a connected call is depends on where it ended up rather
            // than on what was asked for.
            Self::V32(m) => match m.status() {
                v32::startup::Status::Connected(rate) if rate > 14_400 => "V.32terbo",
                v32::startup::Status::Connected(rate) if rate > 9600 => "V.32bis",
                _ => "V.32",
            },
            Self::Bell103(m) => m.standard(),
            Self::Bell212(m) => m.standard(),
            Self::Bell202(_) => "Bell 202",
            Self::V23(_) => "V.23",
            Self::V26(m) => m.plan().name(),
            Self::V26ter(_) => "V.26 ter",
            Self::V34(_) => "V.34",
            // V.92 once PCM is going up as well as down (9.5, 9.6); V.90
            // until phase 2 says the far end is not a server.
            Self::V90(m) if m.is_v92() => "V.92",
            Self::V90(m) if m.is_v90() || m.v34().training().is_none() => "V.90",
            Self::V90(_) => "V.34",
            Self::V90Server(m) if m.modem().is_x2() => "x2",
            Self::V90Server(m) if m.modem().is_k56() => "K56flex",
            Self::V90Server(m) if m.modem().offers_k56() && m.modem().v34().training().is_none() => "K56flex",
            Self::V90Server(m) if m.modem().offers_k56() => "V.34",
            Self::V90Server(m) if m.modem().offers_x2() => "V.34",
            Self::V90Server(m) if m.modem().is_v92() => "V.92",
            Self::V90Server(m) if m.modem().is_v90() || m.modem().v34().training().is_none() => "V.90",
            Self::V90Server(_) => "V.34",
            Self::V33(_) => "V.33",
            Self::X2(m) if m.is_x2() || m.v34().is_some_and(|v| v.training().is_none()) => "x2",
            Self::X2(_) => "V.34",
            Self::K56(m) if m.is_k56() || m.v34().is_some_and(|v| v.training().is_none()) => "K56flex",
            Self::K56(_) => "V.34",
            Self::V91(_) => "V.91",
        }
    }

    /// Which step of the handshake the line is on, for anything that wants to
    /// show progress or work out where one stalled.
    fn phase(&self) -> &'static str {
        match self {
            Self::V22bis(m) => m.phase(),
            Self::V32(m) => m.phase(),
            Self::Bell103(m) => m.line_phase(),
            Self::Bell212(m) => m.phase(),
            Self::Bell202(m) => m.phase(),
            Self::V23(m) => m.phase(),
            Self::V26(m) => m.phase(),
            Self::V26ter(m) => m.phase(),
            Self::V34(m) => m.phase(),
            Self::V90(m) => m.phase(),
            Self::V90Server(m) => m.phase(),
            Self::V33(m) => m.phase(),
            Self::X2(m) => m.phase(),
            Self::K56(m) => m.phase(),
            Self::V91(m) => m.phase(),
        }
    }

    /// Ask the far end to hold the call (V.92 9.10.2.1). Only a V.92 call in
    /// data mode can be; false for anything else.
    fn request_hold(&mut self, request: hold::Request) -> bool {
        match self {
            Self::V90(m) => m.request_hold(request),
            Self::V90Server(m) => m.modem_mut().request_hold(request),
            _ => false,
        }
    }

    /// Bring back a call this end put on hold. False if it is not away.
    fn resume_hold(&mut self) -> bool {
        match self {
            Self::V90(m) => m.resume_hold(),
            Self::V90Server(m) => m.modem_mut().resume_hold(),
            _ => false,
        }
    }

    fn set_hold_policy(&mut self, policy: hold::Policy) {
        match self {
            Self::V90(m) => m.set_hold_policy(policy),
            Self::V90Server(m) => m.modem_mut().set_hold_policy(policy),
            _ => {}
        }
    }

    fn hold_status(&self) -> Option<hold::Status> {
        match self {
            Self::V90(m) => m.hold_status(),
            Self::V90Server(m) => m.modem().hold_status(),
            _ => None,
        }
    }

    fn take_hold_events(&mut self) -> Vec<hold::Event> {
        match self {
            Self::V90(m) => m.take_hold_events(),
            Self::V90Server(m) => m.modem_mut().take_hold_events(),
            _ => Vec::new(),
        }
    }

    /// Whether the line format is start-stop characters, found by the pump
    /// itself: Bell 103, Bell 202, and a 212A that fell back to 103. Error
    /// control needs a synchronous bit pipe and these are not one (see where
    /// this is asked in `advance_handshake`).
    fn framed(&self) -> bool {
        match self {
            Self::Bell103(_) | Self::Bell202(_) | Self::V23(_) => true,
            Self::Bell212(m) => m.is_bell103(),
            _ => false,
        }
    }

    /// Whether the two ends take turns on the line: Bell 202, V.23's
    /// switched carrier and V.26 bis. V.42 over a line that has to be turned
    /// round for every frame and every acknowledgement is not something
    /// these modems were asked to carry, so a turn-taking call has no error
    /// control, as a framed one has none.
    fn half_duplex(&self) -> bool {
        match self {
            Self::Bell202(_) => true,
            Self::V23(m) => matches!(m.plan(), v23::Plan::HalfDuplex { .. }),
            Self::V26(m) => matches!(m.plan(), v26::Plan::Bis { .. }),
            _ => false,
        }
    }

    /// Whether this call carries no V.42: framed on the line, or half duplex.
    fn without_error_control(&self) -> bool {
        self.framed() || self.half_duplex()
    }

    /// The V.34 start-up this pump is running, or the one inside V.90's.
    fn v34(&self) -> Option<&v34::startup::Modem> {
        match self {
            Self::V34(m) => Some(m),
            Self::V90(m) => Some(m.v34()),
            Self::V90Server(m) => Some(m.modem().v34()),
            Self::X2(m) => m.v34(),
            Self::K56(m) => m.v34(),
            _ => None,
        }
    }
}

/// What a pump's start-up has learned about the far end and settled with it,
/// as rows for the distant panel: V.34's phase 2 report, and beside it what
/// only a PCM call carries -- the INFO0d or INFO0a that says which half of
/// V.90 or V.92 the far end is, the INFO1d and INFO1a that set phase 3 up,
/// and V.90's or V.92's Jd and CP. Empty before phase 2 has heard anything.
fn handshake_rows(pump: &Pump) -> Vec<(&'static str, String)> {
    let Some(startup) = pump.v34() else { return Vec::new() };
    let p2 = startup.phase2();
    if p2.far_capabilities().is_none() && p2.far_info0d().is_none() {
        return Vec::new();
    }
    let mut rows = V34Report::of(startup).rows();
    let law = |a: bool| if a { "A-law" } else { "mu-law" };
    if let Some(d) = p2.far_info0d() {
        let flags = d.pcm_flags();
        rows.push((
            "INFO0d",
            format!(
                "{} digital modem, {}, phase 2 at -{} dBm0, at most -{:.1} dBm0{}{}{}",
                if flags.v92 { "V.92" } else { "V.90" },
                law(d.a_law),
                6 + u32::from(d.nominal_power),
                0.5 * (f64::from(d.max_power) + 1.0),
                if d.power_at_codec { " at the codec" } else { "" },
                if d.upstream_3429 { ", 3429 upstream" } else { "" },
                if flags.short_phase2 { ", asks for short phase 2" } else { "" },
            ),
        ));
    } else if p2.pcm().is_some() {
        // This end is the digital modem: the far end's INFO0a says whether
        // it is a V.92 analogue modem.
        let flags = p2.far_pcm_flags();
        rows.push((
            "INFO0a",
            format!(
                "{} analogue modem{}",
                if flags.v92 { "V.92" } else { "V.90" },
                if flags.short_phase2 { ", asks for short phase 2" } else { "" }
            ),
        ));
    }
    if p2.pcm().is_some() {
        if p2.was_short() {
            rows.push(("phase 2", "short (V.92 9.4): no probing, no INFO1".to_owned()));
        }
        if let Some(c) = p2.info1c() {
            rows.push((
                "INFO1d",
                format!(
                    "power down {} dB, {} more tolerable, MD {} ms{}",
                    c.min_power_reduction,
                    c.additional_power_reduction,
                    u32::from(c.md_length) * 35,
                    c.frequency_offset.map_or(String::new(), |hz| format!(", {hz:+.2} Hz offset"))
                ),
            ));
        }
        if let Some(a) = p2.info1a_pcm() {
            rows.push((
                "INFO1a",
                format!(
                    "V.90: U_INFO {}, upstream {} symbols/s, MD {} ms",
                    a.uinfo,
                    a.upstream.nominal(),
                    u32::from(a.md_length) * 35
                ),
            ));
        }
        if let Some(a) = p2.info1a_pcm_up() {
            rows.push((
                "INFO1a",
                format!(
                    "PCM upstream: U_INFO {}, {} filter sections, L_tot {}, L_max {}, MD {:.0} ms",
                    a.uinfo,
                    a.sections + 1,
                    192 + 64 * u32::from(a.ltot_code),
                    128 + 64 * u32::from(a.lmax_code),
                    f64::from(a.md_length) * 34.5
                ),
            ));
        }
        if let Some(why) = p2.refused_info1a() {
            rows.push(("INFO1a refused", why.to_owned()));
        }
    }
    // Phase 3's Jd: the downstream rates the digital modem will send.
    let jd = match pump {
        Pump::V90(m) => m.v92().and_then(|v| v.far_jd().copied()).or_else(|| m.v90().and_then(|v| v.far_jd())),
        _ => None,
    };
    if let Some(jd) = jd {
        let top = (1..=v90::sequences::DOWNSTREAM_RATES as u8).rev().find(|&drn| jd.enables(drn));
        rows.push((
            "Jd",
            format!(
                "downstream up to {}, lookahead {}{}",
                top.and_then(v90::sequences::data_rate).map_or("no rate".to_owned(), |r| format!("{r} bit/s")),
                jd.lookahead,
                if jd.sixteen_in_training { ", 16-point training" } else { "" }
            ),
        ));
    }
    if let Pump::V90(m) = pump {
        rows.push((
            "PCM",
            if m.is_v92() { "V.92, PCM upstream" } else if m.is_v90() { "V.90, V.34 upstream" } else { "not settled yet" }
                .to_owned(),
        ));
    }
    rows
}

/// What a V.34 start-up found, kept after the call it ended.
///
/// The start-up is all of V.34 there is so far, so this is the whole of what a
/// V.34 call can tell anybody: what the far end said it could do, how long the
/// line takes there and back, what the probing measured, what the two ends
/// settled on, how well each trained, and the data mode each asked for.
#[derive(Debug, Clone)]
pub struct V34Report {
    pub role: v34::phase2::Role,
    /// None if phase 2 got to the end of itself, and why not if it did not.
    pub failed: Option<&'static str>,
    pub far: Option<v34::info::Info0>,
    pub round_trip: Option<f64>,
    pub reading: Option<v34::probe::Reading>,
    pub info1c: Option<v34::info::Info1c>,
    pub info1a: Option<v34::info::Info1a>,
    /// Phases 3 and 4, if phase 2 got as far as starting them.
    pub training: Option<V34Training>,
}

/// What phases 3 and 4 came to.
#[derive(Debug, Clone)]
pub struct V34Training {
    /// Whether they got to the end, and if not where they stopped and why.
    pub done: bool,
    /// Data mode's rates in bit/s, this end's transmitter's and receiver's,
    /// once B1 has arrived.
    pub connected: Option<(u32, u32)>,
    pub stopped: Option<(&'static str, &'static str)>,
    /// The constellation each end's J asked the other to use in phase 4.
    pub far_asked: Option<v34::signals::Size>,
    pub asked: v34::signals::Size,
    /// Signal to noise this end's receiver trained to in each phase.
    pub phase3_snr: Option<f64>,
    pub phase4_snr: Option<f64>,
    /// The far end's clock against this one, in parts per million.
    pub drift_ppm: f64,
    /// Slips in the far end's signal followed: jumps a VoIP jitter buffer
    /// makes when it plays audio it made up, or drops some.
    pub slips: u32,
    pub our_mp: Option<v34::mp::Mp>,
    pub far_mp: Option<v34::mp::Mp>,
    /// This end's transmit and receive rates, as multiples of 2400.
    pub rates: Option<(u8, u8)>,
    /// Rate renegotiations and cleardowns from data mode, either end's, and
    /// whether the last was a cleardown that ended the call.
    pub renegotiations: u32,
    /// What this end's transmitter is down by now, in dB: what the far end's
    /// INFO1 asked for, or what a link report has since led to.
    pub reduction: u8,
    /// Full retrains from data mode, all the way back through phase 2 (11.5).
    pub retrains: u32,
    pub cleared_down: bool,
    /// Times data mode's frames were found again from the data: after a slip,
    /// or an E the line lost.
    pub found_again: u32,
}

impl V34Report {
    fn of(startup: &v34::startup::Modem) -> Self {
        let m = startup.phase2();
        Self {
            role: m.role(),
            failed: match m.status() {
                v34::phase2::Status::Failed(why) => Some(why),
                _ => None,
            },
            far: m.far_capabilities(),
            round_trip: m.round_trip(),
            reading: m.reading().cloned(),
            info1c: m.info1c(),
            info1a: m.info1a(),
            training: startup.training().map(|t| V34Training {
                // Data mode reached is the start-up done, whatever happened in
                // data mode afterwards.
                done: t.renegotiations() > 0
                    || matches!(
                        t.status(),
                        v34::training::Status::Done
                            | v34::training::Status::Connected { .. }
                            | v34::training::Status::ClearedDown
                    ),
                connected: match t.status() {
                    v34::training::Status::Connected { transmit, receive } => Some((transmit, receive)),
                    _ => None,
                },
                stopped: match t.status() {
                    v34::training::Status::Failed(why) => Some((t.phase(), why)),
                    _ => None,
                },
                far_asked: t.far_asked(),
                asked: t.asked(),
                phase3_snr: t.phase3_snr(),
                phase4_snr: t.phase4_snr(),
                drift_ppm: t.drift_ppm(),
                slips: t.slips(),
                our_mp: t.our_mp(),
                far_mp: t.far_mp(),
                rates: t.rates(),
                renegotiations: t.renegotiations(),
                reduction: t.transmit_reduction(),
                retrains: startup.retrains(),
                cleared_down: t.status() == v34::training::Status::ClearedDown,
                found_again: t.found_again(),
            }),
        }
    }

    /// An MP sequence, as the panel says it.
    fn mp(mp: &v34::mp::Mp) -> String {
        let enabled = (1..=14).filter(|r| mp.rates >> (r - 1) & 1 == 1).count();
        format!(
            "up to {} call to answer and {} answer to call, {}-state trellis{}{}, {} rates{}, {}{}",
            u32::from(mp.call_to_answer) * 2400,
            u32::from(mp.answer_to_call) * 2400,
            match mp.trellis {
                v34::mp::Trellis::States16 => 16,
                v34::mp::Trellis::States32 => 32,
                v34::mp::Trellis::States64 => 64,
            },
            if mp.non_linear { ", non-linear" } else { "" },
            if mp.expanded_shaping { ", expanded shaping" } else { "" },
            enabled,
            if mp.asymmetric { " either way" } else { ", the same both ways" },
            match mp.precoding {
                None => "no precoding (Type 0)".to_owned(),
                Some(h) if h.iter().all(|&c| c == (0, 0)) => "precoding coefficients of zero".to_owned(),
                // 14 bits after the point (Table 21).
                Some(h) => format!(
                    "precoding coefficients {}",
                    h.map(|(re, im)| format!("{:+.2}{:+.2}j", f64::from(re) / 16384.0, f64::from(im) / 16384.0)).join(" ")
                ),
            },
            if mp.auxiliary { ", auxiliary channel" } else { "" }
        )
    }

    /// One direction's settlement, as the panel says it: with the power
    /// reduction its receiver asked its transmitter for in INFO1, and how
    /// much more that receiver said it could take (Tables 15 and 16).
    fn direction(rate: v34::info::SymbolRate, probed: v34::info::Probed, power: (u8, u8)) -> String {
        if probed.max_rate == 0 {
            return format!("{} symbols/s, unusable", rate.nominal());
        }
        format!(
            "{} symbols/s, {} bit/s, {} carrier, pre-emphasis {}, power down {} dB asked, {} more tolerated",
            rate.nominal(),
            u32::from(probed.max_rate) * 2400,
            if probed.high_carrier { "high" } else { "low" },
            probed.pre_emphasis,
            power.0,
            power.1
        )
    }

    /// The rest of an INFO1, as the panel says it: the MD its sender will
    /// send in phase 3, in steps of 35 ms, and how far off 1050 Hz it heard
    /// the other end's probing tone.
    fn info1_rest(md_length: u8, offset: Option<f64>) -> String {
        format!(
            "{}, heard the 1050 Hz tone {}",
            match md_length {
                0 => "no MD".to_owned(),
                n => format!("MD of {} ms", u32::from(n) * 35),
            },
            offset.map_or("with an offset it could not measure".to_owned(), |hz| format!("{hz:+.2} Hz off"))
        )
    }

    fn rows(&self) -> Vec<(&'static str, String)> {
        let mut rows = vec![(
            "V.34 phase 2",
            match self.failed {
                None => "done".to_owned(),
                Some(why) => format!("stopped: {why}"),
            },
        )];
        if let Some(far) = self.far {
            let mut rates = vec!["2400", "3000", "3200"];
            if far.rate_2743 {
                rates.insert(1, "2743");
            }
            if far.rate_2800 {
                rates.insert(rates.len() - 2, "2800");
            }
            if far.rate_3429 {
                rates.push("3429");
            }
            rows.push((
                "V.34 far end",
                format!(
                    "{} symbols/s{}{}",
                    rates.join(" "),
                    if far.constellation_1664 { ", 1664 points" } else { "" },
                    if far.transmit_3429 { "" } else { ", 3429 not allowed" }
                ),
            ));
            // The rest of INFO0 (Table 14).
            let carriers = |low: bool, high: bool| match (low, high) {
                (true, true) => "low and high",
                (true, false) => "low",
                (false, true) => "high",
                (false, false) => "none",
            };
            rows.push((
                "V.34 far INFO0",
                format!(
                    "{}, carriers at 3000 {} and at 3200 {}, {}, {} clock{}",
                    if far.can_reduce_power { "can reduce its power" } else { "cannot reduce its power" },
                    carriers(far.low_carrier_3000, far.high_carrier_3000),
                    carriers(far.low_carrier_3200, far.high_carrier_3200),
                    match far.asymmetry {
                        0 => "the same symbol rate in the two directions".to_owned(),
                        1 => "symbol rates up to 1 step apart in the two directions".to_owned(),
                        n => format!("symbol rates up to {n} steps apart in the two directions"),
                    },
                    match far.clock & 3 {
                        0 => "internal",
                        1 => "receive-timed",
                        2 => "external",
                        _ => "reserved",
                    },
                    if far.cme { ", a CME modem" } else { "" }
                ),
            ));
        }
        if let Some(rtd) = self.round_trip {
            rows.push(("round trip", format!("{:.0} ms", rtd * 1000.0)));
        }
        if let Some(reading) = self.reading.as_ref() {
            let mut snr: Vec<f64> = reading.tones.iter().map(|t| t.snr_db).collect();
            snr.sort_by(f64::total_cmp);
            let gain = |f: f64| reading.tones.iter().find(|t| t.frequency == f).map_or(0.0, |t| t.gain_db);
            rows.push((
                "probed line",
                format!(
                    "SNR {:.0} dB median ({:.0} to {:.0}), {:+.1} dB at 1050 Hz and {:+.1} at 3300{}",
                    snr[snr.len() / 2],
                    snr[0],
                    snr[snr.len() - 1],
                    gain(1050.0),
                    gain(3300.0),
                    reading
                        .frequency_offset
                        .map_or(String::new(), |hz| format!(", {hz:+.2} Hz offset"))
                ),
            ));
        }
        if let (Some(info1c), Some(info1a)) = (self.info1c, self.info1a) {
            // Each end's INFO1 asks the other end's transmitter: INFO1c
            // the answer modem's, INFO1a the call modem's.
            let answer_to_call = Self::direction(
                info1a.answer_to_call,
                info1c.probed[info1a.answer_to_call.index() as usize],
                (info1c.min_power_reduction, info1c.additional_power_reduction),
            );
            let call_to_answer = Self::direction(
                info1a.call_to_answer,
                info1a.probed,
                (info1a.min_power_reduction, info1a.additional_power_reduction),
            );
            let (towards_us, towards_them) = match self.role {
                v34::phase2::Role::Call => (answer_to_call, call_to_answer),
                v34::phase2::Role::Answer => (call_to_answer, answer_to_call),
            };
            rows.push(("V.34 to this end", towards_us));
            rows.push(("V.34 from this end", towards_them));
            let (far_info1, our_info1) = match self.role {
                v34::phase2::Role::Call => (
                    Self::info1_rest(info1a.md_length, info1a.frequency_offset),
                    Self::info1_rest(info1c.md_length, info1c.frequency_offset),
                ),
                v34::phase2::Role::Answer => (
                    Self::info1_rest(info1c.md_length, info1c.frequency_offset),
                    Self::info1_rest(info1a.md_length, info1a.frequency_offset),
                ),
            };
            rows.push(("V.34 far INFO1", far_info1));
            rows.push(("V.34 our INFO1", our_info1));
        }
        if let Some(t) = self.training.as_ref() {
            let points = |size: v34::signals::Size| match size {
                v34::signals::Size::Four => "4",
                v34::signals::Size::Sixteen => "16",
            };
            let db = |snr: Option<f64>| snr.map_or("not reached".to_owned(), |x| format!("{x:.0} dB"));
            rows.push((
                "V.34 phases 3 and 4",
                match (t.done, t.stopped) {
                    (true, _) if t.connected.is_some() => "done, and in data mode".to_owned(),
                    (true, _) if t.cleared_down => "done; data mode ended in a cleardown".to_owned(),
                    (true, Some((stage, why))) if t.renegotiations > 0 => {
                        format!("done; data mode then stopped at {stage}: {why}")
                    }
                    (true, _) if t.renegotiations > 0 => "done; data mode is renegotiating".to_owned(),
                    (true, _) => "done, but the two MPs left no rate to run data at".to_owned(),
                    (_, Some((stage, why))) => format!("stopped at {stage}: {why}"),
                    _ => "still going".to_owned(),
                },
            ));
            if t.renegotiations > 0 {
                rows.push((
                    "V.34 renegotiated",
                    format!("{} time{}", t.renegotiations, if t.renegotiations == 1 { "" } else { "s" }),
                ));
            }
            if t.retrains > 0 {
                rows.push((
                    "V.34 retrained",
                    format!(
                        "{} time{}, back through phase 2",
                        t.retrains,
                        if t.retrains == 1 { "" } else { "s" }
                    ),
                ));
            }
            if t.found_again > 0 {
                rows.push((
                    "V.34 frames found",
                    format!(
                        "again {} time{}, after slips or a lost E",
                        t.found_again,
                        if t.found_again == 1 { "" } else { "s" }
                    ),
                ));
            }
            rows.push((
                "V.34 trained",
                format!(
                    "phase 3 {}, phase 4 {}, far clock {:+.0} ppm, {} slip{} followed",
                    db(t.phase3_snr),
                    db(t.phase4_snr),
                    t.drift_ppm,
                    t.slips,
                    if t.slips == 1 { "" } else { "s" }
                ),
            ));
            rows.push((
                "V.34 J",
                format!(
                    "far end asked for {}, this end for {} points",
                    t.far_asked.map_or("nothing yet".to_owned(), |s| format!("{} points", points(s))),
                    points(t.asked)
                ),
            ));
            if let Some(mp) = t.far_mp.as_ref() {
                rows.push(("V.34 far MP", Self::mp(mp)));
            }
            if let Some(mp) = t.our_mp.as_ref() {
                rows.push(("V.34 our MP", Self::mp(mp)));
            }
            if let (Some(ours), Some(far)) = (t.our_mp.as_ref(), t.far_mp.as_ref()) {
                rows.push((
                    "V.34 auxiliary",
                    match (ours.auxiliary, far.auxiliary) {
                        (true, true) => "on: both MPs enable it".to_owned(),
                        (true, false) => "off: only this end's MP enables it".to_owned(),
                        (false, true) => "off: only the far end's MP enables it".to_owned(),
                        (false, false) => "off: neither MP enables it".to_owned(),
                    },
                ));
            }
            rows.push(("V.34 power", format!("this end sends {} dB under its nominal level", t.reduction)));
            if let Some((transmit, receive)) = t.rates {
                rows.push((
                    "V.34 rates",
                    format!(
                        "{} bit/s to this end, {} from it",
                        u32::from(receive) * 2400,
                        u32::from(transmit) * 2400
                    ),
                ));
            }
        }
        rows
    }
}

/// How far a handshake has got, in terms neither modulation owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Negotiating,
    /// A call that was up and is going through its start-up again, which only
    /// V.32bis 7 defines.
    Retraining,
    /// Up, at these rates: what arrives here and what goes from here.
    Connected { receive: u32, transmit: u32 },
    Failed,
}

impl Progress {
    /// Connected at one rate in both directions, which is every modulation
    /// but V.34.
    fn both_ways(rate: u32) -> Self {
        Self::Connected { receive: rate, transmit: rate }
    }
}

/// How long after dialling a character is taken as an instruction to stop.
///
/// V.250 5.6.1: "characters transmitted during the first 125 milliseconds
/// after transmission of the termination character shall be ignored (to allow
/// for the DTE to append additional control characters such as line feed after
/// the command line termination character)".
const ABORT_GUARD_MS: u32 = 125;

/// What a choice from the V.90 rate menu did (see [`Modem::choose_rate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateChosen {
    /// Data mode was up: a rate renegotiation to it has begun.
    Renegotiating,
    /// Data mode was up, but a renegotiation could not begin: one is under
    /// way, the rate is the one in use, or the digital modem does not offer it.
    NotNow,
    /// Start-ups from now on ask for this rate, or choose their own.
    Pinned(Option<u8>),
    /// The same, and a V.92 call that was up has gone back through its
    /// start-up to take it.
    Retraining(Option<u8>),
}

/// What error control's window lets a call carry one way, and what the
/// modem under it delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ceiling {
    /// The most the window allows, in octets a second.
    pub octets_per_second: u32,
    /// What the modem delivers to this end, in octets a second.
    pub line: u32,
    /// V.42's N401 and k as agreed: octets to a frame, and frames that may
    /// be unacknowledged.
    pub frame: usize,
    pub window: u8,
    pub round_trip_ms: u32,
}

impl Ceiling {
    /// The share of the line the window lets through, in percent.
    pub fn percent(&self) -> u32 {
        (u64::from(self.octets_per_second) * 100 / u64::from(self.line.max(1))) as u32
    }

    /// In words, the share first: it is the part worth a colour.
    pub fn words(&self) -> String {
        format!(
            "{} % of the line: {} octets/s, {} frames of {} octets a {} ms round trip",
            self.percent(),
            self.octets_per_second,
            self.window,
            self.frame,
            self.round_trip_ms
        )
    }
}

/// One modem.
#[derive(Debug)]
pub struct Modem {
    at: Interpreter,
    escape: EscapeDetector,
    state: State,
    fs: f64,
    /// The line side, once off hook.
    pump: Option<Pump>,
    /// The rate the handshake settled on, arriving.
    rate: u32,
    /// And going. The same as `rate` except on V.34, whose two directions
    /// are settled separately.
    transmit_rate: u32,
    /// Whether the line is going through its start-up again (V.32bis 7).
    retraining: bool,
    /// Samples since the pump last had a carrier, for S10's hold time.
    carrier_gone: u64,
    /// Error control over it, once connected.
    ec: Option<Stack>,
    /// Whether error control is wanted at all. Without it the connection is
    /// still perfectly usable and simply has no protection.
    want_error_control: bool,
    role: Role,
    /// Bytes waiting to go down the line, held while the link comes up.
    outbound: Vec<u8>,
    /// Start-stop framing for a connection without error control, where
    /// nothing else says where one character ends and the next begins.
    async_bits: AsyncBits,
    /// A break asked for on a call without error control, in milliseconds,
    /// that the transmitter has not yet put on the line.
    break_ms: Option<u32>,
    /// Milliseconds since the last tick, accumulated from samples.
    elapsed_samples: f64,
    /// Milliseconds since the call was placed, for the guard in V.250 5.6.1.
    since_dial_ms: u32,
    /// What the last D command asked for, and whether the last A command has
    /// been acted on, for a line that has to do something about it.
    ///
    /// A telephone line does not: the modem goes off hook, plays the digits
    /// and starts its start-up, and the switch does the rest. A line made of
    /// packets has to place a call before there is a line at all, so the
    /// dialled string has to reach it. Left here for that line to take, and
    /// dropped on the floor by every line that has no use for it -- which is
    /// every other one.
    dial_request: Option<String>,
    answer_request: bool,
    /// Whether a D command sends its number as DTMF before the call starts.
    /// For a sound card that is wired to a telephone line. Off for a line
    /// that places the call itself.
    tone_dial: bool,
    /// The DTMF sender: the number of a D command, or keys pressed by hand.
    dtmf_out: dtmf::Sender,
    /// A number is on its way out as DTMF, and the call starts after it.
    dialling: Option<()>,
    /// The DTMF detector. It listens while the modem is in command state.
    dtmf_ear: dtmf::Detector,
    /// The keys the detector found and nobody took yet.
    dtmf_heard: Vec<char>,
    /// Samples since the call was placed, which is what the line's notes
    /// are timed by.
    call_samples: u64,
    /// What the line's start-up has done that the transcript is told, a line
    /// each, not yet taken (see [`Self::take_line_notes`]).
    line_notes: Vec<String>,
    /// The digital modem's levels at the network's 8000 Hz, not yet taken,
    /// and whether the last sample stepped was its (see
    /// [`Self::take_network_levels`]).
    network_levels: Vec<f64>,
    network_exact: bool,
    /// Whether the line is in A-law; see [`Self::set_network_a_law`].
    network_a_law: bool,
    /// The rate V.90 start-ups ask for, as its drn, from the window's rate
    /// menu (see [`Self::choose_rate`]); None for the DIL's own choice. Kept
    /// from call to call.
    pinned_rate: Option<u8>,
    /// Whether V.92 calls are to have PCM upstream: `BINMODEM_V92_PCM_UP` when
    /// the modem is made, and [`Self::set_pcm_upstream`] after.
    pcm_upstream: bool,
    /// The upstream rate V.92 start-ups ask for, as its drn (see
    /// [`Self::choose_upstream`]); None for the server's own choice. Kept
    /// from call to call.
    pinned_upstream: Option<u8>,
    /// The highest V.34 data rate this end's MP allows, as a multiple of
    /// 2400, from the window's V.34 rate menu (see [`Self::choose_v34_rate`]);
    /// None for the line's own. Kept from call to call.
    v34_rate: Option<u8>,
    /// The one V.34 symbol rate phase 2 is to use (see
    /// [`Self::choose_v34_symbol_rate`]); None for phase 2's own choice. Kept
    /// from call to call.
    v34_symbol_rate: Option<v34::info::SymbolRate>,
    /// The calling modem's ear for a far end with no V.8 (see `automode`):
    /// armed at dialling, put away once a V.8 answer or V.32's own is heard.
    pre_v8_ear: Option<automode::Ear>,
    /// A carrier automode has settled on, in place of the one `+MS` named.
    forced_carrier: Option<&'static str>,
    /// The answering modem offering each pre-V.8 modulation in turn: which
    /// of `automode::OFFERS`, and the call sample its offer began on.
    offering: Option<(usize, u64)>,
    /// When V.92's short start-up is used: `BINMODEM_V92_QC` when the modem
    /// is made, and [`Self::set_quick_connect`] after.
    quick_connect: QuickConnect,
    /// What an earlier V.92 call to the place about to be dialled taught,
    /// from whoever keeps such things (see [`Self::set_quick_memo`]).
    quick_memo: Option<Recognized>,
    /// The connections recognised from earlier runs, if somebody keeps them
    /// (see [`Self::remember_connections`]), the string this call dialled,
    /// and whether the call is spending a memo out of them.
    memos: Option<memos::Memos>,
    dialled: Option<String>,
    memo_spent: bool,
    /// What this call's short Phase 1 settled, if it had one.
    quick: Option<v8line::Quick>,
    /// Whether this call's V.8 is the CM sent after a quick connect the far
    /// end never followed into Phase 2 (see [`Self::rescue_quick_connect`]).
    quick_rescue: bool,
    /// What this call has taught, once it is a V.92 call in data mode (see
    /// [`Self::learned`]).
    learned: Option<Recognized>,
    /// The V.8 negotiation, while one is running.
    ///
    /// It comes before the data pump and instead of it. Every modem
    /// Recommendation's start-up assumes both ends already agree which one is
    /// being followed, and nothing in any of them says so; V.8 is the
    /// conversation that settles it, and it has to finish before there is a
    /// pump to build.
    negotiation: Option<v8line::Modem>,
    /// V.8 bis, where `+A8E` has turned it on: the transaction that goes in
    /// front of V.8 and says what the call is to be.
    bis: Option<Box<v8bis::Station>>,
    /// What the far end's V.8 bis list said, for the panel.
    bis_far: Option<v8::bis::Message>,
    /// Whether this call's V.8 bis agreed K56flex: V.34 after V.8 is then
    /// K56flex's server.
    k56_agreed: bool,
    /// Which half of a PCM pair this end is: the one that goes with how the
    /// call was placed, whichever end V.8 bis then made the answering modem.
    pcm_end: Role,
    /// The fax call, when `+FCLASS=1` made this a fax rather than a modem.
    ///
    /// Beside the data pump rather than inside it. A fax call shares nothing
    /// with a data call: no V.8, no error control, no rate to agree, and a
    /// procedure that owns the line from the first tone to the last frame.
    fax: Option<FaxCall>,
    /// The last fax call, kept after it ends so the window can still show
    /// what the far end was.
    fax_result: Option<FaxCall>,
    /// The modulations a fax call may carry a page with.
    ///
    /// What goes in this end's DIS when it answers, and what it chooses from
    /// when it dials. Anything not built is ignored, and nothing at all comes
    /// to V.27 ter, which every fax must have.
    pub fax_offer: Vec<fax::t30::Modulation>,
    /// Whether a fax call offers T.30 Annex A's error correction mode.
    ///
    /// On unless told otherwise. It is only used when the far end offers it
    /// too, so leaving it on costs nothing against a machine without it; the
    /// reason to turn it off is to see what a page looks like without it.
    pub fax_error_correction: bool,
    /// Whether a fax call offers T.85's JBIG, which goes only under error
    /// correction mode.
    ///
    /// On unless told otherwise, and used, like error correction, only when
    /// the far end offers it too. Off, a page goes in MMR as it did before.
    pub fax_jbig: bool,
    /// Whether a fax call offers JPEG, for greyscale and colour pages (T.30
    /// Annex E), which goes only under error correction mode.
    ///
    /// On unless told otherwise. Answering, it is bits 68 and 69 of the DIS.
    pub fax_colour: bool,
    /// Whether a fax call offers V.34 half-duplex over V.8: ANSam in place of
    /// the called tone when answering, a call menu on hearing ANSam when
    /// dialling (T.30 clause 6), and T.30 Annex F on V.34's half-duplex modem
    /// once V.8 has agreed it -- the page at up to 33 600 bit/s, Super G3.
    ///
    /// On unless told otherwise, like the other two, and used only where the
    /// far end has it: a plain fax hears ANSam as the called tone and sends
    /// no call menu, and the call is clause 5's as before. Off, a fax call is
    /// what it was: the tones of clause 5, and a V.34 caller's call menu
    /// overheard and answered without V.34.
    pub fax_v34: bool,
    /// The pages waiting to be sent, in order, taken by the next fax call
    /// that dials.
    ///
    /// Taken rather than borrowed, so that a second call does not send the
    /// first one's again by accident: putting pages in is a deliberate act
    /// and so is putting the same ones in twice.
    pub fax_pages: Vec<fax::page::Page>,
    /// The same pages as pictures with tone, greyscale or colour, for a far
    /// end that reads JPEG: one for each page, in order, or none at all.
    /// Taken by the call with the pages.
    pub fax_pictures: Vec<Option<fax::picture::Picture>>,
    /// And as lightness alone, for a far end that reads greyscale and not
    /// colour.
    pub fax_lightness: Vec<Option<fax::picture::Picture>>,
    /// What this end calls itself in a fax call, sent as a TSI.
    ///
    /// Twenty characters of digits, spaces and a plus, and blank is legal:
    /// 5.3.6.2.3 makes the identification optional and plenty of machines
    /// send nothing at all.
    pub fax_identification: String,
    /// What V.8 heard the far end say, kept after the negotiation is put away.
    far_menu: Option<v8::Menu>,
    /// The octets of the far end's CM or JM, as they were on the line.
    far_octets: Vec<u8>,
    /// What V.34's phase 2 found on the last call that ran it, kept after the
    /// call it ended.
    v34_report: Option<V34Report>,
    /// Everything the pump's start-up has learned about the far end and
    /// settled with it -- phase 2's INFO sequences, V.90's and V.92's Jd and
    /// CP -- read off the pump while it runs and kept after it is gone, so a
    /// call that never connected still says what it found.
    handshake_rows: Vec<(&'static str, String)>,
    /// Milliseconds until `handshake_rows` is read again.
    rows_due: u32,
    /// What the error control layer heard, kept after it is put away.
    ///
    /// A connection that ends up without error control drops the stack, and
    /// with it every fact about why. That is the one moment those facts are
    /// worth most: whether the far end declined, or answered something nobody
    /// has defined, or said nothing at all are three different faults, and
    /// afterwards they look identical.
    far_ec: Vec<(&'static str, String)>,
    /// Characters that arrived while error control was being asked about and
    /// turned out not to be there, waiting for the terminal.
    recovered: Vec<u8>,
    /// Whether V.8 settled on LAPM before the data carriers went up.
    declared_lapm: bool,
    /// Whether V.8 settled on this end being V.90's analogue modem.
    pcm_role: Option<PcmRole>,
    /// Whether V.8's menus made a V.91 pair (6.3/V.8): both ends said b7.
    v91: bool,
    /// The rate of a connection the terminal has not been told about yet.
    ///
    /// V.250 6.5.5 puts the error control report "before the final result
    /// code", so the CONNECT cannot go out until the negotiation that report
    /// describes has finished. Nothing is lost by the wait: anything typed
    /// into the gap is queued, and the far end is not listening for it yet
    /// either.
    announce: Option<u32>,
    /// A V.ARC call, which is none of the above: it has no pump at this
    /// modem's rate and is stepped through [`Self::varc_step`].
    varc: Option<varc::Call>,
    /// Milliseconds of a V.ARC call not yet handed to [`Self::tick`].
    varc_owed_ms: f64,
    /// What a V.ARC call's line was last noted as doing.
    varc_said: &'static str,
    /// Bits a symbol of the grid a V.ARC call's symbol diagram is showing.
    varc_bits: u8,
    /// Samples since V.8 found V.ARC at both ends.
    varc_wait: usize,
    /// A sound card as it is, cut down to this modem's rate while the call
    /// is not yet a V.ARC one: see [`Self::wide_hear`].
    narrow: Narrow,
    /// Why the last call could not be run on this line at all, until asked.
    call_refused: Option<String>,
    /// An HST call, which like V.ARC is none of the above: no V.8, no V.42,
    /// its own answer tone and MNP over its own two channels.
    hst: Option<hst::call::Call>,
    /// An HST call on its way down after `ATH`: how long its LD has had.
    hst_closing_ms: Option<u32>,
    /// An `AT+PMHR` whose `+PMHR: <n>` has not been given yet (V.250
    /// 6.8.4): the far end has not answered the request.
    pmhr_pending: bool,
}

impl Modem {
    pub fn new(fs: f64) -> Self {
        Self {
            at: Interpreter::new(),
            escape: EscapeDetector::new(),
            state: State::Command,
            fs,
            pump: None,
            rate: 0,
            transmit_rate: 0,
            retraining: false,
            carrier_gone: 0,
            ec: None,
            want_error_control: true,
            role: Role::Calling,
            outbound: Vec::new(),
            async_bits: AsyncBits::new(8),
            break_ms: None,
            elapsed_samples: 0.0,
            since_dial_ms: 0,
            dial_request: None,
            answer_request: false,
            tone_dial: false,
            dtmf_out: dtmf::Sender::new(fs, dtmf::Timing::default()),
            dialling: None,
            dtmf_ear: dtmf::Detector::new(fs),
            dtmf_heard: Vec::new(),
            call_samples: 0,
            line_notes: Vec::new(),
            network_levels: Vec::new(),
            network_exact: false,
            network_a_law: false,
            pinned_rate: None,
            pcm_upstream: v92_pcm_upstream_wanted(),
            pinned_upstream: None,
            v34_rate: None,
            v34_symbol_rate: None,
            pre_v8_ear: None,
            forced_carrier: None,
            offering: None,
            quick_connect: v92_quick_connect_wanted(),
            quick_memo: None,
            memos: None,
            dialled: None,
            memo_spent: false,
            quick: None,
            quick_rescue: false,
            learned: None,
            negotiation: None,
            bis: None,
            bis_far: None,
            k56_agreed: false,
            pcm_end: Role::Calling,
            fax: None,
            fax_result: None,
            fax_offer: fax::call::OUR_MODULATIONS.to_vec(),
            fax_error_correction: true,
            fax_jbig: true,
            fax_colour: true,
            fax_v34: true,
            fax_pages: Vec::new(),
            fax_pictures: Vec::new(),
            fax_lightness: Vec::new(),
            fax_identification: String::new(),
            far_menu: None,
            far_octets: Vec::new(),
            v34_report: None,
            handshake_rows: Vec::new(),
            rows_due: 0,
            far_ec: Vec::new(),
            recovered: Vec::new(),
            declared_lapm: false,
            pcm_role: None,
            v91: false,
            announce: None,
            varc: None,
            varc_owed_ms: 0.0,
            varc_said: "",
            varc_bits: 0,
            varc_wait: 0,
            narrow: Narrow::default(),
            call_refused: None,
            hst: None,
            hst_closing_ms: None,
            pmhr_pending: false,
        }
    }

    /// Whether to attempt V.42 on the next call.
    pub fn set_error_control(&mut self, on: bool) {
        self.want_error_control = on;
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn is_online(&self) -> bool {
        matches!(self.state, State::Data | State::OnlineCommand)
    }

    /// Put the call down, as `ATH` does, for a program driving the modem
    /// rather than a person typing at it.
    ///
    /// A person in data state has to escape to command state first, and the
    /// escape wants a second of silence either side of it. A dial-in server
    /// ending a session it has already said goodbye to has no reason to wait
    /// for that, and nothing it sends after the goodbye would be data.
    pub fn hang_up(&mut self) {
        if self.hst_linked() {
            self.hst_say_goodbye();
            self.at.emit(ResultCode::Ok);
            return;
        }
        if self.pump.is_some() || self.negotiation.is_some() || self.bis.is_some() || self.fax.is_some() || self.varc.is_some() || self.hst.is_some() || self.dialling.is_some() {
            self.end_call(Ended::LocalRequest);
        }
    }

    /// The line went away underneath the call.
    ///
    /// The same ending, told differently, and the difference is the whole
    /// point: [`Self::hang_up`] is `ATH` and reports `OK`, because the
    /// terminal asked and knows why. This is the far end going, and reports
    /// `NO CARRIER`, because the terminal did not ask and has no other way to
    /// find out.
    ///
    /// A modem on copper never needed to be told: the carrier stopped
    /// arriving and its own detector noticed. A line made of packets has no
    /// carrier to lose -- the call ends in a BYE, somewhere above the samples
    /// -- so the thing that knows has to say so.
    pub fn carrier_lost(&mut self) {
        if self.pump.is_some() || self.negotiation.is_some() || self.bis.is_some() || self.fax.is_some() || self.varc.is_some() || self.hst.is_some() || self.dialling.is_some() {
            self.end_call(Ended::CarrierLost);
        }
    }

    /// The rate agreed, once there is a connection.
    ///
    /// The receiving rate, which is the one a CONNECT reports: it is what the
    /// terminal on this end gets to see arrive.
    pub fn rate(&self) -> Option<u32> {
        (self.rate > 0).then_some(self.rate)
    }

    /// The rate this end sends at, once there is a connection.
    ///
    /// The far end's [`Self::rate`], seen from here. Only V.34 can make it
    /// differ from this end's own.
    pub fn transmit_rate(&self) -> Option<u32> {
        (self.transmit_rate > 0).then_some(self.transmit_rate)
    }

    /// The modulation in use, by the name `+MS` knows it as.
    pub fn modulation(&self) -> &str {
        &self.at.modulation.carrier
    }

    /// The carrier `+MS` named, as the ordinary modes see it. A V.ARC
    /// carrier is V.92 to them: a V.ARC call starts with V.8 as any call
    /// does, and its menu offers V.92 and everything below it for a far end
    /// that has no V.ARC.
    fn ordinary_carrier(&self) -> &str {
        let named = self.at.modulation.carrier.as_str();
        if VarcMode::from_carrier(named).is_some() { "V92" } else { named }
    }

    /// What this modem says of V.ARC in the non-standard category of V.8
    /// and in the non-standard field of V.8 bis: the mode `+MS` named if it
    /// named one of V.ARC, or else what `+VARCBIS` lists. `None` for a
    /// modem that was not set to V.ARC at all, and on a fax call.
    fn varc_offer(&self) -> Option<v8::bis::varc::Offer> {
        if self.at.service_class == at::ServiceClass::Fax {
            return None;
        }
        let named = self.at.modulation.carrier.as_str();
        if let Some(mode) = VarcMode::from_carrier(named) {
            let modulation = match mode {
                VarcMode::Qam => 1,
                VarcMode::Pcm => 2,
                _ => 0,
            };
            return Some(v8::bis::varc::Offer { modulation, two_wire: false });
        }
        // The second number said one pair of wires. Every call looks for an
        // echo now, so it is taken and not used.
        let (mode, _) = self.at.config.varc_bis;
        (mode != 0).then(|| v8::bis::varc::Offer { modulation: mode - 1, two_wire: false })
    }

    /// Whether a call starts with a negotiation: automode, and always for a
    /// V.ARC carrier, which has nothing else to start with.
    fn negotiates(&self) -> bool {
        (self.at.modulation.automode || VarcMode::from_carrier(&self.at.modulation.carrier).is_some())
            && !self.offered().is_empty()
    }

    /// All of what `+MS` last selected: what `AT+MS?` would answer.
    pub fn selected(&self) -> &at::Modulation {
        &self.at.modulation
    }

    /// Which step of the handshake the line is on.
    /// The V.34 phase 2 stage under a V.90 server, for bring-up against
    /// another maker's modem: the phase name above is coarse, and a stall in
    /// phase 2 has no other way of saying which signal it is waiting for.
    pub fn phase2_stage(&self) -> Option<&'static str> {
        match self.pump.as_ref()? {
            Pump::V90Server(m) => Some(m.modem().v34().phase2().phase()),
            _ => None,
        }
    }

    pub fn line_phase(&self) -> &'static str {
        if let Some(call) = self.varc.as_ref() {
            return call.phase();
        }
        if let Some(fax) = self.fax.as_ref() {
            return fax.phase_name();
        }
        if let Some(call) = self.hst.as_ref() {
            return call.phase_name();
        }
        if let Some(bis) = self.bis.as_ref() {
            return bis.phase();
        }
        if let Some(negotiation) = self.negotiation.as_ref() {
            return negotiation.phase();
        }
        self.pump.as_ref().map_or("on hook", Pump::phase)
    }

    /// What the line's start-up has done since this was last called, a line
    /// each: for V.90, every different CP sent and MP found in phase 4, E
    /// sent, Ed and B1d found, and why a start-up or a rate stopped being
    /// what it was. Each is made on the sample that did it, so a caller that
    /// asks after every sample can time it exactly -- by
    /// [`Self::call_seconds`], or by a recording's own clock.
    ///
    /// None of it is visible from the terminal, and a call that stalls in
    /// phase 4 leaves nothing else to say which end stopped answering.
    pub fn take_line_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.line_notes)
    }

    /// Seconds since the call was placed.
    pub fn call_seconds(&self) -> f64 {
        if let Some(call) = self.varc.as_ref() {
            return call.seconds();
        }
        self.call_samples as f64 / self.fs
    }

    /// What the last D command dialled, for a line that has to place the call
    /// itself. Taken once: a second caller gets nothing, because a dial
    /// string acted on twice is a call placed twice.
    pub fn take_dial_request(&mut self) -> Option<String> {
        self.dial_request.take()
    }

    /// Make each D command send its number as DTMF before the call starts.
    ///
    /// This is for a sound card that is wired to a telephone line or to an
    /// exchange. A line that places the call itself must leave this off.
    pub fn set_tone_dial(&mut self, on: bool) {
        self.tone_dial = on;
    }

    /// Whether a D command sends its number as DTMF.
    pub fn tone_dial(&self) -> bool {
        self.tone_dial
    }

    /// Send one DTMF key at once, as a key pressed on a telephone does.
    ///
    /// Only in command state with no call: `false` if there is a call, or if
    /// `key` is not one of the sixteen keys.
    pub fn send_dtmf(&mut self, key: char) -> bool {
        self.state == State::Command && !self.off_hook() && self.dtmf_out.key(key)
    }

    /// Whether a number is on its way out as DTMF before a call.
    pub fn dialling_tones(&self) -> bool {
        self.dialling.is_some()
    }

    /// The DTMF keys heard on the line since this was last called.
    ///
    /// The detector listens while the modem is in command state. During a
    /// call the line holds a modem signal and the detector does not run.
    pub fn take_dtmf_heard(&mut self) -> Vec<char> {
        std::mem::take(&mut self.dtmf_heard)
    }

    /// Whether an A command has been given since this was last asked, for a
    /// line that has to accept the call itself.
    pub fn take_answer_request(&mut self) -> bool {
        std::mem::take(&mut self.answer_request)
    }

    /// Every LAPM frame that has crossed since this was last called.
    ///
    /// Empty when there is no error control, which is the honest answer: with
    /// none there are no frames, only characters, and those the terminal
    /// already sees.
    pub fn take_frame_log(&mut self) -> Vec<ec::stack::Crossed> {
        self.ec.as_mut().map(ec::stack::Stack::take_log).unwrap_or_default()
    }

    /// The round trip the handshake measured, where it measures one.
    pub fn round_trip_symbols(&self) -> Option<u64> {
        match self.pump.as_ref() {
            Some(Pump::V32(m)) => Some(m.round_trip()),
            _ => None,
        }
    }

    /// How much of its own echo the line is removing, in decibels.
    pub fn echo_return_loss(&self) -> Option<f64> {
        match self.pump.as_ref() {
            Some(Pump::V32(m)) => Some(m.echo_return_loss()),
            Some(Pump::V34(m)) => Some(m.echo_return_loss()),
            _ => None,
        }
    }

    /// On a V.34 call: how far down the canceller's taps left the recording
    /// of this end's training segment, in decibels, as they were learned and
    /// then as they were fitted by least squares.
    pub fn echo_fit(&self) -> Option<(f64, f64)> {
        match self.pump.as_ref() {
            Some(Pump::V34(m)) => m.echo_fit(),
            _ => None,
        }
    }

    /// On a V.34 call: whether the canceller found that its echo moves, and
    /// changed to the taps that follow it.
    pub fn echo_following(&self) -> bool {
        matches!(self.pump.as_ref(), Some(Pump::V34(m)) if m.echo_following())
    }

    /// What the canceller is taking out at this instant, rather than what it
    /// managed by the end of training.
    pub fn echo_return_loss_now(&self) -> Option<f64> {
        match self.pump.as_ref() {
            Some(Pump::V32(m)) => Some(m.echo_return_loss_now()),
            Some(Pump::V34(m)) => Some(m.echo_return_loss_now()),
            _ => None,
        }
    }

    /// The point the receiver last decided on, for a constellation scope.
    pub fn constellation_point(&self) -> Option<(f64, f64)> {
        if let Some(fax) = self.fax.as_ref() {
            return fax.constellation_point();
        }
        if self.hst.is_some() {
            return self.hst_session().and_then(hst::Session::constellation_point);
        }
        self.pump.as_ref().and_then(Pump::constellation_point)
    }

    /// Discriminator output, for the modulations whose scope is an eye.
    pub fn discriminator(&self) -> Option<f64> {
        if let Some(fax) = self.fax.as_ref() {
            return fax.discriminator();
        }
        self.pump.as_ref().and_then(Pump::discriminator)
    }

    /// One discriminator reading per recovered bit, taken at the bit centre.
    pub fn take_symbol(&mut self) -> Option<f64> {
        if let Some(fax) = self.fax.as_mut() {
            return fax.take_symbol();
        }
        self.pump.as_mut().and_then(Pump::take_symbol)
    }

    /// How far the received points are sitting from the decisions made about
    /// them, which is the one number that says whether a call is healthy.
    pub fn residual_error(&self) -> Option<f64> {
        if let Some(fax) = self.fax.as_ref() {
            return fax.residual_error();
        }
        if self.hst.is_some() {
            // As a distance, the way the scope's reading expects it.
            return self.hst_session().map(|s| 10f64.powf(-s.snr_db() / 20.0));
        }
        self.pump.as_ref().and_then(Pump::residual_error)
    }

    /// How far the receiver is missing by, in units of the distance between
    /// neighbouring points. See [`Pump::reception`].
    pub fn reception(&self) -> Option<f64> {
        if let Some(fax) = self.fax.as_ref() {
            return fax.reception();
        }
        self.pump.as_ref().and_then(Pump::reception)
    }

    /// How many states the modulation in use has.
    pub fn states(&self) -> usize {
        if let Some(fax) = self.fax.as_ref() {
            return fax.states();
        }
        if let Some(call) = self.varc.as_ref() {
            return if call.greeting() { 2 } else { 1usize << self.varc_bits.min(24) };
        }
        if self.hst.is_some() {
            return self.hst_session().map_or(2, hst::Session::points);
        }
        self.pump.as_ref().map_or(2, Pump::states)
    }

    /// How far the constellation in use reaches, in the units
    /// [`Self::constellation_point`] reports.
    ///
    /// One for everything that fits the scope's box. V.32's trellis code does
    /// not: 2.4.1.2's thirty-two points are normalised by a root-mean-square
    /// of sqrt(10), and the eight with a coordinate of four reach a quarter
    /// beyond it.
    pub fn constellation_peak(&self) -> f32 {
        if let Some(fax) = self.fax.as_ref() {
            return fax.constellation_peak() as f32;
        }
        if self.hst.is_some() {
            return self.hst_session().map_or(1.0, |s| s.constellation_peak() as f32);
        }
        match self.pump.as_ref() {
            Some(Pump::V32(m)) => match m.status() {
                v32::startup::Status::Connected(rate) => {
                    v32::constellation_peak(rate, m.coding()) as f32
                }
                _ => 1.0,
            },
            // A shaped constellation of several hundred points at unit mean
            // power reaches about one and a half: drawn at one, its outer
            // rings were all piled up along the edge of the box.
            Some(Pump::V34(m)) => m.constellation_peak().map_or(1.0, |peak| peak.max(1.0) as f32),
            // PCM's pairs are drawn against their own held peak, whatever it
            // is; V.34, when that is what the call became, is V.34's.
            Some(Pump::V90(m)) if m.is_v90() => m.pair_peak() as f32,
            Some(Pump::V90(m)) => m.v34().constellation_peak().map_or(1.0, |peak| peak.max(1.0) as f32),
            Some(Pump::V90Server(m)) if m.modem().is_v92() => m.modem().constellation_peak().map_or(1.0, |peak| peak as f32),
            // Otherwise the server plots what comes up, which is V.34's.
            Some(Pump::V90Server(m)) => m.modem().constellation_peak().map_or(1.0, |peak| peak.max(1.0) as f32),
            Some(Pump::V33(m)) if m.constellation_size() > 4 => m.constellation_peak() as f32,
            _ => 1.0,
        }
    }

    /// Short name for the signal shape: "16QAM", "2FSK" and so on.
    pub fn shape(&self) -> &'static str {
        if let Some(fax) = self.fax.as_ref() {
            return fax.shape();
        }
        if let Some(call) = self.varc.as_ref() {
            // The handshake is a carrier a direction, turned over or not.
            if call.greeting() {
                return "DBPSK";
            }
            return match (self.varc_bits, call.mode) {
                (0, _) => "-",
                // No modulation, but sixteen bits at a time all the same.
                (_, VarcMode::Linear) => "L16",
                (_, VarcMode::G711) => "G.711",
                (_, VarcMode::Pcm) => "PCM",
                _ => "QAM",
            };
        }
        if self.hst.is_some() {
            return match self.hst_session() {
                None => "-",
                // The back channel: eight phase steps, read differentially.
                Some(s) if s.holding() == hst::Holding::Forward => "8DPSK",
                // The forward channel is V.32bis's trellis code.
                Some(s) => match s.points() {
                    256 => "256TCM",
                    128 => "128TCM",
                    64 => "64TCM",
                    32 => "32TCM",
                    _ => "16TCM",
                },
            };
        }
        self.pump.as_ref().map_or("-", Pump::shape)
    }

    /// The modulation in use, or the one the next call will use.
    pub fn standard(&self) -> &'static str {
        if let Some(mode) = self.varc_wanted() {
            return mode.name();
        }
        if let Some(fax) = self.fax.as_ref() {
            return fax.standard();
        }
        // The next call, while there is none. A V.ARC call that is in its
        // V.8, or that became an ordinary call, is named below.
        if self.pump.is_none()
            && self.negotiation.is_none()
            && self.bis.is_none()
            && let Some(mode) = VarcMode::from_carrier(&self.at.modulation.carrier)
        {
            return mode.name();
        }
        if self.hst.is_some() || self.pump.is_none() {
            match self.at.modulation.carrier.as_str() {
                "HST" => return "HST",
                "HST96" => return "HST 9600",
                _ => {}
            }
        }
        if self.bis.is_some() {
            return "V.8 bis";
        }
        if self.negotiation.is_some() {
            return "V.8";
        }
        match self.pump.as_ref() {
            Some(p) => p.standard(),
            None => match self.at.modulation.carrier.as_str() {
                "V34" => "V.34",
                "V91" => "V.91",
                "X2" => "x2",
                "V32T" => "V.32terbo",
                "K56" => "K56flex",
                "V32B" => "V.32bis",
                "V32" => "V.32",
                "B103" => "Bell 103",
                "B212" => "Bell 212A",
                "B202" => "Bell 202",
                "V33" => "V.33",
                "V23C" | "V23S" => "V.23",
                "V26" | "V26ALTB" => "V.26",
                "V26B" => "V.26 bis",
                "V26T" => "V.26 ter",
                "V21" => "V.21",
                _ => "V.22bis",
            },
        }
    }

    /// Whether the line is off hook, which is to say there is a call on it.
    pub fn off_hook(&self) -> bool {
        // A negotiation is a call too. It is the first thing on the line after
        // the far end picks up, and a front panel that showed the lamp out
        // until a pump existed would show it out for the loudest three seconds
        // of the call.
        self.pump.is_some() || self.negotiation.is_some() || self.bis.is_some() || self.fax.is_some() || self.varc.is_some() || self.hst.is_some() || self.dialling.is_some()
    }

    /// Whether the modem is a fax rather than a modem just now (V.250 6.1.10).
    ///
    /// It stays whatever it was told until it is told otherwise, which is
    /// what the recommendation asks for and is also a good way to dial a
    /// bulletin board and send it a calling tone.
    pub fn is_fax_class(&self) -> bool {
        self.at.service_class == at::ServiceClass::Fax
    }

    /// Whether the far end's carrier is present.
    pub fn carrier(&self) -> bool {
        self.pump.as_ref().is_some_and(Pump::carrier)
            || self.varc.as_ref().is_some_and(varc::Call::hearing)
            || self.hst_session().is_some_and(hst::Session::hearing)
    }

    fn hst_session(&self) -> Option<&hst::Session> {
        if self.hst_closing_ms.is_some() {
            return None;
        }
        self.hst.as_ref().and_then(hst::call::Call::session)
    }

    fn hst_linked(&self) -> bool {
        self.hst_session().is_some_and(hst::Session::is_connected)
    }

    /// Hang up an HST call the way MNP does: an LD, which the far end hangs
    /// up on at once rather than waiting out the silence. The line is held
    /// long enough for it to go, and the modem is back in command state
    /// straight away.
    fn hst_say_goodbye(&mut self) {
        if let Some(s) = self.hst.as_mut().and_then(hst::call::Call::session_mut) {
            s.hang_up();
        }
        self.hst_closing_ms = Some(0);
        self.rate = 0;
        self.transmit_rate = 0;
        self.outbound.clear();
        self.escape.reset();
        self.state = State::Command;
    }

    /// What an HST call is doing, while there is one.
    pub fn hst_status(&self) -> Option<HstStatus> {
        let call = self.hst.as_ref().filter(|_| self.hst_closing_ms.is_none())?;
        let s = call.session();
        Some(HstStatus {
            forward: s.map_or(0, |s| s.rate().bits_per_second()),
            back: s.map_or(450, |s| back_bps(s.back_rate())),
            sending_fast: s.is_some_and(|s| s.holding() == hst::Holding::Forward),
            started: s.is_some(),
            linked: s.is_some_and(hst::Session::is_connected),
            training: s.is_some_and(hst::Session::training),
            retransmitted: s.map_or(0, hst::Session::retransmitted),
            phase: call.phase_name(),
        })
    }

    /// Whether this end placed the call or took it.
    pub fn role(&self) -> Role {
        self.role
    }

    /// Where the line puts our own signal back, if the handshake went looking.
    ///
    /// Worth reporting on a real line, because it is the one number that says
    /// whether the echo canceller is pointed at anything: taps placed where
    /// the reflection is not are taps modelling nothing.
    pub fn reflection(&self) -> Option<datapump::v32::startup::Reflection> {
        match self.pump.as_ref() {
            Some(Pump::V32(m)) => m.reflection(),
            Some(Pump::V34(m)) => m.reflection(),
            _ => None,
        }
    }

    /// The last sample from the line with this end's echo taken out, on a
    /// V.32 or V.34 call, or a V.ARC call on one pair of wires: what the
    /// receiver heard. `None` with no canceller running.
    pub fn echo_cancelled(&self) -> Option<f64> {
        match self.pump.as_ref() {
            Some(Pump::V32(m)) => Some(m.echo_cancelled()),
            Some(Pump::V34(m)) => Some(m.echo_cancelled()),
            _ => self.varc.as_ref().and_then(varc::Call::echo_cancelled),
        }
    }

    /// What the echo canceller has done with the echo since training, on a
    /// V.32 or V.34 call.
    pub fn echo_state(&self) -> Option<datapump::v34::startup::EchoState> {
        match self.pump.as_ref() {
            Some(Pump::V32(m)) => Some(m.echo_state()),
            Some(Pump::V34(m)) => Some(m.echo_state()),
            _ => None,
        }
    }

    /// Characters whose stop bit was not where it should have been.
    ///
    /// Only meaningful on a connection with no error control, which is the
    /// only kind that puts start-stop framing on the line. It is the cheapest
    /// measure of how a link is really doing, and more than that it says what
    /// *kind* of trouble it is in: errors from noise arrive evenly, a few a
    /// second, for as long as the noise lasts, while errors from a network
    /// that lost a packet arrive dozens at a time with nothing in between. The
    /// two want completely different answers and look identical in the text.
    pub fn framing_errors(&self) -> u64 {
        // Wherever the framing actually happens. Bell 103 finds characters on
        // the line itself and hands them up already framed, so asking the
        // layer above would always answer zero -- it is being handed a round
        // trip through bytes we recovered ourselves, which cannot fail.
        self.pump
            .as_ref()
            .and_then(Pump::line_framing_errors)
            .unwrap_or_else(|| self.async_bits.framing_errors())
    }

    /// Whether V.8 named LAPM before the data carriers went up.
    ///
    /// Not the same question as [`Modem::error_controlled`], which is about
    /// what is running now. This is about what both ends said they would do,
    /// at 300 bit/s, in the protocol category of V.8 Table 6.
    pub fn error_control_negotiated(&self) -> bool {
        self.declared_lapm
    }

    /// Whether error control is running on the current call.
    pub fn error_controlled(&self) -> bool {
        // A V.ARC call has no V.42 over it and does not want one: its own
        // frames are checked and sent again underneath. What the terminal
        // and the window want to know is whether octets can arrive wrong,
        // and they cannot.
        self.ec.as_ref().is_some_and(Stack::is_connected)
            || (self.varc.is_some() && self.rate > 0)
            || self.hst_session().is_some_and(hst::Session::is_connected)
    }

    /// Everything the far end has said about itself, as label and value.
    ///
    /// Gathered from the three places it says anything: the V.8 menu, which is
    /// what it can do; the detection phase, which is whether it does error
    /// control; and XID, which is the terms. None of it reaches the terminal
    /// and all of it is the answer to why a call went the way it did.
    ///
    /// Empty before there is a call, because saying nothing is the honest
    /// report of a far end that has not spoken.
    /// What V.34's phase 2 found on the last call that ran it.
    pub fn v34_report(&self) -> Option<&V34Report> {
        self.v34_report.as_ref()
    }

    /// What the far end said it is, in a line: the modulations of its V.8
    /// menu, the protocol it named, the line it is on, and what V.8 bis
    /// added. `None` on a call with no V.8.
    fn far_summary(&self) -> Option<String> {
        let menu = self.far_menu?;
        let pcm = menu.pcm.unwrap_or_default();
        let mut parts: Vec<String> = [(pcm.digital, "V.90/V.92 digital"), (pcm.analogue, "V.90/V.92 analogue"), (pcm.v91, "V.91")]
            .into_iter()
            .filter(|(has, _)| *has).map(|(_, name)| name.to_owned())
            .collect();
        parts.extend(menu.modulations.iter().map(|m| m.name().to_owned()));
        if let Some(block) = self.bis_far.as_ref().and_then(|far| datapump::k56::ns::block(far)) {
            let versions: Vec<String> =
                block.get(7).map(|v| (0..5).filter(|i| v >> i & 1 == 1).map(|i| (i + 1).to_string()).collect()).unwrap_or_default();
            parts.push(if versions.is_empty() { "K56flex".to_owned() } else { format!("K56flex {}", versions.join("+")) });
        }
        if menu.varc.is_some() {
            parts.push("V.ARC".to_owned());
        }
        if menu.protocol == v8::Protocol::Lapm {
            parts.push("LAPM".to_owned());
        }
        if menu.access.is_some_and(|a| a.digital) {
            parts.push("digital line".to_owned());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Who made the far end, as a guess from what only one maker's modems
    /// do. No modem says its name, so this is a deduction and it names its
    /// reason; `None` where nothing the far end did points at anyone.
    ///
    /// Each rule is a fact this workspace already rests on: V.ARC is
    /// BinModem's own mode; x2 and HST were U.S. Robotics' alone (x2.md);
    /// the V.8 bis block with provider code 00 94 is K56flex's, which
    /// Rockwell and Lucent shipped (`datapump::k56::ns`); and the digital
    /// half of V.90 is a modem wired into the network (V.90 clause 1), which
    /// is an access server and not a modem on a desk.
    fn far_guess(&self) -> Option<String> {
        let menu = self.far_menu;
        let k56 = self.bis_far.as_ref().is_some_and(|far| datapump::k56::ns::block(far).is_some());
        let varc = menu.is_some_and(|m| m.varc.is_some()) || self.bis_far.as_ref().is_some_and(|far| far.varc().is_some());
        let digital = menu.and_then(|m| m.pcm).is_some_and(|pcm| pcm.digital);
        let x2 = matches!(self.pump.as_ref(), Some(Pump::X2(m)) if m.x2().is_some());
        let who = if self.varc.is_some() || varc {
            "BinModem: it offers V.ARC, which no other modem has"
        } else if self.hst.is_some() {
            "U.S. Robotics: HST is its own modulation"
        } else if x2 {
            "U.S. Robotics or 3Com: x2 is its own 56k scheme"
        } else if k56 && digital {
            "an access server with K56flex: a Rockwell (Conexant) or Lucent design, or software that follows one"
        } else if k56 {
            "a K56flex modem: a Rockwell (Conexant) or Lucent chip set, or software that follows one"
        } else if digital {
            "an access server: only a modem on a digital line can be the digital half of V.90"
        } else {
            return None;
        };
        Some(who.to_owned())
    }

    pub fn distant(&self) -> Vec<(&'static str, String)> {
        // A V.ARC call has no menu and no XID. It has a handshake, which
        // says what the far end's sound cards are and what was agreed.
        if let Some(call) = self.varc.as_ref() {
            return call.distant();
        }
        let mut rows = Vec::new();
        // The far end in a line, then the octets it was read from and who
        // made it where it said: the mode card shows these three.
        if let Some(words) = self.far_summary() {
            rows.push(("far end", words));
        }
        if !self.far_octets.is_empty() {
            let name = match self.role() {
                Role::Calling => "far JM",
                Role::Answering => "far CM",
            };
            rows.push((name, hex(&self.far_octets)));
        }
        if let Some(words) = self.bis_far.as_ref().and_then(far_maker) {
            rows.push(("far maker", words));
        }
        if let Some(words) = self.far_guess() {
            rows.push(("far guess", words));
        }
        // What the far end's V.8 bis list said, where there was one: it comes
        // before V.8's menu and says more.
        if let Some(far) = self.bis_far.as_ref() {
            rows.push(("V.8 bis", v8bis::capabilities(far)));
        }
        if let Some(menu) = self.far_menu {
            // What the call is for, which the menu has always carried and this
            // panel never showed. 6.2: a far end answering a data call says
            // so, and one that thinks it is being asked for a fax says that
            // instead -- which is worth seeing before wondering why the modem
            // that answered will not talk.
            rows.push((
                "call function",
                match menu.function {
                    v8::CallFunction::Data => "data",
                    v8::CallFunction::TransmitFax => "fax, sending",
                    v8::CallFunction::ReceiveFax => "fax, receiving",
                    v8::CallFunction::Textphone => "textphone (V.18)",
                    v8::CallFunction::Videotext => "videotext (T.101)",
                    v8::CallFunction::MultimediaTerminal => "multimedia (H.324)",
                }
                .to_owned(),
            ));
            // V.90 is not a modulation octet but a category of its own
            // (Table 5), and says which half the far end can be -- of V.90
            // or V.92, which its bits do not tell apart: that is for V.8
            // bis's list or INFO0 to say.
            let pcm = menu.pcm.unwrap_or_default();
            let mut modes: Vec<&str> = [(pcm.analogue, "V.90/V.92 analogue"), (pcm.digital, "V.90/V.92 digital"), (pcm.v91, "V.91")]
                .into_iter()
                .filter_map(|(has, name)| has.then_some(name))
                .collect();
            modes.extend(menu.modulations.iter().map(v8::Modulation::name));
            rows.push((
                "modulations",
                if modes.is_empty() { "none in common".to_owned() } else { modes.join(", ") },
            ));
            rows.push((
                "V.8 protocol",
                match menu.protocol {
                    v8::Protocol::Lapm => "LAPM".to_owned(),
                    v8::Protocol::Extended => "an extension octet".to_owned(),
                    v8::Protocol::Unstated => "not stated".to_owned(),
                },
            ));
            // Table 7, and Note 1 to it: absence conveys no information about
            // the type of access, so a far end that said nothing is reported
            // as having said nothing rather than as being analogue.
            rows.push((
                "line",
                match menu.access {
                    None => "not stated".to_owned(),
                    Some(a) => {
                        let mut what = vec![if a.digital {
                            "digital network"
                        } else {
                            "analogue network"
                        }];
                        if a.call_cellular {
                            what.push("this end cellular");
                        }
                        if a.answer_cellular {
                            what.push("far end cellular");
                        }
                        what.join(", ")
                    }
                },
            ));
        }
        rows.extend(self.error_control_rows());
        if !self.handshake_rows.is_empty() {
            rows.extend(self.handshake_rows.iter().cloned());
        } else if let Some(report) = self.v34_report.as_ref() {
            rows.extend(report.rows());
        }
        // A Super G3 call's channels, from the half-duplex modem: what its
        // MPh exchange settled and what its receiver trained to, beside the
        // menus V.8 exchanged to get there.
        if let Some(fax) = self.fax_call() {
            rows.extend(fax.v8_rows());
            rows.extend(fax.v34_rows());
        }
        rows
    }

    /// The most that error control lets this call carry towards this end,
    /// beside what the modem delivers (see [`ec::lapm::ceiling`]).
    ///
    /// Nothing without LAPM, and nothing on a line whose round trip the
    /// start-up did not measure.
    pub fn error_control_ceiling(&self) -> Option<Ceiling> {
        let (octets_per_second, frame, window) = self.ec.as_ref()?.ceiling()?;
        Some(Ceiling {
            octets_per_second,
            // LAPM is synchronous: eight bits of line to an octet.
            line: self.rate()? / 8,
            frame,
            window,
            round_trip_ms: self.pump.as_ref().and_then(Pump::round_trip_ms)?,
        })
    }

    /// What the error control layer heard the far end say.
    fn error_control_rows(&self) -> Vec<(&'static str, String)> {
        let mut rows = Vec::new();
        if let Some(ec) = self.ec.as_ref() {
            // V.42 Table 3 and Appendix VI.1.
            rows.push((
                "answered",
                match ec.far_answer() {
                    Some(ec::detect::Answer::ErrorControl) => "EC, V.42 supported".to_owned(),
                    Some(ec::detect::Answer::None) => "E NUL, no error control".to_owned(),
                    Some(ec::detect::Answer::Extended(c)) => {
                        format!("E{}, V.42 and more", c as char)
                    }
                    Some(ec::detect::Answer::Reserved(c)) => format!("E {c:#04x}, reserved"),
                    None if ec.far_text() => "text, so no V.42 at the far end".to_owned(),
                    None => "nothing".to_owned(),
                },
            ));
            match ec.far_xid().or(ec.far_xid_answer()) {
                Some(xid) => {
                    if let Some(n) = xid.n401_transmit {
                        rows.push(("frame size", format!("{n} octets")));
                    }
                    if let Some(k) = xid.window_transmit {
                        rows.push(("window", format!("{k} frames")));
                    }
                    rows.push((
                        "check sequence",
                        if xid.fcs32 { "32 bit offered" } else { "16 bit" }.to_owned(),
                    ));
                    if xid.srej_single || xid.srej_multiple {
                        rows.push(("selective reject", "offered".to_owned()));
                    }
                    // What it offered and what the call is running are two
                    // rows, because they are two things. This was one row,
                    // read from whichever XID had arrived last and from its
                    // V.42bis half only -- and V.44 7.3 has an answer name
                    // one algorithm, so once V.44 was agreed the last XID
                    // named nothing else and the row said "none offered" on a
                    // call that was compressing both ways.
                    if ec.far_xid().is_some() {
                        rows.push(("compression offered", offered(&xid)));
                    }
                    rows.push((
                        "compression",
                        match ec.agreed_compression() {
                            Some(agreed) => agreed_terms(agreed),
                            None => "none agreed".to_owned(),
                        },
                    ));
                }
                // "none received", and the wording is the whole of it. Every
                // row in this panel is about the far end, and this one used to
                // say "none sent" -- which reads as a statement about this
                // end, and was read that way: a call with no compression on it
                // was put down to this modem not sending XID, when the frame
                // log shows it sending one six times over and getting no
                // answer. A label that can be read as the opposite of what it
                // means is worse than no label.
                None => rows.push(("XID", "none received".to_owned())),
            }
            // And what the window that came of it costs, where it costs
            // anything: on a call carried as packets it can be most of the
            // line.
            if let Some(c) = self.error_control_ceiling().filter(|c| c.octets_per_second < c.line) {
                rows.push(("most carried", c.words()));
            }
        } else {
            // The stack has been put away; what it heard was kept.
            rows.extend(self.far_ec.iter().cloned());
        }
        // The Bell modems say nothing about themselves: what the far end is
        // is what it sent back, and that is worth a row.
        match self.pump.as_ref() {
            Some(Pump::Bell212(m)) if m.status() != bell212::Status::Negotiating => rows.push((
                "far end",
                if m.is_bell103() {
                    "Bell 103: a steady mark, no 1200 offer".to_owned()
                } else {
                    "Bell 212A: scrambled ones at 1200".to_owned()
                },
            )),
            Some(Pump::V23(m)) => rows.push((
                "line",
                match m.plan() {
                    v23::Plan::HalfDuplex { .. } if m.transmitting() => "half duplex, this end sending".to_owned(),
                    v23::Plan::HalfDuplex { .. } if m.far_carrier() => "half duplex, far end sending".to_owned(),
                    v23::Plan::HalfDuplex { .. } => "half duplex, quiet".to_owned(),
                    v23::Plan::Asymmetric { .. } => {
                        let (receive, transmit) = m.rates();
                        format!("asymmetric: {receive} in, {transmit} out")
                    }
                },
            )),
            Some(Pump::Bell202(m)) => rows.push((
                "line",
                if m.transmitting() {
                    "half duplex, this end sending".to_owned()
                } else if m.far_carrier() {
                    "half duplex, far end sending".to_owned()
                } else {
                    "half duplex, quiet".to_owned()
                },
            )),
            _ => {}
        }
        rows
    }

    /// Where error control has got to, as a call is happening.
    ///
    /// None of this reaches the terminal, which sees a CONNECT and whatever
    /// `+ER` and `+DR` were asked for -- and by then it is all over. On a real
    /// line the interesting part is which step did not happen, and the only
    /// way to know that is to watch it not happen.
    ///
    /// Empty when there is no call, which is not the same as no error control.
    pub fn error_control_phase(&self) -> &'static str {
        // Nothing to say until the line below has settled: the pump's own
        // handshake is reported separately, and until it finishes there is no
        // bit stream for any of this to run on.
        if self.pump.is_none() || self.rate == 0 {
            return "";
        }
        let Some(ec) = self.ec.as_ref() else {
            // Either the terminal turned it off, or the far end declined and
            // the stack has been put away. Both are calls without it.
            return "none";
        };
        match ec.phase() {
            // The ODP/ADP exchange of 7.2.1: is there a V.42 modem there.
            Phase::Detecting => "detecting",
            // XID: what the two of them can agree to do (8.10).
            Phase::Negotiating => "negotiating",
            Phase::Protocol if ec.is_connected() => "connected",
            // Which way it is going matters, and calling both of them
            // "establishing" hid a fault for a whole call: a link taken down
            // by a decoder that could not read what arrived looked exactly
            // like one coming back up, so the transcript read as a retrain
            // with nothing after it rather than as a release.
            Phase::Protocol => match ec.state() {
                ec::lapm::State::AwaitingRelease => "releasing",
                ec::lapm::State::Disconnected => "ended",
                _ => "establishing",
            },
            Phase::Transparent => "none",
            Phase::Alternative if ec.is_connected() => "connected",
            Phase::Alternative => "establishing",
        }
    }

    /// How error control is running, in the form the live view shows.
    ///
    /// The check sequence width is worth having on the screen because it is
    /// the one negotiated thing whose absence is silent: a connection with a
    /// 16-bit FCS works, and goes on working, and is letting one damaged frame
    /// in 65536 through while it does.
    pub fn error_control_detail(&self) -> &'static str {
        match self.ec.as_ref() {
            Some(ec) if ec.is_connected() && ec.alternative_class().is_some() => match ec.alternative_class() {
                Some(2) => "MNP 2",
                Some(3) => "MNP 3",
                Some(4) => "MNP 4",
                _ => "MNP 5",
            },
            Some(ec) if ec.is_connected() => match ec.fcs() {
                ec::hdlc::Fcs::Bits32 => "V.42, FCS-32",
                ec::hdlc::Fcs::Bits16 => "V.42, FCS-16",
            },
            _ => "off",
        }
    }

    /// Bytes the terminal has handed over that are not yet on the line.
    ///
    /// The number anything streaming needs. A file transfer that hands over a
    /// megabyte because nothing stopped it has not sent a megabyte -- it has
    /// queued one, and at 9600 bit/s that is a quarter of an hour of line it
    /// cannot take back. The first time the far end asks it to go back to an
    /// earlier position, everything in that queue is already stale and still
    /// has to be sent before anything new is heard.
    pub fn queued(&self) -> usize {
        self.outbound.len()
            + self.ec.as_ref().map_or(0, Stack::queued)
            + self.hst_session().map_or(0, hst::Session::backlog)
    }

    /// Compressed streams that arrived intact and would not decode.
    ///
    /// Zero on a healthy call and not a line measurement at all: it counts the
    /// times this end and the far end disagreed about what a codeword meant,
    /// which is a fault in the compression and not in the line.
    pub fn undecodable_streams(&self) -> u64 {
        self.ec.as_ref().map_or(0, Stack::undecodable_streams)
    }

    /// Frames that arrived and did not survive the line.
    ///
    /// The difference between a link that is working and one that is only
    /// apparently working. LAPM retransmits, so a call can be delivering every
    /// byte correctly and still be losing most of what is sent -- and the
    /// terminal, which sees only the bytes, cannot tell.
    pub fn damaged_frames(&self) -> u64 {
        self.ec.as_ref().map_or(0, Stack::damaged_frames)
    }

    /// Whether V.42bis was agreed, which needs both ends to have offered it.
    pub fn compressing(&self) -> bool {
        self.ec.as_ref().is_some_and(Stack::compressing)
    }

    /// Which compression is running, if any.
    pub fn compression_name(&self) -> Option<&'static str> {
        self.ec.as_ref().and_then(Stack::compression_name)
    }

    /// Bytes for the terminal.
    pub fn take_dte(&mut self) -> Vec<u8> {
        let mut out = self.at.take_output();
        if self.state == State::Data
            && let Some(session) = self.hst.as_mut().and_then(hst::call::Call::session_mut)
        {
            out.extend(session.read());
            return out;
        }
        if self.state == State::Data {
            out.append(&mut self.recovered);
            match self.ec.as_mut() {
                Some(ec) => out.extend(ec.take_received()),
                None => {
                    // Without error control there are no frames, so the
                    // characters are found by their own start and stop bits.
                    if let Some(pump) = self.pump.as_mut() {
                        for bit in pump.take_bits() {
                            if let Some(c) = self.async_bits.feed(bit) {
                                out.push(c);
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// One byte typed by the terminal.
    /// Send a break to the far end, `ms` long.
    ///
    /// On an error-corrected call it goes as a V.42 BRK message (8.13), which
    /// carries the length and leaves the data as it is. On a call without
    /// error control it goes as what a break is on a start-stop line: the
    /// line held at space for the length, longer than any character, and then
    /// mark again (V.14 4.1). Returns how it went, for the log, or why it did
    /// not.
    pub fn send_break(&mut self, ms: u32) -> Result<&'static str, &'static str> {
        if self.state != State::Data {
            return Err("there is no call in data mode");
        }
        if self.pump.is_none() {
            return Err("this kind of call cannot carry a break");
        }
        match self.ec.as_mut() {
            Some(ec) if ec.phase() != Phase::Transparent => {
                if ec.send_break(ms) {
                    Ok("as a V.42 BRK message")
                } else {
                    Err("error control is not connected yet")
                }
            }
            _ => {
                self.break_ms = Some(ms);
                Ok("as space on the line")
            }
        }
    }

    pub fn feed_dte(&mut self, byte: u8) {
        match self.state {
            State::Command | State::OnlineCommand => {
                self.at.feed(byte);
                self.run_actions();
            }
            State::Handshaking => {
                // V.250 5.6.1, and the abortability clause of the D command:
                // a single character from the terminal while a call is being
                // placed is an instruction to give up on it, and the modem
                // "disconnects from the line in an orderly manner".
                //
                // Not for the first eighth of a second, though. The character
                // that ended the command line is very often followed by a line
                // feed, and a terminal that appended one would otherwise be
                // hanging up on itself the instant it dialled.
                if self.since_dial_ms >= ABORT_GUARD_MS {
                    self.end_call(Ended::Aborted);
                }
            }
            State::Data => {
                // The escape detector sees everything, because the sequence
                // that returns to command state is made of ordinary data.
                self.escape.data(byte, &self.at.regs);
                self.outbound.push(byte);
            }
        }
    }

    /// What to put on a line that carries G.711 itself, for the samples
    /// stepped since this was last called: `Some` while the V.90 or V.92
    /// digital modem has the line, holding its levels at 8000 Hz exactly as
    /// it chose them, and `None` the rest of the time.
    ///
    /// A digital modem's signal is its codewords, and the samples
    /// [`Self::step`] returns are those levels converted up to this modem's
    /// rate. A SIP line would convert them straight back down, and two
    /// filters meeting at 4 kHz leave the far end a server it can barely
    /// train on. So a line of that kind sends these instead of the samples
    /// while there are any, one level to an octet. Call it once for each block
    /// of samples stepped; a sound card never calls it and loses nothing.
    /// What the digital modem says of itself in INFO0d, in the law the
    /// line is in.
    /// Whether this end offers U.S. Robotics x2: answering with `+MS=X2`, or
    /// with S70 set as a V.90 or V.92 server, on a mu-law line (x2 has no
    /// A-law).
    fn serves_x2(&self) -> bool {
        let carrier = self.ordinary_carrier();
        let by_s70 = self.x2() && self.pcm_end == Role::Answering && matches!(carrier, "V90" | "V92");
        (carrier == "X2" || by_s70) && self.role == Role::Answering && !self.network_a_law
    }

    /// Whether this end offers K56flex: S71 set, answering as a V.90 or V.92
    /// server, on a mu-law line (K56flex here has no A-law).
    fn serves_k56(&self) -> bool {
        let carrier = self.ordinary_carrier();
        let named = carrier == "K56" || (self.k56() && matches!(carrier, "V90" | "V92"));
        named && self.pcm_end == Role::Answering && !self.network_a_law
    }

    /// Offer K56flex from the next call on, or not: S71 (see
    /// [`Self::serves_k56`]).
    pub fn set_k56(&mut self, on: bool) {
        let bits = (self.k56_bits() & !1) | u32::from(on);
        let _ = self.at.regs.set(K56_REGISTER, bits);
    }

    /// S71 as a number: bit 0 offers K56flex, bit 1 accepts version 1.
    fn k56_bits(&self) -> u32 {
        u32::from(self.at.regs.get(K56_REGISTER).unwrap_or(0))
    }

    /// Whether S71 offers K56flex as a server.
    pub fn k56(&self) -> bool {
        self.k56_bits() & 1 != 0
    }

    /// Whether S71 accepts a caller that selects K56flex version 1 alone.
    pub fn k56_version_1(&self) -> bool {
        self.k56_bits() & 2 != 0
    }

    /// Whether S71 sends the 7-octet CL that SM56 and D-Modem use, in place
    /// of the real server's (see `datapump::k56::ns::capabilities`). That
    /// one offers version 1 alone, and accepts it.
    pub fn k56_short_cl(&self) -> bool {
        self.k56_bits() & 4 != 0
    }

    /// Whether this end dials as a K56flex client: calling with S71 bit 3
    /// set and `+MS=V34`, `V90` or `V92`, on a mu-law line. V.8 bis answers
    /// a K56flex server's CL by selecting K56flex; any other answerer gets
    /// what it would without the bit.
    fn dials_k56(&self) -> bool {
        let carrier = self.at.modulation.carrier.as_str();
        let named = carrier == "K56" || (self.k56_client() && matches!(carrier, "V34" | "V90" | "V92"));
        named && self.role == Role::Calling && !self.network_a_law
    }

    /// Whether S71 dials as a K56flex client: bit 3.
    pub fn k56_client(&self) -> bool {
        self.k56_bits() & 8 != 0
    }

    /// Dial as a K56flex client from the next call on, or not: S71 bit 3.
    /// The other bits are left as they are.
    pub fn set_k56_client(&mut self, on: bool) {
        let bits = (self.k56_bits() & !8) | (u32::from(on) << 3);
        let _ = self.at.regs.set(K56_REGISTER, bits);
    }

    /// Whether this end dials as a U.S. Robotics x2 client: calling with
    /// `+MS=X2`, or with S70 bit 1 set and `+MS=V34`, `V90` or `V92`, on a
    /// mu-law line. V.8 then offers V.34 and no PCM, as a Courier without
    /// its V.90 upgrade does, and phase 2 sends the x2 marker to a server
    /// whose INFO0a shows x2. Any other answerer gets V.34.
    fn dials_x2(&self) -> bool {
        let carrier = self.ordinary_carrier();
        let by_s70 = self.x2_client() && matches!(carrier, "V34" | "V90" | "V92");
        (carrier == "X2" || by_s70) && self.role == Role::Calling && !self.network_a_law
    }

    /// S70 as a number: bit 0 serves x2, bit 1 dials as an x2 client.
    fn x2_bits(&self) -> u32 {
        u32::from(self.at.regs.get(X2_REGISTER).unwrap_or(0))
    }

    /// Offer x2 from the next call on, or not: S70 bit 0 (see
    /// [`Self::serves_x2`]). Bit 1 is left as it is.
    pub fn set_x2(&mut self, on: bool) {
        let bits = (self.x2_bits() & !1) | u32::from(on);
        let _ = self.at.regs.set(X2_REGISTER, bits);
    }

    /// Whether S70 offers x2 as a server.
    pub fn x2(&self) -> bool {
        self.x2_bits() & 1 != 0
    }

    /// Dial as an x2 client from the next call on, or not: S70 bit 1 (see
    /// [`Self::dials_x2`]). Bit 0 is left as it is.
    pub fn set_x2_client(&mut self, on: bool) {
        let bits = (self.x2_bits() & !2) | (u32::from(on) << 1);
        let _ = self.at.regs.set(X2_REGISTER, bits);
    }

    /// Whether S70 dials as an x2 client.
    pub fn x2_client(&self) -> bool {
        self.x2_bits() & 2 != 0
    }

    /// Enable the V.34 auxiliary channel in this end's MP from the next call
    /// on, or not: S75. The channel is used when the far end's MP enables it
    /// too (V.34 8.3).
    pub fn set_v34_auxiliary(&mut self, on: bool) {
        let _ = self.at.regs.set(V34_AUXILIARY_REGISTER, u32::from(on));
    }

    /// Whether S75 enables the V.34 auxiliary channel.
    pub fn v34_auxiliary_enabled(&self) -> bool {
        self.at.regs.get(V34_AUXILIARY_REGISTER) == Ok(1)
    }

    /// Let a V.34 call change its own receive rate and transmit level by the
    /// far end's link reports from the next call on, or not: S76.
    pub fn set_v34_automatic(&mut self, on: bool) {
        let _ = self.at.regs.set(V34_AUTOMATIC_REGISTER, u32::from(on));
    }

    /// This end's last V.34 link report, and the far end's while it comes:
    /// how each end receives the other (see `datapump::v34::link`).
    pub fn v34_link_reports(&self) -> Option<(v34::link::LinkReport, Option<v34::link::LinkReport>)> {
        match self.pump.as_ref() {
            Some(Pump::V34(m)) => m.link_report().map(|ours| (ours, m.far_report())),
            _ => None,
        }
    }

    /// The automatic actions this V.34 call's link reports have led to, and
    /// the last.
    pub fn v34_automatic_actions(&self) -> (u32, Option<v34::training::Action>) {
        match self.pump.as_ref() {
            Some(Pump::V34(m)) => m.automatic_actions(),
            _ => (0, None),
        }
    }

    /// The power reduction this V.34 call's transmitter makes now, in dB:
    /// what phase 2 settled, or a level action since.
    pub fn v34_transmit_reduction(&self) -> u8 {
        match self.pump.as_ref() {
            Some(Pump::V34(m)) => m.training().map_or(0, |t| t.transmit_reduction()),
            _ => 0,
        }
    }

    /// Whether this V.34 call's data mode carries the auxiliary channel.
    pub fn v34_auxiliary(&self) -> bool {
        matches!(self.pump.as_ref(), Some(Pump::V34(m)) if m.has_auxiliary())
    }

    /// Bytes for the V.34 auxiliary channel: a side channel of 20 bytes a
    /// second beside the data, apart from error control and the DTE. Dropped
    /// when the call is not V.34 or not yet in phases 3 and 4.
    pub fn send_v34_auxiliary(&mut self, bytes: &[u8]) {
        if let Some(Pump::V34(m)) = self.pump.as_mut() {
            m.send_auxiliary_bytes(bytes);
        }
    }

    /// The far end's V.34 auxiliary channel bytes, taken.
    pub fn take_v34_auxiliary(&mut self) -> Vec<u8> {
        match self.pump.as_mut() {
            Some(Pump::V34(m)) => m.take_auxiliary_bytes(),
            _ => Vec::new(),
        }
    }

    fn server_info0d(&self) -> datapump::v34::info::Info0d {
        datapump::v34::info::Info0d { a_law: self.network_a_law, ..v90::server::ours() }
    }

    pub fn take_network_levels(&mut self) -> Option<Vec<f64>> {
        if self.network_exact {
            Some(std::mem::take(&mut self.network_levels))
        } else {
            self.network_levels.clear();
            None
        }
    }

    /// What a line that carries G.711 itself received, at the network's
    /// 8000 Hz, for the samples about to be stepped: the other direction of
    /// [`Self::take_network_levels`], and kept only while the V.90 or V.92
    /// digital modem has the line. Call it before stepping the block the
    /// levels belong to.
    /// Say which G.711 law the line is in: A-law if `a_law`, mu-law
    /// otherwise, which is what a line that has not said is taken to be.
    ///
    /// A V.90 or V.92 digital modem sends the law's own levels and says
    /// which law in INFO0d, and the analogue modem builds its ladder from
    /// that. Told mu-law on an A-law call it sends levels that are not on
    /// the line's ladder at all; each is moved to the nearest that is, and
    /// the call comes up at the bottom of its rates. It takes effect at
    /// the next call, which is when the digital modem is made.
    pub fn set_network_a_law(&mut self, a_law: bool) {
        self.network_a_law = a_law;
    }

    pub fn give_network_levels(&mut self, levels: &[f64]) {
        match self.pump.as_mut() {
            Some(Pump::V90Server(m)) => m.give_exact(levels),
            // V.91 reads nothing but codewords: the network's own levels.
            Some(Pump::V91(m)) => m.give_exact(levels),
            _ => {}
        }
    }

    /// Advance the line by one sample, returning the sample to transmit.
    pub fn step(&mut self, line: f64) -> f64 {
        if self.varc.is_some() {
            // A V.ARC call is not on this line at all. See `varc_step`.
            return 0.0;
        }
        self.network_exact = false;
        self.elapsed_samples += 1.0;
        self.call_samples += 1;
        let ms = 1000.0 / self.fs;
        if self.elapsed_samples * ms >= 1.0 {
            let whole = (self.elapsed_samples * ms) as u32;
            self.elapsed_samples -= f64::from(whole) / ms;
            self.tick(whole);
        }

        if self.dialling.is_some() {
            // The number goes out first. The call starts when it is done.
            let out = self.dtmf_out.step();
            if self.dtmf_out.idle() {
                self.dialling = None;
                self.place_call(Role::Calling);
            }
            return out;
        }
        if self.state == State::Command && !self.off_hook() {
            // No call: listen for DTMF, and send the keys pressed by hand.
            if let Some(key) = self.dtmf_ear.feed(line) {
                self.dtmf_heard.push(key);
            }
            return self.dtmf_out.step();
        }

        if self.fax.is_some() {
            return self.carry_fax(line);
        }

        if self.hst.is_some() {
            return self.carry_hst(line);
        }

        if self.pre_v8_ear.is_some()
            && let Some(answer) = self.hear_pre_v8(line)
        {
            // V.32bis Annex A: an answerer from before V.8, known by what it
            // said. Its own modulation, at once.
            self.line_notes.push(format!("automode: heard {}, and no V.8", answer.name()));
            self.pre_v8_ear = None;
            self.bis = None;
            self.negotiation = None;
            self.pump = None;
            self.forced_carrier = Some(answer.carrier());
            self.start_pump(None);
            return 0.0;
        }

        if self.bis.is_some() {
            return self.select_mode(line);
        }

        if self.negotiation.is_some() {
            return self.negotiate(line);
        }

        let Some(pump) = self.pump.as_mut() else {
            return 0.0;
        };
        let out = pump.step(line);
        if let Pump::V90(m) = pump {
            // Taken on the sample that made them, and kept here, so that a
            // pump put away on this same sample still has its last lines told.
            self.line_notes.extend(m.take_notes());
            if m.far_end_silent() && self.quick.is_some() {
                self.rescue_quick_connect();
                return out;
            }
        }
        if let Pump::K56(m) = pump {
            self.line_notes.extend(m.take_notes());
        }
        if let Pump::V91(m) = pump {
            // Codewords both ways, as V.90's digital modem sends them.
            m.take_exact(&mut self.network_levels);
            self.network_exact = true;
        }
        if let Pump::V90Server(m) = pump {
            // The server's V.92 Phases 3 and 4 tell their steps the same way.
            self.line_notes.extend(m.modem_mut().take_notes());
            m.take_exact(&mut self.network_levels);
            self.network_exact = true;
            if m.modem().quick_gave_up() {
                // 9.2.4.3/V.92: "If TONEq is not detected during the 2 s
                // following transmission of QCA1d, the digital modem shall
                // transmit ANSam and proceed according to ITU-T V.8."
                self.line_notes.push("V.92 quick connect: no TONEq; ANSam and V.8".to_owned());
                self.pump = None;
                self.quick = None;
                self.declared_lapm = false;
                self.pcm_role = None;
                self.v91 = false;
                self.negotiation = self.v8_end().map(v8line::Modem::resuming_at_ansam);
                return out;
            }
        }

        if self.offering.is_some() && self.next_offer() {
            return out;
        }

        self.follow_hold();

        match self.state {
            State::Handshaking => self.advance_handshake(),
            State::Data | State::OnlineCommand => {
                self.watch_for_retrain();
                self.carry_data();
            }
            State::Command => {}
        }
        out
    }

    /// The V.ARC modulation a call is being placed or carried with, if one
    /// is: the sign that whatever owns the sound card should open it as it
    /// is, both channels at its own rate, and step [`Self::varc_step`]
    /// rather than [`Self::step`] until this says otherwise.
    pub fn varc_wanted(&self) -> Option<VarcMode> {
        self.varc.as_ref().map(|call| call.mode)
    }

    /// Points for a V.ARC call's symbol diagram: what its receiver has
    /// sliced since this was last asked, scaled so that the grid fits a box
    /// of one each way. The single-carrier QAM mode's are its symbols; the
    /// multicarrier mode's are the carriers of its commonest loading; the
    /// baseband mode's are each level against the one before. Nothing on a
    /// call whose samples are the data, which has no symbols.
    ///
    /// [`Self::shape`] and [`Self::states`] say what grid they are on.
    pub fn varc_points(&mut self) -> Vec<(f64, f64)> {
        let Some(call) = self.varc.as_mut() else { return Vec::new() };
        let (points, bits) = call.take_points();
        if !points.is_empty() {
            self.varc_bits = bits;
        }
        points
    }

    /// What a V.ARC call's stream is compressed with, sending and then
    /// receiving -- `"none"` until the two ends have agreed -- and the
    /// octets before and after each way: written and sent, delivered and
    /// received. `None` on any other call.
    pub fn varc_compression(&self) -> Option<(&'static str, &'static str, [u64; 4])> {
        let ((out, back), counts) = self.varc.as_ref()?.compression()?;
        Some((::varc::squeeze::name(out), ::varc::squeeze::name(back), counts))
    }

    /// When the echo canceller of the next call works, by `+ECAN`.
    pub fn echo_use(&self) -> dsp::EchoUse {
        match self.at.config.echo_canceller {
            (0, _) => dsp::EchoUse::Never,
            (1, floor) => dsp::EchoUse::Above(f64::from(floor)),
            _ => dsp::EchoUse::Always,
        }
    }

    /// Whether the echo canceller of this call is at rest: switched off by
    /// `+ECAN=0`, or the echo was found below the floor. `None` on a call
    /// with no canceller.
    pub fn echo_resting(&self) -> Option<bool> {
        match self.pump.as_ref()? {
            Pump::V34(m) => Some(m.echo_resting()),
            Pump::V32(m) => Some(m.echo_resting()),
            Pump::V26ter(m) => Some(m.echo_resting()),
            _ => None,
        }
    }

    /// What a V.ARC call may compress its stream with, by `+VARCZ`, `+DS`
    /// and `+DS44`, as `varc::squeeze`'s bits.
    fn varc_compressors(&self) -> u8 {
        use ::varc::squeeze::{LZ, V42BIS, V44};
        let level = self.at.config.varc_z;
        let mut can = 0;
        if level >= 1 && self.at.compression.wanted() {
            can |= V42BIS;
        }
        if level >= 1 && self.at.v44.wanted() {
            can |= V44;
        }
        if level >= 2 {
            can |= LZ;
        }
        can
    }

    /// The Reed-Solomon code a V.ARC call is receiving with, (n, k): octets
    /// a codeword and how many of them are data. It follows the table, which
    /// the two ends change as the line is measured. `None` on any other
    /// call, and before anything is heard.
    pub fn varc_code(&self) -> Option<(usize, usize)> {
        self.varc.as_ref().and_then(varc::Call::code)
    }

    /// What the far end of a V.ARC call says it hears of this end, and how
    /// many decibels this end has turned itself down because of it. Each
    /// end measures what arrives, a second at a time, and tells the other:
    /// the level, the largest sample, how many samples were at full scale,
    /// and the signal to noise at its slicer. `None` until it has.
    pub fn varc_far_end(&self) -> Option<(::varc::link::Report, f64)> {
        self.varc.as_ref().and_then(varc::Call::far_end)
    }

    /// On a V.ARC call that hears its own echo: how far down each channel's
    /// canceller has taken it, in decibels, and how far round the line it
    /// found it, in samples. Empty on any other call, and once this end has
    /// had the line to itself and heard no echo.
    pub fn varc_echo(&self) -> Vec<(f64, Option<usize>)> {
        self.varc.as_ref().map_or_else(Vec::new, varc::Call::echo)
    }

    /// A V.ARC call's band, carrier by carrier, on the first channel that
    /// hears anything: frequency, signal to noise in decibels, and the bits
    /// the far end is putting there. One entry for the single-carrier
    /// modes. Empty on any other call.
    pub fn varc_carriers(&self) -> Vec<(f64, f64, u8)> {
        self.varc.as_ref().map_or_else(Vec::new, varc::Call::carriers)
    }

    /// A two-wire V.ARC call's echo as the canceller has learned it: what
    /// comes back for one sample sent, over the few milliseconds the
    /// canceller covers. Empty on any other call.
    pub fn varc_echo_response(&self) -> Vec<f64> {
        self.varc.as_ref().map_or_else(Vec::new, varc::Call::echo_response)
    }

    /// Why the last call could not be run on this line at all, once: a
    /// two-wire call on two sound cards, a mode that wants a rate the card
    /// is not running at. The terminal only ever sees `NO CARRIER`, so
    /// whatever shows the line to a person should show this as well.
    pub fn take_call_refused(&mut self) -> Option<String> {
        self.call_refused.take()
    }

    /// A V.ARC call's handshake as it is heard: each bit of the far end's,
    /// one for a carrier that stayed as it was and minus one for a carrier
    /// that turned over, eight to a bit, since this was last asked. Empty
    /// once the handshake is over.
    pub fn varc_symbols(&mut self) -> Vec<f64> {
        self.varc.as_mut().map_or_else(Vec::new, varc::Call::take_symbols)
    }

    /// Signal to noise at a V.ARC call's slicer, in decibels: a symbol's
    /// energy against the noise under it, over the band in use. `None` on
    /// any other call and until the line has been measured.
    pub fn varc_snr_db(&self) -> Option<f64> {
        self.varc.as_ref().and_then(varc::Call::best_snr_db)
    }

    /// The baud each direction of a single-carrier V.ARC call runs at: what
    /// this end hears, then what it sends. Noughts on any other call.
    pub fn varc_bauds(&self) -> (u32, u32) {
        self.varc.as_ref().map_or((0, 0), varc::Call::bauds)
    }

    /// How many times slowed each direction of a V.ARC call is running:
    /// what this end hears, then what it sends. One and one on a line that
    /// carries the modulation as it was made; more where an end could not
    /// hear the other and asked for it slower.
    pub fn varc_slowed(&self) -> (u32, u32) {
        self.varc.as_ref().map_or((1, 1), varc::Call::slowed)
    }

    /// Tell a V.ARC call that its line carries samples exactly as sent: a
    /// SIP call that agreed on linear PCM. It then starts with no
    /// modulation at all, the samples being the data, and gives that up for
    /// the multicarrier mode only if the line turns out not to be exact.
    pub fn varc_exact_line(&mut self, exact: bool) {
        if let Some(call) = self.varc.as_mut() {
            call.exact_line(exact);
        }
    }

    /// Tell a V.ARC call that its line is a call in G.711, A-law if `a_law`
    /// and mu-law otherwise, or with `None` that it is not. On such a call
    /// the multicarrier mode starts with no modulation, the codewords being
    /// the data, and if they turn out not to arrive as sent it carries on
    /// as the multicarrier modulation at the 8 kHz of the call. The
    /// single-carrier modes run as themselves.
    pub fn varc_codeword_line(&mut self, a_law: Option<bool>) {
        if let Some(call) = self.varc.as_mut() {
            call.codeword_line(a_law.map(|a| if a { datapump::v90::ucode::Law::A } else { datapump::v90::ucode::Law::Mu }));
        }
    }

    /// What a V.ARC call's survey of the whole of a wide line found: the
    /// gain, the noise and the signal to noise at each of its tones.
    pub fn varc_survey(&self) -> Option<&::varc::survey::Surveyed> {
        self.varc.as_ref().and_then(varc::Call::surveyed)
    }

    /// The state of a V.ARC call's channels in one line, for a trace.
    pub fn varc_trace(&self) -> String {
        self.varc.as_ref().map_or_else(String::new, varc::Call::trace)
    }

    /// One frame of a V.ARC call: a sample of each channel as the sound
    /// card heard it, at the card's own rate `fs`, and a sample of each to
    /// send. Silence out when there is no V.ARC call.
    pub fn varc_step(&mut self, fs: f64, input: &[f64], output: &mut [f64]) {
        self.varc_hear(fs, fs, input);
        self.varc_say(output);
    }

    /// One frame of a line that is a sound card as it is, at its own rate
    /// `fs`, whatever the call is doing: for whatever has only such a line
    /// and no line at the rate of this modem. A V.ARC call is stepped as
    /// [`Self::varc_step`] steps it. Before that, while the call is in V.8,
    /// the card is cut down to the rate of this modem: see
    /// [`Self::wide_hear`].
    pub fn wide_step(&mut self, fs: f64, input: &[f64], output: &mut [f64]) {
        self.wide_hear(fs, fs, input);
        self.wide_say(output);
    }

    /// One frame heard on a sound card as it is; see [`Self::wide_step`]
    /// and, for the two rates, [`Self::varc_hear`].
    ///
    /// V.8 runs at the rate of this modem and nothing in it is above
    /// 2225 Hz. So until the call is a V.ARC one the frames heard are
    /// averaged down to that rate, over all channels, and each sample the
    /// modem then says is held on every channel until the next. That is
    /// crude, and it is enough for tones.
    pub fn wide_hear(&mut self, fs: f64, fs_out: f64, input: &[f64]) {
        if self.varc.is_some() {
            self.narrow = Narrow::default();
            self.varc_hear(fs, fs_out, input);
            return;
        }
        self.narrow.sum += input.iter().sum::<f64>() / input.len().max(1) as f64;
        self.narrow.count += 1.0;
        self.narrow.owed += self.fs;
        // More than once a frame on a card slower than the modem.
        let heard = self.narrow.sum / self.narrow.count;
        while self.narrow.owed >= fs && self.varc.is_none() {
            self.narrow.owed -= fs;
            self.narrow.sum = 0.0;
            self.narrow.count = 0.0;
            self.narrow.said = self.step(heard);
        }
    }

    /// One frame to send on a sound card as it is; see [`Self::wide_step`].
    pub fn wide_say(&mut self, output: &mut [f64]) {
        if self.varc.is_some() {
            self.varc_say(output);
        } else {
            output.fill(self.narrow.said);
        }
    }

    /// One frame of a V.ARC call to send, for a sound card whose two
    /// directions are stepped apart; see [`Self::varc_hear`]. Silence when
    /// there is no V.ARC call.
    pub fn varc_say(&mut self, output: &mut [f64]) {
        output.fill(0.0);
        if let Some(call) = self.varc.as_mut() {
            call.speak(output);
        }
    }

    /// One frame of a V.ARC call as it was heard, at `fs`, by an end that
    /// sends at `fs_out`. For a line made of two sound devices that do not
    /// run at the same rate: each direction is then a line of its own, at
    /// its own rate, and what is sent is asked for with [`Self::varc_say`]
    /// as fast as the sending device takes it. The call's clock is the
    /// frames heard.
    pub fn varc_hear(&mut self, fs: f64, fs_out: f64, input: &[f64]) {
        let Some(call) = self.varc.as_mut() else { return };
        let look = match call.hear(fs, fs_out, input) {
            Ok(look) => look,
            Err(why) => {
                // The terminal is told NO CARRIER and nothing else, so the
                // reason is kept where whoever runs the line can ask for it.
                self.call_refused = Some(why.clone());
                self.line_notes.push(why);
                self.end_call(Ended::CarrierLost);
                return;
            }
        };
        self.varc_owed_ms += 1000.0 / fs;
        if !look {
            return;
        }
        self.line_notes.extend(call.take_notes());
        let phase = call.phase();
        if phase != self.varc_said {
            self.varc_said = phase;
            let snr: Vec<String> = call.snr_db().iter().filter(|s| **s > 0.0).map(|s| format!("{s:.1} dB")).collect();
            let with = if snr.is_empty() { String::new() } else { format!(" ({})", snr.join(", ")) };
            self.line_notes.push(format!("{phase}{with}"));
        }

        if self.varc_owed_ms >= 1.0 {
            let whole = self.varc_owed_ms as u32;
            self.varc_owed_ms -= f64::from(whole);
            self.tick(whole);
        }
        let Some(call) = self.varc.as_mut() else { return };
        match self.state {
            State::Handshaking => {
                if call.ready() {
                    let (rx, tx) = call.rates();
                    let (loaded, of) = call.channels();
                    self.rate = rx;
                    self.transmit_rate = tx;
                    self.state = State::Data;
                    self.escape.reset();
                    self.line_notes.push(format!(
                        "{}: {rx} bit/s arriving, {tx} going, on {loaded} of {of} channels",
                        call.mode.name()
                    ));
                    // The rate, as every CONNECT here carries it, and what
                    // kind of connection it is: nothing else in the result
                    // says that this one is no Recommendation's.
                    let code = if self.at.config.x == 0 {
                        ResultCode::Connect
                    } else {
                        ResultCode::ConnectText(format!("{rx}/VARC"))
                    };
                    self.at.emit(code);
                } else if self.since_dial_ms > VARC_WAIT_MS {
                    self.end_call(Ended::NoAnswer);
                }
            }
            State::Data | State::OnlineCommand => {
                // Retransmission is the station's, so there is no V.42 over
                // the top and the terminal's octets go as they are. Not
                // without limit: what the terminal offers faster than the
                // line carries is held here, where `queued` can see it.
                if !self.outbound.is_empty() && call.pending() < VARC_BACKLOG {
                    call.write(&self.outbound);
                    self.outbound.clear();
                }
                self.recovered.extend(call.read());
                // The tables are remade when the line changes, and the
                // rates with them.
                let (rx, tx) = call.rates();
                if rx > 0 && tx > 0 {
                    self.rate = rx;
                    self.transmit_rate = tx;
                }
                if call.compression_broke() {
                    // What arrives can no longer be turned back into what
                    // was written, and nothing after it can be either.
                    self.line_notes.push("V.ARC: the far end's compressed stream stopped making sense".to_owned());
                    self.end_call(Ended::CarrierLost);
                } else if call.deaf_seconds() > VARC_DEAF_SECONDS {
                    self.end_call(Ended::CarrierLost);
                }
            }
            State::Command => {}
        }
    }

    /// Time passing, which drives the escape guard and V.42's timers.
    pub fn tick(&mut self, ms: u32) {
        // Four times a second is often enough for a panel, and the pump's
        // accessors are not free.
        self.rows_due = self.rows_due.saturating_sub(ms);
        if self.rows_due == 0 {
            self.rows_due = 250;
            if let Some(pump) = self.pump.as_ref() {
                let rows = handshake_rows(pump);
                if !rows.is_empty() {
                    self.handshake_rows = rows;
                }
            }
            // Error control's damaged frames, for the V.34 link reports.
            let damaged = self.ec.as_ref().map_or(0, |ec| ec.damaged_frames());
            if let Some(Pump::V34(m)) = self.pump.as_mut() {
                m.set_link_frame_errors(damaged);
            }
        }
        if self.state == State::Handshaking {
            self.since_dial_ms = self.since_dial_ms.saturating_add(ms);
        }
        // `+PMH` and `+PMHT` can change at any time, and the next request is
        // answered by what they say then.
        let policy = self.hold_policy();
        if let Some(pump) = self.pump.as_mut() {
            pump.set_hold_policy(policy);
        }
        // V.42's clocks stop while the line is being rebuilt under them.
        //
        // On a link that is up a retrain is nothing: T401 expires on whatever
        // was in flight and it is sent again, which is what the timer is for.
        // On a link that is still being established it is fatal. N400 counts
        // attempts at a SABME rather than seconds of silence, and a retrain
        // supplies silence for as long as it takes -- so the attempts are
        // spent on a line that is not there, N400 runs out, and 7.2.1's answer
        // to a far end that will not do error control is applied to a far end
        // that was never asked.
        //
        // That is how one call ended up in start-stop characters with a far
        // end that had said LAPM in V.8 before any data carrier existed: it
        // connected, spent its second of XID hearing nothing, began protocol
        // establishment, and retrained 400 ms later. Every SABME after that
        // went into the retrain. The terminal then got every noise byte on the
        // line, which is what error control is for keeping off it.
        //
        // Nothing is lost by stopping: `drain` still runs, so anything that
        // does arrive is still delivered. Only the clocks are held.
        let retraining = self.pump.as_ref().is_some_and(|p| {
            matches!(p.status(), Progress::Retraining)
        });
        if let Some(ec) = self.ec.as_mut() {
            ec.tick(if retraining { 0 } else { ms });
        }
        if self.state == State::Data && self.escape.idle(ms, &self.at.regs) {
            // V.250 6.1.4: the sequence is only an escape if it is surrounded
            // by quiet, which is what keeps a file containing three plusses
            // from dropping the call carrying it.
            self.state = State::OnlineCommand;
            self.at.emit(ResultCode::Ok);
        }
    }

    fn advance_handshake(&mut self) {
        // The pump connecting is not the handshake ending. The detection phase
        // and the XID exchange run on top of it, and V.250 6.5.5 has the
        // terminal told what was negotiated before it is told it has connected
        // -- so until the CONNECT goes out this is still handshaking. Which is
        // also the honest answer to what a character typed into that gap
        // means: 5.6.1's instruction to give up on the call, because from the
        // terminal's side there is not yet a call.
        // Whether this call is supposed to have error control at all. An
        // answering modem that has been told not to (`AT\N0`) still owes the
        // caller its Answerer Detection Pattern, so "answering" counts as a
        // reason on its own.
        let wants_ec = (self.want_error_control || self.role == Role::Answering)
            && !self.pump.as_ref().is_some_and(Pump::without_error_control);
        // Announced but no stack yet: the CONNECT went out before the pump
        // reported connected, and returning here would skip the arm below that
        // builds the error-control stack. A V.92 call does exactly that -- its
        // CONNECT comes from the connect announcement while phase 4 is still
        // running -- and the stack then never existed at all: the line carried
        // nothing but mark, the far end repeated its ODP until the call ended,
        // and no amount of fixing the demodulator could have helped.
        if self.announce.is_some() && !(self.ec.is_none() && wants_ec) {
            // The line can change its rates in that gap. A V.34 far end
            // renegotiated a second after data mode began in
            // live-1789546478, while the detection phase was still running,
            // and this end went on reporting the rate it had before.
            if let Some(Progress::Connected { receive, transmit }) = self.pump.as_ref().map(Pump::status)
                && (receive, transmit) != (self.rate, self.transmit_rate)
            {
                self.rate = receive;
                self.transmit_rate = transmit;
                self.announce = Some(receive);
                if let Some(m) = self.pump.as_ref().and_then(Pump::v34) {
                    self.v34_report = Some(V34Report::of(m));
                }
            }
            self.carry_data();
            return;
        }
        // Read out and let go of it: the connected arm needs the pump back
        // mutably, to throw away what it heard while it was training.
        let Some(status) = self.pump.as_ref().map(Pump::status) else { return };
        match status {
            // A retrain cannot happen before the call is up, so during the
            // handshake it means nothing.
            Progress::Negotiating | Progress::Retraining => {}
            Progress::Connected { receive: rate, transmit } => {
                if std::env::var_os("V92_EC_TRACE").is_some() {
                    eprintln!(
                        "V92EC connected arm at {:.2}s, announce={} ec={} wants_ec={}",
                        self.call_samples as f64 / self.fs,
                        self.announce.is_some(),
                        self.ec.is_some(),
                        wants_ec
                    );
                }
                self.rate = rate;
                self.transmit_rate = transmit;
                if let Some(m) = self.pump.as_ref().and_then(Pump::v34) {
                    self.v34_report = Some(V34Report::of(m));
                }
                // What a V.92 call that got this far has taught, for the
                // next call to the same place (V.92 1 j).
                if let Some(Pump::V90(m)) = self.pump.as_ref()
                    && self.ordinary_carrier() == "V92"
                    && m.is_v90()
                {
                    let p2 = m.v34().phase2();
                    self.learned = Some(Recognized {
                        uqts: self.quick_memo.map_or(datapump::v92::memo::DEFAULT_UQTS, |memo| memo.uqts),
                        a_law: p2.far_info0d().is_some_and(|d| d.a_law),
                        round_trip_ms: m.round_trip().map_or(0, |s| (s * 1000.0).round() as u32),
                        pcm_upstream: m.is_v92(),
                    });
                    if let (Some(memos), Some(number), Some(memo)) =
                        (self.memos.as_mut(), self.dialled.as_ref(), self.learned)
                        && self.role == Role::Calling
                    {
                        memos.put(number, memo);
                    }
                }
                // Everything the receiver made of the handshake is thrown
                // away. A demodulator that has not finished training still
                // hands up bits, and by the time it has there are thousands
                // of them waiting -- all of them noise, and all of them about
                // to be handed to a detection phase that has just this moment
                // been created.
                //
                // V.42 7.2.1.2 starts that phase "when circuits RFS and RSD go
                // ON, indicating a successful connection between the signal
                // converters", which is now. What came before is not part of
                // it, and reading it as though it were is how a real call
                // found the pattern for "no error control" in its own training
                // garbage and went transparent against a modem that was
                // establishing LAPM.
                if let Some(pump) = self.pump.as_mut() {
                    pump.take_bits();
                }
                // Bell 103 is asynchronous all the way down: its line format
                // *is* start-stop framing, and its receiver finds the frames
                // by re-synchronising on each start bit rather than by holding
                // a bit clock. V.42 wants a synchronous bit pipe underneath it
                // and would hand this one HDLC, which the framer would take
                // apart into characters that were never there. So error
                // control is off at 300 bit/s -- which is also how anyone ever
                // dialled a board at 300 bit/s.
                let framed = self.pump.as_ref().is_some_and(Pump::without_error_control);
                // An answering modem with error control turned off still owes
                // the caller an answer. 7.2.1.3 requires the answerer, on
                // seeing the ODP, to "immediately send one of the Answerer
                // Detection Patterns defined in Table 3 at least ten times",
                // and Table 3 has one for exactly this: `E` and NUL, "no
                // error-correcting protocol desired".
                //
                // Saying nothing works, because the caller times out. It costs
                // it three quarters of a second, and it costs anyone looking
                // at why a call has no error control the difference between a
                // far end that declined and one that was not listening.
                let answering = self.role == Role::Answering;
                if (self.want_error_control || answering) && !framed {
                    let role = match self.role {
                        Role::Calling => EcRole::Originator,
                        Role::Answering => EcRole::Answerer,
                    };
                    // The timer that decides how long a silence is worth
                    // waiting through, sized to the rate the silence is on
                    // (V.42 Appendix IV).
                    //
                    // The slower of the two directions where they differ. The
                    // appendix's sum has a term at each rate -- the frame
                    // going out and the acknowledgement coming back -- and a
                    // timer sized to the faster one expires while the slower
                    // is still legitimately in progress.
                    //
                    // And the line's own length, where the start-up measured
                    // it. That is the rest of the sum, and on a call carried
                    // over a SIP trunk it is the larger part: V.34 put one at
                    // 1125 ms, T401 came to 1.04 s without it, and every
                    // SABME on that line went out twice.
                    let slower = rate.min(transmit);
                    let round_trip = self.pump.as_ref().and_then(Pump::round_trip_ms);
                    let params = Params {
                        t401_ms: match round_trip {
                            Some(ms) => ec::lapm::t401_for_line(slower, ms),
                            None => ec::lapm::t401_for(slower),
                        },
                        ..Params::default()
                    };
                    let mut stack = Stack::new(role, params);
                    if let Some(ms) = round_trip {
                        stack = stack.over_a_round_trip(ms);
                    }
                    // V.92's data modes do not start together, so its
                    // answerer waits longer for the originator's pattern;
                    // every other call keeps V.42's one T400.
                    if matches!(self.pump.as_ref(), Some(Pump::V90Server(m)) if m.modem().is_v92()) {
                        stack = stack.waiting_for_a_late_far_end();
                    }
                    if !self.want_error_control {
                        stack = stack.declining();
                    }
                    if self.declared_lapm {
                        stack = stack.declared_lapm();
                    }
                    // V.250 Table 20, `<orig_rqst>` of 2: "initiate V.42
                    // without Detection Phase. If ITU-T Rec. V.8 is in use,
                    // this is a request to disable V.42 Detection Phase".
                    if !self.at.error_control.detect() {
                        stack = stack.without_detection();
                    } else if self.want_error_control && self.quick.is_some_and(|q| q.lapm) {
                        // V.92 9.2.5: "If both modems have indicated LAPM
                        // capability, the V.42 ODP/ADP exchange shall be
                        // bypassed" -- P in the QC and in the QCA. The
                        // originator goes straight to its XID; the answerer
                        // stops waiting for an ODP, and still answers one
                        // that comes.
                        stack = match role {
                            EcRole::Originator => stack.without_detection(),
                            EcRole::Answerer => stack.bypassing_detection(),
                        };
                    }
                    // Offer compression in both directions and let the far end
                    // decide. What runs is the intersection, so offering more
                    // than the far end can do costs nothing.
                    let c = self.at.compression;
                    let v44 = self.at.v44;
                    if c.wanted() || v44.wanted() {
                        stack.offer_compression(Compression::Both);
                        // Each is offered only if its own command asked for it.
                        // Both offered, V.44 runs wherever the far end has it.
                        if !c.wanted() {
                            stack.without_v42bis();
                        }
                        if v44.wanted() {
                            let each = |i: usize| ec::v44::Params {
                                n2: [v44.max_codewords.0, v44.max_codewords.1][i],
                                n7: [v44.max_string.0, v44.max_string.1][i],
                                n8: [v44.max_history.0, v44.max_history.1][i],
                            };
                            stack.offer_v44_limits(each(0), each(1));
                        } else {
                            stack.without_v44();
                        }
                        // V.250 Table 27: `<max_dict>` and `<max_string>` are
                        // the terminal's ceilings on V.42bis P1 and P2, "based
                        // on its knowledge of the nature of the data to be
                        // transmitted". 6.4 then takes the lower of the two
                        // ends' proposals, so these are ceilings twice over.
                        stack.offer_dictionary(c.max_dict, c.max_string);
                    }
                    // V.42's alternative procedure, MNP, where the terminal
                    // asked for it (V.250 Table 20, `\N`, `&Q`). Last, since
                    // MNP only starts the call at once in place of V.42.
                    let when = match self.at.error_control.alternative(answering) {
                        at::Alternative::Never => ec::stack::AltUse::Never,
                        at::Alternative::Fallback => ec::stack::AltUse::Fallback,
                        at::Alternative::Only => ec::stack::AltUse::Only,
                    };
                    if when != ec::stack::AltUse::Never && self.want_error_control {
                        let offer = ec::alt::Offer { class: self.at.mnp_class, mnp5: self.at.mnp5, ..ec::alt::Offer::default() };
                        stack = stack.with_alternative(when, offer);
                    }
                    if std::env::var_os("V92_EC_TRACE").is_some() {
                        eprintln!("V92EC created at {:.2}s", self.call_samples as f64 / self.fs);
                    }
                    self.ec = Some(stack);
                }
                // Held rather than sent. What goes out first is the report
                // of what was negotiated, and that is not known yet.
                self.announce = Some(rate);
                self.announce_connect();
            }
            Progress::Failed => {
                if let Some(m) = self.pump.as_ref().and_then(Pump::v34) {
                    // Not a call that never answered: one that answered, got
                    // through as much of V.34 as there is, and stopped. What it
                    // learned is the point of having placed it.
                    self.v34_report = Some(V34Report::of(m));
                    self.end_call(Ended::CarrierLost);
                } else {
                    self.end_call(Ended::NoAnswer);
                }
            }
        }
    }

    /// Tell the terminal the call is up, once there is nothing left to say
    /// about it.
    ///
    /// V.250 6.5.5: the `+ER` report is issued "at the point during error
    /// control negotiation (handshaking) at which the DCE has determined which
    /// error control protocol will be used (if any), before the final result
    /// code (e.g., CONNECT) is transmitted", and 6.6.3 puts `+DR` between the
    /// two. So the order is fixed and the CONNECT is last, which means it
    /// cannot go out while the answer is still being worked out.
    fn announce_connect(&mut self) {
        let Some(rate) = self.announce else { return };
        // No stack at all is an answer: this is a call without error control,
        // and there is nothing to wait for.
        if self.ec.as_ref().is_some_and(|e| !e.settled()) {
            return;
        }
        // V.250 Table 20 again, from the other end of the same setting: an
        // `<orig_fbk>` of 2 or above requires error control, and a connection
        // without it is one the terminal has already said it does not want.
        if self.at.error_control.required() && !self.error_controlled() {
            self.announce = None;
            self.end_call(Ended::NoErrorControl);
            return;
        }
        // And V.250 Table 27's <compression_negotiation> of 1: "disconnect if
        // ITU-T Rec. V.42 bis is not negotiated by the remote DCE as specified
        // in <direction>".
        //
        // Any compression satisfies it: with both offered, a far end that has
        // V.44 gets V.44, and hanging up on the better of the two because it
        // is not the one this parameter names would be perverse. Table 28's
        // own <compression_negotiation>, below, is the one that insists.
        let v44_short = self.at.v44.required && self.compression_name() != Some("V.44");
        if (self.at.compression.required && !self.compressing()) || v44_short {
            self.announce = None;
            self.end_call(Ended::NoCompression);
            return;
        }
        self.announce = None;
        self.state = State::Data;
        self.escape.reset();

        // Table 24/V.250. `ALT` is for the alternative protocol of Annex A:
        // MNP.
        if self.at.config.report_error_control {
            let mnp = self.ec.as_ref().is_some_and(|e| e.alternative_class().is_some());
            let kind = if mnp { "ALT" } else if self.error_controlled() { "LAPM" } else { "NONE" };
            self.at.emit(ResultCode::Extended(format!("+ER: {kind}")));
        }
        // Table 29/V.250. Both are negotiated as a pair here -- both
        // directions or neither -- so the one-directional reports cannot
        // arise. It used to say V42B whenever anything was compressing,
        // V.44 included.
        if self.at.config.report_compression {
            // MNP 5 has no value in Table 29, which leaves "other
            // compression" out of scope; this one names it as modems did.
            let kind = match self.compression_name() {
                Some("V.44") => "V44",
                Some("MNP 5") => "MNP5",
                Some(_) => "V42B",
                None => "NONE",
            };
            self.at.emit(ResultCode::Extended(format!("+DR: {kind}")));
        }
        // V.250 6.2.7: with X at 1 or above the CONNECT carries the rate,
        // which is the only way a terminal finds out what it got rather than
        // what it asked for.
        let code = if self.at.config.x == 0 {
            ResultCode::Connect
        } else {
            ResultCode::ConnectText(format!("{rate}"))
        };
        self.at.emit(code);
    }

    /// Follow a retrain, if the line has started one (V.32bis 7).
    ///
    /// The call stays up throughout: 7.3 keeps circuit 107 ON and 109 ON, and
    /// what is clamped is the received data. So the terminal is told nothing
    /// and sees nothing -- no second CONNECT, no NO CARRIER -- and the only
    /// thing that changes underneath is the rate, which is very often the
    /// point of the exercise.
    ///
    /// The error control above notices anyway, in the only way it can: V.42's
    /// T401 expires on whatever was in flight and it is sent again. That is
    /// what the timer is for, and a retrain is exactly the sort of gap it was
    /// written against.
    fn watch_for_retrain(&mut self) {
        let Some(status) = self.pump.as_ref().map(Pump::status) else { return };
        match status {
            Progress::Retraining => self.retraining = true,
            Progress::Connected { receive, transmit } if self.retraining => {
                self.retraining = false;
                self.rate = receive;
                self.transmit_rate = transmit;
                // A V.34 renegotiation settles new MPs and new rates.
                if let Some(m) = self.pump.as_ref().and_then(Pump::v34) {
                    self.v34_report = Some(V34Report::of(m));
                }
            }
            // A retrain that never finishes is a call that has ended, whatever
            // the line is still carrying.
            Progress::Failed if self.retraining => {
                if let Some(m) = self.pump.as_ref().and_then(Pump::v34) {
                    self.v34_report = Some(V34Report::of(m));
                }
                self.end_call(Ended::CarrierLost);
            }
            _ => {}
        }
    }

    /// Tell the terminal and the transcript what modem-on-hold has done.
    ///
    /// The requester's DTE gets the result of its `AT+PMHR` (V.250 6.8.4):
    /// `+PMHR: <n>` with the Table 33 code the far end granted, or 0 for a
    /// refusal or no answer, then OK. The held end's DTE is told nothing: its
    /// call is still up, and comes back as a retrain does.
    fn follow_hold(&mut self) {
        let Some(pump) = self.pump.as_mut() else { return };
        let events = pump.take_hold_events();
        let gone = pump.hold_status().is_none();
        for event in events {
            self.line_notes.push(format!("V.92 hold: {event:?}"));
            let code = match event {
                hold::Event::Granted(t1) => Some(t1.code()),
                hold::Event::Refused => Some(0),
                _ => None,
            };
            if let Some(code) = code
                && self.pmhr_pending
            {
                self.pmhr_pending = false;
                self.at.emit(ResultCode::Extended(format!("+PMHR: {code}")));
                self.at.emit(ResultCode::Ok);
            }
        }
        if self.pmhr_pending && gone {
            // The request went unanswered and the call is retraining.
            self.pmhr_pending = false;
            self.at.emit(ResultCode::Extended("+PMHR: 0".to_owned()));
            self.at.emit(ResultCode::Ok);
        }
    }

    /// What this end does with a far end's hold request: `+PMH` and `+PMHT`
    /// (V.250 6.8.2, 6.8.3). Disabled, a request is still answered, with
    /// MHnack (V.92 9.10).
    fn hold_policy(&self) -> hold::Policy {
        if self.at.config.moh_disabled {
            hold::Policy::from_pmht(0)
        } else {
            hold::Policy::from_pmht(self.at.config.moh_timeout)
        }
    }

    /// Where V.92 modem-on-hold stands on this call, in words, or None with
    /// no transaction: for a window's status line.
    pub fn hold_state(&self) -> Option<&'static str> {
        Some(match self.pump.as_ref()?.hold_status()? {
            hold::Status::Running => "hold: asking or answering",
            hold::Status::Away(_) => "on hold (this end away)",
            hold::Status::Holding(_) => "on hold (holding the far end)",
            hold::Status::AnsweringReconnect => "hold refused: fast reconnect",
            hold::Status::Done(hold::Outcome::HoldExpired) => "hold ran out",
            hold::Status::Done(_) => "hold over",
        })
    }

    /// Whether the line is retraining right now.
    pub fn retraining(&self) -> bool {
        self.retraining
    }

    /// Whether what goes to the line has to arrive at the far encoder at
    /// exactly the level it leaves at: V.90's digital modem, whose samples
    /// are codewords, and V.92's analogue modem from Phase 3, whose levels are
    /// in LU (3.8) and are read against the server's codec's own. Anything
    /// that scales the line should leave them alone.
    ///
    /// The second was learnt the hard way: a window's drive of a tenth put
    /// the PCM upstream at a mean square of 1e-4 at the server, just under
    /// what its receiver counts as a signal at all, and every Ja was read as
    /// silence while the TRN1u in front of it trained.
    pub fn exact_levels(&self) -> bool {
        match &self.pump {
            Some(Pump::V90Server(_) | Pump::V91(_)) => true,
            Some(Pump::V90(m)) => m.is_v92(),
            _ => false,
        }
    }

    /// Ask the data pump to go back through its start-up (V.32bis 7).
    ///
    /// 7 begins a retrain "if either modem incorporates a means of detecting
    /// unsatisfactory signal reception", and this modem has one; this is the
    /// same door from outside, for a test that wants a retrain without having
    /// to build a line bad enough to earn one. Nothing on a real call calls
    /// it. Ignored by the modulations that have no such procedure.
    ///
    /// V.34 has a rate renegotiation for this (11.6), and that is what it is
    /// asked for: two steps below the rate arriving now. V.32bis has one too
    /// (clause 8), and it is asked for one step below. A V.32 far end has no
    /// renegotiation, and the pump does a full retrain instead.
    pub fn ask_for_retrain(&mut self) {
        let arriving = self.rate;
        match self.pump.as_mut() {
            Some(Pump::V32(m)) => {
                let lower = v32::startup::EVERY_RATE.iter().copied().find(|&r| r < arriving).unwrap_or(4800);
                m.renegotiate(lower);
            }
            Some(Pump::V34(m)) => {
                m.renegotiate(((arriving / 2400) as u8).saturating_sub(2).max(1));
            }
            // Downstream, V.90's rates are 1333 bit/s apart.
            Some(Pump::V90(m)) => {
                m.renegotiate(arriving.saturating_sub(4000));
            }
            Some(Pump::V90Server(m)) => {
                m.modem_mut().renegotiate(((arriving / 2400) as u8).saturating_sub(2).max(2));
            }
            _ => {}
        }
    }

    /// A choice from the window's V.90 rate menu: a downstream rate as its
    /// drn, or None for the DIL's own. Once this call's V.90 has reached
    /// data mode, a rate renegotiation to it (V.90 9.6.2.1), which the line's
    /// notes then tell. Before that, or with no V.90 call up, the rate every
    /// V.90 start-up from now on asks for -- this call's too, if its DIL has
    /// not yet been read.
    pub fn choose_rate(&mut self, drn: Option<u8>) -> RateChosen {
        if let (Some(drn), Some(Pump::V90(m))) = (drn, self.pump.as_mut())
            && m.data_mode_reached()
        {
            return if m.renegotiate_to(drn) { RateChosen::Renegotiating } else { RateChosen::NotNow };
        }
        self.set_pinned_rate(drn);
        // A V.92 call takes its downstream rate from the CPt, which goes out
        // in Phase 3: so a call that is up goes back through its start-up to
        // send another (9.7.2.1). V.92's own rate renegotiation is not built.
        if self.retrain_v92() { RateChosen::Retraining(drn) } else { RateChosen::Pinned(drn) }
    }

    /// A choice from the window's V.92 upstream menu: a rate as its drn (1 is
    /// 24 000 bit/s, 19 is 48 000; 6.1), or None for what the server makes of
    /// the line's noise. Either end may choose. The server asks for exactly
    /// that rung in its CPd; the caller's Ja allows no other (Table 20). A
    /// V.92 call that is up retrains to take it; otherwise it is what V.92
    /// start-ups from now on ask for.
    pub fn choose_upstream(&mut self, drn: Option<u8>) -> RateChosen {
        self.pinned_upstream = drn.filter(|d| (1..=19).contains(d));
        let pinned = self.pinned_upstream;
        match self.pump.as_mut() {
            Some(Pump::V90(m)) => m.set_pinned_upstream(pinned),
            Some(Pump::V90Server(m)) => m.modem_mut().set_pinned_upstream(pinned),
            _ => {}
        }
        if self.retrain_v92() { RateChosen::Retraining(pinned) } else { RateChosen::Pinned(pinned) }
    }

    /// A V.92 call's downstream levels and their power, whether this end is
    /// the one sending them (the server), and the slowest and fastest rate
    /// this end can be sent at, in bit/s: the downstream's ladder for a
    /// caller (Table 14/V.90), the upstream's for a server (6.1/V.92). None
    /// outside V.92's Phase 4 and data mode.
    pub fn pcm_levels(&self) -> Option<(datapump::v92::DownLevels, bool, (u32, u32))> {
        match self.pump.as_ref()? {
            Pump::V90(m) => Some((m.down_levels()?, false, (28_000, 56_000))),
            Pump::V90Server(m) => Some((m.modem().down_levels()?, true, (datapump::v92::up_rate(1), datapump::v92::up_rate(19)))),
            _ => None,
        }
    }

    /// A choice from the window's V.34 rate menu: the highest data rate in
    /// either direction as a multiple of 2400 (1 is 2400 bit/s, 14 is 33 600),
    /// or None for what the line allows. It is a ceiling in this end's MP,
    /// and the data rate each way is the lower of the two ends' MPs. In data
    /// mode a V.34 call renegotiates to it at once (11.6); otherwise V.34
    /// start-ups from now on ask for it.
    pub fn choose_v34_rate(&mut self, rate: Option<u8>) -> RateChosen {
        self.v34_rate = rate.filter(|r| (1..=14).contains(r));
        let pinned = self.v34_rate;
        if let Some(Pump::V34(m)) = self.pump.as_mut() {
            m.set_asks(v34::training::Asks { max_rate: pinned, ..m.asks() });
            if matches!(self.state, State::Data | State::OnlineCommand) {
                return if m.renegotiate(pinned.unwrap_or(14)) { RateChosen::Renegotiating } else { RateChosen::NotNow };
            }
        }
        RateChosen::Pinned(pinned)
    }

    /// See [`Self::choose_v34_rate`].
    pub fn v34_rate(&self) -> Option<u8> {
        self.v34_rate
    }

    /// A choice from the window's V.34 symbol rate menu: the one symbol rate
    /// phase 2 is to use in both directions, or None for its own choice from
    /// the line probe. A symbol rate is settled only in phase 2, so a V.34
    /// call in data mode retrains (11.5) to take it; otherwise V.34
    /// start-ups from now on use it. True if a retrain began. A retrain does
    /// not send INFO0 again, so on a call that started with no pin the far
    /// end can still choose another symbol rate for one direction when this
    /// end called.
    pub fn choose_v34_symbol_rate(&mut self, rate: Option<v34::info::SymbolRate>) -> bool {
        self.v34_symbol_rate = rate;
        let up = matches!(self.state, State::Data | State::OnlineCommand);
        match self.pump.as_mut() {
            Some(Pump::V34(m)) => {
                m.phase2_mut().pin_symbol_rate(rate);
                up && m.retrain()
            }
            _ => false,
        }
    }

    /// See [`Self::choose_v34_symbol_rate`].
    pub fn v34_symbol_rate(&self) -> Option<v34::info::SymbolRate> {
        self.v34_symbol_rate
    }

    /// See [`Self::choose_upstream`].
    pub fn pinned_upstream(&self) -> Option<u8> {
        self.pinned_upstream
    }

    /// Send a V.92 call that is in data mode back through its start-up.
    /// False, and nothing done, for anything else.
    fn retrain_v92(&mut self) -> bool {
        if !matches!(self.state, State::Data | State::OnlineCommand) {
            return false;
        }
        match self.pump.as_mut() {
            Some(Pump::V90(m)) if m.is_v92() => m.retrain(),
            Some(Pump::V90Server(m)) if m.modem().is_v92() => m.modem_mut().retrain(),
            _ => false,
        }
    }

    /// Whether a V.92 call is to have PCM upstream: offered in INFO1d by a
    /// server, asked for with a Table 18 INFO1a by a caller (9.3). Off unless
    /// `BINMODEM_V92_PCM_UP=1`; it takes effect from the next call.
    pub fn set_pcm_upstream(&mut self, on: bool) {
        self.pcm_upstream = on;
    }

    /// See [`Self::set_pcm_upstream`].
    pub fn pcm_upstream(&self) -> bool {
        self.pcm_upstream
    }

    /// When V.92's short start-up is used, from the next call (see
    /// [`QuickConnect`]).
    pub fn set_quick_connect(&mut self, when: QuickConnect) {
        self.quick_connect = when;
    }

    /// See [`Self::set_quick_connect`].
    pub fn quick_connect(&self) -> QuickConnect {
        self.quick_connect
    }

    /// What an earlier V.92 call to the place about to be dialled taught, or
    /// None if there was none: set it before the D command, from whatever
    /// [`Self::learned`] gave after that call. With one, a V.92 call opens
    /// with QC1a (V.92 9.2.1.1); without, by V.8 as ever. It is kept until
    /// it is set again.
    pub fn set_quick_memo(&mut self, memo: Option<Recognized>) {
        self.quick_memo = memo;
    }

    /// Keep what V.92 calls teach in `memos`, by the string dialled, and
    /// spend it on the next call to the same string: the whole of
    /// [`Self::set_quick_memo`] and [`Self::learned`], done here, for an
    /// owner that has a file to offer and no wish to follow each call. A
    /// call that spends a memo and does not reach data mode forgets it, so
    /// that the one after is the full start-up.
    pub fn remember_connections(&mut self, memos: Option<memos::Memos>) {
        self.memos = memos;
    }

    /// What this call has taught about the connection, once it is a V.92
    /// call in data mode: for whoever keeps such things to store against
    /// the number dialled and hand back with [`Self::set_quick_memo`]. None
    /// on any other call, and on the answering end, which has no number.
    pub fn learned(&self) -> Option<Recognized> {
        self.learned
    }

    /// Whether the start-up this call is on had V.92's short Phase 2 (9.4):
    /// no line probe. False after a retrain, whose Phase 2 is the full one.
    pub fn short_phase2(&self) -> bool {
        match self.pump.as_ref() {
            Some(Pump::V90(m)) => m.v34().phase2().was_short(),
            Some(Pump::V90Server(m)) => m.modem().v34().phase2().was_short(),
            _ => false,
        }
    }

    /// Whether this call began with V.92's short Phase 1, and if so whether
    /// both ends' sequences called for LAPM (9.2.5).
    pub fn quick_connected(&self) -> Option<bool> {
        self.quick.map(|q| q.lapm)
    }

    /// The rate V.90 start-ups are to ask for (see [`Self::choose_rate`]).
    pub fn set_pinned_rate(&mut self, drn: Option<u8>) {
        self.pinned_rate = drn;
        if let Some(Pump::V90(m)) = self.pump.as_mut() {
            m.set_pinned(drn);
        }
    }

    /// See [`Self::set_pinned_rate`].
    pub fn pinned_rate(&self) -> Option<u8> {
        self.pinned_rate
    }

    /// The V.90 rate menu: every downstream rate and what this call's DIL,
    /// and data mode since, predict of it. None until a V.90 start-up has
    /// read its DIL.
    pub fn rate_menu(&mut self) -> Option<v90::analogue::RateMenu> {
        match self.pump.as_mut() {
            Some(Pump::V90(m)) => m.rate_menu(),
            _ => None,
        }
    }

    /// What this call's V.90 or V.92 DIL showed of the route, and the constellations
    /// asked for on it, for a scope. None until a V.90 start-up has read its
    /// DIL.
    pub fn dil_probe(&mut self) -> Option<v90::dil::Probe> {
        match self.pump.as_mut() {
            Some(Pump::V90(m)) => m.dil_probe(),
            _ => None,
        }
    }

    /// Retrain the line the whole way (V.34 11.5): back through phase 2 and
    /// train again, on the same call. For V.34 this is the full retrain, not
    /// the in-band rate renegotiation [`Self::ask_for_retrain`] does; other
    /// modulations fall back to whatever retrain they have. Does nothing
    /// outside data mode.
    pub fn retrain(&mut self) {
        // A V.ARC call has no pump: it starts its line again, with the
        // turns that learn each end's echo if it began with them.
        if let Some(call) = self.varc.as_mut() {
            call.retrain();
            return;
        }
        match self.pump.as_mut() {
            Some(Pump::V34(m)) => {
                m.retrain();
            }
            Some(Pump::V90(m)) => {
                m.retrain();
            }
            Some(Pump::V90Server(m)) => {
                m.modem_mut().retrain();
            }
            Some(Pump::V32(m)) => m.ask_for_retrain(),
            Some(Pump::K56(m)) => {
                m.retrain();
            }
            _ => {}
        }
    }

    /// How many times this call has retrained.
    ///
    /// One is a line that changed. A handful is a line that cannot hold what
    /// the two ends keep agreeing on, and is worth seeing on the panel.
    pub fn retrains(&self) -> u32 {
        if let Some(call) = self.varc.as_ref() {
            return call.retrains();
        }
        match self.pump.as_ref() {
            Some(Pump::V32(m)) => m.renegotiations() + m.retrains(),
            Some(Pump::V34(m)) => m.renegotiations() + m.retrains(),
            Some(Pump::V90(m)) => m.renegotiations() + m.retrains(),
            Some(Pump::V90Server(m)) => m.modem().renegotiations() + m.modem().retrains(),
            Some(Pump::X2(m)) => m.v34().map_or(0, |v| v.renegotiations() + v.retrains()),
            Some(Pump::K56(m)) => m.renegotiations() + m.retrains() + m.v34().map_or(0, |v| v.renegotiations()),
            _ => 0,
        }
    }

    fn carry_data(&mut self) {
        /// Upstream bits handed to the error-control stack, for the traces.
        static RX_BITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(pump) = self.pump.as_ref() else { return };
        if std::env::var_os("V92_EC_TRACE").is_some() {
            use std::sync::atomic::{AtomicU64, Ordering};
            static LAST: AtomicU64 = AtomicU64::new(0);
            let now = self.call_samples;
            let prev = LAST.load(Ordering::Relaxed);
            if now.saturating_sub(prev) >= 8 * 2000 {
                LAST.store(now, Ordering::Relaxed);
                eprintln!(
                    "V92CARRY state={:?} accepts={} pending={} received={} ec={} role={:?}",
                    self.state,
                    pump.accepts_bits(),
                    pump.pending_bits(),
                    RX_BITS.load(std::sync::atomic::Ordering::Relaxed),
                    self.ec.as_ref().map(|e| format!("{:?}", e.phase())).unwrap_or_else(|| "none".into()),
                    self.role
                );
            }
        }
        // A carrier that has gone is only news when one was supposed to be
        // there, and through a retrain there are stretches where one is not.
        // The training segment of 5.2.3 is the plainest: each end sends its
        // own while the other is required to be silent, so for a second or
        // more the line carries nothing but this modem's own reflection.
        //
        // On a line that reflects almost nothing that is indistinguishable
        // from a far end that has hung up, and this read it as one. It ended
        // the call in the middle of the retrain it had itself asked for --
        // dropped the pump, stopped transmitting, and left the far end
        // listening to silence for a signal that was never going to come.
        //
        // Asked of the pump rather than of the flag `watch_for_retrain` keeps,
        // so that it cannot be a step behind on the one step where it matters.
        // The retrain has an ending of its own: the start-up gives up on it
        // and reports `Failed`, which becomes this same NO CARRIER a moment
        // later and by a route that knows what it is doing.
        let retraining = matches!(pump.status(), Progress::Retraining);
        if pump.carrier() {
            self.carrier_gone = 0;
        } else if retraining && self.carrier_gone == 0 {
            // A retrain that began with the carrier there: its silent
            // stretches are its own. One that began after the carrier went
            // is a retrain into nothing, and the time goes on counting --
            // V.32 starts one within a second of silence and would wait a
            // minute for an answer to it.
        } else {
            // V.250 6.3.12, S10: "the amount of time, in tenths of a second,
            // that the DCE will remain connected to the line (off-hook) after
            // the DCE has indicated the absence of received line signal". If
            // the signal comes back in that time the call goes on.
            //
            // A line made of packets needs this more than copper did. A burst
            // of loss is a few hundred milliseconds of silence from the far
            // end's jitter buffer, and with no hold time each one was a call
            // ended: 0.14 s of silence for V.32 and V.22 bis, 0.66 s for V.34.
            self.carrier_gone += 1;
            let hold = f64::from(self.at.regs.get(10).unwrap_or(14)) * 0.1 * self.fs;
            if self.carrier_gone as f64 >= hold {
                self.end_call(Ended::CarrierLost);
                return;
            }
        }
        // A far end that does not do error control is a perfectly ordinary far
        // end, and V.42 7.2.1 exists to find that out rather than to fail on
        // it. Once the detection phase has said so there is nothing for the
        // stack to do, and the characters go down the line as they are.
        if self.ec.as_ref().is_some_and(|e| e.phase() == Phase::Transparent) {
            // Take what it knew before it goes. This is the moment somebody
            // will want to know why there is no error control, and it is the
            // moment the answer would otherwise be thrown away.
            self.far_ec = self.error_control_rows();
            // And what the line brought while the question was being asked,
            // for the terminal: a far end without V.42 has usually said
            // something already, a banner or a prompt, by the time this end
            // stops listening for a pattern.
            if let Some(mut ec) = self.ec.take() {
                if std::env::var_os("V92_EC_TRACE").is_some() {
                    eprintln!("V92EC dropped as transparent at {:.2}s, phase {:?}", self.call_samples as f64 / self.fs, ec.phase());
                }
                for bit in ec.take_unclaimed() {
                    if let Some(c) = self.async_bits.feed(bit) {
                        self.recovered.push(c);
                    }
                }
            }
        }
        // V.42 A.7.2: an LD, or N400 used up, ends an MNP link, and "the
        // entity shall terminate all protocol procedures and terminate the
        // physical connection".
        if self.ec.as_ref().is_some_and(Stack::released) {
            self.end_call(Ended::CarrierLost);
            return;
        }
        self.announce_connect();

        let Some(pump) = self.pump.as_mut() else { return };
        match self.ec.as_mut() {
            Some(ec) => {
                // Error control owns the bit stream in both directions: it
                // frames what goes out and unframes what comes back, and the
                // line is never idle because a synchronous link always carries
                // something.
                {
                    /// What the stack above actually heard, for the traces.
                    static RX_LOG: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> =
                        std::sync::OnceLock::new();
                    let file = RX_LOG.get_or_init(|| {
                        let path = std::env::var_os("V92_EC_RX")?;
                        Some(std::sync::Mutex::new(std::fs::File::create(path).ok()?))
                    });
                    let mut logged = file.as_ref().and_then(|f| f.lock().ok());
                    for bit in pump.take_bits() {
                        RX_BITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if let Some(f) = logged.as_mut() {
                            use std::io::Write;
                            let _ = f.write_all(if bit { b"1" } else { b"0" });
                        }
                        ec.feed_bit(bit);
                    }
                }
                if !self.outbound.is_empty() && ec.is_connected() {
                    let queued = std::mem::take(&mut self.outbound);
                    ec.send(&queued);
                }
                // Keep the transmitter fed. Running it dry would put the
                // pump's own idle pattern on the line in the middle of a
                // frame, which the far end would read as an abort.
                //
                // Only while there is a transmitter to feed. A V.34 retrain
                // takes data mode away for the seconds phase 2 and the
                // training after it need, and a pump that cannot hold a bit
                // never fills: this asked for one for ever, and threw away
                // every frame the error control handed over on the way. The
                // frames wait instead, and go when data mode is back.
                // What is queued has to cover a whole fill: the pump takes
                // its bits in blocks, and a block it cannot fill from the
                // queue it fills with the idle pattern (see `fill_bits`).
                let refill = pump.fill_bits();
                while pump.accepts_bits() && pump.pending_bits() < refill {
                    let bit = ec.next_bit();
                    pump.send_bits(&[bit]);
                }
            }
            None => {
                // Each character wrapped in a start and a stop bit (V.14), so
                // that the far end can find where it begins. A synchronous
                // line carries bits whether or not anything is sending, and
                // nothing else in an unprotected connection marks the
                // boundaries.
                if !self.outbound.is_empty() {
                    let queued = std::mem::take(&mut self.outbound);
                    let mut bits = Vec::new();
                    for byte in queued {
                        bits.extend(self.async_bits.encode(byte));
                    }
                    pump.send_bits(&bits);
                }
                // After what was typed before it, so the break arrives in
                // its place. V.14 4.1 asks for at least 2M + 3 bits of space,
                // with M the bits of one character; the time asked for is
                // almost always far more than that.
                if let Some(ms) = self.break_ms.take() {
                    let rate = u64::from(self.rate.max(300));
                    let space = (u64::from(ms) * rate / 1000).max(2 * 10 + 3) as usize;
                    let mut bits = vec![false; space];
                    // Mark for two characters after it, so that the far end
                    // sees the break end before the next start bit.
                    bits.extend([true; 20]);
                    pump.send_bits(&bits);
                }
            }
        }
    }

    /// Carry out what a command line asked for.
    ///
    /// Only D, A and O leave their result code to the modem (V.250 5.7.1);
    /// the interpreter has already said OK to everything else on the line,
    /// and a line gets one final result code however many commands it held.
    fn run_actions(&mut self) {
        for action in self.at.take_actions() {
            match action {
                Action::Dial(number) => {
                    if let Some(memos) = self.memos.as_ref() {
                        self.quick_memo = memos.get(&number);
                    }
                    self.dialled = Some(number.clone());
                    self.dial_request = Some(number.clone());
                    self.dtmf_out.clear();
                    self.dtmf_ear.reset();
                    // A number with LOOP in it is a lead back to this
                    // machine, and nothing is there to dial.
                    let looped = number.to_ascii_uppercase().contains("LOOP");
                    if self.tone_dial && !looped && self.dial_tones(&number) {
                        self.dialling = Some(());
                        self.since_dial_ms = 0;
                        self.state = State::Handshaking;
                    } else {
                        self.place_call(Role::Calling);
                    }
                    self.memo_spent = self.quick_memo.is_some()
                        && self.at.modulation.carrier == "V92"
                        && self.quick_connect != QuickConnect::Off;
                }
                Action::Answer => {
                    self.answer_request = true;
                    self.place_call(Role::Answering);
                }
                Action::HangUp if self.hst_linked() => self.hst_say_goodbye(),
                Action::HangUp => {
                    if self.pump.is_some() || self.negotiation.is_some() || self.bis.is_some() || self.fax.is_some() || self.varc.is_some() || self.hst.is_some() || self.dialling.is_some() {
                        self.drop_call();
                    }
                }
                Action::OffHook => {}
                Action::ReturnOnline => {
                    if self.state == State::OnlineCommand {
                        // V.250 6.3.7: O0 also "retrain[s] after a hold
                        // transaction". A call this end put on hold comes
                        // back by a retrain, and its link with it.
                        if self.pump.as_mut().is_some_and(Pump::resume_hold) {
                            self.line_notes.push("V.92 hold: back on line".to_owned());
                        }
                        self.state = State::Data;
                        self.escape.reset();
                        self.at.emit(ResultCode::Connect);
                    } else {
                        // V.250 6.3.7: there is nothing to return to.
                        self.at.emit(ResultCode::Error);
                    }
                }
                Action::SelectServiceClass(_) => {
                    // A change of class is a change of what this machine is,
                    // so nothing from before it survives. Anything on the
                    // line goes, because a fax call and a data call have no
                    // state in common to carry across.
                    if self.pump.is_some() || self.negotiation.is_some() || self.bis.is_some() || self.fax.is_some() || self.varc.is_some() || self.hst.is_some() || self.dialling.is_some() {
                        self.drop_call();
                    }
                }
                // Both take effect on the next call, and the interpreter has
                // already recorded what was asked for.
                Action::SelectModulation(_) | Action::SelectCompression(_) | Action::SelectV44(_) => {}
                Action::SelectErrorControl(e) => self.want_error_control = e.wanted(),
                Action::RequestHold => {
                    // V.250 6.8.4: ERROR "if the DCE is idle" -- or if this
                    // call cannot be held: only a V.92 call in data mode can.
                    let online = matches!(self.state, State::Data | State::OnlineCommand);
                    let asked = online
                        && !self.pmhr_pending
                        && self.pump.as_mut().is_some_and(|p| p.request_hold(hold::Request::Hold));
                    if asked {
                        self.pmhr_pending = true;
                        self.retraining = true;
                    } else {
                        self.at.emit(ResultCode::Error);
                    }
                }
                Action::HookFlash => {
                    // V.250 6.8.6: OK while on hold, ERROR otherwise. A sound
                    // card has no hook to flash; the line it is wired to is
                    // somebody else's business.
                    let away = matches!(self.pump.as_ref().and_then(Pump::hold_status), Some(hold::Status::Away(_)));
                    if away {
                        self.line_notes.push("V.92 hold: hook flash (none on this line)".to_owned());
                        self.at.emit(ResultCode::Ok);
                    } else {
                        self.at.emit(ResultCode::Error);
                    }
                }
                Action::ResetProfile(_) | Action::FactoryDefaults(_) => {
                    if self.pump.is_some() || self.negotiation.is_some() || self.bis.is_some() || self.fax.is_some() || self.varc.is_some() || self.hst.is_some() || self.dialling.is_some() {
                        self.drop_call();
                    }
                }
            }
        }
    }

    /// Put a number in the DTMF sender. Returns `false` if the number has no
    /// keys in it.
    ///
    /// The comma is the pause of register S8 (V.250 6.3.1.3 and 6.3.9).
    fn dial_tones(&mut self, number: &str) -> bool {
        let pause_ms = u32::from(self.at.regs.get(8).unwrap_or(2)) * 1000;
        let timing = dtmf::Timing { pause_ms, ..dtmf::Timing::default() };
        self.dtmf_out = dtmf::Sender::new(self.fs, timing);
        self.dtmf_out.dial(number) > 0
    }

    fn place_call(&mut self, role: Role) {
        self.role = role;
        self.varc = None;
        self.hst = None;
        self.hst_closing_ms = None;
        if matches!(self.at.modulation.carrier.as_str(), "HST" | "HST96") && self.at.service_class != at::ServiceClass::Fax {
            self.place_hst_call(role);
            return;
        }
        // A number with LOOP in it is a lead that comes straight back to
        // this machine. There is nobody to negotiate with, so that call
        // alone starts as V.ARC at once. Every other V.ARC call starts with
        // V.8 below, as any call does.
        if let Some(mode) = VarcMode::from_carrier(&self.at.modulation.carrier)
            && self.at.service_class != at::ServiceClass::Fax
            && role == Role::Calling
            && self.dialled.as_ref().is_some_and(|n| n.to_ascii_uppercase().contains("LOOP"))
        {
            let looped = true;
            self.since_dial_ms = 0;
            self.call_samples = 0;
            self.line_notes.clear();
            self.rate = 0;
            self.transmit_rate = 0;
            self.ec = None;
            self.pump = None;
            self.negotiation = None;
            self.bis = None;
            self.announce = None;
            self.far_menu = None;
            self.far_octets.clear();
            self.v34_report = None;
            self.handshake_rows.clear();
            self.far_ec.clear();
            self.recovered.clear();
            self.outbound.clear();
            self.varc_owed_ms = 0.0;
            self.varc_said = "";
            self.varc_bits = 0;
            self.state = State::Handshaking;
            let mut call = varc::Call::new(mode, role, looped);
            let (baud, code, bits) = self.at.config.varc;
            call.ask_for(baud, code, bits);
            call.compress(self.varc_compressors());
            self.varc = Some(call);
            return;
        }
        // A fax call goes nowhere near any of this. There is no modulation to
        // select, nothing to negotiate, and V.8 in particular must not run:
        // a group 3 fax has never heard of it, and answers the 2100 Hz tone
        // of T.30 rather than the one V.8 puts reversals in.
        if self.at.service_class == at::ServiceClass::Fax {
            self.since_dial_ms = 0;
            self.rate = 0;
            self.transmit_rate = 0;
            self.ec = None;
            self.pump = None;
            self.negotiation = None;
            self.announce = None;
            self.far_menu = None;
            self.far_octets.clear();
            self.state = State::Handshaking;
            // The end that dialled sends; the end that answered receives.
            // T.30 has no way to swap those round on an ordinary call, and
            // nothing here wants one: a page goes out of the machine whose
            // operator put it in and asked for a number.
            let call = match role {
                Role::Calling => {
                    let pages = std::mem::take(&mut self.fax_pages);
                    FaxCall::originate_pages(self.fs, &self.fax_identification, pages)
                        .with_pictures(std::mem::take(&mut self.fax_pictures))
                        .with_lightness(std::mem::take(&mut self.fax_lightness))
                }
                Role::Answering => FaxCall::answer(self.fs, &self.fax_identification),
            };
            self.fax = Some(
                call.offering(&self.fax_offer)
                    .with_error_correction(self.fax_error_correction)
                    .with_jbig(self.fax_jbig)
                    .with_colour(self.fax_colour)
                    .with_v34(self.fax_v34),
            );
            return;
        }
        self.since_dial_ms = 0;
        self.call_samples = 0;
        self.line_notes.clear();
        self.rate = 0;
        self.transmit_rate = 0;
        self.ec = None;
        self.far_menu = None;
        self.far_octets.clear();
        self.v34_report = None;
        self.handshake_rows.clear();
        self.far_ec.clear();
        self.recovered.clear();
        self.declared_lapm = false;
        self.quick = None;
        self.learned = None;
        self.announce = None;
        self.outbound.clear();
        self.async_bits.reset();
        self.break_ms = None;
        self.state = State::Handshaking;

        // V.250 6.4.1's automode: the modem "may fall back to another
        // modulation on its own". V.8 is how two modems do that on purpose
        // rather than by each guessing and hoping, so that is what automode
        // means here. With it off, the modulation named is the modulation
        // used and there is nothing to negotiate.
        self.bis = None;
        self.bis_far = None;
        self.k56_agreed = false;
        self.varc_wait = 0;
        self.pcm_end = role;
        self.forced_carrier = None;
        self.offering = None;
        self.pre_v8_ear = (role == Role::Calling && self.negotiates()).then(|| automode::Ear::new(self.fs));
        self.pump = None;
        self.negotiation = None;
        // K56flex is selected by V.8 bis alone, so a server offering it
        // opens with CRe whatever +A8E says.
        let k56 = role == Role::Answering && self.serves_k56();
        let k56_client = role == Role::Calling && self.dials_k56();
        if (self.at.v8bis || k56 || k56_client) && self.negotiates() {
            // V.8 bis first (10.2). The answering station asks what the
            // caller can do, with CRe; the calling one answers with CRd, to
            // be told what the answerer can do and choose itself -- which is
            // transaction 12 of Table 7, and leaves the station that answered
            // the call as the answering modem.
            let ours = self.bis_capabilities();
            self.bis = Some(Box::new(match role {
                Role::Calling => v8bis::Station::calling(ours, self.fs)
                    .replying(v8bis::OnMr::Ms, v8bis::OnCr::Crd)
                    .dialling_k56(k56_client),
                // Three times, three seconds apart (10.2.2): a caller is not
                // always on the line the moment a call is answered. For
                // K56flex alone, once and two seconds: every caller without
                // V.8 bis waits that long for its answer tone.
                Role::Answering if self.at.v8bis => v8bis::Station::answering(ours, v8::bis::Signal::CRe, self.fs)
                    .attempts(3)
                    .accepting_k56_version_1(self.k56_version_1() || self.k56_short_cl())
                    .loud_opening(k56),
                Role::Answering => v8bis::Station::answering(ours, v8::bis::Signal::CRe, self.fs)
                    .attempts(1)
                    .patience(K56_PATIENCE)
                    .accepting_k56_version_1(self.k56_version_1() || self.k56_short_cl())
                    .loud_opening(true),
            }));
            // The answering end's V.8 waits for the transaction: ANSam is
            // what follows the ACK (9.9.1). The calling end's starts now and
            // listens underneath, since what answers may have no V.8 bis and
            // go straight to its answer tone (10.2.1).
            if role == Role::Answering {
                return;
            }
        }
        self.open_v8();
    }

    /// Start V.8, or with automode off the modulation itself, as whichever
    /// end `self.role` now is.
    fn open_v8(&mut self) {
        if let Some(negotiation) = self.v8_end() {
            self.pump = None;
            self.pcm_role = None;
            self.v91 = false;
            self.negotiation = Some(negotiation);
            return;
        }
        self.start_pump(None);
    }

    /// This end of a V.8 negotiation as `+MS` and the rest have it, or None
    /// with automode off, when there is nothing to negotiate.
    fn v8_end(&self) -> Option<v8line::Modem> {
        let offered = self.offered();
        if self.negotiates() {
            let role = match self.role {
                Role::Calling => v8line::Role::Calling,
                Role::Answering => v8line::Role::Answering,
            };
            let mut negotiation =
                v8line::Modem::new(role, CallFunction::Data, offered, self.fs);
            // V.8 Table 6 has an octet for error control, and 7.3 says it is
            // there "in order to negotiate LAPM without requiring the ODP/ADP
            // exchange". Asking costs one octet in a sequence already being
            // sent, and what comes back is a second opinion on the question
            // the detection phase is about to ask over a much worse channel.
            //
            // Not from an end that takes MNP only: it would say LAPM and then
            // not do it, and the far end skips the MNP it would have tried.
            if self.want_error_control && !self.mnp_only() {
                negotiation = negotiation.offering_lapm();
            }
            // V.ARC, for a far end that is another of these: a block in the
            // non-standard category (Table 8). Any other steps over it.
            if let Some(offer) = self.varc_offer() {
                negotiation = negotiation.offering_varc(offer);
            }
            // V.90: the analogue half from the end that dials, and the
            // digital half from the end that answers. Over a VoIP call the
            // answering end's samples reach a G.711 encoder, which is as near
            // to the digital network as a sound card gets.
            // A V.92 server takes the line at the start of V.8's handover
            // silence; a V.90 one at the end of it, as it always has.
            if self.ordinary_carrier() == "V92" && self.pcm_end == Role::Answering {
                negotiation = negotiation.handing_over_early();
            }
            if self.serves_x2() {
                negotiation = negotiation.offering_x2();
            }
            // An x2 client offers no PCM: a Courier without V.90 does not.
            // Nor does a K56flex client once V.8 bis has agreed K56flex.
            let k56_client = self.k56_agreed && self.role == Role::Calling;
            if matches!(self.ordinary_carrier(), "V90" | "V92") && !self.dials_x2() && !k56_client {
                negotiation = match self.pcm_end {
                    Role::Calling => negotiation.offering_pcm(Pcm::ANALOGUE),
                    Role::Answering => negotiation.offering_pcm_on(
                        Pcm { digital: true, ..Pcm::default() },
                        Access { digital: true, ..Access::default() },
                    ),
                };
            }
            // V.91 from either end: b7 of the PCM category, and the access
            // category saying the line is digital, which a V.91 modem's is
            // (Appendix I/V.91). V.34 goes beside it for a far end without
            // V.91.
            if self.ordinary_carrier() == "V91" {
                negotiation = negotiation
                    .offering_pcm_on(Pcm { v91: true, ..Pcm::default() }, Access { digital: true, ..Access::default() });
            }
            // V.92's short Phase 1 (9.2). The digital modem answers a QC1a
            // whoever sends it; the analogue modem sends one to a place it
            // has connected to as V.92 before, or to anywhere when told to.
            // A far end that has never heard of it reads the CM behind the
            // QC1a, so asking a stranger costs a fifth of a second.
            if self.at.modulation.carrier == "V92" && self.quick_connect != QuickConnect::Off && !self.dials_x2() && !k56_client {
                negotiation = match self.pcm_end {
                    Role::Answering => negotiation.answering_quick(datapump::v92::memo::DEFAULT_LEVEL),
                    Role::Calling => match (self.quick_memo, self.quick_connect) {
                        (Some(memo), _) => negotiation.offering_quick(memo.qts()).with_toneq_cap(v92_toneq_cap()),
                        (None, QuickConnect::Always) => negotiation
                            .offering_quick(Recognized::unmeasured().qts())
                            .with_toneq_cap(v92_toneq_cap()),
                        (None, _) => negotiation,
                    },
                };
            }
            return Some(negotiation);
        }
        None
    }

    /// What to put in a call menu.
    ///
    /// Only what this modem can actually demodulate, and only inside the range
    /// `+MS` asked for -- offering a modulation and then failing to hold it is
    /// worse than never offering it, and the whole value of the exchange is
    /// that what comes back can be believed.
    ///
    /// Bell 103 is not in the list and cannot be: Table 4 of V.8 is a table of
    /// V-series modulations and Bell 103 is not one of them. A modem told to
    /// use it is therefore told something V.8 has no way to express, and the
    /// honest answer is not to negotiate at all.
    fn offered(&self) -> Modulations {
        let (lowest, highest) = self.rate_range();
        let Some(preferred) = (match self.ordinary_carrier() {
            // One bit in V.8's menu covers both (Table 4: "V.32 bis/V.32
            // availability"), so the two carriers offer the same thing and
            // differ only in what they will then agree to.
            // V.32terbo has no bit of its own. It is offered as V.32bis, and
            // its rate signal then offers 16 800 and 19 200 to a far end that
            // can read them.
            "V32" | "V32B" | "V32T" => Some(Modulation::V32bis),
            // Offered first, and V.32bis and V.22bis beside it below: a far end
            // without V.34 picks one of those, and the call goes ahead on it.
            // V.90 rides on V.34's bit, with the PCM category beside it, and
            // V.92 on V.90's: there is no separate V.8 code for it.
            "V34" | "V90" | "V92" | "V91" | "X2" | "K56" => Some(Modulation::V34Duplex),
            // V.8 does have a bit for V.21 (Table 4). But this modem's V.21
            // answers with V.25's tone, as a V.21 modem does, rather than
            // ANSam, and nothing after V.8 has been taught to skip it.
            // Nor for the Bell modems: V.8 is for V-series ones.
            // Nor for V.33, which has no switched-network start-up at all.
            "B103" | "V21" | "B212" | "B202" | "V33" => None,
            // Nor for V.23 and the V.26 family, which have no V.8 codes at
            // all (Table 4), and nothing after V.8 that would take over from
            // it. V.250 6.4.1: "there are modulations for which there is no
            // automatic negotiation defined (e.g. ITU-T Rec. V.26 bis)".
            "V23C" | "V23S" | "V26" | "V26ALTB" | "V26B" | "V26T" => None,
            _ => Some(Modulation::V22bis),
        }) else {
            return Modulations::NONE;
        };
        let mut offered = Modulations::NONE;
        offered.insert(preferred);
        // Everything else this modem has, within the rates asked for. V.32
        // starts at 4800 and V.22bis spans 1200 to 2400, so a ceiling of 1200
        // rules the first out entirely rather than merely discouraging it.
        if highest >= 4800 {
            offered.insert(Modulation::V32bis);
        }
        if highest >= 1200 && lowest <= 2400 {
            offered.insert(Modulation::V22bis);
        }
        offered
    }

    /// The rate range `+MS` asked for, with V.250's "unspecified" resolved.
    ///
    /// 6.4.1 makes zero mean no limit rather than a rate of nothing, so every
    /// comparison wants it turned into the limit it stands for first.
    fn rate_range(&self) -> (u32, u32) {
        let settings = &self.at.modulation;
        let highest = if settings.max_rate == 0 { u32::MAX } else { settings.max_rate };
        (settings.min_rate, highest)
    }

    /// Carry a fax call one sample further.
    ///
    /// Every phase of one: the tones, the capabilities over 300 bit/s, the
    /// training check and the page over V.27 ter, and the receipt and the
    /// disconnect back on 300 again. Which of those is on the line at any
    /// moment is [`FaxCall`]'s business; this only has to notice when there
    /// is no longer a call.
    fn carry_fax(&mut self, line: f64) -> f64 {
        let Some(fax) = self.fax.as_mut() else { return 0.0 };
        let out = fax.step(line);
        // A V.34 fax calling this one says what it is in a V.8 call menu,
        // and the far-end panel shows a call menu wherever it came from.
        if self.far_menu.is_none() {
            self.far_menu = fax.far_menu();
        }
        // A Super G3 call's primary channel goes one way, at the rate the
        // modem's MPh exchange settled: the rate rows show it in the
        // direction the page goes, and nothing in the other.
        if let Some(rate) = fax.primary_rate() {
            match fax.role() {
                fax::call::Role::Caller => self.transmit_rate = rate,
                fax::call::Role::Answerer => self.rate = rate,
            }
        }
        match fax.phase() {
            fax::call::Phase::Done => {
                // Whatever was learned is kept: the window wants to show it
                // after the call as much as during it.
                self.fax_result = self.fax.take();
                self.state = State::Command;
                self.at.emit(ResultCode::Ok);
            }
            fax::call::Phase::Failed => {
                self.fax_result = self.fax.take();
                self.state = State::Command;
                self.at.emit(ResultCode::NoAnswer);
            }
            _ => {}
        }
        out
    }

    /// What the far end of a fax call said, during or after it.
    pub fn fax_call(&self) -> Option<&FaxCall> {
        self.fax.as_ref().or(self.fax_result.as_ref())
    }

    /// Join a fax call to a SIP line's T.38 (T.38 Annex D). Called once round
    /// the line loop, beside the samples.
    ///
    /// It tells the line whether a far end's change to T.38 may be accepted,
    /// asks for one when the fax call has heard fax tones, and once the line
    /// is on T.38 passes the IFP packets both ways. The samples go on as
    /// before: on T.38 the line hands over silence by the clock, and the fax
    /// call keeps T.30's timers by it.
    pub fn serve_t38(&mut self, line: &sip::Line) {
        let Some(fax) = self.fax.as_mut() else {
            line.set_fax(false);
            return;
        };
        line.set_fax(fax.t38_possible() || fax.on_t38());
        match line.t38() {
            None => {
                if fax.t38_wanted() {
                    line.want_t38();
                }
            }
            Some(session) => {
                if !fax.on_t38() {
                    fax.start_t38(session.version);
                }
                for packet in line.receive_ifp() {
                    fax.give_ifp(&packet);
                }
            }
        }
        for packet in fax.take_ifp() {
            line.send_ifp(&packet);
        }
    }

    /// A page a fax call received, with its number in the call, handed over
    /// once and then gone.
    pub fn take_received_page(&mut self) -> Option<(usize, fax::page::Page)> {
        self.fax
            .as_mut()
            .and_then(FaxCall::take_received)
            .or_else(|| self.fax_result.as_mut().and_then(FaxCall::take_received))
    }

    /// A page a fax call received with tone, greyscale or colour, as a
    /// picture: under the same number as its page from
    /// [`take_received_page`](Self::take_received_page), and handed over
    /// once.
    pub fn take_received_picture(&mut self) -> Option<(usize, fax::picture::Picture)> {
        self.fax
            .as_mut()
            .and_then(FaxCall::take_received_picture)
            .or_else(|| self.fax_result.as_mut().and_then(FaxCall::take_received_picture))
    }

    /// The T.30 frames either end of a fax call has sent since this was last
    /// asked, in order: the call in progress's, or the one that just ended.
    pub fn take_fax_exchange(&mut self) -> Vec<fax::call::Exchanged> {
        let mut out = self.fax_result.as_mut().map(FaxCall::take_exchange).unwrap_or_default();
        if let Some(call) = self.fax.as_mut() {
            out.extend(call.take_exchange());
        }
        out
    }

    /// Whether this end takes MNP and not LAPM on the call it is placing or
    /// answering (V.250 Table 20: `<orig_rqst>` 4, `<ans_fbk>` 6).
    fn mnp_only(&self) -> bool {
        self.at.error_control.alternative(self.role == Role::Answering) == at::Alternative::Only
    }

    /// What this end tells a V.8 bis far end it can do: the data mode, the
    /// modulations `+MS` allows, and V.42 if error control is wanted.
    fn bis_capabilities(&self) -> v8::bis::Message {
        use v8::bis::{Data, Identification, Kind, Message, Network};
        // A K56flex server sends the CL a real one sent: data with V.42, and
        // the K56flex block. V.8 says the rest, as it does after any MS.
        if self.pcm_end == Role::Answering && self.serves_k56() {
            return datapump::k56::ns::capabilities(self.k56_short_cl());
        }
        let carrier = self.ordinary_carrier();
        let server = self.pcm_end == Role::Answering;
        let pcm = |name: &str| carrier == name || (name == "V90" && carrier == "V92");
        let at_least = |names: &[&str]| names.contains(&carrier);
        let data = Data {
            transparent: true,
            v42: self.want_error_control && !self.mnp_only(),
            v42bis: self.want_error_control && !self.mnp_only() && self.at.compression.wanted(),
            v34: at_least(&["V34", "V90", "V92", "V91", "X2", "K56"]),
            v32bis: at_least(&["V32B", "V32T", "V34", "V90", "V92", "X2", "K56"]),
            v32: at_least(&["V32", "V32B", "V32T", "V34", "V90", "V92", "X2", "K56"]),
            v22bis: at_least(&["V22B", "V32", "V32B", "V32T", "V34", "V90", "V92", "X2", "K56"]),
            v90_analogue: pcm("V90") && !server,
            v90_digital: pcm("V90") && server,
            v92_analogue: pcm("V92") && !server,
            v92_digital: pcm("V92") && server,
            v91: carrier == "V91",
            ..Data::default()
        };
        let identification = Identification {
            // V.8 follows the transaction (9.9.1): its menus say the rest.
            v8: true,
            ack1: true,
            // Table 5-2: a digital modem is not on an analogue line.
            network: (server && pcm("V90")).then_some(Network { digital: true, ..Network::default() }),
            ..Identification::default()
        };
        let list = Message::data(Kind::Cl, identification, data);
        // `+VARCBIS`: V.ARC as well, in the non-standard field, for a far
        // end that is another of these. Any other steps over it.
        match self.varc_offer() {
            Some(offer) => list.with_varc(offer),
            None => list,
        }
    }

    /// V.8 found V.ARC at both ends: each menu had the block. What follows
    /// is the handshake of V.ARC itself, with each end the end V.8 made it,
    /// and on the sound card as it is, which whatever owns the card sees
    /// from [`Self::varc_wanted`].
    fn start_varc(&mut self, offer: v8::bis::varc::Offer) {
        let mode = match offer.modulation {
            1 => VarcMode::Qam,
            2 => VarcMode::Pcm,
            _ => VarcMode::Dmt,
        };
        self.line_notes.push(format!("V.8: both ends have V.ARC; {} follows, from its own handshake", mode.name()));
        self.since_dial_ms = 0;
        self.rate = 0;
        self.transmit_rate = 0;
        self.ec = None;
        self.pump = None;
        self.negotiation = None;
        self.bis = None;
        self.announce = None;
        self.far_menu = None;
        self.far_octets.clear();
        self.v34_report = None;
        self.handshake_rows.clear();
        self.far_ec.clear();
        self.recovered.clear();
        self.varc_owed_ms = 0.0;
        self.varc_said = "";
        self.varc_bits = 0;
        self.state = State::Handshaking;
        let mut call = varc::Call::new(mode, self.role, false);
        let (baud, code, bits) = self.at.config.varc;
        call.ask_for(baud, code, bits);
        call.compress(self.varc_compressors());
        self.varc = Some(call);
    }

    /// Carry the V.8 bis transaction one sample further, and V.8 underneath
    /// it where this end placed the call.
    fn select_mode(&mut self, line: f64) -> f64 {
        let bis = self.bis.as_mut().expect("checked by the caller");
        let out = bis.step(line);
        for note in bis.take_notes() {
            self.line_notes.push(format!("V.8 bis: {note}"));
        }
        if let Some(far) = bis.far_capabilities() {
            self.bis_far = Some(far.clone());
        }
        let status = bis.status();
        let spoke = bis.heard_anything();
        // 10.2.1: "If ANS or ANSam is detected before any V.8 bis initiating
        // signal, the calling station shall exit from the Initial V.8 bis
        // State and proceed in accordance with ITU-T V.25 or V.8". The V.8
        // underneath is silent until it has heard one, so it is simply
        // listened to; once it has, the line is its own.
        //
        // And an answer tone *after* V.8 bis signals says the same thing a
        // little later: the far end has finished with the transaction,
        // whatever this end made of its last message, and is answering.
        if let Some(negotiation) = self.negotiation.as_mut() {
            let below = negotiation.step(line);
            if negotiation.heard_answer() && status == v8bis::Status::Running {
                self.line_notes.push(
                    if spoke {
                        "V.8 bis: the far end is answering; on with V.8"
                    } else {
                        "V.8 bis: an answer tone and no V.8 bis; on with V.8"
                    }
                    .to_owned(),
                );
                self.bis = None;
                return below;
            }
        }
        match status {
            v8bis::Status::Running => {}
            v8bis::Status::Selected(selection) => {
                self.bis = None;
                // An MS that names V.ARC is followed by V.8 as any other
                // is. Both menus then have the V.ARC block, and the
                // handshake of V.ARC follows V.8.
                if selection.varc().is_some() {
                    self.line_notes.push("V.8 bis: both ends have V.ARC; V.8 first, then the V.ARC handshake".to_owned());
                }
                // 9.9: "the station which receives the MS message shall
                // configure its modem as the answer modem irrespective of
                // which station originated the call."
                let k56_caller = selection.k56() && !selection.answer;
                if selection.k56() {
                    self.k56_agreed = true;
                    self.line_notes.push("V.8 bis: K56flex selected; V.8 next, then K56flex".to_owned());
                }
                let answering = if selection.answer { Role::Answering } else { Role::Calling };
                // A K56flex client's V.8 offers V.34 and no PCM: a JM that
                // selected V.90 would end K56flex (the facts, "Phase 2").
                // V.8 has sent nothing yet, so it starts again on that menu.
                if answering != self.role || self.negotiation.is_none() || k56_caller {
                    self.role = answering;
                    self.open_v8();
                }
            }
            v8bis::Status::Failed(_) => {
                // The line goes on without it: V.8, as though V.8 bis had
                // never been tried.
                self.bis = None;
                if self.negotiation.is_none() {
                    self.open_v8();
                }
            }
        }
        out
    }

    /// Carry the negotiation one sample further, and build the pump when it
    /// has decided.
    fn negotiate(&mut self, line: f64) -> f64 {
        let ours = self.varc_offer();
        let negotiation = self.negotiation.as_mut().expect("checked by the caller");
        let out = negotiation.step(line);
        match negotiation.status() {
            v8line::Status::Negotiating => {}
            // Both menus had the V.ARC block. The modulation V.8 agreed is
            // not used. Each end keeps the line quiet for a moment first:
            // going to V.ARC on a sound card closes the card and opens it
            // again as it is, and that cuts off what is still on its way
            // out, which at the calling end is the end of CJ.
            v8line::Status::Agreed(_) if negotiation.varc().is_some() && ours.is_some() => {
                self.varc_wait += 1;
                if self.varc_wait as f64 > VARC_AFTER_V8 * self.fs
                    && let Some(offer) = ours
                {
                    self.start_varc(offer);
                }
            }
            v8line::Status::Agreed(modulation) => {
                // A QC1a went out ahead of the CM and a JM came back: the far
                // end read the CM and left the short start-up alone.
                if negotiation.quick_declined() {
                    self.line_notes.push("V.92 quick connect: QC1a sent; the far end answered with JM, so a full start-up".to_owned());
                }
                if VarcMode::from_carrier(&self.at.modulation.carrier).is_some() {
                    self.line_notes.push(format!(
                        "V.8: the far end has no V.ARC; an ordinary call instead, on {}",
                        modulation.name()
                    ));
                }
                self.declared_lapm = negotiation.lapm();
                if std::env::var_os("V92_EC_TRACE").is_some() {
                    eprintln!(
                        "V8 agreed: declared_lapm={} far_protocol={:?}",
                        self.declared_lapm,
                        negotiation.far_menu().map(|m| m.protocol)
                    );
                }
                self.far_menu = negotiation.far_menu();
                self.far_octets = negotiation.far_octets().to_vec();
                self.pcm_role = negotiation.pcm_role();
                self.v91 = negotiation.v91();
                // The menu is agreed at the start of V.8's handover silence,
                // not at its end: what follows has to be listening from the
                // start and silent until the end (9.2.1.1.1/V.90 conditions
                // the receiver during exactly those 75 ms).
                let lead_in = negotiation.handover_remaining();
                self.negotiation = None;
                self.start_pump_with(Some(modulation), lead_in);
            }
            // V.92's short Phase 1 in V.8's place (9.2/V.92): no menus, and
            // the pair is a V.92 one by what the two sequences said.
            v8line::Status::Quick(quick) => {
                self.line_notes.push(
                    match quick.role {
                        PcmRole::Analogue => "V.92 quick connect: QC1a sent, QCA1d heard; short Phase 1",
                        PcmRole::Digital => "V.92 quick connect: QC1a heard, QCA1d sent; short Phase 1",
                    }
                    .to_owned(),
                );
                self.declared_lapm = quick.lapm;
                self.quick = Some(quick);
                self.pcm_role = Some(quick.role);
                // The analogue modem is told at the start of the silence
                // that follows TONEq. The digital modem is told when its
                // QCA1d has gone, with QTS and ANSpcm still to send; the
                // silence it keeps is the one after TONEq (9.2.4.3), which
                // the pump begins when it hears it.
                let lead_in = match quick.role {
                    PcmRole::Analogue => negotiation.handover_remaining(),
                    PcmRole::Digital => v8line::timing::HANDOVER,
                };
                self.line_notes.push(format!(
                    "V.92 quick connect: QTS at Ucode {}, ANSpcm at {} dBm0{}",
                    quick.uqts,
                    quick.level.dbm0(),
                    if quick.lapm { ", LAPM with no ODP/ADP" } else { "" }
                ));
                self.negotiation = None;
                self.start_pump_with(Some(Modulation::V34Duplex), lead_in);
            }
            // 8.1.1: a far end that sent the plain answering tone of V.25 does
            // not speak V.8, and the call goes on "in accordance with Annex
            // A/V.32 bis, ITU-T T.30, or other appropriate Recommendations" --
            // which here means the modulation +MS named, exactly as before any
            // of this existed.
            v8line::Status::NoNegotiation => {
                self.negotiation = None;
                // ANSam ran out with no CM: a caller from before V.8, which
                // says nothing until it hears its own answer. Annex A/V.32bis
                // has the answerer offer each in turn.
                if self.role == Role::Answering && self.at.modulation.automode {
                    self.offering = Some((0, self.call_samples));
                    self.forced_carrier = Some(self.automode_offer(0));
                    self.line_notes.push("automode: no CM; offering V.32bis, V.22bis, Bell and V.21 in turn".to_owned());
                }
                self.start_pump(None);
            }
            // Nothing in common, or nothing heard. Both ends know, which is
            // the difference between this and a minute of silence.
            v8line::Status::Failed => {
                self.negotiation = None;
                // The far end answered, and then went quiet: see
                // `rescue_quick_connect`.
                if std::mem::take(&mut self.quick_rescue) {
                    self.line_notes.push("V.92 quick connect: no JM to the CM either; hanging up".to_owned());
                    self.end_call(Ended::CarrierLost);
                } else {
                    self.end_call(Ended::NoAnswer);
                }
            }
        }
        out
    }

    /// Build the data pump and let its own start-up begin.
    ///
    /// `chosen` is what V.8 agreed, where it ran. Without one the modulation
    /// is whichever `+MS` named.
    fn start_pump(&mut self, chosen: Option<Modulation>) {
        self.start_pump_with(chosen, 0.0);
    }

    /// Build the pump with V.8's handover silence still to run.
    fn start_pump_with(&mut self, chosen: Option<Modulation>, lead_in: f64) {
        let role = self.role;
        let forced = if chosen.is_none() { self.forced_carrier.take() } else { None };
        let carrier = if let Some(forced) = forced { forced.to_owned() } else { match chosen {
            // Both ends said V.91 in V.8: "operation shall proceed as specified
            // in ITU-T V.90, V.91, or V.92" (6.3/V.8), and a V.91 pair has no
            // halves to choose.
            Some(_) if self.v91 => "V91".to_owned(),
            // V.8's joint menu named a V.90 server for this end to be the
            // analogue half of (9.1.1/V.90).
            // What V.8 agreed is V.34's bit either way; which V.90-family
            // modulation this end asked to be is what +MS said.
            Some(Modulation::V34Duplex) if self.pcm_role == Some(PcmRole::Analogue) => {
                match self.ordinary_carrier() {
                    "V92" => "V92".to_owned(),
                    _ => "V90".to_owned(),
                }
            }
            Some(Modulation::V34Duplex) if self.pcm_role == Some(PcmRole::Digital) => {
                match self.ordinary_carrier() {
                    "V92" => "V92S".to_owned(),
                    _ => "V90S".to_owned(),
                }
            }
            // A caller that offered V.34 and no PCM to a server offering x2:
            // V.34's answer modem, which an x2 client's marker turns into x2.
            // V.8 bis agreed K56flex: V.34's answer modem, whose INFO1a
            // says K56flex where the caller's INFO1c accepts it.
            Some(Modulation::V34Duplex) if self.k56_agreed && self.serves_k56() => "K56S".to_owned(),
            Some(Modulation::V34Duplex) if self.serves_x2() => "X2S".to_owned(),
            // An x2 client calling: V.8 agreed V.34, and phase 2 says the rest.
            Some(Modulation::V34Duplex) if self.dials_x2() => "X2".to_owned(),
            // V.8 bis agreed K56flex with this end calling: V.34's call
            // modem, whose INFO1c says K56flex, and K56flex after it.
            Some(Modulation::V34Duplex) if self.k56_agreed && self.dials_k56() => "K56".to_owned(),
            Some(Modulation::V34Duplex) => "V34".to_owned(),
            // V.8 cannot tell the two apart, so what it agreed does not
            // change which of them was asked for. Anything else -- a far end
            // that offered it when this end had chosen V.22bis, say -- takes
            // the faster carrier, since there is no reason to hold back.
            Some(Modulation::V32bis) => match self.ordinary_carrier() {
                chosen @ ("V32" | "V32B" | "V32T") => chosen.to_owned(),
                _ => "V32B".to_owned(),
            },
            Some(Modulation::V22bis) => "V22B".to_owned(),
            // Nothing else is ever offered, so nothing else can come back.
            // Except that V.34 without V.8 is not V.34: 11.1.1.3 sends a call
            // whose far end answered with a plain ANS on to V.32bis's own
            // start-up, and so does a V.8 that was turned off.
            _ => match self.ordinary_carrier() {
                "V34" | "V90" | "V92" | "V91" | "X2" | "K56" => "V32B".to_owned(),
                other => other.to_owned(),
            },
        } };
        let offered = self.offering.is_some() && role == Role::Answering;
        self.pump = Some(match carrier.as_str() {
            "V90" => {
                let mut analogue = v90::startup::Analogue::new(self.fs, lead_in);
                analogue.set_pinned(self.pinned_rate);
                Pump::V90(Box::new(analogue))
            }
            "V90S" => Pump::V90Server(Box::new(v90::server::Line::new(self.fs, self.server_info0d(), lead_in))),
            "X2S" => Pump::V90Server(Box::new(v90::server::Line::x2(self.fs, lead_in))),
            "K56S" => Pump::V90Server(Box::new(v90::server::Line::k56(self.fs, lead_in))),
            // U.S. Robotics x2's client: V.34's call modem until the server shows
            // x2, its marker, and x2 from there; V.34 to the end if it does not.
            "X2" => Pump::X2(Box::new(x2::analogue::Line::new(self.fs))),
            "K56" => Pump::K56(Box::new(k56::client::Line::new(self.fs))),
            "V91" => {
                // Transparent mode is asked for and not insisted on (8.7): a
                // route that turns an octet over is granted nothing, and the
                // call goes on in V.90's coding.
                let settings = v91::modem::Settings {
                    law: if self.network_a_law { v90::ucode::Law::A } else { v90::ucode::Law::Mu },
                    transparent: true,
                    ..v91::modem::Settings::default()
                };
                Pump::V91(Box::new(v91::line::Line::new(self.fs, settings, lead_in)))
            }
            "V92S" => {
                let pcm_upstream = self.pcm_upstream;
                // The short phase 2 is asked for along with the short phase
                // 1 being answered, and runs if the caller asks as well.
                let wish = match self.quick_connect {
                    QuickConnect::Off => v90::server::wish(pcm_upstream),
                    _ => v90::server::wish_short(pcm_upstream),
                };
                let mut line = v90::server::Line::new(self.fs, self.server_info0d(), lead_in).with_v92(wish);
                // After a QCA1d the rest of short Phase 1 is this pump's:
                // QTS, ANSpcm and the wait for TONEq (9.2.4.3/V.92).
                if let Some(quick) = self.quick.filter(|q| q.role == PcmRole::Digital) {
                    line = line.after_quick(quick.uqts, quick.level);
                }
                line.modem_mut().set_pinned_upstream(self.pinned_upstream);
                Pump::V90Server(Box::new(line))
            }
            // The analogue half of V.92: its INFO0a says V.92, and its INFO1a
            // asks for PCM upstream (Table 18) when the server's INFO1d
            // allows it and this end wants it; otherwise the call is V.90's
            // or V.34's exactly as before (9.3).
            "V92" => {
                // A short phase 2 (9.4/V.92) on a connection whose last call
                // had PCM upstream, which is the INFO1a asking for one
                // promises; that call's round trip goes with it, since this
                // end will not measure one.
                let memo = self
                    .quick_memo
                    .filter(|memo| memo.pcm_upstream && self.pcm_upstream && self.quick_connect != QuickConnect::Off);
                let wish = v34::phase2::V92Wish {
                    capable: true,
                    short_phase2: memo.is_some(),
                    pcm_upstream: self.pcm_upstream,
                    ..v34::phase2::V92Wish::default()
                };
                let mut analogue = v90::startup::Analogue::new(self.fs, lead_in).with_v92(wish, lead_in);
                analogue.set_remembered_round_trip(memo.map(|memo| f64::from(memo.round_trip_ms) / 1000.0));
                // DIL off only on the fast path: after a quick connect Ja asks
                // for none, and on every other start-up for V.90's.
                analogue.set_after_quick(self.quick.is_some_and(|q| q.role == PcmRole::Analogue));
                // After a quick connect the digital modem is in Phase 2
                // before this end is (9.2.4.3/V.92): a far end still silent
                // a round trip and 9.4.2.2.2's wait later is not, and the
                // call is better off back at V.8 than at phase 2's limit.
                if self.quick.is_some_and(|q| q.role == PcmRole::Analogue) {
                    analogue.expect_far_end_within(QUICK_PHASE2_WAIT + self.quick_round_trip());
                }
                analogue.set_pinned(self.pinned_rate);
                analogue.set_pinned_upstream(self.pinned_upstream);
                Pump::V90(Box::new(analogue))
            }
            "V34" => {
                let role = match role {
                    Role::Calling => v34::phase2::Role::Call,
                    Role::Answering => v34::phase2::Role::Answer,
                };
                let phase2 = v34::phase2::Modem::with_symbol_rate(role, self.fs, self.v34_symbol_rate);
                let mut modem = v34::startup::Modem::with_phase2(phase2, self.fs);
                let asks = v34::training::Asks {
                    auxiliary: Some(self.v34_auxiliary_enabled()),
                    automatic: Some(self.at.regs.get(V34_AUTOMATIC_REGISTER) == Ok(1)),
                    max_rate: self.v34_rate,
                    ..modem.asks()
                };
                modem.set_asks(asks);
                modem.set_echo_use(self.echo_use());
                Pump::V34(Box::new(modem))
            }
            "V32" | "V32B" | "V32T" => {
                let hs_role = match role {
                    Role::Calling => v32::startup::Role::Calling,
                    Role::Answering => v32::startup::Role::Answering,
                };
                // Offer what this receiver can actually demodulate, and no
                // more: offering a rate and then failing to read it is worse
                // than never offering it. Both of these are read here --
                // 4800 by 2.4.2 and 9600 by the nonredundant coding of
                // 2.4.1.1, which is the alternative every V.32 modem is
                // required to be able to fall back on. Trellis coding is not,
                // so B8 of the rate signal stays clear.
                //
                // And only within the range +MS allows. <max_rate> is "the
                // highest value at which the DCE may establish a connection",
                // which is not advice: a modem that offers 9600 to a terminal
                // that asked for at most 4800 will get 9600, because the far
                // end has no way to know it was not meant.
                let (lowest, highest) = self.rate_range();
                // V.250's two carriers are two different ceilings. V.32 stops
                // at 9600 and V.32bis goes to 14 400, and a terminal that
                // asked for the first is not to be given the second -- which
                // is also how to make this modem interwork with a far end that
                // says V.32bis and cannot hold it.
                // V.32terbo goes to 19 200 (B13 and B14 of the rate signal).
                let ceiling = match carrier.as_str() {
                    "V32" => 9600,
                    "V32T" => 19_200,
                    _ => 14_400,
                };
                let offer = v32::startup::rate_signal(
                    v32::startup::Rates::between(lowest, highest.min(ceiling)),
                );
                let mut modem = v32::startup::Modem::new(hs_role, offer, self.fs);
                modem.set_echo_use(self.echo_use());
                // A calling V.32 pump waits for AC before AA, with or without
                // automode (see `Listening` in `v32::startup`).
                Pump::V32(Box::new(modem))
            }
            "B103" => {
                let hs_role = match role {
                    Role::Calling => bell103::Role::Originate,
                    Role::Answering => bell103::Role::Answer,
                };
                Pump::Bell103(Box::new(bell103::Modem::new(hs_role, self.fs)))
            }
            "V21" => {
                let hs_role = match role {
                    Role::Calling => bell103::Role::Originate,
                    Role::Answering => bell103::Role::Answer,
                };
                if offered {
                    Pump::Bell103(Box::new(bell103::Modem::marking_with_plan(v21::DATA, hs_role, self.fs)))
                } else {
                    Pump::Bell103(Box::new(bell103::Modem::with_plan(v21::DATA, hs_role, self.fs)))
                }
            }
            "B212" => {
                let hs_role = match role {
                    Role::Calling => bell103::Role::Originate,
                    Role::Answering => bell103::Role::Answer,
                };
                // A ceiling of 300 asks for the 103 inside it, and gets one.
                if self.rate_range().1 < 1200 {
                    Pump::Bell103(Box::new(bell103::Modem::new(hs_role, self.fs)))
                } else {
                    Pump::Bell212(Box::new(bell212::Modem::new(hs_role, self.fs)))
                }
            }
            "B202" => {
                let hs_role = match role {
                    Role::Calling => bell103::Role::Originate,
                    Role::Answering => bell103::Role::Answer,
                };
                Pump::Bell202(Box::new(bell202::Modem::new(hs_role, self.fs)))
            }
            // Both ends of a leased circuit are the same: each starts its
            // synchronizing signal at once (clause 8/V.33), whichever of D
            // and A put it on the line. A ceiling under 14 400 is 12 000.
            "V33" => {
                let most = if self.rate_range().1 >= 14_400 { v33::Rate::R14400 } else { v33::Rate::R12000 };
                Pump::V33(Box::new(v33::Modem::new(most, self.fs)))
            }
            "V23C" | "V23S" => {
                let hs_role = match role {
                    Role::Calling => bell103::Role::Originate,
                    Role::Answering => bell103::Role::Answer,
                };
                let m = &self.at.modulation;
                let plan = if carrier == "V23S" {
                    // A ceiling under 1200 asks for mode 1, which is 600.
                    v23::Plan::HalfDuplex { speed: v23::Speed::at_most(m.max_rate) }
                } else {
                    // V.250 6.4.1: the receive rates select the direction.
                    // With none, the end that calls receives the forward
                    // channel, as a videotex terminal does.
                    let rx_limit = if m.max_rx_rate != 0 { m.max_rx_rate } else { m.min_rx_rate };
                    let receives_forward =
                        if rx_limit != 0 { f64::from(rx_limit) > v23::BACKWARD_BAUD } else { role == Role::Calling };
                    let forward_limit = if receives_forward && m.max_rx_rate != 0 { m.max_rx_rate } else { m.max_rate };
                    v23::Plan::Asymmetric {
                        speed: v23::Speed::at_most(forward_limit),
                        caller_receives_forward: (role == Role::Calling) == receives_forward,
                    }
                };
                Pump::V23(Box::new(v23::Modem::new(plan, hs_role, self.fs)))
            }
            "V26" | "V26ALTB" | "V26B" => {
                let hs_role = match role {
                    Role::Calling => bell103::Role::Originate,
                    Role::Answering => bell103::Role::Answer,
                };
                let plan = match carrier.as_str() {
                    "V26" => v26::Plan::FourWire(v26::Coding::A),
                    "V26ALTB" => v26::Plan::FourWire(v26::Coding::B),
                    // V.26 bis has no negotiation: the rate is what +MS says.
                    _ => v26::Plan::Bis { rate: if self.rate_range().1 >= 2400 { 2400 } else { 1200 } },
                };
                Pump::V26(Box::new(v26::Modem::new(plan, hs_role, self.fs)))
            }
            "V26T" => {
                let hs_role = match role {
                    Role::Calling => bell103::Role::Originate,
                    Role::Answering => bell103::Role::Answer,
                };
                let ceiling = if self.rate_range().1 >= 2400 { 2400 } else { 1200 };
                let mut modem = v26::ter::Modem::new(hs_role, ceiling, self.fs);
                modem.set_echo_use(self.echo_use());
                Pump::V26ter(Box::new(modem))
            }
            _ => {
                let hs_role = match role {
                    Role::Calling => v22bis::handshake::Role::Calling,
                    Role::Answering => v22bis::handshake::Role::Answering,
                };
                // +MS carries a maximum rate and it is not decoration. The
                // sixteen points of 2400 need about 20 dB of signal to noise
                // to be told apart and the four of 1200 need about 13, so on
                // a line that cannot give the first, 2400 is not the faster
                // connection but the one that carries nothing.
                let ceiling = if self.rate_range().1 >= 2400 {
                    v22bis::Rate::Bps2400
                } else {
                    v22bis::Rate::Bps1200
                };
                Pump::V22bis(Box::new(v22bis::handshake::Modem::at_most(
                    hs_role, ceiling, self.fs,
                )))
            }
        });
        if offered {
            // ANSam has been the answer tone; each offer starts on its own
            // signal (automode).
            self.pump = self.pump.take().map(Pump::past_answer_tone);
        }
        self.state = State::Handshaking;
    }

    /// The calling modem's automode ear, one sample: while nothing the call
    /// has heard yet says what the far end is. Put away once it has (V.8's
    /// ANSam, V.32's AC, a pump past its opening).
    fn hear_pre_v8(&mut self, line: f64) -> Option<automode::Answer> {
        let listening = self.state == State::Handshaking
            && (self.bis.is_some()
                || self.negotiation.as_ref().is_some_and(|n| !n.heard_answer())
                || match self.pump.as_ref() {
                    // V.8 heard a plain ANS and gave the line to V.32bis,
                    // which now sends AA and waits for AC.
                    Some(Pump::V32(m)) => matches!(m.phase(), "listening" | "AA"),
                    // An answer tone is being heard and V.8 has it: V.8's
                    // own V.21 frames come next, and 1650 Hz is in them.
                    None | Some(_) => false,
                });
        if !listening {
            // A V.8 answer tone, or a pump that has gone past its opening:
            // the ear has nothing left to decide.
            if self.state != State::Handshaking
                || self.pump.as_ref().is_some_and(|p| !matches!(p, Pump::V32(_)))
                || matches!(self.pump.as_ref(), Some(Pump::V32(m)) if !matches!(m.phase(), "listening" | "AA"))
            {
                self.pre_v8_ear = None;
            }
            return None;
        }
        // Over our own AA, a V.32bis answerer may send ones until it hears
        // that AA, then AC (see `automode`): give it the time to change.
        let blocks = if matches!(self.pump.as_ref(), Some(Pump::V32(m)) if m.phase() == "AA") {
            automode::BLOCKS_HELD_OVER_AA
        } else {
            automode::BLOCKS_HELD
        };
        self.pre_v8_ear.as_mut()?.feed_for(line, blocks)
    }

    /// The carrier of the answering automode's offer `index`.
    ///
    /// The V.32bis offer is V.32terbo when `+MS` asked for V.32terbo. A V.32bis
    /// caller ignores the two extra rate bits, so this costs nothing.
    fn automode_offer(&self, index: usize) -> &'static str {
        match automode::OFFERS[index] {
            "V32B" if self.ordinary_carrier() == "V32T" => "V32T",
            other => other,
        }
    }

    /// The answering modem's automode: keep the offer the caller answered,
    /// or move on to the next once it has had [`automode::OFFER_FOR`].
    /// True when the pump was replaced on this sample.
    fn next_offer(&mut self) -> bool {
        let Some((index, since)) = self.offering else { return false };
        let Some(pump) = self.pump.as_ref() else { return false };
        if pump.heard_caller() {
            self.line_notes.push(format!("automode: the caller answered {}", automode::OFFERS[index]));
            self.offering = None;
            return false;
        }
        if (self.call_samples - since) as f64 >= automode::OFFER_FOR * self.fs {
            let next = index + 1;
            if next >= automode::OFFERS.len() {
                // Nothing answered any of them: what the pump says now is
                // what the call does.
                self.offering = None;
                return false;
            }
            self.offering = Some((next, self.call_samples));
            self.forced_carrier = Some(self.automode_offer(next));
            self.pump = None;
            self.start_pump(None);
            return true;
        }
        false
    }

    /// The round trip a quick connect to this number is expected to have:
    /// the memo's, or [`QUICK_ROUND_TRIP`] when it has none.
    fn quick_round_trip(&self) -> f64 {
        self.quick_memo
            .map(|memo| f64::from(memo.round_trip_ms) / 1000.0)
            .filter(|&rtd| rtd > 0.0)
            .unwrap_or(QUICK_ROUND_TRIP)
    }

    /// A quick connect whose far end never joined Phase 2: no INFO0d and no
    /// tone B a round trip and 2.5 s after the hand-over (see
    /// [`v90::startup::Analogue::expect_far_end_within`]). The memo that
    /// asked for it is forgotten now rather than at hang-up, and the call
    /// goes back to V.8 with a CM and no QC1a (see
    /// [`v8line::Modem::resuming_at_cm`]): a full start-up if the far end
    /// answers it, and the call ended a few seconds later if not.
    ///
    /// live-1795315036: a NetZero server heard TONEq, stopped ANSpcm, and 75
    /// ms later sent 10 ms of the most negative codeword and then nothing,
    /// and this end held the call in Phase 2 until the user hung up.
    fn rescue_quick_connect(&mut self) {
        let round_trip = self.quick_round_trip();
        if let (Some(memos), Some(number)) = (self.memos.as_mut(), self.dialled.as_ref()) {
            memos.forget(number);
        }
        self.memo_spent = false;
        self.quick_memo = None;
        self.line_notes.push(
            "V.92 quick connect: no INFO0d or tone B after TONEq; memo dropped, CM for a full start-up".to_owned(),
        );
        self.pump = None;
        self.quick = None;
        self.declared_lapm = false;
        self.pcm_role = None;
        self.v91 = false;
        self.negotiation = self.v8_end().map(|n| n.resuming_at_cm(QUICK_RESCUE_PATIENCE + round_trip));
        self.quick_rescue = self.negotiation.is_some();
        if self.negotiation.is_none() {
            self.end_call(Ended::CarrierLost);
        }
    }

    /// End the call and tell the terminal why.
    /// Start an HST call: the answer tone from the end that answers, the
    /// session once it has been heard and is over at the end that called.
    ///
    /// `+MS`'s minimum and maximum rates choose which forward rates are
    /// offered in the link request; zero in either is no limit (V.250 6.4.1).
    fn place_hst_call(&mut self, role: Role) {
        let (lo, hi) = (self.at.modulation.min_rate, self.at.modulation.max_rate);
        let fits = |r: &hst::Rate| {
            let bps = r.bits_per_second();
            bps >= lo && (hi == 0 || bps <= hi)
        };
        let first = HST_RATES.iter().position(fits);
        let last = HST_RATES.iter().rposition(fits);
        let rates: &'static [hst::Rate] = match (first, last) {
            (Some(a), Some(b)) => &HST_RATES[a..=b],
            _ => &HST_RATES,
        };
        self.since_dial_ms = 0;
        self.call_samples = 0;
        self.line_notes.clear();
        self.rate = 0;
        self.transmit_rate = 0;
        self.ec = None;
        self.pump = None;
        self.negotiation = None;
        self.bis = None;
        self.announce = None;
        self.far_menu = None;
        self.far_octets.clear();
        self.v34_report = None;
        self.far_ec.clear();
        self.recovered.clear();
        self.outbound.clear();
        self.state = State::Handshaking;
        let side = match role {
            Role::Calling => hst::Side::Caller,
            Role::Answering => hst::Side::Answerer,
        };
        // The original Courier HST of 1986: one forward rate and the slower
        // back channel, which is what it had before 14 400 and 450 came.
        let cfg = if self.at.modulation.carrier == "HST96" {
            hst::Config { rates: &HST_RATES[1..2], back: hst::BackRate::B300, mnp5: self.at.mnp5, ..hst::Config::default() }
        } else {
            hst::Config { rates, mnp5: self.at.mnp5, ..hst::Config::default() }
        };
        self.hst = Some(hst::call::Call::new(self.fs, side, cfg));
    }

    /// One sample of an HST call.
    fn carry_hst(&mut self, line: f64) -> f64 {
        let Some(call) = self.hst.as_mut() else { return 0.0 };
        if let Some(ms) = self.hst_closing_ms.as_mut() {
            // The terminal has been told OK already; this is only the LD
            // getting out before the line goes on hook.
            let out = call.step(line);
            while call.poll_event().is_some() {}
            *ms += 1;
            if f64::from(*ms) >= HST_LD_MS * self.fs / 1000.0 {
                self.hst = None;
                self.hst_closing_ms = None;
            }
            return out;
        }
        let was = call.phase_name();
        let out = call.step(line);
        let now = call.phase_name();
        if now != was {
            self.line_notes.push(format!("HST: {now}"));
        }
        if matches!(self.state, State::Data | State::OnlineCommand)
            && !self.outbound.is_empty()
            && let Some(session) = call.session_mut()
            && session.backlog() < HST_BACKLOG
        {
            session.send(&std::mem::take(&mut self.outbound));
        }
        while let Some(event) = self.hst.as_mut().and_then(hst::call::Call::poll_event) {
            match event {
                hst::session::Event::Connected { rate, back } => {
                    let bps = rate.bits_per_second();
                    self.rate = bps;
                    self.transmit_rate = bps;
                    self.line_notes.push(format!("HST: MNP up, {bps} forward, {} back", back_bps(back)));
                    self.state = State::Data;
                    self.escape.reset();
                    // V.250 Table 24: MNP is V.42 Annex A's alternative protocol.
                    if self.at.config.report_error_control {
                        self.at.emit(ResultCode::Extended("+ER: ALT".to_owned()));
                    }
                    // What a Courier said: the rate, ARQ for error control
                    // and the modulation.
                    let code = if self.at.config.x == 0 {
                        ResultCode::Connect
                    } else {
                        ResultCode::ConnectText(format!("{bps}/ARQ/HST"))
                    };
                    self.at.emit(code);
                }
                hst::session::Event::Rate(rate) => {
                    let bps = rate.bits_per_second();
                    if self.rate != 0 {
                        self.rate = bps;
                        self.transmit_rate = bps;
                    }
                    self.line_notes.push(format!("HST: forward channel retraining at {bps}"));
                }
                hst::session::Event::Holding(which) => {
                    let what = match which {
                        hst::Holding::Forward => "sending on the forward channel",
                        hst::Holding::Back => "sending on the back channel",
                    };
                    self.line_notes.push(format!("HST: {what}"));
                }
                hst::session::Event::Disconnected => {
                    self.end_call(Ended::CarrierLost);
                    return out;
                }
            }
        }
        if self.state == State::Handshaking && self.since_dial_ms > HST_WAIT_MS {
            let heard = self.hst.as_ref().is_some_and(hst::call::Call::started);
            self.end_call(if heard { Ended::CarrierLost } else { Ended::NoAnswer });
        }
        out
    }

    fn end_call(&mut self, why: Ended) {
        if std::env::var_os("MODEM_TRACE").is_some() {
            eprintln!("[modem] end_call: {why:?} in {:?}", self.state);
        }
        self.drop_call();
        self.at.emit(match why {
            Ended::LocalRequest => ResultCode::Ok,
            // 6.3.1: what a dial that did not get there reports.
            Ended::Aborted => ResultCode::NoCarrier,
            Ended::CarrierLost | Ended::NoErrorControl | Ended::NoCompression => {
                ResultCode::NoCarrier
            }
            Ended::NoAnswer => ResultCode::NoAnswer,
        });
    }

    /// End the call, leaving what the terminal is told to whoever asked.
    fn drop_call(&mut self) {
        // A fax call is a call too, and putting the line down has to stop it
        // -- otherwise the only way out of a fax that has gone wrong is to
        // close the program. What it learned is kept for the window.
        if self.fax.is_some() {
            self.fax_result = self.fax.take();
        }
        // A memo that was spent on a call the far end answered, and that did
        // not get the call to data mode, is not one to spend again.
        let answered = self.pump.is_some() || self.negotiation.as_ref().is_some_and(v8line::Modem::heard_answer);
        if std::mem::take(&mut self.memo_spent)
            && answered
            && self.learned.is_none()
            && let (Some(memos), Some(number)) = (self.memos.as_mut(), self.dialled.as_ref())
        {
            memos.forget(number);
        }
        self.pump = None;
        self.varc = None;
        self.dialling = None;
        self.dtmf_out.clear();
        if let Some(session) = self.hst.as_mut().and_then(hst::call::Call::session_mut) {
            // MNP's LD, for whatever it is worth with the line going down
            // under it: the far end's link notices the silence regardless.
            session.hang_up();
        }
        self.hst = None;
        self.hst_closing_ms = None;
        self.negotiation = None;
        self.quick_rescue = false;
        self.bis = None;
        self.rate = 0;
        self.transmit_rate = 0;
        self.ec = None;
        // A call that ends before its CONNECT went out never connected, and
        // the terminal is about to be told why instead.
        self.announce = None;
        self.outbound.clear();
        self.escape.reset();
        self.state = State::Command;
    }
}

/// The forward rates an HST call may offer, slowest first.
static HST_RATES: [hst::Rate; 5] = [hst::Rate::R7200, hst::Rate::R9600, hst::Rate::R12000, hst::Rate::R14400, hst::Rate::R16800];
/// How long an HST call may take from going off hook to MNP being up.
const HST_WAIT_MS: u32 = 60_000;
/// Octets an HST call holds unacknowledged before it stops taking more from
/// the terminal.
const HST_BACKLOG: usize = 4096;
/// How long the line is held after `ATH` for MNP's LD to get out, in
/// milliseconds: the frame at 450 bit/s with a flag either side, and margin.
const HST_LD_MS: f64 = 1000.0;

fn back_bps(back: hst::BackRate) -> u32 {
    match back {
        hst::BackRate::B450 => 450,
        hst::BackRate::B300 => 300,
    }
}

/// A sound card as it is, cut down to the rate of the modem: what has been
/// heard since the modem was last stepped, and what it then said.
#[derive(Debug, Default, Clone, Copy)]
struct Narrow {
    sum: f64,
    count: f64,
    owed: f64,
    said: f64,
}

/// How long a V.ARC call waits to hear another end before giving up.
const VARC_WAIT_MS: u32 = 120_000;
/// Seconds of silence between V.8 finding V.ARC at both ends and this end
/// letting go of the line for it: longer than a sound card holds.
const VARC_AFTER_V8: f64 = 0.4;

/// How long a V.ARC call that was up may hear nothing before it is over.
const VARC_DEAF_SECONDS: f64 = 5.0;

/// Octets a V.ARC call will hold unacknowledged before it stops taking more
/// from the terminal.
const VARC_BACKLOG: usize = 256 * 1024;

/// Scale a recording so that it fits, and report what it was scaled by.
///
/// A modem's output is not bounded by one. The pulse shaping sums the tails of
/// several symbols, so the peak runs well above the average, and two modems on
/// one pair sum again on top of that: a V.22bis call between two of these
/// reaches about one and a half. Written to a sixteen-bit file as it stands,
/// every one of those peaks comes back clipped, and every measurement made
/// from the file afterwards is of something else.
///
/// The level is not information. A real line delivers whatever it delivers,
/// which is why a receiver has gain control at all, so scaling a recording to
/// fit loses nothing that was in it.
pub fn fit_to_scale(samples: &mut [f32], target: f32) -> f32 {
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if peak <= 0.0 {
        return 1.0;
    }
    let gain = target / peak;
    if gain >= 1.0 {
        return 1.0;
    }
    for s in samples.iter_mut() {
        *s *= gain;
    }
    gain
}

/// What a far end's XID command offers in the way of compression, in words.
///
/// Both algorithms where it names both: a command says what the far end can
/// do (V.44 7.3), and a far end offering V.44 alone is saying something too.
fn offered(xid: &ec::Xid) -> String {
    let mut said = Vec::new();
    if let (Some(c), Some(n2), Some(n7)) = (xid.compression, xid.codewords, xid.max_string)
        && c != ec::Compression::Neither
    {
        said.push(format!("V.42bis, {n2} codewords, strings to {n7}"));
    }
    if let Some(v44) = xid.v44
        && v44.compression != ec::Compression::Neither
    {
        said.push(format!(
            "V.44, {}/{} codewords, history {}/{}",
            v44.transmit.n2, v44.receive.n2, v44.transmit.n8, v44.receive.n8
        ));
    }
    if said.is_empty() { "none".to_owned() } else { said.join("; ") }
}

/// The compression a link is running, and on what terms.
///
/// V.44's two directions are sized apart (7.4), so its figures are this end's
/// sending over its receiving.
fn agreed_terms(agreed: ec::stack::Agreed) -> String {
    match agreed {
        ec::stack::Agreed::V42bis { params, in_band } => format!(
            "V.42bis, {} codewords, strings to {}{}",
            params.n2,
            params.n7,
            if in_band { ", followed in band" } else { "" }
        ),
        ec::stack::Agreed::V44 { transmit, receive } => format!(
            "V.44, {}/{} codewords, history {}/{}",
            transmit.n2, receive.n2, transmit.n8, receive.n8
        ),
    }
}

/// Octets as two hexadecimal digits each, with a space between.
fn hex(octets: &[u8]) -> String {
    octets.iter().map(|o| format!("{o:02X}")).collect::<Vec<_>>().join(" ")
}

/// Who made the far end, from the first block of its V.8 bis non-standard
/// field (8.5): a length octet, the T.35 country code, the length of the
/// provider code, and the provider code. `None` where there is no block.
fn far_maker(far: &v8::bis::Message) -> Option<String> {
    let field = &far.non_standard;
    let length = usize::from(*field.first()?);
    let body = field.get(1..1 + length)?;
    let country = *body.first()?;
    let code = body.get(2..2 + usize::from(*body.get(1)?))?;
    let place = match country {
        0xb5 => " (United States)",
        0xb4 => " (United Kingdom)",
        0x00 => " (Japan)",
        0x3d => " (France)",
        0x04 => " (Germany)",
        _ => "",
    };
    // As letters too where it is letters: some providers' codes spell a name.
    let text = if !code.is_empty() && code.iter().all(u8::is_ascii_alphanumeric) {
        format!(" ({})", String::from_utf8_lossy(code))
    } else {
        String::new()
    };
    Some(format!("T.35 {country:02X}{place}, provider {}{text}", hex(code)))
}

#[cfg(test)]
mod far_end_words {
    /// The recorded K56flex capabilities list has a non-standard block from
    /// the United States with a provider code of two octets.
    #[test]
    fn the_maker_comes_from_the_first_non_standard_block() {
        let far = datapump::k56::ns::capabilities(false);
        let words = super::far_maker(&far).expect("the list has a block");
        assert!(words.starts_with("T.35 B5 (United States), provider "), "{words}");
        assert_eq!(super::hex(&[0x00, 0xe0, 0x0f]), "00 E0 0F");
    }
}
