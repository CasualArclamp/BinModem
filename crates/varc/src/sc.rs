//! V.ARC/QAM and V.ARC/PCM: the single-carrier modes, at 16 000 baud.
//!
//! The multicarrier mode is the one that gets the most out of a line. These
//! are the ones that look like a modem: one carrier, one constellation, an
//! adaptive equaliser, sixteen thousand symbols a second where a V.34 sends
//! three thousand four hundred.
//!
//! **V.ARC/QAM** puts the carrier at 10.5 kHz, which with a root raised
//! cosine of 20% excess fills 900 Hz to 20.1 kHz: the whole of what a 48 kHz
//! converter passes cleanly. From two bits a symbol to twenty-four.
//!
//! **V.ARC/PCM** has no carrier at all. The symbols are levels, sent as they
//! are, one ladder of them from DC to 9.6 kHz: the same idea as a V.90
//! downstream, which is a sequence of PCM codewords, with a ladder of our
//! own choosing in place of G.711's. A sound card does not pass DC, so one
//! symbol in every eight gives up its sign to say whether the eight were
//! sent upside down, and they are sent whichever way up pulls the running
//! sum back towards nought: the spectral shaping of V.90 5.4.5 in its
//! simplest form.
//!
//! Both are the same machine, and the second is the first with the carrier
//! at nought and the quadrature axis left empty.
//!
//! A superframe is 4096 symbols, a quarter of a second or so:
//!
//! - a **sync word** of 128 known symbols, in four quarters. Which of the
//!   second and third quarters are sent inverted says which bit table the
//!   rest of the superframe uses. The receiver finds the word by
//!   correlation before it has an equaliser, and afterwards times itself by
//!   it: whether the word arrives early or late against the sample clock is
//!   measured *ahead* of the equaliser, where the equaliser cannot hide it;
//! - sixteen **groups** of 248 data symbols, which are blocks of
//!   Reed-Solomon codewords singly or a few together, as in the
//!   multicarrier mode.

use std::collections::VecDeque;
use std::f64::consts::TAU;

use dsp::{Complex, rrc_taps};

use crate::frame::Layout;
use crate::interp::{Interp, bessel_i0};
use crate::link::{Arrived, Bin, Health, POINTS_KEPT, Receiver, Sender, Table};
use crate::map::{BitReader, BitWriter, MAX_BITS, pam_level, pam_slice, qam_point, qam_slice};
use crate::cells::{self, Cells};
use crate::trellis::{self, Grid, Near};

/// Symbols a second.
pub const BAUD: f64 = 16_000.0;

/// The carrier of the QAM mode, in hertz.
const CARRIER: f64 = 10_500.0;

/// Excess bandwidth of the root raised cosine.
const ROLLOFF: f64 = 0.2;

/// Symbols the pulse runs either side of its centre.
///
/// Long, and not for the sake of the pulse. Bringing the QAM signal down
/// from its carrier leaves a second copy of it at twice the carrier, and at
/// 48 kHz that copy folds back to start 1.8 kHz above the top of the wanted
/// band. The receive filter is all that stands between the two, and a root
/// raised cosine cut off after a dozen symbols lets the copy through only
/// 40 dB down, which is a floor under everything. Twenty-four symbols under
/// a Kaiser window puts it past 80.
const HALF_SPAN: usize = 24;

/// The window's shape.
const PULSE_BETA: f64 = 8.0;

/// Symbols in a sync word, and in each of its quarters.
const SYNC: usize = 128;
const QUARTER: usize = SYNC / 4;

/// Data symbols in a group, and groups in a superframe.
const GROUP: usize = 248;
const GROUPS: usize = 16;

/// Symbols in a superframe.
const SUPER: usize = SYNC + GROUP * GROUPS;

/// Symbols that share one polarity flag in the baseband mode.
const DC_BLOCK: usize = 8;

/// Octets a block has to hold, as in the multicarrier mode.
const BLOCK_OCTETS: usize = 200;

/// The most bits a level of the baseband mode may carry: 65 536 levels.
///
/// That is the most a table may ask for and not something a line here has
/// borne. Each bit wants 6 dB, so sixteen want about 104 dB at the slicer;
/// this receiver's own floor on a line with no noise at all is some 63 dB,
/// which is ten bits, and a real converter is no better. It was twelve.
const MAX_PAM_BITS: u8 = 16;

const DEFAULT_PARITY: u8 = 32;
const LOADED_PARITY: u8 = 16;

/// Equaliser taps, a third of a symbol apart: twenty symbols either side.
const TAPS: usize = 121;
const CENTRE: usize = TAPS / 2;

/// Symbols of settling before the line is measured, at the least, and of
/// measuring.
const SETTLE: usize = 24_000;
const MEASURE: usize = 24_000;

/// Sync words in a row that have to arrive on time before the settling is
/// taken to be over, and what on time is, in samples at 48 kHz.
const QUIET_WORDS: usize = 4;
const QUIET: f64 = 0.04;

/// How far either side of where it is expected a sync word is looked for,
/// in thirds of a symbol.
const SEARCH: usize = 6;

/// How far below its usual power the signal under the equaliser is before
/// nothing is learnt from it. The power of forty symbols of data is within
/// a tenth or so of its mean, so this is passed now and then by nothing at
/// all, and all that costs is a symbol's adaptation.
const FADED: f64 = 0.8;

/// The level a transmitter sends at, RMS against full scale. One carrier
/// peaks far less than hundreds do, so this is higher than the multicarrier
/// mode's and still leaves the largest constellation's corners in hand.
pub const LEVEL: f64 = 0.2;

/// Sync words in the first run a slide is measured over, and in the
/// longest: one second and sixteen at 16 000 baud.
const SLIDE_FIRST: u32 = 16;
const SLIDE_LAST: u32 = 256;

/// As [`crate::dmt::GAP_DB`].
pub const GAP_DB: f64 = 8.0;

/// How many decibels a point of the trellis code's grid has to stand clear
/// of the noise, for each of the Reed-Solomon codes it is used with: the
/// lightest three of [`crate::link::CODES`], which are no code, two check
/// octets, and sixteen. `None` for the rest.
///
/// The code by itself reads a block of 248 symbols wrong once in a
/// thousand at 4 dB from the limit there is to what any code can carry,
/// and never in a thousand at 4.5 (`what_the_code_wants_of_a_line`). These
/// are that and two decibels in hand, less what sixteen check octets mend.
fn coded_gap_db(rate: Option<f64>) -> Option<f64> {
    match rate {
        Some(rate) if rate > 0.995 => Some(6.5),
        Some(rate) if rate > 0.97 => Some(5.5),
        None => Some(5.0),
        _ => None,
    }
}

/// The same for the low-density code of [`crate::ldpc`], which is used
/// with no Reed-Solomon code over it: a block that it does not read it
/// knows it has not read. It reads every block of two hundred at 2.2 dB
/// from the limit (`cells::tests::what_the_code_wants_of_a_line`), and
/// this is that and the same two decibels in hand.
const LDPC_GAP_DB: f64 = 4.2;

/// The fewest bits a frame of the low-density code is asked to carry:
/// thirteen a symbol. Below that a block of it is a long time on a slow
/// line, and the trellis code is what a narrow line has always had.
const LDPC_LEAST: u16 = 104;

/// Groups in a block of the low-density code: one codeword.
const LDPC_GROUPS: usize = cells::BLOCK / GROUP;

/// Which single-carrier mode, at what sample rate.
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    pub fs: f64,
    /// Samples a symbol.
    pub sps: usize,
    /// The carrier, or nought for the baseband mode.
    pub carrier: f64,
    /// Levels on one axis only: the baseband mode.
    pub real: bool,
    /// Which set of known symbols. See [`crate::dmt::Plan::coloured`].
    pub colour: u8,
    /// Excess bandwidth of the root raised cosine.
    pub rolloff: f64,
}

impl Shape {
    fn at(fs: f64, real: bool) -> Option<Self> {
        let sps = (fs / BAUD).round() as usize;
        // A whole number of samples a symbol, and a multiple of three so
        // that the equaliser's three samples a symbol are whole ones too.
        if sps == 0 || (fs - sps as f64 * BAUD).abs() > 1.0 || !sps.is_multiple_of(3) {
            return None;
        }
        Some(Self { fs, sps, carrier: if real { 0.0 } else { CARRIER }, real, colour: 0, rolloff: ROLLOFF })
    }

    /// V.ARC/QAM as it is built, at 48 kHz, with a carrier and an excess
    /// bandwidth of somebody's choosing: for a modulation that is run at a
    /// rate of its own and fitted to a line by [`crate::fit`]. `carrier`
    /// is in hertz at 48 kHz, where the baud is 16 000.
    pub fn fitted(carrier: f64, rolloff: f64) -> Self {
        Self { fs: 48_000.0, sps: 3, carrier, real: false, colour: 0, rolloff }
    }

    /// V.ARC/QAM at this sample rate, which has to be a multiple of 48 kHz.
    pub fn qam(fs: f64) -> Option<Self> {
        Self::at(fs, false)
    }

    /// V.ARC/PCM at this sample rate, which has to be a multiple of 48 kHz.
    pub fn pcm(fs: f64) -> Option<Self> {
        Self::at(fs, true)
    }

    pub fn coloured(mut self, colour: u8) -> Self {
        self.colour = colour;
        self
    }

