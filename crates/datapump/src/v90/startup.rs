//! V.90 from the end of V.8 to data: V.90's phase 2, then V.90's phases 3
//! and 4 -- or V.34's, when the far end turns out not to be a V.90 digital
//! modem (9.2.1.1.8, 9.2.2.1.9).
//!
//! Both ends run V.34's start-up with V.90's phase 2 inside it. A far end
//! that is not a V.90 pair for this one leaves phase 2 with V.34's INFO1a,
//! and V.34's start-up carries on as it would have; a far end that is leaves
//! it with V.90's, and V.90 takes over from there. A V.90 start-up that
//! loses its place retrains, back through V.90's phase 2 (9.5): "Any
//! subsequent retrains shall use Phase 2 of V.90". A line that will not
//! carry PCM at all -- the DIL says so, or V.90 has failed too often -- gets
//! V.34's INFO1a in that phase 2 instead, and the call goes on as V.34.

use crate::v34::info::Info0d;
use crate::v34::phase2::{self, Pcm, V92Wish};
use crate::v34::startup as v34;

use crate::v92::digital as pcm;
use crate::x2;
use crate::k56;
use crate::v92::{FilterLimits, analogue as pcm_up, hold, line as pcm_line, quick};

use super::sequences::Descriptor;
use super::ucode::Law;
use super::{analogue, digital};

/// Retrains in a row a failed V.90 start-up gets before the analogue modem
/// asks for V.34 instead.
const V90_RETRAINS: u32 = 2;
/// K56flex retrains in a row before the call ends, and the seconds of data
/// mode that forget them (D-Modem's server ends the call after 4).
const K56_RETRAINS: u32 = 3;
const K56_FORGET: f64 = 2.0;

/// The downstream rate a V.92 start-up asks for when nobody has chosen one, as
/// its drn: 48 000 bit/s. With no DIL nothing has been measured, and six bits
/// a symbol on thirty-two levels is a rate a clean line reads without help.
const DEFAULT_DOWN_DRN: u8 = 16;

/// Failed PCM-upstream start-ups in a row before the analogue modem asks for
/// V.90's Table 10 instead, keeping PCM downstream: the rung above
/// [`V90_RETRAINS`] on the ladder (see `phase2::Modem::decline_pcm_upstream`).
const V92_RETRAINS: u32 = 2;

/// How the start-up is going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    /// In data mode, at these rates in bit/s.
    Connected { transmit: u32, receive: u32 },
    /// Going through the start-up again, or renegotiating the rates, with a
    /// call that was up.
    Retraining,
    /// The call ended the way 9.7 (or V.34's 11.7) ends one.
    ClearedDown,
    Failed(&'static str),
}

/// The analogue modem's start-up: the end that dials an ISP.
#[derive(Debug, Clone)]
pub struct Analogue {
    fs: f64,
    v34: v34::Modem,
    v90: Option<analogue::Modem>,
    /// V.90 start-ups that have failed in a row.
    failed_starts: u32,
    connected_once: bool,
    last_failure: Option<&'static str>,
    /// Renegotiations in V.90 data modes a retrain has since replaced.
    renegotiations: u32,
    holes: u32,
    /// Lines for the transcript not yet taken (see [`Self::take_notes`]).
    notes: Vec<String>,
    /// The rate every V.90 start-up on this call asks for, as its drn, or
    /// None for the DIL's own choice (see [`analogue::Settings::pinned`]).
    pinned: Option<u8>,
    /// V.92's Phases 3 and 4 at the line's rate, once a phase 2 has ended in
    /// a Table 18 INFO1a (9.5.2, 9.6.2). At most one of this and `v90` is
    /// ever built.
    v92: Option<Box<pcm_line::Line>>,
    /// PCM-upstream start-ups that have failed in a row.
    failed_v92: u32,
    /// The upstream rate V.92 start-ups allow, as its drn, or None for every
    /// one: Ja's rate mask is then that rate alone (Table 20).
    pinned_up: Option<u8>,
    /// The round trip an earlier call to the same place measured, in
    /// seconds, for a start-up whose phase 2 was V.92's short one: its one
    /// ranging exchange gives the round trip to the digital modem alone
    /// (9.4.1.1.4/V.92).
    remembered_round_trip: Option<f64>,
    /// Whether this start-up came by V.92's quick connect (9.2/V.92): its
    /// Ja then asks for no DIL, which is what keeps it quick. Every other
    /// start-up, and every retrain, asks for one.
    after_quick: bool,
    /// Modem-on-hold (8.9, 9.10): the transaction, the ear a retrain keeps
    /// for one, and what this end does with a request.
    hold: Hold,
}

/// Modem-on-hold, as one start-up wrapper carries it.
///
/// A transaction takes the line from data mode (this end asked) or from a
/// retrain's phase 2 (the far end asked, and the ear heard it). While it runs
/// the call reads as retraining, so the modem above keeps its link and
/// freezes its clocks. Whatever brings the call back -- the requester's
/// return, a fast reconnect, a request nobody answered -- is a retrain:
/// phase 2 again, from this end.
#[derive(Debug, Clone, Default)]
struct Hold {
    transaction: Option<Box<hold::Transaction>>,
    ear: Option<Box<hold::Ear>>,
    policy: hold::Policy,
    events: Vec<hold::Event>,
    /// Set when a transaction ended the call: a cleardown, or T1 run out.
    ended: Option<hold::Outcome>,
}

impl Hold {
    /// Step the transaction, if there is one: `Some(out)` while it has the
    /// line, and whether the call now goes back through phase 2.
    fn step(&mut self, line: f64) -> Option<(f64, bool)> {
        if self.ended.is_some() {
            return Some((0.0, false));
        }
        let t = self.transaction.as_mut()?;
        let out = t.step(line);
        self.events.extend(t.take_events());
        match t.status() {
            hold::Status::Done(outcome @ (hold::Outcome::ClearedDown(_) | hold::Outcome::HoldExpired)) => {
                self.ended = Some(outcome);
                Some((out, false))
            }
            hold::Status::Done(_) => {
                self.transaction = None;
                Some((out, true))
            }
            _ => Some((out, false)),
        }
    }

    /// Listen for an initiating MH sequence beside phase 2. True, and a
    /// transaction answering it, if one is heard.
    fn listen(&mut self, line: f64, role: hold::Role, round_trip: f64, fs: f64) -> bool {
        let Some(ear) = self.ear.as_mut() else { return false };
        if let Some(mh) = ear.feed(line) {
            self.ear = None;
            let mut t = hold::Transaction::answering(role, mh, self.policy, round_trip, fs);
            self.events.extend(t.take_events());
            self.transaction = Some(Box::new(t));
            return true;
        }
        if ear.expired() {
            self.ear = None;
        }
        false
    }

    fn arm(&mut self, role: hold::Role, round_trip: f64, fs: f64) {
        self.ear = Some(Box::new(hold::Ear::new(role, hold::ear_seconds(round_trip), fs)));
    }

    fn busy(&self) -> bool {
        self.transaction.is_some() || self.ended.is_some()
    }

    fn status(&self) -> Option<hold::Status> {
        match self.ended {
            Some(outcome) => Some(hold::Status::Done(outcome)),
            None => self.transaction.as_ref().map(|t| t.status()),
        }
    }

    fn phase(&self) -> Option<&'static str> {
        self.transaction.as_ref().map(|t| t.phase())
    }

    /// Take the line back from a requester left away. False if there is
    /// none.
    fn resume(&mut self) -> bool {
        if matches!(self.status(), Some(hold::Status::Away(_))) {
            self.transaction = None;
            return true;
        }
        false
    }
}

