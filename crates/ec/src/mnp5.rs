//! MNP class 5 data compression: run-length coding, then adaptive frequency
//! coding.
//!
//! No ITU-T Recommendation describes MNP class 5. V.42 Annex A (10/96) is
//! MNP's link layer only. What this module does comes from the published
//! descriptions of class 5 and from a Courier's firmware (supervisor 7.1.4,
//! dated 02/25/97; addresses below are in it). The details below are this
//! implementation's where neither says. Each such detail is named here, so
//! that a capture from a real modem can confirm or correct it:
//!
//! - **Two stages.** The run-length stage goes first and its output, count
//!   octets too, goes through the frequency stage.
//! - **Run length.** Three identical octets go through as they are. A count
//!   octet, 0 to [`MAX_REPEAT`], follows, and gives the number of further
//!   copies. So the longest run that one count covers is 253 octets.
//! - **Frequency stage.** Each octet has a rank, 0 to 255, ordered by how
//!   often it was seen. Rank 0 and 1 are a 3-bit header of 0 and a 1-bit body.
//!   Rank r of 2 and up is header g = floor(log2 r) and a g-bit body,
//!   r - 2^g. Codes are therefore 4 to 10 bits long.
//! - **Adaptation.** After each code the octet's count goes up by one, and
//!   the octet moves up past every octet with a lower count. A count that
//!   reaches [`MAX_COUNT`] halves all counts (the firmware's 0xFE, at
//!   8000:693C). At the start, the rank of an octet is its value and every
//!   count is zero (the firmware's tables at 8000:6864).
//! - **Bits** go least significant first, header before body. Each frame
//!   ends on an octet boundary, padded with 1 bits. A padding of 7 bits or
//!   fewer cannot hold a whole code that starts with 1 bits, so the decoder
//!   stops at the padding without a length field.
//! - **Frame boundaries.** The coder flushes at the end of each frame: a
//!   run under way gets its count, and the run-length stage starts again in
//!   the next frame. The frequency table carries on across frames, as it
//!   must, since frames arrive in order on an error-corrected link.

use std::collections::VecDeque;

/// The largest count octet: three octets and 250 more copies.
pub const MAX_REPEAT: u8 = 250;

/// The count at which all counts are halved.
pub const MAX_COUNT: u16 = 0xFE;

/// The longest code, in bits: a 3-bit header and a 7-bit body.
const LONGEST_CODE: usize = 10;

/// The adaptive ranking both ends keep.
#[derive(Debug, Clone)]
struct Table {
    /// Octet at each rank.
    octet: [u8; 256],
    /// Rank of each octet.
    rank: [u8; 256],
    /// How often each octet has been coded, halved now and again.
    count: [u16; 256],
}

impl Table {
    fn new() -> Self {
        let mut octet = [0u8; 256];
        for (i, o) in octet.iter_mut().enumerate() {
            *o = i as u8;
        }
        Self { octet, rank: octet, count: [0; 256] }
    }

    /// Count `c` once more and move it up.
    fn update(&mut self, c: u8) {
        self.count[usize::from(c)] += 1;
        if self.count[usize::from(c)] >= MAX_COUNT {
            for n in &mut self.count {
                *n /= 2;
            }
        }
        let mine = self.count[usize::from(c)];
        let mut r = usize::from(self.rank[usize::from(c)]);
        while r > 0 && self.count[usize::from(self.octet[r - 1])] < mine {
            let other = self.octet[r - 1];
            self.octet[r] = other;
            self.rank[usize::from(other)] = r as u8;
            r -= 1;
        }
        self.octet[r] = c;
        self.rank[usize::from(c)] = r as u8;
    }
}

/// The header and body of the code for rank `r`.
fn code(r: u8) -> (u32, u32, u32) {
    if r < 2 {
        (0, u32::from(r), 1)
    } else {
        let g = 7 - r.leading_zeros();
        (g, u32::from(r) - (1 << g), g)
    }
}