    pub fn superframe(&self) -> f64 {
        SUPER as f64 / BAUD
    }

    pub fn default_table(&self) -> Table {
        // Half of each word is checks: the starting table has to carry the
        // first made-to-measure one over a line nothing is known about,
        // and a single carrier has no copies of anything to add together.
        let mut table = Table { parity: DEFAULT_PARITY, bits: vec![if self.real { 1 } else { 2 }] };
        let capacity = self.block(&table) * self.group_bits(self.bits_of(&table)) / 8;
        table.parity = crate::link::checks_for(0.5, capacity);
        table
    }

    fn max_bits(&self) -> u8 {
        if self.real { MAX_PAM_BITS } else { MAX_BITS }
    }

    fn bits_of(&self, table: &Table) -> u8 {
        table.bits.first().copied().unwrap_or(0).min(self.max_bits())
    }

    /// The data bits a frame of eight symbols carries, where `table` is
    /// one for the trellis code of [`crate::trellis`] and not for a bare
    /// grid. Such a table has two entries: whole bits a symbol, and
    /// eighths of a bit over.
    pub fn coded(&self, table: &Table) -> Option<u16> {
        if self.real || table.bits.len() != 2 {
            return None;
        }
        let frame = 8 * u16::from(table.bits[0]) + u16::from(table.bits[1] & 7);
        Some(frame.clamp(trellis::LEAST, trellis::MOST))
    }

    /// The same where `table` is one for the low-density code of
    /// [`crate::ldpc`]: a third entry says so.
    pub fn ldpc(&self, table: &Table) -> Option<u16> {
        if self.real || table.bits.len() != 3 || table.bits[2] != 1 {
            return None;
        }
        let frame = 8 * u16::from(table.bits[0]) + u16::from(table.bits[1] & 7);
        Some(frame.clamp(cells::LEAST, cells::MOST))
    }

    /// The table for the low-density code at `frame` data bits to eight
    /// symbols.
    pub fn ldpc_table(frame: u16, parity: u8) -> Table {
        Table { parity, bits: vec![(frame / 8) as u8, (frame % 8) as u8, 1] }
    }

    /// The table for the trellis code at `frame` data bits to eight
    /// symbols, with `parity` check octets a codeword.
    pub fn coded_table(frame: u16, parity: u8) -> Table {
        Table { parity, bits: vec![(frame / 8) as u8, (frame % 8) as u8] }
    }

    /// What a table carries, in eighths of a bit a symbol: for telling
    /// whether one table asks more of a line than another.
    fn weight(&self, table: &Table) -> u16 {
        self.coded(table).or(self.ldpc(table)).unwrap_or(8 * u16::from(self.bits_of(table)))
    }

    /// Bits a group carries with `table`, before what a coded block's last
    /// symbols give up.
    fn table_group_bits(&self, table: &Table) -> usize {
        match self.coded(table).or(self.ldpc(table)) {
            Some(frame) => GROUP / trellis::FRAME * usize::from(frame),
            None => self.group_bits(self.bits_of(table)),
        }
    }

    /// Bits a block carries with `table`.
    fn block_bits(&self, table: &Table) -> usize {
        if let Some(frame) = self.ldpc(table) {
            return Cells::block_bits(frame);
        }
        match self.coded(table) {
            Some(frame) => Grid::block_bits(frame, self.block(table) * GROUP),
            None => self.block(table) * self.group_bits(self.bits_of(table)),
        }
    }

    /// Bits a group carries with `bits` to the symbol.
    fn group_bits(&self, bits: u8) -> usize {
        if bits == 0 {
            0
        } else if self.real {
            // One sign in every eight is the polarity flag.
            GROUP / DC_BLOCK * (DC_BLOCK * usize::from(bits) - 1)
        } else {
            GROUP * usize::from(bits)
        }
    }

    /// Groups in each block sent with `table`.
    fn block(&self, table: &Table) -> usize {
        if self.ldpc(table).is_some() {
            return LDPC_GROUPS;
        }
        let per = self.table_group_bits(table);
        let mut groups = 1;
        while groups < GROUPS && groups * per / 8 < BLOCK_OCTETS {
            groups *= 2;
        }
        groups
    }

    pub fn layout(&self, table: &Table) -> Option<Layout> {
        Layout::new(self.block_bits(table) / 8, usize::from(table.parity))
    }

    /// Bits a second `table` carries on the line, coding and all.
    pub fn gross(&self, table: &Table) -> f64 {
        (GROUPS * self.table_group_bits(table)) as f64 / self.superframe()
    }

    /// Bits a second of frames `table` carries.
    pub fn net(&self, table: &Table) -> f64 {
        let blocks = GROUPS / self.block(table);
        self.layout(table).map_or(0.0, |l| (blocks * l.payload() * 8) as f64 / self.superframe())
    }

    /// The sync word for a mark.
    ///
    /// Four quarters, the second and third inverted or not by the mark's two
    /// bits and the fourth by both. Every mark's word is then made of the
    /// same four quarters, so whatever one word's own symbols do to the
    /// timing measured from it, they all do.
    fn sync(&self, mark: u8) -> Vec<Complex> {
        let mut state: u32 = 0x00c0_ffee ^ u32::from(self.colour).wrapping_mul(0x9e37_79b9);
        let r = std::f64::consts::FRAC_1_SQRT_2;
        let signs = quarter_signs(mark);
        (0..SYNC)
            .map(|i| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let a = if state & 0x100 != 0 { 1.0 } else { -1.0 };
                let b = if state & 0x200 != 0 { 1.0 } else { -1.0 };
                let point = if self.real { Complex::new(a, 0.0) } else { Complex::new(a * r, b * r) };
                point * signs[i / QUARTER]
            })
            .collect()
    }

    /// The shaping filter, unit power out for unit-power symbols in.
    fn pulse(&self) -> Vec<f64> {
        let mut taps = rrc_taps(self.sps as f64, self.rolloff, 2 * HALF_SPAN);
        taps.truncate(2 * HALF_SPAN * self.sps);
        // The window takes a little off the pulse's claim to cross nought
        // at every other symbol. The equaliser is there for that.
        let mid = (HALF_SPAN * self.sps) as f64;
        for (i, tap) in taps.iter_mut().enumerate() {
            let r = (i as f64 - mid) / mid;
            *tap *= bessel_i0(PULSE_BETA * (1.0 - r * r).max(0.0).sqrt()) / bessel_i0(PULSE_BETA);
        }
        let energy: f64 = taps.iter().map(|t| t * t).sum();
        let scale = (self.sps as f64 / energy).sqrt();
        taps.iter().map(|t| t * scale).collect()
    }

    /// The unit-power point for `value`, and the reverse.
    fn point(&self, value: u32, bits: u8) -> Complex {
        if self.real {
            Complex::new(f64::from(pam_level(value, u32::from(bits))) * pam_scale(bits), 0.0)
        } else {
            qam_point(value, bits)
        }
    }

    fn slice(&self, z: Complex, bits: u8) -> (u32, Complex) {
        if self.real {
            let scale = pam_scale(bits);
            let (value, level) = pam_slice(z.re / scale, u32::from(bits));
            (value, Complex::new(f64::from(level) * scale, 0.0))
        } else {
            qam_slice(z, bits)
        }
    }
}

fn quarter_signs(mark: u8) -> [f64; 4] {
    let a = if mark & 1 != 0 { -1.0 } else { 1.0 };
    let b = if mark & 2 != 0 { -1.0 } else { 1.0 };
    [1.0, a, b, a * b]
}

/// What to multiply a ladder's odd-integer levels by for unit power.
fn pam_scale(bits: u8) -> f64 {
    let m = (1u64 << bits) as f64;
    (3.0 / (m * m - 1.0)).sqrt()
}

/// The transmitter.
pub struct Tx {
    shape: Shape,
    sync: Vec<Vec<Complex>>,
    table: Table,
    id: u8,
    next: Option<(u8, Table)>,
    /// Which symbol of the superframe is sent next.
    at: usize,
    reader: BitReader,
    wanting: bool,
    /// Data symbols made and waiting their turn: a polarity block's worth,
    /// or a whole block of the trellis code.
    queue: VecDeque<Complex>,
    /// The grid of the table in use, where it is one for the trellis code,
    /// or for the low-density code.
    grid: Option<Grid>,
    cells: Option<Cells>,
    /// The running sum of every level sent, which the polarity holds down.
    sum: f64,
    /// The symbols under the pulse, newest first.
    recent: VecDeque<Complex>,
    phase: usize,
    pulse: Vec<f64>,
    turn: f64,
    step: f64,
    gain: f64,
    /// What the far end has asked the level be multiplied by; one or less.
    trim: f64,
    /// Samples that reached full scale and were held there.
    pub clipped: u64,
}

impl std::fmt::Debug for Tx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tx").field("shape", &self.shape).field("id", &self.id).finish_non_exhaustive()
    }
}

impl Tx {
    pub fn new(shape: Shape) -> Self {
        Self::at_level(shape, LEVEL)
    }

