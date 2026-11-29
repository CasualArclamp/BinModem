//! V.23: 600 or 1200 baud frequency shift keying forward, with a 75 baud
//! backward channel.
//!
//! The modem of Prestel, Minitel and every other videotex service. The
//! forward channel uses the middle of the band and the backward channel the
//! bottom of it, so the two can run at the same time on two wires with no
//! echo canceller (clauses 2 and 4):
//!
//! | channel | mark (1) | space (0) | rate |
//! |---|---|---|---|
//! | forward, mode 1 | 1300 Hz | 1700 Hz | up to 600 baud |
//! | forward, mode 2 | 1300 Hz | 2100 Hz | up to 1200 baud |
//! | backward | 390 Hz | 450 Hz | up to 75 baud |
//!
//! V.250 Table 13 names two ways to use them:
//!
//! - `V23C`, "constant carrier, asymmetric FDM": one end sends the forward
//!   channel and the other end sends the backward channel, both all the time.
//!   A videotex terminal calls and receives 1200 bit/s, and its keyboard goes
//!   back at 75 bit/s. Either end can be the one that sends forward.
//! - `V23S`, "switched carrier, TDM": the forward channel only, in both
//!   directions, one end at a time. The ends take turns as Bell 202 ends do.
//!
//! Characters are start-stop on the line, as at 300 bit/s: the receiver finds
//! each one on its own start bit and hands up the byte. A Minitel sends seven
//! data bits, even parity and one stop bit, which is ten bits a character as
//! eight data bits and no parity is, so the bytes cross unchanged and the
//! parity bit arrives as the top bit.
//!
//! The call opens with V.25's answering sequence (clause 10), then the
//! answering end raises its carrier and the calling end answers it.

use std::collections::VecDeque;

use dsp::filter::{Cascade, OnePole};
use dsp::{FskDetector, butter_highpass, butter_lowpass};

use crate::bell103::Role;
use crate::framing::{AsyncBits, AsyncFramer};
use crate::v25;

/// Clause 2, mode 1, as `(space, mark)`: FZ = 1300 Hz is "symbol 1, mark"
/// and FA = 1700 Hz is "symbol 0, space".
pub const MODE_1: (f64, f64) = (1700.0, 1300.0);
/// Clause 2, mode 2, as `(space, mark)`: 1300 Hz mark, 2100 Hz space.
pub const MODE_2: (f64, f64) = (2100.0, 1300.0);
/// Clause 4, the backward channel, as `(space, mark)`: FZ = 390 Hz mark and
/// FA = 450 Hz space.
pub const BACKWARD: (f64, f64) = (450.0, 390.0);
/// Clause 4: "modulation rate up to 75 bauds".
pub const BACKWARD_BAUD: f64 = 75.0;

/// Which of the two forward channels (clause 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speed {
    /// Mode 1: up to 600 baud, for lines with loaded cables or signalling
    /// receivers near 2000 Hz.
    Mode1,
    /// Mode 2: up to 1200 baud.
    Mode2,
}

impl Speed {
    pub fn baud(self) -> f64 {
        match self {
            Self::Mode1 => 600.0,
            Self::Mode2 => 1200.0,
        }
    }

    /// The forward channel's tones, as `(space, mark)`.
    pub fn tones(self) -> (f64, f64) {
        match self {
            Self::Mode1 => MODE_1,
            Self::Mode2 => MODE_2,
        }
    }

    /// The forward rate a ceiling in bit/s allows: mode 1 below 1200.
    pub fn at_most(rate: u32) -> Self {
        if rate != 0 && rate < 1200 { Self::Mode1 } else { Self::Mode2 }
    }
}

/// How the two ends share the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// `V23C`: constant carriers, the forward channel one way and the
    /// backward channel the other.
    Asymmetric {
        speed: Speed,
        /// Whether the calling end is the one that receives the forward
        /// channel. True is Prestel and Minitel: the terminal calls, and the
        /// service sends it 1200 bit/s.
        caller_receives_forward: bool,
    },
    /// `V23S`: the forward channel both ways, one end at a time.
    HalfDuplex { speed: Speed },
}

impl Plan {
    /// The usual videotex call: the caller receives 1200 and sends 75.
    pub const VIDEOTEX: Self = Self::Asymmetric { speed: Speed::Mode2, caller_receives_forward: true };

