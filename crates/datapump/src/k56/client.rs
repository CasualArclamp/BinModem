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
//! What it does not do yet: measure a digital pad or robbed bits (the J24
//! says none), start a renegotiation or a retrain, or take part in one the
//! server starts. A line with a pad or robbed bits gets data errors.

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

/// MP and MP' are 704 symbols, E 12 in the first phase 4: data mode starts
/// 1420 symbols after MP's first ("Phase 4", "Data start").
const MP_TO_DATA: u64 = (2 * train::MP + train::E_BITS / 2) as u64;
/// An MP is 88 bits, 44 symbols at two bits.
const MP_SYMBOLS: u64 = 44;

/// TRN in phase 3 up: D-Modem's own client sends 2048 ("Upstream and J24").
const PHASE3_TRN: usize = 2048;
/// TRN in phase 4 up, at 16 points.
const PHASE4_TRN: usize = 512;

/// How far apart the nearest two levels of a rate have to stand, in the
/// noise's standard deviations, for the rate to be asked for: as x2's.
const MARGIN: f64 = 6.0;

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
                    return self.differential(Size::Sixteen);
                }
                Up::E => {
                    if self.queue.is_empty() {
                        if self.encoder.is_none() {
                            return self.differential(Size::Sixteen);
                        }
                        self.start(Up::Data);
                        continue;
                    }
                    return self.differential(Size::Sixteen);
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
        }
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
        if self.status == Status::Running && self.now as f64 > STARTUP * self.fs && !self.in_data() {
            self.fail("the K56flex start-up did not finish");
        }
        if self.status == Status::Running && self.in_data() {
            self.status = Status::Connected { downstream: self.downstream, upstream: self.upstream };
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
                self.top_up(n);
                let Some(r2) = self.r2 else { return };
                let trn2a = r2 + train::R as u64;
                if n == trn2a {
                    self.settle_rate();
                    self.note(format!("TRN2A: J' and phase 4 up, asking for {} bit/s", encoder::rate_of(self.index)));
                    self.up.trn2a = true;
                }
                if n + 1 == self.trn2b {
                    // From TRN2B on, two scrambled bits a symbol in the
                    // magnitude; the descrambler is in step after 23.
                    let levels = pad2_levels(0);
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
                }
            }
            Down::Data => {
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
        let levels = &train::PAD2[0];
        let pick = (0..4).min_by(|&a, &b| {
            let d = |i: usize| (value.abs() - super::level(levels[i] | 0x80)).abs();
            d(a).total_cmp(&d(b))
        });
        let bits = pick.unwrap_or(0);
        for i in 0..2 {
            let bit = self.descrambler.descramble(bits >> i & 1 == 1);
            if let Some(Found::Mp(mp)) = self.finder.feed(bit) {
                self.heard_mp(n, mp);
            }
        }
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
        let grid = |start: u64| (start - TRN1B_FROM + MP_TO_DATA).is_multiple_of(train::GRID);
        // The finder has its MP before the fill bits at the end of it, so
        // the MP may end a symbol or two after `n`; the grid's places are 24
        // apart, which leaves only one.
        let candidates = (1..=6u64).flat_map(|k| (0..4).map(move |d| n + 1 + d - k * MP_SYMBOLS));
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
            start + MP_TO_DATA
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
        self.data_from = Some(start + MP_TO_DATA);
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
        let constellation = LEVELS[0][self.index];
        let codes: [Code; FRAME] = std::array::from_fn(|i| nearest_code(constellation, values[i]));
        let Some(decoder) = self.decoder.as_mut() else { return };
        self.frames += 1;
        match decoder.frame(&codes) {
            Some(bits) if self.frames > B1_FRAMES => self.received.extend(bits),
            Some(_) => {}
            None => self.bad_frames += 1,
        }
    }

    /// The fastest rate whose levels stand clear of the noise TRN1A left.
    fn choose_index(&self) -> usize {
        let sigma = super::level(train::LEVEL | 0x80) * 10f64.powf(-self.snr_db / 20.0);
        (0..=self.most).rev().find(|&i| least_gap(i) / 2.0 >= MARGIN * sigma).unwrap_or(0)
    }

    /// Before our MP goes: the rate to ask for.
    fn settle_rate(&mut self) {
        self.index = self.choose_index();
        self.up.mp.answer_to_call = self.index as u8 + 1;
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

/// The narrowest gap between two levels of rate `index`, the smallest's two
/// signs included.
fn least_gap(index: usize) -> f64 {
    let mut levels = data_levels(index);
    levels.sort_by(f64::total_cmp);
    levels.windows(2).map(|w| w[1] - w[0]).fold(f64::INFINITY, f64::min)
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
    k56: Option<Modem>,
    round_trip: Option<f64>,
    most: usize,
}

impl Line {
    pub fn new(fs: f64) -> Self {
        Self {
            fs,
            v34: Some(v34::Modem::with_phase2(phase2::Modem::calling_k56(fs), fs)),
            k56: None,
            round_trip: None,
            most: super::server::TOP,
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
        self.k56.as_mut().map(Modem::take_notes).unwrap_or_default()
    }

    /// One line sample in, one out.
    pub fn step(&mut self, input: f64) -> f64 {
        if let Some(k56) = self.k56.as_mut() {
            return k56.step(input);
        }
        let Some(v34) = self.v34.as_mut() else { return 0.0 };
        let out = v34.step(input);
        if let Some(info1a) = v34.phase2().info1a().filter(says_k56) {
            // INFO1a said K56flex: no V.34 phase 3. The server's PCM is next.
            self.round_trip = v34.phase2().round_trip();
            let mut k56 = Modem::new(self.fs, &info1a);
            k56.set_most(self.most);
            k56.note(format!(
                "INFO1a said K56flex; the upstream at {} baud",
                match info1a.call_to_answer {
                    SymbolRate::S3200 => "3200",
                    _ => "another rate than 3200",
                }
            ));
            self.k56 = Some(k56);
            self.v34 = None;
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
        let mut client = Modem::new(8000.0, &info1a());
        let mut bits = Vec::new();
        for &x in samples.iter().skip((from * 8000.0) as usize) {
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
        assert!(client.server_mp.is_some(), "no MP read");
        assert!(client.frames > 1000, "too little data mode");
        assert_eq!(client.bad_frames, 0);
        assert!(flags > 50);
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
}
