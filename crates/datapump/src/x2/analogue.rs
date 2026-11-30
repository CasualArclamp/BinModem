//! The x2 client on an analogue line: what dials an x2 server over a sound
//! card or a SIP call, as [`crate::v90::analogue`] dials a V.90 one.
//!
//! The server's octets reach this end through a codec, a loop and whatever
//! resamples the call, so they arrive as a waveform. The downstream receiver
//! is V.90's ([`crate::v90::pcm`]): it hunts for x2's preamble instead of
//! Sd, trains its equaliser and clock on x2's TRN, which is known from its
//! first symbol, and from there decides each symbol among the levels the
//! server can be sending in it. What the decisions mean is the same as for
//! the simulated client ([`super::client`]): the script's fixed segments by
//! their place, counted from TRN's first symbol, then frames of six octets
//! through [`super::map::Mapper`].
//!
//! ```text
//! client  [V.34 phase 2 to L1] marker  S S' PP TRN J ... J (quiet)  S S' TRN(4,16) MP ... MP' E B1 data
//! server  [V.34 phase 2 to L1]         (silent)  lead pre TRN Jwords ones align sync ... record ... start data
//! ```
//!
//! Upstream is the simulated client's: V.34's S, S-bar, PP and TRN, J, then
//! MP until the server's record is in, MP', E and V.34 data at 3200 baud with
//! expanded shaping, 64 states and non-linear encoding (x2-facts,
//! "Upstream"). The rate index it asks for comes from how far apart the
//! levels of each index stand against the noise training measured.
//!
//! The facts are libv90modem's (`docs/history/x2-facts.md`), as for the rest
//! of [`super`]; no code of it, of D-Modem or of courier-emu is used.

use std::collections::VecDeque;


use super::bank::{Bank, FRAME, List};
use super::client::{self, MARKER_AFTER_PROBE, Up, Upstream};
use super::map::Mapper;
use super::record;
use super::script::{ALIGNMENT, ONES_LEVEL, TRN_LEVEL};
use crate::v32::{Mode, Scrambler};
use crate::v34::dpsk;
use crate::v34::info::{SymbolRate, X2Marker};
use crate::v34::phase2::Role;
use crate::v34::qam::{Band, Transmitter};
use crate::v34::signals::Size;
use crate::v34::startup as v34;
use crate::v90::pcm::{self, Heard, Slicer};
use crate::v90::ucode::{self, Law};

/// The script's segments, as the client counts them: octet n of the
/// server's script from the preamble's first. TRN's first symbol is n =
/// [`client::PRE`].
const J_FROM: usize = client::PRE + client::TRN;
const ONES_FROM: usize = J_FROM + client::JW;
const ALIGN_FROM: usize = ONES_FROM + client::ONES;
const FRAMES_FROM: usize = ALIGN_FROM + client::ALIGN;

/// x2-facts, "Phase 3 script": the J words, 12 bits each, low-order first.
const J_WORD: u16 = 0x09b0;
const J_LAST: u16 = 0x099f;

/// The start-up's time limit from the marker, as the server's.
const STARTUP: f64 = 25.0;

/// How far the nearest two levels of a rate have to stand apart, in the
/// noise's standard deviations, for the rate to be asked for: half the gap
/// is the decision's margin, and six of them leave about one error in 10^9
/// symbols on Gaussian noise.
const MARGIN: f64 = 6.0;

/// The marker a Courier sends: the high carrier, the PCM index, 3200 baud.
pub const MARKER: u8 = 0x4d;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    /// In data mode: the payload rates, downstream and upstream, in bit/s.
    Connected { downstream: u32, upstream: u32 },
    Failed(&'static str),
}

/// How the client reads the downstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Down {
    /// Training, and the script's fixed segments.
    Script,
    /// Frames in levels A: sync and the records.
    LevelsA,
    /// Frames in the data levels: the start's, then data.
    Data(usize),
    /// A rate change, from the marker's first frame.
    Change(usize),
}