    /// What `role` sends and receives, as `(tones, baud)` each way.
    fn channels(self, role: Role) -> (Channel, Channel) {
        match self {
            Self::Asymmetric { speed, caller_receives_forward } => {
                let forward = Channel { tones: speed.tones(), baud: speed.baud(), forward: true };
                let backward = Channel { tones: BACKWARD, baud: BACKWARD_BAUD, forward: false };
                let receives_forward = (role == Role::Originate) == caller_receives_forward;
                if receives_forward { (backward, forward) } else { (forward, backward) }
            }
            Self::HalfDuplex { speed } => {
                let forward = Channel { tones: speed.tones(), baud: speed.baud(), forward: true };
                (forward, forward)
            }
        }
    }
}

/// One channel: two tones and a rate.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Channel {
    /// As `(space, mark)`.
    tones: (f64, f64),
    baud: f64,
    forward: bool,
}

mod timing {
    /// Table 3/V.23, circuit 109 OFF to ON during call establishment:
    /// "300 ms to 700 ms". The far carrier, at mark, is held this long
    /// before this end believes it.
    pub const CARRIER_HELD: f64 = 0.45;
    /// The far end at idle mark this long before data may flow.
    pub const MARK_HELD: f64 = 0.2;
    /// Table 3/V.23, circuit 106 OFF to ON, "20 ms to 40 ms" with no
    /// protection against line echoes: the mark sent before the first bit
    /// of a turn.
    pub const RTS_CTS: f64 = 0.030;
    /// Mark held after the last bit, in case there is more.
    pub const HANG: f64 = 0.020;
    /// The carrier fades out over this long, so that the far receiver sees
    /// the level fall 6 dB while its discriminator still reads mark,
    /// and the ring-down of its filters does not come out as a character.
    /// V.23 has no turn-off tone, as Bell 202 has.
    pub const FADE: f64 = 0.020;
    /// Quiet needed before a turn: the calling end, and the answering end,
    /// which defers.
    pub const QUIET_CALLING: f64 = 0.015;
    pub const QUIET_ANSWERING: f64 = 0.060;
    /// 8.5 i): circuit 104 held at mark after this end's carrier goes,
    /// "where required to protect circuit 104 from false signals". The
    /// clause gives 150 +/- 25 ms and makes it optional. A far end starts
    /// its turn at the earliest a quiet wait and an RTS-to-CTS delay after
    /// this one stops, which is 45 ms, so the clamp is held shorter than
    /// that: long enough for this end's own echo to die away.
    pub const CLAMP: f64 = 0.030;
    /// Nothing recognisable for this long and the attempt is abandoned.
    pub const PATIENCE: f64 = 60.0;
}

/// Continuous-phase FSK transmitter at any rate, idle at mark.
#[derive(Debug)]
struct FskTx {
    fs: f64,
    space: f64,
    mark: f64,
    phase: f64,
    countdown: f64,
    sps: f64,
    pending: VecDeque<bool>,
    current: bool,
}

impl FskTx {
    fn new(channel: Channel, fs: f64) -> Self {
        Self {
            fs,
            space: channel.tones.0,
            mark: channel.tones.1,
            phase: 0.0,
            countdown: 0.0,
            sps: fs / channel.baud,
            pending: VecDeque::new(),
            current: true,
        }
    }

    fn tone(&mut self, hz: f64) -> f64 {
        self.phase += hz / self.fs;
        self.phase -= self.phase.floor();
        (self.phase * std::f64::consts::TAU).cos()
    }

    fn mark(&mut self) -> f64 {
        self.tone(self.mark)
    }

    fn data(&mut self) -> f64 {
        self.countdown -= 1.0;
        if self.countdown <= 0.0 {
            self.countdown += self.sps;
            self.current = self.pending.pop_front().unwrap_or(true);
        }
        let hz = if self.current { self.mark } else { self.space };
        self.tone(hz)
    }

    /// Start the next bit on the next sample, from idle mark.
    fn restart(&mut self) {
        self.current = true;
        self.countdown = 0.0;
    }

    fn drained(&self) -> bool {
        self.pending.is_empty() && self.current
    }
}

