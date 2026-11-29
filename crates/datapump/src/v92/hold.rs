//! Modem-on-hold: the RT tone and the MH sequences of 8.9, and the transaction
//! of 9.10 that settles whether a hold is granted, for how long, and how the
//! call comes back.
//!
//! Everything here rides on what phase 2 already has. RT is Tone A or Tone B
//! (8.9.1), and an MH sequence is forty bits of the INFO DPSK (8.9.2, V.90
//! 8.2.3.1), so one [`dpsk::Transmitter`] sends both, and one
//! [`dpsk::Receiver`] with MH frames switched on hears them. The frame itself
//! is [`info::Mh`] (Table 32), with the T1 codes of Table 33 in [`info::T1`].
//!
//! A [`Transaction`] is one end of one exchange of Table 34, sample by sample:
//!
//! ```text
//! requester                              responder
//! RT (>= 50 ms) -------------------->    (data mode sees a retrain tone)
//!               <--------------------    RT
//! MHreq MHreq ... ------------------>
//!               <--------------------    MHack(T1) ... | MHnack ...
//! silence (granted)                      after 2 s of silence: ANSam for T1
//! MHcda | MHfrr (refused) ---------->    disconnect | silence, ANSam
//! ```
//!
//! What this module does not do is decide what happens to the call. A grant
//! leaves the requester silent ([`Status::Away`]) and the held end sending
//! ANSam ([`Status::Holding`]); a cleardown ends in
//! [`Outcome::ClearedDown`]; the return of the call is the owner's
//! (`v90::startup`).
//!
//! Readings the Recommendation leaves open, as the plan fixes them
//! (`docs/design/v92/plan.md`, section 4):
//!
//! - MOH Q2: the held modem keeps MHack going until the far end's RT has stood
//!   100 ms or the line has been silent 2 s, bounded by T1 (9.10.2.1).
//! - MOH Q3: MHnack's own 2 s + round trip starts once MHreq is no longer
//!   heard, and the requester still has its 10 s to choose (9.10.2.1).
//! - MOH Q4: the 2 s + round trip response timer starts at the first bit of
//!   the first initiating sequence; the wait for the far end's RT before it
//!   has its own bound, [`MH_RT_WAIT`] (9.10.1.1).
//! - MOH Q9: on glare the digital modem yields ([`MH_GLARE_YIELD_DIGITAL`]).
//! - MOH Q11: a reserved T1 in MHack is not a grant
//!   ([`MH_RESERVED_T1_IS_NO_GRANT`]).

use dsp::ToneDetector;

use crate::v34::dpsk::{self, Side};
use crate::v34::info::{Cleardown, Info, Mh, MhIndication, MhInformation, T1};

/// Which modem of the PCM pair this end is, which is what fixes its RT and its
/// carrier.
///
/// "A modem that transmits Tone A in its retrain procedures shall transmit
/// Tone RT as Tone A and detect Tone B" (8.9.1), and the other way round for
/// Tone B. In V.90 and V.92 the digital modem sends Tone B and the analogue
/// modem Tone A (V.92 9.7, as V.90 9.5); MH sequences go on the same carrier
/// as the INFO sequences, 1200 Hz from the digital modem and 2400 Hz with the
/// 1800 Hz guard from the analogue modem (V.90 8.2.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Analogue,
    Digital,
}

impl Role {
    /// The DPSK side this end sends on.
    pub fn side(self) -> Side {
        match self {
            Self::Analogue => Side::Answer,
            Self::Digital => Side::Call,
        }
    }

    /// The DPSK side the far end sends on.
    pub fn far_side(self) -> Side {
        match self {
            Self::Analogue => Side::Call,
            Self::Digital => Side::Answer,
        }
    }

    /// This end's RT: Tone A (2400 Hz) or Tone B (1200 Hz), 8.9.1.
    pub fn rt_hz(self) -> f64 {
        self.side().carrier()
    }

    /// The RT this end listens for.
    pub fn far_rt_hz(self) -> f64 {
        self.far_side().carrier()
    }
}

/// What a requester asks for with its initiating sequence (9.10.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// MHreq: "Request remote modem to go on-hold".
    Hold,
    /// MHclrd: "Request cleardown", with its reason (9.10.2.2).
    Cleardown(Cleardown),
    /// MHfrr: "Request fast reconnect" (9.10.2.3).
    FastReconnect,
}

impl Request {
    fn sequence(self) -> Mh {
        match self {
            Self::Hold => Mh::req(),
            Self::Cleardown(reason) => Mh::clrd(reason),
            Self::FastReconnect => Mh::frr(),
        }
    }
}

/// What a requester sends when its MHreq is refused: "the modem shall respond
/// with either MHcda or MHfrr within 10 s" (9.10.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AfterRefusal {
    /// MHcda: the call ends.
    Cleardown,
    /// MHfrr: the far end sends ANSam and the call comes back. The default:
    /// a terminal that asked for a hold and did not get one still wants its
    /// call.
    #[default]
    FastReconnect,
}

/// How this end answers a request, and what it does with a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Policy {
    /// MHack with this T1, or MHnack for `None` (9.10.2.1). V.250's `+PMHT`:
    /// 0 denies, 1 to 13 grant with the Table 33 code of the same number.
    pub grant: Option<T1>,
    pub after_refusal: AfterRefusal,
}

impl Policy {
    /// The policy `+PMHT=<n>` asks for (V.250 6.8.3): 0 denies, 1 to 13 grant
    /// with the T1 of Table 33 code `n`. Anything else denies.
    pub fn from_pmht(n: u8) -> Self {
        Self { grant: (1..=13).contains(&n).then(|| T1::from_code(n)), after_refusal: AfterRefusal::default() }
    }
}

/// A grant whose T1 code is reserved is not a grant (MOH Q11): the requester
/// takes the refusal path, MHcda or MHfrr, rather than holding for a time
/// Table 33 does not name.
pub const MH_RESERVED_T1_IS_NO_GRANT: bool = true;

/// When both ends start a transaction at once, or an MHclrd crosses an MHreq,
/// the digital modem gives up its own and answers the analogue modem's (MOH
/// Q9). No clause covers it.
pub const MH_GLARE_YIELD_DIGITAL: bool = true;

/// Silence before this end's RT when it leaves data mode: a retrain's
/// "silence for 70 ± 5 ms" (9.7.1.1, 9.7.2.1), because a hold request leaves
/// data mode the way a retrain does (MOH 9.3 pitfall 9).
pub const LEAD_SILENCE: f64 = 0.070;

/// RT before the first MH sequence: "at least 50 ms" (9.10.1). After an MH
/// sequence it may be 20 ms; this end's RT never follows its own MH sequence.
pub const RT_BEFORE_MH: f64 = 0.050;

/// How long the far end's RT has to stand to count as received (9.10.1.1).
/// A retrain's tone counts after "more than 50 ms" (9.7); the same here.
pub const RT_HEARD: f64 = 0.055;

/// The held modem stops MHack when "the remote modem's Tone RT has been
/// detected for 100 ms" (9.10.2.1).
pub const HELD_RT: f64 = 0.100;

