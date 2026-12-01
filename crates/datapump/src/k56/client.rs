//! The K56flex client: what dials a K56flex server over a sound card or a
//! SIP call. Experimental, and off unless asked for.
//!
//! ```text
//! server  [V.34 phase 2]  silence R1 TRN1A TRN1B TRN1C Js  silence ....... R2 TRN2A MARK TRN2B ... MP MP' E B1 data
//! client  [V.34 phase 2]  (quiet .........................) S S' PP TRN J24 ... J24 J' TRN MP ... MP' E B1 data
//! ```
//!
//! libv90modem's `docs/history/k56-facts.md` describes the server; the
//! client is its mirror, as SM56 and D-Modem's client run it. V.8 bis has
//! selected K56flex, and V.8 V.34. In phase 2 this end is V.34's call modem,
//! and its INFO1c says it takes K56flex (frequency offset field 1). A
//! server's INFO1a that says K56flex back (low bits `01`) ends V.34 here:
//! there is no V.34 phase 3.
//!
//! The downstream receiver is V.90's ([`crate::v90::pcm`]). It looks for
//! R1's `+ + - -` and its turn to R-bar, as it looks for Sd, and trains on
//! TRN1A, which is known from its first symbol. From there every symbol has
//! a place, counted from TRN1A's first. This end runs a copy of the server's
//! own training ([`super::train::Training`]) to know what each symbol was
//! sent as, up to TRN2B: what the receiver learns from. Two lengths are not
//! known before they arrive: silence 2, which ends where R2 begins, and
//! TRN2B, which ends where the server's MP begins. MP, MP' and E carry two
//! scrambled bits a symbol in their magnitude; the server's MP says the
//! rates, and the grid of 24 says where data mode starts.
//!
//! Upstream, after Js: V.34's S, S-bar, PP and TRN as a call modem sends
//! them, then J24 (J and an octet that says no pad and no robbed bits) until
//! TRN2A arrives, then J', TRN at 16 points, MP until the server's MP is in,
//! MP' until the server's MP' is in, E, and V.34 data as the server's MP
//! asks.
//!
//! In data mode the client watches the noise and renegotiates down or up,
//! or retrains, as SM56 does; it also answers the server's R2 and tone A.
//! A renegotiation is S, S-bar, TRN and MP up, and R2 and a short phase 4
//! at one bit a symbol down. A retrain goes back to V.34's phase 2.
//!
//! What it does not do yet: measure a digital pad or robbed bits (the J24
//! says none). A line with a pad or robbed bits gets data errors.

use std::collections::VecDeque;

use dsp::Complex;

use super::Code;
use super::encoder::{self, B1_FRAMES, Decoder, FRAME, Gpa, Line as Route};
use super::tables::LEVELS;
use super::train::{self, Segment, Training};
use crate::v32::Mode;
use crate::v34::constellation::Point;
use crate::v34::data::{Encoder as UpstreamEncoder, Params};
use crate::v34::frame::Framing;
use crate::v34::info::{Info1a, SymbolRate};
use crate::v34::mp::{Finder, Found, Mp, Trellis};
use crate::v34::phase2::{self, K56_OFFSET};
use crate::v34::qam::{Band, Transmitter};
use crate::v34::receiver;
use crate::v34::signals::{self, Sender, Size};
use crate::v34::startup as v34;
use crate::v34::phase2::Role;
use crate::v34::training::RetrainWatch;
use crate::v34::trellis::Code as TrellisCode;
use crate::v90::pcm::{self, Heard, Slicer};
use crate::v90::ucode::Law;

/// The start-up's time limit, from the end of phase 2. The server's is 30 s.
const STARTUP: f64 = 30.0;

/// Symbols of the server's training the receiver is told about ahead of
/// the one being read.
const AHEAD: u64 = 256;

/// Where each segment starts, in symbols from TRN1A's first.
const TRN1B_FROM: u64 = train::TRN1A as u64;
const JS_FROM: u64 = TRN1B_FROM + (train::TRN1B + train::TRN1C) as u64;
const SILENCE_2_FROM: u64 = JS_FROM + train::JS as u64;
/// Symbols from TRN1A's first back to silence 1's first.
const BEFORE_TRN1A: usize = train::SILENCE_1 + train::R;

/// R2 is looked for from a little before silence 2's least.
const R2_EARLIEST: u64 = SILENCE_2_FROM + train::SILENCE_2 as u64 - 64;

/// An MP is 88 bits. MP and MP' are 704 symbols each, and E is 24 bits:
/// data mode starts 1420 symbols after MP's first in the first phase 4, at
/// two bits a symbol, and 1432 in a renegotiation, at one ("Phase 4", "Data
/// start", "Rate renegotiation").
const MP_BITS: u64 = 88;
fn mp_to_data(bits: u64) -> u64 {
    (2 * train::MP) as u64 + train::E_BITS as u64 / bits.max(1)
}

/// TRN in phase 3 up: D-Modem's own client sends 2048 ("Upstream and J24").
const PHASE3_TRN: usize = 2048;
/// TRN in phase 4 up, at 16 points.
const PHASE4_TRN: usize = 512;

/// A renegotiation's TRN up, at four points ("Rate renegotiation": S,
/// S-bar, TRN at 4 points, MP).
const RENEGOTIATION_TRN: usize = 512;

/// A rate is asked for when its expected symbol errors, on the noise
/// measured, are fewer than this ([`symbol_errors`]): about the bit errors
/// V.34 aims at. At 60 dB on TRN1A's level that is 56000.
const SYMBOL_ERRORS: f64 = 1e-5;

/// Data mode is judged every this many symbols (half a second), after the
/// first such stretch is let go by.
const JUDGED: u64 = 4000;
/// How often in a row the noise has to call for a slower rate, or allow a
/// faster one, before a renegotiation; and for a retrain. SM56's own: 4 down,
/// 17 up, 3 to retrain ("Rate renegotiation"), here in half seconds.
const DOWN_AFTER: u32 = 3;
const UP_AFTER: u32 = 8;
const RETRAIN_AFTER: u32 = 3;
/// A renegotiation down where the symbol errors expected at the rate in
/// use pass this: a hundred times what a rate is chosen at, so that a rate
/// chosen at the start is not left at the first look. On a recording of a
/// call to Netstalgia Online at 56000 the figure was about 1e-4, with one
/// V.42 frame in some 120 bad.
const DOWN_ERRORS: f64 = 1e-3;
/// A retrain where they pass this: one in a hundred.
const RETRAIN_ERRORS: f64 = 1e-2;

