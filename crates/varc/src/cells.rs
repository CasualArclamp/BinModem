//! The grid for the low-density code of [`crate::ldpc`]: which bits of a
//! symbol the code protects, and how the rest are shaped.
//!
//! A grid of a million points does not need a code on every bit. Only the
//! bits that tell neighbours apart are hard to read; a point sixteen steps
//! away is not mistaken for this one by any noise the line would be used
//! in. So, as 10GBASE-T does (IEEE 802.3an, 55.3.2.2.18):
//!
//! - **Four bits of each symbol are the code's.** Along each axis the
//!   points are numbered round and round in fours, and two bits say which
//!   of the four: 0, 1, 3, 2 in turn, so that neighbours differ in one bit.
//!   These are 7936 bits to a block of 1984 symbols, which is one codeword.
//! - **The rest pick a cell.** Sixteen points, one of each kind, make a
//!   square cell. Cells are ranked by how far their middles are from the
//!   middle of the grid, and the bits the code does not see say which
//!   cell: no code, since cells are four steps apart.
//! - **The cells are shaped** by the shell mapper of [`crate::trellis`]'s
//!   kind (V.34 9.4): rings of cells, a number for each frame of eight
//!   symbols, the numbers there are going to the frames of least energy.
//! - **Past what a list holds** each listed cell is a tile of 4, 16, 64
//!   cells, as the trellis code's grid has it.
//!
//! The receiver works out how sure it is of each of the code's bits from
//! where the symbol fell between the points, reads the codeword, and only
//! then, knowing which of the sixteen kinds each symbol's point is, takes
//! the nearest point of that kind and reads its cell.

use dsp::Complex;

use crate::ldpc;
use crate::map::{BitReader, BitWriter};

/// Symbols in a shell mapper's frame.
pub const FRAME: usize = 8;

/// Symbols in a block, which is one codeword at four bits a symbol, and
/// frames in it.
pub const BLOCK: usize = ldpc::LENGTH / 4;
const FRAMES: usize = BLOCK / FRAME;

/// Data bits of the code's in a frame, taken evenly: twenty-seven of the
/// thirty-two.
const CODED: u16 = (ldpc::DATA / FRAMES) as u16;

/// The fewest data bits a frame may carry, and the most: four and a half
/// a symbol, and twenty-five and three-eighths.
pub const LEAST: u16 = CODED + 9;
pub const MOST: u16 = CODED + LISTED + 6 * QUARTER;

/// The most bits of a frame that pick cells from a list, and what a frame
/// gains each time a cell becomes four.
const LISTED: u16 = 80;
const QUARTER: u16 = 2 * FRAME as u16;

/// A grid for one number of bits to the frame.
#[derive(Debug, Clone)]
pub struct Cells {
    frame_bits: u16,
    /// Of the bits the code does not see: those that pick a frame's eight
    /// rings, those that pick a cell within its ring each symbol, and how
    /// many times each listed cell was quartered.
    shell_bits: u32,
    inner_bits: u32,
    fine: u32,
    rings: usize,
    /// The listed cells, innermost first.
    cells: Vec<(i16, i16)>,
    /// Where each cell comes in the list, over a square of `2 * half` a
    /// side; `u16::MAX` for a cell that is not listed.
    rank: Vec<u16>,
    half: i32,
    /// What to multiply the odd whole numbers by for unit power.
    scale: f64,
    reach: f64,
    g2: Vec<u64>,
    g4: Vec<u64>,
    g8: Vec<u64>,
    below: Vec<u64>,
}

fn convolve(a: &[u64], b: &[u64]) -> Vec<u64> {
    let mut out = vec![0u64; a.len() + b.len() - 1];
    for (i, x) in a.iter().enumerate() {
        for (j, y) in b.iter().enumerate() {
            out[i + j] += x * y;
        }
    }
    out
}

/// Which of the four along an axis two bits say, and back: neighbours
/// differ in one bit, and so do the last and the first.
const KIND: [usize; 4] = [0, 1, 3, 2];
const BITS: [u32; 4] = [0, 1, 3, 2];