/// What a start-up says while modem-on-hold has its line.
fn hold_status(status: hold::Status) -> Status {
    match status {
        hold::Status::Done(hold::Outcome::ClearedDown(_) | hold::Outcome::HoldExpired) => Status::ClearedDown,
        // On hold the call is up and its line is being rebuilt.
        _ => Status::Retraining,
    }
}

impl Analogue {
    /// From the 75 ms of silence that end phase 1.
    pub fn new(fs: f64, lead_in: f64) -> Self {
        Self {
            fs,
            v34: v34::Modem::with_phase2(phase2::Modem::v90(Pcm::Analogue, fs, lead_in), fs),
            v90: None,
            failed_starts: 0,
            connected_once: false,
            last_failure: None,
            renegotiations: 0,
            holes: 0,
            notes: Vec::new(),
            pinned: None,
            v92: None,
            failed_v92: 0,
            pinned_up: None,
            remembered_round_trip: None,
            after_quick: false,
            hold: Hold::default(),
        }
    }

    /// Whether this start-up came by V.92's quick connect: if it did, Ja
    /// asks for no DIL and the CPt and CPu are made without one, as the fast
    /// path wants; if not, Ja asks for V.90's DIL and they are chosen from
    /// it. A retrain goes back to asking for one.
    pub fn set_after_quick(&mut self, quick: bool) {
        self.after_quick = quick;
    }

    /// The round trip an earlier call to the same place measured, in
    /// seconds, to stand in for the one a short phase 2 does not measure at
    /// this end. Needed by an end that asks for a short phase 2
    /// ([`V92Wish::short_phase2`]), and used by no other.
    pub fn set_remembered_round_trip(&mut self, seconds: Option<f64>) {
        self.remembered_round_trip = seconds;
    }

    /// The upstream rate V.92 start-ups are to allow, as its drn (1 is
    /// 24 000 bit/s, 19 is 48 000), or None for every one. It goes in Ja's
    /// rate mask, so it takes effect at the next start-up or retrain.
    pub fn set_pinned_upstream(&mut self, drn: Option<u8>) {
        self.pinned_up = drn.filter(|d| (1..=19).contains(d));
    }

    /// Offer V.92 from this end: INFO0a's capability bit (Table 16/V.92), and
    /// PCM upstream with a Table 18 INFO1a if the digital modem's INFO1d
    /// allows it (9.3, 8.4.1).
    ///
    /// Phase 2 is rebuilt with V.92's INFO0a in it, so call this before the
    /// call is placed. Everything after phase 2 follows the INFO1a that went:
    /// Table 18 is V.92's own Phases 3 and 4 ([`pcm_line::Line`]), Table 10 is
    /// V.90 exactly as before, and V.34's is V.34.
    pub fn with_v92(mut self, wish: V92Wish, lead_in: f64) -> Self {
        self.v34 = v34::Modem::with_phase2(phase2::Modem::v90(Pcm::AnalogueV92(wish), self.fs, lead_in), self.fs);
        self
    }

    /// Give up on a phase 2 that has heard nothing from the far end
    /// `seconds` after the lead-in: one that follows V.92's short Phase 1
    /// (see [`phase2::Modem::expect_far_end_within`]).
    pub fn expect_far_end_within(&mut self, seconds: f64) {
        self.v34.phase2_mut().expect_far_end_within(seconds);
    }

    /// Whether the start-up stopped in its first phase 2 because the far end
    /// said nothing at all (see [`Self::expect_far_end_within`]).
    pub fn far_end_silent(&self) -> bool {
        self.v90.is_none() && self.v92.is_none() && self.v34.phase2().far_end_silent()
    }

    /// Whether V.92's PCM upstream is what the call came to.
    pub fn is_v92(&self) -> bool {
        self.v92.is_some()
    }

    /// V.92's Phases 3 and 4, once PCM upstream is what the call came to.
    pub fn v92(&self) -> Option<&pcm_up::Modem> {
        self.v92.as_deref().map(pcm_line::Line::modem)
    }

    /// The last two downstream symbols, each against the one after it, for a
    /// scope: V.90's or V.92's, whichever the call came to.
    pub fn pair(&self) -> Option<(f64, f64)> {
        match self.v92() {
            Some(m) => m.pair(),
            None => self.v90.as_ref().and_then(analogue::Modem::pair),
        }
    }

    /// The scale [`Self::pair`]'s points are drawn at: V.92's held peak, or
    /// one for V.90's, which come scaled to it.
    pub fn pair_peak(&self) -> f64 {
        self.v92().map_or(1.0, |m| m.pair_peak())
    }

    /// How many points the downstream is being read against.
    pub fn points(&self) -> usize {
        match self.v92() {
            Some(m) => m.points(),
            None => self.v90.as_ref().map_or(2, analogue::Modem::points),
        }
    }

    /// V.92's downstream levels and their power, once a constellation is on
    /// the line.
    pub fn down_levels(&self) -> Option<crate::v92::DownLevels> {
        self.v92()?.down_levels()
    }

    /// How many bits one upstream data frame takes, for a caller keeping the
    /// queue fed (see [`pcm_up::Modem::fill_bits`]). Zero outside V.92's data
    /// mode.
    pub fn fill_bits(&self) -> usize {
        self.v92().map_or(0, pcm_up::Modem::fill_bits)
    }

    /// The rate V.90 start-ups are to ask for, as its drn, or None for the
    /// DIL's own choice: from the window, before the call. This start-up's
    /// too, if its DIL has not yet been read.
    pub fn set_pinned(&mut self, drn: Option<u8>) {
        self.pinned = drn;
        if let Some(m) = self.v90.as_mut() {
            m.set_pinned(drn);
        }
    }

    /// Whether V.90's data mode has been reached on this start-up, so that
    /// the rate menu renegotiates rather than pins.
    pub fn data_mode_reached(&self) -> bool {
        self.v90.as_ref().is_some_and(analogue::Modem::data_mode_reached)
    }

    /// The rate menu in data mode: a rate renegotiation to `drn` (see
    /// [`analogue::Modem::renegotiate_to`]).
    pub fn renegotiate_to(&mut self, drn: u8) -> bool {
        self.v90.as_mut().is_some_and(|m| m.renegotiate_to(drn))
    }

    /// The rate menu, once a V.90 start-up has read its DIL (see
    /// [`analogue::Modem::rate_menu`]).
    pub fn rate_menu(&mut self) -> Option<analogue::RateMenu> {
        self.v90.as_mut()?.rate_menu()
    }

    /// The DIL's result for a scope: V.92's with PCM upstream, and V.90's
    /// otherwise (see [`analogue::Modem::dil_probe`]).
    pub fn dil_probe(&mut self) -> Option<super::dil::Probe> {
        match self.v92.as_deref_mut() {
            Some(line) => line.modem_mut().dil_probe(),
            None => self.v90.as_mut()?.dil_probe(),
        }
    }

    /// Whether V.90 is what the call came to: PCM downstream, which V.92's
    /// PCM upstream has as well.
    pub fn is_v90(&self) -> bool {
        self.v90.is_some() || self.v92.is_some()
    }

    /// Whether the far end asked for PCM upstream (Table 18/V.92) in the
    /// phase 2 that has just finished, if one has.
    pub fn pcm_upstream_asked(&self) -> bool {
        self.v34.phase2().info1a_pcm_up().is_some()
    }

    /// V.34's start-up, which holds phase 2 and a V.34 call if that is what
    /// this became.
    pub fn v34(&self) -> &v34::Modem {
        &self.v34
    }

    pub fn v34_mut(&mut self) -> &mut v34::Modem {
        &mut self.v34
    }

