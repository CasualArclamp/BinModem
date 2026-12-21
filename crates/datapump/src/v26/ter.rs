//! V.26 ter: 2400 or 1200 bit/s duplex on two wires, by echo cancellation.
//!
//! Both directions use the whole band at once, so each end subtracts its own
//! echo from what it hears, with the canceller V.32 and V.34 use
//! (`dsp::EchoCanceller`). The canceller is trained while the far end is
//! silent, and the operating sequence of 6.3 exists to give each end such a
//! stretch. It has three parts:
//!
//! - A, V.25's answering sequence (6.3.1.1).
//! - B, the rate selection, half duplex at 1200 bit/s (6.3.1.2). The
//!   answering end sends the synchronizing signals of 2.7 and 256 bits of a
//!   rate pattern that says which rates it has (6.1.3, Table 7). The calling
//!   end hears four good octets of it, waits 250 ms, and answers with the
//!   rate it selects. The answering end waits 250 ms, sends 2100 Hz for
//!   500 ms to disable echo suppressors (G.164), and is silent 75 ms.
//! - C, the echo cancellation, at the selected rate (6.3.1.3). The answering
//!   end trains its canceller on its own echo, then sends scrambled zeros.
//!   The calling end, hearing those, trains its own; the answering end goes
//!   quiet while it does. Then both send scrambled zeros, then ones, and
//!   each end is connected once it has heard the other's.
//!
//! The scramblers are V.32's: 1 + x^-18 + x^-23 from the calling end and
//! 1 + x^-5 + x^-23 from the answering end (clause 5, 6.1.1).
//!
//! What is not done: the half-duplex mode of clause 7, the test loops of
//! clause 8, and the 4800 bit/s rate pattern octets Table 7 reserves. The
//! canceller adapts only while the far end is silent, as V.32's does, and is
//! held still in data; 6.3 asks for it to go on adapting.

use dsp::EchoCanceller;

use super::{Coding, Fill, Receiver, Transmitter};
use crate::bell103::Role;
use crate::v21::{self, Tone};
use crate::v25;
use crate::v32::Mode as ScramblerMode;

mod timing {
    /// 6.3.1.2.1 b) and 6.3.1.2.2 c): "silent during 250 +/- 5 ms".
    pub const PAUSE: f64 = 0.250;
    /// 6.3.1.2.2 d): the G.164 tone, "2100 +/- 15 Hz tone for 500 +/- 50
    /// ms", then "silent for 75 +/- 20 ms".
    pub const TONE: f64 = 0.500;
    pub const AFTER_TONE: f64 = 0.075;
    /// 6.3.1.2.2 b): the answering end starts sequence B again if no rate
    /// pattern arrives "within 2 seconds following the end of the rate
    /// pattern transmitted by the answering modem".
    pub const RATE_WAIT: f64 = 2.0;
    /// 6.3.1.3 note 3: the echo cancellation sequence "has to be at least
    /// 650 ms when operating with network echo cancellers". It is sent for
    /// a fixed time, a little longer than that, rather than "until a
    /// sufficient degree of echo cancellation is available".
    pub const ECHO: f64 = 0.700;
    /// The canceller starts adapting once its window is full of this end's
    /// own signal. Normalised least mean squares divides each step by the
    /// energy under the taps, and in the first samples of a sequence that
    /// is next to nothing: a moment of noise, or of the far end, then makes
    /// a step so large that 700 ms is not long enough to undo it.
    pub const ADAPT_AFTER: f64 = 0.020;
    /// And the calling end's waits out the answering end, which goes on
    /// sending its zeros for 50 ms after the calling end starts (6.3.1.3.2
    /// c), and a little longer while it decides.
    pub const CALLER_ADAPT_AFTER: f64 = 0.150;
    /// The answering end goes quiet only once it has heard the calling
    /// end's echo cancellation sequence for 50 ms (6.3.1.3.2 c), a round
    /// trip after that sequence starts. On a SIP line, behind two jitter
    /// buffers, the round trip is 700 ms or more: as long as the whole
    /// sequence. So the calling end trains its canceller only once the
    /// answering end's zeros have stopped, and waits this long at most.
    pub const FAR_QUIET_WAIT: f64 = 3.0;
    /// 6.3.1.3.1 b) and 6.3.1.3.2 b): "silent during 25 +/- 3 ms".
    pub const GAP: f64 = 0.025;
    /// 6.3.1.3.2 c): the calling end's signal "during a period of 50 +/- 5
    /// ms" before the answering end goes quiet.
    pub const HEARD_CALLER: f64 = 0.050;
    /// Nothing recognisable for this long and the attempt is abandoned.
    pub const PATIENCE: f64 = 60.0;
}

