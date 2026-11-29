//! V.26 and V.26 bis: one end of a call.
//!
//! V.26 is a leased-circuit modem on four wires (clause 1), so it has no call
//! set-up of its own. Here the answering end waits a second off hook, as a
//! Bell 103 does, and raises the synchronizing signal of 2.4, "the continuous
//! transmission of dibit 11"; the calling end hears it and raises its own;
//! each end is connected once it has held the other's signal. Both carriers
//! then stay up. On two wires the two directions are in one band and nothing
//! here cancels the echo, so V.26 needs a line with no echo on it: four
//! wires, or a cable from one sound card to another.
//!
//! V.26 bis is for the switched network, half duplex (clause 1). The call
//! opens with V.25's answering sequence (clause 9); then the ends take turns
//! as Bell 202 and V.23 ends do. A turn is the synchronizing signal for the
//! circuit 106 response time of Table 3/V.26 bis, the data, and binary ones
//! while the carrier fades out. The rate is set at both ends, 2400 or 1200
//! bit/s: V.250 6.4.1 notes there is no automatic negotiation for V.26 bis.

use std::collections::VecDeque;

use super::{Coding, Fill, Receiver, Transmitter};
use crate::bell103::Role;
use crate::v25;

/// Which of the two, and how it codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// V.26, duplex, alternative A or B.
    FourWire(Coding),
    /// V.26 bis, half duplex, at 2400 (alternative B, 2.4.1) or 1200 (2.5.1).
    Bis { rate: u32 },
}

impl Plan {
    fn coding(self) -> Coding {
        match self {
            Self::FourWire(coding) => coding,
            Self::Bis { rate } if rate >= 2400 => Coding::B,
            Self::Bis { .. } => Coding::Bis1200,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::FourWire(_) => "V.26",
            Self::Bis { .. } => "V.26 bis",
        }
    }
}

mod timing {
    /// V.26: off hook and quiet this long before the answering end's
    /// synchronizing signal, as a Bell 103 waits before its mark.
    pub const ANSWER_DELAY: f64 = 1.0;
    /// The far synchronizing signal held this long, settled, before this
    /// end believes it.
    pub const HEARD: f64 = 0.15;
    /// And this long more before data.
    pub const HELD: f64 = 0.2;
    /// Table 3/V.26 bis, circuit 106 OFF to ON, a) "65 ms to 100 ms", with
    /// limited protection against line echoes: the synchronizing signal in
    /// front of each turn.
    pub const SYNC: f64 = 0.080;
    /// Binary ones after the last bit, in case there is more, and to carry
    /// the far receiver's held-back symbols out.
    pub const HANG: f64 = 0.020;
    /// The carrier fades over this long, still sending ones, so that the far
    /// receiver sees its level fall before the signal goes.
    pub const FADE: f64 = 0.020;
    /// Quiet before a turn: the calling end, and the answering end, which
    /// defers.
    pub const QUIET_CALLING: f64 = 0.015;
    pub const QUIET_ANSWERING: f64 = 0.060;
    /// 5.4 a): circuit 104 clamped after this end's carrier goes, "where
    /// required", 150 +/- 25 ms and optional. Held shorter here, for the
    /// reason `v23` gives: a far end's turn begins 45 ms after this one
    /// ends at the earliest.
    pub const CLAMP: f64 = 0.030;
    pub const PATIENCE: f64 = 60.0;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// V.26: answering, off hook and quiet. V.26 bis: V.25's sequence.
    Answering,
    /// Calling: waiting for the far signal (V.26) or the end of the answer
    /// tone (V.26 bis).
    Listening,
    /// V.26: carrier up, waiting to hold the far signal.
    Syncing,
    Connected,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    Quiet,
    Sync,
    Sending,
    Hang,
    Fade,
    /// The shaping pulse's tail, after the last symbol.
    Tail,
}

/// One end of a V.26 or V.26 bis call.
#[derive(Debug)]
pub struct Modem {
    plan: Plan,
    role: Role,
    state: State,
    turn: Turn,
    step: f64,
    elapsed: f64,
    total: f64,
    held: f64,
    turn_elapsed: f64,
    quiet: f64,
    since_own: f64,
    answerer: v25::Answerer,
    listener: v25::Listener,
    tx: Transmitter,
    rx: Receiver,
    bits: Vec<bool>,
    /// V.26 bis: bits waiting for this end's next turn.
    queue: VecDeque<bool>,
}

