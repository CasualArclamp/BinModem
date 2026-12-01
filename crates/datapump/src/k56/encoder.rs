//! K56flex's data mode downstream: data bits to PCM codes, eight to a frame.
//!
//! libv90modem's `docs/history/k56-facts.md`, "Data" and "Robbed bits",
//! which take the procedure from D-Modem's reading of SM56's decoder. Per
//! frame: the frame's data bits are scrambled (GPA, one at a time, the
//! least significant bit of each octet first), the low K' bits are the
//! shell index, which V.34's shell mapper (9.4/V.34) turns into eight rings,
//! and the rest give each symbol its sign and its point within the ring's
//! group. Every r-th symbol is a shaping one: no sign bit, and its sign
//! keeps the running sum of the codes near zero.
//!
//! A code is a magnitude index m (0 the smallest mu-law level, 127 the
//! largest) with bit 7 set when it is positive ([`super::Code`]).

use super::Code;
use super::tables::{LEVELS, RATES, RINGS, ROBBED_LOSS, Rate};
use crate::v34::shell::Shell;

/// Symbols in a frame.
pub const FRAME: usize = 8;
/// Frames in B1, whose data bits are all ones ("Phase 4", "B1").
pub const B1_FRAMES: usize = 6;
/// The data rates, in bit/s: 32000 + 2000 i.
pub const fn rate_of(index: usize) -> u32 {
    32_000 + 2_000 * index as u32
}

/// V.34's downstream scrambler, `1 + x^-5 + x^-23` (GPA, 7.2/V.34): each
/// output bit is the input bit xor the outputs five and twenty-three bits
/// back. The register is every output so far, the newest in bit 0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gpa {
    pub hist: u64,
}

impl Gpa {
    pub fn scramble(&mut self, bit: bool) -> bool {
        let out = bit ^ (self.hist >> 4 & 1 == 1) ^ (self.hist >> 22 & 1 == 1);
        self.hist = (self.hist << 1) | u64::from(out);
        out
    }

    /// The inverse, for a receiver: the register holds what arrived.
    pub fn descramble(&mut self, bit: bool) -> bool {
        let out = bit ^ (self.hist >> 4 & 1 == 1) ^ (self.hist >> 22 & 1 == 1);
        self.hist = (self.hist << 1) | u64::from(bit);
        out
    }

    /// Bit `n` of the register: the output `n` bits before the newest.
    pub fn bit(&self, n: u32) -> bool {
        self.hist >> n & 1 == 1
    }
}

/// What the line does to the codes, as the client's J24 reports it: the
/// digital pad (0 none, 1 3 dB, 2 6 dB) and the six-symbol robbed-bit mask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Line {
    pub pad: usize,
    pub robbed: u8,
}

impl Line {
    /// From the J24 octet: bits 0 to 5 the robbed symbols, 6 and 7 the pad
    /// ("Upstream and J24"). A pad of 3 is not defined: None.
    pub fn from_octet(octet: u8) -> Option<Self> {
        let pad = usize::from(octet >> 6);
        (pad < 3).then_some(Self { pad, robbed: octet & 0x3f })
    }
}

/// The encoder of one data mode: built afresh at each data start, so that
/// its scrambler, running sum, shaping count and frame cycle all start from
/// zero (Ruling C4 of the facts).
#[derive(Debug, Clone)]
pub struct Encoder {
    index: usize,
    rate: Rate,
    pad: usize,
    shell: Shell,
    /// The robbed mask in force: none at 32000 and 34000, and five of six
    /// taken as all six ("Robbed bits").
    robbed: u8,
    scrambler: Gpa,
    sum: i64,
    /// Data symbols sent.
    symbols: u64,
    /// The frame's place in the three-frame cycle of 24 symbols.
    frame: usize,
}

impl Encoder {
    /// `index` is the rate's, 0 (32000) to 12 (56000).
    pub fn new(index: usize, line: Line) -> Self {
        let rate = RATES[index];
        let pad = line.pad.min(2);
        let mut robbed = if rate.q == 0 { 0 } else { line.robbed & 0x3f };
        if robbed.count_ones() == 5 {
            robbed = 0x3f;
        }
        Self {
            index,
            rate,
            pad,
            shell: Shell::new(rate.m[pad]),
            robbed,
            scrambler: Gpa::default(),
            sum: 0,
            symbols: 0,
            frame: 0,
        }
    }