/// The x2 client from the end of phase 2 on, at the line's rate.
#[derive(Debug, Clone)]
pub struct Modem {
    fs: f64,
    now: u64,
    status: Status,
    rx: pcm::Receiver,
    tx: Transmitter,
    upstream: Upstream,
    down: Down,
    /// Added to a symbol's index to give its place in the script, once the
    /// J words have said where TRN really began.
    shift: i64,
    descrambler: Scrambler,
    jbits: VecDeque<bool>,
    j_ended: bool,
    mapper: Mapper,
    bank: &'static Bank,
    values: [f64; FRAME],
    at: usize,
    window: VecDeque<bool>,
    received: Vec<bool>,
    /// The highest rate index this end will ask for.
    most: u8,
    /// The last two downstream symbols, for a scope.
    last: [f64; 2],
    heard_any: bool,
    /// Server records read.
    pub records_heard: usize,
    /// Frames that could not be read in the levels they were expected in.
    pub bad_frames: usize,
}

impl Modem {
    /// After the marker: the high carrier at 3200 baud, as a Courier's.
    pub fn new(fs: f64) -> Self {
        let band = Band::new(SymbolRate::S3200, true);
        let mut upstream = Upstream::new();
        upstream.then(&[Up::S, Up::SBar, Up::Pp, Up::Trn(client::PHASE3_TRN, Size::Four), Up::J]);
        let mut rx = pcm::Receiver::new(Law::Mu, fs);
        rx.hunt_x2(ucode_of(TRN_LEVEL));
        Self {
            fs,
            now: 0,
            status: Status::Running,
            rx,
            tx: Transmitter::new(band, 0, 0, fs),
            upstream,
            down: Down::Script,
            shift: 0,
            descrambler: Scrambler::new(Mode::Call),
            jbits: VecDeque::with_capacity(24),
            j_ended: false,
            mapper: Mapper::levels_a(),
            bank: Bank::get(1, 0).expect("index 1 has a bank"),
            values: [0.0; FRAME],
            at: 0,
            window: VecDeque::new(),
            received: Vec::new(),
            most: 15,
            last: [0.0; 2],
            heard_any: false,
            records_heard: 0,
            bad_frames: 0,
        }
    }

    /// Ask for no rate index above `most` (1 to 15).
    pub fn set_most(&mut self, most: u8) {
        self.most = most.clamp(1, 15);
    }

    pub fn status(&self) -> Status {
        self.status
    }

    /// The levels the downstream is read against now.
    fn levels_now(&self) -> &Bank {
        match self.down {
            Down::Data(_) | Down::Change(_) => self.bank,
            Down::Script | Down::LevelsA => &Bank::LEVELS_A,
        }
    }

    /// The last two downstream symbols, each against the one after it, for a
    /// scope, as V.90's `pair`. Scaled so the loudest level in use is one.
    pub fn pair(&self) -> Option<(f64, f64)> {
        let bank = self.levels_now();
        let loudest = [&bank.first, &bank.rest]
            .iter()
            .flat_map(|list| list.recv.iter())
            .map(|&o| level_of(o | 0x80))
            .fold(0.0, f64::max)
            .max(1e-6);
        self.heard_any.then(|| (self.last[0] / loudest, self.last[1] / loudest))
    }

    /// Signed levels in the larger of the lists being read, for a scope's
    /// legend.
    pub fn points(&self) -> usize {
        let bank = self.levels_now();
        2 * bank.first.len().max(bank.rest.len())
    }