/// Bits out, least significant first.
#[derive(Debug, Default)]
struct Writer {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Writer {
    fn put(&mut self, value: u32, bits: u32) {
        self.acc |= value << self.n;
        self.n += bits;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }

    fn bits(&self) -> usize {
        self.out.len() * 8 + self.n as usize
    }

    /// Pad to an octet with 1 bits and hand the octets over.
    fn finish(&mut self) -> Vec<u8> {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put((1 << pad) - 1, pad);
        }
        std::mem::take(&mut self.out)
    }
}

/// The compressing end.
#[derive(Debug, Clone)]
pub struct Encoder {
    table: Table,
    last: Option<u8>,
    same: u8,
    /// Copies counted after the third identical octet.
    counting: Option<u8>,
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder {
    pub fn new() -> Self {
        Self { table: Table::new(), last: None, same: 0, counting: None }
    }

    fn emit(&mut self, w: &mut Writer, c: u8) {
        let (g, body, bits) = code(self.table.rank[usize::from(c)]);
        w.put(g, 3);
        w.put(body, bits);
        self.table.update(c);
    }

    fn octet(&mut self, w: &mut Writer, b: u8) {
        if let Some(n) = self.counting {
            if Some(b) == self.last && n < MAX_REPEAT {
                self.counting = Some(n + 1);
                return;
            }
            self.emit(w, n);
            self.counting = None;
            self.last = None;
            self.same = 0;
        }
        self.emit(w, b);
        if Some(b) == self.last {
            self.same += 1;
        } else {
            self.last = Some(b);
            self.same = 1;
        }
        if self.same == 3 {
            self.counting = Some(0);
        }
    }

    fn flush(&mut self, w: &mut Writer) -> Vec<u8> {
        if let Some(n) = self.counting.take() {
            self.emit(w, n);
        }
        self.last = None;
        self.same = 0;
        w.finish()
    }

    /// Compress octets from the front of `input` into one frame of at most
    /// `max` octets, and take out of `input` the octets it holds.
    ///
    /// Always takes at least one octet when there is one and `max` is at
    /// least 3, the size that the longest code and a count need.
    pub fn frame(&mut self, input: &mut VecDeque<u8>, max: usize) -> Vec<u8> {
        let mut w = Writer::default();
        // Room for one more octet's code, a count after it, and the padding.
        let budget = max * 8;
        while let Some(&b) = input.front() {
            if w.bits() + 2 * LONGEST_CODE + 7 > budget && w.bits() > 0 {
                break;
            }
            input.pop_front();
            self.octet(&mut w, b);
        }
        self.flush(&mut w)
    }

    /// Compress all of `data` as one frame, for tests and for callers that
    /// size frames themselves.
    pub fn frame_all(&mut self, data: &[u8]) -> Vec<u8> {
        let mut w = Writer::default();
        for &b in data {
            self.octet(&mut w, b);
        }
        self.flush(&mut w)
    }
}

/// The decompressing end.
#[derive(Debug, Clone)]
pub struct Decoder {
    table: Table,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self { table: Table::new() }
    }