    pub fn at_level(shape: Shape, level: f64) -> Self {
        Self {
            sync: (0..4).map(|m| shape.sync(m)).collect(),
            table: shape.default_table(),
            id: 0,
            next: None,
            at: 0,
            reader: BitReader::default(),
            wanting: false,
            queue: VecDeque::new(),
            grid: None,
            cells: None,
            sum: 0.0,
            recent: VecDeque::from(vec![Complex::ZERO; 2 * HALF_SPAN]),
            phase: 0,
            pulse: shape.pulse(),
            turn: 0.0,
            step: TAU * shape.carrier / shape.fs,
            // The real part of a complex envelope has half its power.
            gain: if shape.real { level } else { level * std::f64::consts::SQRT_2 },
            trim: 1.0,
            clipped: 0,
            shape,
        }
    }

    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    pub fn table(&self) -> &Table {
        &self.table
    }

    /// The next eight levels of the baseband mode, the right way up or not.
    fn polarity_block(&mut self, bits: u8) {
        let top = 1u32 << (bits - 1);
        let mut values = [0u32; DC_BLOCK];
        for (i, value) in values.iter_mut().enumerate() {
            // The first symbol's sign is the flag, so it brings one bit
            // fewer.
            *value = if i == 0 { self.reader.take(u32::from(bits) - 1) } else { self.reader.take(u32::from(bits)) };
        }
        let level = |v: u32| f64::from(pam_level(v, u32::from(bits))) * pam_scale(bits);
        let total: f64 = values.iter().map(|&v| level(v)).sum();
        // Flipping a value's top bit mirrors its place on a Gray ladder,
        // which is to say negates the level.
        let flip = total * self.sum > 0.0 || (total == 0.0 && self.sum > 0.0);
        for value in values {
            let v = if flip { value ^ top } else { value };
            self.sum += level(v);
            self.queue.push_back(Complex::new(level(v), 0.0));
        }
    }

    fn symbol(&mut self) -> Complex {
        let bits = self.shape.bits_of(&self.table);
        let symbol = if self.at < SYNC {
            self.sync[usize::from(self.id)][self.at]
        } else {
            if self.queue.is_empty() {
                if bits == 0 {
                    self.queue.push_back(Complex::ZERO);
                } else if let Some(cells) = self.cells.as_ref() {
                    self.queue.extend(cells.encode(&mut self.reader));
                } else if let Some(grid) = self.grid.as_ref() {
                    // A block is coded whole, and the queue runs out
                    // exactly where a block begins.
                    let symbols = self.shape.block(&self.table) * GROUP;
                    self.queue.extend(grid.encode(&mut self.reader, symbols));
                } else if self.shape.real {
                    self.polarity_block(bits);
                } else {
                    let value = self.reader.take(u32::from(bits));
                    self.queue.push_back(self.shape.point(value, bits));
                }
            }
            self.queue.pop_front().expect("just filled")
        };
        if self.at < SYNC {
            self.sum += symbol.re;
        }
        self.at += 1;
        if self.at == SUPER {
            self.at = 0;
            if let Some((id, table)) = self.next.take() {
                self.id = id;
                self.grid = self.shape.coded(&table).map(Grid::new);
                self.cells = self.shape.ldpc(&table).map(Cells::new);
                self.table = table;
                self.queue.clear();
            }
        }
        // Ask for the next block's octets as the symbol before it goes out.
        let block = self.shape.block(&self.table) * GROUP;
        if self.at >= SYNC && (self.at - SYNC).is_multiple_of(block) {
            self.reader = BitReader::default();
            self.wanting = true;
        }
        symbol
    }
}

impl Sender for Tx {
    fn wants(&self) -> Option<Layout> {
        if self.wanting { self.shape.layout(&self.table) } else { None }
    }

    fn give(&mut self, line: Vec<u8>) {
        self.reader = BitReader::new(line);
        self.wanting = false;
    }

    fn next_sample(&mut self) -> f64 {
        if self.phase == 0 {
            let symbol = self.symbol();
            self.recent.pop_back();
            self.recent.push_front(symbol);
        }
        let sps = self.shape.sps;
        let mut envelope = Complex::ZERO;
        for (j, &symbol) in self.recent.iter().enumerate() {
            envelope += symbol * self.pulse[j * sps + self.phase];
        }
        self.phase = (self.phase + 1) % sps;
        let s = if self.shape.real {
            envelope.re * self.gain * self.trim
        } else {
            let (sin, cos) = self.turn.sin_cos();
            self.turn = (self.turn + self.step) % TAU;
            (envelope.re * cos - envelope.im * sin) * self.gain * self.trim
        };
        if s.abs() >= 1.0 {
            self.clipped += 1;
        }
        s.clamp(-1.0, 1.0)
    }

    fn adopt(&mut self, id: u8, mut table: Table) {
        let least = if self.shape.real { 1 } else { 2 };
        let bits = self.shape.bits_of(&table).max(least);
        table.bits = match (self.shape.coded(&table), self.shape.ldpc(&table)) {
            (_, Some(frame)) => Shape::ldpc_table(frame, table.parity).bits,
            (Some(frame), _) => Shape::coded_table(frame, table.parity).bits,
            _ => vec![bits],
        };
        self.next = Some((id & 3, table));
    }

    fn id(&self) -> u8 {
        self.next.as_ref().map_or(self.id, |(id, _)| *id)
    }

    fn reset(&mut self) {
        self.next = Some((0, self.shape.default_table()));
    }

    fn trim(&mut self, db: f64) {
        self.trim = 10f64.powf(-db.max(0.0) / 20.0);
    }

    fn rates(&self) -> (f64, f64) {
        (self.shape.gross(&self.table), self.shape.net(&self.table))
    }

    fn clipped(&self) -> u64 {
        self.clipped
    }
}

/// Where a receiver has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Looking for a sync word.
    Hunting,
    /// In step, and measuring the line.
    Training,
    /// In step, with the line measured.
    Steady,
}

/// A sync word found while hunting, kept until it is plain it is the peak.
#[derive(Debug, Clone, Copy)]
struct Found {
    quality: f64,
    gain: Complex,
    mark: u8,
    age: usize,
}

/// The receiver.
pub struct Rx {
    shape: Shape,
    sync: Vec<Vec<Complex>>,
    interp: Interp,
    turn: f64,
    step: f64,
    pulse: Vec<f64>,
    /// What has come off the line and down to baseband, newest last, twice
    /// over so a run of the filter never wraps.
    line: Vec<Complex>,
    line_at: usize,
    /// Samples until the matched filter is next read: it is wanted three
    /// times a symbol and the line may run at four times that.
    skip: usize,
    /// The matched filter's output at three samples a symbol, newest first.
    x: VecDeque<Complex>,

    stage: Stage,
    found: Option<Found>,
    /// Thirds of a symbol until the equaliser is next read.
    tick: usize,
    /// Which symbol of the superframe the equaliser gives next.
    at: usize,
    taps: Vec<Complex>,
    phase: f64,
    drift: f64,
    wander: f64,
    whole_sync: bool,
    /// The sync word as the equaliser gave it, against the word as sent,
    /// a quarter at a time.
    heard: [Complex; 4],
    missed: usize,
    /// Sync words in a row that arrived when expected.
    quiet: usize,

    tables: [Option<Table>; 4],
    id: Option<u8>,
    writer: BitWriter,
    /// Sliced values of the polarity block being gathered.
    block: Vec<u32>,
    /// The grid of the trellis code now arriving, and what each symbol of
    /// the block being gathered was nearest to in each of its subsets:
    /// the block is decoded whole when it has all arrived.
    grid: Option<Grid>,
    heard_block: Vec<[Near; 8]>,
    /// The same for the low-density code: its grid, and each symbol of
    /// the block as it arrived.
    cells: Option<Cells>,
    heard_cells: Vec<Complex>,
    groups_in: usize,
    arrived: VecDeque<Arrived>,

    noise: f64,
    /// How the sync words of a measured line have been arriving: how many
    /// in this run, how many the run is to be, and the sums a straight
    /// line through their lateness is fitted from.
    slide: (u32, u32, [f64; 4]),
    /// The power under the equaliser as it has been lately, once the line
    /// is measured: what a gap is told by.
    level: f64,
    measured: f64,
    trained: usize,
    proposal: Option<Table>,
    /// What the table last proposed carries, in eighths of a bit a symbol,
    /// and for how many sync words in a row the line has looked good for
    /// more.
    proposed: u16,
    better: usize,
    gap_db: f64,
    remeasure: bool,
    /// Bits a symbol and a code to ask for whatever the line measures, where
    /// somebody has said so.
    fixed: (Option<u8>, Option<f64>),
    /// Points for a symbol diagram, the bits a symbol of those shown, and
    /// the level before this one, which the baseband mode plots it against.
    points: Vec<(f64, f64)>,
    shown: u8,
    before: f64,
    /// The timing error at the last sync word, in samples.
    pub timing: f64,
    /// Times the receiver has lost the signal and gone back to hunting.
    pub losses: u64,
}

impl std::fmt::Debug for Rx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rx")
            .field("shape", &self.shape)
            .field("stage", &self.stage)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// How much of the matched filter's output is kept: a sync word and the
/// equaliser's reach beyond it.
const KEPT: usize = 3 * SYNC + TAPS + SEARCH + 8;

