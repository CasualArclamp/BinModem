//! The server's training, downstream: silence, R1, TRN1A, TRN1B, TRN1C, Js,
//! silence, R2, TRN2A, MARK, TRN2B, MP, MP' and E, symbol by symbol.
//!
//! libv90modem's `docs/history/k56-facts.md`, "Training down" and "Rate
//! renegotiation": the sequence SM56 accepts (the facts' decision 8), with
//! the corrections its "k56 8" found. One scrambler (GPA) runs from R1 to E,
//! cleared at R1's first symbol, and one running sum of the codes sent,
//! which R's and silence's codes do not join. In the "alternating" segments
//! the odd symbols carry the running sum's sign: negative when the sum is
//! above zero. TRN1B, TRN1C and Js count their symbols on from TRN1B's
//! first; TRN2A, MARK, TRN2B, MP, MP' and E from TRN2A's.
//!
//! A renegotiation starts at R2, and the scrambler, the running sum and the
//! symbol count for the grid go on from where they were.

use super::Code;
use super::encoder::Gpa;

pub const SILENCE_1: usize = 512;
pub const R: usize = 288;
/// R's last 24 symbols are R-bar: its sign pattern turned by two.
pub const R_BAR_FROM: usize = 264;
pub const TRN1A: usize = 16_368;
pub const TRN1B: usize = 8_448;
pub const TRN1C: usize = 8_448;
pub const JS: usize = 128;
/// The client's front end waits 12273 symbols after Js before it looks for
/// R2 ("Training down"); silence 2 is never shorter than this.
pub const SILENCE_2: usize = 12_288;
pub const TRN2A: usize = 16_336;
pub const TRN2A_RENEGOTIATION: usize = 2_048;
pub const MARK: usize = 32;
/// TRN2B's least, after which MP may start once the client's MP is in.
pub const TRN2B: usize = 2_048;
pub const MP: usize = 704;
/// E is 24 ones, at one or two bits a symbol.
pub const E_BITS: usize = 24;
/// The client counts symbols modulo 24 from TRN1B's first, into data mode
/// ("Phase 4", "The grid of 24").
pub const GRID: u64 = 24;
/// J as Js carries it, least significant bit first: 16 levels.
pub const J16: u16 = 0x89b0;

/// R's magnitude, TRN1A's two, TRN1B's eight and the level of TRN1C on.
pub const R_LEVEL: u8 = 0x54;
pub const TRN1B_LEVELS: [u8; 8] = [0x40, 0x41, 0x4b, 0x4c, 0x50, 0x51, 0x50, 0x51];
pub const LEVEL: u8 = 0x4f;

/// TRN2B, MP, MP' and E's magnitudes, for the pad the J reports: two bits
/// a symbol (`d0 + 2 d1`) and one ("Training down", from D-Modem's notes 4
/// and 5).
pub const PAD2: [[u8; 4]; 3] = [[0x2f, 0x45, 0x51, 0x57], [0x35, 0x4d, 0x58, 0x60], [0x3d, 0x54, 0x61, 0x67]];
pub const PAD1: [[u8; 2]; 3] = [[0x3d, 0x55], [0x44, 0x5d], [0x4c, 0x65]];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    Silence1,
    R1,
    Trn1a,
    Trn1b,
    Trn1c,
    Js,
    Silence2,
    R2,
    Trn2a,
    Mark,
    Trn2b,
    Mp,
    MpPrime,
    E,
    /// Data mode: the encoder's.
    Data,
}

/// The training, and what it needs from the upstream to go on.
#[derive(Debug, Clone)]
pub struct Training {
    gpa: Gpa,
    sum: i64,
    segment: Segment,
    /// Symbols into the segment.
    at: usize,
    /// Symbols into the alternation.
    alt: usize,
    /// Js's bits sent.
    j_bits: usize,
    /// Bits the even symbols of TRN1C, Js, TRN2A and MARK scramble: as many
    /// as the last TRN2B, MP, MP' or E symbol did (the facts' "Bits a
    /// symbol").
    carried: u32,
    /// Bits a symbol in TRN2B to E.
    phase4: u32,
    pad: usize,
    /// Symbols from TRN1B's first, on through data mode.
    grid: Option<u64>,
    renegotiation: bool,
    silence_2: Option<usize>,
    mp: Option<(Vec<bool>, Vec<bool>)>,
    mp_at: usize,
    /// TRN2B's length where a client has said what it was.
    trn2b_length: Option<usize>,
}