impl Modem {
    pub fn new(plan: Plan, role: Role, fs: f64) -> Self {
        let coding = plan.coding();
        Self {
            plan,
            role,
            state: match role {
                Role::Originate => State::Listening,
                Role::Answer => State::Answering,
            },
            turn: Turn::Quiet,
            step: 1.0 / fs,
            elapsed: 0.0,
            total: 0.0,
            held: 0.0,
            turn_elapsed: 0.0,
            quiet: 0.0,
            since_own: f64::INFINITY,
            answerer: v25::Answerer::new(fs),
            listener: v25::Listener::new(fs),
            tx: Transmitter::new(coding, fs),
            rx: Receiver::new(coding, fs),
            bits: Vec::new(),
            queue: VecDeque::new(),
        }
    }

    pub fn plan(&self) -> Plan {
        self.plan
    }

    fn half_duplex(&self) -> bool {
        matches!(self.plan, Plan::Bis { .. })
    }

    pub fn step(&mut self, line: f64) -> f64 {
        self.listen(line);
        self.advance();
        self.speak()
    }

    fn listen(&mut self, line: f64) {
        if self.half_duplex() {
            if self.state == State::Listening {
                self.listener.feed(line);
            }
            // While this end has the line, what comes back is its own echo.
            let listening = self.turn == Turn::Quiet && self.since_own >= timing::CLAMP;
            self.rx.mute(!listening);
            self.rx.feed(line);
        } else {
            self.rx.feed(line);
        }
        let bits = self.rx.take_bits();
        if self.state == State::Connected {
            self.bits.extend(bits);
        }
    }

    fn advance(&mut self) {
        self.elapsed += self.step;
        self.total += self.step;
        let settled = self.rx.settled();
        match self.state {
            State::Answering => {
                if self.half_duplex() {
                    if self.answerer.done() {
                        self.enter(State::Connected);
                    }
                } else if self.elapsed >= timing::ANSWER_DELAY {
                    self.raise_sync();
                    self.enter(State::Syncing);
                }
            }
            State::Listening => {
                if self.half_duplex() {
                    if self.listener.done() {
                        self.enter(State::Connected);
                    }
                } else if self.hold(settled) >= timing::HEARD {
                    self.raise_sync();
                    self.enter(State::Syncing);
                }
            }
            State::Syncing => {
                if self.hold(settled) >= timing::HELD {
                    self.enter(State::Connected);
                }
            }
            State::Connected => {
                if self.half_duplex() {
                    self.take_turns();
                }
            }
            State::Failed => {}
        }
        if !matches!(self.state, State::Connected | State::Failed) && self.total >= timing::PATIENCE {
            self.state = State::Failed;
        }
    }

    /// The synchronizing signal: binary ones and nothing queued.
    fn raise_sync(&mut self) {
        self.tx.set_gain(1.0);
        self.tx.set_fill(Fill::Bits(true));
    }

