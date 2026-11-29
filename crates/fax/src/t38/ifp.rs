//! The IFP packet of T.38 clause 7, in the ASN.1 of Annex A.
//!
//! The encoding is the BASIC-ALIGNED packed encoding rules of X.691 (T.38
//! 7.1). Two forms of the ASN.1 exist. A.2 is the 1998 form, which T.38
//! version 0 uses. A.1 is the 2002 form, which versions 1 and higher use
//! (T.38 clause 5, the table of ASN.1 version numbers). The two forms put
//! the same bits on the wire for a packet, with one difference: in the
//! 2002 form the field type has an extension marker, so each field has one
//! bit more.
//!
//! The X.691 rules that this file uses, with the clause numbers of the
//! 2002 edition of X.691:
//!
//! - 18.2: a SEQUENCE starts with one bit for each OPTIONAL component.
//! - 23.6 and 23.7: a CHOICE of two alternatives with no extension marker is
//!   one bit, not aligned.
//! - 13.3 and 13.2: an ENUMERATED with an extension marker starts with one
//!   bit. A root value is then a constrained whole number of the minimum
//!   number of bits (10.5.7.2), and an extension value is a normally small
//!   non-negative whole number (10.6).
//! - 19.6 and 10.9.3.6: a SEQUENCE OF with no size constraint has a length
//!   determinant, octet-aligned, of one octet below 128 and two octets
//!   below 16384.
//! - 16.8 and 10.9.3.3: an OCTET STRING of SIZE (1..65535) has its length
//!   less one as a constrained whole number in two octets, octet-aligned
//!   (10.5.7.3), then the octets.
//! - 10.1.3: a complete encoding is padded with zero bits to a whole octet.

use std::fmt;

/// Which form of the Annex A ASN.1 a packet is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Syntax {
    /// A.2, for T.38 version 0.
    Y1998,
    /// A.1, for T.38 version 1 and higher.
    Y2002,
}

impl Syntax {
    /// The form that a `T38FaxVersion` (Annex D, Table D.1) uses.
    pub fn of_version(version: u8) -> Self {
        if version == 0 { Self::Y1998 } else { Self::Y2002 }
    }
}

/// The T30_INDICATOR values of Table 3, in the order of the ASN.1.
///
/// The first 16 are the root of the enumeration. The rest are extension
/// additions of the 2002 form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Indicator {
    NoSignal,
    Cng,
    Ced,
    V21Preamble,
    V27_2400,
    V27_4800,
    V29_7200,
    V29_9600,
    V17_7200Short,
    V17_7200Long,
    V17_9600Short,
    V17_9600Long,
    V17_12000Short,
    V17_12000Long,
    V17_14400Short,
    V17_14400Long,
    V8Ansam,
    V8Signal,
    V34ControlChannel1200,
    V34PrimaryChannel,
    V34ControlChannelRetrain,
    V33_12000,
    V33_14400,
    /// An extension value that this table does not know (T.38 7.2.2: an
    /// unknown TYPE is ignored).
    Unknown(u8),
}

const INDICATORS: [Indicator; 23] = [
    Indicator::NoSignal,
    Indicator::Cng,
    Indicator::Ced,
    Indicator::V21Preamble,
    Indicator::V27_2400,
    Indicator::V27_4800,
    Indicator::V29_7200,
    Indicator::V29_9600,
    Indicator::V17_7200Short,
    Indicator::V17_7200Long,
    Indicator::V17_9600Short,
    Indicator::V17_9600Long,
    Indicator::V17_12000Short,
    Indicator::V17_12000Long,
    Indicator::V17_14400Short,
    Indicator::V17_14400Long,
    Indicator::V8Ansam,
    Indicator::V8Signal,
    Indicator::V34ControlChannel1200,
    Indicator::V34PrimaryChannel,
    Indicator::V34ControlChannelRetrain,
    Indicator::V33_12000,
    Indicator::V33_14400,
];

/// The number of root values of t30-indicator.
const INDICATOR_ROOT: usize = 16;