    /// Decompress one frame's data, appending to `out`.
    pub fn frame(&mut self, data: &[u8], out: &mut Vec<u8>) {
        let total = data.len() * 8;
        let mut pos = 0usize;
        let bits = |pos: usize, n: u32| -> u32 {
            let mut v = 0u32;
            for i in 0..n as usize {
                let p = pos + i;
                if data[p / 8] >> (p % 8) & 1 != 0 {
                    v |= 1 << i;
                }
            }
            v
        };
        let mut last: Option<u8> = None;
        let mut same = 0u8;
        let mut want_count = false;
        loop {
            if pos + 3 > total {
                break;
            }
            let g = bits(pos, 3);
            let body = g.max(1);
            if pos + 3 + body as usize > total {
                break;
            }
            let v = bits(pos + 3, body);
            pos += 3 + body as usize;
            let r = if g == 0 { v } else { (1 << g) + v };
            let c = self.table.octet[r as usize];
            self.table.update(c);
            if want_count {
                if let Some(l) = last {
                    out.extend(std::iter::repeat_n(l, usize::from(c)));
                }
                want_count = false;
                last = None;
                same = 0;
                continue;
            }
            out.push(c);
            if Some(c) == last {
                same += 1;
            } else {
                last = Some(c);
                same = 1;
            }
            if same == 3 {
                want_count = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn through(frames: &[&[u8]]) {
        let mut e = Encoder::new();
        let mut d = Decoder::new();
        for f in frames {
            let packed = e.frame_all(f);
            let mut out = Vec::new();
            d.frame(&packed, &mut out);
            assert_eq!(&out, f, "frame of {} octets", f.len());
        }
    }

    #[test]
    fn codes_cover_every_rank_once() {
        let mut seen = std::collections::HashSet::new();
        for r in 0..=255u8 {
            let (g, body, bits) = code(r);
            assert!((1..=7).contains(&bits) && g <= 7);
            assert!(seen.insert((g, body)), "rank {r}");
        }
        assert_eq!(code(0), (0, 0, 1));
        assert_eq!(code(1), (0, 1, 1));
        assert_eq!(code(2), (1, 0, 1));
        assert_eq!(code(255), (7, 127, 7));
    }

    #[test]
    fn text_survives_and_shrinks() {
        let text = b"The quick brown fox jumps over the lazy dog. ".repeat(40);
        let mut e = Encoder::new();
        let packed = e.frame_all(&text);
        let mut out = Vec::new();
        Decoder::new().frame(&packed, &mut out);
        assert_eq!(out, text);
        assert!(packed.len() * 10 < text.len() * 8, "{} from {}", packed.len(), text.len());
    }

    #[test]
    fn runs_of_every_length_survive() {
        for n in 0..600usize {
            let mut data = vec![b'a'];
            data.extend(std::iter::repeat_n(b'x', n));
            data.push(b'b');
            through(&[&data]);
        }
    }

    #[test]
    fn a_long_run_is_a_few_octets() {
        let data = vec![0u8; 10_000];
        let mut e = Encoder::new();
        let packed = e.frame_all(&data);
        assert!(packed.len() < 200, "{}", packed.len());
        let mut out = Vec::new();
        Decoder::new().frame(&packed, &mut out);
        assert_eq!(out, data);
    }

    #[test]
    fn frames_end_mid_run_and_the_table_carries_on() {
        through(&[b"aaa", b"aaaa", b"a", b"bbbbbbbbb", &[0xFF; 7], &[0, 1, 2, 3, 255, 254]]);
    }

    #[test]
    fn every_octet_value_and_random_data_survive() {
        let all: Vec<u8> = (0..=255u8).collect();
        let mut x = 1u32;
        let noise: Vec<u8> = (0..5000)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (x >> 16) as u8
            })
            .collect();
        through(&[&all, &noise, &all]);
    }

    #[test]
    fn counts_halve_without_losing_step() {
        // Enough of one octet to halve the counts many times.
        let data: Vec<u8> = (0..20_000u32).map(|i| if i % 3 == 0 { b'q' } else { (i % 7) as u8 }).collect();
        through(&[&data[..7000], &data[7000..]]);
    }

    #[test]
    fn frame_takes_what_fits() {
        let mut e = Encoder::new();
        let mut d = Decoder::new();
        let mut x = 7u32;
        let data: Vec<u8> = (0..3000)
            .map(|_| {
                x = x.wrapping_mul(69_069).wrapping_add(1);
                (x >> 24) as u8
            })
            .collect();
        let mut input: VecDeque<u8> = data.iter().copied().collect();
        let mut out = Vec::new();
        while !input.is_empty() {
            let f = e.frame(&mut input, 64);
            assert!(f.len() <= 64, "{}", f.len());
            d.frame(&f, &mut out);
        }
        assert_eq!(out, data);
    }
}