/// ... or "silence has been detected for 2 s" (9.10.2.1).
pub const HELD_SILENCE: f64 = 2.0;

/// The initiator's patience: "2 s plus a round-trip delay" (9.10.1.1).
pub const RESPONSE_WAIT: f64 = 2.0;

/// The wait for the far end's RT before the first initiating sequence, plus
/// the round trip (MOH Q4). The Recommendation gives none; without one a far
/// end that never sends RT would hang the transaction.
pub const MH_RT_WAIT: f64 = 2.0;

/// A response stops when "the initiating sequence has not been detected for
/// 200 ms" (9.10.1.2).
pub const ABSENT: f64 = 0.200;

/// The refused requester's time to choose MHcda or MHfrr: "within 10 s"
/// (9.10.2.1).
pub const REFUSAL_CHOICE: f64 = 10.0;

/// The silence between MHfrr and ANSam: "silence for up to 80 ms"
/// (9.10.2.3). The held modem's MHack-to-ANSam gap has the same bound, and
/// this end sends ANSam at once after its last MHack.
pub const FRR_GAP: f64 = 0.020;

/// The MHfrr sender proceeds "once it has detected ANSam for 1 s"
/// (9.10.2.3).
pub const FRR_ANSAM: f64 = 1.0;

/// How long the end that answered MHfrr sends ANSam with nothing back: V.8's
/// own ANSam, 5 s (V.8 8.2.2), and a round trip.
pub const FRR_ANSWER_WAIT: f64 = 5.0;

/// How far past T1 a requester left away waits before it takes the call to be
/// over: the held modem's T1 starts at the end of its first MHack, which the
/// requester heard, but it has to wait out [`HELD_SILENCE`] before ANSam.
pub const AWAY_SLACK: f64 = HELD_SILENCE + 1.0;

/// Below this the far end's band is silent whatever has been heard before.
const SILENCE_FLOOR: f64 = 0.002;

/// A band that has fallen this far below the loudest the far end was is
/// silent too: 20 dB.
const SILENCE_SHARE: f64 = 0.1;

/// How far above what sits 150 Hz either side of it a tone has to stand to be
/// RT rather than DPSK or data. The retrain watch's figure
/// (`v34::training`).
const TONE_CLEAR: f64 = 6.0;

/// Below this a tone is not there at all.
const TONE_AUDIBLE: f64 = 0.008;

/// ANSam's level, as phase 1 sends it (`v8.rs`).
const ANSAM_LEVEL: f64 = 0.35;

/// A tone, told from a DPSK stream on the same carrier by being one: all of
/// its energy at its own frequency and next to none 150 Hz off.
///
/// RT and MH share a carrier (pitfall 2 of MOH 9.3), so a steady tone is also
/// a run of zero bits. This only ever reports "tone"; the owner also asks that
/// no MH frame has been heard in the meantime.
#[derive(Debug, Clone)]
struct ToneWatch {
    on: ToneDetector,
    below: ToneDetector,
    above: ToneDetector,
    /// Seconds the tone has stood clear.
    held: f64,
}

impl ToneWatch {
    fn new(hz: f64, fs: f64) -> Self {
        Self {
            on: ToneDetector::new(hz, 10.0, fs),
            below: ToneDetector::new(hz - 150.0, 10.0, fs),
            above: ToneDetector::new(hz + 150.0, 10.0, fs),
            held: 0.0,
        }
    }

    fn feed(&mut self, x: f64, dt: f64) {
        self.on.feed(x);
        self.below.feed(x);
        self.above.feed(x);
        let a = self.on.amplitude();
        let clear = a > TONE_CLEAR * self.below.amplitude().max(self.above.amplitude()) && a > TONE_AUDIBLE;
        self.held = if clear { self.held + dt } else { 0.0 };
    }
}

/// ANSam as phase 1 sends it (V.8 7.2): 2100 Hz, its envelope between 0.8 and
/// 1.2 of its average at 15 Hz, and a phase reversal every 450 ms.
#[derive(Debug, Clone)]
struct Ansam {
    tone: dsp::Nco,
    modulation: dsp::Nco,
    t: f64,
    dt: f64,
}

impl Ansam {
    fn new(fs: f64) -> Self {
        Self {
            tone: dsp::Nco::new(v8::ansam::ANSWER_TONE, fs),
            modulation: dsp::Nco::new(v8::ansam::MODULATION_RATE, fs),
            t: 0.0,
            dt: 1.0 / fs,
        }
    }

    fn next_sample(&mut self) -> f64 {
        self.t += self.dt;
        let sign = if ((self.t / 0.450) as u64).is_multiple_of(2) { 1.0 } else { -1.0 };
        let (m, _) = self.modulation.step();
        let (c, _) = self.tone.step();
        ANSAM_LEVEL * sign * (1.0 + v8::ansam::NOMINAL_DEPTH * m) * c
    }
}

/// How the transaction is going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// RT, an initiating sequence or a response on the line.
    Running,
    /// The requester's hold was granted with this T1, and it is silent: the
    /// line is the terminal's to use for the other call (9.10.2.1, "send
    /// silence"). The owner brings the call back.
    Away(T1),
    /// This end granted the hold and sends ANSam, for T1 from the end of its
    /// first MHack (9.10.2.1).
    Holding(T1),
    /// This end answered MHfrr and sends ANSam (9.10.2.3), waiting for the
    /// far end to come back.
    AnsweringReconnect,
    /// Over.
    Done(Outcome),
}

/// How a transaction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The end sending ANSam heard the far end's tone stand: the far end has
    /// come back and is retraining.
    ///
    /// 9.10.2.1 has the held modem wait for Phase 1 signals, QC or CM. Two of
    /// these modems come back by a retrain instead (V.250 6.3.7, "O0 ... to
    /// retrain after a hold transaction"); a QC or a CM is not looked for.
    Returned,
    /// The MHfrr sender heard ANSam for 1 s (9.10.2.3) and goes on as the
    /// calling modem.
    FastReconnectCall,
    /// "The modem shall disconnect" (9.10.2.1, 9.10.2.2), with the reason the
    /// MHclrd gave if there was one.
    ClearedDown(Option<Cleardown>),
    /// T1 ran out with nobody back (9.10.2.1), or, for the requester, T1 and
    /// the held modem's 2 s of silence before it.
    HoldExpired,
    /// No answer: "the modem shall complete the sequence in progress and
    /// either initiate a retrain or disconnect" (9.10.1.1). This end retrains.
    GaveUp(&'static str),
    /// A responder that heard the far end's RT and never an initiating
    /// sequence: it was a retrain after all (9.10.1.1).
    RetrainInstead,
}

/// What a transaction has to tell its owner, as it happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// An initiating sequence from the far end, the first time it is heard.
    Asked(MhIndication),
    /// A hold granted with this T1: heard in MHack by the requester, or sent
    /// in MHack by the responder.
    Granted(T1),
    /// A hold refused: MHnack heard by the requester (or an MHack with a
    /// reserved T1), or MHnack sent by the responder.
    Refused,
    /// The held end has started ANSam.
    Holding(T1),
}