/// The J24 octet: no pad, no robbed bits. This end does not measure them
/// yet.
const J24_OCTET: u8 = 0x00;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    /// In data mode: the payload rates, downstream and upstream, in bit/s.
    Connected { downstream: u32, upstream: u32 },
    Failed(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Up {
    Silence,
    S,
    SBar,
    Pp,
    Trn(usize, Size),
    J24,
    JPrime,
    Mp,
    E,
    Data,
}

/// What goes upstream, a symbol at a time.
#[derive(Debug, Clone)]
struct Upstream {
    sender: Sender,
    up: Up,
    count: usize,
    queue: VecDeque<bool>,
    after: VecDeque<Up>,
    size: Size,
    encoder: Option<UpstreamEncoder>,
    data: VecDeque<bool>,
    /// TRN2A has arrived: J24 ends, J' follows.
    trn2a: bool,
    /// Our MP, and whether it has gone out as an MP'.
    mp: Mp,
    sent_prime: bool,
    /// The server's MP' has arrived: E may follow ours.
    acked: bool,
}

impl Upstream {
    fn new(mp: Mp) -> Self {
        Self {
            // V.34's call modem: GPC ("Upstream and J24").
            sender: Sender::new(Mode::Call),
            up: Up::Silence,
            count: 0,
            queue: VecDeque::new(),
            after: VecDeque::new(),
            size: Size::Four,
            encoder: None,
            data: VecDeque::new(),
            trn2a: false,
            mp,
            sent_prime: false,
            acked: false,
        }
    }

    fn start(&mut self, up: Up) {
        let was_trn = matches!(self.up, Up::Trn(..));
        self.up = up;
        self.count = 0;
        self.queue.clear();
        match up {
            Up::Trn(_, size) => {
                if !was_trn {
                    self.sender.restart();
                }
                self.size = size;
            }
            Up::E => self.queue.extend([true; signals::E_BITS]),
            _ => {}
        }
    }

    fn then(&mut self, ups: &[Up]) {
        self.after = ups.iter().copied().collect();
        let first = self.after.pop_front().unwrap_or(Up::Silence);
        self.start(first);
    }

    fn next_up(&mut self) {
        let next = self.after.pop_front().unwrap_or(Up::Silence);
        self.start(next);
    }

    fn differential(&mut self, size: Size) -> Complex {
        let bits: Vec<bool> = (0..size.bits()).map(|_| self.queue.pop_front().unwrap_or(true)).collect();
        grid(self.sender.differential(&bits), size)
    }

    fn symbol(&mut self) -> Complex {
        loop {
            match self.up {
                Up::Silence => return Complex::ZERO,
                Up::S => {
                    if self.count == signals::S_SYMBOLS {
                        self.next_up();
                        continue;
                    }
                    self.count += 1;
                    return grid(signals::s(self.count - 1), Size::Four);
                }
                Up::SBar => {
                    if self.count == signals::S_BAR_SYMBOLS {
                        self.next_up();
                        continue;
                    }
                    self.count += 1;
                    return grid(signals::s_bar(self.count - 1), Size::Four);
                }
                Up::Pp => {
                    if self.count == signals::PP_SYMBOLS {
                        self.next_up();
                        continue;
                    }
                    self.count += 1;
                    return signals::pp(self.count - 1).into();
                }
                Up::Trn(n, size) => {
                    if self.count == n {
                        self.next_up();
                        continue;
                    }
                    self.count += 1;
                    return grid(self.sender.trn(size), size);
                }
                Up::J24 => {
                    if self.queue.is_empty() {
                        if self.trn2a {
                            // J' straight after the last whole J24.
                            self.start(Up::JPrime);
                            self.queue.extend(signals::J_PRIME);
                            continue;
                        }
                        self.queue.extend(signals::J_SIXTEEN);
                        self.queue.extend((0..8).map(|i| J24_OCTET >> i & 1 == 1));
                    }
                    return self.differential(Size::Four);
                }
                Up::JPrime => {
                    if self.queue.is_empty() {
                        self.then(&[Up::Trn(PHASE4_TRN, Size::Sixteen), Up::Mp]);
                        continue;
                    }
                    return self.differential(Size::Four);
                }
                Up::Mp => {
                    if self.queue.is_empty() {
                        if self.sent_prime && self.acked {
                            self.start(Up::E);
                            continue;
                        }
                        // MP until the server's is in, then MP' until the
                        // server's MP' is.
                        self.sent_prime = self.mp.acknowledge;
                        self.queue.extend(self.mp.to_bits());
                    }
                    // At the points TRN was sent at: 16 in the first phase
                    // 4, 4 in a renegotiation.
                    let size = self.size;
                    return self.differential(size);
                }
                Up::E => {
                    let size = self.size;
                    if self.queue.is_empty() {
                        if self.encoder.is_none() {
                            return self.differential(size);
                        }
                        self.start(Up::Data);
                        continue;
                    }
                    return self.differential(size);
                }
                Up::Data => {
                    let Some(encoder) = self.encoder.as_mut() else { return Complex::ZERO };
                    // B1: one data frame of scrambled ones.
                    let b1 = encoder.mapping_frames() < encoder.params().framing.p as u64;
                    let data = &mut self.data;
                    return encoder.next_symbol(&mut || if b1 { true } else { data.pop_front().unwrap_or(true) });
                }
            }
        }
    }

    fn in_data(&self) -> bool {
        self.up == Up::Data && self.encoder.as_ref().is_some_and(|e| e.mapping_frames() >= e.params().framing.p as u64)
    }
}

fn grid(point: Point, size: Size) -> Complex {
    Complex::new(f64::from(point.0), f64::from(point.1)).scale(receiver::unit(size))
}

/// Where the downstream is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Down {
    /// TRN1A to Js: the place says what each symbol is.
    Training,
    /// Silence 2, until R2 arrives.
    Silence,
    /// R2, TRN2A, MARK and TRN2B until the server's MP is read.
    Phase4,
    /// MP is read: MP', E and B1 to go.
    Ready,
    Data,
}

/// What data mode has shown of the line, for the rate.
#[derive(Debug, Clone, Default)]
struct Judge {
    /// Squared distance of each data symbol from the level decided, summed
    /// for each mu-law chord of the level, and how many; and symbols in all.
    error: [f64; 8],
    counts: [u64; 8],
    count: u64,
    /// Symbols let go by after data mode starts.
    skip: u64,
    slower: u32,
    faster: u32,
    hopeless: u32,
}

/// The K56flex client from the end of phase 2 on, at the line's rate.
#[derive(Debug, Clone)]
pub struct Modem {
    fs: f64,
    now: u64,
    status: Status,
    rx: pcm::Receiver,
    tx: Transmitter,
    up: Upstream,
    down: Down,
    /// The server's training, generating the symbols the receiver is told
    /// of, and where it has got to, in symbols from TRN1A's first.
    mirror: Training,
    queued: u64,
    /// The training as silence 2 began, for when R2 says how long it was.
    at_silence_2: Option<Training>,
    /// R2's first symbol, TRN2A's and TRN2B's.
    r2: Option<u64>,
    trn2b: u64,
    /// Silence 2's loud symbols, for finding R2's first.
    loud: Vec<(u64, bool)>,
    /// Js's signs that came as sent, of those read.
    js_signs: (u32, u32),
    /// Phase 4 down: a descrambler synchronised on TRN2B, and the MP finder.
    descrambler: Gpa,
    finder: Finder,
    server_mp: Option<Mp>,
    data_from: Option<u64>,
    /// The downstream rate's index, 0 (32000) to 12 (56000).
    index: usize,
    decoder: Option<Decoder>,
    frame: Vec<f64>,
    frames: usize,
    received: Vec<bool>,
    downstream: u32,
    upstream: u32,
    /// The fastest downstream rate this end will ask for, as an index.
    most: usize,
    last: [f64; 2],
    heard_any: bool,
    /// The signal to noise of the decisions as Js ended: what the rate is
    /// chosen by.
    snr_db: f64,
    trace: bool,
    notes: Vec<String>,
    /// Frames whose codes were no points of the rate's constellation.
    pub bad_frames: usize,
    /// Whether the phase 4 now running is a renegotiation's: one bit a
    /// symbol, a TRN2A of 2048.
    renegotiation: bool,
    renegotiations: u32,
    /// The first symbol of the data frame being gathered.
    frame_start: u64,
    /// The server's tone A in data mode: its retrain.
    tone_a: RetrainWatch,
    /// A retrain is due, from either end: phase 2 again.
    retrain: bool,
    judge: Judge,
    /// The rate the last renegotiation down left: not to be gone back to.
    dropped_from: Option<usize>,
    /// Whether this end decides the rate by itself in data mode.
    automatic: bool,
    /// Test switches, read from the environment: a renegotiation to a rate
    /// index, and a retrain, so many seconds into data mode
    /// (`K56_TEST_RENEG=<s>:<index>`, `K56_TEST_RETRAIN=<s>`).
    test_reneg: Option<(f64, usize)>,
    test_retrain: Option<f64>,
    /// When data mode was last reached, in samples.
    data_at: Option<u64>,
}