impl Default for Training {
    fn default() -> Self {
        Self::new()
    }
}

impl Training {
    /// The whole training, from silence 1: a start-up or a retrain.
    pub fn new() -> Self {
        Self {
            gpa: Gpa::default(),
            sum: 0,
            segment: Segment::Silence1,
            at: 0,
            alt: 0,
            j_bits: 0,
            carried: 1,
            phase4: 2,
            pad: 0,
            grid: None,
            renegotiation: false,
            silence_2: None,
            mp: None,
            mp_at: 0,
            trn2b_length: None,
        }
    }

    /// A renegotiation the client asked for: R2 from the next symbol, at one
    /// bit a symbol from TRN2B on, with everything else going on.
    pub fn renegotiate(&mut self) {
        self.renegotiation = true;
        self.phase4 = 1;
        self.mp = None;
        self.enter(Segment::R2);
    }

    pub fn segment(&self) -> Segment {
        self.segment
    }

    pub fn is_renegotiation(&self) -> bool {
        self.renegotiation
    }

    /// The client's J24: its pad, and its J word, 16 levels or 4. Silence 2
    /// ends at the next multiple of 8, and not before its least.
    pub fn heard_j(&mut self, pad: usize, sixteen: bool) {
        self.pad = pad.min(2);
        self.phase4 = if sixteen { 2 } else { 1 };
        if self.segment == Segment::Silence2 && self.silence_2.is_none() {
            self.silence_2 = Some(SILENCE_2.max(self.at.div_ceil(8) * 8));
        }
    }

    /// Silence 2 of exactly `length` symbols, as a client that has seen R2
    /// arrive knows it was: the client's J24 said `pad` and `sixteen`.
    pub fn set_silence_2(&mut self, length: usize, pad: usize, sixteen: bool) {
        self.pad = pad.min(2);
        self.phase4 = if sixteen { 2 } else { 1 };
        self.silence_2 = Some(length);
    }

    /// TRN2B of exactly `length` symbols, as a client that has seen MP
    /// begin knows it was, with the MP and MP' the client read.
    pub fn set_trn2b(&mut self, length: usize, mp: Vec<bool>, mp_prime: Vec<bool>) {
        self.trn2b_length = Some(length);
        self.mp = Some((mp, mp_prime));
    }

    /// Symbols into the segment.
    pub fn at(&self) -> usize {
        self.at
    }

    /// The pad the training is sent for.
    pub fn pad(&self) -> usize {
        self.pad
    }

    /// Bits a symbol of TRN2B, MP, MP' and E.
    pub fn phase4_bits(&self) -> u32 {
        self.phase4
    }

    /// Whether silence 2 is waiting for the client's J24.
    pub fn awaits_j(&self) -> bool {
        self.segment == Segment::Silence2 && self.silence_2.is_none()
    }

    /// Our MP and MP', each 88 bits, once the client's MP is in: MP can
    /// start from here, once TRN2B has its least and the grid allows.
    pub fn send_mp(&mut self, mp: Vec<bool>, mp_prime: Vec<bool>) {
        self.mp = Some((mp, mp_prime));
    }

    /// Whether our MP is due and not yet given.
    pub fn wants_mp(&self) -> bool {
        self.mp.is_none() && matches!(self.segment, Segment::Trn2a | Segment::Mark | Segment::Trn2b | Segment::R2)
    }

    /// Symbols from the start of MP to the first data symbol.
    fn mp_to_data(&self) -> usize {
        2 * MP + E_BITS / self.phase4 as usize
    }

    /// One data symbol sent: the grid's count goes on.
    pub fn data_symbol(&mut self) {
        if let Some(g) = self.grid.as_mut() {
            *g += 1;
        }
    }

    /// Whether the first data symbol is due on the grid (for a test).
    pub fn on_grid(&self) -> bool {
        self.grid.is_some_and(|g| g.is_multiple_of(GRID))
    }