/// Start-stop receiver at any rate, with a filter in front that keeps this
/// end's own channel out.
#[derive(Debug)]
struct FskRx {
    guard: Cascade,
    detector: FskDetector,
    framer: AsyncFramer,
    level: f64,
    symbol: Option<f64>,
    step: f64,
    /// How far the discriminator sits from the nearer of its two tones,
    /// squared and smoothed: near nothing for a carrier, near one or more
    /// for noise.
    spread: OnePole,
    /// Seconds the discriminator has sat at mark with a carrier under it.
    marked: f64,
    /// Whether a far carrier is believed: see [`FskRx::carrier`].
    present: bool,
    /// The loudest the carrier has been, falling slowly: a carrier that
    /// drops 6 dB below it is fading out.
    loudest: f64,
    loudest_decay: f64,
}

/// The mark a carrier must hold for, steady, before it is believed. Every
/// carrier starts at idle mark -- the half-duplex preamble is 30 ms of it --
/// and noise does not sit at one frequency for this long.
const MARK_ON: f64 = 0.008;
/// The spread above which what is on the line is not a carrier.
const SPREAD_OFF: f64 = 0.6;
/// A carrier whose level falls to this share of its loudest is going: 6 dB.
const FADING: f64 = 0.5;
/// How fast the loudest is forgotten, so that a line whose level drifts
/// over a long call is followed.
const LOUDEST_SECONDS: f64 = 1.0;

impl FskRx {
    fn new(channel: Channel, fs: f64) -> Self {
        let (space, mark) = channel.tones;
        // The discriminator's own band-pass is as wide as the shift plus most
        // of a baud each side, which for mode 2 runs from 220 Hz to 3180 Hz
        // and takes in the whole backward channel. On two wires this end's
        // own backward carrier comes back at full strength, so the forward
        // receiver has a high-pass in front of it, an octave clear of 450 Hz
        // and an octave clear of 1300 Hz the other way. The backward receiver
        // has a low-pass, for the same reason the other way round.
        let guard = if channel.forward {
            butter_highpass(8, 900.0, fs)
        } else {
            butter_lowpass(8, 700.0, fs)
        };
        Self {
            guard,
            detector: FskDetector::new(space, mark, channel.baud, fs),
            framer: AsyncFramer::new(channel.baud, fs, 8),
            level: 0.0,
            symbol: None,
            step: 1.0 / fs,
            // Two bits long, and never shorter than 3 ms.
            spread: OnePole::starting_at(1.0, (2.0 / channel.baud).max(0.003), fs),
            marked: 0.0,
            present: false,
            loudest: 0.0,
            loudest_decay: (-1.0 / (LOUDEST_SECONDS * fs)).exp(),
        }
    }

    /// One sample; `listening` false holds the framer at idle mark.
    fn feed(&mut self, sample: f64, listening: bool) -> Option<u8> {
        let level = self.detector.feed(self.guard.process(sample));
        self.level = level;
        let carrier = self.detector.carrier();
        let off = (level.abs() - 1.0).powi(2);
        let spread = self.spread.process(off.min(4.0));
        self.marked = if carrier && (level - 1.0).abs() < 0.4 { self.marked + self.step } else { 0.0 };
        let envelope = self.detector.level();
        self.loudest = envelope.max(self.loudest * self.loudest_decay);
        if self.present {
            self.present = carrier && spread < SPREAD_OFF && envelope > FADING * self.loudest;
        } else {
            self.present = self.marked >= MARK_ON;
            if self.present {
                self.loudest = envelope;
            }
        }
        let live = listening && self.present;
        let out = self.framer.feed(if listening { level } else { 1.0 }, live);
        self.symbol = self.framer.take_sampled();
        out
    }

    /// Whether a far carrier is on the line.
    ///
    /// The level detector alone answers yes to hiss: its threshold is sixty
    /// decibels down, and a line with noise 20 dB under the far signal is
    /// far above that in a band 3 kHz wide. So a carrier is believed once
    /// the discriminator has sat at mark for [`MARK_ON`], and given up once
    /// it wanders from both tones or the level goes.
    fn carrier(&self) -> bool {
        self.present
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Answering: V.25's silence, tone and gap.
    Answering,
    /// Calling: waiting for the far carrier (asymmetric) or for the end of
    /// the answer tone (half duplex).
    Listening,
    /// Asymmetric: carrier up, waiting for the far end to sit at mark.
    Marking,
    Connected,
    Failed,
}

/// Where a half-duplex turn is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    Quiet,
    Preamble,
    Sending,
    Hang,
    Fade,
}