impl Cells {
    /// The grid for `frame_bits` data bits to a frame of eight symbols,
    /// between [`LEAST`] and [`MOST`].
    pub fn new(frame_bits: u16) -> Self {
        let frame_bits = frame_bits.clamp(LEAST, MOST);
        let free = frame_bits - CODED;
        let fine = u32::from(free.saturating_sub(LISTED).div_ceil(QUARTER));
        let rest = u32::from(free) - fine * u32::from(QUARTER);
        let inner_bits = (rest / FRAME as u32).saturating_sub(3);
        let shell_bits = rest - FRAME as u32 * inner_bits;
        let rings = if shell_bits == 0 { 1 } else { (1.2 * 2f64.powf(f64::from(shell_bits) / FRAME as f64)).ceil() as usize };
        let each = rings << inner_bits;

        // Every cell near enough the middle to be wanted, by how far its
        // own middle is from it. Cell (a, b) holds the odd numbers from
        // 8a + 1 to 8a + 7 each way.
        let half = ((each as f64 / std::f64::consts::PI).sqrt().ceil() as i32 + 3) & !1;
        let mut cells: Vec<(i16, i16)> = (-half..half).flat_map(|a| (-half..half).map(move |b| (a as i16, b as i16))).collect();
        let middle = |&(a, b): &(i16, i16)| {
            let (x, y) = (8 * i32::from(a) + 4, 8 * i32::from(b) + 4);
            (x * x + y * y, a, b)
        };
        cells.sort_by_key(middle);
        cells.truncate(each);
        let side = (2 * half) as usize;
        let mut rank = vec![u16::MAX; side * side];
        let mut furthest = 0;
        for (place, &(a, b)) in cells.iter().enumerate() {
            rank[(i32::from(a) + half) as usize * side + (i32::from(b) + half) as usize] = place as u16;
            furthest = furthest.max((8 * i32::from(a) + 4).abs() + 4).max((8 * i32::from(b) + 4).abs() + 4);
        }

        let g1 = vec![1u64; rings];
        let g2 = convolve(&g1, &g1);
        let g4 = convolve(&g2, &g2);
        let g8 = convolve(&g4, &g4);
        let mut below = Vec::with_capacity(g8.len() + 1);
        let mut sum = 0u64;
        for count in &g8 {
            below.push(sum);
            sum += count;
        }
        below.push(sum);

        // How often each ring is used, as the trellis code's grid has it.
        let g7 = convolve(&g4, &convolve(&g2, &g1));
        let frames = 1u64 << shell_bits;
        let last = below.iter().rposition(|&b| b < frames).unwrap_or(0).min(g8.len() - 1);
        let part = (frames - below[last]) as f64 / g8[last] as f64;
        let mut used = vec![0.0; rings];
        for (ring, used) in used.iter_mut().enumerate() {
            for total in ring..=last {
                let ways = g7.get(total - ring).copied().unwrap_or(0) as f64;
                *used += if total == last { part * ways } else { ways };
            }
        }
        let all: f64 = used.iter().sum();
        // A tile's points are every odd number across its width each way:
        // their mean energy is that of the tile's middle and their spread
        // about it.
        let across = f64::from(4u32 << fine);
        let spread = 2.0 * (across * across - 1.0) / 3.0;
        let grown = f64::from(1u32 << (2 * fine));
        let mut power = 0.0;
        for (ring, used) in used.iter().enumerate() {
            let energy: f64 = cells[ring << inner_bits..(ring + 1) << inner_bits].iter().map(|cell| grown * f64::from(middle(cell).0) + spread).sum();
            power += used / all * energy / f64::from(1u32 << inner_bits);
        }
        let scale = 1.0 / power.sqrt();
        let reach = f64::from(furthest) * f64::from(1u32 << fine) * scale;
        Self { frame_bits, shell_bits, inner_bits, fine, rings, cells, rank, half, scale, reach, g2, g4, g8, below }
    }

    /// Data bits a frame carries.
    pub fn frame_bits(&self) -> u16 {
        self.frame_bits
    }

    /// Points in the grid.
    pub fn size(&self) -> usize {
        (16 * (self.rings << self.inner_bits)) << (2 * self.fine)
    }

    /// How far the outermost point is from the middle along an axis, with
    /// the grid at unit power.
    pub fn reach(&self) -> f64 {
        self.reach
    }