    fn enter(&mut self, segment: Segment) {
        self.segment = segment;
        self.at = 0;
        match segment {
            Segment::R1 => {
                self.gpa = Gpa::default();
                self.sum = 0;
                self.carried = 1;
            }
            Segment::Trn1b => {
                self.alt = 0;
                self.grid = Some(0);
            }
            Segment::Trn2a => self.alt = 0,
            Segment::Silence2 => self.silence_2 = None,
            Segment::Trn2b => self.trn2b_length = None,
            Segment::Mp => self.mp_at = 0,
            _ => {}
        }
    }

    /// The next symbol, or None once E is out and data mode is due.
    pub fn next_symbol(&mut self) -> Option<Code> {
        self.advance();
        if self.segment == Segment::Data {
            return None;
        }
        let code = self.symbol();
        self.at += 1;
        // The grid's count is the next symbol's, TRN1B's first being 0.
        if let Some(g) = self.grid.as_mut() {
            *g += 1;
        }
        Some(code)
    }

    /// Move on to the segment the next symbol is in, where this one is over.
    pub fn advance(&mut self) {
        loop {
            let length = match self.segment {
                Segment::Silence1 => Some(SILENCE_1),
                Segment::R1 | Segment::R2 => Some(R),
                Segment::Trn1a => Some(TRN1A),
                Segment::Trn1b => Some(TRN1B),
                Segment::Trn1c => Some(TRN1C),
                Segment::Js => Some(JS),
                Segment::Silence2 => self.silence_2,
                Segment::Trn2a if self.renegotiation => Some(TRN2A_RENEGOTIATION),
                Segment::Trn2a => Some(TRN2A),
                Segment::Mark => Some(MARK),
                Segment::Trn2b if self.trn2b_length.is_some() => self.trn2b_length,
                Segment::Trn2b => {
                    let due = self.mp.is_some()
                        && self.at >= TRN2B
                        && self.grid.is_some_and(|g| (g + self.mp_to_data() as u64).is_multiple_of(GRID));
                    due.then_some(self.at)
                }
                Segment::Mp | Segment::MpPrime => Some(MP),
                Segment::E => Some(E_BITS / self.phase4 as usize),
                Segment::Data => return,
            };
            if length.is_some_and(|l| self.at >= l) {
                let next = match self.segment {
                    Segment::Silence1 => Segment::R1,
                    Segment::R1 => Segment::Trn1a,
                    Segment::Trn1a => Segment::Trn1b,
                    Segment::Trn1b => Segment::Trn1c,
                    Segment::Trn1c => Segment::Js,
                    Segment::Js => Segment::Silence2,
                    Segment::Silence2 => Segment::R2,
                    Segment::R2 => Segment::Trn2a,
                    Segment::Trn2a => Segment::Mark,
                    Segment::Mark => Segment::Trn2b,
                    Segment::Trn2b => Segment::Mp,
                    Segment::Mp => Segment::MpPrime,
                    Segment::MpPrime => Segment::E,
                    Segment::E | Segment::Data => Segment::Data,
                };
                self.enter(next);
                continue;
            }
            break;
        }
    }

    /// `n` bits of `value`, least significant first, through the scrambler.
    fn scramble(&mut self, value: u32, n: u32) -> u32 {
        (0..n).fold(0, |out, i| out | u32::from(self.gpa.scramble(value >> i & 1 == 1)) << i)
    }

    /// The running sum's sign: negative when the sum is above zero.
    fn sum_sign(&self) -> bool {
        self.sum <= 0
    }

    fn summed(&mut self, magnitude: u8, positive: bool) -> Code {
        let code = if positive { magnitude | 0x80 } else { magnitude };
        self.sum += i64::from(super::value(code));
        code
    }

    /// TRN1C's, Js's, TRN2A's and MARK's symbol: an even one scrambles
    /// `value` and takes its sign from the first bit; an odd one is the
    /// running sum's.
    fn level_symbol(&mut self, value: u32) -> Code {
        let even = self.alt.is_multiple_of(2);
        self.alt += 1;
        if even {
            let bits = self.scramble(value, self.carried);
            self.summed(LEVEL, bits & 1 == 1)
        } else {
            let positive = self.sum_sign();
            self.summed(LEVEL, positive)
        }
    }