impl Rx {
    pub fn new(shape: Shape) -> Self {
        let pulse = shape.pulse();
        let mut tables: [Option<Table>; 4] = Default::default();
        tables[0] = Some(shape.default_table());
        Self {
            sync: (0..4).map(|m| shape.sync(m)).collect(),
            interp: Interp::new(),
            turn: 0.0,
            step: TAU * shape.carrier / shape.fs,
            line: vec![Complex::ZERO; 2 * pulse.len()],
            line_at: 0,
            skip: 0,
            pulse,
            x: VecDeque::from(vec![Complex::ZERO; KEPT]),
            stage: Stage::Hunting,
            found: None,
            tick: 0,
            at: 0,
            taps: vec![Complex::ZERO; TAPS],
            phase: 0.0,
            drift: 0.0,
            wander: 0.0,
            whole_sync: false,
            heard: [Complex::ZERO; 4],
            missed: 0,
            quiet: 0,
            tables,
            id: None,
            writer: BitWriter::default(),
            block: Vec::with_capacity(DC_BLOCK),
            grid: None,
            cells: None,
            heard_block: Vec::new(),
            heard_cells: Vec::new(),
            groups_in: 0,
            arrived: VecDeque::new(),
            noise: 1.0,
            slide: (0, SLIDE_FIRST, [0.0; 4]),
            level: 0.0,
            measured: 0.0,
            trained: 0,
            proposal: None,
            proposed: 0,
            better: 0,
            gap_db: GAP_DB,
            remeasure: false,
            fixed: (None, None),
            points: Vec::new(),
            shown: 0,
            before: 0.0,
            timing: 0.0,
            losses: 0,
            shape,
        }
    }

    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    pub fn stage(&self) -> Stage {
        self.stage
    }

    pub fn clock_ppm(&self) -> f64 {
        self.interp.ppm()
    }

    /// Signal to noise at the slicer, in decibels.
    pub fn snr_db(&self) -> f64 {
        -10.0 * self.noise.max(1e-30).log10()
    }

    pub fn set_gap_db(&mut self, db: f64) {
        self.gap_db = db;
    }

    /// The table this line will bear, by what has been measured.
    ///
    /// Worked out for each code there is, the stronger ones with less in
    /// hand, and the one that carries most is the one asked for: see
    /// [`crate::link::CODES`].
    pub fn load(&self) -> Table {
        let extra = self.gap_db - GAP_DB;
        let snr = 1.0 / self.noise.max(1e-30);
        let least = if self.shape.real { 1 } else { 2 };
        let mut best: Option<(f64, bool, Table)> = None;
        for (rate, gap_db) in crate::link::CODES {
            // A code that was asked for is the only one there is: the
            // nearest of these to it.
            if let Some(fixed) = self.fixed.1 {
                let nearest = crate::link::CODES
                    .iter()
                    .map(|(r, _)| r.unwrap_or(0.93))
                    .min_by(|a, b| (a - fixed).abs().total_cmp(&(b - fixed).abs()))
                    .unwrap_or(0.93);
                if (rate.unwrap_or(0.93) - nearest).abs() > 1e-9 {
                    continue;
                }
            }
            let gap = 10f64.powf((gap_db + extra) / 10.0);
            let capacity = (1.0 + snr / gap).log2();
            // A ladder on one axis holds half what a point on two does.
            let room = if self.shape.real { capacity / 2.0 } else { capacity };
            // Bits that were asked for are the bits, whatever the line says.
            let room = self.fixed.0.map_or(room, f64::from);
            // Whether the line bears even the smallest grid with this code,
            // or is being given it regardless because there is none smaller.
            let fits = room >= f64::from(least);
            let bits = (room.floor() as i64).clamp(i64::from(least), i64::from(self.shape.max_bits())) as u8;
            let mut table = Table { parity: LOADED_PARITY, bits: vec![bits] };
            if let Some(rate) = rate {
                let capacity = self.shape.block(&table) * self.shape.group_bits(bits) / 8;
                table.parity = crate::link::checks_for(rate, capacity);
            }
            let mut tables = vec![(fits, table)];
            // The same with the trellis code, which wants far less of the
            // line for the same bits, and carries eighths of a bit. Not
            // where somebody chose the bits by hand: a grid that was asked
            // for is the grid.
            if let (false, None, Some(coded_gap)) = (self.shape.real, self.fixed.0, coded_gap_db(rate)) {
                let gap = 10f64.powf((coded_gap + extra) / 10.0);
                let frame = (8.0 * (1.0 + snr / gap).log2()).floor().min(f64::from(trellis::MOST)) as u16;
                if frame >= trellis::LEAST {
                    let mut table = Shape::coded_table(frame, LOADED_PARITY);
                    if let Some(rate) = rate {
                        table.parity = crate::link::checks_for(rate, self.shape.block_bits(&table) / 8);
                    }
                    tables.push((true, table));
                }
            }
            // And with the low-density code, on a line good for enough
            // bits that a block of it is soon over, and with no code over
            // it.
            if let (false, None, true) = (self.shape.real, self.fixed.0, rate.is_some_and(|rate| rate > 0.995)) {
                let gap = 10f64.powf((LDPC_GAP_DB + extra) / 10.0);
                let frame = (8.0 * (1.0 + snr / gap).log2()).floor().min(f64::from(cells::MOST)) as u16;
                if frame >= LDPC_LEAST {
                    tables.push((true, Shape::ldpc_table(frame, 0)));
                }
            }
            for (fits, table) in tables {
                let net = self.shape.net(&table);
                // A code the line bears beats one it does not, whatever
                // each would carry if it worked; then whichever carries
                // most.
                let better = match best.as_ref() {
                    None => true,
                    Some((most, fitted, _)) => (fits && !fitted) || (fits == *fitted && net > *most),
                };
                if better {
                    best = Some((net, fits, table));
                }
            }
        }
        best.map(|(_, _, table)| table).expect("there are codes")
    }

    fn propose(&mut self) {
        let table = self.load();
        self.proposed = self.shape.weight(&table);
        self.better = 0;
        self.proposal = Some(table);
    }

    fn hunt_again(&mut self) {
        self.stage = Stage::Hunting;
        self.found = None;
        self.id = None;
    }

    /// The sync word against the matched filter's output, with the word's
    /// last symbol taken to be `back` samples behind the newest: each
    /// quarter's correlation, and the power under the whole word.
    fn correlate(&self, back: usize) -> ([Complex; 4], f64) {
        let word = &self.sync[0];
        let mut quarters = [Complex::ZERO; 4];
        let mut power = 0.0;
        for (i, &known) in word.iter().enumerate() {
            let y = self.x[back + 3 * (SYNC - 1 - i)];
            quarters[i / QUARTER] += y * known.conj();
            power += y.norm_sqr();
        }
        (quarters, power)
    }

    /// The word put back together from its quarters, whichever way up each
    /// was sent, and the mark that says.
    fn combine(quarters: &[Complex; 4]) -> (Complex, u8) {
        let a = (quarters[1] * quarters[0].conj()).re < 0.0;
        let b = (quarters[2] * quarters[0].conj()).re < 0.0;
        let mark = u8::from(a) | u8::from(b) << 1;
        let signs = quarter_signs(mark);
        let mut sum = Complex::ZERO;
        for (q, s) in quarters.iter().zip(signs) {
            sum += *q * s;
        }
        (sum, mark)
    }

    fn hunt(&mut self) {
        let (quarters, power) = self.correlate(0);
        let (sum, mark) = Self::combine(&quarters);
        let quality = if power > 1e-12 { sum.norm_sqr() / (SYNC as f64 * power) } else { 0.0 };
        let better = self.found.is_none_or(|f| quality > f.quality);
        if quality > 0.5 && better {
            self.found = Some(Found { quality, gain: sum / SYNC as f64, mark, age: 0 });
            return;
        }
        let Some(found) = self.found.as_mut() else { return };
        found.age += 1;
        if found.age < 3 {
            return;
        }
        // That was the peak, three samples ago: a symbol's worth, so the
        // equaliser is read now and every third sample after. Its centre tap
        // looks ten symbols back, at symbol 118 of the word just found.
        let found = *found;
        self.found = None;
        self.taps.fill(Complex::ZERO);
        self.taps[CENTRE] = found.gain.conj() / found.gain.norm_sqr();
        self.tick = 0;
        self.at = SYNC - CENTRE / 3;
        self.phase = 0.0;
        self.drift = 0.0;
        self.wander = 0.0;
        self.whole_sync = false;
        self.missed = 0;
        self.quiet = 0;
        self.id = Some(found.mark);
        self.stage = Stage::Training;
        self.trained = 0;
        self.measured = 0.0;
        self.noise = 1.0;
        self.block.clear();
        self.heard_block.clear();
        self.heard_cells.clear();
        self.groups_in = 0;
        self.writer = BitWriter::default();
    }

    /// One more sample of the matched filter's output.
    fn third(&mut self, y: Complex) {
        self.x.pop_back();
        self.x.push_front(y);
        if self.stage == Stage::Hunting {
            self.hunt();
            if self.stage == Stage::Hunting {
                return;
            }
        }
        if self.tick > 0 {
            self.tick -= 1;
            return;
        }
        self.tick = 2;
        self.symbol();
    }

    fn rate(&self) -> f64 {
        match self.stage {
            // Fast while the clocks are still sliding: the taps have to
            // follow the signal across them until the timing loop stops it.
            Stage::Training if self.trained < 4_000 || self.quiet < 2 => 0.2,
            Stage::Training if self.trained < SETTLE => 0.05,
            Stage::Training => 0.02,
            // Measured, it still has to follow: the two clocks are never
            // quite still, and the timing loop moves the sampling instant
            // a little at every word. At a tenth of this it took a second
            // and a half to catch up with each move, and on a line good
            // for eighty decibels read ten to fifteen worse for all of
            // that time: the figure rose and fell by that much every few
            // seconds, and the grid was renegotiated to suit each. What
            // this costs in noise of its own is a tenth of a decibel.
            _ => 0.05,
        }
    }