impl Modem {
    /// After phase 2: `info1a` is the server's, which said K56flex.
    pub fn new(fs: f64, info1a: &Info1a) -> Self {
        let band = Band::new(info1a.call_to_answer, info1a.probed.high_carrier);
        let mut mirror = Training::new();
        let trn1a: Vec<f64> = (0..BEFORE_TRN1A + train::TRN1A)
            .filter_map(|_| mirror.next_symbol())
            .skip(BEFORE_TRN1A)
            .map(super::level)
            .collect();
        let mut rx = pcm::Receiver::new(Law::Mu, fs);
        rx.hunt_k56(train::LEVEL, trn1a);
        // The mirror starts again from TRN1A's first, for the symbols after
        // training.
        let mut mirror = Training::new();
        for _ in 0..BEFORE_TRN1A {
            mirror.next_symbol();
        }
        let ours = Mp {
            call_to_answer: 13,
            answer_to_call: 13,
            auxiliary: false,
            trellis: Trellis::States16,
            non_linear: false,
            expanded_shaping: false,
            acknowledge: false,
            rates: Mp::rates_up_to(13),
            asymmetric: true,
            precoding: None,
        };
        Self {
            fs,
            now: 0,
            status: Status::Running,
            rx,
            tx: Transmitter::new(band, info1a.probed.pre_emphasis, info1a.min_power_reduction, fs),
            up: Upstream::new(ours),
            down: Down::Training,
            mirror,
            queued: 0,
            at_silence_2: None,
            r2: None,
            trn2b: u64::MAX,
            loud: Vec::new(),
            js_signs: (0, 0),
            descrambler: Gpa::default(),
            finder: Finder::new(),
            server_mp: None,
            data_from: None,
            index: 0,
            decoder: None,
            frame: Vec::with_capacity(FRAME),
            frames: 0,
            received: Vec::new(),
            downstream: 0,
            upstream: 0,
            most: super::server::TOP,
            last: [0.0; 2],
            heard_any: false,
            snr_db: 0.0,
            trace: std::env::var_os("K56_TRACE").is_some(),
            notes: Vec::new(),
            bad_frames: 0,
            renegotiation: false,
            renegotiations: 0,
            frame_start: 0,
            tone_a: RetrainWatch::new(Role::Answer, fs),
            retrain: false,
            judge: Judge::default(),
            dropped_from: None,
            automatic: true,
            test_reneg: std::env::var("K56_TEST_RENEG").ok().and_then(|v| {
                let (s, i) = v.split_once(':')?;
                Some((s.parse().ok()?, i.parse().ok()?))
            }),
            test_retrain: std::env::var("K56_TEST_RETRAIN").ok().and_then(|v| v.parse().ok()),
            data_at: None,
        }
    }

    /// Renegotiations since the start-up, from either end.
    pub fn renegotiations(&self) -> u32 {
        self.renegotiations
    }

    /// Leave the rate in data mode to the caller of [`Self::renegotiate`]:
    /// no renegotiation or retrain of this end's own.
    pub fn set_automatic(&mut self, on: bool) {
        self.automatic = on;
    }

    /// Whether a retrain is due: read once, and cleared. The call goes back
    /// to V.34's phase 2, and the whole training follows ("Retrain").
    pub fn take_retrain(&mut self) -> bool {
        std::mem::take(&mut self.retrain)
    }

    /// Start a retrain: tone B, then phase 2 again ([`Line`] does it).
    pub fn start_retrain(&mut self) {
        self.note("retrain: tone B".to_owned());
        self.retrain = true;
    }

    /// Ask for downstream rate `index` (0 for 32000 to 12 for 56000), in data
    /// mode: S, S-bar, TRN and an MP up, and the server answers with R2 and a
    /// short phase 4 ("Rate renegotiation"). False outside data mode.
    pub fn renegotiate(&mut self, index: usize) -> bool {
        if self.down != Down::Data || !self.up.in_data() {
            return false;
        }
        let index = index.min(self.most);
        self.note(format!("renegotiation: S, asking for {} bit/s", encoder::rate_of(index)));
        self.renegotiate_up(index);
        true
    }

    /// The upstream of a renegotiation: S, S-bar, TRN on four points, and
    /// MP asking for `index`, until the server's MP and MP' are in.
    fn renegotiate_up(&mut self, index: usize) {
        // The rate being read stays until the server's MP says the new one.
        let up = &mut self.up;
        up.mp = Mp { answer_to_call: index as u8 + 1, acknowledge: false, ..up.mp };
        up.sent_prime = false;
        up.acked = false;
        up.encoder = None;
        up.then(&[Up::S, Up::SBar, Up::Trn(RENEGOTIATION_TRN, Size::Four), Up::Mp]);
    }

    /// Ask for no downstream rate above index `most` (0 for 32000 to 12 for
    /// 56000).
    pub fn set_most(&mut self, most: usize) {
        self.most = most.min(super::server::TOP);
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn phase(&self) -> &'static str {
        match self.down {
            _ if matches!(self.status, Status::Failed(_)) => "K56flex finished",
            Down::Training if !self.rx.is_trained() => "K56flex phase 3: training",
            Down::Training | Down::Silence => "K56flex phase 3: the server's training",
            Down::Phase4 | Down::Ready => "K56flex phase 4",
            Down::Data => "K56flex data",
        }
    }

    pub fn receiver(&self) -> &pcm::Receiver {
        &self.rx
    }

    /// The downstream rate asked for or agreed, in bit/s.
    pub fn downstream(&self) -> u32 {
        encoder::rate_of(self.index)
    }

    pub fn server_mp(&self) -> Option<Mp> {
        self.server_mp
    }

    /// The last two downstream symbols, each against the one after it, for
    /// a scope, as V.90's `pair`: scaled so that the loudest level in use is
    /// one.
    pub fn pair(&self) -> Option<(f64, f64)> {
        let loudest = match self.down {
            Down::Data | Down::Ready => LEVELS[0][self.index].iter().map(|&m| super::level(m | 0x80)).fold(0.0, f64::max),
            _ => super::level(train::R_LEVEL | 0x80),
        }
        .max(1e-6);
        self.heard_any.then(|| (self.last[0] / loudest, self.last[1] / loudest))
    }

    /// Signed levels in the constellation being read, for a scope's legend.
    pub fn points(&self) -> usize {
        match self.down {
            Down::Data | Down::Ready => 2 * LEVELS[0][self.index].len(),
            _ => 2,
        }
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        self.up.data.extend(bits.iter().copied());
    }

