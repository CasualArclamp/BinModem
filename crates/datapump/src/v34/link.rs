//! What two of these modems tell each other over the V.34 auxiliary channel:
//! how well each end receives the other, so that each end can see the far
//! end's figures beside its own, and change its own transmit level and
//! receive rate before the line forces a retrain.
//!
//! V.34 carries the auxiliary channel as bare bits (8.3), 200 a second, and
//! leaves what they mean to Annex A. The messages here are this modem's own.
//! A far end that does not set the MP's auxiliary bit never sees them, and a
//! call to one goes as it would have without them.
//!
//! Each message is an HDLC frame on the auxiliary bits: a flag of 01111110,
//! the message with a 0 put in after every five 1s, its FCS-16, and a flag
//! again -- V.42's frame, without the address and control fields. Between
//! frames the channel sends its idle ones. Every message starts with a
//! version byte and a type byte, so that the format can grow: a reader takes
//! the fields it knows from a message of a later version and leaves the
//! rest, and passes over a type it does not know.
//!
//! See `docs/design/v34-link-reports.md` for the format and the actions.

/// The version of the message format this modem writes.
pub const VERSION: u8 = 1;

/// Message types.
pub const LINK_REPORT: u8 = 1;
pub const SIDE_DATA: u8 = 2;

/// The most side channel bytes one message carries.
pub const SIDE_DATA_MOST: usize = 32;

/// The HDLC flag.
const FLAG: u8 = 0x7e;

/// FCS-16 of V.42 8.1.1.6.1 and ISO/IEC 13239: the CRC-CCITT with its bits
/// in the order they are sent, from all ones, complemented.
fn fcs16(bytes: &[u8]) -> u16 {
    let mut fcs = 0xffffu16;
    for &byte in bytes {
        fcs ^= u16::from(byte);
        for _ in 0..8 {
            fcs = if fcs & 1 == 1 { (fcs >> 1) ^ 0x8408 } else { fcs >> 1 };
        }
    }
    !fcs
}

/// What the FCS-16 of a message and its own FCS comes to when nothing was
/// damaged.
const GOOD_FCS: u16 = 0xf0b8;

/// The bits of one HDLC frame that carries `message`: flag, message and FCS
/// with zeros put in, flag. Each byte goes first bit least significant.
pub fn frame(message: &[u8]) -> Vec<bool> {
    let fcs = fcs16(message);
    let mut bytes = message.to_vec();
    bytes.extend(fcs.to_le_bytes());
    let flag = |bits: &mut Vec<bool>| bits.extend((0..8).map(|i| FLAG >> i & 1 == 1));
    let mut bits = Vec::with_capacity(16 + bytes.len() * 10);
    flag(&mut bits);
    let mut ones = 0;
    for byte in bytes {
        for i in 0..8 {
            let bit = byte >> i & 1 == 1;
            bits.push(bit);
            ones = if bit { ones + 1 } else { 0 };
            if ones == 5 {
                bits.push(false);
                ones = 0;
            }
        }
    }
    flag(&mut bits);
    bits
}

/// Reads HDLC frames off the auxiliary bits.
#[derive(Debug, Clone, Default)]
pub struct Deframer {
    /// The last eight bits, for the flag.
    shift: u8,
    /// Ones in a row.
    ones: u32,
    /// Bits of the frame being read, with the inserted zeros taken out, and
    /// whether a flag has opened one.
    bits: Vec<bool>,
    open: bool,
    /// Frames whose FCS was wrong.
    damaged: u64,
}

impl Deframer {
    /// One bit: the message, without its FCS, when a frame ends whole.
    pub fn feed(&mut self, bit: bool) -> Option<Vec<u8>> {
        self.shift = (self.shift >> 1) | (u8::from(bit) << 7);
        if self.shift == FLAG {
            // The flag's first seven bits went into `bits`; take them out.
            let mut ended = None;
            if self.open && self.bits.len() >= 7 {
                self.bits.truncate(self.bits.len() - 7);
                ended = self.close();
            }
            self.open = true;
            self.bits.clear();
            self.ones = 0;
            return ended;
        }
        if !self.open {
            return None;
        }
        if bit {
            self.ones += 1;
            if self.ones >= 7 {
                // An abort, or the channel's idle ones.
                self.open = false;
                self.bits.clear();
                return None;
            }
            self.bits.push(true);
        } else {
            if self.ones == 5 {
                // A zero put in by the sender.
                self.ones = 0;
                return None;
            }
            self.ones = 0;
            self.bits.push(false);
        }
        None
    }

    /// The frame just read, if it is whole bytes, long enough, and its FCS
    /// is right.
    fn close(&mut self) -> Option<Vec<u8>> {
        if self.bits.is_empty() {
            return None;
        }
        if !self.bits.len().is_multiple_of(8) || self.bits.len() < 8 * 4 {
            self.damaged += 1;
            return None;
        }
        let bytes: Vec<u8> = self.bits.chunks(8).map(|c| c.iter().enumerate().fold(0u8, |b, (i, &x)| b | u8::from(x) << i)).collect();
        // The FCS over the message and its own FCS, complemented back.
        if fcs16(&bytes) != !GOOD_FCS {
            self.damaged += 1;
            return None;
        }
        Some(bytes[..bytes.len() - 2].to_vec())
    }