    pub fn rate(&self) -> u32 {
        rate_of(self.index)
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn line(&self) -> Line {
        Line { pad: self.pad, robbed: self.robbed }
    }

    /// The constellation of this rate and pad.
    pub fn levels(&self) -> &'static [u8] {
        LEVELS[self.pad][self.index]
    }

    /// Whether symbol `i` of the frame at `frame` in the cycle is robbed.
    fn robbed_at(&self, frame: usize, i: usize) -> bool {
        self.robbed >> ((FRAME * frame + i) % 6) & 1 == 1
    }

    /// Robbed symbols in six, in the frame, the loss a frame, and the shell
    /// index's bits and shift for the frame at `frame` in the cycle.
    fn plan(&self, frame: usize) -> Plan {
        let n6 = self.robbed.count_ones();
        let n = (0..FRAME).filter(|&i| self.robbed_at(frame, i)).count() as u32;
        let loss = ROBBED_LOSS[n6 as usize];
        let full = self.rate().div_ceil(1000);
        if n6 == 3 {
            Plan { bits: full - n, shell_bits: self.rate.k, shift: 0 }
        } else {
            Plan { bits: full - loss, shell_bits: self.rate.k - (loss - n), shift: loss - n }
        }
    }

    /// Data bits the next frame takes.
    pub fn frame_bits(&self) -> usize {
        self.plan(self.frame).bits as usize
    }

    /// One frame: exactly [`Self::frame_bits`] data bits, in time order, to
    /// eight codes.
    pub fn frame(&mut self, bits: &[bool]) -> [Code; FRAME] {
        let plan = self.plan(self.frame);
        debug_assert_eq!(bits.len(), plan.bits as usize);
        let mut w = 0u64;
        for (i, &bit) in bits.iter().enumerate() {
            w |= u64::from(self.scrambler.scramble(bit)) << i;
        }
        let shell_index = (w & ((1u64 << plan.shell_bits) - 1)) << plan.shift;
        let mut u = w >> plan.shell_bits;
        let mut take = |n: u32| -> u64 {
            let v = u & ((1u64 << n) - 1);
            u >>= n;
            v
        };
        let rings = self.shell.map(shell_index);
        let q = self.rate.q;
        let ring_order = RINGS[self.pad][self.index];
        let levels = LEVELS[self.pad][self.index];
        let mut codes = [0; FRAME];
        for (i, code) in codes.iter_mut().enumerate() {
            let group = u64::from(ring_order[rings[i]]);
            let robbed = self.robbed_at(self.frame, i);
            let shaping = (self.symbols + 1).is_multiple_of(u64::from(self.rate.r));
            let positive = if shaping { self.sum <= 0 } else { take(1) == 1 };
            let low = if robbed { take(q - 1) << 1 } else { take(q) };
            let point = (group << q) | low;
            let m = levels[point as usize];
            *code = if positive { m | 0x80 } else { m };
            self.sum += i64::from(super::value(*code));
            self.symbols += 1;
        }
        self.frame = (self.frame + 1) % 3;
        codes
    }
}

#[derive(Debug, Clone, Copy)]
struct Plan {
    bits: u32,
    shell_bits: u32,
    shift: u32,
}

/// The inverse of [`Encoder`], for the tests: what a client's decoder does.
#[derive(Debug, Clone)]
pub struct Decoder {
    encoder: Encoder,
}

impl Decoder {
    pub fn new(index: usize, line: Line) -> Self {
        Self { encoder: Encoder::new(index, line) }
    }