    /// Data waiting to go, less what the next mapping frame takes at once.
    pub fn pending_bits(&self) -> usize {
        let frame = self.up.encoder.as_ref().map_or(0, |e| e.params().framing.b);
        self.up.data.len().saturating_sub(frame)
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.received)
    }

    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// Whether data is moving both ways.
    pub fn in_data(&self) -> bool {
        self.up.in_data() && self.down == Down::Data && self.frames > B1_FRAMES
    }

    fn note(&mut self, text: String) {
        if self.trace {
            eprintln!("[k56c {:8.3}] {text}", self.now as f64 / self.fs);
        }
        self.notes.push(format!("K56flex: {text}"));
    }

    fn fail(&mut self, why: &'static str) {
        if !matches!(self.status, Status::Failed(_)) {
            self.note(format!("failed: {why}"));
            self.status = Status::Failed(why);
            self.up.then(&[]);
            self.rx.idle();
        }
    }

    /// One line sample in, one out.
    pub fn step(&mut self, input: f64) -> f64 {
        self.now += 1;
        if (self.down == Down::Data || self.renegotiation) && self.tone_a.feed(input, self.fs) && !self.retrain {
            // V.34 11.5: tone A from the answer modem, a retrain the server
            // began. This end joins it with tone B and phase 2.
            self.note("the server's tone A: a retrain".to_owned());
            self.retrain = true;
        }
        self.rx.feed(input);
        while let Some(heard) = self.rx.heard() {
            if matches!(self.status, Status::Failed(_)) {
                break;
            }
            match heard {
                Heard::Reversal { .. } => self.note("R1 and its turn to R-bar".to_owned()),
                Heard::Trained { snr_db, .. } => {
                    self.note(format!("trained on TRN1A, {snr_db:.1} dB"));
                    let first = self.rx.symbol_clock().index;
                    self.queue_from(first);
                }
                Heard::Untrained => self.fail("the server's TRN1A did not train this end"),
                Heard::Symbol(symbol) => self.symbol(symbol),
                _ => {}
            }
        }
        if self.status == Status::Running && self.now as f64 > STARTUP * self.fs && !self.in_data() && !self.renegotiation {
            self.fail("the K56flex start-up did not finish");
        }
        if self.in_data() && !matches!(self.status, Status::Failed(_)) {
            self.status = Status::Connected { downstream: self.downstream, upstream: self.upstream };
            let at = *self.data_at.get_or_insert(self.now);
            let seconds = (self.now - at) as f64 / self.fs;
            if let Some((after, index)) = self.test_reneg
                && seconds >= after
            {
                self.test_reneg = None;
                self.note(format!("test switch: a renegotiation to {} bit/s", encoder::rate_of(index)));
                self.renegotiate(index);
            } else if let Some(after) = self.test_retrain
                && seconds >= after
            {
                self.test_retrain = None;
                self.note("test switch: a retrain".to_owned());
                self.start_retrain();
            }
        }
        let up = &mut self.up;
        self.tx.next_sample(|| up.symbol())
    }

    /// Tell the receiver what the server sends from symbol `first` on, as
    /// far as the mirror knows it.
    fn queue_from(&mut self, first: u64) {
        while self.queued < first {
            self.mirror_symbol();
        }
        let mut levels = Vec::with_capacity(AHEAD as usize);
        while self.queued < first + AHEAD && self.known_ahead() {
            match self.mirror_symbol() {
                Some(code) => levels.push(super::level(code)),
                None => break,
            }
        }
        self.rx.expect_from(first, levels);
    }

    /// Whether the mirror knows what comes next: not once silence 2 has
    /// begun and R2 has not said how long it was, nor from TRN2B on. Until
    /// R2, the receiver learns nothing: told that silence goes on, it would
    /// learn to make nothing of R2.
    fn known_ahead(&mut self) -> bool {
        self.mirror.advance();
        if self.mirror.segment() == Segment::Silence2 && self.at_silence_2.is_none() {
            self.at_silence_2 = Some(self.mirror.clone());
        }
        if self.mirror.segment() == Segment::Trn2b && self.trn2b == u64::MAX {
            self.trn2b = self.queued;
        }
        !(self.mirror.awaits_j() || self.mirror.segment() == Segment::Trn2b)
    }

    /// The mirror's next symbol, noting where silence 2 and TRN2B begin.
    fn mirror_symbol(&mut self) -> Option<Code> {
        self.mirror.advance();
        if self.mirror.segment() == Segment::Silence2 && self.at_silence_2.is_none() {
            self.at_silence_2 = Some(self.mirror.clone());
        }
        if self.mirror.segment() == Segment::Trn2b && self.trn2b == u64::MAX {
            self.trn2b = self.queued;
        }
        let code = self.mirror.next_symbol()?;
        self.queued += 1;
        Some(code)
    }

    /// More of what the server sends, as the reading moves on.
    fn top_up(&mut self, n: u64) {
        if !self.known_ahead() || self.queued >= n + AHEAD {
            return;
        }
        let mut levels = Vec::new();
        while self.queued < n + 2 * AHEAD && self.known_ahead() {
            match self.mirror_symbol() {
                Some(code) => levels.push(super::level(code)),
                None => break,
            }
        }
        self.rx.expect(levels);
    }

    fn symbol(&mut self, symbol: pcm::Symbol) {
        self.last = [self.last[1], symbol.value];
        self.heard_any = true;
        let n = symbol.raw;
        match self.down {
            Down::Training => {
                self.top_up(n);
                if (JS_FROM..SILENCE_2_FROM).contains(&n) {
                    // Js's sign against what was sent: a check that the
                    // count is right.
                    let sent = symbol.decided.unwrap_or(0.0) >= 0.0;
                    self.js_signs.1 += 1;
                    if (symbol.value >= 0.0) == sent {
                        self.js_signs.0 += 1;
                    }
                }
                if n + 1 == SILENCE_2_FROM {
                    self.snr_db = self.rx.snr_db();
                    let (right, of) = self.js_signs;
                    self.note(format!("Js: {right} of {of} signs as sent; S, S-bar, PP, TRN and J24 up"));
                    if right * 10 < of * 9 {
                        self.fail("Js was not where TRN1A said it would be");
                        return;
                    }
                    self.up.then(&[Up::S, Up::SBar, Up::Pp, Up::Trn(PHASE3_TRN, Size::Four), Up::J24]);
                    self.down = Down::Silence;
                }
            }
            Down::Silence => {
                self.top_up(n);
                self.look_for_r2(n, symbol.value);
            }
            Down::Phase4 => {
                if !self.renegotiation {
                    self.top_up(n);
                }
                let Some(r2) = self.r2 else { return };
                let trn2a = r2 + train::R as u64;
                if n == trn2a && !self.renegotiation {
                    self.settle_rate();
                    self.note(format!("TRN2A: J' and phase 4 up, asking for {} bit/s ({:.1} dB as Js ended)", encoder::rate_of(self.index), self.snr_db));
                    self.up.trn2a = true;
                }
                if n + 1 == self.trn2b {
                    // From TRN2B on, two scrambled bits a symbol in the
                    // magnitude, one in a renegotiation; the descrambler is
                    // in step after 23.
                    let levels = if self.renegotiation { pad1_levels(0) } else { pad2_levels(0) };
                    self.rx.set_slicer(Slicer::Levels(Box::new(std::array::from_fn(|_| levels.clone()))));
                }
                if n >= self.trn2b {
                    self.phase4_symbol(n, symbol.value);
                }
            }
            Down::Ready => {
                self.phase4_symbol(n, symbol.value);
                let Some(from) = self.data_from else { return };
                if n + 1 == from {
                    let levels = data_levels(self.index);
                    self.rx.set_slicer(Slicer::Levels(Box::new(std::array::from_fn(|_| levels.clone()))));
                    self.decoder = Some(Decoder::new(self.index, Route::default()));
                    self.frame.clear();
                    self.frames = 0;
                    self.down = Down::Data;
                    if self.renegotiation {
                        self.note(format!("data again at {} bit/s", self.downstream));
                    }
                    self.renegotiation = false;
                    self.judge = Judge::default();
                }
            }
            Down::Data => {
                if self.frame.is_empty() {
                    self.frame_start = n;
                }
                self.frame.push(symbol.value);
                if self.frame.len() == FRAME {
                    let values = std::mem::take(&mut self.frame);
                    self.data_frame(&values);
                }
            }
        }
    }

    /// Silence 2: R2's first loud symbols say where it began. R's signs go
    /// `+ + - -` from its first symbol, so four of them give the place to
    /// the symbol.
    fn look_for_r2(&mut self, n: u64, value: f64) {
        if n < R2_EARLIEST {
            return;
        }
        let r = super::level(train::R_LEVEL | 0x80);
        if value.abs() < 0.5 * r {
            self.loud.clear();
            return;
        }
        self.loud.push((n, value >= 0.0));
        if self.loud.len() < 4 {
            return;
        }
        let first = self.loud[0].0;
        let Some(shift) = (0..4u64).find(|&o| self.loud.iter().enumerate().all(|(j, &(_, positive))| positive == ((j as u64 + o) % 4 < 2))) else {
            self.loud.remove(0);
            return;
        };
        let r2 = first - shift;
        let length = (r2 - SILENCE_2_FROM) as usize;
        self.note(format!("R2 after {length} symbols of silence 2"));
        let Some(mut mirror) = self.at_silence_2.clone() else {
            self.fail("R2 came before silence 2 was known");
            return;
        };
        mirror.set_silence_2(length, 0, true);
        self.mirror = mirror;
        self.queued = SILENCE_2_FROM;
        self.trn2b = u64::MAX;
        self.r2 = Some(r2);
        self.down = Down::Phase4;
        self.queue_from(n + 1);
    }

    /// A symbol of TRN2B, MP, MP' or E: its magnitude is two scrambled bits,
    /// the first the lower.
    fn phase4_symbol(&mut self, n: u64, value: f64) {
        let levels: &[u8] = if self.renegotiation { &train::PAD1[0] } else { &train::PAD2[0] };
        let pick = (0..levels.len()).min_by(|&a, &b| {
            let d = |i: usize| (value.abs() - super::level(levels[i] | 0x80)).abs();
            d(a).total_cmp(&d(b))
        });
        let bits = pick.unwrap_or(0);
        for i in 0..self.phase4_bits() {
            let bit = self.descrambler.descramble(bits >> i & 1 == 1);
            if let Some(Found::Mp(mp)) = self.finder.feed(bit) {
                self.heard_mp(n, mp);
            }
        }
    }

    /// Bits a symbol of TRN2B, MP, MP' and E down.
    fn phase4_bits(&self) -> u64 {
        if self.renegotiation { 1 } else { 2 }
    }

    /// The server's MP, whose last bit came in symbol `n`.
    fn heard_mp(&mut self, n: u64, mp: Mp) {
        if mp.acknowledge {
            if !self.up.acked {
                self.note("the server's MP'".to_owned());
            }
            self.up.acked = true;
        }
        if self.server_mp.is_some() {
            return;
        }
        if mp.call_to_answer == 0 || mp.answer_to_call == 0 {
            self.fail("the server's MP allows no rate");
            return;
        }
        // Where MP began: a whole number of MPs back, on the grid of 24.
        let bits = self.phase4_bits();
        let to_data = mp_to_data(bits);
        let grid = |start: u64| (start - TRN1B_FROM + to_data).is_multiple_of(train::GRID);
        // The finder has its MP before the fill bits at the end of it, so
        // the MP may end a symbol or two after `n`; the grid's places are 24
        // apart, which leaves only one near it. The first MP is the one
        // found first.
        let mp_symbols = MP_BITS / bits;
        let candidates = (1..=6u64).flat_map(move |k| (0..4).map(move |d| n + 1 + d - k * mp_symbols));
        let Some(start) = candidates.filter(|&s| s >= self.trn2b + train::TRN2B as u64).find(|&s| grid(s)) else {
            self.fail("the server's MP is off the grid of 24");
            return;
        };
        self.index = usize::from(mp.answer_to_call.clamp(1, 13) - 1);
        self.downstream = encoder::rate_of(self.index);
        let Some(upstream) = self.up_rate(&mp) else {
            self.fail("the server's MP allows no upstream rate");
            return;
        };
        self.note(format!(
            "the server's MP: {} bit/s down, {} up; TRN2B {} symbols; data from symbol {}",
            self.downstream,
            u32::from(upstream) * 2400,
            start - self.trn2b,
            start + to_data
        ));
        let framing = Framing::new(SymbolRate::S3200, u32::from(upstream) * 2400, false, mp.expanded_shaping);
        let Some(framing) = framing else {
            self.fail("the upstream rate has no framing at 3200 baud");
            return;
        };
        let code = match mp.trellis {
            Trellis::States16 => TrellisCode::States16,
            Trellis::States32 => TrellisCode::States32,
            Trellis::States64 => TrellisCode::States64,
        };
        let params = Params { framing, code, nonlinear: mp.non_linear, precoding: [(0, 0); 3], mode: Mode::Call };
        self.up.encoder = Some(UpstreamEncoder::new(params));
        self.upstream = framing.primary;
        self.up.mp = self.up.mp.acknowledged();
        self.server_mp = Some(mp);
        self.data_from = Some(start + to_data);
        self.down = Down::Ready;
    }

    /// The upstream rate: the server's `rate_ca`, within ours and its mask.
    fn up_rate(&self, mp: &Mp) -> Option<u8> {
        let top = mp.call_to_answer.min(self.up.mp.call_to_answer);
        (1..=top).rev().find(|&n| {
            mp.rates & (1 << (n - 1)) != 0 && Framing::new(SymbolRate::S3200, u32::from(n) * 2400, false, false).is_some()
        })
    }

    fn data_frame(&mut self, values: &[f64]) {
        if is_r(values) {
            // R2 at a frame boundary: a renegotiation, ours answered or the
            // server's own.
            self.renegotiation_down(self.frame_start);
            return;
        }
        let constellation = LEVELS[0][self.index];
        let codes: [Code; FRAME] = std::array::from_fn(|i| nearest_code(constellation, values[i]));
        let Some(decoder) = self.decoder.as_mut() else { return };
        self.frames += 1;
        match decoder.frame(&codes) {
            Some(bits) if self.frames > B1_FRAMES => self.received.extend(bits),
            Some(_) => {}
            None => self.bad_frames += 1,
        }
        for (v, c) in values.iter().zip(codes) {
            let chord = usize::from((c & 0x7f) >> 4);
            self.judge.error[chord] += (v - super::level(c)).powi(2);
            self.judge.counts[chord] += 1;
        }
        self.judge.count += FRAME as u64;
        if self.judge.count >= JUDGED {
            self.judge_line();
        }
    }

    /// Half a second of data mode: whether the noise calls for another rate,
    /// or a retrain.
    fn judge_line(&mut self) {
        let noise = Noise::from_sums(&self.judge.error, &self.judge.counts);
        self.judge.error = [0.0; 8];
        self.judge.counts = [0; 8];
        self.judge.count = 0;
        if self.judge.skip == 0 {
            // The first stretch: the loops still settling from training.
            self.judge.skip = 1;
            return;
        }
        if !self.automatic || !self.in_data() {
            return;
        }
        let best = (0..=self.most).rev().find(|&i| noise.symbol_errors(i) <= SYMBOL_ERRORS).unwrap_or(0);
        let now = noise.symbol_errors(self.index);
        let j = &mut self.judge;
        j.slower = if now > DOWN_ERRORS { j.slower + 1 } else { 0 };
        let up_allowed = self.dropped_from.is_none_or(|d| best < d);
        j.faster = if best > self.index && up_allowed { j.faster + 1 } else { 0 };
        j.hopeless = if now > RETRAIN_ERRORS { j.hopeless + 1 } else { 0 };
        if self.judge.hopeless >= RETRAIN_AFTER {
            self.judge = Judge::default();
            self.note(format!("the line went bad at {} bit/s", encoder::rate_of(self.index)));
            self.start_retrain();
        } else if self.judge.slower >= DOWN_AFTER {
            self.judge = Judge::default();
            self.dropped_from = Some(self.index);
            let index = best.min(self.index.saturating_sub(1));
            self.renegotiate(index);
        } else if self.judge.faster >= UP_AFTER {
            self.judge = Judge::default();
            // Straight to the fastest the noise allows: each renegotiation
            // stops the data for about a second.
            self.renegotiate(best);
        }
    }

    /// R2 down at symbol `r2`: R2, TRN2A of 2048, MARK, TRN2B, then MP, MP'
    /// and E at one bit a symbol, and data on the grid of 24. If this end did
    /// not ask for it, it answers with S as SM56 does ("Rate
    /// renegotiation").
    fn renegotiation_down(&mut self, r2: u64) {
        self.renegotiations += 1;
        let ours = matches!(self.up.up, Up::S | Up::SBar | Up::Trn(..) | Up::Mp) && !self.up.acked;
        if !ours {
            self.note("the server's R2: a renegotiation; S up".to_owned());
            let index = self.index;
            self.renegotiate_up(index);
        } else {
            self.note("R2: the renegotiation".to_owned());
        }
        self.renegotiation = true;
        self.r2 = Some(r2);
        self.trn2b = r2 + (train::R + train::TRN2A_RENEGOTIATION + train::MARK) as u64;
        self.server_mp = None;
        self.data_from = None;
        self.decoder = None;
        self.frame.clear();
        self.frames = 0;
        self.descrambler = Gpa::default();
        self.finder = Finder::new();
        self.judge = Judge::default();
        self.down = Down::Phase4;
        // R2's level and TRN2A's and MARK's, either sign, until TRN2B.
        let levels: Vec<f64> = [train::R_LEVEL, train::LEVEL].iter().flat_map(|&m| [super::level(m | 0x80), super::level(m)]).collect();
        self.rx.set_slicer(Slicer::Levels(Box::new(std::array::from_fn(|_| levels.clone()))));
    }

    /// The fastest rate for the noise TRN1A and Js left: one level's, so
    /// taken as the same at every level.
    fn choose_index(&self) -> usize {
        let noise = Noise::flat(super::level(train::LEVEL | 0x80) * 10f64.powf(-self.snr_db / 20.0));
        (0..=self.most).rev().find(|&i| noise.symbol_errors(i) <= SYMBOL_ERRORS).unwrap_or(0)
    }

    /// Before our MP goes: the rate to ask for.
    fn settle_rate(&mut self) {
        self.index = self.choose_index();
        self.up.mp.answer_to_call = self.index as u8 + 1;
    }
}