    fn symbol(&mut self) {
        let mut z = Complex::ZERO;
        let mut power = 0.0;
        for (i, &tap) in self.taps.iter().enumerate() {
            z += tap * self.x[i];
            power += self.x[i].norm_sqr();
        }
        let turn = Complex::from_polar(1.0, -self.phase);
        let mut seen = z * turn;
        seen.re -= self.wander;

        let id = usize::from(self.id.unwrap_or(0));
        let table = self.tables[id].clone();
        let in_sync = self.at < SYNC;
        if in_sync {
            if self.at == 0 {
                self.heard = [Complex::ZERO; 4];
            }
            self.heard[self.at / QUARTER] += seen * self.sync[0][self.at].conj();
        }
        let least = if self.shape.real { 1 } else { 2 };
        let bits = if in_sync { least } else { table.as_ref().map_or(0, |t| self.shape.bits_of(t)) };
        // Data on the trellis code's grid, and the grid for it.
        let frame = if in_sync { None } else { table.as_ref().and_then(|t| self.shape.coded(t)) };
        if let Some(frame) = frame
            && self.grid.as_ref().is_none_or(|grid| grid.frame_bits() != frame)
        {
            self.grid = Some(Grid::new(frame));
            self.heard_block.clear();
            self.heard_cells.clear();
        }
        let coded = frame.and(self.grid.as_ref());
        // Or on the low-density code's.
        let frame = if in_sync { None } else { table.as_ref().and_then(|t| self.shape.ldpc(t)) };
        if let Some(frame) = frame
            && self.cells.as_ref().is_none_or(|cells| cells.frame_bits() != frame)
        {
            self.cells = Some(Cells::new(frame));
            self.heard_cells.clear();
        }
        let celled = frame.and(self.cells.as_ref());

        // The diagram shows the data. The sync word is on the smallest grid
        // whatever the data is on, so it is shown only until there is data.
        if let Some((size, reach)) = coded.map(|g| (g.size(), g.reach())).or(celled.map(|c| (c.size(), c.reach()))) {
            // As many bits as say how many points there are, near enough.
            let shown = (size as f64).log2().round() as u8;
            if shown != self.shown {
                self.shown = shown;
                self.points.clear();
            }
            if self.points.len() < POINTS_KEPT {
                self.points.push((seen.re / reach, seen.im / reach));
            }
        } else if bits > 0 && (!in_sync || table.is_none()) {
            if bits != self.shown {
                self.shown = bits;
                self.points.clear();
            }
            if self.shape.real {
                // Levels have no plane: each against the one before it.
                let level = seen.re / (pam_scale(bits) * ((1u64 << bits) - 1) as f64);
                if self.points.len() < POINTS_KEPT {
                    self.points.push((self.before, level));
                }
                self.before = level;
            } else if self.points.len() < POINTS_KEPT {
                let (bi, _) = crate::map::split(bits);
                let reach = crate::map::qam_scale(bits) * ((1u64 << bi) - 1) as f64;
                self.points.push((seen.re / reach, seen.im / reach));
            }
        }

        if bits > 0 {
            // On the trellis code's grid the nearest point is only what
            // the equaliser and the carrier are steered by. What was sent
            // is settled when the whole block has arrived.
            let (value, point, near) = match coded {
                Some(grid) => {
                    let (near, point) = grid.nearest(seen);
                    (0, point, Some(near))
                }
                None if celled.is_some() => (0, celled.map_or(seen, |cells| cells.nearest(seen)), None),
                None => {
                    let (value, point) = self.shape.slice(seen, bits);
                    (value, point, None)
                }
            };
            let mut error = point - seen;
            if self.shape.real {
                error.im = 0.0;
            }
            let e2 = error.norm_sqr();
            // A measured line that goes quiet has been interrupted: a
            // sound card that ran dry, a packet that never came. Nothing
            // is learnt from that. Adapting on silence, with the step
            // scaled up to suit how little is arriving, takes an equaliser
            // further out in a few symbols than a dense grid can find its
            // way back from.
            let steady = self.stage == Stage::Steady;
            if steady && self.level == 0.0 {
                self.level = power;
            }
            let faded = steady && power < FADED * self.level;
            if steady && !faded {
                self.level += (power - self.level) / 1024.0;
            }
            if self.stage == Stage::Training && self.trained >= SETTLE {
                self.measured += e2;
            } else if steady && !faded && near.is_none() && celled.is_none() {
                // Not on the trellis code's grid, where one point in
                // thirty is taken for its neighbour and the distance to the
                // nearest says less than there is: there the noise is
                // measured against what the code decided, a block at a
                // time.
                self.noise += (e2 - self.noise) / 8192.0;
            }
            // The equaliser sees the error turned back to where it works.
            let rate = if faded { 0.0 } else { self.rate() };
            let push = error * turn.conj() * (rate / (power + 1e-12));
            for (i, tap) in self.taps.iter_mut().enumerate() {
                // The faintest of leaks. Three taps a symbol is more than the
                // signal's band needs, so there are settings of them that the
                // signal cannot tell apart and the taps are free to wander
                // among; this is what stops them. It also pulls against the
                // signal, so it is kept far below what the adaptation pushes.
                *tap = *tap * (1.0 - 1e-9) + push * self.x[i].conj();
            }
            if faded {
                // The two ends' clocks go on differing through a gap, and
                // the carrier goes on turning with them.
                if !self.shape.real {
                    self.phase = (self.phase + self.drift) % TAU;
                }
            } else if self.shape.real {
                self.wander -= 0.002 * error.re;
            } else {
                // A second-order loop about ten hertz wide on whatever
                // rotation is left.
                let lean = (seen * point.conj()).im / point.norm_sqr().max(0.3);
                self.drift += 1.5e-5 * lean;
                self.phase = (self.phase + 5.5e-3 * lean + self.drift) % TAU;
            }
            if let Some(near) = near {
                self.heard_block.push(near);
            } else if celled.is_some() {
                self.heard_cells.push(seen);
            } else if !in_sync {
                self.data(value, bits);
            }
            // Measuring waits for the timing to have come to rest: an
            // equaliser still chasing a sliding clock reads as noise.
            let waiting = self.trained + 1 == SETTLE && self.quiet < QUIET_WORDS;
            if self.stage == Stage::Training && !waiting {
                self.trained += 1;
                if self.trained == SETTLE + MEASURE {
                    self.noise = (self.measured / MEASURE as f64).max(1e-30);
                    self.level = 0.0;
                    self.stage = Stage::Steady;
                    self.propose();
                }
            }
        } else if self.stage == Stage::Training {
            // Data sent with a table this end has never seen. Nothing to
            // slice it against, so nothing to learn from it.
            self.trained = 0;
            self.measured = 0.0;
        }

        self.at += 1;
        if self.at == SYNC {
            self.end_of_sync();
        } else if self.at >= SYNC && (self.at - SYNC).is_multiple_of(GROUP) {
            self.end_of_group();
        }
        if self.at == SUPER {
            self.at = 0;
        }
    }

    fn data(&mut self, value: u32, bits: u8) {
        if !self.shape.real {
            self.writer.put(value, u32::from(bits));
            return;
        }
        self.block.push(value);
        if self.block.len() < DC_BLOCK {
            return;
        }
        let top = 1u32 << (bits - 1);
        let flip = if self.block[0] & top != 0 { top } else { 0 };
        for (i, &v) in self.block.iter().enumerate() {
            let v = v ^ flip;
            if i == 0 {
                self.writer.put(v, u32::from(bits) - 1);
            } else {
                self.writer.put(v, u32::from(bits));
            }
        }
        self.block.clear();
    }

    fn end_of_group(&mut self) {
        let id = usize::from(self.id.unwrap_or(0));
        let table = self.tables[id].as_ref();
        self.groups_in += 1;
        let block = table.map_or(GROUPS, |t| self.shape.block(t));
        if self.groups_in < block {
            return;
        }
        self.groups_in = 0;
        // A block of the trellis code, all here: what was sent, and how
        // far what arrived was from it.
        if let (Some(grid), Some(_)) = (self.grid.as_ref(), table.and_then(|t| self.shape.coded(t))) {
            let symbols = self.heard_block.len();
            if symbols == block * GROUP {
                let off = grid.decode(&self.heard_block, &mut self.writer);
                if self.stage == Stage::Steady {
                    self.noise += (off - self.noise) * (symbols as f64 / 8192.0).min(1.0);
                }
            }
            self.heard_block.clear();
        }
        // A block of the low-density code. One it could not read is
        // handed on as all holes: every codeword over it fails, or with
        // none, every frame in it.
        let mut unread = false;
        if let (Some(cells), Some(_)) = (self.cells.as_ref(), table.and_then(|t| self.shape.ldpc(t))) {
            if self.heard_cells.len() == cells::BLOCK {
                let (off, read) = cells.decode(&self.heard_cells, self.noise, &mut self.writer);
                unread = !read;
                if self.stage == Stage::Steady {
                    self.noise += (off - self.noise) * (cells::BLOCK as f64 / 8192.0).min(1.0);
                }
            }
            self.heard_cells.clear();
        }
        match table.and_then(|t| self.shape.layout(t)) {
            Some(layout) => {
                let line = self.writer.finish(layout.capacity());
                let erased = unread.then(|| vec![true; layout.capacity()]);
                self.arrived.push_back(Arrived::Octets { line, layout, erased });
            }
            None => {
                self.writer = BitWriter::default();
                self.arrived.push_back(Arrived::Lost);
            }
        }
    }