    /// Eight codes back to the frame's data bits. A code that is no point of
    /// the constellation gives None.
    pub fn frame(&mut self, codes: &[Code; FRAME]) -> Option<Vec<bool>> {
        let e = &mut self.encoder;
        let plan = e.plan(e.frame);
        let q = e.rate.q;
        let ring_order = RINGS[e.pad][e.index];
        let levels = LEVELS[e.pad][e.index];
        let mut rings = [0usize; FRAME];
        let mut u = 0u64;
        let mut at = 0u32;
        let mut put = |v: u64, n: u32| {
            u |= v << at;
            at += n;
        };
        for (i, &code) in codes.iter().enumerate() {
            let robbed = e.robbed_at(e.frame, i);
            let shaping = (e.symbols + 1).is_multiple_of(u64::from(e.rate.r));
            let point = levels.iter().position(|&l| l == code & 0x7f)? as u64;
            let group = (point >> q) as u8;
            rings[i] = ring_order.iter().position(|&g| g == group)?;
            if !shaping {
                put(u64::from(code & 0x80 != 0), 1);
            }
            let low = point & ((1u64 << q) - 1);
            if robbed {
                put(low >> 1, q - 1);
            } else {
                put(low, q);
            }
            e.sum += i64::from(super::value(code));
            e.symbols += 1;
        }
        let shell_index = e.shell.unmap(rings) >> plan.shift;
        let w = shell_index | (u << plan.shell_bits);
        e.frame = (e.frame + 1) % 3;
        Some((0..plan.bits).map(|i| e.scrambler.descramble(w >> i & 1 == 1)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xorshift(x: &mut u32) -> bool {
        *x ^= *x << 13;
        *x ^= *x >> 17;
        *x ^= *x << 5;
        *x & 1 == 1
    }

    /// "Bits per frame = K + 8 q + 8 - 8/r": R/1000 on a clean line.
    #[test]
    fn a_clean_frame_carries_the_rate_in_kbit() {
        for index in 0..13 {
            let e = Encoder::new(index, Line::default());
            assert_eq!(e.frame_bits() as u32 * 1000, rate_of(index));
        }
    }

    /// Every rate, pad and robbed-bit mask: what is sent comes back, and the
    /// bits a frame follow the facts' loss over each cycle of three frames.
    #[test]
    fn every_rate_pad_and_mask_decodes_to_what_was_sent() {
        for index in 0..13 {
            for pad in 0..3 {
                for robbed in 0..64u8 {
                    let line = Line { pad, robbed };
                    let mut enc = Encoder::new(index, line);
                    let mut dec = Decoder::new(index, line);
                    let mut x = 1u32;
                    let mut cycle = 0;
                    for f in 0..30 {
                        let n = enc.frame_bits();
                        cycle += n;
                        let bits: Vec<bool> = (0..n).map(|_| xorshift(&mut x)).collect();
                        let codes = enc.frame(&bits);
                        // A robbed symbol's lowest bit is always 0 on the wire.
                        for (i, c) in codes.iter().enumerate() {
                            if enc.robbed >> ((8 * (f % 3) + i) % 6) & 1 == 1 {
                                let p = enc.levels().iter().position(|&l| l == c & 0x7f).unwrap();
                                assert_eq!(p & 1, 0, "rate {index} pad {pad} mask {robbed:02x}");
                            }
                        }
                        let back = dec.frame(&codes).expect("codes of the constellation");
                        assert_eq!(back, bits, "rate {index} pad {pad} mask {robbed:02x} frame {f}");
                        if f % 3 == 2 {
                            let n6 = enc.robbed.count_ones();
                            let loss = if n6 == 3 { 4 } else { ROBBED_LOSS[n6 as usize] };
                            assert_eq!(cycle as u32, 3 * (rate_of(index) / 1000 - loss));
                            cycle = 0;
                        }
                    }
                }
            }
        }
    }

    /// The shaping symbols hold the running sum near zero: over a long run
    /// of random data it never strays far.
    #[test]
    fn the_running_sum_stays_near_zero() {
        for index in [0, 6, 8, 12] {
            let mut enc = Encoder::new(index, Line::default());
            let mut x = 7u32;
            let mut worst = 0i64;
            for _ in 0..2000 {
                let bits: Vec<bool> = (0..enc.frame_bits()).map(|_| xorshift(&mut x)).collect();
                enc.frame(&bits);
                worst = worst.max(enc.sum.abs());
            }
            assert!(worst < 64 * 8159, "rate {index}: {worst}");
        }
    }
}