/// The T30_DATA values of Table 4, in the order of the ASN.1.
///
/// The first 9 are the root. The rest are extension additions of the 2002
/// form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    V21,
    V27_2400,
    V27_4800,
    V29_7200,
    V29_9600,
    V17_7200,
    V17_9600,
    V17_12000,
    V17_14400,
    V8,
    V34PrimaryRate,
    V34ControlChannel1200,
    V34PrimaryChannel,
    V33_12000,
    V33_14400,
    /// An extension value that this table does not know.
    Unknown(u8),
}

const DATA_TYPES: [DataType; 15] = [
    DataType::V21,
    DataType::V27_2400,
    DataType::V27_4800,
    DataType::V29_7200,
    DataType::V29_9600,
    DataType::V17_7200,
    DataType::V17_9600,
    DataType::V17_12000,
    DataType::V17_14400,
    DataType::V8,
    DataType::V34PrimaryRate,
    DataType::V34ControlChannel1200,
    DataType::V34PrimaryChannel,
    DataType::V33_12000,
    DataType::V33_14400,
];

/// The number of root values of t30-data.
const DATA_ROOT: usize = 9;

/// The Field-Type values of Table 5, in the order of the ASN.1.
///
/// The first 8 are the root. The 2002 form adds the last four as
/// extensions. The 1998 form has no extension marker here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldType {
    HdlcData,
    HdlcSigEnd,
    HdlcFcsOk,
    HdlcFcsBad,
    HdlcFcsOkSigEnd,
    HdlcFcsBadSigEnd,
    T4NonEcmData,
    T4NonEcmSigEnd,
    CmMessage,
    JmMessage,
    CiMessage,
    V34Rate,
    /// An extension value that this table does not know (T.38 7.4, Note: a
    /// field of an unknown type is skipped).
    Unknown(u8),
}

const FIELD_TYPES: [FieldType; 12] = [
    FieldType::HdlcData,
    FieldType::HdlcSigEnd,
    FieldType::HdlcFcsOk,
    FieldType::HdlcFcsBad,
    FieldType::HdlcFcsOkSigEnd,
    FieldType::HdlcFcsBadSigEnd,
    FieldType::T4NonEcmData,
    FieldType::T4NonEcmSigEnd,
    FieldType::CmMessage,
    FieldType::JmMessage,
    FieldType::CiMessage,
    FieldType::V34Rate,
];

/// The number of root values of field-type.
const FIELD_ROOT: usize = 8;

/// The largest field-data, from SIZE (1..65535).
pub const MAX_FIELD_OCTETS: usize = 65_535;

/// The type-of-msg CHOICE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Indicator(Indicator),
    Data(DataType),
}

/// One element of the Data-Field SEQUENCE OF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub kind: FieldType,
    /// The field-data. Empty means that the OPTIONAL component is absent:
    /// SIZE (1..65535) has no empty value.
    pub data: Vec<u8>,
}

impl Field {
    pub fn new(kind: FieldType, data: &[u8]) -> Self {
        Self { kind, data: data.to_vec() }
    }

    pub fn bare(kind: FieldType) -> Self {
        Self { kind, data: Vec::new() }
    }
}

/// An IFPPacket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ifp {
    pub kind: Kind,
    /// The Data-Field. Empty means that the OPTIONAL component is absent.
    pub fields: Vec<Field>,
}

impl Ifp {
    pub fn indicator(indicator: Indicator) -> Self {
        Self { kind: Kind::Indicator(indicator), fields: Vec::new() }
    }

    pub fn data(data: DataType, fields: Vec<Field>) -> Self {
        Self { kind: Kind::Data(data), fields }
    }

