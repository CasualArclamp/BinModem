//! The V.26 family: 2400 bit/s, four-phase differential PSK on 1800 Hz at
//! 1200 baud, with a 1200 bit/s fall-back.
//!
//! Three Recommendations share the one line signal and differ in how they
//! use the line:
//!
//! - V.26: 2400 bit/s duplex on a four-wire leased circuit (clause 1). Two
//!   codings, alternative A and alternative B (Table 1/V.26). No scrambler.
//! - V.26 bis: 2400 or 1200 bit/s on the switched network, half duplex
//!   (clause 1). Alternative B at 2400 (2.4.1); at 1200, two phases, a ZERO
//!   for +90 degrees and a ONE for +270 (2.5.1). No scrambler.
//! - V.26 ter: 2400 or 1200 bit/s duplex on two wires, by echo cancellation
//!   (clause 1). Alternative A at 2400 (Table 1/V.26 ter); at 1200 a ZERO is
//!   no phase change and a ONE is 180 degrees (Table 2/V.26 ter). A
//!   scrambler in each direction (clause 5), and an operating sequence that
//!   selects the rate and trains the echo cancellers (6.3), in `ter.rs`.
//!
//! The transmitter and receiver here serve all three. The receiver needs no
//! training sequence (V.26 ter 2.3: an adaptive equaliser "shall be able to
//! converge on data signals at 2400 bit/s without a training sequence"): it
//! equalises blind, by the constant-modulus rule, and decides on the phase
//! change from one symbol to the next.

mod modem;
mod receiver;
pub mod ter;

pub use modem::{Modem, Plan};
pub use receiver::Receiver;

use std::collections::VecDeque;

use dsp::{Nco, rrc_at};

use crate::v32::{Mode as ScramblerMode, Scrambler};

/// V.26 2.1, V.26 bis 2.1, V.26 ter 2.1: "The carrier frequency is to be
/// 1800 +/- 1 Hz."
pub const CARRIER: f64 = 1800.0;

/// V.26 clause 3, V.26 bis 2.4.3 and 2.5.2, V.26 ter 2.5.1: 1200 baud at
/// both rates.
pub const BAUD: f64 = 1200.0;

/// V.26 ter 2.4: "A 100% raised cosine amplitude spectrum shaping is
/// equally divided between the receiver and transmitter." V.26 and V.26 bis
/// do not give a shape; they use the same one here, which puts the signal
/// between 1200 Hz and 2400 Hz.
pub const ROLLOFF: f64 = 1.0;

/// Symbols either side of centre that the shaping pulse reaches.
const SPAN: usize = 6;

/// How the bits of a symbol become a phase change, in eighths of a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coding {
    /// 2400 bit/s, Table 1/V.26 alternative A and Table 1/V.26 ter:
    /// 00 0, 01 90, 11 180, 10 270 degrees.
    A,
    /// 2400 bit/s, Table 1/V.26 alternative B and Table 1/V.26 bis:
    /// 00 45, 01 135, 11 225, 10 315 degrees.
    B,
    /// 1200 bit/s, V.26 bis 2.5.1: 0 is +90 degrees, 1 is +270.
    Bis1200,
    /// 1200 bit/s, Table 2/V.26 ter: 0 is no change, 1 is 180 degrees.
    Ter1200,
}

/// Table 1 of V.26, V.26 bis and V.26 ter, indexed by the dibit read as a
/// binary number with the first bit in time on the left: the phase change
/// in eighths of a turn for alternative A.
const DIBIT_A: [u8; 4] = [0, 2, 6, 4];

impl Coding {
    /// Bits carried by each symbol.
    pub fn bits(self) -> usize {
        match self {
            Self::A | Self::B => 2,
            Self::Bis1200 | Self::Ter1200 => 1,
        }
    }

    pub fn bits_per_second(self) -> u32 {
        self.bits() as u32 * BAUD as u32
    }