    /// TRN2B's, MP's, MP''s and E's symbol: every symbol scrambles
    /// `phase4` bits of `value`, whose magnitude they pick; an even one is
    /// negative when the scrambler's bit 24 is set, an odd one is the
    /// running sum's.
    fn pad_symbol(&mut self, value: u32) -> Code {
        let even = self.alt.is_multiple_of(2);
        self.alt += 1;
        let n = self.phase4;
        let bits = self.scramble(value, n);
        self.carried = n;
        let magnitude = if n == 2 { PAD2[self.pad][bits as usize] } else { PAD1[self.pad][bits as usize] };
        let positive = if even { !self.gpa.bit(24) } else { self.sum_sign() };
        self.summed(magnitude, positive)
    }

    fn mp_bits(&mut self) -> u32 {
        let n = self.phase4;
        let (mp, prime) = self.mp.as_ref().expect("MP starts only once it is given");
        let source = if self.segment == Segment::Mp { mp } else { prime };
        let mut value = 0;
        for i in 0..n {
            value |= u32::from(source[self.mp_at % source.len()]) << i;
            self.mp_at += 1;
        }
        value
    }

    fn symbol(&mut self) -> Code {
        match self.segment {
            Segment::Silence1 | Segment::Silence2 => 0x80,
            Segment::R1 | Segment::R2 => {
                let k = self.at;
                let positive = (k % 4 < 2) != (k >= R_BAR_FROM);
                if positive { R_LEVEL | 0x80 } else { R_LEVEL }
            }
            Segment::Trn1a => {
                let bit = self.gpa.scramble(true);
                let magnitude = if self.gpa.bit(24) { LEVEL } else { LEVEL - 1 };
                self.summed(magnitude, bit)
            }
            Segment::Trn1b => {
                let even = self.alt.is_multiple_of(2);
                self.alt += 1;
                let bits = self.scramble(7, 3);
                let positive = if even { self.gpa.bit(23) } else { self.sum_sign() };
                self.summed(TRN1B_LEVELS[bits as usize], positive)
            }
            Segment::Trn1c | Segment::Trn2a => self.level_symbol(1),
            Segment::Js => {
                if self.alt.is_multiple_of(2) {
                    let bit = u32::from(J16 >> (self.j_bits % 16) & 1);
                    self.j_bits += 1;
                    self.level_symbol(bit)
                } else {
                    self.level_symbol(0)
                }
            }
            Segment::Mark => self.level_symbol(0),
            Segment::Trn2b => self.pad_symbol(1),
            Segment::Mp | Segment::MpPrime => {
                let value = self.mp_bits();
                self.pad_symbol(value)
            }
            Segment::E => self.pad_symbol(3),
            Segment::Data => unreachable!("no training symbol in data mode"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The symbols up to the first of `segment`.
    fn run_to(t: &mut Training, segment: Segment) -> Vec<Code> {
        let mut out = Vec::new();
        loop {
            t.advance();
            if t.segment() == segment {
                return out;
            }
            out.push(t.next_symbol().expect("still training"));
        }
    }

    /// `n` symbols of the segment it is in.
    fn send(t: &mut Training, n: usize) {
        while t.at < n {
            t.next_symbol();
        }
    }

    #[test]
    fn the_first_half_has_the_facts_lengths() {
        let mut t = Training::new();
        let mut lengths = Vec::new();
        let mut last = t.segment();
        let mut n = 0;
        while t.segment() != Segment::Silence2 || t.at < 100 {
            t.advance();
            if t.segment() != last {
                lengths.push((last, n));
                last = t.segment();
                n = 0;
            }
            t.next_symbol();
            n += 1;
        }
        assert_eq!(
            lengths,
            vec![
                (Segment::Silence1, SILENCE_1),
                (Segment::R1, R),
                (Segment::Trn1a, TRN1A),
                (Segment::Trn1b, TRN1B),
                (Segment::Trn1c, TRN1C),
                (Segment::Js, JS),
            ]
        );
    }

    /// R1 is `+ + - -` at 0x54 with its last 24 turned; R2 is the same
    /// octets ("Oracle": "R1 and R2 are the same octets").
    #[test]
    fn r1_and_r2_are_the_same() {
        let mut t = Training::new();
        run_to(&mut t, Segment::R1);
        let r1 = run_to(&mut t, Segment::Trn1a);
        assert_eq!(&r1[..4], &[0xd4, 0xd4, 0x54, 0x54]);
        assert_eq!(&r1[R_BAR_FROM..R_BAR_FROM + 4], &[0x54, 0x54, 0xd4, 0xd4]);
        run_to(&mut t, Segment::Silence2);
        send(&mut t, 13_000);
        t.heard_j(0, true);
        run_to(&mut t, Segment::R2);
        let r2 = run_to(&mut t, Segment::Trn2a);
        assert_eq!(r1, r2);
    }

    /// The J after 12000 symbols of silence 2 ends it at 12288; after 13000,
    /// at 13000 (the facts' "Oracle").
    #[test]
    fn silence_2_waits_for_the_j_and_its_least() {
        for (j_at, expect) in [(12_000, 12_288), (13_000, 13_000), (13_001, 13_008)] {
            let mut t = Training::new();
            run_to(&mut t, Segment::Silence2);
            send(&mut t, j_at);
            t.heard_j(0, true);
            let silence = j_at + run_to(&mut t, Segment::R2).len();
            assert_eq!(silence, expect, "J after {j_at}");
        }
    }

    /// TRN1B's first symbol is the grid's 0, MP starts so that data starts
    /// on a multiple of 24, and TRN2B has its least first.
    #[test]
    fn data_starts_on_the_grid() {
        for (j_at, mp_after) in [(12_000, 3_000), (13_000, 3_000), (12_345, 100)] {
            let mut t = Training::new();
            run_to(&mut t, Segment::Silence2);
            send(&mut t, j_at);
            t.heard_j(1, true);
            run_to(&mut t, Segment::Trn2b);
            send(&mut t, mp_after);
            t.send_mp(vec![true; 88], vec![false; 88]);
            let trn2b = mp_after + run_to(&mut t, Segment::Mp).len();
            assert!(trn2b >= TRN2B);
            assert!(trn2b < TRN2B.max(mp_after) + 24);
            let rest = run_to(&mut t, Segment::Data).len();
            assert_eq!(rest, 1420);
            assert!(t.on_grid(), "J at {j_at}");
        }
    }

    /// The facts' "Oracle": with the J after 12000 and the MP after 3000 of
    /// TRN2B, TRN2B is 3012 symbols; after 13000, 3020.
    #[test]
    fn trn2b_lengths_match_the_oracle() {
        for (j_at, expect) in [(12_000, 3012), (13_000, 3020)] {
            let mut t = Training::new();
            run_to(&mut t, Segment::Silence2);
            send(&mut t, j_at);
            t.heard_j(0, true);
            run_to(&mut t, Segment::Trn2b);
            send(&mut t, 3000);
            t.send_mp(vec![true; 88], vec![false; 88]);
            let trn2b = 3000 + run_to(&mut t, Segment::Mp).len();
            assert_eq!(trn2b, expect, "J after {j_at}");
        }
    }

    /// A renegotiation: R2, TRN2A of 2048, MARK, TRN2B of at least 2048 on
    /// the grid, then 1432 to data, all at one bit a symbol with PAD1's
    /// magnitudes.
    #[test]
    fn a_renegotiation_is_short_and_one_bit() {
        let mut t = Training::new();
        run_to(&mut t, Segment::Silence2);
        send(&mut t, 12_000);
        t.heard_j(0, true);
        run_to(&mut t, Segment::Trn2b);
        send(&mut t, 3000);
        t.send_mp(vec![true; 88], vec![false; 88]);
        run_to(&mut t, Segment::Data);
        for _ in 0..8 * 1001 {
            t.data_symbol();
        }
        t.renegotiate();
        assert_eq!(run_to(&mut t, Segment::Trn2a).len(), R);
        assert_eq!(run_to(&mut t, Segment::Mark).len(), TRN2A_RENEGOTIATION);
        run_to(&mut t, Segment::Trn2b);
        send(&mut t, 1500);
        t.send_mp(vec![true; 88], vec![false; 88]);
        let trn2b = run_to(&mut t, Segment::Mp);
        // The oracle's 2064: 2048 and the grid.
        assert_eq!(1500 + trn2b.len(), 2064);
        for c in &trn2b {
            assert!(PAD1[0].contains(&(c & 0x7f)), "{c:02x}");
        }
        assert_eq!(run_to(&mut t, Segment::Data).len(), 1432);
        assert!(t.on_grid());
    }
}