    /// Data bits a block carries.
    pub fn block_bits(frame_bits: u16) -> usize {
        FRAMES * usize::from(frame_bits)
    }

    fn rings_for(&self, mut number: u64) -> [usize; FRAME] {
        let total = self.below.iter().rposition(|&b| b <= number).unwrap_or(0).min(self.g8.len() - 1);
        number -= self.below[total];
        let mut out = [0; FRAME];
        self.halve(&self.g4, total, number, 4, &mut out);
        out
    }

    fn halve(&self, ways: &[u64], total: usize, mut number: u64, half: usize, out: &mut [usize]) {
        let count = |part: usize| ways.get(part).copied().unwrap_or(0);
        let mut first = 0;
        loop {
            let here = count(first) * count(total - first);
            if number < here {
                break;
            }
            number -= here;
            first += 1;
        }
        let (low, high) = (number % count(first), number / count(first));
        let (left, right) = out.split_at_mut(half);
        if half == 2 {
            self.pair(first, low, left);
            self.pair(total - first, high, right);
        } else {
            self.halve(&self.g2, first, low, half / 2, left);
            self.halve(&self.g2, total - first, high, half / 2, right);
        }
    }

    fn pair(&self, total: usize, number: u64, out: &mut [usize]) {
        let least = total.saturating_sub(self.rings - 1);
        out[0] = least + number as usize;
        out[1] = total - out[0];
    }

    fn number_of(&self, rings: &[usize; FRAME]) -> u64 {
        let pair = |a: usize, b: usize| (a + b, (a - (a + b).saturating_sub(self.rings - 1)) as u64);
        let join = |ways: &[u64], (first, low): (usize, u64), (second, high): (usize, u64)| {
            let count = |part: usize| ways.get(part).copied().unwrap_or(0);
            let total = first + second;
            let before: u64 = (0..first).map(|part| count(part) * count(total - part)).sum();
            (total, before + low + high * count(first))
        };
        let first = join(&self.g2, pair(rings[0], rings[1]), pair(rings[2], rings[3]));
        let second = join(&self.g2, pair(rings[4], rings[5]), pair(rings[6], rings[7]));
        let (total, number) = join(&self.g4, first, second);
        self.below[total] + number
    }

    /// The symbols of one block, from the bits it carries: the code's
    /// data first, then frame by frame what picks the cells.
    pub fn encode(&self, reader: &mut BitReader) -> Vec<Complex> {
        let data: Vec<bool> = (0..ldpc::DATA).map(|_| reader.take(1) != 0).collect();
        let word = ldpc::code().encode(&data);
        let mut out = Vec::with_capacity(BLOCK);
        let places = (1i32 << self.fine) - 1;
        for frame in 0..FRAMES {
            let rings = self.rings_for(u64::from(reader.take(self.shell_bits)));
            for (i, &ring) in rings.iter().enumerate() {
                let at = frame * FRAME + i;
                let inner = reader.take(self.inner_bits) as usize;
                let place = reader.take(2 * self.fine) as i32;
                let (a, b) = self.cells[ring << self.inner_bits | inner];
                let (a, b) = ((i32::from(a) << self.fine) + (place >> self.fine & places), (i32::from(b) << self.fine) + (place & places));
                let kind = |bit: usize| KIND[usize::from(word[4 * at + bit]) << 1 | usize::from(word[4 * at + bit + 1])] as i32;
                let (x, y) = (8 * a + 2 * kind(0) + 1, 8 * b + 2 * kind(2) + 1);
                out.push(Complex::new(f64::from(x) * self.scale, f64::from(y) * self.scale));
            }
        }
        out
    }

    /// The nearest point of the grid's lattice to what arrived: what the
    /// equaliser and the carrier are steered by before the block is read.
    pub fn nearest(&self, z: Complex) -> Complex {
        let odd = |v: f64| 2.0 * ((v / self.scale - 1.0) / 2.0).round() + 1.0;
        Complex::new(odd(z.re) * self.scale, odd(z.im) * self.scale)
    }