/// The signed levels of a renegotiation's TRN2B magnitudes at `pad`.
fn pad1_levels(pad: usize) -> Vec<f64> {
    train::PAD1[pad].iter().flat_map(|&m| [super::level(m | 0x80), super::level(m)]).collect()
}

/// Whether a frame of eight is R: its level, signs `+ + - - + + - -`.
fn is_r(values: &[f64]) -> bool {
    let r = super::level(train::R_LEVEL | 0x80);
    values.len() == FRAME
        && values.iter().enumerate().all(|(k, &v)| {
            let want = if k % 4 < 2 { r } else { -r };
            (v - want).abs() < 0.15 * r
        })
}

/// The tail of the normal distribution beyond `x` standard deviations,
/// from the complementary error function's rational fit (fractional error
/// under 1.2e-7 everywhere).
fn q(x: f64) -> f64 {
    let z = x.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.5 * z);
    let poly = -z * z - 1.265_512_23
        + t * (1.000_023_68
            + t * (0.374_091_96
                + t * (0.096_784_18
                    + t * (-0.186_288_06 + t * (0.278_868_07 + t * (-1.135_203_98 + t * (1.488_515_87 + t * (-0.822_152_23 + t * 0.170_872_77))))))));
    let erfc = t * poly.exp();
    let tail = 0.5 * erfc;
    if x >= 0.0 { tail } else { 1.0 - tail }
}

/// The noise on the downstream, as a standard deviation for each mu-law
/// chord of the level sent.
///
/// On a real line it is not the same at every level: on a recording of a
/// call to Netstalgia Online the loudest chord had five times the quietest
/// one's, and the close-set quiet levels are where a faster rate fails. So
/// each level is judged by its own chord's noise.
#[derive(Debug, Clone, Copy)]
struct Noise([f64; 8]);