    fn end_of_sync(&mut self) {
        self.block.clear();
        self.heard_block.clear();
        self.heard_cells.clear();
        self.groups_in = 0;
        self.writer = BitWriter::default();
        if !self.whole_sync {
            // The tail of the word the hunt found: the mark is known from
            // the hunt and the timing is as good as the hunt made it.
            self.whole_sync = true;
            return;
        }
        // Everything about the word is read ahead of the equaliser, where
        // the hunt read it: whether it is there at all, which mark it
        // carries, and whether it came early or late against the sample
        // clock. The equaliser would simply follow a word that slid, and
        // say nothing until it ran out of taps; and while the clocks are
        // still being pulled together its own output is no judge of
        // anything.
        //
        // The word's last symbol is under the equaliser's centre tap now.
        // Newer samples are nearer the front, so a word that arrived late
        // is found at a smaller index than expected.
        let at = CENTRE;
        let looks: Vec<(f64, u8, f64)> = (at - SEARCH..=at + SEARCH)
            .map(|back| {
                let (quarters, power) = self.correlate(back);
                let (sum, mark) = Self::combine(&quarters);
                (sum.abs(), mark, power)
            })
            .collect();
        let (best, &(size, mark, power)) =
            looks.iter().enumerate().max_by(|a, b| a.1.0.total_cmp(&b.1.0)).expect("a range");
        if power < 1e-12 || size * size / (SYNC as f64 * power) < 0.3 {
            self.missed += 1;
            self.quiet = 0;
            if self.missed >= 3 {
                self.losses += 1;
                self.hunt_again();
            }
            return;
        }
        self.missed = 0;
        self.id = Some(mark);
        if self.remeasure && mark == 0 && self.stage == Stage::Steady {
            self.remeasure = false;
            self.stage = Stage::Training;
            self.trained = SETTLE - 1;
            self.measured = 0.0;
        }
        self.upright(mark);
        let best = best.clamp(1, 2 * SEARCH - 1);
        let (later, on, earlier) = (looks[best - 1].0, looks[best].0, looks[best + 1].0);
        let bend = 2.0 * on - earlier - later;
        if bend <= 0.0 {
            return;
        }
        // In samples at the line's rate: positive when the word peaked
        // later than the sample it was expected on.
        let thirds = SEARCH as f64 - best as f64 + 0.5 * (later - earlier) / bend;
        let offset = thirds * (self.shape.sps / 3) as f64;
        self.timing = offset;
        self.quiet = if offset.abs() < QUIET * self.shape.fs / 48_000.0 { self.quiet + 1 } else { 0 };
        // Three settings of a second-order loop. Until a word has arrived on
        // time, take out the whole error and half of it again from the rate,
        // which halves what is left at every word; then more gently; and
        // once the line is measured, so gently that what noise there is in
        // the measurement does not reach the equaliser as jitter.
        let (now, slow) = match self.stage {
            // So gently that the equaliser never sees the sampling instant
            // move. A twentieth of the error at once and this much from
            // the rate was a loop with less than half of critical damping,
            // steered by a measurement good to a hundredth of a sample:
            // it never came to rest. This one takes minutes, which is how
            // fast two crystals drift apart.
            Stage::Steady => (0.003, 2.5e-6),
            _ if self.quiet == 0 => (1.0, 0.5),
            _ => (0.5, 0.1),
        };
        self.slope(offset);
        self.interp.nudge(now * offset);
        self.interp.adjust_step(slow * offset / (SUPER * self.shape.sps) as f64);

        // The first measurement is taken as soon as the timing has come to
        // rest, and an equaliser with this many taps can go on improving for
        // seconds after that. A line that has looked good for more bits for
        // two seconds running is asked for them.
        if self.stage == Stage::Steady {
            // By three-eighths of a bit at the least, or a line that sits
            // on the edge of an eighth is asked about for ever.
            if self.shape.weight(&self.load()) >= self.proposed + 3 {
                self.better += 1;
                if self.better >= 8 {
                    self.propose();
                }
            } else {
                self.better = 0;
            }
        }
    }

    /// Take out of the sample clock whatever rate the sync words of a
    /// measured line are sliding at.
    ///
    /// The loop that brings the clocks together leaves the rate a little
    /// wrong, a seventh of a part in a million on a line whose two ends
    /// share one clock, and the gentle loop that follows takes minutes to
    /// find that. Meanwhile the words arrive later and later, a third of a
    /// sample after ten seconds, and the equaliser reads 3 dB worse for
    /// it. So the lateness of each word is put on a straight line, over a
    /// run of words that doubles each time, and the slope of the line
    /// comes off the rate in one go. Nothing moves the sampling instant:
    /// the equaliser sees no step.
    fn slope(&mut self, offset: f64) {
        if self.stage != Stage::Steady {
            self.slide = (0, SLIDE_FIRST, [0.0; 4]);
            return;
        }
        let (count, run, sums) = &mut self.slide;
        let x = f64::from(*count);
        sums[0] += x;
        sums[1] += offset;
        sums[2] += x * offset;
        sums[3] += x * x;
        *count += 1;
        if *count < *run {
            return;
        }
        let n = f64::from(*count);
        let slope = (n * sums[2] - sums[0] * sums[1]) / (n * sums[3] - sums[0] * sums[0]);
        // The whole of it while the runs are short and the error is the
        // start's; half when the runs are long and what is found is as
        // much noise as slide.
        let share = if *run < SLIDE_LAST { 1.0 } else { 0.5 };
        self.slide = (0, (2 * *run).min(SLIDE_LAST), [0.0; 4]);
        self.interp.adjust_step(share * slope / (SUPER * self.shape.sps) as f64);
    }

    /// Turn the constellation the right way up, by the sync word.
    ///
    /// An equaliser and a phase loop steered by their own decisions are
    /// content with a constellation a quarter turn round, or a ladder upside
    /// down: every decision is as confident as before and every one is
    /// wrong. They can be left that way round by a clock that slid while
    /// they were settling. The sync word is the one stretch of signal whose
    /// symbols are known, so it says which way up things are.
    fn upright(&mut self, mark: u8) {
        let signs = quarter_signs(mark);
        let mut sum = Complex::ZERO;
        for (q, s) in self.heard.iter().zip(signs) {
            sum += *q * s;
        }
        if self.shape.real {
            if sum.re < 0.0 {
                for tap in &mut self.taps {
                    *tap = -*tap;
                }
                self.wander = -self.wander;
            }
        } else if sum.arg().abs() > 0.3 {
            self.phase = (self.phase + sum.arg()).rem_euclid(TAU);
        }
    }

    /// One sample on the transmitter's clock.
    fn sample(&mut self, s: f64) {
        let y = if self.shape.real {
            Complex::new(s, 0.0)
        } else {
            let (sin, cos) = self.turn.sin_cos();
            self.turn = (self.turn + self.step) % TAU;
            // Twice, so that what is left after the filter takes away the
            // image at twice the carrier is the envelope and not half of it.
            Complex::new(2.0 * s * cos, -2.0 * s * sin)
        };
        let len = self.pulse.len();
        self.line[self.line_at] = y;
        self.line[self.line_at + len] = y;
        self.line_at = (self.line_at + 1) % len;
        if self.skip > 0 {
            self.skip -= 1;
            return;
        }
        self.skip = self.shape.sps / 3 - 1;
        let window = &self.line[self.line_at..self.line_at + len];
        let mut out = Complex::ZERO;
        for (&v, &h) in window.iter().zip(self.pulse.iter().rev()) {
            out += v * h;
        }
        self.third(out / self.shape.sps as f64);
    }
}

impl Receiver for Rx {
    fn feed(&mut self, sample: f64) {
        let mut out = [0.0; 2];
        let mut count = 0;
        self.interp.feed(sample, |y| {
            if count < 2 {
                out[count] = y;
                count += 1;
            }
        });
        for &y in &out[..count] {
            self.sample(y);
        }
    }

    fn take(&mut self) -> Option<Arrived> {
        self.arrived.pop_front()
    }

    fn proposal(&mut self) -> Option<Table> {
        self.proposal.take()
    }

    fn expect(&mut self, id: u8, table: Table) {
        self.tables[usize::from(id & 3)] = Some(table);
    }

    fn id(&self) -> Option<u8> {
        self.id
    }

    fn back_off(&mut self, db: f64) {
        self.gap_db += db;
        if self.stage == Stage::Steady {
            self.propose();
        }
    }

    fn remeasure(&mut self, db: f64) {
        self.gap_db += db;
        self.remeasure = true;
    }

    fn health(&self) -> Health {
        let steady = self.stage == Stage::Steady;
        Health {
            locked: self.stage != Stage::Hunting,
            steady,
            snr_db: if steady { self.snr_db() } else { 0.0 },
            clock_ppm: self.clock_ppm(),
        }
    }