/// 2.7.1: segment 1, "continuous 180 degree phase reversals for 32 symbol
/// intervals".
const SEGMENT_1: usize = 32;
/// 2.7.2: segment 2, scrambled binary ones, 64 bits: 32 symbols at 2400
/// bit/s and 64 at 1200.
const SEGMENT_2_BITS: usize = 64;
/// 6.1.3: "a particular repeated octet transmitted 32 times".
const PATTERN_OCTETS: usize = 32;
/// 6.3.1.2.1 a): "at least 4 consecutive error free octets".
const PATTERN_HEARD: usize = 4;
/// 6.3.1.3: "64 consecutive received scrambled binary 0s", and 1s.
const RUN: usize = 64;
/// 6.3.1.3.1 c): scrambled ones "during a fixed period of 128 bits".
const CALLER_ONES: usize = 128;

/// The 2.4 echo canceller's reach: 8 ms, as V.32's near taps (`v32::startup`).
const ECHO_SPAN_MS: f64 = 8.0;
/// Its step, as V.32's.
const ECHO_STEP: f64 = 0.25;

/// What a rate pattern octet says (Table 7/V.26 ter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rates {
    /// 01: 1200 bit/s.
    Only1200,
    /// 03: 2400 bit/s.
    Only2400,
    /// 07: either.
    Both,
}

impl Rates {
    /// The octet, least significant bit first on the line (6.1.3).
    pub fn octet(self) -> u8 {
        match self {
            Self::Only1200 => 0x01,
            Self::Only2400 => 0x03,
            Self::Both => 0x07,
        }
    }

    /// Which rates an octet says, in any of its rotations ("Each of the
    /// binary octets ... may be replaced by one of its rotations"). The
    /// three this modem knows are one, two and three ONEs together.
    pub fn of(octet: u8) -> Option<Self> {
        (0..8).find_map(|r| match octet.rotate_left(r) {
            0x01 => Some(Self::Only1200),
            0x03 => Some(Self::Only2400),
            0x07 => Some(Self::Both),
            _ => None,
        })
    }

    fn has_2400(self) -> bool {
        self != Self::Only1200
    }

    fn has_1200(self) -> bool {
        self != Self::Only2400
    }

    /// The bits of the pattern: the octet 32 times, low bit first.
    fn bits(self) -> Vec<bool> {
        let octet = self.octet();
        (0..PATTERN_OCTETS).flat_map(|_| (0..8).map(move |i| octet >> i & 1 == 1)).collect()
    }
}

/// Finds a rate pattern in a descrambled bit stream: the same octet four
/// times running, and an octet Table 7 has.
#[derive(Debug, Default)]
struct PatternEar {
    /// The last 32 bits, the newest in bit 0.
    window: u32,
    count: usize,
}