    pub fn phase(&self) -> &'static str {
        match self.down {
            _ if matches!(self.status, Status::Failed(_)) => "x2 finished",
            Down::Script if !self.rx.is_trained() => "x2 phase 3: training",
            Down::Script => "x2 phase 3: the server's training",
            Down::LevelsA => "x2 phase 4",
            Down::Change(_) => "x2 rate change",
            Down::Data(_) => "x2 data",
        }
    }

    pub fn receiver(&self) -> &pcm::Receiver {
        &self.rx
    }

    /// The bank the downstream is read in.
    pub fn bank(&self) -> &'static Bank {
        self.bank
    }

    /// The rate index asked for.
    pub fn index(&self) -> u8 {
        self.upstream.index
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        self.upstream.data.extend(bits.iter().copied());
    }

    /// Data waiting to go, less what the next mapping frame takes at once,
    /// as V.34's pump counts it: a mapping frame's bits go into the encoder
    /// together, and a frame made up with idle ones is an abort in the middle
    /// of an HDLC frame.
    pub fn pending_bits(&self) -> usize {
        let frame = self.upstream.encoder.as_ref().map_or(0, |e| e.params().framing.b);
        self.upstream.data.len().saturating_sub(frame)
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.received)
    }

    /// Whether data is moving both ways.
    pub fn in_data(&self) -> bool {
        self.upstream.up == Up::Data && matches!(self.down, Down::Data(n) if n > client::START)
    }

    /// Ask for rate `index`: S, S-bar, TRN and an MP on four points.
    pub fn change_rate(&mut self, index: u8) {
        let u = &mut self.upstream;
        u.index = index.clamp(1, 15);
        u.acked = false;
        u.encoder = None;
        u.then(&[Up::S, Up::SBar, Up::Trn(client::CHANGE_TRN, Size::Four), Up::Records(Size::Four)]);
    }

    fn fail(&mut self, why: &'static str) {
        if !matches!(self.status, Status::Failed(_)) {
            self.status = Status::Failed(why);
            self.upstream.then(&[]);
            self.rx.idle();
        }
    }

    /// One line sample in, one out.
    pub fn step(&mut self, input: f64) -> f64 {
        self.now += 1;
        self.rx.feed(input);
        while let Some(heard) = self.rx.heard() {
            match heard {
                Heard::Reversal { .. } => {
                    // The preamble: quiet until the server's J words, as a
                    // Courier is ("J ... (quiet)").
                    if self.upstream.up == Up::J {
                        self.upstream.start(Up::Silence);
                    }
                }
                Heard::Untrained => self.fail("the server's TRN did not train this end"),
                Heard::Symbol(symbol) => self.symbol(symbol),
                _ => {}
            }
        }
        if self.status == Status::Running && self.now as f64 > STARTUP * self.fs && !self.in_data() {
            self.fail("the x2 start-up did not finish");
        }
        if self.status == Status::Running && self.in_data() {
            let upstream = self.upstream.encoder.as_ref().map_or(0, |e| e.params().framing.primary);
            self.status = Status::Connected { downstream: self.bank.rate(), upstream };
        }
        if let Status::Connected { downstream, .. } = self.status
            && downstream != self.bank.rate()
            && self.in_data()
        {
            let upstream = self.upstream.encoder.as_ref().map_or(0, |e| e.params().framing.primary);
            self.status = Status::Connected { downstream: self.bank.rate(), upstream };
        }
        let upstream = &mut self.upstream;
        self.tx.next_sample(|| upstream.symbol())
    }

    /// The script position of a symbol.
    fn place(&self, symbol: &pcm::Symbol) -> Option<usize> {
        usize::try_from(symbol.index as i64 + self.shift).ok().map(|k| k + client::PRE)
    }

    fn symbol(&mut self, symbol: pcm::Symbol) {
        self.last = [self.last[1], symbol.value];
        self.heard_any = true;
        let Some(n) = self.place(&symbol) else { return };
        if n < ALIGN_FROM {
            self.script_symbol(n, &symbol);
            return;
        }
        if n < FRAMES_FROM {
            if n == ALIGN_FROM {
                // The alignment is known: learn from it, octet for octet.
                let levels: Vec<f64> = (ALIGN_FROM..FRAMES_FROM)
                    .map(|m| {
                        let k = m - ALIGN_FROM;
                        let (f, i) = (k / FRAME, k % FRAME);
                        level_of(ALIGNMENT[(i + f) % FRAME])
                    })
                    .collect();
                self.rx.expect_from(symbol.raw + 1, levels.into_iter().skip(1));
            }
            if n + 1 == FRAMES_FROM {
                self.down = Down::LevelsA;
                self.mapper = Mapper::levels_a();
                self.at = 0;
                self.slice(&Bank::LEVELS_A);
            }
            return;
        }
        let position = (n - FRAMES_FROM) % FRAME;
        if position != self.at {
            // A frame boundary the receiver moved: start the frame again.
            self.at = position;
        }
        self.values[self.at] = symbol.value;
        self.at += 1;
        if self.at == FRAME {
            self.at = 0;
            let values = self.values;
            self.frame(values);
        }
    }

    fn script_symbol(&mut self, n: usize, symbol: &pcm::Symbol) {
        if n < client::PRE {
            return;
        }
        // One scrambled bit a symbol: negative for a 1.
        let bit = self.descrambler.descramble(!symbol.positive());
        if n >= J_FROM && !self.j_ended {
            if self.jbits.len() == 24 {
                self.jbits.pop_front();
            }
            self.jbits.push_back(bit);
            let word = |bits: &mut dyn Iterator<Item = &bool>| (0..12).fold(0u16, |w, i| w | u16::from(*bits.next().unwrap_or(&false)) << i);
            if self.jbits.len() == 24 {
                let mut it = self.jbits.iter();
                let (a, b) = (word(&mut it), word(&mut it));
                if a == J_WORD && b == J_LAST {
                    // The last J word ends here: everything from here is
                    // counted from it.
                    self.shift += (ONES_FROM - 1) as i64 - n as i64;
                    self.end_of_j();
                    return;
                }
            }
            if n >= ONES_FROM + 24 {
                // Not found where it should be: take TRN's count.
                self.end_of_j();
            }
        }
    }

    /// The J words are over: phase 4 upstream, and the ones' level down.
    fn end_of_j(&mut self) {
        self.j_ended = true;
        self.rx.set_slicer(Slicer::Binary(level_of(ONES_LEVEL)));
        self.upstream.index = self.choose_index();
        self.bank = Bank::get(self.upstream.index, 0).unwrap_or(self.bank);
        self.upstream.then(&[
            Up::S,
            Up::SBar,
            Up::Trn(client::PHASE4_TRN4, Size::Four),
            Up::Trn(client::PHASE4_TRN16, Size::Sixteen),
            Up::Records(Size::Sixteen),
        ]);
    }

    /// The fastest rate index whose levels stand clear of the noise TRN
    /// left.
    fn choose_index(&self) -> u8 {
        let sigma = ucode::level(Law::Mu, ucode_of(TRN_LEVEL)) * 10f64.powf(-self.rx.snr_db() / 20.0);
        (1..=self.most)
            .rev()
            .find(|&n| Bank::get(n, 0).is_some_and(|b| least_gap(b) / 2.0 >= MARGIN * sigma))
            .unwrap_or(1)
    }

    /// What the loops decide against: each position's levels, either sign.
    fn slice(&mut self, bank: &Bank) {
        let levels: [Vec<f64>; FRAME] = std::array::from_fn(|i| signed_levels(bank.list(i)));
        self.rx.set_slicer(Slicer::Levels(Box::new(levels)));
    }

    fn frame(&mut self, values: [f64; FRAME]) {
        match self.down {
            Down::LevelsA => {
                let octets = decide(&values, &Bank::LEVELS_A);
                if let Some(bits) = self.mapper.clone().unframe(&octets.0) {
                    if self.upstream.acked {
                        // The start's first frame may be the last in levels
                        // A or the first in the data levels: the nearer.
                        let data = decide(&values, self.bank);
                        if data.1 < octets.1 && self.data_levels_fit(&data.0) {
                            self.enter_data(data.0);
                            return;
                        }
                    }
                    self.mapper.unframe(&octets.0);
                    self.read_records(bits);
                } else if self.upstream.acked {
                    let data = decide(&values, self.bank);
                    self.enter_data(data.0);
                } else {
                    self.bad_frames += 1;
                }
            }
            Down::Data(n) => {
                let octets = decide(&values, self.bank);
                if self.is_marker(&octets.0) {
                    self.down = Down::Change(1);
                    return;
                }
                self.data_frame(n, octets.0);
            }
            Down::Change(k) => self.change_frame(k, values),
            Down::Script => {}
        }
    }

    fn data_levels_fit(&self, octets: &[u8; FRAME]) -> bool {
        let mut mapper = self.mapper.clone();
        mapper.switch_to(self.bank);
        mapper.unframe(octets).is_some()
    }

    fn enter_data(&mut self, octets: [u8; FRAME]) {
        self.mapper.switch_to(self.bank);
        let bank = self.bank;
        self.slice(bank);
        self.data_frame(0, octets);
    }

    fn is_marker(&self, octets: &[u8; FRAME]) -> bool {
        (0..FRAME).all(|i| octets[i] | 0x80 == self.bank.list(i).recv[0] && (octets[i] & 0x80 != 0) == (i < 3))
    }

    fn read_records(&mut self, bits: Vec<bool>) {
        for b in bits {
            let b = self.descrambler.descramble(b);
            self.window.push_back(b);
            if self.window.len() > record::bits(3) {
                self.window.pop_front();
            }
            if self.window.len() == record::bits(3) {
                let w: Vec<bool> = self.window.iter().copied().collect();
                if record::parse(&w, 3).is_some() {
                    self.records_heard += 1;
                    self.window.clear();
                    self.upstream.acked = true;
                }
            }
        }
    }

    fn data_frame(&mut self, n: usize, octets: [u8; FRAME]) {
        self.down = Down::Data(n + 1);
        let Some(bits) = self.mapper.unframe(&octets) else {
            self.bad_frames += 1;
            return;
        };
        let bits: Vec<bool> = bits.into_iter().map(|b| self.descrambler.descramble(b)).collect();
        if n >= client::START {
            self.received.extend(bits);
        }
    }

    /// A rate change, from the marker: 9 frames of it, 172 of records and one
    /// of ones in index 1's levels, 681 of ones in the new, then data
    /// (x2-facts, "Rate change").
    fn change_frame(&mut self, k: usize, values: [f64; FRAME]) {
        self.down = Down::Change(k + 1);
        if k < 9 {
            if k == 8 {
                self.descrambler.reset();
                let first = Bank::get(1, 0).expect("index 1 has a bank");
                self.mapper = Mapper::data(first);
                self.slice(first);
                self.bank = Bank::get(self.upstream.index, 0).unwrap_or(first);
            }
            return;
        }
        let j = k - 9;
        if j == 173 {
            self.mapper.switch_to(self.bank);
            let bank = self.bank;
            self.slice(bank);
            let octets = decide(&values, bank);
            self.data_frame(0, octets.0);
            return;
        }
        let octets = decide(&values, self.mapper.bank());
        let Some(bits) = self.mapper.unframe(&octets.0) else {
            self.bad_frames += 1;
            return;
        };
        if j < 172 {
            self.read_records(bits);
        } else {
            for b in bits {
                self.descrambler.descramble(b);
            }
        }
    }
}