impl Noise {
    fn flat(sigma: f64) -> Self {
        Self([sigma; 8])
    }

    /// From squared errors and counts for each chord. A chord with too few
    /// symbols takes the nearest quieter one's figure, or the overall one.
    fn from_sums(error: &[f64; 8], counts: &[u64; 8]) -> Self {
        let total: u64 = counts.iter().sum();
        let overall = (error.iter().sum::<f64>() / total.max(1) as f64).sqrt();
        let mut sigma = [overall; 8];
        let mut last = None;
        for k in 0..8 {
            if counts[k] >= 32 {
                sigma[k] = (error[k] / counts[k] as f64).sqrt();
                last = Some(sigma[k]);
            } else if let Some(l) = last {
                sigma[k] = l;
            }
        }
        Self(sigma)
    }

    fn of(&self, level: f64) -> f64 {
        let (m, _) = crate::v90::ucode::nearest(Law::Mu, (level * 32768.0).round() as i32);
        self.0[usize::from(m >> 4)].max(1e-12)
    }

    /// The symbol errors expected at rate `index`, each signed level as
    /// likely as the next: for each, the chance of its noise crossing half
    /// the gap to either neighbour.
    fn symbol_errors(&self, index: usize) -> f64 {
        let mut levels = data_levels(index);
        levels.sort_by(f64::total_cmp);
        let n = levels.len();
        let mut sum = 0.0;
        for i in 0..n {
            let sigma = self.of(levels[i]);
            if i > 0 {
                sum += q((levels[i] - levels[i - 1]) / (2.0 * sigma));
            }
            if i + 1 < n {
                sum += q((levels[i + 1] - levels[i]) / (2.0 * sigma));
            }
        }
        sum / n as f64
    }
}

/// The signed levels of TRN2B's magnitudes at `pad`.
fn pad2_levels(pad: usize) -> Vec<f64> {
    train::PAD2[pad].iter().flat_map(|&m| [super::level(m | 0x80), super::level(m)]).collect()
}

/// The signed levels of rate `index`'s constellation, with no pad.
fn data_levels(index: usize) -> Vec<f64> {
    LEVELS[0][index].iter().flat_map(|&m| [super::level(m | 0x80), super::level(m)]).collect()
}

/// The code of `constellation` (magnitudes) nearest to `value`.
fn nearest_code(constellation: &[u8], value: f64) -> Code {
    let m = constellation
        .iter()
        .copied()
        .min_by(|&a, &b| (value.abs() - super::level(a | 0x80)).abs().total_cmp(&(value.abs() - super::level(b | 0x80)).abs()))
        .unwrap_or(0);
    if value >= 0.0 { m | 0x80 } else { m }
}

/// Whether INFO1a's frequency offset field says K56flex: low bits `01`, 1 or
/// 9 for mu-law ("Phase 2").
pub fn says_k56(info1a: &Info1a) -> bool {
    info1a.frequency_offset.is_some_and(|f| {
        let field = (f / K56_OFFSET).round() as i64;
        (0..16).contains(&field) && field & 3 == 1
    })
}

/// Where a [`Line`] is, whichever of K56flex and V.34 the call came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineStatus {
    Running,
    /// Rates in bit/s: what this end receives and what it sends.
    Connected { receive: u32, transmit: u32 },
    Retraining,
    Failed(&'static str),
}

/// The K56flex client from the end of V.8: V.34's call modem through phase
/// 2, with INFO1c saying K56flex, and K56flex from there if the server's
/// INFO1a says it back. Anything else is a V.34 call to the end.
#[derive(Debug, Clone)]
pub struct Line {
    fs: f64,
    v34: Option<v34::Modem>,
    /// V.34's modem while K56flex runs: a retrain goes back to its phase 2.
    parked: Option<v34::Modem>,
    k56: Option<Modem>,
    round_trip: Option<f64>,
    most: usize,
    notes: Vec<String>,
    /// Renegotiations of K56flex runs before the last retrain.
    renegotiations: u32,
    retrains: u32,
    /// Retrains since data mode was last reached: past [`RETRAINS`], the
    /// call is given up, as the server gives it up past its third.
    retrains_in_a_row: u32,
}

/// Retrains in a row before the call is given up.
const RETRAINS: u32 = 3;

impl Line {
    pub fn new(fs: f64) -> Self {
        Self {
            fs,
            v34: Some(v34::Modem::with_phase2(phase2::Modem::calling_k56(fs), fs)),
            parked: None,
            k56: None,
            round_trip: None,
            most: super::server::TOP,
            notes: Vec::new(),
            renegotiations: 0,
            retrains: 0,
            retrains_in_a_row: 0,
        }
    }

    /// K56flex renegotiations since the call began, from either end.
    pub fn renegotiations(&self) -> u32 {
        self.renegotiations + self.k56.as_ref().map_or(0, Modem::renegotiations)
    }

    /// K56flex retrains since the call began, from either end.
    pub fn retrains(&self) -> u32 {
        self.retrains
    }

    /// Ask for downstream rate `index` in data mode. False if the call is
    /// not in K56flex's data mode.
    pub fn renegotiate(&mut self, index: usize) -> bool {
        self.k56.as_mut().is_some_and(|k| k.renegotiate(index))
    }

    /// Start a retrain: tone B and V.34's phase 2, then the whole training.
    /// False if the call is not K56flex's.
    pub fn retrain(&mut self) -> bool {
        match self.k56.as_mut() {
            Some(k) => {
                k.start_retrain();
                true
            }
            None => false,
        }
    }

    /// Ask for no downstream rate above index `most`.
    pub fn set_most(&mut self, most: usize) {
        self.most = most;
        if let Some(k56) = self.k56.as_mut() {
            k56.set_most(most);
        }
    }

    /// V.34's modem, while the call is V.34's.
    pub fn v34(&self) -> Option<&v34::Modem> {
        self.v34.as_ref()
    }

    pub fn v34_mut(&mut self) -> Option<&mut v34::Modem> {
        self.v34.as_mut()
    }

    /// The K56flex client, once the call is K56flex's.
    pub fn k56(&self) -> Option<&Modem> {
        self.k56.as_ref()
    }

    pub fn k56_mut(&mut self) -> Option<&mut Modem> {
        self.k56.as_mut()
    }

    pub fn is_k56(&self) -> bool {
        self.k56.is_some()
    }

    pub fn status(&self) -> LineStatus {
        if let Some(k56) = self.k56.as_ref() {
            return match k56.status() {
                Status::Running => LineStatus::Running,
                Status::Connected { downstream, upstream } => LineStatus::Connected { receive: downstream, transmit: upstream },
                Status::Failed(why) => LineStatus::Failed(why),
            };
        }
        match self.v34.as_ref().map(v34::Modem::status) {
            Some(v34::Status::Running) => LineStatus::Running,
            Some(v34::Status::Connected { receive, transmit }) => LineStatus::Connected { receive, transmit },
            Some(v34::Status::Retraining) => LineStatus::Retraining,
            Some(v34::Status::Failed(why)) => LineStatus::Failed(why),
            Some(v34::Status::Done | v34::Status::ClearedDown) | None => LineStatus::Failed("the call is over"),
        }
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        match (self.k56.as_mut(), self.v34.as_mut()) {
            (Some(k56), _) => k56.take_bits(),
            (None, Some(v34)) => v34.take_bits(),
            _ => Vec::new(),
        }
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        match (self.k56.as_mut(), self.v34.as_mut()) {
            (Some(k56), _) => k56.send_bits(bits),
            (None, Some(v34)) => v34.send_bits(bits),
            _ => {}
        }
    }

    pub fn pending_bits(&self) -> usize {
        match (self.k56.as_ref(), self.v34.as_ref()) {
            (Some(k56), _) => k56.pending_bits(),
            (None, Some(v34)) => v34.pending_bits(),
            _ => 0,
        }
    }

    pub fn accepts_bits(&self) -> bool {
        match (self.k56.as_ref(), self.v34.as_ref()) {
            (Some(k56), _) => k56.in_data(),
            (None, Some(v34)) => v34.accepts_bits(),
            _ => false,
        }
    }

    /// Whether the far end is still there.
    pub fn carrier(&self) -> bool {
        match (self.k56.as_ref(), self.v34.as_ref()) {
            (Some(k56), _) => !matches!(k56.status(), Status::Failed(_)),
            (None, Some(v34)) => v34.carrier(),
            _ => false,
        }
    }