    fn rates(&self) -> (f64, f64) {
        match self.id.and_then(|id| self.tables[usize::from(id)].as_ref()) {
            Some(table) => (self.shape.gross(table), self.shape.net(table)),
            None => (0.0, 0.0),
        }
    }

    fn code(&self) -> Option<(usize, usize)> {
        let table = self.id.and_then(|id| self.tables[usize::from(id)].as_ref())?;
        self.shape.layout(table).map(|layout| layout.code())
    }

    fn points(&mut self) -> Vec<(f64, f64)> {
        std::mem::take(&mut self.points)
    }

    fn shown_bits(&self) -> u8 {
        self.shown
    }

    fn fix(&mut self, bits: Option<u8>, code: Option<f64>) {
        let least = if self.shape.real { 1 } else { 2 };
        self.fixed = (bits.map(|b| b.clamp(least, self.shape.max_bits())), code);
        if self.stage == Stage::Steady {
            self.propose();
        }
    }

    fn spectrum(&self) -> Vec<Bin> {
        let table = self.id.and_then(|id| self.tables[usize::from(id)].as_ref());
        vec![Bin {
            hz: self.shape.carrier,
            snr_db: if self.stage == Stage::Steady { self.snr_db() } else { 0.0 },
            bits: table.map_or(0, |t| self.shape.bits_of(t)),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::station::Station;

    struct Noise(u64);
    impl Noise {
        fn uniform(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        }
        fn gaussian(&mut self) -> f64 {
            (-2.0 * self.uniform().ln()).sqrt() * (TAU * self.uniform()).cos()
        }
    }

    fn stream(seed: usize, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 131 + seed * 17 + (i >> 5) * 3 + (i >> 11)) as u8).collect()
    }

    /// Two ends, a wire each way with noise and a clock of its own, and a
    /// coupling capacitor if asked for.
    struct Pair {
        a: Station<Tx, Rx>,
        b: Station<Tx, Rx>,
        clocks: [Interp; 2],
        slack: [VecDeque<f64>; 2],
        blocked: [(f64, f64); 2],
        corner: f64,
        noise: Noise,
        sigma: f64,
        from: [f64; 2],
        at_a: Vec<u8>,
        at_b: Vec<u8>,
        fs: f64,
    }

    impl Pair {
        fn new(shape: Shape, snr_db: f64, ppm: f64, highpass_hz: f64) -> Self {
            let fs = shape.fs;
            let end = |tx: u8, rx: u8| {
                Station::new(fs, vec![(Tx::new(shape.clone().coloured(tx)), Rx::new(shape.clone().coloured(rx)))])
            };
            let mut clocks = [Interp::new(), Interp::new()];
            clocks[0].adjust_step(ppm * 1e-6);
            clocks[1].adjust_step(-ppm * 1e-6);
            Self {
                a: end(0, 1),
                b: end(1, 0),
                clocks,
                slack: [VecDeque::from(vec![0.0; 256]), VecDeque::from(vec![0.0; 256])],
                blocked: [(0.0, 0.0); 2],
                corner: (-TAU * highpass_hz / fs).exp(),
                noise: Noise(5),
                sigma: LEVEL * 10f64.powf(-snr_db / 20.0),
                from: [0.0; 2],
                at_a: Vec::new(),
                at_b: Vec::new(),
                fs,
            }
        }

        fn carry(&mut self, way: usize, x: f64) -> f64 {
            // One pole of high-pass: what a coupling capacitor does.
            let (last_in, last_out) = self.blocked[way];
            let passed = if self.corner < 1.0 { self.corner * (last_out + x - last_in) } else { x };
            self.blocked[way] = (x, passed);
            let (slack, noise, sigma) = (&mut self.slack[way], &mut self.noise, self.sigma);
            self.clocks[way].feed(passed, |y| slack.push_back(y + sigma * noise.gaussian()));
            self.slack[way].pop_front().expect("the wire ran dry")
        }

        fn run(&mut self, seconds: f64) {
            for _ in 0..(seconds * self.fs) as usize {
                let to_b = self.carry(0, self.from[0]);
                let to_a = self.carry(1, self.from[1]);
                let (mut out_a, mut out_b) = ([0.0], [0.0]);
                self.a.step(&[to_a], &mut out_a);
                self.b.step(&[to_b], &mut out_b);
                self.from = [out_a[0], out_b[0]];
                self.at_a.extend(self.a.read());
                self.at_b.extend(self.b.read());
            }
        }
    }

    /// What the receiver measures, twenty times a second for a minute, as
    /// lines of `TRACE,seconds,SNR,timing,ppm,bits,stage`: for plotting
    /// how steady it is. `TRACE_PCM` for the baseband mode, `TRACE_SNR` and
    /// `TRACE_PPM` for the line, `TRACE_GAP` for samples of silence put
    /// into both directions at 25 s.
    #[test]
    #[ignore = "a trace for looking at, not a test"]
    fn trace_of_the_slicer_over_a_minute() {
        let number = |name: &str, or: f64| std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(or);
        let shape = if std::env::var("TRACE_PCM").is_ok() { Shape::pcm(48_000.0) } else { Shape::qam(48_000.0) };
        let mut pair = Pair::new(shape.unwrap(), number("TRACE_SNR", 90.0), number("TRACE_PPM", 2.0), 0.0);
        for i in 0..1200 {
            if i == 500 {
                for way in 0..2 {
                    for _ in 0..number("TRACE_GAP", 0.0) as usize {
                        pair.carry(way, 0.0);
                    }
                }
            }
            pair.run(0.05);
            let rx = &pair.b.channels[0].rx;
            println!(
                "TRACE,{:.2},{:.3},{:.5},{:.4},{},{:?}",
                f64::from(i) * 0.05,
                rx.snr_db(),
                rx.timing,
                rx.clock_ppm(),
                rx.proposed,
                rx.stage
            );
        }
    }

    #[test]
    fn a_measured_line_reads_steadily() {
        // The fault this guards against: a timing loop that never came to
        // rest and an equaliser too slow to follow it, which on a quiet
        // line made the reading swing by ten decibels and more.
        let mut pair = Pair::new(Shape::qam(48_000.0).unwrap(), 90.0, 2.0, 0.0);
        pair.run(15.0);
        let mut read = Vec::new();
        for _ in 0..150 {
            pair.run(0.1);
            let rx = &pair.b.channels[0].rx;
            assert_eq!(rx.stage(), Stage::Steady);
            read.push(rx.snr_db());
        }
        let (least, most) = read.iter().fold((f64::MAX, f64::MIN), |(a, b), &x| (a.min(x), b.max(x)));
        assert!(least > 72.0, "fell to {least:.1} dB");
        assert!(most - least < 6.0, "swung from {least:.1} to {most:.1} dB");
    }

    #[test]
    fn a_line_on_one_clock_is_not_left_sliding() {
        // The fault this guards against: the loop that pulls the clocks
        // together left the rate a seventh of a part in a million out, the
        // gentle loop after it took minutes to notice, and a line good for
        // 67 dB read 64 after half a minute.
        let mut pair = Pair::new(Shape::qam(48_000.0).unwrap(), 70.0, 0.0, 0.0);
        pair.run(25.0);
        let rx = &pair.b.channels[0].rx;
        assert_eq!(rx.stage(), Stage::Steady);
        assert!(rx.clock_ppm().abs() < 0.02, "the clock is {:+.3} parts in a million out", rx.clock_ppm());
        assert!(rx.timing.abs() < 0.05, "the words are {:+.3} samples late", rx.timing);
    }

    #[test]
    fn the_sync_words_differ_only_in_which_quarters_are_upside_down() {
        let shape = Shape::qam(48_000.0).unwrap();
        let plain = shape.sync(0);
        for mark in 1..4 {
            let word = shape.sync(mark);
            let signs = quarter_signs(mark);
            for (i, (&w, &p)) in word.iter().zip(&plain).enumerate() {
                assert_eq!(w, p * signs[i / QUARTER]);
            }
        }
        assert!(Shape::qam(44_100.0).is_none());
        assert!(Shape::pcm(32_000.0).is_none());
        assert_eq!(Shape::pcm(192_000.0).unwrap().sps, 12);
    }

    #[test]
    fn the_baseband_mode_sends_no_dc_whatever_it_is_given() {
        let shape = Shape::pcm(48_000.0).unwrap();
        let mut tx = Tx::new(shape.clone());
        tx.adopt(1, Table { parity: 16, bits: vec![6] });
        let mut worst: f64 = 0.0;
        for _ in 0..(SUPER * 3 * 12) {
            if tx.wants().is_some() {
                // All ones, which unshaped would be the same level for ever.
                tx.give(vec![0xff; 4000]);
            }
            tx.next_sample();
            worst = worst.max(tx.sum.abs());
        }
        assert_eq!(tx.id(), 1);
        // The sum of every level ever sent never gets beyond one block's.
        assert!(worst < 2.0 * DC_BLOCK as f64, "running sum reached {worst}");
    }

    #[test]
    fn qam_measures_a_line_loads_it_and_carries_a_stream_each_way() {
        for &(snr, ppm) in &[(45.0, 0.0), (45.0, 70.0), (62.0, -40.0)] {
            let mut pair = Pair::new(Shape::qam(48_000.0).unwrap(), snr, ppm, 0.0);
            let (to_b, to_a) = (stream(1, 200_000), stream(2, 60_000));
            pair.a.write(&to_b);
            pair.b.write(&to_a);
            pair.run(22.0);
            let rx = &pair.b.channels[0].rx;
            // The noise is spread over the whole 24 kHz and the receive
            // filter passes 16 kHz of it.
            let at_slicer = snr + 10.0 * (24_000.0 / BAUD).log10();
            assert!(
                (rx.snr_db() - at_slicer).abs() < 1.5,
                "expected {at_slicer:.1}, measured {:.1} at {ppm} ppm",
                rx.snr_db()
            );
            assert!((rx.clock_ppm() - ppm).abs() < 2.0, "asked {ppm}, found {:.2}", rx.clock_ppm());
            let bits = pair.a.channels[0].tx.table().bits[0];
            let expect = ((1.0 + 10f64.powf((at_slicer - GAP_DB) / 10.0)).log2()).floor() as u8;
            let b = &pair.b.channels[0];
            // That is what a bare grid would carry. A code carries one
            // more, or two.
            assert!(
                bits >= expect.saturating_sub(1) && bits <= expect + 2,
                "{bits} bits at {snr} dB {ppm} ppm, expected {expect}: {:?}, clipped {}, losses {}, got {}",
                b.tally,
                pair.a.channels[0].tx.clipped,
                b.rx.losses,
                pair.at_b.len()
            );
            assert!(pair.at_b == to_b, "{} of {} octets at {snr} dB, {ppm} ppm", pair.at_b.len(), to_b.len());
            assert!(pair.at_a == to_a);
            // A block or two may go by before the sync word has said which
            // way up the constellation is.
            assert!(pair.b.channels[0].tally.failed < 10, "{snr} dB, {ppm} ppm");
        }
    }

    /// A line as good as a telephone call is at its best, where a bare
    /// grid carries nine bits a symbol: the receiver asks for the trellis
    /// code, which carries ten and a half, in eighths of a bit, and the
    /// stream arrives whole.
    #[test]
    fn a_line_at_38_db_gets_the_trellis_code_and_a_bit_and_a_half_more() {
        // 38 dB at the slicer is 36.2 dB over the whole band.
        let shape = Shape::qam(48_000.0).unwrap();
        let mut pair = Pair::new(shape.clone(), 36.2, 20.0, 0.0);
        let (to_b, to_a) = (stream(5, 400_000), stream(6, 100_000));
        pair.a.write(&to_b);
        pair.b.write(&to_a);
        pair.run(30.0);
        let rx = &pair.b.channels[0].rx;
        assert!((rx.snr_db() - 38.0).abs() < 1.0, "measured {:.1} dB", rx.snr_db());
        let table = pair.a.channels[0].tx.table().clone();
        let frame = shape.coded(&table).expect("a table for the trellis code");
        assert!((80..=90).contains(&frame), "{frame} bits to eight symbols");
        // What a bare grid would have been asked for on the same line.
        let bare = Table { parity: 0, bits: vec![9] };
        assert!(shape.net(&table) > 1.12 * shape.net(&bare), "{} against {}", shape.net(&table), shape.net(&bare));
        assert!(pair.at_b == to_b, "{} of {} octets", pair.at_b.len(), to_b.len());
        assert!(pair.at_a == to_a);
        // The code is asked to work near its limit, and the odd block
        // that it reads wrong is sent again; but only the odd one.
        let tally = pair.b.channels[0].tally;
        assert!(tally.failed * 50 < tally.words, "{tally:?}");
    }

    /// A line as good as a sound card lead: the receiver asks for the
    /// low-density code, which carries three-quarters of a bit a symbol
    /// more than the trellis code would, and the stream arrives whole.
    #[test]
    fn a_line_at_66_db_gets_the_low_density_code() {
        let shape = Shape::qam(48_000.0).unwrap();
        let mut pair = Pair::new(shape.clone(), 64.2, 0.0, 0.0);
        let (to_b, to_a) = (stream(5, 900_000), stream(6, 300_000));
        pair.a.write(&to_b);
        pair.b.write(&to_a);
        pair.run(40.0);
        let rx = &pair.b.channels[0].rx;
        assert!((rx.snr_db() - 66.0).abs() < 1.0, "measured {:.1} dB", rx.snr_db());
        let table = pair.a.channels[0].tx.table().clone();
        let frame = shape.ldpc(&table).expect("a table for the low-density code");
        // 66 dB less 4.2 is 20.5 bits a symbol.
        assert!((160..=166).contains(&frame), "{frame} bits to eight symbols");
        assert_eq!(shape.coded(&table), None);
        // What the trellis code would have been asked for.
        let trellis = Shape::coded_table(158, 0);
        assert!(shape.net(&table) > 1.025 * shape.net(&trellis), "{} against {}", shape.net(&table), shape.net(&trellis));
        assert!(pair.at_b == to_b, "{} of {} octets", pair.at_b.len(), to_b.len());
        assert!(pair.at_a == to_a);
        let tally = pair.b.channels[0].tally;
        assert!(tally.failed * 100 < tally.words, "{tally:?}");
    }

    /// A table for the trellis code says how many bits a frame of eight
    /// symbols carries, and a block's worth is that less what its last
    /// symbols give up.
    #[test]
    fn a_table_for_the_trellis_code_counts_its_bits_in_eighths() {
        let shape = Shape::qam(48_000.0).unwrap();
        let table = Shape::coded_table(85, 2);
        assert_eq!(table.bits, vec![10, 5]);
        assert_eq!(shape.coded(&table), Some(85));
        assert_eq!(shape.coded(&Table { parity: 2, bits: vec![10] }), None);
        assert_eq!(Shape::pcm(48_000.0).unwrap().coded(&table), None);
        // One group is enough for a block: 31 frames, less the tail.
        assert_eq!(shape.block(&table), 1);
        let layout = shape.layout(&table).expect("a layout");
        assert_eq!(layout.capacity(), (31 * 85 - 2 * trellis::TAIL) / 8);
        // Through a frame, as the far end is told it.
        assert_eq!(Table::decode(&table.encode()), Some(table));
    }

    /// A line with 8 dB at the slicer, where a code of sixteen check octets
    /// carries nothing: a sixteenth of four points' worth come out wrong.
    /// The receiver asks for a code that is mostly checks, and the stream
    /// arrives.
    #[test]
    fn a_noisy_line_gets_a_code_that_is_mostly_checks() {
        // 8 dB at the slicer is 6.2 dB over the whole band.
        let mut pair = Pair::new(Shape::qam(48_000.0).unwrap(), 6.2, 0.0, 0.0);
        let to_b = stream(3, 8_000);
        pair.a.write(&to_b);
        pair.run(30.0);
        let rx = &pair.b.channels[0].rx;
        assert!((rx.snr_db() - 8.0).abs() < 1.5, "measured {:.1} dB", rx.snr_db());
        let table = pair.a.channels[0].tx.table().clone();
        let layout = rx.shape().layout(&table).expect("a layout");
        let (n, k) = layout.code();
        assert_eq!(table.bits[0], 2);
        assert!(k * 2 <= n + 2, "a code of {k}/{n} at 8 dB");
        assert!(pair.at_b == to_b, "{} of {} octets", pair.at_b.len(), to_b.len());
    }

    #[test]
    fn pcm_carries_a_stream_through_a_coupling_capacitor() {
        for &(snr, ppm) in &[(40.0, 0.0), (55.0, 50.0)] {
            let mut pair = Pair::new(Shape::pcm(48_000.0).unwrap(), snr, ppm, 10.0);
            let (to_b, to_a) = (stream(3, 80_000), stream(4, 40_000));
            pair.a.write(&to_b);
            pair.b.write(&to_a);
            pair.run(22.0);
            let bits = pair.a.channels[0].tx.table().bits[0];
            assert!(bits >= 4, "{bits} bits a level at {snr} dB");
            let b = &pair.b.channels[0];
            assert!(
                pair.at_b == to_b,
                "{} of {} octets at {snr} dB, {ppm} ppm: {bits} bits, {:?}, snr {:.1}, resent {}",
                pair.at_b.len(),
                to_b.len(),
                b.tally,
                b.rx.snr_db(),
                pair.a.arq.resent
            );
            let a = &pair.a.channels[0];
            assert!(
                pair.at_a == to_a,
                "{} of {} octets back at {snr} dB, {ppm} ppm: {} bits, {:?}, snr {:.1}, clock {:.1}, losses {}",
                pair.at_a.len(),
                to_a.len(),
                pair.b.channels[0].tx.table().bits[0],
                a.tally,
                a.rx.snr_db(),
                a.rx.clock_ppm(),
                a.rx.losses
            );
        }
    }

    #[test]
    fn the_modes_run_at_four_times_the_rate_too() {
        let mut pair = Pair::new(Shape::qam(192_000.0).unwrap(), 50.0, 20.0, 0.0);
        let to_b = stream(5, 60_000);
        pair.a.write(&to_b);
        pair.run(12.0);
        let b = &pair.b.channels[0];
        assert!(
            pair.at_b == to_b,
            "{} of {} octets: {:?}, snr {:.1}, clock {:.1}",
            pair.at_b.len(),
            to_b.len(),
            b.tally,
            b.rx.snr_db(),
            b.rx.clock_ppm()
        );
    }
}