/// The Ucode of a mu-law octet.
fn ucode_of(octet: u8) -> u8 {
    ucode::from_octet(Law::Mu, octet).0
}

/// An octet's level, in [`ucode::level`]'s scale, signed.
fn level_of(octet: u8) -> f64 {
    let (u, negative) = ucode::from_octet(Law::Mu, octet);
    let level = ucode::level(Law::Mu, u);
    if negative { -level } else { level }
}

/// A position's levels, either sign.
fn signed_levels(list: &List) -> Vec<f64> {
    list.recv.iter().flat_map(|&o| [level_of(o | 0x80), -level_of(o | 0x80)]).collect()
}

/// The narrowest gap between two levels any position of `bank` may carry,
/// the smallest's two signs included.
fn least_gap(bank: &Bank) -> f64 {
    (0..FRAME)
        .map(|i| {
            let mut levels = signed_levels(bank.list(i));
            levels.sort_by(f64::total_cmp);
            levels.windows(2).map(|w| w[1] - w[0]).fold(f64::INFINITY, f64::min)
        })
        .fold(f64::INFINITY, f64::min)
}

/// Each position's nearest octet in `bank`, and the squared distance summed.
fn decide(values: &[f64; FRAME], bank: &Bank) -> ([u8; FRAME], f64) {
    let mut octets = [0u8; FRAME];
    let mut error = 0.0;
    for (i, &v) in values.iter().enumerate() {
        let mut best = (f64::INFINITY, 0u8);
        for &o in bank.list(i).recv {
            let level = level_of(o | 0x80);
            for (candidate, octet) in [(level, o | 0x80), (-level, o & 0x7f)] {
                let d = (v - candidate).powi(2);
                if d < best.0 {
                    best = (d, octet);
                }
            }
        }
        octets[i] = best.1;
        error += best.0;
    }
    (octets, error)
}