/// How far a V.23 call has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Negotiating,
    /// Up, at these rates in bit/s. They differ on an asymmetric call.
    Connected { receive: u32, transmit: u32 },
    Failed,
}

/// One end of a V.23 call.
#[derive(Debug)]
pub struct Modem {
    plan: Plan,
    role: Role,
    send: Channel,
    receive: Channel,
    state: State,
    turn: Turn,
    step: f64,
    elapsed: f64,
    total: f64,
    held: f64,
    turn_elapsed: f64,
    quiet: f64,
    /// Seconds since this end's own carrier went, for the clamp of 8.5.
    since_own: f64,
    answerer: v25::Answerer,
    listener: v25::Listener,
    tx: FskTx,
    rx: FskRx,
    received: Vec<u8>,
    framing: AsyncBits,
}

impl Modem {
    pub fn new(plan: Plan, role: Role, fs: f64) -> Self {
        let (send, receive) = plan.channels(role);
        Self {
            plan,
            role,
            send,
            receive,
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
            tx: FskTx::new(send, fs),
            rx: FskRx::new(receive, fs),
            received: Vec::new(),
            framing: AsyncBits::new(8),
        }
    }

    pub fn plan(&self) -> Plan {
        self.plan
    }

    /// The same answering end with V.25's sequence already behind it: what
    /// automode offers after its own answer tone. It raises its carrier at
    /// once (asymmetric), or is connected at once (half duplex).
    pub fn past_answer_tone(mut self) -> Self {
        if self.state == State::Answering {
            let next = if self.half_duplex() { State::Connected } else { State::Marking };
            self.enter(next);
        }
        self
    }

    /// Whether an answering end offered by automode has heard the caller: its
    /// carrier, at mark. A half-duplex caller says nothing until it has
    /// something to say, so there is nothing to hear.
    pub fn heard_caller(&self) -> bool {
        match self.state {
            State::Answering => false,
            State::Marking => self.rx.carrier(),
            _ => true,
        }
    }

    fn half_duplex(&self) -> bool {
        matches!(self.plan, Plan::HalfDuplex { .. })
    }

    /// Take one sample from the line and give back the one to put on it.
    pub fn step(&mut self, line: f64) -> f64 {
        self.listen(line);
        self.advance();
        self.speak()
    }

    fn listen(&mut self, line: f64) {
        if self.state == State::Listening && self.half_duplex() {
            self.listener.feed(line);
        }
        let connected = self.state == State::Connected;
        let listening = connected
            && (!self.half_duplex() || (self.turn == Turn::Quiet && self.since_own >= timing::CLAMP));
        if let Some(byte) = self.rx.feed(line, listening) {
            self.received.push(byte);
        }
    }