    /// V.90's phases 3 and 4 and data mode, once phase 2 has settled on V.90.
    pub fn v90(&self) -> Option<&analogue::Modem> {
        self.v90.as_ref()
    }

    /// Full retrains since the call began.
    pub fn retrains(&self) -> u32 {
        // Every one of them, V.90's included, goes back through V.34's
        // start-up's phase 2.
        self.v34.retrains()
    }

    /// Holes in the audio seen in data mode since the call began (see
    /// [`analogue::Modem::holes`]), this start-up's and every one before it.
    pub fn holes(&self) -> u32 {
        self.holes + self.v90.as_ref().map_or(0, analogue::Modem::holes)
    }

    /// What V.90's phases 3 and 4 have done since this was last asked, a line
    /// each for the transcript (see [`analogue::Modem::take_notes`]), kept
    /// here so that a start-up that fails and is put away still gets its
    /// last lines told.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// Why the last V.90 start-up failed, if one has.
    pub fn last_failure(&self) -> Option<&'static str> {
        self.last_failure
    }

    /// Rate renegotiations and cleardowns since the call began, V.90's and
    /// V.34's.
    pub fn renegotiations(&self) -> u32 {
        self.renegotiations + self.v90.as_ref().map_or(0, analogue::Modem::renegotiations) + self.v34.renegotiations()
    }

    /// Renegotiate from data mode, asking to receive no faster than
    /// `receive` bit/s (V.90 9.6.2.1, or V.34 11.6.1.1). False outside data
    /// mode.
    pub fn renegotiate(&mut self, receive: u32) -> bool {
        if self.v92.is_some() {
            // V.92's own rate renegotiation is not built.
            return false;
        }
        match self.v90.as_mut() {
            Some(m) => m.renegotiate(receive),
            None => self.v34.renegotiate((receive / 2400).clamp(1, 14) as u8),
        }
    }

    /// End the call from data mode (V.90 9.7, or V.34 11.7).
    pub fn clear_down(&mut self) -> bool {
        if self.v92.is_some() {
            // V.92's cleardown is a CPu of drn 0 (9.11), which nothing here
            // sends yet: the caller hangs up instead.
            return false;
        }
        match self.v90.as_mut() {
            Some(m) => m.clear_down(),
            None => self.v34.clear_down(),
        }
    }

    /// What this end does with a modem-on-hold request from the far end
    /// (`+PMHT`, V.250 6.8.3). Answering is mandatory whatever it says
    /// (9.10): a refusal is MHnack.
    pub fn set_hold_policy(&mut self, policy: hold::Policy) {
        self.hold.policy = policy;
    }

    /// Ask for a hold, a cleardown or a fast reconnect by MH (9.10.1.1), from
    /// V.92's data mode only, where circuit 107 is ON. False otherwise.
    ///
    /// A V.90-mode or V.34 call is not held: the transaction is not wired
    /// into those modems.
    pub fn request_hold(&mut self, request: hold::Request) -> bool {
        let up = self.v92().is_some_and(|m| matches!(m.status(), pcm_up::Status::Connected { .. }));
        if !up || self.hold.busy() {
            return false;
        }
        let rtd = self.round_trip().unwrap_or(0.0);
        self.v92 = None;
        let t = hold::Transaction::initiate(hold::Role::Analogue, request, self.hold.policy, rtd, self.fs);
        self.hold.transaction = Some(Box::new(t));
        self.notes.push(format!("V.92 hold: asking ({request:?})"));
        true
    }

    /// Bring back a call this end put on hold: a retrain (V.250 6.3.7).
    /// False if this end is not away.
    pub fn resume_hold(&mut self) -> bool {
        if !self.hold.resume() {
            return false;
        }
        self.notes.push("V.92 hold: back, retraining".into());
        self.back_to_phase2();
        true
    }

    /// Where a modem-on-hold transaction stands, while there is one.
    pub fn hold_status(&self) -> Option<hold::Status> {
        self.hold.status()
    }

    /// What modem-on-hold has done since this was last asked.
    pub fn take_hold_events(&mut self) -> Vec<hold::Event> {
        std::mem::take(&mut self.hold.events)
    }

    /// Back through V.90's phase 2.
    fn back_to_phase2(&mut self) {
        self.v92 = None;
        // 9.7: a retrain is a full start-up, and its DIL is worth the time.
        self.after_quick = false;
        if let Some(m) = self.v90.take() {
            self.renegotiations += m.renegotiations();
            self.holes += m.holes();
        }
        self.v34.restart_phase2();
    }

    pub fn status(&self) -> Status {
        if let Some(status) = self.hold.status() {
            return hold_status(status);
        }
        if let Some(m) = self.v92() {
            return match m.status() {
                pcm_up::Status::Connected { downstream, upstream } => {
                    Status::Connected { transmit: upstream, receive: downstream }
                }
                pcm_up::Status::ClearedDown => Status::ClearedDown,
                // A retrain or a failed Phase 3 goes back through phase 2 on
                // the sample it is seen (see `step`); until then the call is
                // what it was.
                _ if self.connected_once => Status::Retraining,
                _ => Status::Running,
            };
        }
        match self.v90.as_ref().map(analogue::Modem::status) {
            Some(analogue::Status::Connected { downstream, upstream }) => {
                Status::Connected { transmit: upstream, receive: downstream }
            }
            Some(analogue::Status::Failed(why)) => Status::Failed(why),
            Some(analogue::Status::ClearedDown) => Status::ClearedDown,
            Some(analogue::Status::Running) if self.connected_once => Status::Retraining,
            Some(analogue::Status::Running) => Status::Running,
            None => match self.v34.status() {
                v34::Status::Running if self.connected_once => Status::Retraining,
                v34::Status::Running | v34::Status::Done => Status::Running,
                v34::Status::Connected { transmit, receive } => Status::Connected { transmit, receive },
                v34::Status::Retraining => Status::Retraining,
                v34::Status::ClearedDown => Status::ClearedDown,
                v34::Status::Failed(why) => Status::Failed(why),
            },
        }
    }

    pub fn phase(&self) -> &'static str {
        if let Some(phase) = self.hold.phase() {
            return phase;
        }
        if let Some(m) = self.v92() {
            return m.phase();
        }
        match self.v90.as_ref() {
            Some(m) => m.phase(),
            None if self.v34.training().is_none() => match self.v34.phase2().status() {
                phase2::Status::Failed(_) => "V.90 phase 2 failed",
                _ => "V.90 phase 2",
            },
            None => self.v34.phase(),
        }
    }

    pub fn round_trip(&self) -> Option<f64> {
        let p2 = self.v34.phase2();
        p2.round_trip().or(self.remembered_round_trip.filter(|_| p2.was_short()))
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        if let Some(m) = self.v92.as_mut() {
            return m.modem_mut().take_bits();
        }
        match self.v90.as_mut() {
            Some(m) => m.take_bits(),
            None => self.v34.take_bits(),
        }
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        if let Some(m) = self.v92.as_mut() {
            m.modem_mut().send_bits(bits);
            return;
        }
        match self.v90.as_mut() {
            Some(m) => m.send_bits(bits),
            None => self.v34.send_bits(bits),
        }
    }

    pub fn pending_bits(&self) -> usize {
        if let Some(m) = self.v92() {
            return m.pending_bits();
        }
        match self.v90.as_ref() {
            Some(m) => m.pending_bits(),
            None => self.v34.pending_bits(),
        }
    }

    /// Whether there is anything to send bits into.
    pub fn accepts_bits(&self) -> bool {
        if self.hold.busy() {
            return false;
        }
        if let Some(m) = self.v92() {
            return matches!(m.status(), pcm_up::Status::Connected { .. });
        }
        match self.v90.as_ref() {
            Some(m) => matches!(m.status(), analogue::Status::Connected { .. }),
            None => self.v34.accepts_bits(),
        }
    }

    /// Whether the far end's data signal is there.
    pub fn carrier(&self) -> bool {
        if self.hold.busy() {
            // On hold there is no data signal to lose (9.10.2.1).
            return true;
        }
        if let Some(m) = self.v92() {
            // 109 comes on with B1d (9.6.2.1.6) and only a retrain, which
            // builds a new modem, turns it off; before data mode there is
            // nothing to lose.
            return m.circuit109() || !matches!(m.status(), pcm_up::Status::Connected { .. });
        }
        match self.v90.as_ref() {
            Some(m) => m.carrier(),
            None => self.v34.carrier(),
        }
    }

    /// Start a full retrain (9.5.2.1): back through V.90's phase 2. False if
    /// there is no call to retrain.
    pub fn retrain(&mut self) -> bool {
        if self.v92.is_some() {
            // 9.7.2.1: this end's own reasons, and phase 2 again.
            self.back_to_phase2();
            return true;
        }
        match self.v90.as_mut() {
            Some(m) => {
                m.start_retrain();
                true
            }
            None => self.v34.retrain(),
        }
    }

    /// Carry the start-up one sample further.
    pub fn step(&mut self, line: f64) -> f64 {
        if let Some((out, retrain)) = self.hold.step(line) {
            if retrain {
                self.notes.push("V.92 hold: over, retraining".into());
                self.back_to_phase2();
            }
            return out;
        }
        if let Some(m) = self.v92.as_mut() {
            let out = m.step(line);
            self.notes.extend(m.take_notes());
            match m.modem().status() {
                pcm_up::Status::Connected { .. } => {
                    self.connected_once = true;
                    self.failed_v92 = 0;
                }
                pcm_up::Status::Retrain(why) => {
                    // 9.7.2: Tone A and phase 2, whichever end began it.
                    self.notes.push(format!("V.92 retrain: {why}"));
                    let from_data = self.connected_once;
                    self.back_to_phase2();
                    if from_data {
                        // It may be a hold request (9.10.1.1): phase 2 hears
                        // a retrain, the ear an MH sequence.
                        let rtd = self.round_trip().unwrap_or(0.0);
                        self.hold.arm(hold::Role::Analogue, rtd, self.fs);
                    }
                }
                pcm_up::Status::Failed(why) => {
                    // 9.5.2.2: back to phase 2. Twice in a row, and the next
                    // INFO1a asks for V.90 mode instead (9.3).
                    self.last_failure = Some(why);
                    self.failed_v92 += 1;
                    self.back_to_phase2();
                    if self.failed_v92 >= V92_RETRAINS {
                        self.notes.push("V.90 mode next time round, not PCM upstream".into());
                        self.v34.decline_pcm_upstream();
                    }
                }
                _ => {}
            }
            return out;
        }
        if let Some(m) = self.v90.as_mut() {
            let out = m.step(line);
            self.notes.extend(m.take_notes());
            if m.take_retrain() {
                // 9.5.2: tone A and phase 2, whichever end began it; the
                // capabilities are not exchanged again.
                self.back_to_phase2();
                return out;
            }
            match m.status() {
                analogue::Status::Connected { .. } => {
                    self.connected_once = true;
                    self.failed_starts = 0;
                }
                analogue::Status::Failed(why) => {
                    // 9.5.2.1: back to V.90's phase 2.
                    let hopeless = m.route().is_some() && m.choice().is_none();
                    self.last_failure = Some(why);
                    self.failed_starts += 1;
                    self.back_to_phase2();
                    if hopeless || self.failed_starts > V90_RETRAINS {
                        // 9.2.2.1.9: this time, V.34's INFO1a.
                        self.notes.push("V.34 next time round, not V.90".into());
                        self.v34.decline_pcm();
                    }
                }
                _ => {}
            }
            return out;
        }
        let out = self.v34.step(line);
        let rtd = self.round_trip().unwrap_or(0.0);
        if self.hold.listen(line, hold::Role::Analogue, rtd, self.fs) {
            self.notes.push("V.92 hold: an MH request, not a retrain".into());
            return out;
        }
        if matches!(self.v34.status(), v34::Status::Connected { .. }) {
            self.connected_once = true;
        }
        let p2 = self.v34.phase2();
        // V.92 first: a Table 18 INFO1a is PCM upstream, and only one of the
        // two modems is ever built (9.5.2, 9.6.2).
        if p2.status() == phase2::Status::Done
            && self.v34.training().is_none()
            && let (Some(asked), Some(server)) = (p2.info1a_pcm_up(), p2.far_info0d())
        {
            // A full start-up asks for V.90's DIL and chooses the CPt and the
            // CPu from it (`v92::dil`): a robbed bit or a pad gets the
            // constellations V.90 would give it, where a guess made without
            // one has to be one every interval reads. A quick connect asks for
            // none, which is what keeps it quick: the CPt is then `cpt_for`'s
            // guess, which the analogue modem swaps for a slower one if TRN1d
            // says it cannot read it (`analogue::Modem::fit_cpt_to_line`), and
            // SCR stands in for the DIL (9.5.2.1.10). So does a full start-up
            // whose DIL carries none of the rates Jd enables.
            // Every upstream rate of 6.1 is offered, and the digital modem's
            // CPd chooses. A rate somebody pinned is asked for as it is:
            // downstream by a CPt of just the levels it needs (and as the
            // DIL's ceiling), upstream by a Ja that allows no other.
            let law = if server.a_law { Law::A } else { Law::Mu };
            let cpt = pcm_up::cpt_for(self.pinned.unwrap_or(DEFAULT_DOWN_DRN));
            let rates = self.pinned_up.map_or(0x7ffff, |drn| 1 << (drn - 1));
            let descriptor = if self.after_quick { Descriptor::none() } else { super::dil::design(law, asked.uinfo) };
            let mut settings = pcm_up::Settings::new(descriptor, rates, cpt);
            settings.read_dil = (!self.after_quick)
                .then(|| crate::v92::dil::Reading { power_limit: super::power_limit(&server), pinned: self.pinned });
            settings.md_length = asked.md_length;
            settings.uinfo = asked.uinfo;
            settings.limits = FilterLimits::from_info1a(asked.sections, asked.ltot_code, asked.lmax_code);
            // A short phase 2 measured none here: the last call's stands.
            settings.round_trip = p2.round_trip().or(self.remembered_round_trip).unwrap_or(0.0);
            if p2.was_short() {
                self.notes.push("V.92: short phase 2, no line probe".into());
            }
            settings.law = law;
            // Nobody chose a downstream rate: the line does.
            settings.rate_from_line = self.pinned.is_none();
            self.notes.push(format!(
                "V.92: PCM upstream (Table 18), U_INFO {}, {}-law, {}",
                asked.uinfo,
                if server.a_law { "A" } else { "mu" },
                if self.after_quick { "no DIL after a quick connect" } else { "asking for a DIL" }
            ));
            self.v92 = Some(Box::new(pcm_line::Line::new(settings, self.fs)));
            return out;
        }
        if p2.status() == phase2::Status::Done
            && self.v34.training().is_none()
            && let (Some(asked), Some(server), Some(info1d)) = (p2.info1a_pcm(), p2.far_info0d(), p2.info1c())
        {
            let ours_wide = true;
            let mut settings = analogue::Settings::new(&server, &info1d, &asked, p2.round_trip().unwrap_or(0.0), ours_wide);
            settings.v34_receive = p2.v34_receive_rate().unwrap_or(0);
            settings.pinned = self.pinned;
            // The call's first phase 2's, which every retrain's phase 2 is
            // handed on from (see [`phase2::Modem::again`]).
            settings.tone_b_level = p2.tone_b_level();
            self.v90 = Some(analogue::Modem::new(settings, self.fs));
        }
        out
    }
}

