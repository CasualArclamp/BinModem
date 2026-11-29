//! ITU-T V.91: a digital modem at both ends of a 4-wire digital connection,
//! PCM codewords in both directions, 28 000 to 64 000 bit/s.
//!
//! V.91 is the V.90 digital modem's transmitter facing another of itself. No
//! codec is on the path: each end hands G.711 codewords to the network and
//! reads the codewords the far end handed over (6.2: "The symbol rate shall
//! be 8000 established by timing from the digital network interface"). So
//! the receiver decides nothing by amplitude. It reads octets, and what the
//! route does to them (robbed bits, pads, a law change) it learns once from
//! the DIL, exactly.
//!
//! The encoder is V.90's (6.3, "As defined in 5.4/V.90") with Sr = 0, S = 6
//! and K from 15 to 42 (6.3.2), which [`crate::v90::encoder`] already is. The
//! start-up is V.91's own (clause 7 and 8.2): Ez, INFO, the DIL, SCR, CP, Es
//! and B1, every one of them carried as the sign of Ucode 66 except the DIL
//! and B1. Transparent mode (6.5, 8.7) puts the data bits on the network
//! interface as they are, eight to an octet, for 64 000 bit/s.
//!
//! This module holds the sequences: INFO (Table 6), CP (Table 4), the control
//! channel (Table 3) and the default DIL (Table 5). [`modem`] runs the start-up
//! and data mode, and [`line`] puts it on a line at the line's rate.

pub mod line;
pub mod modem;

use crate::v34::info::crc;
use crate::v90::sequences::{self, BLOCK, Descriptor, Mask, SYNC_ONES, frame, get, put, unframe};

/// The symbol rate (6.2).
pub const FS: f64 = 8000.0;

/// The Ucode whose sign carries Ez, INFO, J, PHIL, Em, Eu, SCR, CP and Es
/// (7.4 to 7.11).
pub const U66: u8 = 66;

/// INFO's length in bits (Table 6: bits 0 to 61).
pub const INFO_BITS: usize = 62;

/// Table 6: "Fill bits: 1111" and "Frame sync: 01110010, where the left-most
/// bit is first in time".
const FILL: [bool; 4] = [true; 4];
const SYNC: [bool; 8] = [false, true, true, true, false, false, true, false];

/// Table 2: K, the bits into the modulus encoder, runs from 15 to 42 with
/// S = 6 sign bits.
pub const K_RANGE: (u32, u32) = (15, 42);
pub const S: u32 = 6;

/// Table 4, bits 20:24: "drn, between 0 and 28 ... Data signalling rate =
/// (drn + 20) * 8000/6".
pub const MOST_DRN: u8 = 28;

/// 8.7: "A modem granting a request to enter transparent data mode shall set
/// drn to 28."
pub const TRANSPARENT_DRN: u8 = 28;

/// The data signalling rate a `drn` names, in whole bit/s (Table 4).
pub fn rate(drn: u8) -> u32 {
    (u32::from(drn) + 20) * 8000 / 6
}

/// The `drn` for K bits into the modulus encoder and S = 6.
pub fn drn_for(k: u32) -> u8 {
    (k + S - 20) as u8
}

/// K for a `drn`.
pub fn k_for(drn: u8) -> u32 {
    u32::from(drn) + 20 - S
}

/// INFO (Table 6), as one end sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Info {
    /// Bit 26: "Set to 0 to request default DIL". True asks for a DIL of this
    /// end's own, which then goes in J (8.2.1.5).
    pub specific_dil: bool,
    /// Bit 27: "Set to 1 to request the control channel".
    pub control_channel: bool,
    /// Bit 28: "Set to 1 to acknowledge correct reception of an INFO frame":
    /// an INFO'.
    pub acknowledge: bool,
    /// Bits 33:37: "Maximum transmit power. 0 denotes unspecified ... 1
    /// denotes -1 dBm0 and 31 denotes -16 dBm0".
    pub max_power: u8,
    /// Bit 38: the transmit power is measured after the digital impairments.
    pub power_at_receiver: bool,
    /// Bit 39: "PCM coding used by the transmitter: 0 = mu-law, 1 = A-law".
    pub a_law: bool,
    /// Bit 40: "Set to 1 to request transparent data mode".
    pub transparent: bool,
    /// Bit 41: clear down if the request for transparent mode is not granted.
    pub transparent_or_clear: bool,
}