/// Where a [`Line`] is, whichever of x2 and V.34 the call came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineStatus {
    Running,
    /// Rates in bit/s: what this end receives and what it sends.
    Connected { receive: u32, transmit: u32 },
    Retraining,
    Failed(&'static str),
}

/// The x2 client from the end of V.8: V.34's call modem through phase 2,
/// and x2 from the marker on if the server's INFO0a says it is an x2 server.
/// Anything else is a V.34 call to the end.
#[derive(Debug, Clone)]
pub struct Line {
    fs: f64,
    now: u64,
    v34: Option<v34::Modem>,
    marker: dpsk::Transmitter,
    probe_at: Option<u64>,
    sent: bool,
    quiet: u64,
    x2: Option<Modem>,
    most: u8,
}

impl Line {
    pub fn new(fs: f64) -> Self {
        Self {
            fs,
            now: 0,
            v34: Some(v34::Modem::new(Role::Call, fs)),
            marker: dpsk::Transmitter::new(dpsk::Side::Call, fs),
            probe_at: None,
            sent: false,
            quiet: 0,
            x2: None,
            most: 15,
        }
    }

    /// Ask for no rate index above `most`.
    pub fn set_most(&mut self, most: u8) {
        self.most = most;
        if let Some(x2) = self.x2.as_mut() {
            x2.set_most(most);
        }
    }

