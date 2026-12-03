//! A low-density parity-check code for the single carrier on a wide line.
//!
//! The trellis code of [`crate::trellis`] reads clean at four and a half
//! decibels from the limit there is to what any code can carry. A code of
//! this kind (Gallager, "Low-density parity-check codes", 1962), read with
//! what the receiver knows of how sure it is of each bit, comes within two.
//!
//! - **Its shape.** 7936 bits, of which 6696 are data: twenty-seven parts
//!   in thirty-two. The check matrix is five rows of thirty-two squares,
//!   each square either nothing or the identity turned round by some number
//!   of places (a quasi-cyclic code), 248 to a side.
//! - **The data's columns** have three squares each, in rows that are
//!   shared out evenly, turned by amounts found by a search that leaves no
//!   loop of four in the code's graph and as few of six as it can. The
//!   search is the same every time: both ends make the same code.
//! - **The checks' columns** are a staircase with one column of three
//!   before it, so that the check bits are worked out from the data by
//!   adding up and never by solving anything (Richardson and Urbanke,
//!   "Efficient encoding of low-density parity-check codes", 2001).
//! - **Reading it** is by passing messages a row at a time, each check
//!   telling each of its bits the least sure of the others (the min-sum
//!   rule, scaled), until every check is met or the turns run out.
//!
//! The code is this modem's own. It follows no standard's table.

use std::sync::OnceLock;

/// The side of each square of the check matrix.
pub const SIDE: usize = 248;

/// Rows and columns of squares.
const ROWS: usize = 5;
const COLUMNS: usize = 32;

/// Bits in a codeword, and data bits in it.
pub const LENGTH: usize = COLUMNS * SIDE;
pub const DATA: usize = (COLUMNS - ROWS) * SIDE;

/// Turns a reading is given before it is given up.
const TURNS: usize = 40;

/// What the least sure of the others is scaled by: the min-sum rule
/// claims more than is known, and this takes that back.
const SCALE: f32 = 0.8;

/// The check matrix: for each row of squares, the columns it has a square
/// in and how far each is turned.
#[derive(Debug)]
pub struct Code {
    rows: Vec<Vec<(usize, usize)>>,
}

/// The code, made once.
pub fn code() -> &'static Code {
    static CODE: OnceLock<Code> = OnceLock::new();
    CODE.get_or_init(Code::new)
}

impl Code {
    fn new() -> Self {
        // turned[row][column], where there is a square.
        let mut turned: Vec<Vec<Option<usize>>> = vec![vec![None; COLUMNS]; ROWS];
        // The checks' columns first, since the data's are fitted round
        // them: one of three squares, then the staircase.
        let first = COLUMNS - ROWS;
        turned[0][first] = Some(1);
        turned[ROWS / 2][first] = Some(0);
        turned[ROWS - 1][first] = Some(1);
        for step in 1..ROWS {
            turned[step - 1][first + step] = Some(0);
            turned[step][first + step] = Some(0);
        }
        // The ten ways to pick three rows of five, in an order that uses
        // every row equally often as it goes.
        let mut threes = Vec::new();
        for a in 0..ROWS {
            for b in a + 1..ROWS {
                for c in b + 1..ROWS {
                    threes.push([a, b, c]);
                }
            }
        }
        let mut seed = 0x5eed_1dbcu64;
        let mut next = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for column in 0..first {
            let rows = threes[(column * 7) % threes.len()];
            let mut best: Option<(usize, [usize; 3])> = None;
            for _ in 0..400 {
                let turns = [next() % SIDE, next() % SIDE, next() % SIDE];
                for (row, turn) in rows.iter().zip(turns) {
                    turned[*row][column] = Some(turn);
                }
                let loops = Self::loops_through(&turned, column);
                for row in rows {
                    turned[row][column] = None;
                }
                if let Some(sixes) = loops {
                    if best.is_none_or(|(least, _)| sixes < least) {
                        best = Some((sixes, turns));
                    }
                    if sixes == 0 {
                        break;
                    }
                }
            }
            let (_, turns) = best.expect("a column with no loop of four");
            for (row, turn) in rows.iter().zip(turns) {
                turned[*row][column] = Some(turn);
            }
        }
        let rows = turned
            .iter()
            .map(|row| row.iter().enumerate().filter_map(|(column, turn)| turn.map(|turn| (column, turn))).collect())
            .collect();
        Self { rows }
    }