    pub fn round_trip(&self) -> Option<f64> {
        self.round_trip.or_else(|| self.v34.as_ref().and_then(|m| m.phase2().round_trip()))
    }

    pub fn phase(&self) -> &'static str {
        match (&self.k56, &self.v34) {
            (Some(k56), _) => k56.phase(),
            (None, Some(m)) => m.phase(),
            (None, None) => "K56flex finished",
        }
    }

    pub fn take_notes(&mut self) -> Vec<String> {
        if let Some(k56) = self.k56.as_mut() {
            self.notes.extend(k56.take_notes());
        }
        std::mem::take(&mut self.notes)
    }

    /// One line sample in, one out.
    pub fn step(&mut self, input: f64) -> f64 {
        if let Some(k56) = self.k56.as_mut() {
            let out = k56.step(input);
            if k56.in_data() {
                self.retrains_in_a_row = 0;
            }
            if k56.take_retrain() {
                // V.34 11.5: back to phase 2, tone B first, whichever end
                // began it; then the whole training ("Retrain").
                self.notes.extend(k56.take_notes());
                self.renegotiations += k56.renegotiations();
                self.retrains += 1;
                self.retrains_in_a_row += 1;
                self.k56 = None;
                if self.retrains_in_a_row > RETRAINS {
                    self.notes.push(format!("K56flex: {} retrains in a row: the call is given up", self.retrains_in_a_row));
                    self.parked = None;
                    return 0.0;
                }
                if let Some(mut v34) = self.parked.take() {
                    v34.restart_phase2();
                    self.v34 = Some(v34);
                }
                return 0.0;
            }
            return out;
        }
        let Some(v34) = self.v34.as_mut() else { return 0.0 };
        let out = v34.step(input);
        if let Some(info1a) = v34.phase2().info1a().filter(says_k56) {
            // INFO1a said K56flex: no V.34 phase 3. The server's PCM is next.
            self.round_trip = v34.phase2().round_trip();
            let mut k56 = Modem::new(self.fs, &info1a);
            k56.set_most(self.most);
            if self.retrains > 0 {
                // The test switches are for the first start-up only.
                k56.test_reneg = None;
                k56.test_retrain = None;
            }
            k56.note(format!(
                "INFO1a said K56flex; the upstream at {} baud",
                match info1a.call_to_answer {
                    SymbolRate::S3200 => "3200",
                    _ => "another rate than 3200",
                }
            ));
            self.k56 = Some(k56);
            self.parked = self.v34.take();
            return 0.0;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::k56::server::{self, Settings};
    use crate::v90::network::Network;

    const FS: f64 = 16_000.0;

    fn info1a() -> Info1a {
        let bits = {
            let info = Info1a {
                min_power_reduction: 0,
                additional_power_reduction: 0,
                md_length: 0,
                probed: crate::v34::info::Probed { high_carrier: false, pre_emphasis: 0, max_rate: 13 },
                answer_to_call: SymbolRate::S3200,
                call_to_answer: SymbolRate::S3200,
                frequency_offset: Some(K56_OFFSET),
            };
            info.to_bits()
        };
        Info1a::from_bits(&bits).expect("parses")
    }

    struct Call {
        net: Network,
        server: server::Modem,
        client: Modem,
        up: Vec<f64>,
        ticks: u64,
    }

    impl Call {
        fn new(net: Network) -> Self {
            let settings = Settings { band: Band::new(SymbolRate::S3200, false), top: server::TOP, top_upstream: 13 };
            Self { net, server: server::Modem::new(settings), client: Modem::new(FS, &info1a()), up: Vec::new(), ticks: 0 }
        }

        fn tick(&mut self) {
            let to_server = self.net.up(&self.up);
            self.up.clear();
            let from_server = self.server.step(to_server);
            for x in self.net.down(from_server) {
                self.up.push(self.client.step(x));
            }
            self.ticks += 1;
        }

        fn run(&mut self, seconds: f64, until: impl Fn(&Self) -> bool) -> bool {
            for _ in 0..(seconds * 8000.0) as usize {
                self.tick();
                if until(self) {
                    return true;
                }
                if let server::Status::Failed(why) = self.server.status() {
                    panic!(
                        "the server failed at {:.2} s in {}: {why}; client {:?} at {}; notes {:?}",
                        self.ticks as f64 / 8000.0,
                        self.server.phase(),
                        self.client.status(),
                        self.client.phase(),
                        self.client.notes
                    );
                }
                if let Status::Failed(why) = self.client.status() {
                    panic!("the client failed at {:.2} s: {why}; server at {}; notes {:?}", self.ticks as f64 / 8000.0, self.server.phase(), self.client.notes);
                }
            }
            false
        }

        fn connect(&mut self) {
            let ok = self.run(30.0, |c| matches!(c.server.status(), server::Status::Connected { .. }) && c.client.in_data());
            assert!(
                ok,
                "no connection: server {:?} at {}, client {:?} at {}, notes {:?}",
                self.server.status(),
                self.server.phase(),
                self.client.status(),
                self.client.phase(),
                self.client.notes
            );
        }

        /// What each end sends, the other reads, bit for bit.
        fn carries(&mut self, n: usize) {
            let pattern = |seed: u64| -> Vec<bool> {
                let mut x = seed;
                (0..n)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x & 1 == 1
                    })
                    .collect()
            };
            let (down, up) = (pattern(0x1357_9bdf_2468_ace1), pattern(0x0123_4567_89ab_cdef));
            self.server.take_bits();
            self.client.take_bits();
            self.server.send_bits(&down);
            self.client.send_bits(&up);
            let (mut got_down, mut got_up) = (Vec::new(), Vec::new());
            for _ in 0..60 {
                self.run(0.05, |_| false);
                got_down.extend(self.client.take_bits());
                got_up.extend(self.server.take_bits());
            }
            let find = |got: &[bool], sent: &[bool]| got.windows(sent.len()).any(|w| w == sent);
            assert!(find(&got_down, &down), "downstream data did not arrive whole ({} bits read, {} bad frames)", got_down.len(), self.client.bad_frames);
            assert!(find(&got_up, &up), "upstream data did not arrive whole ({} bits read)", got_up.len());
        }
    }

    /// A recording of a real server's downstream: D-Modem's `.rx` line
    /// file (16-bit samples at 8000 Hz) of a K56flex call, read from
    /// `K56_RECORDING`, from `K56_FROM` seconds (just after INFO1a). The
    /// upstream in it was another client's, so this end only listens: it
    /// has to train, find Js, R2 and the server's MP, and decode data with
    /// no bad frames. Recordings stay out of the repository, so this runs
    /// only when asked for.
    #[test]
    #[ignore = "needs a recording: K56_RECORDING and K56_FROM"]
    fn a_real_servers_downstream_decodes() {
        let path = std::env::var("K56_RECORDING").expect("K56_RECORDING");
        let from: f64 = std::env::var("K56_FROM").ok().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let raw = std::fs::read(path).expect("the recording");
        let samples: Vec<f64> = raw.as_chunks::<2>().0.iter().map(|c| f64::from(i16::from_le_bytes(*c)) / 32768.0).collect();
        // At 16000 Hz, as a SIP call runs the modem.
        let mut up = dsp::Resampler::new(8000.0, 16_000.0);
        let mut line = Vec::new();
        for &x in samples.iter().skip((from * 8000.0) as usize) {
            up.process(x, &mut line);
        }
        let mut client = Modem::new(16_000.0, &info1a());
        let mut bits = Vec::new();
        for &x in &line {
            client.step(x);
            bits.extend(client.take_bits());
            if matches!(client.status(), Status::Failed(_)) {
                break;
            }
        }
        for note in &client.notes {
            println!("{note}");
        }
        println!("{} data bits, {} frames, {} bad", bits.len(), client.frames, client.bad_frames);
        // HDLC flags in the data, as V.42 sends them between frames.
        let flags = bits.windows(8).filter(|w| *w == [false, true, true, true, true, true, true, false]).count();
        println!("{flags} HDLC flags");
        // V.42's frames between the flags, unstuffed, by their FCS.
        let (mut good, mut bad) = (0, 0);
        let mut ones = 0;
        let mut frame: Vec<bool> = Vec::new();
        for &b in &bits {
            if b {
                ones += 1;
                frame.push(true);
                continue;
            }
            if ones == 5 {
                ones = 0;
                continue;
            }
            if ones == 6 {
                frame.truncate(frame.len().saturating_sub(7));
                if frame.len() >= 32 && frame.len().is_multiple_of(8) {
                    let octets: Vec<u8> = frame.chunks(8).map(|c| c.iter().enumerate().fold(0u8, |o, (i, &x)| o | u8::from(x) << i)).collect();
                    let mut crc = 0xffffu16;
                    for &o in &octets {
                        crc ^= u16::from(o);
                        for _ in 0..8 {
                            crc = if crc & 1 == 1 { (crc >> 1) ^ 0x8408 } else { crc >> 1 };
                        }
                    }
                    let mut c32 = 0xffff_ffffu32;
                    for &o in &octets {
                        c32 ^= u32::from(o);
                        for _ in 0..8 {
                            c32 = if c32 & 1 == 1 { (c32 >> 1) ^ 0xedb8_8320 } else { c32 >> 1 };
                        }
                    }
                    if crc == 0xf0b8 || c32 == 0xdebb_20e3 { good += 1 } else { bad += 1 }
                }
                frame.clear();
                ones = 0;
                continue;
            }
            ones = 0;
            frame.push(false);
        }
        println!("V.42 frames: {good} good, {bad} bad");
        assert!(client.server_mp.is_some(), "no MP read");
        assert!(client.frames > 1000, "too little data mode");
        assert_eq!(client.bad_frames, 0);
        assert!(flags > 50);
        // The first is cut by where the reading starts; a few more may be
        // the line's.
        assert!(good > 20 * bad, "{good} V.42 frames good, {bad} bad");
        // A line good enough for 56000 is left at it.
        assert!(!client.notes.iter().any(|n| n.contains("renegotiation") || n.contains("retrain")), "{:?}", client.notes);
    }

    /// A renegotiation the server starts: R2 in data mode, which this end
    /// answers with S, and data again.
    #[test]
    fn the_client_joins_a_renegotiation_the_server_starts() {
        let mut call = Call::new(Network::new(Law::Mu, FS).with_delay(0.010, FS).with_noise(1e-5));
        call.connect();
        call.client.set_automatic(false);
        call.server.renegotiate_for_test();
        call.run(3.0, |c| c.client.renegotiations() == 1 && c.client.in_data() && matches!(c.server.status(), server::Status::Connected { .. }));
        assert_eq!(call.client.renegotiations(), 1);
        assert!(call.client.in_data(), "client at {}; notes {:?}", call.client.phase(), call.client.notes);
        call.carries(40_000);
    }

    #[test]
    fn says_k56_reads_the_offset_field() {
        assert!(says_k56(&info1a()));
        let mut plain = info1a();
        plain.frequency_offset = None;
        assert!(!says_k56(&plain));
        plain.frequency_offset = Some(0.18);
        assert!(says_k56(&plain));
        plain.frequency_offset = Some(0.04);
        assert!(!says_k56(&plain));
    }

    #[test]
    fn a_clean_line_connects_to_our_server_and_carries_data_both_ways() {
        let mut call = Call::new(Network::new(Law::Mu, FS).with_delay(0.010, FS).with_noise(1e-5));
        call.connect();
        let server::Status::Connected { downstream, upstream } = call.server.status() else { unreachable!() };
        println!("downstream {downstream}, upstream {upstream}, trained {:.1} dB, notes {:?}", call.client.rx.trained_snr_db(), call.client.notes);
        assert_eq!(call.client.status(), Status::Connected { downstream, upstream });
        assert!(downstream >= 48_000, "downstream {downstream}");
        assert_eq!(call.client.bad_frames, 0);
        call.carries(40_000);
    }

    /// The whole call: BinModem's server line, phase 2 and all, against
    /// the client's line, through a mu-law network.
    struct FullCall {
        net: Network,
        server: crate::v90::server::Line,
        client: Line,
        up: Vec<f64>,
        ticks: u64,
    }

    impl FullCall {
        fn new(net: Network) -> Self {
            Self { net, server: crate::v90::server::Line::k56(8000.0, 0.0), client: Line::new(FS), up: Vec::new(), ticks: 0 }
        }

        fn tick(&mut self) {
            let to_server = self.net.up(&self.up);
            self.up.clear();
            let from_server = self.server.step(to_server);
            for x in self.net.down(from_server) {
                self.up.push(self.client.step(x));
            }
            self.ticks += 1;
        }

        fn connected(&self) -> Option<(u32, u32)> {
            let server = matches!(self.server.status(), crate::v90::startup::Status::Connected { .. });
            match self.client.status() {
                LineStatus::Connected { receive, transmit } if server && self.client.accepts_bits() && self.client.is_k56() => Some((receive, transmit)),
                _ => None,
            }
        }

        /// Run until connected at a downstream rate `until` allows.
        fn connect(&mut self, seconds: f64, until: impl Fn(u32) -> bool) -> u32 {
            let mut notes = Vec::new();
            for _ in 0..(seconds * 8000.0) as usize {
                self.tick();
                notes.extend(self.client.take_notes());
                if let Some((down, _)) = self.connected()
                    && until(down)
                {
                    println!("{notes:#?}");
                    return down;
                }
                if let LineStatus::Failed(why) = self.client.status() {
                    panic!("the client failed at {:.2} s: {why}; notes {notes:#?}", self.ticks as f64 / 8000.0);
                }
            }
            panic!("no connection at {:.2} s: server {:?}, client {:?} at {}; notes {notes:#?}", self.ticks as f64 / 8000.0, self.server.status(), self.client.status(), self.client.phase());
        }

        fn carries(&mut self, n: usize) {
            let mut x = 0x2468_ace1_3579_bdf1u64;
            let mut pattern = |n: usize| -> Vec<bool> {
                (0..n)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x & 1 == 1
                    })
                    .collect()
            };
            let (down, up) = (pattern(n), pattern(n));
            self.server.modem_mut().take_bits();
            self.client.take_bits();
            self.server.modem_mut().send_bits(&down);
            self.client.send_bits(&up);
            let (mut got_down, mut got_up) = (Vec::new(), Vec::new());
            for _ in 0..(3.0 * 8000.0) as usize {
                self.tick();
                got_down.extend(self.client.take_bits());
                got_up.extend(self.server.modem_mut().take_bits());
            }
            let find = |got: &[bool], sent: &[bool]| got.windows(sent.len()).any(|w| w == sent);
            assert!(find(&got_down, &down), "downstream data did not arrive whole ({} bits read)", got_down.len());
            assert!(find(&got_up, &up), "upstream data did not arrive whole ({} bits read)", got_up.len());
        }
    }

    fn quiet_line() -> Network {
        Network::new(Law::Mu, FS).with_delay(0.020, FS).with_noise(1e-5)
    }

    /// Phase 2 and all, then a renegotiation this end asks for: down to
    /// 44000, and data whole both ways at each rate.
    #[test]
    fn the_client_renegotiates_and_carries_data_at_the_new_rate() {
        let mut call = FullCall::new(quiet_line());
        let first = call.connect(40.0, |_| true);
        assert!(first >= 52_000, "first {first}");
        call.client.k56_mut().unwrap().set_automatic(false);
        call.carries(20_000);
        assert!(call.client.renegotiate(6));
        let again = call.connect(15.0, |down| down == 44_000);
        assert_eq!(again, 44_000);
        assert_eq!(call.client.renegotiations(), 1);
        call.carries(20_000);
    }

    /// A retrain this end starts: tone B, phase 2 again, the whole training,
    /// and data again.
    #[test]
    fn the_client_retrains_and_connects_again() {
        let mut call = FullCall::new(quiet_line());
        call.connect(40.0, |_| true);
        call.client.k56_mut().unwrap().set_automatic(false);
        assert!(call.client.retrain());
        // Out of data mode first, then back.
        for _ in 0..8000 {
            call.tick();
        }
        assert!(call.connected().is_none(), "still in data a second after the retrain");
        call.connect(40.0, |_| true);
        assert_eq!(call.client.retrains(), 1);
        call.carries(20_000);
    }

    /// Noise that rises after the start-up: the client goes down a rate of
    /// its own accord, and the data still arrives.
    #[test]
    fn rising_noise_moves_the_client_down() {
        let net = quiet_line().with_rising_noise(25.0, 10.0, 4e-4);
        let mut call = FullCall::new(net);
        let first = call.connect(40.0, |_| true);
        let lower = call.connect(40.0, |down| down < first);
        assert!(lower < first);
        assert!(call.client.renegotiations() >= 1);
    }

}