/// The digital modem's start-up, at the network's rate: a V.90 server, here
/// for the analogue modem to be tested against.
#[derive(Debug, Clone)]
pub struct Digital {
    law: Law,
    v34: v34::Modem,
    v90: Option<digital::Modem>,
    /// V.92's Phase 3 and 4, when the analogue modem asked for PCM upstream
    /// with a Table 18 INFO1a (9.5, 9.6). At most one of this and `v90` is
    /// ever built.
    v92: Option<pcm::Modem>,
    /// U.S. Robotics x2, when the caller's marker asked for it (see
    /// [`Self::x2`]). At most one of this, `v90` and `v92` is ever built.
    x2: Option<x2::server::Modem>,
    /// Whether this server answers as x2's, not as V.90's.
    offers_x2: bool,
    /// K56flex, when V.8 bis agreed it and phase 2's INFO1a said so (see
    /// [`Self::k56`]). At most one of this, `x2`, `v90` and `v92` is built.
    k56: Option<k56::server::Modem>,
    /// Whether V.8 bis agreed K56flex, so that phase 2 offers it.
    offers_k56: bool,
    /// K56flex retrains the client asked for in a row, and in all, and
    /// samples of data mode since the last.
    k56_retrains: u32,
    k56_total_retrains: u32,
    k56_data: u64,
    /// Renegotiations in K56flex data modes a retrain has since replaced.
    k56_renegotiations: u32,
    /// Whether K56flex retrained too many times in a row: the call is over.
    k56_failed: bool,
    /// What this end said in ITS INFO0d, and what it wants of V.92: phase 2
    /// is rebuilt from these when V.92 is asked for (see [`Self::with_v92`]).
    info0d: Info0d,
    lead_in: f64,
    wish: V92Wish,
    /// Phase 2 goes out through the codec like anything else, at the power
    /// INFO0d names; so does V.34, if that is what the call became.
    phase2_gain: f64,
    /// V.90 start-ups that have failed in a row.
    failed_starts: u32,
    /// Renegotiations in V.90 data modes a retrain has since replaced.
    renegotiations: u32,
    habits: digital::Habits,
    /// Whether data mode has been reached, after which a start-up is a
    /// retrain or a renegotiation rather than the call being placed.
    connected_once: bool,
    /// The upstream rate V.92's CPd is to ask for, as its drn, or None for
    /// what the line's noise allows (see `pcm::Modem::set_pinned_upstream`).
    pinned_up: Option<u8>,
    /// Lines for the transcript kept from a V.92 modem that has been put
    /// away.
    notes: Vec<String>,
    /// Short Phase 1 after this end's QCA1d, while it runs: QTS, ANSpcm and
    /// the wait for TONEq (9.2.4.3/V.92). Phase 2 is not stepped until it
    /// has been answered.
    quick: Option<quick::Answer>,
    /// Whether that wait ran out, and the line goes back to ANSam and V.8.
    quick_gave_up: bool,
    /// Modem-on-hold (8.9, 9.10), as the analogue modem's start-up has it.
    hold: Hold,
}