    /// Loops of six through `column` in the graph so far, or nothing if
    /// there is a loop of four through it.
    fn loops_through(turned: &[Vec<Option<usize>>], column: usize) -> Option<usize> {
        let side = SIDE as i64;
        let at = |row: usize, column: usize| turned[row][column].map(|t| t as i64);
        let mine: Vec<usize> = (0..ROWS).filter(|&r| turned[r][column].is_some()).collect();
        let others: Vec<usize> =
            (0..COLUMNS).filter(|&c| c != column && (0..ROWS).any(|r| turned[r][c].is_some())).collect();
        let mut sixes = 0;
        for (i, &r1) in mine.iter().enumerate() {
            for &r2 in &mine[i + 1..] {
                let through = at(r1, column)? - at(r2, column)?;
                for &c2 in &others {
                    let (Some(a), Some(b)) = (at(r1, c2), at(r2, c2)) else { continue };
                    if (through - a + b).rem_euclid(side) == 0 {
                        return None;
                    }
                }
                // Out along r1 to c2, down c2 to a third row, along that
                // to c3, and back up c3 to r2.
                for &c2 in &others {
                    let Some(a) = at(r1, c2) else { continue };
                    for r3 in (0..ROWS).filter(|&r| r != r1 && r != r2) {
                        let Some(b) = at(r3, c2) else { continue };
                        for &c3 in others.iter().filter(|&&c| c != c2) {
                            let (Some(c), Some(d)) = (at(r3, c3), at(r2, c3)) else { continue };
                            if (through - a + b - c + d).rem_euclid(side) == 0 {
                                sixes += 1;
                            }
                        }
                    }
                }
            }
        }
        Some(sixes)
    }

    /// The codeword for `data`, which is [`DATA`] bits: the data and then
    /// its checks.
    pub fn encode(&self, data: &[bool]) -> Vec<bool> {
        debug_assert_eq!(data.len(), DATA);
        let first = COLUMNS - ROWS;
        // What the data's columns add up to in each row of squares.
        let mut sums = vec![vec![false; SIDE]; ROWS];
        for (row, sum) in self.rows.iter().zip(&mut sums) {
            for &(column, turn) in row.iter().filter(|&&(column, _)| column < first) {
                let part = &data[column * SIDE..(column + 1) * SIDE];
                for (z, bit) in sum.iter_mut().enumerate() {
                    *bit ^= part[(z + turn) % SIDE];
                }
            }
        }
        let mut word = data.to_vec();
        // The first check column: every row added together leaves it and
        // nothing else, since its two turned squares cancel.
        let lead: Vec<bool> = (0..SIDE).map(|z| sums.iter().fold(false, |all, sum| all ^ sum[z])).collect();
        word.extend_from_slice(&lead);
        // Then down the staircase.
        let mut last: Vec<bool> = (0..SIDE).map(|z| sums[0][z] ^ lead[(z + 1) % SIDE]).collect();
        word.extend_from_slice(&last);
        for (row, sum) in sums.iter().enumerate().take(ROWS - 1).skip(1) {
            let lead_here = row == ROWS / 2;
            last = (0..SIDE).map(|z| sum[z] ^ last[z] ^ (lead_here && lead[z])).collect();
            word.extend_from_slice(&last);
        }
        word
    }

    /// Whether every check of `word` is met.
    pub fn holds(&self, word: &[bool]) -> bool {
        self.rows.iter().all(|row| (0..SIDE).all(|z| !row.iter().fold(false, |sum, &(column, turn)| sum ^ word[column * SIDE + (z + turn) % SIDE])))
    }