    /// Whether the phase changes are odd eighths, which puts each symbol on
    /// the other of two square lattices from the one before.
    fn odd(self) -> bool {
        self == Self::B
    }

    /// The phase change for one symbol's bits, first in time first.
    pub fn turn(self, bits: &[bool]) -> u8 {
        match self {
            Self::A | Self::B => {
                let dibit = usize::from(bits[0]) << 1 | usize::from(bits[1]);
                DIBIT_A[dibit] + u8::from(self.odd())
            }
            Self::Bis1200 => {
                if bits[0] { 6 } else { 2 }
            }
            Self::Ter1200 => {
                if bits[0] { 4 } else { 0 }
            }
        }
    }

    /// The bits that ask for a phase change of `quarters` quarter turns, as
    /// the receiver measures it: after the eighth that alternative B adds to
    /// every symbol has been taken out.
    ///
    /// A change the coding never makes -- 90 degrees at 1200 bit/s on V.26
    /// ter, say -- is a symbol error, and decodes as the nearer of the two
    /// that it does make.
    pub fn bits_of(self, quarters: u8, out: &mut Vec<bool>) {
        let quarters = quarters & 3;
        match self {
            Self::A | Self::B => {
                let dibit = match quarters {
                    0 => 0b00,
                    1 => 0b01,
                    2 => 0b11,
                    _ => 0b10,
                };
                out.push(dibit & 0b10 != 0);
                out.push(dibit & 0b01 != 0);
            }
            // 90 degrees is a ZERO and 270 a ONE; a change of nothing or of
            // 180 degrees is neither.
            Self::Bis1200 => out.push(quarters >= 2),
            // Nothing is a ZERO, 180 degrees a ONE.
            Self::Ter1200 => out.push(quarters == 2),
        }
    }

    /// Whether the coding ever makes a change of `quarters` quarter turns,
    /// as the receiver measures it.
    pub fn makes(self, quarters: u8) -> bool {
        match self {
            Self::A | Self::B => true,
            Self::Bis1200 => quarters & 1 == 1,
            Self::Ter1200 => quarters & 1 == 0,
        }
    }

    /// The bits that make the synchronizing signal of V.26 2.4 and V.26 bis
    /// 2.4.2: "the continuous transmission of dibit 11". At 1200 bit/s, a
    /// ONE.
    pub fn sync_bits(self) -> &'static [bool] {
        match self.bits() {
            2 => &[true, true],
            _ => &[true],
        }
    }
}

/// What the transmitter sends when its queue is empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fill {
    /// Nothing: the carrier goes off.
    Silence,
    /// Continuous 180 degree reversals, whatever the coding (V.26 ter
    /// 2.7.1, segment 1 of the synchronizing signal).
    Reversals,
    /// A constant bit, through the scrambler if there is one: binary ones
    /// are the idle line, and V.26 bis's synchronizing signal; scrambled
    /// zeros are part of V.26 ter's operating sequence.
    Bits(bool),
}

/// The level a symbol goes out at: a root mean square of 0.707, as every
/// other transmitter in this modem.
const LEVEL: f64 = 1.0;

/// Transmitter for all three.
#[derive(Debug)]
pub struct Transmitter {
    fs: f64,
    coding: Coding,
    scrambler: Option<Scrambler>,
    nco: Nco,
    fill: Fill,
    pending: VecDeque<bool>,
    /// The phase of the last symbol, in eighths of a turn.
    eighths: u8,
    /// Symbols in the shaping pulse, oldest first.
    history: Vec<(f64, f64)>,
    /// Position within the current symbol, in symbols.
    phase: f64,
    /// The level, for a turn that fades out.
    gain: f64,
    /// 180 degree reversals still to send ahead of the queue.
    reversals: usize,
    last: (f64, f64),
}