impl Info {
    /// The 30 information bits, 12 to 41.
    fn information(&self) -> Vec<bool> {
        let mut bits = Vec::with_capacity(30);
        put(&mut bits, 0, 14); // 12:25 reserved
        bits.push(self.specific_dil); // 26
        bits.push(self.control_channel); // 27
        bits.push(self.acknowledge); // 28
        put(&mut bits, 0, 4); // 29:32 reserved
        put(&mut bits, u32::from(self.max_power.min(31)), 5); // 33:37
        bits.push(self.power_at_receiver); // 38
        bits.push(self.a_law); // 39
        bits.push(self.transparent); // 40
        bits.push(self.transparent && self.transparent_or_clear); // 41
        bits
    }

    /// The whole sequence, bit 0 first in time.
    pub fn to_bits(&self) -> Vec<bool> {
        let information = self.information();
        let mut bits = Vec::with_capacity(INFO_BITS);
        bits.extend(FILL);
        bits.extend(SYNC);
        bits.extend_from_slice(&information);
        // "The CRC generator is described in 10.1.2.3.2/V.34": over the
        // information, as V.34's own INFO sequences have it.
        put(&mut bits, u32::from(crc(&information)), 16); // 42:57
        bits.extend(FILL); // 58:61
        bits
    }

    /// The INFO `bits` hold, if the fill, the sync and the CRC are right.
    pub fn from_bits(bits: &[bool]) -> Option<Self> {
        if bits.len() < INFO_BITS || bits[..4] != FILL || bits[4..12] != SYNC || bits[58..62] != FILL {
            return None;
        }
        let information = &bits[12..42];
        if crc(information) != get(bits, 42, 16) as u16 {
            return None;
        }
        Some(Self {
            specific_dil: information[14],
            control_channel: information[15],
            acknowledge: information[16],
            max_power: get(information, 21, 5) as u8,
            power_at_receiver: information[26],
            a_law: information[27],
            transparent: information[28],
            transparent_or_clear: information[29],
        })
    }
}

/// CP (Table 4): the constellations the far end is to send with.
///
/// Table 4 keeps Table 14/V.90's layout and leaves most of V.90's fields
/// reserved: bit 18 becomes "transparent mode granted", bit 19 is "Set to 1
/// to maintain V.90 compatibility", and nothing about shaping, the
/// upstream or the codec remains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cp {
    /// Bit 18: "Set to 1 indicates transparent mode granted".
    pub transparent: bool,
    /// Bits 20:24: the rate, `(drn + 20) * 8000/6`; 0 is cleardown (8.6).
    pub drn: u8,
    /// Bit 33: "1 = received CP from far end": a CP'.
    pub acknowledge: bool,
    /// Bits 103:127: the constellation each data frame interval uses.
    pub intervals: [u8; 6],
    /// The constellations, index 0 first: bit u set for Ucode u.
    pub constellations: Vec<Mask>,
}

/// Information blocks before the constellations: bits 18:135.
const CP_HEADER_BLOCKS: usize = 7;
/// Blocks for one constellation mask, one a Uchord.
const MASK_BLOCKS: usize = 8;
/// "Fill bits: 0s to extend the CP sequence length to the next multiple of
/// 6 bits".
const CP_UNIT: usize = 6;

impl Cp {
    pub fn acknowledged(&self) -> Self {
        Self { acknowledge: true, ..self.clone() }
    }

    /// The Ucodes interval `i` is to carry.
    pub fn points(&self, i: usize) -> Vec<u8> {
        let mask = self.constellations.get(usize::from(self.intervals[i])).copied().unwrap_or(0);
        (0..128u8).filter(|&u| mask >> u & 1 == 1).collect()
    }

    /// The rate it names.
    pub fn rate(&self) -> u32 {
        if self.transparent { 64_000 } else { rate(self.drn) }
    }

    fn count(intervals: &[u8; 6]) -> usize {
        usize::from(intervals.iter().copied().max().unwrap_or(0)) + 1
    }