    /// The packet in the octets of Annex A.
    pub fn encode(&self, syntax: Syntax) -> Result<Vec<u8>, String> {
        let mut out = BitWriter::default();
        // IFPPacket: one bit for the OPTIONAL data-field.
        out.put(u32::from(!self.fields.is_empty()), 1);
        match self.kind {
            Kind::Indicator(indicator) => {
                out.put(0, 1);
                let index = match indicator {
                    Indicator::Unknown(n) => usize::from(n),
                    known => INDICATORS.iter().position(|i| *i == known).unwrap_or(0),
                };
                if syntax == Syntax::Y1998 && index >= INDICATOR_ROOT {
                    return Err(format!("{indicator:?} is not in the 1998 form of T.38"));
                }
                enumerated(&mut out, index, INDICATOR_ROOT, 4)?;
            }
            Kind::Data(data) => {
                out.put(1, 1);
                let index = match data {
                    DataType::Unknown(n) => usize::from(n),
                    known => DATA_TYPES.iter().position(|d| *d == known).unwrap_or(0),
                };
                if syntax == Syntax::Y1998 && index >= DATA_ROOT {
                    return Err(format!("{data:?} is not in the 1998 form of T.38"));
                }
                enumerated(&mut out, index, DATA_ROOT, 4)?;
            }
        }
        if !self.fields.is_empty() {
            out.length(self.fields.len())?;
            for field in &self.fields {
                out.put(u32::from(!field.data.is_empty()), 1);
                let index = match field.kind {
                    FieldType::Unknown(n) => usize::from(n),
                    known => FIELD_TYPES.iter().position(|f| *f == known).unwrap_or(0),
                };
                match syntax {
                    Syntax::Y2002 => enumerated(&mut out, index, FIELD_ROOT, 3)?,
                    Syntax::Y1998 => {
                        if index >= FIELD_ROOT {
                            return Err(format!("{:?} is not in the 1998 form of T.38", field.kind));
                        }
                        out.put(index as u32, 3);
                    }
                }
                if !field.data.is_empty() {
                    if field.data.len() > MAX_FIELD_OCTETS {
                        return Err(format!("a field of {} octets is more than T.38 allows", field.data.len()));
                    }
                    out.align();
                    out.put((field.data.len() - 1) as u32, 16);
                    out.octets(&field.data);
                }
            }
        }
        Ok(out.finish())
    }

    /// Read a packet. Octets after the end of the encoding are ignored: a
    /// packet that Annex C parity recovered can have zero octets after it.
    pub fn decode(octets: &[u8], syntax: Syntax) -> Result<Self, String> {
        let mut bits = BitReader::new(octets);
        let has_fields = bits.get(1)? == 1;
        let kind = if bits.get(1)? == 0 {
            let index = read_enumerated(&mut bits, INDICATOR_ROOT, 4)?;
            Kind::Indicator(INDICATORS.get(index).copied().unwrap_or(Indicator::Unknown(index as u8)))
        } else {
            let index = read_enumerated(&mut bits, DATA_ROOT, 4)?;
            Kind::Data(DATA_TYPES.get(index).copied().unwrap_or(DataType::Unknown(index as u8)))
        };
        let mut fields = Vec::new();
        if has_fields {
            let count = bits.length()?;
            for _ in 0..count {
                let has_data = bits.get(1)? == 1;
                let index = match syntax {
                    Syntax::Y2002 => read_enumerated(&mut bits, FIELD_ROOT, 3)?,
                    Syntax::Y1998 => bits.get(3)? as usize,
                };
                let kind = FIELD_TYPES.get(index).copied().unwrap_or(FieldType::Unknown(index as u8));
                let data = if has_data {
                    bits.align();
                    let len = bits.get(16)? as usize + 1;
                    bits.octets(len)?.to_vec()
                } else {
                    Vec::new()
                };
                fields.push(Field { kind, data });
            }
        }
        Ok(Self { kind, fields })
    }
}

impl fmt::Display for Ifp {
    /// One line for a transcript.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Kind::Indicator(i) => write!(f, "indicator {i:?}")?,
            Kind::Data(d) => write!(f, "data {d:?}")?,
        }
        for field in &self.fields {
            write!(f, " {:?}", field.kind)?;
            if !field.data.is_empty() {
                write!(f, "({})", field.data.len())?;
            }
        }
        Ok(())
    }
}