impl Digital {
    pub fn new(info0d: Info0d, lead_in: f64) -> Self {
        let law = if info0d.a_law { Law::A } else { Law::Mu };
        // A full-scale sine is +3.17 dBm0 in G.711.
        let phase2_gain = 10f64.powf((info0d.nominal_dbm0() - 3.17) / 20.0);
        Self {
            law,
            v34: v34::Modem::with_phase2(phase2::Modem::v90(Pcm::Digital(info0d), digital::FS, lead_in), digital::FS),
            v90: None,
            v92: None,
            x2: None,
            offers_x2: false,
            k56: None,
            offers_k56: false,
            k56_retrains: 0,
            k56_total_retrains: 0,
            k56_data: 0,
            k56_renegotiations: 0,
            k56_failed: false,
            info0d,
            lead_in,
            wish: V92Wish::default(),
            phase2_gain,
            failed_starts: 0,
            renegotiations: 0,
            habits: digital::Habits::default(),
            connected_once: false,
            pinned_up: None,
            notes: Vec::new(),
            quick: None,
            quick_gave_up: false,
            hold: Hold::default(),
        }
    }

    /// What this end does with a modem-on-hold request from the far end
    /// (`+PMHT`, V.250 6.8.3). Answering is mandatory whatever it says
    /// (9.10): a refusal is MHnack.
    pub fn set_hold_policy(&mut self, policy: hold::Policy) {
        self.hold.policy = policy;
    }

    /// Ask for a hold, a cleardown or a fast reconnect by MH (9.10.1.1), from
    /// V.92's data mode only, where circuit 107 is ON. False otherwise.
    pub fn request_hold(&mut self, request: hold::Request) -> bool {
        let up = self.v92.as_ref().is_some_and(|m| matches!(m.status(), pcm::Status::Connected { .. }));
        if !up || self.hold.busy() {
            return false;
        }
        let rtd = self.round_trip().unwrap_or(0.0);
        if let Some(mut m) = self.v92.take() {
            self.notes.extend(m.take_notes());
        }
        let t = hold::Transaction::initiate(hold::Role::Digital, request, self.hold.policy, rtd, digital::FS);
        self.hold.transaction = Some(Box::new(t));
        self.notes.push(format!("V.92 hold: asking ({request:?})"));
        true
    }

    /// Bring back a call this end put on hold: a retrain (V.250 6.3.7).
    /// False if this end is not away.
    pub fn resume_hold(&mut self) -> bool {
        if !self.hold.resume() {
            return false;
        }
        self.notes.push("V.92 hold: back, retraining".into());
        self.v34.restart_phase2();
        true
    }

    /// Where a modem-on-hold transaction stands, while there is one.
    pub fn hold_status(&self) -> Option<hold::Status> {
        self.hold.status()
    }

    /// What modem-on-hold has done since this was last asked.
    pub fn take_hold_events(&mut self) -> Vec<hold::Event> {
        std::mem::take(&mut self.hold.events)
    }

    /// Begin with the rest of short Phase 1: this end has just sent QCA1d in
    /// answer to a QC1a that asked for QTS at Ucode `uqts`, naming `level`
    /// for ANSpcm (9.2.4.1/V.92).
    ///
    /// Silence, QTS, QTS-bar and ANSpcm go out as the codewords they are,
    /// and Phase 2 begins when TONEq has been heard -- with the 75 ms of
    /// silence 9.2.4.3 puts before it, which is the lead-in this was built
    /// with. With no TONEq in two seconds [`Self::quick_gave_up`] says so
    /// and nothing more is sent: the line is V.8's again.
    pub fn after_quick(mut self, uqts: u8, level: v8::quick::AnspcmLevel) -> Self {
        self.quick = Some(quick::Answer::new(self.law, uqts, level));
        self
    }

    /// Whether short Phase 1 went unanswered, so that whoever owns the line
    /// sends ANSam again and carries on by V.8 (9.2.4.3/V.92).
    pub fn quick_gave_up(&self) -> bool {
        self.quick_gave_up
    }

    /// Whether short Phase 1 is still on the line.
    pub fn in_quick(&self) -> bool {
        self.quick.is_some()
    }