    /// The whole sequence, bit 0 first in time.
    pub fn to_bits(&self) -> Vec<bool> {
        let mut information = Vec::new();
        information.push(self.transparent); // 18
        information.push(true); // 19: "Set to 1 to maintain V.90 compatibility"
        put(&mut information, u32::from(self.drn.min(MOST_DRN)), 5); // 20:24
        put(&mut information, 0, 5); // 25:29 reserved
        put(&mut information, 0, 3); // 30:32 "Set to 0 to maintain V.90 compatibility"
        information.push(self.acknowledge); // 33
        // 35:50, 52:67, 69:84 and 86:101: reserved.
        put(&mut information, 0, 16);
        put(&mut information, 0, 16);
        put(&mut information, 0, 16);
        put(&mut information, 0, 16);
        for index in self.intervals {
            put(&mut information, u32::from(index.min(5)), 4); // 103:127
        }
        information.push(false); // 128: "Set to 0 to maintain V.90 compatibility"
        put(&mut information, 0, 7); // 129:135 reserved
        for k in 0..Self::count(&self.intervals) {
            let mask = self.constellations.get(k).copied().unwrap_or(0);
            for chord in 0..8 {
                put(&mut information, (mask >> (16 * chord)) as u32 & 0xffff, 16);
            }
        }
        let mut bits = frame(&information);
        bits.push(false); // "Fill bit: 0"
        bits.resize(bits.len().div_ceil(CP_UNIT) * CP_UNIT, false);
        bits
    }

    /// How long the sequence that starts `bits` is, once its header is in.
    fn length(bits: &[bool]) -> Option<usize> {
        let header = SYNC_ONES + CP_HEADER_BLOCKS * (BLOCK + 1);
        if bits.len() < header {
            return None;
        }
        let intervals = Self::read_intervals(bits);
        let blocks = CP_HEADER_BLOCKS + MASK_BLOCKS * Self::count(&intervals);
        let through_crc = SYNC_ONES + (blocks + 1) * (BLOCK + 1);
        Some((through_crc + 1).div_ceil(CP_UNIT) * CP_UNIT)
    }

    fn read_intervals(bits: &[bool]) -> [u8; 6] {
        let at = |block: usize, bit: usize| SYNC_ONES + block * (BLOCK + 1) + 1 + bit;
        std::array::from_fn(|i| {
            let (block, bit) = if i < 4 { (5, 4 * i) } else { (6, 4 * (i - 4)) };
            (get(bits, at(block, bit), 4) as u8).min(5)
        })
    }

    pub fn from_bits(bits: &[bool]) -> Option<Self> {
        let length = Self::length(bits)?;
        if bits.len() < length {
            return None;
        }
        let intervals = Self::read_intervals(bits);
        let count = Self::count(&intervals);
        let information = unframe(bits, CP_HEADER_BLOCKS + MASK_BLOCKS * count)?;
        let drn = get(&information, 2, 5) as u8;
        if drn > MOST_DRN {
            return None;
        }
        let constellations = (0..count)
            .map(|k| {
                let from = CP_HEADER_BLOCKS * BLOCK + k * MASK_BLOCKS * BLOCK;
                (0..MASK_BLOCKS).fold(0, |m, chord| m | Mask::from(get(&information, from + chord * BLOCK, 16)) << (16 * chord))
            })
            .collect();
        Some(Self { transparent: information[0], drn, acknowledge: information[15], intervals, constellations })
    }
}

/// Finds CP sequences in descrambled bits.
///
/// A CP starts at a zero behind seventeen ones or more, the last seventeen
/// its sync: SCR descrambles to ones, so the first CP of a group has more
/// than seventeen in front of it. The CRC throws out false starts.
#[derive(Debug, Clone, Default)]
pub struct CpFinder {
    bits: Vec<bool>,
    ones: usize,
    starts: Vec<usize>,
}

impl CpFinder {
    /// The next bit; a CP whose last bit (fill included) this was, if any.
    pub fn feed(&mut self, bit: bool) -> Option<Cp> {
        if !bit && self.ones >= SYNC_ONES {
            self.starts.push(self.bits.len() - SYNC_ONES);
        }
        self.ones = if bit { self.ones + 1 } else { 0 };
        self.bits.push(bit);
        let mut found = None;
        let bits = &self.bits;
        self.starts.retain(|&start| {
            if found.is_some() {
                return false;
            }
            let Some(length) = Cp::length(&bits[start..]) else { return true };
            if bits.len() - start < length {
                return true;
            }
            found = Cp::from_bits(&bits[start..start + length]);
            false
        });
        if found.is_some() {
            self.starts.clear();
            self.bits.clear();
            self.ones = 0;
        }
        let keep_from = self.starts.first().copied().unwrap_or(self.bits.len().saturating_sub(SYNC_ONES));
        if keep_from > 4096 {
            self.bits.drain(..keep_from);
            for start in &mut self.starts {
                *start -= keep_from;
            }
        }
        found
    }
}