/// An ENUMERATED with an extension marker (X.691 13.3): the extension bit,
/// then a root index in `bits` bits, or a normally small number.
fn enumerated(out: &mut BitWriter, index: usize, root: usize, bits: u32) -> Result<(), String> {
    if index < root {
        out.put(0, 1);
        out.put(index as u32, bits);
        return Ok(());
    }
    out.put(1, 1);
    let n = index - root;
    // X.691 10.6.1: a value up to 63 is a zero bit and six bits.
    if n > 63 {
        return Err(format!("the extension value {n} is too large for this encoder"));
    }
    out.put(0, 1);
    out.put(n as u32, 6);
    Ok(())
}

fn read_enumerated(bits: &mut BitReader<'_>, root: usize, width: u32) -> Result<usize, String> {
    if bits.get(1)? == 0 {
        let index = bits.get(width)? as usize;
        if index >= root {
            return Err(format!("the root value {index} is out of range"));
        }
        return Ok(index);
    }
    // X.691 10.6.2: a one bit is a semi-constrained number, which no T.38
    // extension needs. It is refused.
    if bits.get(1)? != 0 {
        return Err("an extension value above 63".to_owned());
    }
    Ok(root + bits.get(6)? as usize)
}

/// Bits written most significant first, as X.691 puts them.
#[derive(Debug, Default)]
pub(crate) struct BitWriter {
    out: Vec<u8>,
    used: u32,
}

impl BitWriter {
    pub(crate) fn put(&mut self, value: u32, width: u32) {
        for i in (0..width).rev() {
            if self.used == 0 {
                self.out.push(0);
            }
            if value >> i & 1 == 1 {
                let last = self.out.len() - 1;
                self.out[last] |= 0x80 >> self.used;
            }
            self.used = (self.used + 1) % 8;
        }
    }

    pub(crate) fn align(&mut self) {
        self.used = 0;
    }

    pub(crate) fn octets(&mut self, octets: &[u8]) {
        debug_assert_eq!(self.used, 0, "octets go on an octet boundary");
        self.out.extend_from_slice(octets);
    }

    /// An unconstrained length determinant (X.691 10.9.3.6 and 10.9.3.7).
    pub(crate) fn length(&mut self, n: usize) -> Result<(), String> {
        self.align();
        if n < 128 {
            self.put(n as u32, 8);
        } else if n < 16_384 {
            self.put(0x8000 | n as u32, 16);
        } else {
            return Err(format!("a length of {n} needs fragments, which T.38 never needs"));
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.out
    }
}

/// Bits read most significant first.
#[derive(Debug)]
pub(crate) struct BitReader<'a> {
    octets: &'a [u8],
    at: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(octets: &'a [u8]) -> Self {
        Self { octets, at: 0 }
    }