/// Why this end is sending what it sends.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Purpose {
    /// An initiating sequence of this end's own, waiting for its response.
    Asking(Request),
    /// MHcda or MHfrr after the far end's MHnack.
    AfterNack(AfterRefusal),
    /// MHack in answer to MHreq.
    Granting(T1),
    /// MHnack in answer to MHreq.
    Refusing,
    /// MHcda in answer to MHclrd.
    AcknowledgingClear(Cleardown),
}

/// What goes out once the sequence in flight has gone (9.10.1, "every
/// sequence that is started shall be completed before any other signal").
#[derive(Debug, Clone, Copy, PartialEq)]
enum Then {
    Away(T1),
    Silence,
    /// Silence of [`FRR_GAP`] and ANSam: holding with this T1, or answering
    /// MHfrr.
    Ansam(Option<T1>),
    Done(Outcome),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    /// Silence before this end's RT.
    Lead { until: f64 },
    /// This end's RT, waiting for the far end's.
    Rt { since: f64, request: Request },
    /// A responder sending its RT, waiting for an initiating sequence.
    Listening { since: f64 },
    /// MH sequences back to back.
    Sending { sequence: Mh, purpose: Purpose, since: f64 },
    /// The sequence in flight finishing, then something else.
    Finishing { then: Then },
    /// Silence, then ANSam.
    Gap { until: f64, then_holding: Option<T1> },
    /// The MHfrr sender, silent, waiting for 1 s of ANSam.
    AwaitAnsam { since: f64 },
    /// The requester, silent, granted.
    Away { t1: T1, since: f64 },
    /// ANSam out.
    Ansam { holding: Option<T1>, since: f64 },
    Done(Outcome),
}

/// One end of one modem-on-hold transaction (9.10), at a sample rate.
#[derive(Debug, Clone)]
pub struct Transaction {
    role: Role,
    policy: Policy,
    /// The round trip the last phase 2 measured, in seconds.
    round_trip: f64,
    dt: f64,
    now: f64,
    tx: dpsk::Transmitter,
    rx: dpsk::Receiver,
    ansam: Ansam,
    far_rt: ToneWatch,
    far_ansam: v8::ansam::AnswerTone,
    /// The loudest the far end's band has been.
    peak: f64,
    /// Seconds the far end's band has been silent.
    silent: f64,
    /// Seconds ANSam has been heard without a break.
    ansam_heard: f64,
    /// The last MH sequence heard, and when.
    heard: Option<(Mh, f64)>,
    /// The first initiating sequence of each kind heard, for [`Event::Asked`].
    asked: Vec<MhIndication>,
    /// When the first frame of the sequence now going out began and ended.
    first_bit: Option<f64>,
    first_end: Option<f64>,
    /// When MHreq was last heard while this end refuses it (MOH Q3).
    nack_since_req: Option<f64>,
    /// What an initiator asks for once its RT has done its work.
    pending_request: Option<Request>,
    events: Vec<Event>,
    stage: Stage,
}

impl Transaction {
    fn new(role: Role, policy: Policy, round_trip: f64, fs: f64, stage: Stage) -> Self {
        Self {
            role,
            policy,
            round_trip: round_trip.max(0.0),
            dt: 1.0 / fs,
            now: 0.0,
            tx: dpsk::Transmitter::new(role.side(), fs),
            rx: dpsk::Receiver::new(role.far_side(), fs).with_mh(),
            ansam: Ansam::new(fs),
            far_rt: ToneWatch::new(role.far_rt_hz(), fs),
            far_ansam: v8::ansam::AnswerTone::new(fs),
            peak: 0.0,
            silent: 0.0,
            ansam_heard: 0.0,
            heard: None,
            asked: Vec::new(),
            first_bit: None,
            first_end: None,
            nack_since_req: None,
            pending_request: None,
            events: Vec::new(),
            stage,
        }
    }

    /// A requester, leaving data mode now: silence, RT, and `request` once
    /// the far end's RT or an MH response has been heard (9.10.1.1).
    /// `policy` is used if the far end's own request crosses this one.
    pub fn initiate(role: Role, request: Request, policy: Policy, round_trip: f64, fs: f64) -> Self {
        let mut t = Self::new(role, policy, round_trip, fs, Stage::Lead { until: LEAD_SILENCE });
        t.pending_request = Some(request);
        t
    }

    /// A responder that has heard the far end's RT in data mode: it sends its
    /// own RT and listens for an initiating sequence. With none in 2 s and a
    /// round trip, [`Outcome::RetrainInstead`].
    pub fn respond(role: Role, policy: Policy, round_trip: f64, fs: f64) -> Self {
        let mut t = Self::new(role, policy, round_trip, fs, Stage::Listening { since: 0.0 });
        t.tx.send(&[]);
        t
    }

    /// A responder whose first initiating sequence was heard by somebody else
    /// -- the ear its owner keeps on a retrain -- and which answers it at once
    /// per Table 34.
    pub fn answering(role: Role, heard: Mh, policy: Policy, round_trip: f64, fs: f64) -> Self {
        let mut t = Self::new(role, policy, round_trip, fs, Stage::Listening { since: 0.0 });
        t.heard = Some((heard, 0.0));
        t.answer(heard);
        t
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn status(&self) -> Status {
        match self.stage {
            Stage::Away { t1, .. } => Status::Away(t1),
            Stage::Ansam { holding: Some(t1), .. } => Status::Holding(t1),
            Stage::Ansam { holding: None, .. } => Status::AnsweringReconnect,
            Stage::Done(outcome) => Status::Done(outcome),
            _ => Status::Running,
        }
    }

    /// What has happened since this was last asked.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// What is going out, in words, for a status line.
    pub fn phase(&self) -> &'static str {
        match self.stage {
            Stage::Lead { .. } => "V.92 hold: silence before RT",
            Stage::Rt { .. } => "V.92 hold: RT, waiting for the far end's",
            Stage::Listening { .. } => "V.92 hold: RT, listening for MH",
            Stage::Sending { sequence, .. } => match sequence.indication {
                MhIndication::Req => "V.92 hold: MHreq",
                MhIndication::Ack => "V.92 hold: MHack",
                MhIndication::Nack => "V.92 hold: MHnack",
                MhIndication::Clrd => "V.92 hold: MHclrd",
                MhIndication::Cda => "V.92 hold: MHcda",
                MhIndication::Frr => "V.92 hold: MHfrr",
            },
            Stage::Finishing { .. } => "V.92 hold: finishing the MH sequence",
            Stage::Gap { .. } => "V.92 hold: silence before ANSam",
            Stage::AwaitAnsam { .. } => "V.92 hold: waiting for ANSam",
            Stage::Away { .. } => "V.92 hold: on hold (away)",
            Stage::Ansam { holding: Some(_), .. } => "V.92 hold: on hold, ANSam",
            Stage::Ansam { holding: None, .. } => "V.92 hold: ANSam for a fast reconnect",
            Stage::Done(_) => "V.92 hold: over",
        }
    }

    /// One line sample in, one out.
    pub fn step(&mut self, input: f64) -> f64 {
        self.now += self.dt;
        self.listen(input);
        self.advance();
        self.speak()
    }