/// Table 3: the control channel's 96 bits, bit 0 first.
pub const CONTROL_BITS: usize = 96;
/// "uses all 6 sign bits of every 64th data frame" (6.3.9).
pub const CONTROL_EVERY: u64 = 64;
/// Table 3, bits 0:15: "Digital slip detection pattern: 0111011111111010",
/// taken left-most bit first in time, as Table 6's frame sync is.
pub const SLIP_PATTERN: [bool; 16] = [
    false, true, true, true, false, true, true, true, true, true, true, true, true, false, true, false,
];
/// Table 3, bits 24:77: the secondary channel's bits a sequence.
pub const SECONDARY_BITS: usize = 54;

/// One control channel sequence (Table 3).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Control {
    /// Bit 16: cleardown (8.6).
    pub cleardown: bool,
    /// Bit 17: a retrain follows this sequence (8.4.1).
    pub retrain: bool,
    /// Bits 24:77: secondary channel data, [`SECONDARY_BITS`] of them.
    pub secondary: Vec<bool>,
}

impl Control {
    /// Bits 16:77, which the CRC covers. Table 3 does not say which bits the
    /// CRC of 10.1.2.3.2/V.34 is over; this takes the bits between the slip
    /// pattern (the sequence's sync) and the CRC, as every V.34 and V.90
    /// sequence takes everything between its sync and its CRC.
    fn information(&self) -> Vec<bool> {
        let mut bits = Vec::with_capacity(62);
        bits.push(self.cleardown);
        bits.push(self.retrain);
        put(&mut bits, 0, 6); // 18:23 reserved
        bits.extend((0..SECONDARY_BITS).map(|i| self.secondary.get(i).copied().unwrap_or(false)));
        bits
    }

    pub fn to_bits(&self) -> Vec<bool> {
        let information = self.information();
        let mut bits = Vec::with_capacity(CONTROL_BITS);
        bits.extend(SLIP_PATTERN);
        bits.extend_from_slice(&information);
        put(&mut bits, u32::from(crc(&information)), 16); // 78:93
        put(&mut bits, 0, 2); // 94:95 "Fill bits: 00"
        bits
    }

    pub fn from_bits(bits: &[bool]) -> Option<Self> {
        if bits.len() < CONTROL_BITS || bits[..16] != SLIP_PATTERN {
            return None;
        }
        let information = &bits[16..78];
        (crc(information) == get(bits, 78, 16) as u16).then(|| Self {
            cleardown: information[0],
            retrain: information[1],
            secondary: information[8..8 + SECONDARY_BITS].to_vec(),
        })
    }
}

/// The default DIL (Table 5): N = 125, LSP = LTP = 12, SP = 0FC0 hex, TP =
/// 0FFF hex, H1 to H8 = 1, REF1 to REF8 = 0, and the training symbols 124,
/// 0, 123, 1, ... down to 62. Each segment is (1 + 1) x 6 = 12 symbols, all
/// of them the training symbol, the first six negative and the last six
/// positive: every code in every interval once with each sign.
pub fn default_dil() -> Descriptor {
    let bits = |value: u32| (0..12).map(|i| value >> i & 1 == 1).collect::<Vec<bool>>();
    let mut ucodes = Vec::with_capacity(125);
    for n in 0..62u8 {
        ucodes.push(124 - n);
        ucodes.push(n);
    }
    ucodes.push(62);
    Descriptor { signs: bits(0x0fc0), training: bits(0x0fff), h: [1; 8], refs: [0; 8], ucodes }
}

/// The DIL a modem that wants one of its own asks for in J: a pass through
/// every code from loud to quiet, each in every interval with both signs,
/// as the default DIL is, but in the order of [`default_dil`] turned round.
/// For tests of the J path, and for a modem told not to take the default.
pub fn own_dil() -> Descriptor {
    let mut d = default_dil();
    d.ucodes.reverse();
    d
}

/// The DIL descriptor as J carries it (7.9: "The definition of the bits in J
/// is given in Table 12/V.90").
pub fn j_bits(d: &Descriptor) -> Vec<bool> {
    d.to_bits()
}