    pub(crate) fn get(&mut self, width: u32) -> Result<u32, String> {
        let mut value = 0u32;
        for _ in 0..width {
            let octet = *self.octets.get(self.at / 8).ok_or("the packet is cut short")?;
            value = value << 1 | u32::from(octet >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Ok(value)
    }

    pub(crate) fn align(&mut self) {
        self.at = self.at.div_ceil(8) * 8;
    }

    pub(crate) fn octets(&mut self, n: usize) -> Result<&'a [u8], String> {
        self.align();
        let start = self.at / 8;
        let got = self.octets.get(start..start + n).ok_or("the packet is cut short")?;
        self.at += n * 8;
        Ok(got)
    }

    pub(crate) fn length(&mut self) -> Result<usize, String> {
        self.align();
        let first = self.get(8)? as usize;
        if first & 0x80 == 0 {
            return Ok(first);
        }
        if first & 0x40 == 0 {
            return Ok((first & 0x3F) << 8 | self.get(8)? as usize);
        }
        Err("a fragmented length, which T.38 never needs".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The vectors below are worked out by hand from Annex A and X.691, bit by
    // bit, and are written out in the comments.

    #[test]
    fn an_indicator_is_one_octet() {
        // 0 (no data-field), 0 (t30-indicator), 0 (root), 0010 (ced), 0 pad.
        let ced = Ifp::indicator(Indicator::Ced);
        assert_eq!(ced.encode(Syntax::Y2002).unwrap(), [0x04]);
        assert_eq!(ced.encode(Syntax::Y1998).unwrap(), [0x04]);
        // 0 0 0 0011 0: the V.21 preamble.
        assert_eq!(Ifp::indicator(Indicator::V21Preamble).encode(Syntax::Y1998).unwrap(), [0x06]);
        // 0 0 0 1111 0: V.17 at 14 400 with the long training, the last root value.
        assert_eq!(Ifp::indicator(Indicator::V17_14400Long).encode(Syntax::Y2002).unwrap(), [0x1E]);
        for i in INDICATORS.iter().take(INDICATOR_ROOT) {
            let packet = Ifp::indicator(*i);
            assert_eq!(Ifp::decode(&packet.encode(Syntax::Y1998).unwrap(), Syntax::Y1998).unwrap(), packet);
        }
    }

    #[test]
    fn an_extension_indicator_is_only_in_the_2002_form() {
        // 0 0 1 (extension) 0 (small number) 000000 (v8-ansam), then 6 pad.
        let ansam = Ifp::indicator(Indicator::V8Ansam);
        assert_eq!(ansam.encode(Syntax::Y2002).unwrap(), [0x20, 0x00]);
        assert!(ansam.encode(Syntax::Y1998).is_err());
        // v33-14400 is the seventh addition: 0 0 1 0 000110.
        let v33 = Ifp::indicator(Indicator::V33_14400);
        let octets = v33.encode(Syntax::Y2002).unwrap();
        assert_eq!(octets, [0x21, 0x80]);
        assert_eq!(Ifp::decode(&octets, Syntax::Y2002).unwrap(), v33);
    }

    #[test]
    fn a_v21_frame_in_one_packet() {
        // The DIS of a real machine (frames.rs), bit-reversed as 7.1.2 has it.
        let dis = [0xFF, 0xC8, 0x01, 0x00, 0x76, 0x1F, 0x00];
        let packet = Ifp::data(
            DataType::V21,
            vec![Field::new(FieldType::HdlcData, &dis), Field::bare(FieldType::HdlcFcsOkSigEnd)],
        );
        // 1 (data-field) 1 (t30-data) 0 (root) 0000 (v21) 0 pad: 0xC0.
        // Length determinant: 2 fields.
        // Field 1: 1 (data) 0 (root) 000 (hdlc-data), pad: 0x80, then 6 as
        // the length less one in two octets, then the seven octets.
        // Field 2: 0 (no data) 0 (root) 100 (hdlc-fcs-OK-sig-end), pad: 0x20.
        let mut want = vec![0xC0, 0x02, 0x80, 0x00, 0x06];
        want.extend_from_slice(&dis);
        want.push(0x20);
        assert_eq!(packet.encode(Syntax::Y2002).unwrap(), want);
        assert_eq!(Ifp::decode(&want, Syntax::Y2002).unwrap(), packet);

        // The 1998 form has no extension bit in a field type: field 2 is
        // 0 100 and pad, 0x40.
        let old = packet.encode(Syntax::Y1998).unwrap();
        assert_eq!(old[..old.len() - 1], want[..want.len() - 1]);
        assert_eq!(old.last(), Some(&0x40));
        assert_eq!(Ifp::decode(&old, Syntax::Y1998).unwrap(), packet);
    }

    #[test]
    fn the_two_frame_example_of_clause_7_4() {
        // HDLC-Data, FCS-OK, HDLC-Data, FCS-OK-Sig-End in one DATA element.
        // A field with no data is not followed by a pad: the next field starts
        // in the same octet (X.691 has no alignment between the components of
        // a SEQUENCE OF).
        let packet = Ifp::data(
            DataType::V21,
            vec![
                Field::new(FieldType::HdlcData, &[0xFF, 0xC0, 0x01]),
                Field::bare(FieldType::HdlcFcsOk),
                Field::new(FieldType::HdlcData, &[0xFF, 0xC8, 0x01]),
                Field::bare(FieldType::HdlcFcsOkSigEnd),
            ],
        );
        let octets = packet.encode(Syntax::Y2002).unwrap();
        // ... 0xFF 0xC0 0x01, then FCS-OK is 0 0 010 and the second
        // hdlc-data's header 1 0 000 begins in the same octet: 00010 100,
        // 00 then pad: 0x14 0x00. Then the length and the octets, then
        // 0 0 100 and pad: 0x20.
        assert_eq!(
            octets,
            [0xC0, 0x04, 0x80, 0x00, 0x02, 0xFF, 0xC0, 0x01, 0x14, 0x00, 0x00, 0x02, 0xFF, 0xC8, 0x01, 0x20]
        );
        assert_eq!(Ifp::decode(&octets, Syntax::Y2002).unwrap(), packet);
    }

    #[test]
    fn a_frame_in_three_packets_as_clause_7_4_splits_it() {
        // The second example of 7.4: two frames over three packets.
        let packets = [
            Ifp::data(DataType::V21, vec![Field::new(FieldType::HdlcData, &[0xFF, 0x03, 1, 2, 3, 4, 5, 6])]),
            Ifp::data(
                DataType::V21,
                vec![Field::new(FieldType::HdlcData, &[7, 8, 9]), Field::bare(FieldType::HdlcFcsOk)],
            ),
            Ifp::data(
                DataType::V21,
                vec![Field::new(FieldType::HdlcData, &[0xFF, 0x13, 1]), Field::bare(FieldType::HdlcFcsOkSigEnd)],
            ),
        ];
        for syntax in [Syntax::Y1998, Syntax::Y2002] {
            for p in &packets {
                assert_eq!(&Ifp::decode(&p.encode(syntax).unwrap(), syntax).unwrap(), p);
            }
        }
    }

    #[test]
    fn page_data_without_ecm() {
        // 1 1 0 1000 (v17-14400) 0: 0xD0. One field: 1 0 110
        // (t4-non-ecm-data), pad: 0xB0.
        let packet = Ifp::data(DataType::V17_14400, vec![Field::new(FieldType::T4NonEcmData, &[0; 3])]);
        let octets = packet.encode(Syntax::Y2002).unwrap();
        assert_eq!(octets, [0xD0, 0x01, 0xB0, 0x00, 0x02, 0, 0, 0]);
        // 1998: 1 110, pad: 0xE0.
        assert_eq!(packet.encode(Syntax::Y1998).unwrap(), [0xD0, 0x01, 0xE0, 0x00, 0x02, 0, 0, 0]);
    }

    #[test]
    fn an_unknown_field_type_is_read_and_can_be_skipped() {
        // 2002: an extension field type that this table does not have.
        // 0xC0, one field, 0 1 0 001111 (the 16th addition), pad.
        let octets = [0xC0, 0x01, 0x47, 0x80];
        let packet = Ifp::decode(&octets, Syntax::Y2002).unwrap();
        assert_eq!(packet.fields, [Field::bare(FieldType::Unknown(8 + 15))]);
    }

    #[test]
    fn octets_after_the_end_are_ignored() {
        assert_eq!(Ifp::decode(&[0x04, 0, 0], Syntax::Y2002).unwrap(), Ifp::indicator(Indicator::Ced));
    }

    #[test]
    fn a_short_packet_is_refused() {
        assert!(Ifp::decode(&[0xC0, 0x01, 0x80, 0x00, 0x05, 1, 2], Syntax::Y2002).is_err());
        assert!(Ifp::decode(&[], Syntax::Y2002).is_err());
    }

    #[test]
    fn a_large_field_has_its_length_in_two_octets() {
        let data = vec![0x55; 300];
        let packet = Ifp::data(DataType::V17_9600, vec![Field::new(FieldType::HdlcData, &data)]);
        let octets = packet.encode(Syntax::Y2002).unwrap();
        assert_eq!(&octets[..5], [0xCC, 0x01, 0x80, 0x01, 0x2B]);
        assert_eq!(Ifp::decode(&octets, Syntax::Y2002).unwrap(), packet);
    }
}