    fn listen(&mut self, input: f64) {
        if let Some(Info::Mh(mh)) = self.rx.feed(input) {
            self.heard = Some((mh, self.now));
            self.hear(mh);
        }
        self.far_rt.feed(input, self.dt);
        self.far_ansam.feed(input);
        let level = self.rx.level();
        self.peak = self.peak.max(level);
        let quiet = level < SILENCE_FLOOR.max(self.peak * SILENCE_SHARE);
        self.silent = if quiet { self.silent + self.dt } else { 0.0 };
        self.ansam_heard = if self.far_ansam.is_ansam() { self.ansam_heard + self.dt } else { 0.0 };
    }

    /// Whether the far end's RT has stood `seconds`, with no MH sequence
    /// heard in that time (MOH 9.3 pitfall 2).
    fn far_rt_for(&self, seconds: f64) -> bool {
        self.far_rt.held >= seconds && self.heard.is_none_or(|(_, at)| self.now - at > seconds)
    }

    /// Seconds since a sequence with this indication was last heard, or
    /// infinity.
    fn since_heard(&self, indication: MhIndication) -> f64 {
        match self.heard {
            Some((mh, at)) if mh.indication == indication => self.now - at,
            _ => f64::INFINITY,
        }
    }

    fn answer(&mut self, mh: Mh) {
        let initiating = matches!(mh.indication, MhIndication::Req | MhIndication::Clrd | MhIndication::Frr);
        if initiating && !self.asked.contains(&mh.indication) {
            self.asked.push(mh.indication);
            self.events.push(Event::Asked(mh.indication));
        }
        let now = self.now;
        match mh.indication {
            // Table 34: MHreq gets MHack or MHnack.
            MhIndication::Req => match self.policy.grant {
                Some(t1) if t1.seconds().is_some() || t1 == T1::NoLimit => {
                    self.events.push(Event::Granted(t1));
                    self.switch(Mh::ack(t1), Purpose::Granting(t1), now);
                }
                _ => {
                    self.events.push(Event::Refused);
                    self.nack_since_req = Some(now);
                    self.switch(Mh::nack(), Purpose::Refusing, now);
                }
            },
            // MHclrd gets MHcda (9.10.2.2).
            MhIndication::Clrd => {
                let reason = match mh.information {
                    MhInformation::Reason(r) => r,
                    _ => Cleardown::Unknown(0),
                };
                self.switch(Mh::cda(), Purpose::AcknowledgingClear(reason), now);
            }
            // MHfrr gets silence and ANSam (9.10.2.3).
            MhIndication::Frr => self.stage = Stage::Finishing { then: Then::Ansam(None) },
            _ => {}
        }
    }

    /// Send `sequence` from the next frame boundary on.
    fn switch(&mut self, sequence: Mh, purpose: Purpose, since: f64) {
        self.first_bit = None;
        self.first_end = None;
        self.stage = Stage::Sending { sequence, purpose, since };
    }

    /// An MH sequence has just been heard.
    fn hear(&mut self, mh: Mh) {
        match self.stage {
            Stage::Listening { .. } => self.answer(mh),
            // Glare (MOH Q9): the far end's own initiating sequence while this
            // end is starting one.
            Stage::Rt { .. } | Stage::Sending { purpose: Purpose::Asking(_), .. }
                if matches!(mh.indication, MhIndication::Req | MhIndication::Clrd | MhIndication::Frr) =>
            {
                if MH_GLARE_YIELD_DIGITAL && self.role == Role::Digital {
                    self.answer(mh);
                }
            }
            Stage::Rt { request, .. } => {
                // "or an MH response sequence is detected" (9.10.1.1): go.
                self.switch(request.sequence(), Purpose::Asking(request), self.now);
                self.hear(mh);
            }
            Stage::Sending { purpose: Purpose::Asking(Request::Hold), .. } => match (mh.indication, mh.information) {
                (MhIndication::Ack, MhInformation::Timeout(t1))
                    if t1.seconds().is_some() || t1 == T1::NoLimit || !MH_RESERVED_T1_IS_NO_GRANT =>
                {
                    // 9.10.2.1: finish MHreq, then silence. Holding MHreq for
                    // up to 30 s or sending RT are the other choices.
                    self.events.push(Event::Granted(t1));
                    self.stage = Stage::Finishing { then: Then::Away(t1) };
                }
                (MhIndication::Ack, _) | (MhIndication::Nack, _) => {
                    self.events.push(Event::Refused);
                    let choice = self.policy.after_refusal;
                    let sequence = match choice {
                        AfterRefusal::Cleardown => Mh::cda(),
                        AfterRefusal::FastReconnect => Mh::frr(),
                    };
                    self.switch(sequence, Purpose::AfterNack(choice), self.now);
                }
                _ => {}
            },
            Stage::Sending { purpose: Purpose::Asking(Request::Cleardown(reason)), .. }
                if mh.indication == MhIndication::Cda =>
            {
                // 9.10.2.2: "the modem sending MHclrd shall disconnect".
                self.stage = Stage::Finishing { then: Then::Done(Outcome::ClearedDown(Some(reason))) };
            }
            Stage::Sending { purpose: Purpose::Refusing, .. } => match mh.indication {
                MhIndication::Req => self.nack_since_req = Some(self.now),
                // 9.10.2.1: "If ... MHcda is detected, the modem shall
                // disconnect."
                MhIndication::Cda => self.stage = Stage::Finishing { then: Then::Done(Outcome::ClearedDown(None)) },
                // "If MHfrr is detected ... silence for up to 80 ms, then
                // ANSam".
                MhIndication::Frr => self.stage = Stage::Finishing { then: Then::Ansam(None) },
                _ => {}
            },
            _ => {}
        }
    }