    /// V.92's downstream levels and their power, once the analogue modem has
    /// said which.
    pub fn down_levels(&self) -> Option<crate::v92::DownLevels> {
        self.v92.as_ref()?.down_levels()
    }

    /// The upstream rate V.92's CPd is to ask for, as its drn (1 is 24 000
    /// bit/s, 19 is 48 000), or None for this end's own choice. This
    /// start-up's too, if its CPd has not been designed yet.
    pub fn set_pinned_upstream(&mut self, drn: Option<u8>) {
        self.pinned_up = drn;
        if let Some(m) = self.v92.as_mut() {
            m.set_pinned_upstream(drn);
        }
    }

    /// Go about phase 3 this way.
    pub fn with_habits(mut self, habits: digital::Habits) -> Self {
        self.habits = habits;
        self
    }

    /// Offer V.92: INFO0d's two capability bits as Table 15/V.92 lays them
    /// out, and whether PCM upstream is wanted if the analogue modem asks
    /// for it with a Table 18 INFO1a.
    ///
    /// Phase 2 is rebuilt with V.92's INFO0 in it, so that the exchange is
    /// V.92's from the first INFO0d out. Everything after phase 2 follows
    /// what the analogue modem then asks for: a Table 10 INFO1a is V.90 and
    /// unchanged, a Table 18 one is PCM upstream, which is
    /// [`crate::v92::digital`]'s (9.5, 9.6).
    ///
    /// Call this before the call is placed; it throws the start-up away,
    /// which at that point is only the empty phase 2.
    pub fn with_v92(mut self, wish: V92Wish) -> Self {
        self.wish = wish;
        // The far ends this is for take a quarter of a second to turn round
        // to TRN1d, which the short one is over before (see `digital::TRN1D`).
        self.habits = digital::Habits::PATIENT;
        self.v34 = v34::Modem::with_phase2(
            phase2::Modem::v90(Pcm::DigitalV92(self.info0d, wish), digital::FS, self.lead_in),
            digital::FS,
        );
        self
    }

    /// What this end wants of V.92.
    pub fn wish(&self) -> V92Wish {
        self.wish
    }

    /// Whether both modems have shown V.92 capability (9.3).
    pub fn both_v92(&self) -> bool {
        self.v34.phase2().both_v92()
    }

    /// The server for a caller whose V.8 offered V.34 and no PCM, answering
    /// as V.34's answer modem with U.S. Robotics x2 on offer as well: an x2
    /// client's marker after this end's L1 makes the call x2's, and anything
    /// else leaves it V.34's (see [`phase2::Modem::answering_x2`]). x2 is
    /// mu-law only.
    pub fn x2(lead_in: f64) -> Self {
        let mut server = Self::new(super::server::ours(), lead_in);
        server.v34 = v34::Modem::with_phase2(phase2::Modem::answering_x2(digital::FS, lead_in), digital::FS);
        server.offers_x2 = true;
        server
    }

    /// The server after V.8 bis agreed K56flex: V.34's answer modem whose
    /// INFO1a says K56flex when the client's INFO1c accepts it (see
    /// [`phase2::Modem::answering_k56`]), and V.34 if it does not. K56flex
    /// is mu-law only.
    pub fn k56(lead_in: f64) -> Self {
        let mut server = Self::new(super::server::ours(), lead_in);
        server.v34 = v34::Modem::with_phase2(phase2::Modem::answering_k56(digital::FS, lead_in), digital::FS);
        server.offers_k56 = true;
        server
    }

    /// Whether K56flex is on offer.
    pub fn offers_k56(&self) -> bool {
        self.offers_k56
    }

    /// K56flex's server, once the call is K56flex's.
    pub fn k56_server(&self) -> Option<&k56::server::Modem> {
        self.k56.as_ref()
    }

    /// Whether K56flex is what the call came to.
    pub fn is_k56(&self) -> bool {
        self.k56.is_some()
    }

    /// Whether x2 is on offer.
    pub fn offers_x2(&self) -> bool {
        self.offers_x2
    }

    /// x2's server, once the call is x2's.
    pub fn x2_server(&self) -> Option<&x2::server::Modem> {
        self.x2.as_ref()
    }

    /// Whether x2 is what the call came to.
    pub fn is_x2(&self) -> bool {
        self.x2.is_some()
    }

    pub fn v34(&self) -> &v34::Modem {
        &self.v34
    }

    pub fn v90(&self) -> Option<&digital::Modem> {
        self.v90.as_ref()
    }

    /// V.92's Phase 3 and 4, once PCM upstream is what the call came to.
    pub fn v92(&self) -> Option<&pcm::Modem> {
        self.v92.as_ref()
    }

    /// Whether V.90 is what the call came to.
    pub fn is_v90(&self) -> bool {
        self.v90.is_some() || self.v92.is_some()
    }

    /// Whether V.92's PCM upstream is what the call came to.
    pub fn is_v92(&self) -> bool {
        self.v92.is_some()
    }

    /// What V.92's Phases 3 and 4 have done since this was last asked, a
    /// line each for the transcript.
    pub fn take_notes(&mut self) -> Vec<String> {
        let mut notes = std::mem::take(&mut self.notes);
        notes.extend(self.v92.as_mut().map(pcm::Modem::take_notes).unwrap_or_default());
        notes.extend(self.k56.as_mut().map(k56::server::Modem::take_notes).unwrap_or_default());
        notes
    }

    pub fn round_trip(&self) -> Option<f64> {
        self.v34.phase2().round_trip()
    }

    /// Whether there is anything to send bits into.
    pub fn accepts_bits(&self) -> bool {
        if let Some(m) = self.x2.as_ref() {
            return matches!(m.status(), x2::server::Status::Connected { .. });
        }
        if let Some(m) = self.k56.as_ref() {
            return matches!(m.status(), k56::server::Status::Connected { .. });
        }
        if self.hold.busy() {
            return false;
        }
        if self.v92.is_some() {
            // PCM inbound data mode is not built yet: Phase 4 stops at TRN2d
            // (see [`pcm::Modem`]), and nothing hands bits over before it.
            return matches!(self.v92.as_ref().map(pcm::Modem::status), Some(pcm::Status::Connected { .. }));
        }
        match self.v90.as_ref() {
            Some(m) => matches!(m.status(), digital::Status::Connected { .. }),
            None => self.v34.accepts_bits(),
        }
    }

    /// Whether the far end's data signal is there.
    pub fn carrier(&self) -> bool {
        if let Some(m) = self.x2.as_ref() {
            return !matches!(m.status(), x2::server::Status::Failed(_));
        }
        if self.k56_failed {
            return false;
        }
        if let Some(m) = self.k56.as_ref() {
            return !matches!(m.status(), k56::server::Status::Failed(_));
        }
        if self.hold.busy() {
            // On hold there is no data signal to lose (9.10.2.1).
            return true;
        }
        if let Some(m) = self.v92.as_ref() {
            return !matches!(m.status(), pcm::Status::Failed(_) | pcm::Status::ClearedDown);
        }
        match self.v90.as_ref() {
            Some(m) => m.carrier(),
            None => self.v34.carrier(),
        }
    }

    /// Full retrains since the call began.
    pub fn retrains(&self) -> u32 {
        self.v34.retrains() + self.k56_total_retrains
    }

    /// Rate renegotiations and cleardowns since the call began, V.90's and
    /// V.34's.
    pub fn renegotiations(&self) -> u32 {
        self.x2.as_ref().map_or(0, x2::server::Modem::rate_changes)
            + self.k56_renegotiations
            + self.k56.as_ref().map_or(0, k56::server::Modem::renegotiations)
            + self.renegotiations + self.v90.as_ref().map_or(0, digital::Modem::renegotiations) + self.v34.renegotiations()
    }