    /// Frames read whose FCS was wrong, or that were not whole bytes.
    pub fn damaged(&self) -> u64 {
        self.damaged
    }
}

/// How one end receives the other: what goes in a link report.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LinkReport {
    /// Counts reports, so that a lost one can be seen.
    pub sequence: u8,
    /// Signal to noise of the receiver's decisions, in dB.
    pub snr_db: f64,
    /// The same in the lower, middle and upper thirds of the band, from the
    /// colour of the noise the equaliser leaves.
    pub band_snr_db: [f64; 3],
    /// How far the signal to noise the decoder gets is above what the
    /// receive rate needs, in dB; less than 0 is short of it.
    pub margin_db: f64,
    /// The rate the receiver receives at, and the fastest it could take now,
    /// as multiples of 2400.
    pub receive_rate: u8,
    pub best_rate: u8,
    /// The received level against this end's own transmit level, in dB.
    pub level_db: f64,
    /// Received samples clipped at full scale since the last report: two
    /// in a row the same, at 0.99 of full scale or more.
    pub clipped: u8,
    /// The echo canceller's return loss, in dB, if there is one to read.
    pub echo_loss_db: Option<f64>,
    /// The far clock against this one, in parts per million.
    pub drift_ppm: f64,
    /// The prediction gain the far end's precoding gives this receiver, in
    /// dB; 0 without precoding.
    pub precoding_gain_db: f64,
    /// Times the decoder lost its place and found it again, since the call
    /// began.
    pub strays: u16,
    /// Error control frames received with a wrong FCS, since the call began,
    /// modulo 65 536.
    pub frame_errors: u16,
    /// Rate renegotiations and retrains since the call began.
    pub renegotiations: u8,
    pub retrains: u8,
}

/// Bytes of a version 1 link report's fields, after the version and type.
const REPORT_FIELDS: usize = 20;

/// A quarter of a decibel a step, 0 to 63.75.
fn quarters(db: f64) -> u8 {
    (db * 4.0).round().clamp(0.0, 255.0) as u8
}

/// A quarter of a decibel a step, -32 to 31.75.
fn signed_quarters(db: f64) -> u8 {
    (db * 4.0).round().clamp(-128.0, 127.0) as i8 as u8
}

/// Half a decibel a step, -64 to 63.5.
fn signed_halves(db: f64) -> u8 {
    (db * 2.0).round().clamp(-128.0, 127.0) as i8 as u8
}

impl LinkReport {
    /// As a message: version, type, and the fields in the order of the
    /// format (see the module comment), two-byte fields least significant
    /// byte first.
    pub fn to_message(&self) -> Vec<u8> {
        let mut m = vec![VERSION, LINK_REPORT, self.sequence, quarters(self.snr_db)];
        m.extend(self.band_snr_db.map(quarters));
        m.push(signed_quarters(self.margin_db));
        m.push(self.receive_rate);
        m.push(self.best_rate);
        m.push(signed_halves(self.level_db));
        m.push(self.clipped);
        m.push(self.echo_loss_db.map_or(0xff, |db| (db * 2.0).round().clamp(0.0, 254.0) as u8));
        m.extend(((self.drift_ppm * 10.0).round().clamp(-32768.0, 32767.0) as i16).to_le_bytes());
        m.push(quarters(self.precoding_gain_db));
        m.extend(self.strays.to_le_bytes());
        m.extend(self.frame_errors.to_le_bytes());
        m.push(self.renegotiations);
        m.push(self.retrains);
        debug_assert_eq!(m.len(), 2 + REPORT_FIELDS);
        m
    }

    /// From a message's fields after the version and type. A later version
    /// may have more fields after these, which are left.
    fn from_fields(f: &[u8]) -> Option<Self> {
        if f.len() < REPORT_FIELDS {
            return None;
        }
        let q = |b: u8| f64::from(b) / 4.0;
        let sq = |b: u8| f64::from(b as i8) / 4.0;
        Some(Self {
            sequence: f[0],
            snr_db: q(f[1]),
            band_snr_db: [q(f[2]), q(f[3]), q(f[4])],
            margin_db: sq(f[5]),
            receive_rate: f[6],
            best_rate: f[7],
            level_db: f64::from(f[8] as i8) / 2.0,
            clipped: f[9],
            echo_loss_db: (f[10] != 0xff).then(|| f64::from(f[10]) / 2.0),
            drift_ppm: f64::from(i16::from_le_bytes([f[11], f[12]])) / 10.0,
            precoding_gain_db: q(f[13]),
            strays: u16::from_le_bytes([f[14], f[15]]),
            frame_errors: u16::from_le_bytes([f[16], f[17]]),
            renegotiations: f[18],
            retrains: f[19],
        })
    }
}