impl PatternEar {
    fn feed(&mut self, bit: bool) -> Option<Rates> {
        self.window = (self.window << 1) | u32::from(bit);
        self.count += 1;
        if self.count < 8 * PATTERN_HEARD {
            return None;
        }
        let octets = self.window.to_le_bytes();
        if octets.iter().any(|&o| o != octets[0]) {
            return None;
        }
        Rates::of(octets[0])
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    // The answering end.
    /// Sequence A.
    AnswerTone,
    /// B a): synchronizing signals and the rate pattern.
    SendRates,
    /// B b): listening for the calling end's pattern.
    AwaitRate,
    /// B c), d): the pause, the G.164 tone and the silence after it.
    PauseBeforeTone,
    Tone,
    AfterTone,
    /// C a): training the canceller on this end's own echo.
    TrainEcho,
    /// C b): the gap, then synchronizing signals and scrambled zeros.
    Gap,
    SendZeros,
    /// C c), d): quiet while the calling end trains.
    Quiet,
    /// C d), e): synchronizing signals and zeros, duplex now.
    DuplexZeros,
    /// C e), f): scrambled ones, until the calling end's are heard.
    SendOnes,

    // The calling end.
    /// Sequence A.
    HearTone,
    /// B a): listening for the answering end's pattern.
    HearRates,
    /// B b), c): the pause, then the synchronizing signals and the pattern
    /// of the rate selected.
    PauseBeforeRate,
    SendRate,
    /// C a): quiet until the answering end's scrambled zeros.
    AwaitZeros,
    /// C a): the echo cancellation sequence goes out, but the canceller
    /// waits for the answering end's zeros to stop.
    CallerAwaitQuiet,
    /// C a): training the canceller.
    CallerTrainEcho,
    /// C b): the gap, then synchronizing signals and zeros.
    CallerGap,
    CallerZeros,
    /// C c): 128 bits of scrambled ones.
    CallerOnes,

    Connected,
    Failed,
}

/// One end of a V.26 ter call.
#[derive(Debug)]
pub struct Modem {
    role: Role,
    /// The fastest this end will go.
    ceiling: u32,
    state: State,
    step: f64,
    elapsed: f64,
    total: f64,
    held: f64,
    answerer: v25::Answerer,
    listener: v25::Listener,
    tone: Tone,
    tx: Transmitter,
    rx: Receiver,
    echo: EchoCanceller,
    /// Whether the canceller has had its training.
    cancelling: bool,
    last_out: f64,
    selected: Option<Coding>,
    ear: PatternEar,
    zeros: usize,
    ones: usize,
    /// The receiver's count of impossible phase changes, last time it was
    /// looked at: one breaks a run of zeros or ones.
    invalid: u64,
    /// Whether the run being waited for has been heard, for a state that
    /// also waits for its own signal to go out.
    heard_run: bool,
    bits: Vec<bool>,
    /// The round trip, as the echo cancellation sequence measured it.
    round_trip: Option<f64>,
}

impl Modem {
    /// One end, going no faster than `ceiling` bit/s: 2400, or 1200.
    pub fn new(role: Role, ceiling: u32, fs: f64) -> Self {
        // 6.1.1: the calling end scrambles with GPC and descrambles with
        // GPA; the answering end the other way round.
        let (mine, theirs) = match role {
            Role::Originate => (ScramblerMode::Call, ScramblerMode::Answer),
            Role::Answer => (ScramblerMode::Answer, ScramblerMode::Call),
        };
        let mut tx = Transmitter::new(Coding::Ter1200, fs);
        tx.set_scrambler(Some(mine));
        let mut rx = Receiver::new(Coding::Ter1200, fs);
        rx.set_descrambler(Some(theirs));
        // Held still until the echo cancellation sequence: through sequence
        // B the far end talks, and the canceller learns nothing from that
        // but wrong taps.
        let mut echo = EchoCanceller::new((ECHO_SPAN_MS * fs / 1000.0) as usize, ECHO_STEP);
        echo.set_adapting(false);
        Self {
            role,
            ceiling: if ceiling != 0 && ceiling < 2400 { 1200 } else { 2400 },
            state: match role {
                Role::Originate => State::HearTone,
                Role::Answer => State::AnswerTone,
            },
            step: 1.0 / fs,
            elapsed: 0.0,
            total: 0.0,
            held: 0.0,
            answerer: v25::Answerer::new(fs),
            listener: v25::Listener::new(fs),
            tone: Tone::new(v21::ANSWER_TONE, fs),
            tx,
            rx,
            echo,
            cancelling: false,
            last_out: 0.0,
            selected: None,
            ear: PatternEar::default(),
            zeros: 0,
            ones: 0,
            invalid: 0,
            heard_run: false,
            bits: Vec::new(),
            round_trip: None,
        }
    }