    /// V.34's modem, while the call is V.34's.
    pub fn v34(&self) -> Option<&v34::Modem> {
        self.v34.as_ref()
    }

    pub fn v34_mut(&mut self) -> Option<&mut v34::Modem> {
        self.v34.as_mut()
    }

    /// The x2 client, once the call is x2's.
    pub fn x2(&self) -> Option<&Modem> {
        self.x2.as_ref()
    }

    pub fn x2_mut(&mut self) -> Option<&mut Modem> {
        self.x2.as_mut()
    }

    /// Whether the call is x2's, or is going to be.
    pub fn is_x2(&self) -> bool {
        self.x2.is_some() || self.probe_at.is_some()
    }

    /// Whether the server's INFO0a showed x2: bit 23 alone of 21:23
    /// (`max_sr_diff` 4) and CME, bit 24 (x2-facts, "Phase 2 marker").
    fn server_is_x2(&self) -> bool {
        self.v34
            .as_ref()
            .and_then(|m| m.phase2().far_capabilities())
            .is_some_and(|far| far.asymmetry == 4 && far.cme)
    }

    /// Where the call is, x2's or V.34's.
    pub fn status(&self) -> LineStatus {
        if let Some(x2) = self.x2.as_ref() {
            return match x2.status() {
                Status::Running => LineStatus::Running,
                Status::Connected { downstream, upstream } => LineStatus::Connected { receive: downstream, transmit: upstream },
                Status::Failed(why) => LineStatus::Failed(why),
            };
        }
        match self.v34.as_ref().map(v34::Modem::status) {
            _ if self.probe_at.is_some() => LineStatus::Running,
            Some(v34::Status::Running) => LineStatus::Running,
            Some(v34::Status::Connected { receive, transmit }) => LineStatus::Connected { receive, transmit },
            Some(v34::Status::Retraining) => LineStatus::Retraining,
            Some(v34::Status::Failed(why)) => LineStatus::Failed(why),
            Some(v34::Status::Done | v34::Status::ClearedDown) | None => LineStatus::Failed("the call is over"),
        }
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        match (self.x2.as_mut(), self.v34.as_mut()) {
            (Some(x2), _) => x2.take_bits(),
            (None, Some(v34)) => v34.take_bits(),
            _ => Vec::new(),
        }
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        match (self.x2.as_mut(), self.v34.as_mut()) {
            (Some(x2), _) => x2.send_bits(bits),
            (None, Some(v34)) => v34.send_bits(bits),
            _ => {}
        }
    }

    pub fn pending_bits(&self) -> usize {
        match (self.x2.as_ref(), self.v34.as_ref()) {
            (Some(x2), _) => x2.pending_bits(),
            (None, Some(v34)) => v34.pending_bits(),
            _ => 0,
        }
    }

    pub fn accepts_bits(&self) -> bool {
        match (self.x2.as_ref(), self.v34.as_ref()) {
            (Some(x2), _) => x2.in_data(),
            (None, Some(v34)) => v34.accepts_bits(),
            _ => false,
        }
    }

    /// Whether the far end is still there.
    pub fn carrier(&self) -> bool {
        match (self.x2.as_ref(), self.v34.as_ref()) {
            (Some(x2), _) => !matches!(x2.status(), Status::Failed(_)),
            (None, Some(v34)) => v34.carrier(),
            _ => false,
        }
    }

    pub fn round_trip(&self) -> Option<f64> {
        self.v34.as_ref().and_then(|m| m.phase2().round_trip())
    }