    /// The analogue modem's last upstream symbol, for a scope.
    pub fn constellation_point(&self) -> Option<(f64, f64)> {
        if let Some(m) = self.x2.as_ref() {
            return m.last_point();
        }
        if let Some(m) = self.k56.as_ref() {
            return m.last_point();
        }
        if let Some(m) = self.v92.as_ref() {
            // PCM, which has no plane: each symbol against the next.
            return m.pair();
        }
        match self.v90.as_ref() {
            Some(m) => m.last_point(),
            None => self.v34.constellation_point(),
        }
    }

    /// The largest coordinate the upstream's points reach, in the units of
    /// [`Self::constellation_point`].
    pub fn constellation_peak(&self) -> Option<f64> {
        if let Some(m) = self.x2.as_ref() {
            return Some(m.upstream_peak());
        }
        if let Some(m) = self.k56.as_ref() {
            return Some(m.upstream_peak());
        }
        if let Some(m) = self.v92.as_ref() {
            return Some(m.pair_peak());
        }
        match self.v90.as_ref() {
            Some(m) => Some(m.upstream_peak()),
            None => self.v34.constellation_peak(),
        }
    }

    /// Points the upstream is read against.
    pub fn constellation_size(&self) -> Option<usize> {
        if let Some(m) = self.x2.as_ref() {
            return Some(m.upstream_points());
        }
        if let Some(m) = self.k56.as_ref() {
            return Some(m.upstream_points());
        }
        if let Some(m) = self.v92.as_ref() {
            return Some(m.points());
        }
        match self.v90.as_ref() {
            Some(m) => Some(m.upstream_points()),
            None => self.v34.constellation_size(),
        }
    }

    pub fn status(&self) -> Status {
        if let Some(m) = self.x2.as_ref() {
            return match m.status() {
                x2::server::Status::Connected { downstream, upstream } => {
                    Status::Connected { transmit: downstream, receive: upstream }
                }
                x2::server::Status::Failed(why) => Status::Failed(why),
                // The client's rate change, with the call up.
                x2::server::Status::Running if self.connected_once => Status::Retraining,
                x2::server::Status::Running => Status::Running,
            };
        }
        if self.k56_failed {
            return Status::Failed("K56flex retrained too many times in a row");
        }
        if let Some(m) = self.k56.as_ref() {
            return match m.status() {
                k56::server::Status::Connected { downstream, upstream } => {
                    Status::Connected { transmit: downstream, receive: upstream }
                }
                k56::server::Status::Failed(why) => Status::Failed(why),
                // A renegotiation, with the call up.
                k56::server::Status::Running if self.connected_once => Status::Retraining,
                k56::server::Status::Running => Status::Running,
            };
        }
        if let Some(status) = self.hold.status() {
            return hold_status(status);
        }
        if let Some(m) = self.v92.as_ref() {
            return match m.status() {
                pcm::Status::Running | pcm::Status::Phase4 if self.connected_once => Status::Retraining,
                pcm::Status::Running | pcm::Status::Phase4 => Status::Running,
                pcm::Status::Failed(why) => Status::Failed(why),
                pcm::Status::ClearedDown => Status::ClearedDown,
                pcm::Status::Connected { downstream, upstream } => Status::Connected { transmit: downstream, receive: upstream },
            };
        }
        match self.v90.as_ref().map(digital::Modem::status) {
            Some(digital::Status::Connected { downstream, upstream }) => {
                Status::Connected { transmit: downstream, receive: upstream }
            }
            Some(digital::Status::Failed(why)) => Status::Failed(why),
            Some(digital::Status::ClearedDown) => Status::ClearedDown,
            // A renegotiation, or phases 3 and 4 again after a retrain: the
            // call is still up, as the analogue modem's start-up says too.
            // Reported as the start-up it is, a renegotiation looked to the
            // modem above like a call with no carrier, and ended it.
            Some(digital::Status::Running) if self.connected_once => Status::Retraining,
            Some(digital::Status::Running) => Status::Running,
            None => match self.v34.status() {
                v34::Status::Connected { transmit, receive } => Status::Connected { transmit, receive },
                v34::Status::Failed(why) => Status::Failed(why),
                v34::Status::Retraining => Status::Retraining,
                v34::Status::ClearedDown => Status::ClearedDown,
                _ if self.connected_once => Status::Retraining,
                _ => Status::Running,
            },
        }
    }