impl Transmitter {
    pub fn new(coding: Coding, fs: f64) -> Self {
        Self {
            fs,
            coding,
            scrambler: None,
            nco: Nco::new(CARRIER, fs),
            fill: Fill::Silence,
            pending: VecDeque::new(),
            eighths: 0,
            history: vec![(0.0, 0.0); 2 * SPAN + 1],
            phase: 0.0,
            gain: 1.0,
            reversals: 0,
            last: (0.0, 0.0),
        }
    }

    pub fn coding(&self) -> Coding {
        self.coding
    }

    /// Change the coding from the next symbol on.
    pub fn set_coding(&mut self, coding: Coding) {
        self.coding = coding;
    }

    /// Scramble with this direction's polynomial (V.26 ter clause 5), or
    /// not at all.
    pub fn set_scrambler(&mut self, mode: Option<ScramblerMode>) {
        self.scrambler = mode.map(Scrambler::new);
    }

    pub fn set_fill(&mut self, fill: Fill) {
        self.fill = fill;
    }

    pub fn fill(&self) -> Fill {
        self.fill
    }

    pub fn set_gain(&mut self, gain: f64) {
        self.gain = gain;
    }

    pub fn push_bits(&mut self, bits: &[bool]) {
        self.pending.extend(bits.iter().copied());
    }

    pub fn pending_bits(&self) -> usize {
        self.pending.len()
    }

    /// Drop the queue, and any reversals still to go.
    pub fn clear(&mut self) {
        self.pending.clear();
        self.reversals = 0;
    }

    /// Send `count` 180 degree reversals ahead of the queue, whatever the
    /// coding: segment 1 of V.26 ter's synchronizing signals (2.7.1).
    pub fn push_reversals(&mut self, count: usize) {
        self.reversals += count;
    }

    /// Whether everything asked for has gone out: the reversals and the
    /// queue.
    pub fn drained(&self) -> bool {
        self.reversals == 0 && self.pending.is_empty()
    }

    /// Whether anything is still on the line: a symbol, or the tail of one.
    pub fn is_sounding(&self) -> bool {
        self.history.iter().any(|&p| p != (0.0, 0.0))
    }

    /// The point most recently sent.
    pub fn last_point(&self) -> (f64, f64) {
        self.last
    }

    fn bit(&mut self) -> bool {
        let raw = match self.pending.pop_front() {
            Some(bit) => bit,
            None => match self.fill {
                Fill::Bits(bit) => bit,
                _ => true,
            },
        };
        match self.scrambler.as_mut() {
            Some(s) => s.scramble(raw),
            None => raw,
        }
    }

    fn next_symbol(&mut self) -> (f64, f64) {
        if self.reversals > 0 {
            self.reversals -= 1;
            self.eighths = (self.eighths + 4) & 7;
            return self.point();
        }
        if self.pending.is_empty() {
            match self.fill {
                Fill::Silence => return (0.0, 0.0),
                Fill::Reversals => {
                    self.eighths = (self.eighths + 4) & 7;
                    return self.point();
                }
                Fill::Bits(_) => {}
            }
        }
        let mut bits = [false; 2];
        for b in bits.iter_mut().take(self.coding.bits()) {
            *b = self.bit();
        }
        let turn = self.coding.turn(&bits[..self.coding.bits()]);
        self.eighths = (self.eighths + turn) & 7;
        self.point()
    }

    fn point(&self) -> (f64, f64) {
        let angle = std::f64::consts::TAU * f64::from(self.eighths) / 8.0;
        (angle.cos(), angle.sin())
    }

    pub fn next_sample(&mut self) -> f64 {
        self.phase += BAUD / self.fs;
        while self.phase >= 1.0 {
            self.phase -= 1.0;
            self.history.remove(0);
            let symbol = self.next_symbol();
            self.history.push(symbol);
            self.last = symbol;
        }
        let (cos, sin) = self.nco.step();
        if !self.is_sounding() {
            return 0.0;
        }
        let centre = SPAN as f64;
        let mut baseband = (0.0, 0.0);
        for (i, &(re, im)) in self.history.iter().enumerate() {
            let tap = rrc_at(self.phase + centre - i as f64, ROLLOFF);
            baseband.0 += re * tap;
            baseband.1 += im * tap;
        }
        LEVEL * self.gain * (baseband.0 * cos - baseband.1 * sin)
    }
}