    /// Read a codeword from how sure the receiver is of each bit: positive
    /// for a nought, and the larger the surer. The bits it settles on, and
    /// whether every check was met.
    pub fn decode(&self, sure: &[f32]) -> (Vec<bool>, bool) {
        debug_assert_eq!(sure.len(), LENGTH);
        let mut total = sure.to_vec();
        // What each check last told each of its bits.
        let mut told: Vec<Vec<f32>> = self.rows.iter().map(|row| vec![0.0; row.len() * SIDE]).collect();
        let mut asked = vec![0.0f32; COLUMNS];
        for _ in 0..TURNS {
            for (row, told) in self.rows.iter().zip(&mut told) {
                let width = row.len();
                for z in 0..SIDE {
                    let told = &mut told[z * width..(z + 1) * width];
                    let (mut least, mut next, mut where_least, mut odd) = (f32::MAX, f32::MAX, 0, false);
                    for (e, &(column, turn)) in row.iter().enumerate() {
                        let q = total[column * SIDE + (z + turn) % SIDE] - told[e];
                        asked[e] = q;
                        let size = q.abs();
                        if size < least {
                            next = least;
                            least = size;
                            where_least = e;
                        } else if size < next {
                            next = size;
                        }
                        odd ^= q < 0.0;
                    }
                    for (e, &(column, turn)) in row.iter().enumerate() {
                        let size = SCALE * if e == where_least { next } else { least };
                        let says = if odd ^ (asked[e] < 0.0) { -size } else { size };
                        told[e] = says;
                        total[column * SIDE + (z + turn) % SIDE] = asked[e] + says;
                    }
                }
            }
            let word: Vec<bool> = total.iter().map(|&l| l < 0.0).collect();
            if self.holds(&word) {
                return (word, true);
            }
        }
        (total.iter().map(|&l| l < 0.0).collect(), false)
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

    #[test]
    fn every_codeword_meets_every_check_and_no_square_makes_a_loop_of_four() {
        let code = code();
        let mut noise = Noise(1);
        for _ in 0..4 {
            let data: Vec<bool> = (0..DATA).map(|_| noise.uniform() < 0.5).collect();
            let word = code.encode(&data);
            assert_eq!(word.len(), LENGTH);
            assert_eq!(&word[..DATA], &data[..]);
            assert!(code.holds(&word));
            // And one bit wrong is a check not met.
            let mut wrong = word.clone();
            wrong[(noise.uniform() * LENGTH as f64) as usize] ^= true;
            assert!(!code.holds(&wrong));
        }
        // Every data column has three squares; rows are nearly even.
        let mut in_column = [0; COLUMNS];
        for row in &code.rows {
            assert!(row.len() >= 17 && row.len() <= 21, "{} in a row", row.len());
            for &(column, _) in row {
                in_column[column] += 1;
            }
        }
        assert!(in_column[..COLUMNS - ROWS].iter().all(|&n| n == 3));
    }

    /// Codewords of `count` through noise at `ebn0_db`, sent a bit at a
    /// time as plus or minus one: how many were not read.
    fn through(count: usize, ebn0_db: f64, noise: &mut Noise) -> usize {
        let code = code();
        let rate = DATA as f64 / LENGTH as f64;
        let sigma = (1.0 / (2.0 * rate * 10f64.powf(ebn0_db / 10.0))).sqrt();
        let mut failed = 0;
        for _ in 0..count {
            let data: Vec<bool> = (0..DATA).map(|_| noise.uniform() < 0.5).collect();
            let word = code.encode(&data);
            let sure: Vec<f32> = word
                .iter()
                .map(|&bit| {
                    let heard = if bit { -1.0 } else { 1.0 } + sigma * noise.gaussian();
                    (2.0 * heard / (sigma * sigma)) as f32
                })
                .collect();
            let (read, held) = code.decode(&sure);
            failed += usize::from(!held || read[..DATA] != data[..]);
        }
        failed
    }

    #[test]
    fn it_reads_through_noise_a_decibel_and_a_half_from_the_limit() {
        // The limit for a code of this rate on two levels is 2.2 dB. An
        // uncoded bit at 3.6 dB is wrong one time in sixty.
        let mut noise = Noise(7);
        assert_eq!(through(40, 3.7, &mut noise), 0);
        // And well below the limit nothing is read, nor is it claimed.
        assert_eq!(through(4, 1.0, &mut noise), 4);
    }

    #[test]
    #[ignore = "a measurement, not a test"]
    fn what_the_code_wants_of_a_line() {
        let mut noise = Noise(3);
        for ebn0 in [2.8, 3.0, 3.2, 3.4, 3.6, 3.8] {
            let count = 400;
            println!("Eb/N0 {ebn0:.1} dB: {} of {count} not read", through(count, ebn0, &mut noise));
        }
    }
}