    fn advance(&mut self) {
        self.elapsed += self.step;
        self.total += self.step;
        let carrier = self.rx.carrier();
        // The far end idles at mark, which reads as +1.
        let idle = carrier && self.rx.level > 0.5;
        match self.state {
            State::Answering => {
                if self.answerer.done() {
                    if self.half_duplex() {
                        self.enter(State::Connected);
                    } else {
                        self.enter(State::Marking);
                    }
                }
            }
            State::Listening => {
                if self.half_duplex() {
                    if self.listener.done() {
                        self.enter(State::Connected);
                    }
                } else if self.hold(idle) >= timing::CARRIER_HELD {
                    // The answer tone is 2100 Hz, which is mode 2's space:
                    // a caller that receives the forward channel waits for
                    // it to give way to mark before it answers.
                    self.enter(State::Marking);
                }
            }
            State::Marking => {
                if self.hold(idle) >= timing::MARK_HELD {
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

    fn take_turns(&mut self) {
        self.turn_elapsed += self.step;
        if self.turn == Turn::Quiet {
            self.since_own += self.step;
        }
        let far = self.rx.carrier();
        match self.turn {
            Turn::Quiet => {
                // Counted only while there is something waiting, as Bell
                // 202 counts it, so that the answering end's longer wait
                // means something.
                let waiting = !self.tx.pending.is_empty();
                self.quiet = if far || !waiting { 0.0 } else { self.quiet + self.step };
                let wait = match self.role {
                    Role::Originate => timing::QUIET_CALLING,
                    Role::Answer => timing::QUIET_ANSWERING,
                };
                if waiting && self.quiet >= wait {
                    self.tx.restart();
                    self.set_turn(Turn::Preamble);
                }
            }
            Turn::Preamble => {
                if self.turn_elapsed >= timing::RTS_CTS {
                    self.set_turn(Turn::Sending);
                }
            }
            Turn::Sending => {
                if self.tx.drained() {
                    self.set_turn(Turn::Hang);
                }
            }
            Turn::Hang => {
                if !self.tx.drained() {
                    self.set_turn(Turn::Sending);
                } else if self.turn_elapsed >= timing::HANG {
                    self.set_turn(Turn::Fade);
                }
            }
            Turn::Fade => {
                if self.turn_elapsed >= timing::FADE {
                    self.quiet = 0.0;
                    self.since_own = 0.0;
                    self.set_turn(Turn::Quiet);
                }
            }
        }
    }

    fn speak(&mut self) -> f64 {
        match self.state {
            State::Answering => self.answerer.next_sample(),
            State::Listening => 0.0,
            State::Marking if self.half_duplex() => 0.0,
            State::Marking => self.tx.mark(),
            State::Connected if !self.half_duplex() => self.tx.data(),
            State::Connected => match self.turn {
                Turn::Quiet => 0.0,
                Turn::Preamble => self.tx.mark(),
                Turn::Sending | Turn::Hang => self.tx.data(),
                Turn::Fade => {
                    let left = 1.0 - self.turn_elapsed / timing::FADE;
                    self.tx.mark() * left.max(0.0)
                }
            },
            State::Failed => 0.0,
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

    /// The rates each way in bit/s: one bit to the baud.
    pub fn rates(&self) -> (u32, u32) {
        (self.receive.baud as u32, self.send.baud as u32)
    }

    pub fn status(&self) -> Status {
        match self.state {
            State::Connected => {
                let (receive, transmit) = self.rates();
                Status::Connected { receive, transmit }
            }
            State::Failed => Status::Failed,
            _ => Status::Negotiating,
        }
    }

    pub fn phase(&self) -> &'static str {
        match self.state {
            State::Answering => self.answerer.phase(),
            State::Listening if self.half_duplex() && self.listener.heard() => "tone ending",
            State::Listening => "listening",
            State::Marking => "mark",
            State::Connected if !self.half_duplex() => "connected",
            State::Connected => match self.turn {
                Turn::Quiet if self.rx.carrier() => "receiving",
                Turn::Quiet => "idle",
                Turn::Preamble => "carrier up",
                Turn::Sending => "sending",
                Turn::Hang => "hang",
                Turn::Fade => "turn-off",
            },
            State::Failed => "failed",
        }
    }

    /// Whether this end has its carrier on the line.
    pub fn transmitting(&self) -> bool {
        match self.state {
            State::Connected if self.half_duplex() => self.turn != Turn::Quiet,
            State::Connected => true,
            State::Marking => !self.half_duplex(),
            _ => false,
        }
    }

    /// Up for the whole of a connected half-duplex call, whose idle line has
    /// no carrier on it; the far carrier itself on an asymmetric one.
    pub fn carrier(&self) -> bool {
        if self.half_duplex() && self.state == State::Connected {
            return true;
        }
        self.rx.carrier()
    }

    pub fn far_carrier(&self) -> bool {
        self.rx.carrier()
    }

    pub fn take_bytes(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.received)
    }

    /// The characters, back in start-stop bits (see `bell103::Modem::take_bits`).
    pub fn take_bits(&mut self) -> Vec<bool> {
        let bytes = std::mem::take(&mut self.received);
        bytes.iter().flat_map(|&b| self.framing.encode(b)).collect()
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        self.tx.pending.extend(bits.iter().copied());
    }

    pub fn send(&mut self, bytes: &[u8]) {
        let bits: Vec<bool> = bytes.iter().flat_map(|&b| self.framing.encode(b)).collect();
        self.send_bits(&bits);
    }

    pub fn pending_bits(&self) -> usize {
        self.tx.pending.len()
    }

    pub fn framing_errors(&self) -> u64 {
        self.rx.framer.framing_errors
    }

    /// Discriminator output: `+1` mark, `-1` space.
    pub fn level(&self) -> f64 {
        self.rx.level
    }

    pub fn take_symbol(&mut self) -> Option<f64> {
        self.rx.symbol.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 16_000.0;

    #[test]
    fn the_tones_are_the_ones_clause_2_and_clause_4_give() {
        // Mark is the lower tone in every channel, as in V.21.
        assert_eq!(MODE_1, (1700.0, 1300.0));
        assert_eq!(MODE_2, (2100.0, 1300.0));
        assert_eq!(BACKWARD, (450.0, 390.0));
        // The mean frequency F0 of clause 2.
        assert_eq!((MODE_1.0 + MODE_1.1) / 2.0, 1500.0);
        assert_eq!((MODE_2.0 + MODE_2.1) / 2.0, 1700.0);
    }

    #[test]
    fn the_videotex_caller_receives_forward_and_sends_backward() {
        let (send, receive) = Plan::VIDEOTEX.channels(Role::Originate);
        assert_eq!((send.tones, send.baud), (BACKWARD, 75.0));
        assert_eq!((receive.tones, receive.baud), (MODE_2, 1200.0));
        let (send, receive) = Plan::VIDEOTEX.channels(Role::Answer);
        assert_eq!((send.tones, send.baud), (MODE_2, 1200.0));
        assert_eq!((receive.tones, receive.baud), (BACKWARD, 75.0));
    }

    #[test]
    fn the_other_asymmetry_turns_it_round() {
        let plan = Plan::Asymmetric { speed: Speed::Mode1, caller_receives_forward: false };
        let (send, receive) = plan.channels(Role::Originate);
        assert_eq!((send.tones, send.baud), (MODE_1, 600.0));
        assert_eq!(receive.baud, 75.0);
    }

    /// One channel's transmitter straight into its receiver.
    fn round_trip(channel: Channel, data: &[u8], noise: f64) -> Vec<u8> {
        let mut tx = FskTx::new(channel, FS);
        let mut rx = FskRx::new(channel, FS);
        let framing = AsyncBits::new(8);
        // Idle mark first, as a call has before its first character, for
        // the carrier detector to come up on.
        tx.pending.extend([true; 20]);
        for &b in data {
            tx.pending.extend(framing.encode(b));
        }
        let mut out = Vec::new();
        let mut seed = 1u32;
        let bits = data.len() as f64 * 10.0 + 40.0;
        for _ in 0..((bits / channel.baud + 0.2) * FS) as usize {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (f64::from(seed >> 8) / f64::from(1u32 << 24) - 0.5) * noise;
            if let Some(b) = rx.feed(0.1 * tx.data() + n, true) {
                out.push(b);
            }
        }
        out
    }

    #[test]
    fn every_channel_carries_every_byte() {
        let data: Vec<u8> = (0..=255).collect();
        for (name, channel) in [
            ("mode 1", Channel { tones: MODE_1, baud: 600.0, forward: true }),
            ("mode 2", Channel { tones: MODE_2, baud: 1200.0, forward: true }),
        ] {
            assert_eq!(round_trip(channel, &data, 0.02), data, "{name}");
        }
        let backward = Channel { tones: BACKWARD, baud: BACKWARD_BAUD, forward: false };
        let short: Vec<u8> = (0..40).map(|i| (i * 37 + 5) as u8).collect();
        assert_eq!(round_trip(backward, &short, 0.02), short, "backward");
    }

    #[test]
    fn the_forward_receiver_does_not_hear_the_backward_channel() {
        // Two wires: this end's own 75 bit/s comes back louder than the far
        // end's 1200.
        let forward = Channel { tones: MODE_2, baud: 1200.0, forward: true };
        let backward = Channel { tones: BACKWARD, baud: BACKWARD_BAUD, forward: false };
        let mut own = FskTx::new(backward, FS);
        let mut rx = FskRx::new(forward, FS);
        own.pending.extend([false, true].repeat(100));
        for _ in 0..FS as usize {
            rx.feed(0.3 * own.data(), true);
        }
        assert!(!rx.carrier(), "heard its own backward channel as a forward carrier");
    }
}