    fn take_turns(&mut self) {
        self.turn_elapsed += self.step;
        if self.turn == Turn::Quiet {
            self.since_own += self.step;
        }
        match self.turn {
            Turn::Quiet => {
                let waiting = !self.queue.is_empty();
                self.quiet = if self.rx.carrier() || !waiting { 0.0 } else { self.quiet + self.step };
                let wait = match self.role {
                    Role::Originate => timing::QUIET_CALLING,
                    Role::Answer => timing::QUIET_ANSWERING,
                };
                if waiting && self.quiet >= wait {
                    // The synchronizing signal goes in front of the data
                    // in the queue itself, so that the data starts on the
                    // symbol after it.
                    let symbols = (timing::SYNC * super::BAUD).round() as usize;
                    let sync: Vec<bool> = self.tx.coding().sync_bits().repeat(symbols);
                    let data: Vec<bool> = self.queue.drain(..).collect();
                    self.tx.push_bits(&sync);
                    self.tx.push_bits(&data);
                    self.raise_sync();
                    self.set_turn(Turn::Sync);
                }
            }
            Turn::Sync => {
                if self.turn_elapsed >= timing::SYNC {
                    self.set_turn(Turn::Sending);
                }
            }
            Turn::Sending => {
                if self.tx.pending_bits() == 0 {
                    self.set_turn(Turn::Hang);
                }
            }
            Turn::Hang => {
                if self.tx.pending_bits() > 0 {
                    self.set_turn(Turn::Sending);
                } else if self.turn_elapsed >= timing::HANG {
                    self.set_turn(Turn::Fade);
                }
            }
            Turn::Fade => {
                let left = 1.0 - self.turn_elapsed / timing::FADE;
                self.tx.set_gain(left.max(0.0));
                if self.turn_elapsed >= timing::FADE {
                    self.tx.set_fill(Fill::Silence);
                    self.set_turn(Turn::Tail);
                }
            }
            Turn::Tail => {
                if !self.tx.is_sounding() {
                    self.tx.set_gain(1.0);
                    self.quiet = 0.0;
                    self.since_own = 0.0;
                    self.set_turn(Turn::Quiet);
                }
            }
        }
    }

    fn speak(&mut self) -> f64 {
        match self.state {
            State::Answering if self.half_duplex() => self.answerer.next_sample(),
            State::Connected if self.half_duplex() && self.turn == Turn::Quiet => {
                self.tx.next_sample();
                0.0
            }
            State::Answering | State::Listening if !self.half_duplex() => 0.0,
            State::Failed => 0.0,
            _ => self.tx.next_sample(),
        }
    }

    fn set_turn(&mut self, turn: Turn) {
        self.turn = turn;
        self.turn_elapsed = 0.0;
    }

    fn enter(&mut self, state: State) {
        self.state = state;
        self.elapsed = 0.0;
        self.held = 0.0;
    }

    fn hold(&mut self, present: bool) -> f64 {
        self.held = if present { self.held + self.step } else { 0.0 };
        self.held
    }

    pub fn rate(&self) -> u32 {
        self.plan.coding().bits_per_second()
    }

    pub fn status(&self) -> super::Status {
        match self.state {
            State::Connected => super::Status::Connected(self.rate()),
            State::Failed => super::Status::Failed,
            _ => super::Status::Negotiating,
        }
    }

    pub fn phase(&self) -> &'static str {
        match self.state {
            State::Answering if self.half_duplex() => self.answerer.phase(),
            State::Answering => "waiting",
            State::Listening if self.half_duplex() && self.listener.heard() => "tone ending",
            State::Listening => "listening",
            State::Syncing => "synchronizing",
            State::Connected if !self.half_duplex() => "connected",
            State::Connected => match self.turn {
                Turn::Quiet if self.rx.carrier() => "receiving",
                Turn::Quiet => "idle",
                Turn::Sync => "synchronizing",
                Turn::Sending => "sending",
                Turn::Hang => "hang",
                Turn::Fade | Turn::Tail => "turn-off",
            },
            State::Failed => "failed",
        }
    }

    pub fn transmitting(&self) -> bool {
        match self.state {
            State::Connected if self.half_duplex() => self.turn != Turn::Quiet,
            State::Connected | State::Syncing => true,
            _ => false,
        }
    }

    /// Up for the whole of a connected half-duplex call; the far carrier on
    /// a duplex one.
    pub fn carrier(&self) -> bool {
        (self.half_duplex() && self.state == State::Connected) || self.rx.carrier()
    }

    pub fn far_carrier(&self) -> bool {
        self.rx.carrier()
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.bits)
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        // A turn that is ending cannot take more: it waits for the next.
        if self.half_duplex() && matches!(self.turn, Turn::Quiet | Turn::Fade | Turn::Tail) {
            self.queue.extend(bits.iter().copied());
        } else {
            self.tx.push_bits(bits);
        }
    }

    pub fn pending_bits(&self) -> usize {
        self.tx.pending_bits() + self.queue.len()
    }

    pub fn constellation_point(&self) -> (f64, f64) {
        self.rx.constellation_point()
    }

    pub fn residual_error(&self) -> f64 {
        self.rx.residual_error()
    }
}