    /// How sure the receiver is of the two bits of one axis: positive for
    /// a nought. `t` is where the symbol fell, in steps between points;
    /// `sharp` is what a squared step is worth.
    fn sure(t: f64, sharp: f64) -> [f32; 2] {
        // How far to the nearest point of each of the four kinds.
        let mut off = [0.0; 4];
        for (kind, off) in off.iter_mut().enumerate() {
            let d = (t - kind as f64 + 2.0).rem_euclid(4.0) - 2.0;
            *off = d * d;
        }
        let least = |bit: u32, value: u32| (0..4).filter(|&k| BITS[k] >> bit & 1 == value).map(|k| off[k]).fold(f64::MAX, f64::min);
        [(sharp * (least(1, 1) - least(1, 0))) as f32, (sharp * (least(0, 1) - least(0, 0))) as f32]
    }

    /// The bits of one block from its symbols as they arrived, with the
    /// noise there is at unit power; how far what arrived was from what
    /// was decided on, as a mean square; and whether the codeword was
    /// read. A block that was not read is written as it was guessed.
    pub fn decode(&self, heard: &[Complex], noise: f64, writer: &mut BitWriter) -> (f64, bool) {
        debug_assert_eq!(heard.len(), BLOCK);
        // A step between points is twice the scale; the noise is shared
        // between the two axes.
        let sharp = 4.0 * self.scale * self.scale / noise.max(1e-30);
        let mut sure = Vec::with_capacity(ldpc::LENGTH);
        for z in heard {
            sure.extend(Self::sure((z.re / self.scale - 1.0) / 2.0, sharp));
            sure.extend(Self::sure((z.im / self.scale - 1.0) / 2.0, sharp));
        }
        let (word, read) = ldpc::code().decode(&sure);
        for &bit in &word[..ldpc::DATA] {
            writer.put(u32::from(bit), 1);
        }
        let mask = (1u32 << self.inner_bits) - 1;
        let places = (1i32 << self.fine) - 1;
        let mut off = 0.0;
        for frame in 0..FRAMES {
            let mut ranks = [0u32; FRAME];
            let mut tiles = [0u32; FRAME];
            for i in 0..FRAME {
                let at = frame * FRAME + i;
                let z = heard[at];
                let kind = |bit: usize| KIND[usize::from(word[4 * at + bit]) << 1 | usize::from(word[4 * at + bit + 1])] as i32;
                let (ka, kb) = (kind(0), kind(2));
                // The nearest point of this kind, by its cell.
                let (u, v) = (z.re / self.scale, z.im / self.scale);
                let cell = |w: f64, kind: i32| ((w - f64::from(2 * kind + 1)) / 8.0).round() as i32;
                let (mut a, mut b) = (cell(u, ka), cell(v, kb));
                let rank = match self.rank_at(a >> self.fine, b >> self.fine) {
                    Some(rank) => rank,
                    None => {
                        // Outside the grid: the listed cell nearest, and
                        // the place in its tile nearest along each axis.
                        let grown = f64::from(1u32 << self.fine);
                        let (rank, &(la, lb)) = self
                            .cells
                            .iter()
                            .enumerate()
                            .min_by(|x, y| {
                                let far = |&(_, &(ca, cb)): &(usize, &(i16, i16))| {
                                    let (du, dv) = (u - grown * f64::from(8 * i32::from(ca) + 4), v - grown * f64::from(8 * i32::from(cb) + 4));
                                    du * du + dv * dv
                                };
                                far(x).total_cmp(&far(y))
                            })
                            .expect("a grid has cells");
                        a = a.clamp(i32::from(la) << self.fine, (i32::from(la) << self.fine) + places);
                        b = b.clamp(i32::from(lb) << self.fine, (i32::from(lb) << self.fine) + places);
                        rank as u16
                    }
                };
                ranks[i] = u32::from(rank);
                tiles[i] = ((a & places) << self.fine | (b & places)) as u32;
                let (du, dv) = (u - f64::from(8 * a + 2 * ka + 1), v - f64::from(8 * b + 2 * kb + 1));
                off += (du * du + dv * dv) * self.scale * self.scale;
            }
            let rings: [usize; FRAME] = std::array::from_fn(|i| ((ranks[i] >> self.inner_bits) as usize).min(self.rings - 1));
            writer.put(self.number_of(&rings) as u32, self.shell_bits);
            for i in 0..FRAME {
                writer.put(ranks[i] & mask, self.inner_bits);
                writer.put(tiles[i], 2 * self.fine);
            }
        }
        (off / BLOCK as f64, read)
    }