    /// The same answering end with sequence A already behind it: what
    /// automode offers after its own answer tone. Sequence B starts at once.
    pub fn past_answer_tone(mut self) -> Self {
        if self.state == State::AnswerTone {
            self.begin_rates();
        }
        self
    }

    /// Whether an answering end offered by automode has heard the caller's
    /// rate pattern.
    pub fn heard_caller(&self) -> bool {
        !matches!(self.state, State::AnswerTone | State::SendRates | State::AwaitRate)
    }

    /// What this end offers or asks for in sequence B.
    fn my_rates(&self) -> Rates {
        if self.ceiling >= 2400 { Rates::Both } else { Rates::Only1200 }
    }

    pub fn step(&mut self, line: f64) -> f64 {
        let residual = self.echo.process(self.last_out, line);
        self.listen(line, residual);
        self.advance();
        let out = self.speak();
        self.last_out = out;
        out
    }

    fn listen(&mut self, line: f64, residual: f64) {
        if self.state == State::HearTone {
            self.listener.feed(line);
        }
        // Until the canceller is trained, what comes back while this end
        // sends is its own signal, and the receiver is not to judge it.
        let own = self.tx.is_sounding() || matches!(self.state, State::Tone | State::AnswerTone);
        // While it trains, the canceller is what is being listened to.
        // So is the line while the calling end waits for the answering end
        // to go quiet: the end of the answering end's burst is what it
        // waits for.
        let training = matches!(self.state, State::TrainEcho | State::CallerAwaitQuiet | State::CallerTrainEcho);
        self.rx.mute(own && !self.cancelling && !training);
        self.rx.feed(residual);
        let invalid = self.rx.invalid_changes();
        if invalid != self.invalid || !self.rx.carrier() {
            // A tone 300 Hz off the carrier -- the G.164 tone of 6.3.1.2.2
            // d) -- decodes at 1200 bit/s as a run of zeros, every change
            // of it one the coding never makes.
            self.invalid = invalid;
            self.zeros = 0;
            self.ones = 0;
        }
        for bit in self.rx.take_bits() {
            self.zeros = if bit { 0 } else { self.zeros + 1 };
            self.ones = if bit { self.ones + 1 } else { 0 };
            match self.state {
                State::AwaitRate | State::HearRates => {
                    if let Some(rates) = self.ear.feed(bit) {
                        self.heard_rates(rates);
                    }
                }
                State::Connected => self.bits.push(bit),
                _ => {}
            }
        }
    }

    /// A rate pattern, heard in sequence B.
    fn heard_rates(&mut self, far: Rates) {
        let mine = self.my_rates();
        match self.state {
            State::HearRates => {
                // 6.3.1.2.1 a): "the maximum rate compatible with the
                // answering modem or the maximum rate it can transmit".
                let coding = if far.has_2400() && mine.has_2400() { Coding::A } else { Coding::Ter1200 };
                self.selected = Some(coding);
                self.enter(State::PauseBeforeRate);
            }
            State::AwaitRate => {
                // 6.3.1.2.2 b): a rate not available disconnects.
                let coding = match far {
                    Rates::Only2400 if mine.has_2400() => Coding::A,
                    Rates::Only1200 | Rates::Both if mine.has_1200() => Coding::Ter1200,
                    _ => {
                        self.state = State::Failed;
                        return;
                    }
                };
                self.selected = Some(coding);
                self.enter(State::PauseBeforeTone);
            }
            _ => {}
        }
    }