/// A message read off the channel.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Report(LinkReport),
    Side(Vec<u8>),
    /// A type, or a version, this modem does not know.
    Unknown,
}

impl Message {
    /// From a frame's message. A version older than 1 does not exist, and
    /// is unknown; a later one is read as far as version 1 goes.
    pub fn parse(m: &[u8]) -> Self {
        let (Some(&version), Some(&kind)) = (m.first(), m.get(1)) else { return Self::Unknown };
        if version < 1 {
            return Self::Unknown;
        }
        match kind {
            LINK_REPORT => LinkReport::from_fields(&m[2..]).map_or(Self::Unknown, Self::Report),
            SIDE_DATA => Self::Side(m[2..].to_vec()),
            _ => Self::Unknown,
        }
    }

    /// A side channel message for `bytes`, of at most [`SIDE_DATA_MOST`].
    pub fn side(bytes: &[u8]) -> Vec<u8> {
        let mut m = vec![VERSION, SIDE_DATA];
        m.extend_from_slice(&bytes[..bytes.len().min(SIDE_DATA_MOST)]);
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> LinkReport {
        LinkReport {
            sequence: 7,
            snr_db: 38.25,
            band_snr_db: [40.0, 38.5, 31.75],
            margin_db: -1.5,
            receive_rate: 13,
            best_rate: 12,
            level_db: -9.5,
            clipped: 3,
            echo_loss_db: Some(27.5),
            drift_ppm: -114.3,
            precoding_gain_db: 2.25,
            strays: 2,
            frame_errors: 65_000,
            renegotiations: 4,
            retrains: 1,
        }
    }

    #[test]
    fn the_fcs_is_v42s() {
        // The check value of CRC-16/X-25, which is the same CRC.
        assert_eq!(fcs16(b"123456789"), 0x906e);
        let mut with = b"123456789".to_vec();
        with.extend(fcs16(b"123456789").to_le_bytes());
        assert_eq!(fcs16(&with), !GOOD_FCS);
    }

    #[test]
    fn a_report_comes_back_from_its_message() {
        let r = report();
        let m = r.to_message();
        assert_eq!(m.len(), 22);
        assert_eq!(Message::parse(&m), Message::Report(r));
        // No echo canceller to read.
        let r = LinkReport { echo_loss_db: None, ..report() };
        assert_eq!(Message::parse(&r.to_message()), Message::Report(r));
    }

    #[test]
    fn a_later_version_is_read_as_far_as_this_one_goes() {
        let mut m = report().to_message();
        m[0] = 2;
        m.extend([1, 2, 3]);
        assert_eq!(Message::parse(&m), Message::Report(report()));
        assert_eq!(Message::parse(&[1, 99, 5]), Message::Unknown);
        assert_eq!(Message::parse(&[0, LINK_REPORT]), Message::Unknown);
        assert_eq!(Message::parse(&m[..10]), Message::Unknown);
    }

    #[test]
    fn frames_come_through_idle_ones_and_a_damaged_one_is_dropped() {
        let messages = [report().to_message(), Message::side(&[0x7e, 0xff, 0x7d, 0x00, 0x1f]), Message::side(b"hello")];
        let mut bits = vec![true; 13];
        for m in &messages {
            bits.extend(frame(m));
            bits.extend([true; 9]);
        }
        // Five ones in a row are never followed by a sixth inside a frame.
        let inner = frame(&messages[1]);
        let inner = &inner[8..inner.len() - 8];
        assert!(inner.windows(6).all(|w| !w.iter().all(|&b| b)));
        let mut deframer = Deframer::default();
        let read: Vec<Vec<u8>> = bits.iter().filter_map(|&b| deframer.feed(b)).collect();
        assert_eq!(read, messages.to_vec());
        assert_eq!(deframer.damaged(), 0);
        // One bit turned in the middle of the first: it goes, the rest come.
        let at = 13 + 60;
        bits[at] = !bits[at];
        let mut deframer = Deframer::default();
        let read: Vec<Vec<u8>> = bits.iter().filter_map(|&b| deframer.feed(b)).collect();
        assert_eq!(read, messages[1..].to_vec());
        // Read as a wrong FCS, or as an abort if the turned bit made seven
        // ones: either way, not given.
        assert!(deframer.damaged() <= 1);
    }

    #[test]
    fn frames_back_to_back_share_nothing() {
        let mut bits = frame(&Message::side(b"a"));
        bits.extend(frame(&Message::side(b"b")));
        let mut deframer = Deframer::default();
        let read: Vec<Vec<u8>> = bits.iter().filter_map(|&b| deframer.feed(b)).collect();
        assert_eq!(read, vec![Message::side(b"a"), Message::side(b"b")]);
    }

    #[test]
    fn a_report_is_small_enough_to_send_every_two_seconds() {
        // 200 bit/s: a report and its framing in well under half the time.
        let bits = frame(&report().to_message()).len();
        assert!(bits < 220, "{bits} bits");
    }
}