    fn rank_at(&self, a: i32, b: i32) -> Option<u16> {
        if a < -self.half || a >= self.half || b < -self.half || b >= self.half {
            return None;
        }
        let rank = self.rank[((a + self.half) * 2 * self.half + (b + self.half)) as usize];
        (rank != u16::MAX).then_some(rank)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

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

    /// A block through the grid and back with noise at `snr_db`: octets
    /// wrong, octets in all, the power it was sent at, and whether the
    /// receiver said it had read it.
    fn through(grid: &Cells, snr_db: f64, noise: &mut Noise) -> (usize, usize, f64, bool) {
        let octets = Cells::block_bits(grid.frame_bits()) / 8;
        let sent: Vec<u8> = (0..octets).map(|_| (noise.uniform() * 256.0) as u8).collect();
        let points = grid.encode(&mut BitReader::new(sent.clone()));
        assert_eq!(points.len(), BLOCK);
        let power: f64 = points.iter().map(|p| p.norm_sqr()).sum::<f64>() / BLOCK as f64;
        let variance = 10f64.powf(-snr_db / 10.0);
        let sigma = (variance / 2.0).sqrt();
        let heard: Vec<Complex> = points.iter().map(|&p| p + Complex::new(sigma * noise.gaussian(), sigma * noise.gaussian())).collect();
        let mut writer = BitWriter::default();
        let (_, read) = grid.decode(&heard, variance, &mut writer);
        let got = writer.finish(octets);
        (sent.iter().zip(&got).filter(|(a, b)| a != b).count(), octets, power, read)
    }

    #[test]
    fn a_block_comes_back_as_it_went_and_at_unit_power() {
        let mut noise = Noise(11);
        for frame_bits in [LEAST, 40, 57, 64, 77, 83, 96, 107, 108, 123, 140, 157, 164, 181, MOST] {
            let grid = Cells::new(frame_bits);
            let (mut wrong, mut power) = (0, 0.0);
            for _ in 0..3 {
                let (bad, _, p, read) = through(&grid, 200.0, &mut noise);
                assert!(read);
                wrong += bad;
                power += p / 3.0;
            }
            assert_eq!(wrong, 0, "{frame_bits} bits a frame");
            assert!((10.0 * power.log10()).abs() < 0.15, "{frame_bits} bits a frame: power {power}");
        }
    }

    #[test]
    fn it_reads_two_and_a_half_decibels_from_the_limit() {
        // Twenty bits a symbol: the limit is 60.2 dB, and the trellis
        // code's grid wants 64.7.
        let mut noise = Noise(5);
        let grid = Cells::new(160);
        let limit = 10.0 * (2f64.powf(20.0) - 1.0).log10();
        for _ in 0..12 {
            let (bad, _, _, read) = through(&grid, limit + 2.6, &mut noise);
            assert!(read && bad == 0, "{bad} octets wrong");
        }
        // And a block it cannot read it says it has not read.
        let (bad, _, _, read) = through(&grid, limit, &mut noise);
        assert!(bad > 0 && !read);
    }

    /// Blocks not read at each ratio, for choosing what to ask of a line.
    #[test]
    #[ignore = "a measurement, not a test"]
    fn what_the_code_wants_of_a_line() {
        let mut noise = Noise(17);
        for frame_bits in [48u16, 80, 120, 160] {
            let grid = Cells::new(frame_bits);
            let bits = f64::from(frame_bits) / 8.0;
            let limit = 10.0 * (2f64.powf(bits) - 1.0).log10();
            let mut line = format!("{bits:5.2} bits a symbol, {} points, limit {limit:.1} dB:", grid.size());
            for over in [1.4, 1.6, 1.8, 2.0, 2.2, 2.4, 2.6] {
                let mut bad = 0;
                for _ in 0..200 {
                    let (wrong, _, _, read) = through(&grid, limit + over, &mut noise);
                    bad += usize::from(wrong > 0 || !read);
                }
                line += &format!("  +{over}: {bad}");
            }
            println!("{line}");
        }
    }
}