    /// Queue the synchronizing signals of 2.7 at the coding in use --
    /// segment 1's reversals, then segment 2's scrambled ones -- and `then`
    /// behind them, and `fill` once all of it has gone.
    fn send_sync(&mut self, then: &[bool], fill: Fill) {
        self.tx.clear();
        self.tx.set_gain(1.0);
        self.tx.push_reversals(SEGMENT_1);
        self.tx.push_bits(&[true; SEGMENT_2_BITS]);
        self.tx.push_bits(then);
        self.tx.set_fill(fill);
    }

    fn select_coding(&mut self) {
        let coding = self.selected.unwrap_or(Coding::Ter1200);
        self.tx.set_coding(coding);
        self.rx.set_coding(coding);
    }

    fn advance(&mut self) {
        self.elapsed += self.step;
        self.total += self.step;
        let far = self.rx.carrier();
        match self.state {
            State::AnswerTone => {
                if self.answerer.done() {
                    self.begin_rates();
                }
            }
            State::SendRates => {
                if self.tx.drained() && !self.tx.is_sounding() {
                    self.ear.reset();
                    self.enter(State::AwaitRate);
                }
            }
            State::AwaitRate => {
                if self.elapsed >= timing::RATE_WAIT {
                    // 6.3.1.2.2 b): back to the beginning of sequence B.
                    self.begin_rates();
                }
            }
            State::PauseBeforeTone => {
                if self.elapsed >= timing::PAUSE {
                    self.enter(State::Tone);
                }
            }
            State::Tone => {
                if self.elapsed >= timing::TONE {
                    self.enter(State::AfterTone);
                }
            }
            State::AfterTone => {
                if self.elapsed >= timing::AFTER_TONE {
                    self.select_coding();
                    self.begin_training();
                    self.enter(State::TrainEcho);
                }
            }
            State::TrainEcho => {
                self.echo.set_adapting(self.elapsed >= timing::ADAPT_AFTER);
                if self.elapsed >= timing::ECHO {
                    self.end_training();
                    self.enter(State::Gap);
                }
            }
            State::Gap => {
                if !self.tx.is_sounding() && self.elapsed >= timing::GAP {
                    self.send_sync(&[], Fill::Bits(false));
                    self.enter(State::SendZeros);
                }
            }
            State::SendZeros => {
                // 6.3.1.3.2 c): the calling end's echo cancellation sequence.
                if self.hold(far) >= timing::HEARD_CALLER {
                    // The zeros went out a round trip, the calling end's
                    // detection of them and this end's of its reply ago.
                    self.round_trip = Some((self.elapsed - timing::HEARD_CALLER).max(0.0));
                    self.tx.clear();
                    self.tx.set_fill(Fill::Silence);
                    self.zeros = 0;
                    self.enter(State::Quiet);
                }
            }
            State::Quiet => {
                if self.zeros >= RUN {
                    // Four runs' worth, so that the calling end hears one
                    // whole run even if it is slow to find the burst.
                    self.send_sync(&[false; 4 * RUN], Fill::Bits(false));
                    self.zeros = 0;
                    self.heard_run = false;
                    self.enter(State::DuplexZeros);
                }
            }
            State::DuplexZeros => {
                // Its own synchronizing signals and zeros out first, so that
                // the calling end hears 64 zeros of them, then a further 64
                // of the calling end's (6.3.1.3.2 e).
                self.heard_run |= self.zeros >= RUN;
                if self.tx.drained() && self.heard_run {
                    self.tx.set_fill(Fill::Bits(true));
                    self.ones = 0;
                    self.enter(State::SendOnes);
                }
            }
            State::SendOnes => {
                if self.ones >= RUN {
                    self.enter(State::Connected);
                }
            }

            State::HearTone => {
                if self.listener.done() {
                    self.ear.reset();
                    self.enter(State::HearRates);
                }
            }
            State::HearRates => {}
            State::PauseBeforeRate => {
                if self.elapsed >= timing::PAUSE {
                    let rates = if self.selected == Some(Coding::A) { Rates::Only2400 } else { Rates::Only1200 };
                    self.send_sync(&rates.bits(), Fill::Silence);
                    self.enter(State::SendRate);
                }
            }
            State::SendRate => {
                if self.tx.drained() && !self.tx.is_sounding() {
                    self.select_coding();
                    self.zeros = 0;
                    self.enter(State::AwaitZeros);
                }
            }
            State::AwaitZeros => {
                if self.zeros >= RUN {
                    self.tx.clear();
                    self.tx.set_gain(1.0);
                    self.tx.set_fill(Fill::Bits(true));
                    self.echo.set_adapting(false);
                    self.enter(State::CallerAwaitQuiet);
                }
            }
            State::CallerAwaitQuiet => {
                // On a line with an echo, the receiver loses the burst as
                // soon as this end's own echo comes back on top of it, and
                // this takes no time at all.
                if !far || self.elapsed >= timing::FAR_QUIET_WAIT {
                    // The answering end went quiet a round trip and 50 ms
                    // (6.3.1.3.2 c) after this end's sequence began. On a
                    // line with an echo this is no measure at all, and it
                    // reads near nothing.
                    self.round_trip = Some(self.elapsed);
                    self.begin_training();
                    self.enter(State::CallerTrainEcho);
                }
            }
            State::CallerTrainEcho => {
                self.echo.set_adapting(self.elapsed >= timing::CALLER_ADAPT_AFTER);
                if self.elapsed >= timing::ECHO {
                    self.end_training();
                    self.enter(State::CallerGap);
                }
            }
            State::CallerGap => {
                if !self.tx.is_sounding() && self.elapsed >= timing::GAP {
                    self.send_sync(&[], Fill::Bits(false));
                    self.zeros = 0;
                    self.enter(State::CallerZeros);
                }
            }
            State::CallerZeros => {
                if self.zeros >= RUN {
                    self.tx.clear();
                    self.tx.push_bits(&[true; CALLER_ONES]);
                    self.tx.set_fill(Fill::Bits(true));
                    self.enter(State::CallerOnes);
                }
            }
            State::CallerOnes => {
                if self.tx.drained() {
                    self.enter(State::Connected);
                }
            }
            State::Connected | State::Failed => {}
        }
        if !matches!(self.state, State::Connected | State::Failed) && self.total >= timing::PATIENCE {
            self.state = State::Failed;
        }
    }