/// The DIL descriptor in `bits`, as [`sequences::DescriptorFinder`] reads it.
pub fn descriptor_finder() -> sequences::DescriptorFinder {
    sequences::DescriptorFinder::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_is_sixty_two_bits_and_reads_back() {
        let info = Info {
            specific_dil: true,
            control_channel: true,
            acknowledge: true,
            max_power: 23,
            power_at_receiver: false,
            a_law: true,
            transparent: true,
            transparent_or_clear: true,
        };
        let bits = info.to_bits();
        assert_eq!(bits.len(), INFO_BITS);
        // Table 6: fill 1111, then 01110010, and fill again at 58:61.
        assert_eq!(&bits[..12], &[true, true, true, true, false, true, true, true, false, false, true, false]);
        assert!(bits[58..].iter().all(|b| *b));
        assert!(bits[26] && bits[27] && bits[28] && bits[39] && bits[40] && bits[41]);
        assert_eq!(get(&bits, 33, 5), 23);
        assert_eq!(Info::from_bits(&bits), Some(info));
        let mut broken = bits.clone();
        broken[30] ^= true;
        assert_eq!(Info::from_bits(&broken), None);
    }

    /// Bit 41 "may only be set to 1 if bit 40 is set to 1".
    #[test]
    fn clearing_down_without_transparent_mode_is_never_asked_for() {
        let bits = Info { transparent_or_clear: true, ..Info::default() }.to_bits();
        assert!(!bits[41]);
    }

    #[test]
    fn cp_reads_back_and_fills_to_six_bits() {
        let full: Mask = !0;
        let cp = Cp {
            transparent: true,
            drn: 27,
            acknowledge: true,
            intervals: [0, 1, 0, 1, 0, 1],
            constellations: vec![full >> 3, full >> 5],
        };
        let bits = cp.to_bits();
        assert_eq!(bits.len() % 6, 0);
        assert!(bits[18], "bit 18: transparent granted");
        assert!(bits[19], "bit 19: V.90 compatibility");
        assert_eq!(get(&bits, 20, 5), 27);
        assert!(bits[33]);
        assert_eq!(Cp::from_bits(&bits), Some(cp.clone()));
        // Through the finder, behind SCR's ones and in front of more.
        let mut finder = CpFinder::default();
        let mut found = Vec::new();
        for bit in std::iter::repeat_n(true, 40).chain(bits.iter().copied()).chain(bits.iter().copied()) {
            if let Some(cp) = finder.feed(bit) {
                found.push(cp);
            }
        }
        assert_eq!(found, vec![cp.clone(), cp]);
    }

    #[test]
    fn the_rates_run_from_28000_to_64000() {
        assert_eq!(rate(drn_for(15)), 28_000);
        assert_eq!(rate(drn_for(42)), 64_000);
        assert_eq!(rate(drn_for(41)), 62_666);
        assert_eq!(drn_for(42), TRANSPARENT_DRN);
        assert_eq!(k_for(drn_for(33)), 33);
    }

    #[test]
    fn the_control_channel_reads_back() {
        let c = Control { cleardown: true, retrain: false, secondary: (0..54).map(|i| i % 3 == 0).collect() };
        let bits = c.to_bits();
        assert_eq!(bits.len(), CONTROL_BITS);
        assert_eq!(&bits[..16], &SLIP_PATTERN);
        assert_eq!(Control::from_bits(&bits), Some(c));
    }

    /// Table 5, and the two facts 7.3 states about it: the first segment
    /// trains Ucode 124 and the second Ucode 0.
    #[test]
    fn the_default_dil_is_table_five() {
        let d = default_dil();
        assert_eq!(d.ucodes.len(), 125);
        assert_eq!(&d.ucodes[..4], &[124, 0, 123, 1]);
        assert_eq!(*d.ucodes.last().unwrap(), 62);
        let mut sorted = d.ucodes.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..125).collect::<Vec<u8>>());
        assert_eq!(d.len(), 125 * 12);
        let first: Vec<(u8, bool)> = d.symbols().take(12).collect();
        assert!(first.iter().all(|&(u, _)| u == 124));
        assert!(first[..6].iter().all(|&(_, p)| !p) && first[6..].iter().all(|&(_, p)| p));
        // And J carries it whole.
        let mut finder = descriptor_finder();
        let found = j_bits(&d).into_iter().find_map(|b| finder.feed(b));
        assert_eq!(found, Some(d));
    }
}