    fn advance(&mut self) {
        let now = self.now;
        let rtd = self.round_trip;
        match self.stage {
            Stage::Lead { until } if now >= until => {
                let request = self.pending_request.take().unwrap_or(Request::Hold);
                self.tx.send(&[]);
                self.stage = Stage::Rt { since: now, request };
            }
            Stage::Rt { since, request } => {
                // 9.10.1.1: the far end's RT received, and this end's own at
                // least 50 ms (9.10.1).
                if now - since >= RT_BEFORE_MH && self.far_rt_for(RT_HEARD) {
                    self.switch(request.sequence(), Purpose::Asking(request), now);
                } else if now - since > MH_RT_WAIT + rtd {
                    self.tx.stop();
                    self.stage = Stage::Done(Outcome::GaveUp("no Tone RT from the far end"));
                }
            }
            Stage::Listening { since } => {
                if now - since > RESPONSE_WAIT + rtd {
                    self.tx.stop();
                    self.stage = Stage::Done(Outcome::RetrainInstead);
                }
            }
            Stage::Sending { purpose, since, .. } => self.while_sending(purpose, since),
            Stage::Gap { until, then_holding } if now >= until => {
                if let Some(t1) = then_holding {
                    self.events.push(Event::Holding(t1));
                }
                self.stage = Stage::Ansam { holding: then_holding, since: now };
            }
            Stage::AwaitAnsam { since } => {
                if self.ansam_heard >= FRR_ANSAM {
                    self.stage = Stage::Done(Outcome::FastReconnectCall);
                } else if now - since > FRR_ANSWER_WAIT + rtd {
                    self.stage = Stage::Done(Outcome::GaveUp("no ANSam after MHfrr"));
                }
            }
            Stage::Away { t1, since } => {
                if t1.seconds().is_some_and(|s| now - since > f64::from(s) + AWAY_SLACK) {
                    self.stage = Stage::Done(Outcome::HoldExpired);
                }
            }
            Stage::Ansam { holding, since } => {
                if self.far_rt_for(RT_HEARD) {
                    self.stage = Stage::Done(Outcome::Returned);
                    return;
                }
                match holding {
                    // 9.10.2.1: T1 "after the end of the first MHack".
                    Some(t1) => {
                        let from = self.first_end.unwrap_or(since);
                        if t1.seconds().is_some_and(|s| now - from > f64::from(s)) {
                            self.stage = Stage::Done(Outcome::HoldExpired);
                        }
                    }
                    None if now - since > FRR_ANSWER_WAIT + rtd => {
                        self.stage = Stage::Done(Outcome::GaveUp("nobody came back after MHfrr"));
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    fn while_sending(&mut self, purpose: Purpose, since: f64) {
        let now = self.now;
        let rtd = self.round_trip;
        match purpose {
            Purpose::Asking(request) => {
                if request == Request::FastReconnect && self.far_ansam.is_ansam() {
                    // ANSam is MHfrr's response (Table 34).
                    self.stage = Stage::Finishing { then: Then::Silence };
                    return;
                }
                let first = self.first_bit.unwrap_or(since);
                if now - first > RESPONSE_WAIT + rtd {
                    self.stage = Stage::Finishing { then: Then::Done(Outcome::GaveUp("no answer to the MH request")) };
                }
            }
            Purpose::AfterNack(AfterRefusal::FastReconnect) => {
                if self.far_ansam.is_ansam() {
                    self.stage = Stage::Finishing { then: Then::Silence };
                } else if now - since > REFUSAL_CHOICE + rtd {
                    self.stage = Stage::Finishing { then: Then::Done(Outcome::GaveUp("no ANSam after MHfrr")) };
                }
            }
            Purpose::AfterNack(AfterRefusal::Cleardown) => {
                // Figure 21: MHcda until MHnack has gone, then disconnect
                // (MOH Q7). 9.10.1.2's rule for a response.
                if self.since_heard(MhIndication::Nack) > ABSENT && now - since > ABSENT || self.silent > ABSENT {
                    self.stage = Stage::Finishing { then: Then::Done(Outcome::ClearedDown(None)) };
                }
            }
            Purpose::Granting(t1) => {
                // 9.10.2.1, MOH Q2: the remote's RT for 100 ms, or 2 s of
                // silence, bounded by T1.
                let from = self.first_end.unwrap_or(since);
                let t1_over = t1.seconds().is_some_and(|s| now - from > f64::from(s));
                if self.far_rt_for(HELD_RT) || self.silent >= HELD_SILENCE {
                    self.stage = Stage::Finishing { then: Then::Ansam(Some(t1)) };
                } else if t1_over {
                    self.stage = Stage::Finishing { then: Then::Done(Outcome::HoldExpired) };
                }
            }
            Purpose::Refusing => {
                // MOH Q3: MHnack's own 2 s + round trip from when MHreq stops,
                // and the requester's 10 s whatever.
                let req_gone = self.nack_since_req.unwrap_or(since);
                if now - req_gone > RESPONSE_WAIT + rtd + ABSENT || now - since > REFUSAL_CHOICE + rtd {
                    self.stage = Stage::Finishing {
                        then: Then::Done(Outcome::GaveUp("no MHcda or MHfrr after MHnack")),
                    };
                }
            }
            Purpose::AcknowledgingClear(reason) => {
                // 9.10.2.2: the remote's RT, silence, or MHclrd gone 200 ms.
                if self.far_rt_for(RT_HEARD)
                    || self.silent > ABSENT
                    || self.since_heard(MhIndication::Clrd) > ABSENT && now - since > ABSENT
                {
                    self.stage = Stage::Finishing { then: Then::Done(Outcome::ClearedDown(Some(reason))) };
                }
            }
        }
    }

    fn speak(&mut self) -> f64 {
        let now = self.now;
        // The frame boundary: everything queued has gone (9.10.1).
        let boundary = self.tx.pending() == 0;
        match self.stage {
            Stage::Sending { sequence, .. } if boundary => {
                if self.first_bit.is_some() && self.first_end.is_none() {
                    self.first_end = Some(now);
                }
                self.first_bit.get_or_insert(now);
                // Back to back: the next frame's fill follows this one's at
                // once (9.10.1).
                self.tx.send(&sequence.to_bits());
            }
            Stage::Finishing { then } if boundary => {
                if self.first_bit.is_some() && self.first_end.is_none() {
                    self.first_end = Some(now);
                }
                match then {
                    Then::Away(t1) => {
                        self.tx.silence();
                        self.stage = Stage::Away { t1, since: now };
                    }
                    Then::Silence => {
                        self.tx.silence();
                        self.stage = Stage::AwaitAnsam { since: now };
                    }
                    Then::Ansam(holding) => {
                        self.tx.stop();
                        self.stage = Stage::Gap { until: now + FRR_GAP, then_holding: holding };
                    }
                    Then::Done(outcome) => {
                        self.tx.silence();
                        self.stage = Stage::Done(outcome);
                    }
                }
            }
            _ => {}
        }
        let dpsk = self.tx.next_sample();
        match self.stage {
            Stage::Ansam { .. } => self.ansam.next_sample(),
            _ => dpsk,
        }
    }
}

/// Whether a sequence starts a transaction (9.10.1.1): MHreq, MHclrd and
/// MHfrr. MHnack is one only in answer to MHreq.
pub fn is_initiating(mh: &Mh) -> bool {
    matches!(mh.indication, MhIndication::Req | MhIndication::Clrd | MhIndication::Frr)
}

/// An ear for an initiating MH sequence, kept beside a retrain's phase 2.
///
/// "The start of a modem-on-hold transaction may be indistinguishable from the
/// start of a retrain", and the responder "shall condition its receiver to
/// detect both a Tone B phase reversal and an initiating MH sequence"
/// (9.10.1.1). Phase 2 listens for the first; this listens for the second, on
/// the far end's carrier, for as long as a request could still be coming.
#[derive(Debug, Clone)]
pub struct Ear {
    rx: dpsk::Receiver,
    left: f64,
    dt: f64,
}

impl Ear {
    /// Listening to the far end of `role` for `seconds`.
    pub fn new(role: Role, seconds: f64, fs: f64) -> Self {
        Self { rx: dpsk::Receiver::new(role.far_side(), fs).with_mh(), left: seconds, dt: 1.0 / fs }
    }

    /// An initiating sequence, the moment its CRC checks.
    pub fn feed(&mut self, x: f64) -> Option<Mh> {
        self.left -= self.dt;
        match self.rx.feed(x) {
            Some(Info::Mh(mh)) if is_initiating(&mh) => Some(mh),
            _ => None,
        }
    }

    /// Whether a request could not be coming any more.
    pub fn expired(&self) -> bool {
        self.left <= 0.0
    }
}

/// How long a retrain's phase 2 keeps an [`Ear`] open: the far end sends its
/// first MH sequence once it has heard this end's RT (9.10.1.1), which is a
/// round trip and [`MH_RT_WAIT`] at the most.
pub fn ear_seconds(round_trip: f64) -> f64 {
    MH_RT_WAIT + round_trip + 1.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const FS: f64 = 8000.0;

    /// Two transactions on a four-wire line, `delay` samples each way, and
    /// what each sent.
    struct Pair {
        a: Transaction,
        b: Transaction,
        to_a: VecDeque<f64>,
        to_b: VecDeque<f64>,
        a_said: Vec<f64>,
        b_said: Vec<f64>,
        a_events: Vec<(f64, Event)>,
        b_events: Vec<(f64, Event)>,
        /// Samples of the b-to-a direction that are lost, from and to: a slip.
        slip: Option<(usize, usize)>,
        t: usize,
    }

    impl Pair {
        fn new(a: Transaction, b: Transaction, delay: usize) -> Self {
            Self {
                a,
                b,
                to_a: VecDeque::from(vec![0.0; delay.max(1)]),
                to_b: VecDeque::from(vec![0.0; delay.max(1)]),
                a_said: Vec::new(),
                b_said: Vec::new(),
                a_events: Vec::new(),
                b_events: Vec::new(),
                slip: None,
                t: 0,
            }
        }

        fn step(&mut self) {
            self.t += 1;
            let mut heard = self.to_a.pop_front().unwrap_or(0.0);
            if let Some((from, to)) = self.slip
                && (from..to).contains(&self.t)
            {
                heard = 0.0;
            }
            let out = self.a.step(heard);
            self.a_said.push(out);
            self.to_b.push_back(out);
            let heard = self.to_b.pop_front().unwrap_or(0.0);
            let out = self.b.step(heard);
            self.b_said.push(out);
            self.to_a.push_back(out);
            let now = self.t as f64 / FS;
            self.a_events.extend(self.a.take_events().into_iter().map(|e| (now, e)));
            self.b_events.extend(self.b.take_events().into_iter().map(|e| (now, e)));
        }

        fn run(&mut self, seconds: f64) {
            for _ in 0..(seconds * FS) as usize {
                self.step();
            }
        }

        /// Run until neither is `Running`, or `seconds` have gone.
        fn run_until_settled(&mut self, seconds: f64) {
            for _ in 0..(seconds * FS) as usize {
                self.step();
                if self.a.status() != Status::Running && self.b.status() != Status::Running {
                    return;
                }
            }
        }

        fn now(&self) -> f64 {
            self.t as f64 / FS
        }
    }

    fn rms(x: &[f64]) -> f64 {
        (x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64).sqrt()
    }

    fn grant(code: u8) -> Policy {
        Policy::from_pmht(code)
    }

    fn deny() -> Policy {
        Policy::from_pmht(0)
    }

    /// The analogue modem asks for a hold and the digital modem answers it.
    fn hold_pair(policy: Policy, delay: usize) -> Pair {
        let rtd = 2.0 * delay as f64 / FS;
        Pair::new(
            Transaction::initiate(Role::Analogue, Request::Hold, Policy::default(), rtd, FS),
            Transaction::respond(Role::Digital, policy, rtd, FS),
            delay,
        )
    }

    #[test]
    fn rt_is_tone_a_from_the_analogue_modem_and_tone_b_from_the_digital_modem() {
        // 8.9.1 with 9.7: the analogue modem retrains with Tone A.
        assert_eq!(Role::Analogue.rt_hz(), 2400.0);
        assert_eq!(Role::Analogue.far_rt_hz(), 1200.0);
        assert_eq!(Role::Digital.rt_hz(), 1200.0);
        assert_eq!(Role::Digital.far_rt_hz(), 2400.0);
        // What goes out before the first MH sequence is silence, then that
        // tone.
        let mut t = Transaction::initiate(Role::Analogue, Request::Hold, Policy::default(), 0.0, FS);
        let out: Vec<f64> = (0..(0.3 * FS) as usize).map(|_| t.step(0.0)).collect();
        assert!(rms(&out[..(0.06 * FS) as usize]) < 1e-9, "silence first (9.7)");
        let mut on = ToneDetector::new(2400.0, 10.0, FS);
        let mut off = ToneDetector::new(1200.0, 10.0, FS);
        for &x in &out[(0.1 * FS) as usize..] {
            on.feed(x);
            off.feed(x);
        }
        assert!(on.amplitude() > 0.5 && off.amplitude() < 0.01, "tone A: {} at 2400, {} at 1200", on.amplitude(), off.amplitude());
        assert_eq!(t.status(), Status::Running, "still waiting for the far RT");
    }

    #[test]
    fn pmht_values_are_the_table_33_codes() {
        assert_eq!(Policy::from_pmht(0).grant, None);
        assert_eq!(Policy::from_pmht(1).grant, Some(T1::Limit(10)));
        assert_eq!(Policy::from_pmht(5).grant, Some(T1::Limit(60)));
        assert_eq!(Policy::from_pmht(12).grant, Some(T1::Limit(960)));
        assert_eq!(Policy::from_pmht(13).grant, Some(T1::NoLimit));
        assert_eq!(Policy::from_pmht(14).grant, None);
    }

    #[test]
    fn figure_20_a_request_granted_leaves_the_held_modem_sending_ansam() {
        for delay in [1, 80, 2400] {
            let mut pair = hold_pair(grant(1), delay);
            pair.run_until_settled(6.0);
            assert_eq!(pair.a.status(), Status::Away(T1::Limit(10)), "delay {delay}: {:?} {:?}", pair.a_events, pair.b_events);
            pair.run(3.0 + 2.0 * delay as f64 / FS);
            assert_eq!(pair.b.status(), Status::Holding(T1::Limit(10)), "delay {delay}");
            assert!(pair.a_events.iter().any(|(_, e)| *e == Event::Granted(T1::Limit(10))));
            assert!(pair.b_events.iter().any(|(_, e)| *e == Event::Asked(MhIndication::Req)));
            assert!(pair.b_events.iter().any(|(_, e)| *e == Event::Holding(T1::Limit(10))));
            // The requester is silent and the held modem sends ANSam.
            let last = (0.5 * FS) as usize;
            assert!(rms(&pair.a_said[pair.a_said.len() - last..]) < 1e-6);
            let mut ansam = v8::ansam::AnswerTone::new(FS);
            for &x in &pair.b_said[pair.b_said.len() - (1.0 * FS) as usize..] {
                ansam.feed(x);
            }
            assert!(ansam.is_ansam(), "delay {delay}: ANSam from the held modem");
        }
    }

    #[test]
    fn mhack_carries_the_t1_code_granted_and_mhnack_comes_when_the_policy_denies() {
        for code in [1u8, 5, 9, 13] {
            let mut pair = hold_pair(grant(code), 40);
            pair.run_until_settled(6.0);
            assert_eq!(pair.a.status(), Status::Away(T1::from_code(code)), "code {code}");
        }
        let mut pair = hold_pair(deny(), 40);
        pair.run(1.5);
        assert!(pair.a_events.iter().any(|(_, e)| *e == Event::Refused));
        assert!(pair.b_events.iter().any(|(_, e)| *e == Event::Refused));
    }

    #[test]
    fn the_held_modem_sends_ansam_within_eighty_milliseconds_of_the_last_mhack() {
        let mut pair = hold_pair(grant(2), 40);
        pair.run(5.0);
        assert_eq!(pair.b.status(), Status::Holding(T1::Limit(20)));
        let said = &pair.b_said;
        let ansam_from = pair.b_events.iter().find(|(_, e)| matches!(e, Event::Holding(_))).unwrap().0;
        let start = (ansam_from * FS) as usize;
        // Back from ANSam, the first sample that is not silence is MHack's.
        let last_mhack = (0..start - 1).rev().find(|&i| said[i].abs() > 1e-3).unwrap();
        let gap = (start - last_mhack) as f64 / FS;
        assert!(gap <= 0.080, "gap {gap:.3} s");
        // T1 runs from the end of the first MHack, not from ANSam: at 20 s it
        // is over.
        pair.run(20.5 - pair.now());
        assert_eq!(pair.b.status(), Status::Done(Outcome::HoldExpired));
    }

    #[test]
    fn a_hold_that_runs_out_ends_both_ends() {
        let mut pair = hold_pair(grant(1), 40);
        pair.run(10.0 + AWAY_SLACK + 1.5);
        assert_eq!(pair.b.status(), Status::Done(Outcome::HoldExpired));
        assert_eq!(pair.a.status(), Status::Done(Outcome::HoldExpired));
    }

    #[test]
    fn the_held_modem_hears_the_requester_come_back() {
        let mut pair = hold_pair(grant(13), 40);
        pair.run(5.0);
        assert_eq!(pair.b.status(), Status::Holding(T1::NoLimit));
        // The requester comes back with Tone A, as a retrain does.
        let mut tone = dpsk::Transmitter::new(Side::Answer, FS);
        tone.send(&[]);
        for _ in 0..(0.2 * FS) as usize {
            pair.b.step(tone.next_sample());
        }
        assert_eq!(pair.b.status(), Status::Done(Outcome::Returned));
    }

    #[test]
    fn figure_21_a_refusal_then_cleardown_ends_both() {
        let policy = Policy { after_refusal: AfterRefusal::Cleardown, ..Policy::default() };
        let mut pair = Pair::new(
            Transaction::initiate(Role::Analogue, Request::Hold, policy, 0.01, FS),
            Transaction::respond(Role::Digital, deny(), 0.01, FS),
            40,
        );
        pair.run(4.0);
        assert_eq!(pair.a.status(), Status::Done(Outcome::ClearedDown(None)), "{:?}", pair.a_events);
        assert_eq!(pair.b.status(), Status::Done(Outcome::ClearedDown(None)), "{:?}", pair.b_events);
    }

    #[test]
    fn figure_22_a_refusal_then_fast_reconnect_ends_in_ansam_heard_for_a_second() {
        let mut pair = Pair::new(
            Transaction::initiate(Role::Analogue, Request::Hold, Policy::default(), 0.01, FS),
            Transaction::respond(Role::Digital, deny(), 0.01, FS),
            40,
        );
        pair.run(4.0);
        assert_eq!(pair.a.status(), Status::Done(Outcome::FastReconnectCall), "{:?}", pair.a_events);
        assert_eq!(pair.b.status(), Status::AnsweringReconnect);
    }

    #[test]
    fn figure_23_a_cleardown_request_is_acknowledged() {
        let mut pair = Pair::new(
            Transaction::initiate(Role::Digital, Request::Cleardown(Cleardown::IncomingCall), Policy::default(), 0.01, FS),
            Transaction::respond(Role::Analogue, deny(), 0.01, FS),
            40,
        );
        pair.run(2.0);
        let done = Status::Done(Outcome::ClearedDown(Some(Cleardown::IncomingCall)));
        assert_eq!(pair.a.status(), done);
        assert_eq!(pair.b.status(), done);
    }

    #[test]
    fn figure_24_a_fast_reconnect_request_is_answered_with_ansam() {
        let mut pair = Pair::new(
            Transaction::initiate(Role::Digital, Request::FastReconnect, Policy::default(), 0.01, FS),
            Transaction::respond(Role::Analogue, deny(), 0.01, FS),
            40,
        );
        pair.run(3.0);
        assert_eq!(pair.a.status(), Status::Done(Outcome::FastReconnectCall));
        assert_eq!(pair.b.status(), Status::AnsweringReconnect);
    }

    #[test]
    fn an_unanswered_request_gives_up_after_two_seconds_and_a_round_trip_at_a_sequence_boundary() {
        for rtd in [0.0, 1.5] {
            // A far end that sends RT and never answers MH: a modem without
            // modem-on-hold, retraining.
            let mut asker = Transaction::initiate(Role::Analogue, Request::Hold, Policy::default(), rtd, FS);
            let mut tone = dpsk::Transmitter::new(Side::Call, FS);
            tone.send(&[]);
            let mut first_mh = None;
            let mut ended = None;
            for i in 0..(8.0 * FS) as usize {
                asker.step(tone.next_sample());
                if first_mh.is_none() && matches!(asker.stage, Stage::Sending { .. }) {
                    first_mh = Some(i);
                }
                if ended.is_none() && matches!(asker.status(), Status::Done(_)) {
                    ended = Some(i);
                }
            }
            assert_eq!(asker.status(), Status::Done(Outcome::GaveUp("no answer to the MH request")));
            let waited = (ended.unwrap() - first_mh.unwrap()) as f64 / FS;
            // 2 s + RTD, then the sequence in flight: at most one more frame.
            let frame = 40.0 / dpsk::BAUD;
            assert!(waited >= RESPONSE_WAIT + rtd && waited <= RESPONSE_WAIT + rtd + frame + 0.01, "rtd {rtd}: {waited:.3}");
        }
    }

    #[test]
    fn an_initiator_waits_for_the_far_rt_before_its_first_mh_sequence() {
        // The far end's RT comes 0.8 s late: not one MH bit before it.
        let mut asker = Transaction::initiate(Role::Analogue, Request::Hold, Policy::default(), 0.0, FS);
        let mut tone = dpsk::Transmitter::new(Side::Call, FS);
        for i in 0..(1.0 * FS) as usize {
            if i == (0.8 * FS) as usize {
                tone.send(&[]);
            }
            asker.step(tone.next_sample());
            if i < (0.8 * FS) as usize {
                assert!(matches!(asker.stage, Stage::Lead { .. } | Stage::Rt { .. }), "MH at {i}");
            }
        }
        assert!(matches!(asker.stage, Stage::Sending { .. }), "MH once RT has stood");
        // With an MH response in place of RT, it goes as well.
        let mut asker = Transaction::initiate(Role::Analogue, Request::Hold, Policy::default(), 0.0, FS);
        let mut far = dpsk::Transmitter::new(Side::Call, FS);
        for _ in 0..(0.2 * FS) as usize {
            asker.step(0.0);
        }
        for _ in 0..3 {
            far.send(&Mh::nack().to_bits());
        }
        for _ in 0..(0.3 * FS) as usize {
            asker.step(far.next_sample());
        }
        assert!(!matches!(asker.stage, Stage::Lead { .. } | Stage::Rt { .. }), "{:?}", asker.stage);
        // And with neither, MH_RT_WAIT gives up rather than hanging.
        let mut asker = Transaction::initiate(Role::Analogue, Request::Hold, Policy::default(), 0.5, FS);
        for _ in 0..(3.0 * FS) as usize {
            asker.step(0.0);
        }
        assert_eq!(asker.status(), Status::Done(Outcome::GaveUp("no Tone RT from the far end")));
    }

    #[test]
    fn a_response_stops_200_ms_after_the_request_does() {
        // MHclrd for four frames, then the far end's carrier goes: MHcda stops
        // and the responder clears down.
        let mut responder = Transaction::respond(Role::Analogue, deny(), 0.0, FS);
        let mut far = dpsk::Transmitter::new(Side::Call, FS);
        far.send(&[]);
        for _ in 0..(0.1 * FS) as usize {
            responder.step(far.next_sample());
        }
        for _ in 0..4 {
            far.send(&Mh::clrd(Cleardown::Other).to_bits());
        }
        far.silence();
        let mut last_heard = 0.0;
        for _ in 0..(3.0 * FS) as usize {
            if matches!(responder.status(), Status::Done(_)) {
                break;
            }
            responder.step(far.next_sample());
            if let Some((_, at)) = responder.heard {
                last_heard = at;
            }
        }
        assert_eq!(responder.status(), Status::Done(Outcome::ClearedDown(Some(Cleardown::Other))));
        let after = responder.now - last_heard;
        assert!(after <= ABSENT + 40.0 / dpsk::BAUD + 0.02, "{after:.3}");
    }

    #[test]
    fn a_slip_that_breaks_one_frame_does_not_count_as_200_ms_absent() {
        let mut pair = Pair::new(
            Transaction::respond(Role::Analogue, Policy::default(), 0.01, FS),
            Transaction::initiate(Role::Digital, Request::Cleardown(Cleardown::Other), Policy::default(), 0.01, FS),
            40,
        );
        // Run to where a answers MHclrd, then lose 20 ms of what it hears:
        // one frame, not 200 ms of them.
        while !matches!(pair.a.stage, Stage::Sending { .. }) && pair.now() < 2.0 {
            pair.step();
        }
        let at = pair.t;
        let slip = (at + 10, at + 10 + (0.020 * FS) as usize);
        pair.slip = Some(slip);
        pair.run(0.15);
        assert!(matches!(pair.a.stage, Stage::Sending { .. }), "still answering: {:?}", pair.a.stage);
        pair.run(1.5);
        assert_eq!(pair.a.status(), Status::Done(Outcome::ClearedDown(Some(Cleardown::Other))));
    }

    #[test]
    fn a_grant_with_a_reserved_t1_ends_as_a_refusal() {
        for code in [0u8, 14, 15] {
            let mut asker = Transaction::initiate(Role::Analogue, Request::Hold, Policy::default(), 0.0, FS);
            let mut far = dpsk::Transmitter::new(Side::Call, FS);
            far.send(&[]);
            for _ in 0..(0.3 * FS) as usize {
                asker.step(far.next_sample());
            }
            for _ in 0..4 {
                far.send(&Mh::ack(T1::Reserved(code)).to_bits());
            }
            for _ in 0..(0.5 * FS) as usize {
                asker.step(far.next_sample());
            }
            let events = asker.take_events();
            assert!(events.contains(&Event::Refused), "code {code}: {events:?}");
            assert!(!events.iter().any(|e| matches!(e, Event::Granted(_))));
            assert!(matches!(asker.stage, Stage::Sending { purpose: Purpose::AfterNack(AfterRefusal::FastReconnect), .. }));
        }
    }

    #[test]
    fn the_digital_initiator_s_mhreq_wins_over_the_analogue_responder_s_reversal() {
        // The analogue responder reverses its Tone A as a retrain would
        // (9.10.1.1): the digital initiator carries on, and its MHreq is still
        // answered.
        let mut pair = Pair::new(
            Transaction::initiate(Role::Digital, Request::Hold, Policy::default(), 0.01, FS),
            Transaction::respond(Role::Analogue, grant(3), 0.01, FS),
            40,
        );
        pair.run(0.25);
        pair.b.tx.reverse();
        pair.run_until_settled(6.0);
        assert_eq!(pair.a.status(), Status::Away(T1::Limit(30)));
    }

    #[test]
    fn a_responder_that_hears_no_mh_was_a_retrain() {
        let mut responder = Transaction::respond(Role::Analogue, grant(1), 0.2, FS);
        let mut far = dpsk::Transmitter::new(Side::Call, FS);
        far.send(&[]);
        for _ in 0..(3.0 * FS) as usize {
            responder.step(far.next_sample());
        }
        assert_eq!(responder.status(), Status::Done(Outcome::RetrainInstead));
    }

    #[test]
    fn two_transactions_begun_together_converge() {
        // Both send MHreq: the digital modem yields and answers.
        let mut pair = Pair::new(
            Transaction::initiate(Role::Analogue, Request::Hold, grant(4), 0.01, FS),
            Transaction::initiate(Role::Digital, Request::Hold, grant(4), 0.01, FS),
            40,
        );
        pair.run_until_settled(6.0);
        assert_eq!(pair.a.status(), Status::Away(T1::Limit(40)), "{:?} {:?}", pair.a_events, pair.b_events);
        pair.run(3.0);
        assert_eq!(pair.b.status(), Status::Holding(T1::Limit(40)));
        // MHclrd crossing MHreq: the analogue modem's MHclrd stands.
        let mut pair = Pair::new(
            Transaction::initiate(Role::Analogue, Request::Cleardown(Cleardown::OutgoingCall), Policy::default(), 0.01, FS),
            Transaction::initiate(Role::Digital, Request::Hold, Policy::default(), 0.01, FS),
            40,
        );
        pair.run(3.0);
        let done = Status::Done(Outcome::ClearedDown(Some(Cleardown::OutgoingCall)));
        assert_eq!(pair.a.status(), done);
        assert_eq!(pair.b.status(), done);
    }

    #[test]
    fn a_hold_works_at_sixteen_kilohertz_too() {
        let fs = 16_000.0;
        let mut a = Transaction::initiate(Role::Analogue, Request::Hold, Policy::default(), 0.0, fs);
        let mut b = Transaction::respond(Role::Digital, grant(5), 0.0, fs);
        let (mut ab, mut ba) = (0.0, 0.0);
        for _ in 0..(6.0 * fs) as usize {
            let x = a.step(ba);
            ba = b.step(ab);
            ab = x;
        }
        assert_eq!(a.status(), Status::Away(T1::Limit(60)));
        assert_eq!(b.status(), Status::Holding(T1::Limit(60)));
    }
}