    /// Sequence B from its beginning: the answering end's synchronizing
    /// signals and its rate pattern, at 1200 bit/s.
    fn begin_rates(&mut self) {
        self.tx.set_coding(Coding::Ter1200);
        self.rx.set_coding(Coding::Ter1200);
        let rates = self.my_rates();
        self.send_sync(&rates.bits(), Fill::Silence);
        self.enter(State::SendRates);
    }

    /// The echo cancellation sequence: scrambled ones, which never hold
    /// more than 22 zeros together (6.3.1.3 note 2 allows 32), with the
    /// canceller adapting and the receiver taking what is left as the quiet
    /// line.
    fn begin_training(&mut self) {
        self.tx.clear();
        self.tx.set_gain(1.0);
        self.tx.set_fill(Fill::Bits(true));
        self.echo.reset();
        self.echo.set_adapting(false);
        self.cancelling = false;
        self.rx.learn(true);
    }

    fn end_training(&mut self) {
        self.tx.set_fill(Fill::Silence);
        self.echo.set_adapting(false);
        self.cancelling = true;
        self.rx.learn(false);
    }

    fn speak(&mut self) -> f64 {
        match self.state {
            State::AnswerTone => self.answerer.next_sample(),
            State::Tone => self.tone.next_sample(),
            State::HearTone | State::Failed => 0.0,
            _ => self.tx.next_sample(),
        }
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
        self.selected.map_or(self.ceiling, Coding::bits_per_second)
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
            State::AnswerTone => self.answerer.phase(),
            State::SendRates => "rate pattern",
            State::AwaitRate => "awaiting rate",
            State::PauseBeforeTone | State::PauseBeforeRate => "pause",
            State::Tone => "echo suppressor tone",
            State::AfterTone => "after tone",
            State::TrainEcho | State::CallerAwaitQuiet | State::CallerTrainEcho => "echo training",
            State::Gap | State::CallerGap => "gap",
            State::SendZeros | State::DuplexZeros | State::CallerZeros => "scrambled zeros",
            State::Quiet => "quiet",
            State::SendOnes | State::CallerOnes => "scrambled ones",
            State::HearTone if self.listener.heard() => "tone ending",
            State::HearTone => "listening",
            State::HearRates => "hearing rates",
            State::SendRate => "rate selected",
            State::AwaitZeros => "awaiting zeros",
            State::Connected => "connected",
            State::Failed => "failed",
        }
    }