    pub fn phase(&self) -> &'static str {
        if let Some(q) = self.quick.as_ref() {
            return q.phase();
        }
        if let Some(m) = self.x2.as_ref() {
            return m.phase();
        }
        if let Some(m) = self.k56.as_ref() {
            return m.phase();
        }
        if let Some(phase) = self.hold.phase() {
            return phase;
        }
        if let Some(m) = self.v92.as_ref() {
            return m.phase();
        }
        match self.v90.as_ref() {
            Some(m) => m.phase(),
            None if self.v34.training().is_none() && self.offers_x2 => "V.34 phase 2 (x2 on offer)",
            None if self.v34.training().is_none() && self.offers_k56 => "V.34 phase 2 (K56flex on offer)",
            None if self.v34.training().is_none() => "V.90 phase 2",
            None => self.v34.phase(),
        }
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        if let Some(m) = self.x2.as_mut() {
            return m.take_bits();
        }
        if let Some(m) = self.k56.as_mut() {
            return m.take_bits();
        }
        if let Some(m) = self.v92.as_mut() {
            return m.take_bits();
        }
        match self.v90.as_mut() {
            Some(m) => m.take_bits(),
            None => self.v34.take_bits(),
        }
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        if let Some(m) = self.x2.as_mut() {
            m.send_bits(bits);
            return;
        }
        if let Some(m) = self.k56.as_mut() {
            m.send_bits(bits);
            return;
        }
        if let Some(m) = self.v92.as_mut() {
            m.send_bits(bits);
            return;
        }
        match self.v90.as_mut() {
            Some(m) => m.send_bits(bits),
            None => self.v34.send_bits(bits),
        }
    }

    pub fn pending_bits(&self) -> usize {
        if let Some(m) = self.x2.as_ref() {
            return m.pending_bits();
        }
        if let Some(m) = self.k56.as_ref() {
            return m.pending_bits();
        }
        if let Some(m) = self.v92.as_ref() {
            return m.pending_bits();
        }
        match self.v90.as_ref() {
            Some(m) => m.pending_bits(),
            None => self.v34.pending_bits(),
        }
    }

    /// How many bits one downstream fill can take, for a caller keeping the
    /// queue fed (see [`pcm::Modem::fill_bits`]). Zero when there is no V.92
    /// data mode, whose fills are the ones that take more than a handful.
    pub fn fill_bits(&self) -> usize {
        self.v92.as_ref().map_or(0, pcm::Modem::fill_bits)
    }

    /// Start a full retrain (9.5.1.1).
    pub fn retrain(&mut self) -> bool {
        // x2's server starts neither a retrain nor a rate change: only the
        // client does. Nor does K56flex's (the facts' decision 13).
        if self.x2.is_some() || self.k56.is_some() {
            return false;
        }
        if self.v92.is_some() {
            // 9.7.1.1: back through V.92's Phase 2, which for this end is
            // V.34's phase 2 with V.90's INFO sequences in it.
            self.v92 = None;
            self.v34.restart_phase2();
            return true;
        }
        match self.v90.as_mut() {
            Some(m) => {
                m.start_retrain();
                true
            }
            None => self.v34.retrain(),
        }
    }

    /// Renegotiate from data mode (9.6.1.1), asking the analogue modem to
    /// send no faster than `upstream`, a multiple of 2400.
    pub fn renegotiate(&mut self, upstream: u8) -> bool {
        if self.v92.is_some() || self.x2.is_some() || self.k56.is_some() {
            return false;
        }
        match self.v90.as_mut() {
            Some(m) => m.renegotiate(upstream),
            None => self.v34.renegotiate(upstream),
        }
    }

    /// End the call from data mode (9.7).
    pub fn clear_down(&mut self) -> bool {
        if self.x2.is_some() {
            return false;
        }
        if let Some(m) = self.k56.as_mut() {
            // No K56flex cleardown is known (the facts' "Retrain"): the call
            // ends at once, with nothing sent.
            m.end();
            return true;
        }
        match self.v90.as_mut() {
            Some(m) => m.clear_down(),
            None => self.v34.clear_down(),
        }
    }

    /// One network sample in, one out.
    pub fn step(&mut self, input: f64) -> f64 {
        if let Some(q) = self.quick.as_mut() {
            // Codewords, at their own level: not Phase 2's gain.
            let out = q.step(input);
            match q.status() {
                quick::Status::Running => {}
                quick::Status::Answered => self.quick = None,
                quick::Status::GaveUp => self.quick_gave_up = true,
            }
            return out;
        }
        if let Some(m) = self.x2.as_mut() {
            // Octets, at their own level.
            let out = m.step(input);
            if matches!(m.status(), x2::server::Status::Connected { .. }) {
                self.connected_once = true;
            }
            return out;
        }
        if self.k56_failed {
            return 0.0;
        }
        if let Some(m) = self.k56.as_mut() {
            // Octets, at their own level.
            let out = m.step(input);
            if matches!(m.status(), k56::server::Status::Connected { .. }) {
                self.connected_once = true;
                self.k56_data += 1;
                // Two seconds of data forget the retrains before.
                if self.k56_data as f64 > K56_FORGET * digital::FS {
                    self.k56_retrains = 0;
                }
            }
            if m.take_retrain() {
                // V.34 11.5: phase 2 again, and the whole training after it.
                self.notes.extend(m.take_notes());
                self.k56_renegotiations += m.renegotiations();
                self.k56 = None;
                self.k56_retrains += 1;
                self.k56_total_retrains += 1;
                self.k56_data = 0;
                if self.k56_retrains > K56_RETRAINS {
                    self.notes.push("K56flex: too many retrains in a row".to_owned());
                    self.k56_failed = true;
                } else {
                    self.v34.restart_phase2();
                }
            }
            return out;
        }
        if let Some((out, retrain)) = self.hold.step(input) {
            if retrain {
                self.notes.push("V.92 hold: over, retraining".into());
                self.v34.restart_phase2();
            }
            // Phase 2's own power (8.2/V.90): RT, MH and ANSam alike.
            return out * self.phase2_gain;
        }
        if let Some(m) = self.v92.as_mut() {
            let out = m.step(input);
            if m.take_retrain() {
                // 9.7.1.2: the analogue modem's Tone A, and Phase 2 again.
                // Its notes are taken first, or the line that says why is
                // lost with the modem.
                self.notes.extend(m.take_notes());
                let from_data = self.connected_once;
                self.v92 = None;
                self.v34.restart_phase2();
                if from_data {
                    // It may be a hold request (9.10.1.1).
                    let rtd = self.round_trip().unwrap_or(0.0);
                    self.hold.arm(hold::Role::Digital, rtd, digital::FS);
                }
                return out;
            }
            let failed = matches!(m.status(), pcm::Status::Failed(_));
            if matches!(m.status(), pcm::Status::Connected { .. }) {
                self.failed_starts = 0;
                self.connected_once = true;
            }
            if failed && self.failed_starts < V90_RETRAINS {
                // 9.7.1.1: back through Phase 2 for another go.
                self.failed_starts += 1;
                self.v92 = None;
                self.v34.restart_phase2();
            }
            return out;
        }
        if let Some(m) = self.v90.as_mut() {
            let out = m.step(input);
            let failed = matches!(m.status(), digital::Status::Failed(_));
            if matches!(m.status(), digital::Status::Connected { .. }) {
                self.failed_starts = 0;
                self.connected_once = true;
            }
            if m.take_retrain() || (failed && self.failed_starts < V90_RETRAINS) {
                // 9.5.1: tone B and phase 2.
                self.failed_starts += u32::from(failed);
                self.renegotiations += m.renegotiations();
                self.v90 = None;
                self.v34.restart_phase2();
            }
            return out;
        }
        let out = self.v34.step(input);
        let rtd = self.round_trip().unwrap_or(0.0);
        if self.hold.listen(input, hold::Role::Digital, rtd, digital::FS) {
            self.notes.push("V.92 hold: an MH request, not a retrain".into());
            return out * self.phase2_gain;
        }
        if matches!(self.v34.status(), v34::Status::Connected { .. }) {
            self.connected_once = true;
        }
        let p2 = self.v34.phase2();
        // K56flex's INFO1a gone: phase 3 on is K56flex's.
        if p2.status() == phase2::Status::Done
            && p2.k56_flagged()
            && let Some(info1a) = p2.info1a()
        {
            let settings = k56::server::Settings {
                band: crate::v34::qam::Band::new(info1a.call_to_answer, info1a.probed.high_carrier),
                top: k56::server::TOP,
                top_upstream: 14,
            };
            self.notes.push("K56flex: INFO1a said K56flex; the K56flex training follows".to_owned());
            self.k56 = Some(k56::server::Modem::new(settings));
            return 0.0;
        }
        // An x2 client's marker in place of its L2: phase 3 on is x2's.
        if p2.status() == phase2::Status::Done
            && let Some(marker) = p2.x2_marker()
        {
            let settings = x2::server::Settings { marker, round_trip: p2.round_trip().unwrap_or(0.0) };
            self.x2 = Some(x2::server::Modem::new(settings));
            return 0.0;
        }
        if std::env::var_os("PHASE2_TRACE").is_some() && p2.status() == phase2::Status::Done {
            eprintln!(
                "P2TRACE data mode: both_v92 {} far_flags {:?} table18 {:?} table10 {:?}",
                p2.both_v92(),
                p2.far_pcm_flags(),
                p2.info1a_pcm_up().is_some(),
                p2.info1a_pcm().is_some()
            );
        }
        // V.92 first: a Table 18 INFO1a is PCM upstream, and only one of the
        // two modems is ever built (9.5, 9.6).
        if p2.status() == phase2::Status::Done
            && self.v34.training().is_none()
            && let Some(asked) = p2.info1a_pcm_up()
        {
            let wide = p2.far_capabilities().is_some_and(|f| f.constellation_1664);
            let mut settings = pcm::Settings::new(self.law, &asked, p2.round_trip().unwrap_or(0.0), wide);
            settings.habits = pcm::Habits::LIVE;
            let mut modem = pcm::Modem::new(settings);
            modem.set_pinned_upstream(self.pinned_up);
            self.v92 = Some(modem);
        }
        if p2.status() == phase2::Status::Done
            && self.v34.training().is_none()
            && let (Some(asked), Some(info1d)) = (p2.info1a_pcm(), p2.info1c())
        {
            let wide = p2.far_capabilities().is_some_and(|f| f.constellation_1664);
            let mut settings = digital::Settings::new(self.law, &info1d, &asked, p2.round_trip().unwrap_or(0.0), wide);
            settings.habits = self.habits;
            self.v90 = Some(digital::Modem::new(settings));
        }
        // Everything that is not V.90's codewords goes out at that power:
        // phase 2, and V.34 if that is what the call became.
        out * self.phase2_gain
    }
}