    pub fn phase(&self) -> &'static str {
        match (&self.x2, &self.v34) {
            (Some(x2), _) => x2.phase(),
            (None, Some(_)) if self.probe_at.is_some() => "x2 marker",
            (None, Some(m)) => m.phase(),
            (None, None) => "x2 finished",
        }
    }

    /// One line sample in, one out.
    pub fn step(&mut self, input: f64) -> f64 {
        self.now += 1;
        if let Some(x2) = self.x2.as_mut() {
            return x2.step(input);
        }
        if self.probe_at.is_none() {
            let Some(v34) = self.v34.as_mut() else { return 0.0 };
            let out = v34.step(input);
            if v34.phase2().phase() == "V.34 reading the probe" && self.server_is_x2() {
                self.probe_at = Some(self.now);
            } else {
                return out;
            }
        }
        let at = self.probe_at.unwrap_or(self.now);
        if !self.sent && self.now >= at + (MARKER_AFTER_PROBE * self.fs) as u64 {
            // The marker in place of L1, L2 and INFO1c: two ones of lead,
            // then one frame of it.
            let mut bits = vec![true, true];
            bits.extend(X2Marker::from_body(MARKER).to_bits());
            self.marker.send(&bits);
            self.marker.silence();
            self.sent = true;
        }
        if !self.sent {
            // Quiet once the server's L1 is in: no L1, L2 or tone of our own.
            return 0.0;
        }
        if self.marker.is_sending() {
            return self.marker.next_sample();
        }
        self.quiet += 1;
        if self.quiet >= (0.075 * self.fs) as u64 {
            self.v34 = None;
            let mut x2 = Modem::new(self.fs);
            x2.set_most(self.most);
            self.x2 = Some(x2);
        }
        0.0
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::v90::network::Network;
    use crate::x2::server::{self, Settings};

    const FS: f64 = 16_000.0;

    struct Call {
        net: Network,
        server: server::Modem,
        client: Modem,
        up: Vec<f64>,
        ticks: u64,
    }

    impl Call {
        fn new(net: Network) -> Self {
            let marker = X2Marker::from_body(MARKER);
            Self { net, server: server::Modem::new(Settings { marker, round_trip: 0.03 }), client: Modem::new(FS), up: Vec::new(), ticks: 0 }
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
                    panic!("the server failed at {:.2} s in {}: {why}; client {:?} at {}", self.ticks as f64 / 8000.0, self.server.phase(), self.client.status(), self.client.phase());
                }
                if let Status::Failed(why) = self.client.status() {
                    panic!("the client failed at {:.2} s: {why}; server at {}", self.ticks as f64 / 8000.0, self.server.phase());
                }
            }
            false
        }
    }

    #[test]
    fn the_client_trains_on_x2s_trn_and_reads_the_script() {
        let mut call = Call::new(Network::new(Law::Mu, FS).with_delay(0.010, FS).with_noise(1e-5));
        call.run(8.0, |c| c.client.rx.is_trained() && c.client.j_ended);
        assert!(call.client.rx.is_trained());
        assert!(call.client.j_ended);
        assert_eq!(call.client.shift, 0, "TRN's count was off by {}", call.client.shift);
    }

    impl Call {
        fn connect(&mut self) {
            let ok = self.run(30.0, |c| matches!(c.server.status(), server::Status::Connected { .. }) && c.client.in_data());
            assert!(ok, "no connection: server {:?} at {}, client {:?} at {}, {} records, {} bad frames", self.server.status(), self.server.phase(), self.client.status(), self.client.phase(), self.client.records_heard, self.client.bad_frames);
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

    #[test]
    fn a_clean_line_connects_and_carries_data_both_ways() {
        let mut call = Call::new(Network::new(Law::Mu, FS).with_delay(0.010, FS).with_noise(1e-5));
        call.connect();
        let server::Status::Connected { downstream, upstream } = call.server.status() else { unreachable!() };
        println!("index {}, downstream {downstream}, upstream {upstream}, trained {:.1} dB", call.client.index(), call.client.rx.trained_snr_db());
        assert_eq!(call.client.status(), Status::Connected { downstream, upstream });
        assert!(downstream > 32_000, "downstream {downstream}");
        assert_eq!(call.client.bad_frames, 0);
        call.carries(40_000);
    }
}