    /// How long the line takes there and back, in seconds, and a little
    /// over: each end measures it from a wait in the echo cancellation
    /// sequence that also holds the far end's reaction time. V.42's T400
    /// grows by it: on a SIP line it is 700 ms or more, nearly T400 itself.
    pub fn round_trip(&self) -> Option<f64> {
        self.round_trip
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn carrier(&self) -> bool {
        self.rx.carrier()
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.bits)
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        self.tx.push_bits(bits);
    }

    pub fn pending_bits(&self) -> usize {
        self.tx.pending_bits()
    }

    pub fn constellation_point(&self) -> (f64, f64) {
        self.rx.constellation_point()
    }

    pub fn residual_error(&self) -> f64 {
        self.rx.residual_error()
    }

    /// Set when the canceller works: see [`dsp::EchoUse`].
    pub fn set_echo_use(&mut self, usage: dsp::EchoUse) {
        self.echo.set_use(usage);
    }

    /// Whether the canceller passes the line on as it arrives.
    pub fn echo_resting(&self) -> bool {
        self.echo.is_resting()
    }

    /// How far down the canceller holds this end's own echo, in decibels.
    pub fn echo_return_loss(&self) -> f64 {
        self.echo.echo_return_loss()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rate_octets_are_table_7s() {
        assert_eq!(Rates::of(0x01), Some(Rates::Only1200));
        assert_eq!(Rates::of(0x03), Some(Rates::Only2400));
        assert_eq!(Rates::of(0x07), Some(Rates::Both));
        // "Each of the binary octets ... may be replaced by one of its
        // rotations."
        assert_eq!(Rates::of(0x80), Some(Rates::Only1200));
        assert_eq!(Rates::of(0x81), Some(Rates::Only2400));
        assert_eq!(Rates::of(0xE0), Some(Rates::Both));
        // 05 and 09 are 4800 bit/s octets, and all ones is the idle line.
        assert_eq!(Rates::of(0x05), None);
        assert_eq!(Rates::of(0x09), None);
        assert_eq!(Rates::of(0xFF), None);
        assert_eq!(Rates::of(0x00), None);
    }

    #[test]
    fn a_pattern_is_heard_from_anywhere_in_it() {
        for rates in [Rates::Only1200, Rates::Only2400, Rates::Both] {
            for skip in 0..8 {
                let mut ear = PatternEar::default();
                let mut heard = None;
                for &bit in rates.bits().iter().skip(skip) {
                    heard = heard.or(ear.feed(bit));
                }
                assert_eq!(heard, Some(rates), "{rates:?} from bit {skip}");
            }
        }
    }

    #[test]
    fn ones_and_zeros_are_not_a_pattern() {
        let mut ear = PatternEar::default();
        for bit in [true; 200].into_iter().chain([false; 200]) {
            assert_eq!(ear.feed(bit), None);
        }
    }

    #[test]
    fn segment_2_is_the_length_2_7_2_gives() {
        // 32 symbols at 2400 bit/s and 64 at 1200.
        assert_eq!(SEGMENT_2_BITS / Coding::A.bits(), 32);
        assert_eq!(SEGMENT_2_BITS / Coding::Ter1200.bits(), 64);
        assert_eq!(super::super::BAUD, 1200.0);
    }
}