/// The rates of a V.26 call, for the modem above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Negotiating,
    Connected(u32),
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_codings_are_the_tables() {
        // Table 1/V.26: alternative A 0, 90, 180, 270 and alternative B 45,
        // 135, 225, 315 degrees, for 00, 01, 11, 10.
        let dibits = [[false, false], [false, true], [true, true], [true, false]];
        let a: Vec<u32> = dibits.iter().map(|d| u32::from(Coding::A.turn(d)) * 45).collect();
        let b: Vec<u32> = dibits.iter().map(|d| u32::from(Coding::B.turn(d)) * 45).collect();
        assert_eq!(a, [0, 90, 180, 270]);
        assert_eq!(b, [45, 135, 225, 315]);
        // V.26 bis 2.5.1 and Table 2/V.26 ter.
        assert_eq!(Coding::Bis1200.turn(&[false]) * 45, 90);
        assert_eq!(Coding::Bis1200.turn(&[true]) as u32 * 45, 270);
        assert_eq!(Coding::Ter1200.turn(&[false]), 0);
        assert_eq!(Coding::Ter1200.turn(&[true]) * 45, 180);
    }

    #[test]
    fn every_change_decodes_to_the_bits_that_asked_for_it() {
        for coding in [Coding::A, Coding::B, Coding::Bis1200, Coding::Ter1200] {
            let n = coding.bits();
            for value in 0..(1u8 << n) {
                let bits: Vec<bool> = (0..n).rev().map(|i| value >> i & 1 == 1).collect();
                // The receiver takes alternative B's extra eighth out first.
                let quarters = (coding.turn(&bits) - u8::from(coding.odd())) / 2;
                let mut out = Vec::new();
                coding.bits_of(quarters, &mut out);
                assert_eq!(out, bits, "{coding:?}");
            }
        }
    }

    #[test]
    fn the_spectrum_is_the_one_v26_ter_2_4_gives() {
        // "The energy density at 1200 Hz and 2400 Hz shall be attenuated
        // 3.0 dB +/- 2.0 dB with respect to the maximum energy density",
        // and with a 100% roll-off nothing reaches below 600 Hz or above
        // 3000 Hz.
        let fs = 16_000.0;
        let mut tx = Transmitter::new(Coding::A, fs);
        tx.set_scrambler(Some(ScramblerMode::Call));
        tx.set_fill(Fill::Bits(true));
        let n = 1024;
        let samples: Vec<f64> = (0..n * 32).map(|_| tx.next_sample()).collect();
        let power = samples.iter().map(|x| x * x).sum::<f64>() / samples.len() as f64;
        assert!((power - 0.5).abs() < 0.1, "power {power}");
        // A periodogram, Hann windowed and averaged over 32 blocks.
        let density = |f: f64| -> f64 {
            let mut total = 0.0;
            for block in samples.chunks(n) {
                let (mut re, mut im) = (0.0, 0.0);
                for (k, &x) in block.iter().enumerate() {
                    let hann = 0.5 - 0.5 * (std::f64::consts::TAU * k as f64 / n as f64).cos();
                    let w = std::f64::consts::TAU * f * k as f64 / fs;
                    re += hann * x * w.cos();
                    im += hann * x * w.sin();
                }
                total += re * re + im * im;
            }
            total
        };
        let centre = density(1800.0);
        for edge in [1200.0, 2400.0] {
            let db = 10.0 * (density(edge) / centre).log10();
            assert!((db + 3.0).abs() <= 2.0, "{edge} Hz is {db:.1} dB");
        }
        for out in [300.0, 450.0, 3150.0, 3500.0] {
            let db = 10.0 * (density(out) / centre).log10();
            assert!(db < -40.0, "{out} Hz is {db:.1} dB");
        }
    }
}
