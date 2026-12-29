//! MNP error control, as USRobotics' HST carries it.
//!
//! MNP classes 2 to 4 are a link protocol of numbered data frames, windowed
//! acknowledgements and an attention mechanism, framed here (as on HST) by
//! HDLC: flags, zero insertion and a 16-bit FCS, which [`crate::hdlc`]
//! already does. What this module does is everything inside a frame.
//!
//! Where the layout comes from:
//!
//! - **Standard headers**, used for link setup: a length indicator (LI) octet,
//!   the type, and parameters as type, length, value. The link request is
//!   the template in the Courier's firmware (0x856E7), byte for byte, with
//!   USR's parameter 0xC0 appended; the disconnect is the firmware's
//!   `04 02 01 01 reason`. The acknowledgement and attention frames follow
//!   MNP's published parameter form.
//! - **Optimized headers**, once both ends have agreed parameter 8: no LI,
//!   the type in the first octet, then fixed fields. The Courier's receive
//!   path (8FBB:1892) and its frame builders (0x862B8, 0x861E1, 0x85F8C,
//!   0x91DC2) give these: `04 seq` + data, `05 seq credit`, `06 seq code`,
//!   `07 seq`, `02 reason`.
//! - **USR parameter 0xC0**, two octets in the link request: HST flags
//!   (bit 0 HST, bit 3 the 300 bit/s back channel) and a mask of the forward
//!   rates acceptable, bit n for rate code n (bits a symbol, 2 to 7). The
//!   firmware builds it at 0x85A82 and reads it at 0x85422; the responder
//!   keeps only the rates both ends allow.
//!
//! **USR's other frames**, once HST is agreed, from a later Courier's
//! firmware (supervisor 7.1.4, 02/25/97; its receive dispatch at
//! 8000:6143 and 8000:6163, its builder at 8000:633A):
//!
//! - `08 seq nr credit` + data: data with a piggybacked acknowledgement.
//! - `03 nr credit`: an acknowledgement that asks for everything after `nr`
//!   again (handler 8000:6277).
//! - A short data frame of one to three octets: one header octet,
//!   `(seq mod 16) << 4 | (8 + length)`, then the data. The receiver puts the
//!   high bits of `seq` back from its own count (8000:66E4). The firmware
//!   sends these only from one end, which this module takes to be the end on
//!   the back channel ([`Link::set_short_frames`]); that is an inference.
//!
//! Not done: the repeat frames `seq << 4 | C` and `| D`, which the firmware's
//! check sequence covers together with an 0xFF that is not sent, and which
//! repeat the last short frame's data.
//!
//! The same link also runs as V.42's alternative procedure, Annex A of the
//! 10/96 edition, on the other modulations ([`Flavour::AnnexA`]). The frames
//! are the same frames, with these differences, all from Annex A:
//!
//! - Every header keeps its length indication (A.6.2.1). The optimized data
//!   phase only puts N(S), N(R) and N(k) in fixed places (A.6.4.2.5,
//!   A.6.6.1.4): `02 04 seq` and `03 05 nr credit` ([`Header::Fixed`]).
//! - The non-optimized LT is `04 04 01 01 seq` (Table A.6a).
//! - The framing mode in the LR (A.6.4.1.5) is 2 for start-stop octets and 3
//!   for bit-oriented frames; the framing itself is [`crate::alt`]'s.
//! - Parameter 8 is a bit map (A.6.4.1.8): bit 1 for 256-octet information
//!   fields, bit 2 for the fixed-field LT and LA.
//! - A duplicate LA starts a retransmission (A.7.3.5 a).
//!
//! MNP class 5 compression ([`crate::mnp5`]) is agreed with LR parameter
//! [`LR_COMPRESSION`]; see there for where that comes from.
//!
//! Sans I/O: frames in through [`Link::receive`], frames out through
//! [`Link::poll_transmit`], time through [`Link::tick`].

use std::collections::VecDeque;

/// Frame types, MNP's numbering.
pub mod kind {
    pub const LR: u8 = 1;
    pub const LD: u8 = 2;
    pub const LT: u8 = 4;
    pub const LA: u8 = 5;
    pub const LN: u8 = 6;
    pub const LNA: u8 = 7;
}

/// USR's HST parameter (0xC0) in a link request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HstParam {
    pub flags: u8,
    /// Bit n set: forward rate code n (n bits a symbol, 2400n bit/s) allowed.
    pub rates: u8,
}

impl HstParam {
    pub const HST: u8 = 0x01;
    pub const BACK_300: u8 = 0x08;

    /// The fastest rate code both masks allow, if any.
    pub fn best_rate(self) -> Option<u8> {
        (2..=7).rev().find(|&n| self.rates & (1 << n) != 0)
    }
}

/// A link request's parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lr {
    /// Service class: 2 or 3 in practice; 3 is the synchronous class HST runs.
    pub class: u8,
    /// Frames that may be outstanding.
    pub window: u8,
    /// Largest data field of a data frame, in octets.
    pub max_data: u16,
    /// Parameter 8, data phase optimization: nonzero to use optimized headers.
    pub optimize: u8,
    /// Parameter [`LR_COMPRESSION`]: bit 0 offers MNP class 5. Zero sends no
    /// parameter.
    pub compression: u8,
    pub hst: Option<HstParam>,
}

/// The LR parameter that offers data compression, and its MNP class 5 bit.
///
/// Not in V.42 Annex A, which A.7.1.5.6 lets an end ignore: "the responder
/// shall ignore all unknown parameters", and its answer then leaves the
/// parameter out, so a far end without class 5 turns it off. A Courier's
/// firmware (supervisor 7.1.4, 02/25/97) builds `09 01 v` at 8000:5C06 with
/// bit 0 for class 5, and the responder keeps the bits both ends set.
pub const LR_COMPRESSION: u8 = 9;
pub const COMPRESSION_MNP5: u8 = 0x01;

/// Parameter 8's bits (V.42 A.6.4.1.8).
pub mod optimize {
    /// Bit 1: information fields of up to 256 octets.
    pub const N401_256: u8 = 0x01;
    /// Bit 2: fixed-field LT and LA frames.
    pub const FIXED: u8 = 0x02;
}

/// Which rules a link follows: HST's, as the Courier's firmware has them, or
/// V.42 Annex A's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Flavour {
    #[default]
    Hst,
    AnnexA,
}

/// One MNP frame, without its HDLC flags and FCS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Lr(Lr),
    Ld { reason: u8 },
    Lt { seq: u8, data: Vec<u8> },
    La { seq: u8, credit: u8 },
    Ln { seq: u8, code: u8 },
    Lna { seq: u8 },
    /// USR: data with an acknowledgement of the other direction.
    LtAck { seq: u8, nr: u8, credit: u8, data: Vec<u8> },
    /// USR: one to three octets with the low four bits of their sequence
    /// number.
    Short { low: u8, data: Vec<u8> },
    /// USR: an acknowledgement that asks for what follows it again.
    LaAgain { seq: u8, credit: u8 },
}

/// USR's frame types (8000:6143).
pub mod usr {
    pub const LA_AGAIN: u8 = 3;
    pub const LT_ACK: u8 = 8;
    /// The low nibble of a short data frame is 8 plus its length.
    pub const SHORT: u8 = 8;
    pub const SHORT_MAX: usize = 3;
    /// The most data a frame carries on the back channel, where 64 octets
    /// would hold up the acknowledgements behind them for 1.3 s (issue 189).
    /// This implementation's own; a Courier's longest there is 57.
    pub const BACK_MAX: usize = 24;
}

/// Which header layout frames use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Header {
    #[default]
    Standard,
    /// HST's optimized headers: no length indication.
    Optimized,
    /// V.42 Annex A's optimized data phase: the length indication stays, and
    /// N(S), N(R) and N(k) sit in fixed places (Tables A.3b and A.6b).
    Fixed,
}

/// The firmware's constant parameter 1, as the template has it.
const LR_PARAM1: [u8; 6] = [0x01, 0x00, 0x00, 0x00, 0x00, 0xFF];

impl Frame {
    /// Encode for a link of `flavour`. The two differ only in the
    /// non-optimized LT: HST's is the short form, Annex A's is Table A.6a.
    pub fn encode_for(&self, flavour: Flavour, header: Header) -> Vec<u8> {
        match (flavour, self, header) {
            (Flavour::AnnexA, Frame::Lt { seq, data }, Header::Standard) => {
                let mut b = vec![4, kind::LT, 0x01, 1, *seq];
                b.extend(data);
                b
            }
            _ => self.encode(header),
        }
    }

    pub fn encode(&self, header: Header) -> Vec<u8> {
        use kind::*;
        match (self, header) {
            (Frame::LtAck { seq, nr, credit, data }, _) => {
                let mut b = vec![usr::LT_ACK, *seq, *nr, *credit];
                b.extend(data);
                b
            }
            (Frame::Short { low, data }, _) => {
                let mut b = vec![(low & 0x0F) << 4 | (usr::SHORT + data.len() as u8)];
                b.extend(data);
                b
            }
            (Frame::LaAgain { seq, credit }, _) => vec![usr::LA_AGAIN, *seq, *credit],
            (Frame::Lt { seq, data }, Header::Fixed) => {
                let mut b = vec![2, LT, *seq];
                b.extend(data);
                b
            }
            (Frame::La { seq, credit }, Header::Fixed) => vec![3, LA, *seq, *credit],
            // Annex A fixes only the LT and LA layouts; the rest stay as
            // they were.
            (f, Header::Fixed) => f.encode(Header::Standard),
            (Frame::Lr(lr), _) => {
                let mut b = vec![0, LR, 0x02, 0x01, 6];
                b.extend(LR_PARAM1);
                b.extend([0x02, 1, lr.class, 0x03, 1, lr.window, 0x04, 2]);
                b.extend(lr.max_data.to_le_bytes());
                if lr.optimize != 0 {
                    b.extend([0x08, 1, lr.optimize]);
                }
                if lr.compression != 0 {
                    b.extend([LR_COMPRESSION, 1, lr.compression]);
                }
                if let Some(h) = lr.hst {
                    b.extend([0xC0, 2, h.flags, h.rates]);
                }
                b[0] = (b.len() - 1) as u8;
                b
            }
            (Frame::Ld { reason }, Header::Standard) => vec![4, LD, 0x01, 1, *reason],
            (Frame::Ld { reason }, Header::Optimized) => vec![LD, *reason],
            (Frame::Lt { seq, data }, Header::Standard) => {
                let mut b = vec![2, LT, *seq];
                b.extend(data);
                b
            }
            (Frame::Lt { seq, data }, Header::Optimized) => {
                let mut b = vec![LT, *seq];
                b.extend(data);
                b
            }
            (Frame::La { seq, credit }, Header::Standard) => vec![7, LA, 0x01, 1, *seq, 0x02, 1, *credit],
            (Frame::La { seq, credit }, Header::Optimized) => vec![LA, *seq, *credit],
            (Frame::Ln { seq, code }, Header::Standard) => vec![7, LN, 0x01, 1, *seq, 0x02, 1, *code],
            (Frame::Ln { seq, code }, Header::Optimized) => vec![LN, *seq, *code],
            (Frame::Lna { seq }, Header::Standard) => vec![4, LNA, 0x01, 1, *seq],
            (Frame::Lna { seq }, Header::Optimized) => vec![LNA, *seq],
        }
    }

    pub fn decode(b: &[u8], header: Header) -> Option<Frame> {
        match header {
            Header::Standard | Header::Fixed => Self::decode_standard(b),
            Header::Optimized => Self::decode_optimized(b),
        }
    }

    fn decode_standard(b: &[u8]) -> Option<Frame> {
        use kind::*;
        let li = usize::from(*b.first()?);
        if li < 1 || b.len() < li + 1 {
            return None;
        }
        let head = &b[1..=li];
        let ty = head[0];
        if ty == LT {
            // Table A.6a's parameter form, or the fixed form of Table A.6b
            // (which is also HST's standard LT).
            let seq = match head {
                [_, 0x01, 1, seq, ..] => *seq,
                [_, seq, ..] => *seq,
                _ => return None,
            };
            return Some(Frame::Lt { seq, data: b[li + 1..].to_vec() });
        }
        if ty == LA && li == 3 {
            return Some(Frame::La { seq: head[1], credit: head[2] });
        }
        // Everything else is the type then parameters; the link request has
        // a constant octet between.
        let params = if ty == LR { head.get(2..)? } else { &head[1..] };
        let mut p = Params::default();
        let mut i = 0;
        while i + 2 <= params.len() {
            let (t, n) = (params[i], usize::from(params[i + 1]));
            let v = params.get(i + 2..i + 2 + n)?;
            p.set(t, v);
            i += 2 + n;
        }
        match ty {
            LR => Some(Frame::Lr(Lr {
                class: p.get8(2)?,
                window: p.get8(3)?,
                max_data: p.get16(4).unwrap_or(64),
                optimize: p.get8(8).unwrap_or(0),
                compression: p.get8(usize::from(LR_COMPRESSION)).unwrap_or(0),
                hst: p.c0.map(|(flags, rates)| HstParam { flags, rates }),
            })),
            LD => Some(Frame::Ld { reason: p.get8(1).unwrap_or(0) }),
            LA => Some(Frame::La { seq: p.get8(1)?, credit: p.get8(2)? }),
            LN => Some(Frame::Ln { seq: p.get8(1)?, code: p.get8(2)? }),
            LNA => Some(Frame::Lna { seq: p.get8(1)? }),
            _ => None,
        }
    }

    fn decode_optimized(b: &[u8]) -> Option<Frame> {
        use kind::*;
        let ty = *b.first()?;
        match ty {
            usr::LT_ACK => Some(Frame::LtAck { seq: *b.get(1)?, nr: *b.get(2)?, credit: *b.get(3)?, data: b.get(4..)?.to_vec() }),
            usr::LA_AGAIN => Some(Frame::LaAgain { seq: *b.get(1)?, credit: *b.get(2)? }),
            LT => Some(Frame::Lt { seq: *b.get(1)?, data: b[2..].to_vec() }),
            LA => Some(Frame::La { seq: *b.get(1)?, credit: *b.get(2)? }),
            LN => Some(Frame::Ln { seq: *b.get(1)?, code: *b.get(2)? }),
            LNA => Some(Frame::Lna { seq: *b.get(1)? }),
            LD => Some(Frame::Ld { reason: b.get(1).copied().unwrap_or(0) }),
            // A link request always goes in the standard layout: its length
            // indication, type 1, and constant parameter 1, which is 2
            // (V.42 A.6.4.1.3). Its length indication can look like a short
            // frame's header, so it is tried first.
            _ if b.len() == usize::from(ty) + 1 && b.get(1) == Some(&LR) && b.get(2) == Some(&2) => Self::decode_standard(b),
            _ => {
                // A short data frame says its own length (8000:18D4).
                let n = usize::from(ty & 0x0F);
                let short = usize::from(usr::SHORT) + 1..=usize::from(usr::SHORT) + usr::SHORT_MAX;
                (short.contains(&n) && b.len() == 1 + n - 8).then(|| Frame::Short { low: ty >> 4, data: b[1..].to_vec() })
            }
        }
    }
}

#[derive(Default)]
struct Params {
    small: [Option<u8>; 16],
    wide: [Option<u16>; 16],
    c0: Option<(u8, u8)>,
}

impl Params {
    fn set(&mut self, t: u8, v: &[u8]) {
        match (t, v.len()) {
            (0xC0, 2) => self.c0 = Some((v[0], v[1])),
            (t @ 0..=15, 1) => self.small[usize::from(t)] = Some(v[0]),
            (t @ 0..=15, 2) => self.wide[usize::from(t)] = Some(u16::from_le_bytes([v[0], v[1]])),
            _ => {}
        }
    }
    fn get8(&self, t: usize) -> Option<u8> {
        self.small[t]
    }
    fn get16(&self, t: usize) -> Option<u16> {
        self.wide[t]
    }
}

/// Which end of the link this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Sends the first link request.
    Originator,
    /// Answers one.
    Responder,
}

/// What both ends agreed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Agreed {
    pub window: u8,
    pub max_data: u16,
    pub header: Header,
    pub hst: Option<HstParam>,
    /// The service class, or for Annex A the framing mode (A.7.1.5.3): the
    /// lower of the two.
    pub class: u8,
    /// Parameter 8 as agreed, both ends' bits together.
    pub optimize: u8,
    /// Whether MNP class 5 compression runs.
    pub mnp5: bool,
}

impl Agreed {
    fn between(flavour: Flavour, ours: &Lr, theirs: &Lr) -> Self {
        let hst = match (ours.hst, theirs.hst) {
            (Some(a), Some(b)) if a.flags & b.flags & HstParam::HST != 0 => {
                Some(HstParam { flags: a.flags & b.flags | (a.flags | b.flags) & HstParam::BACK_300, rates: a.rates & b.rates & 0xFC })
            }
            _ => None,
        };
        let optimize = ours.optimize & theirs.optimize;
        let (header, max_data) = match flavour {
            Flavour::Hst => (
                if ours.optimize != 0 && theirs.optimize != 0 { Header::Optimized } else { Header::Standard },
                ours.max_data.min(theirs.max_data),
            ),
            // A.6.4.1.8: the responder's bits decide, and it keeps only
            // those both ends set.
            Flavour::AnnexA => (
                if optimize & optimize::FIXED != 0 { Header::Fixed } else { Header::Standard },
                if optimize & optimize::N401_256 != 0 { 256 } else { ours.max_data.min(theirs.max_data) },
            ),
        };
        Agreed {
            // A.7.1.5.4 and A.7.1.5.5: the lower of the two.
            window: ours.window.min(theirs.window).max(1),
            max_data: max_data.max(1),
            header,
            hst,
            class: ours.class.min(theirs.class),
            optimize,
            mnp5: ours.compression & theirs.compression & COMPRESSION_MNP5 != 0,
        }
    }

    fn as_lr(&self, flavour: Flavour, class: u8) -> Lr {
        Lr {
            class: match flavour {
                Flavour::Hst => class,
                Flavour::AnnexA => self.class,
            },
            window: self.window,
            max_data: self.max_data,
            optimize: match flavour {
                Flavour::Hst => u8::from(self.header == Header::Optimized) * 3,
                Flavour::AnnexA => self.optimize,
            },
            compression: if self.mnp5 { COMPRESSION_MNP5 } else { 0 },
            hst: self.hst,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    /// Link request out (originator) or awaited (responder).
    Connecting,
    /// Responder: agreed and answered, waiting for the confirming acknowledgement.
    Confirming,
    Connected,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Connected(Agreed),
    /// The far end sent an attention with this code.
    Attention(u8),
    /// The far end acknowledged our attention with this code.
    AttentionAcked(u8),
    Disconnected { reason: u8 },
}

/// Disconnect reasons this end gives.
pub mod reason {
    pub const USER: u8 = 0xFF;
    pub const RETRIES: u8 = 0x04;
    pub const NO_LR: u8 = 0x01;
}

/// Timing and retry settings.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// No progress on outstanding frames for this long and they go again.
    pub retransmit_ms: u32,
    /// Retransmissions without progress before giving up.
    pub retries: u32,
    /// The link request's own timer and retries, where they differ from the
    /// data phase's. V.42 A.7.5.1 puts T401 "in the protocol establishment
    /// phase" at 0.5 to 9 s, apart from the data phase's formula.
    pub connect_ms: Option<u32>,
    pub connect_retries: Option<u32>,
}

impl Default for Timing {
    fn default() -> Self {
        Self { retransmit_ms: 2000, retries: 12, connect_ms: None, connect_retries: None }
    }
}

/// T401 for LT and LN frames (V.42 A.7.5.1):
///
/// 2 {(k/2) Lb (Lf + Llt + N401) + Lb (Lf + Lla)} / bit/s + Trt
///
/// with Lb 10 bits an octet in framing mode 2 and 8 in mode 3, Lf 7 or 4
/// octets of framing, Llt 5 or 3 octets of LT header and Lla 8 or 4 of LA
/// header, non-optimized or optimized.
pub fn t401_ms(bit_s: u32, k: u8, n401: u16, framing: u8, fixed: bool, round_trip_ms: u32) -> u32 {
    let (lb, lf) = if framing >= 3 { (8.0, 4.0) } else { (10.0, 7.0) };
    let (llt, lla) = if fixed { (3.0, 4.0) } else { (5.0, 8.0) };
    let bits = 2.0 * (f64::from(k) / 2.0 * lb * (lf + llt + f64::from(n401)) + lb * (lf + lla));
    (bits / f64::from(bit_s.max(75)) * 1000.0).ceil() as u32 + round_trip_ms
}

/// One end of an MNP link.
#[derive(Debug)]
pub struct Link {
    flavour: Flavour,
    role: Role,
    ours: Lr,
    agreed: Option<Agreed>,
    state: State,
    timing: Timing,
    /// Header layout frames go out in, and are read in.
    tx_header: Header,
    rx_header: Header,
    control: VecDeque<Frame>,
    events: VecDeque<Event>,
    // Sending.
    outgoing: VecDeque<u8>,
    next_seq: u8,
    /// Sent and not yet acknowledged, oldest first, with whether each is
    /// waiting to go (again).
    unacked: VecDeque<(u8, Vec<u8>, bool)>,
    credit: u8,
    timer_ms: u32,
    tries: u32,
    // Receiving.
    expected: u8,
    incoming: Vec<u8>,
    ack_due: bool,
    // Attention.
    ln_seq: u8,
    ln_out: Option<(u8, u8)>,
    ln_timer_ms: u32,
    ln_seen: Option<u8>,
    retransmitted: u64,
    /// MNP class 5, once agreed.
    mnp5: Option<Box<(crate::mnp5::Encoder, crate::mnp5::Decoder)>>,
    /// The N(R) of the last LA, and the N(R) a duplicate of it last started
    /// a retransmission at (A.7.3.5 a): once for each, so that a row of
    /// duplicates goes back once and not once each.
    last_la: Option<u8>,
    fast_retransmit: Option<u8>,
    /// The last frame in was an LR: an originator whose confirmation was lost
    /// answers it, and a framing layer sends that answer as it sent the first.
    heard_lr: bool,
    /// USR: this end sends on the back channel, and so sends data of three
    /// octets or fewer as short frames.
    short_frames: bool,
    /// Whether a request for the forward channel is kept waiting, and the one
    /// that waits.
    keep_turn: bool,
    turn_asked: Option<(u8, u8)>,
    /// USR: data came out of order, so ask for it again with an `03`; and
    /// how long until another may go (the firmware's timer [3DE]).
    again_due: bool,
    again_ms: u32,
}

/// How long after one `03` another may go: the firmware loads 0x3C into its
/// timer (8000:6410), and its timers tick at 100 per second, so 600 ms. The
/// tick rate is an assumption.
const AGAIN_MS: u32 = 600;

impl Link {
    /// A link of V.42 Annex A's flavour: the alternative procedure.
    pub fn annex_a(role: Role, ours: Lr) -> Self {
        let mut link = Self::new(role, ours);
        link.flavour = Flavour::AnnexA;
        link
    }

    pub fn new(role: Role, ours: Lr) -> Self {
        Self {
            flavour: Flavour::Hst,
            role,
            ours,
            agreed: None,
            state: State::Idle,
            timing: Timing::default(),
            tx_header: Header::Standard,
            rx_header: Header::Standard,
            control: VecDeque::new(),
            events: VecDeque::new(),
            outgoing: VecDeque::new(),
            next_seq: 1,
            unacked: VecDeque::new(),
            credit: 0,
            timer_ms: 0,
            tries: 0,
            expected: 1,
            incoming: Vec::new(),
            ack_due: false,
            ln_seq: 0,
            ln_out: None,
            ln_timer_ms: 0,
            ln_seen: None,
            retransmitted: 0,
            mnp5: None,
            last_la: None,
            fast_retransmit: None,
            heard_lr: false,
            short_frames: false,
            keep_turn: false,
            turn_asked: None,
            again_due: false,
            again_ms: 0,
        }
    }

    /// Whether USR's own frames are in use: an HST link with HST agreed.
    fn usr(&self) -> bool {
        self.flavour == Flavour::Hst
            && self.tx_header == Header::Optimized
            && self.agreed.is_some_and(|a| a.hst.is_some())
    }

    /// USR: send small data as short frames. The firmware does this from one
    /// end only; HST's session sets it on the end that holds the back
    /// channel. Data there also goes in frames of [`usr::BACK_MAX`] octets at
    /// most, behind any acknowledgement and not with it.
    pub fn set_short_frames(&mut self, on: bool) {
        self.short_frames = on;
    }

    /// HST: this end has changed channel. What was on its way at the time may
    /// be lost, so the next frame is an acknowledgement; and with `resend`,
    /// everything the far end has not acknowledged goes again.
    pub fn channel_changed(&mut self, resend: bool) {
        if self.state != State::Connected {
            return;
        }
        self.ack_due = true;
        self.timer_ms = 0;
        if resend {
            for f in &mut self.unacked {
                f.2 = true;
            }
        }
    }

    /// HST: keep the forward channel, or not. A request for it (attention
    /// 0x1R) that comes meanwhile is neither acknowledged nor acted on until
    /// this is turned off.
    pub fn keep_turn(&mut self, on: bool) {
        self.keep_turn = on;
        if !on && let Some((seq, code)) = self.turn_asked.take() {
            self.on_ln(seq, code);
        }
    }

    fn on_ln(&mut self, seq: u8, code: u8) {
        if self.ln_seen != Some(seq) {
            self.ln_seen = Some(seq);
            self.events.push_back(Event::Attention(code));
        }
        self.control.push_back(Frame::Lna { seq });
    }

    pub fn flavour(&self) -> Flavour {
        self.flavour
    }

    /// Whether MNP class 5 compression is running.
    pub fn compressing(&self) -> bool {
        self.mnp5.is_some()
    }

    /// Whether the last frame received was a link request.
    pub fn heard_lr(&self) -> bool {
        self.heard_lr
    }

    /// The layout this end sends in now.
    pub fn tx_header(&self) -> Header {
        self.tx_header
    }

    fn encode(&self, f: &Frame) -> Vec<u8> {
        f.encode_for(self.flavour, self.tx_header)
    }

    pub fn set_timing(&mut self, timing: Timing) {
        self.timing = timing;
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn role(&self) -> Role {
        self.role
    }

    /// Data frames sent again since the link started.
    pub fn retransmitted(&self) -> u64 {
        self.retransmitted
    }

    pub fn agreed(&self) -> Option<Agreed> {
        self.agreed
    }

    pub fn is_connected(&self) -> bool {
        self.state == State::Connected
    }

    /// Start: the originator sends its link request; the responder listens.
    pub fn connect(&mut self) {
        self.state = State::Connecting;
        self.timer_ms = 0;
        self.tries = 0;
        if self.role == Role::Originator {
            self.control.push_back(Frame::Lr(self.ours));
        }
    }

    pub fn disconnect(&mut self, why: u8) {
        if matches!(self.state, State::Connected | State::Confirming) {
            self.control.push_back(Frame::Ld { reason: why });
        }
        self.finish(why);
    }

    fn finish(&mut self, why: u8) {
        if self.state != State::Disconnected {
            self.state = State::Disconnected;
            self.events.push_back(Event::Disconnected { reason: why });
        }
    }

    /// Queue data to send.
    pub fn send_data(&mut self, data: &[u8]) {
        self.outgoing.extend(data);
    }

    /// Octets waiting to go, including those sent and not yet acknowledged.
    pub fn backlog(&self) -> usize {
        self.outgoing.len() + self.unacked.iter().map(|(_, d, _)| d.len()).sum::<usize>()
    }

    /// Data received in order since the last call.
    pub fn read(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.incoming)
    }

    /// Send an attention with `code`. One at a time: a second before the
    /// first is acknowledged replaces it.
    pub fn attention(&mut self, code: u8) {
        self.ln_seq = self.ln_seq.wrapping_add(1);
        self.ln_out = Some((self.ln_seq, code));
        self.ln_timer_ms = 0;
        self.control.push_back(Frame::Ln { seq: self.ln_seq, code });
    }

    /// The code of an attention sent and not yet acknowledged.
    pub fn attention_pending(&self) -> Option<u8> {
        self.ln_out.map(|(_, c)| c)
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// The next control frame to send (a request, acknowledgement,
    /// attention or disconnect), without starting any data: for an end that
    /// is about to hand its channel over.
    pub fn poll_control(&mut self) -> Option<Vec<u8>> {
        if self.control.is_empty() && !(self.ack_due && self.state == State::Connected) {
            return None;
        }
        if self.control.is_empty() {
            self.ack_due = false;
            let credit = self.agreed.map_or(1, |a| a.window);
            return Some(self.encode(&Frame::La { seq: self.expected.wrapping_sub(1), credit }));
        }
        self.poll_transmit()
    }

    /// The next frame to send, encoded, if any; call when the line can take
    /// one.
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        if let Some(f) = self.control.pop_front() {
            // The originator's confirming acknowledgement is the last
            // standard frame it sends.
            let bytes = self.encode(&f);
            if self.role == Role::Originator && matches!(f, Frame::La { seq: 0, .. })
                && let Some(a) = self.agreed {
                    self.tx_header = a.header;
                }
            return Some(bytes);
        }
        if self.state != State::Connected {
            return None;
        }
        let credit = self.agreed.map_or(1, |a| a.window);
        if self.usr() && self.again_due && self.again_ms == 0 {
            self.again_due = false;
            self.ack_due = false;
            self.again_ms = AGAIN_MS;
            return Some(self.encode(&Frame::LaAgain { seq: self.expected.wrapping_sub(1), credit }));
        }
        // An acknowledgement rides on new data where USR's frames allow, but
        // does not wait for a slow frame to end.
        let piggyback = self.usr() && !self.short_frames && self.ack_due && self.can_send_new();
        if self.ack_due && !piggyback {
            self.ack_due = false;
            return Some(self.encode(&Frame::La { seq: self.expected.wrapping_sub(1), credit }));
        }
        // A retransmission due.
        if let Some(i) = self.unacked.iter().position(|(_, _, due)| *due) {
            let (seq, data, due) = &mut self.unacked[i];
            *due = false;
            self.retransmitted += 1;
            let f = Frame::Lt { seq: *seq, data: data.clone() };
            return Some(self.encode(&f));
        }
        let mut max = usize::from(self.agreed.map_or(64, |a| a.max_data));
        if self.usr() && self.short_frames {
            max = max.min(usr::BACK_MAX);
        }
        if !self.outgoing.is_empty() && self.unacked.len() < usize::from(self.credit) {
            let data: Vec<u8> = match self.mnp5.as_mut() {
                // Compressed a frame at a time, so that each frame decodes
                // on its own once the ones before it have.
                Some(c) => c.0.frame(&mut self.outgoing, max),
                None => {
                    let n = self.outgoing.len().min(max);
                    self.outgoing.drain(..n).collect()
                }
            };
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            if self.unacked.is_empty() {
                self.timer_ms = 0;
            }
            self.unacked.push_back((seq, data.clone(), false));
            if self.usr() && self.ack_due {
                self.ack_due = false;
                let nr = self.expected.wrapping_sub(1);
                return Some(self.encode(&Frame::LtAck { seq, nr, credit, data }));
            }
            if self.usr() && self.short_frames && data.len() <= usr::SHORT_MAX {
                return Some(self.encode(&Frame::Short { low: seq & 0x0F, data }));
            }
            return Some(self.encode(&Frame::Lt { seq, data }));
        }
        None
    }

    fn can_send_new(&self) -> bool {
        !self.outgoing.is_empty()
            && self.unacked.len() < usize::from(self.credit)
            && !self.unacked.iter().any(|(_, _, due)| *due)
    }

    pub fn tick(&mut self, dt_ms: u32) {
        match self.state {
            State::Connecting | State::Confirming => {
                self.timer_ms += dt_ms;
                if self.timer_ms >= self.timing.connect_ms.unwrap_or(self.timing.retransmit_ms) {
                    self.timer_ms = 0;
                    self.tries += 1;
                    if self.tries > self.timing.connect_retries.unwrap_or(self.timing.retries) {
                        self.finish(reason::NO_LR);
                        return;
                    }
                    match (self.role, self.state) {
                        (Role::Originator, State::Connecting) => self.control.push_back(Frame::Lr(self.ours)),
                        (Role::Responder, State::Confirming) => {
                            if let Some(a) = self.agreed {
                                self.control.push_back(Frame::Lr(a.as_lr(self.flavour, self.ours.class)));
                            }
                        }
                        _ => {}
                    }
                }
            }
            State::Connected => {
                self.again_ms = self.again_ms.saturating_sub(dt_ms);
                if !self.unacked.is_empty() {
                    self.timer_ms += dt_ms;
                    if self.timer_ms >= self.timing.retransmit_ms {
                        self.timer_ms = 0;
                        self.tries += 1;
                        if self.tries > self.timing.retries {
                            self.disconnect(reason::RETRIES);
                            return;
                        }
                        for f in &mut self.unacked {
                            f.2 = true;
                        }
                        // Ask where the far end has got to.
                        self.ack_due = true;
                    }
                }
                if let Some((seq, code)) = self.ln_out {
                    self.ln_timer_ms += dt_ms;
                    if self.ln_timer_ms >= self.timing.retransmit_ms {
                        self.ln_timer_ms = 0;
                        self.control.push_back(Frame::Ln { seq, code });
                    }
                }
            }
            _ => {}
        }
    }

    /// A frame from the far end, flags and FCS already stripped and checked.
    pub fn receive(&mut self, bytes: &[u8]) {
        // A link request is always standard, whatever has been agreed.
        let frame = Frame::decode(bytes, self.rx_header).or_else(|| match Frame::decode(bytes, Header::Standard) {
            Some(f @ Frame::Lr(_)) => Some(f),
            _ => None,
        });
        let Some(frame) = frame else { return };
        self.heard_lr = matches!(frame, Frame::Lr(_));
        match frame {
            Frame::Lr(theirs) => self.on_lr(theirs),
            Frame::Ld { reason } => self.finish(reason),
            Frame::La { seq, credit } => self.on_la(seq, credit),
            Frame::Lt { seq, data } => self.on_lt(seq, data),
            Frame::LtAck { seq, nr, credit, data } => {
                self.on_la(nr, credit);
                self.on_lt(seq, data);
            }
            Frame::Short { low, data } => {
                // The nearest sequence number to the one expected with these
                // low four bits.
                let mut seq = self.expected & 0xF0 | low & 0x0F;
                let d = seq.wrapping_sub(self.expected) as i8;
                if d >= 8 {
                    seq = seq.wrapping_sub(16);
                } else if d < -8 {
                    seq = seq.wrapping_add(16);
                }
                self.on_lt(seq, data);
            }
            Frame::LaAgain { seq, credit } => {
                self.on_la(seq, credit);
                if self.state == State::Connected {
                    for f in &mut self.unacked {
                        f.2 = true;
                    }
                    self.timer_ms = 0;
                }
            }
            Frame::Ln { seq, code } => {
                if self.state != State::Connected {
                    return;
                }
                if self.keep_turn && code & 0xF0 == 0x10 && self.ln_seen != Some(seq) {
                    self.turn_asked = Some((seq, code));
                    return;
                }
                self.on_ln(seq, code);
            }
            Frame::Lna { seq } => {
                if let Some((s, code)) = self.ln_out
                    && s == seq {
                        self.ln_out = None;
                        self.events.push_back(Event::AttentionAcked(code));
                    }
            }
        }
    }

    fn on_lr(&mut self, theirs: Lr) {
        match (self.role, self.state) {
            (Role::Responder, State::Connecting | State::Confirming) => {
                let a = Agreed::between(self.flavour, &self.ours, &theirs);
                self.agreed = Some(a);
                self.state = State::Confirming;
                self.timer_ms = 0;
                self.control.push_back(Frame::Lr(a.as_lr(self.flavour, self.ours.class)));
            }
            (Role::Originator, State::Connecting) => {
                // The responder's request carries what it agreed; take the
                // same view of it from our side.
                let a = Agreed::between(self.flavour, &self.ours, &theirs);
                self.connected(a);
                // The responder sends in the agreed layout from the moment
                // our confirmation reaches it.
                self.rx_header = a.header;
                self.control.push_back(Frame::La { seq: 0, credit: a.window });
            }
            (Role::Originator, State::Connected) => {
                // Our confirmation was lost: confirm again, in the layout the
                // responder is still reading.
                if let Some(a) = self.agreed {
                    self.control.push_back(Frame::La { seq: 0, credit: a.window });
                    self.tx_header = Header::Standard;
                }
            }
            _ => {}
        }
    }

    fn connected(&mut self, a: Agreed) {
        if a.mnp5 && self.mnp5.is_none() {
            self.mnp5 = Some(Box::default());
        }
        self.agreed = Some(a);
        self.state = State::Connected;
        self.credit = a.window;
        self.timer_ms = 0;
        self.tries = 0;
        self.events.push_back(Event::Connected(a));
    }

    fn on_la(&mut self, seq: u8, credit: u8) {
        if self.role == Role::Responder && self.state == State::Confirming {
            if let Some(a) = self.agreed {
                self.connected(a);
                self.rx_header = a.header;
                self.tx_header = a.header;
            }
            return;
        }
        if self.state != State::Connected {
            return;
        }
        // A.7.3.5 a): the same N(R) twice, with frames outstanding, is the
        // far end saying it is missing the next one. Annex A only; HST's
        // handover leaves gaps where duplicates mean nothing.
        if self.flavour == Flavour::AnnexA
            && self.last_la == Some(seq)
            && self.fast_retransmit != Some(seq)
            && self.unacked.front().is_some_and(|(s, _, _)| s.wrapping_sub(seq) == 1)
        {
            self.fast_retransmit = Some(seq);
            for f in &mut self.unacked {
                f.2 = true;
            }
            self.timer_ms = 0;
        }
        self.last_la = Some(seq);
        // Drop everything up to and including `seq`.
        let mut progressed = false;
        while let Some((s, _, _)) = self.unacked.front() {
            let behind = seq.wrapping_sub(*s);
            if behind < 128 {
                self.unacked.pop_front();
                progressed = true;
            } else {
                break;
            }
        }
        self.credit = credit.max(1);
        if progressed {
            self.timer_ms = 0;
            self.tries = 0;
        }
    }

    fn on_lt(&mut self, seq: u8, data: Vec<u8>) {
        if self.state == State::Confirming {
            // Data before the confirmation means the confirmation was lost
            // but the originator is connected: so are we.
            if let Some(a) = self.agreed {
                self.connected(a);
                self.rx_header = a.header;
                self.tx_header = a.header;
                // This frame was read as standard; it was not. Drop it and
                // let the acknowledgement bring it back.
                self.ack_due = true;
                return;
            }
        }
        if self.state != State::Connected {
            return;
        }
        if seq == self.expected {
            match self.mnp5.as_mut() {
                Some(c) => c.1.frame(&data, &mut self.incoming),
                None => self.incoming.extend(data),
            }
            self.expected = self.expected.wrapping_add(1);
        } else if seq.wrapping_sub(self.expected) < 128 {
            // Ahead of what was expected: one went missing.
            self.again_due = true;
        }
        self.ack_due = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lr(hst: Option<HstParam>) -> Lr {
        Lr { class: 3, window: 8, max_data: 64, optimize: 3, compression: 0, hst }
    }

    #[test]
    fn the_link_request_is_the_couriers_template() {
        let b = Frame::Lr(Lr { class: 2, window: 8, max_data: 64, optimize: 0, compression: 0, hst: None }).encode(Header::Standard);
        let template = [0x14, 1, 2, 1, 6, 1, 0, 0, 0, 0, 0xFF, 2, 1, 3, 3, 1, 8, 4, 2, 0x40, 0];
        // The template's class octet is 3; ours says 2 here on purpose, to
        // see it land in the right place.
        let mut want = template;
        want[13] = 2;
        assert_eq!(b, want);
    }

    /// Two HST links, connected.
    fn linked() -> (Link, Link) {
        let hst = Some(HstParam { flags: HstParam::HST, rates: 0x7C });
        let (mut a, mut b) = (Link::new(Role::Originator, lr(hst)), Link::new(Role::Responder, lr(hst)));
        a.connect();
        b.connect();
        run(&mut a, &mut b, 10, &mut |_| false);
        assert!(a.is_connected() && b.is_connected());
        while a.poll_event().is_some() || b.poll_event().is_some() {}
        (a, b)
    }

    #[test]
    fn a_request_for_the_channel_waits_while_it_is_kept() {
        let (mut a, mut b) = linked();
        b.keep_turn(true);
        a.attention(0x16);
        run(&mut a, &mut b, 5, &mut |_| false);
        assert_eq!((a.attention_pending(), b.poll_event()), (Some(0x16), None));
        b.keep_turn(false);
        run(&mut a, &mut b, 5, &mut |_| false);
        assert_eq!(b.poll_event(), Some(Event::Attention(0x16)));
        assert_eq!(a.poll_event(), Some(Event::AttentionAcked(0x16)));
        // Any other attention is answered as ever.
        b.keep_turn(true);
        a.attention(0x25);
        run(&mut a, &mut b, 5, &mut |_| false);
        assert_eq!(b.poll_event(), Some(Event::Attention(0x25)));
        assert_eq!(a.attention_pending(), None);
    }

    #[test]
    fn a_change_of_channel_sends_what_it_cut_again() {
        let (mut a, mut b) = linked();
        a.set_short_frames(true);
        a.send_data(&[7; 100]);
        // The first goes, the second is cut.
        let first = a.poll_transmit().unwrap();
        assert_eq!(first.len(), 2 + usr::BACK_MAX);
        b.receive(&first);
        a.poll_transmit().unwrap();
        a.set_short_frames(false);
        a.channel_changed(true);
        run(&mut a, &mut b, 10, &mut |_| false);
        assert_eq!(b.read(), [7; 100]);
    }

    #[test]
    fn every_frame_survives_both_layouts() {
        let frames = vec![
            Frame::Lt { seq: 7, data: b"hello".to_vec() },
            Frame::La { seq: 9, credit: 8 },
            Frame::Ln { seq: 2, code: 0x14 },
            Frame::Lna { seq: 2 },
            Frame::Ld { reason: 0xFF },
        ];
        for h in [Header::Standard, Header::Optimized] {
            for f in &frames {
                assert_eq!(Frame::decode(&f.encode(h), h).as_ref(), Some(f), "{f:?} in {h:?}");
            }
        }
        let r = Frame::Lr(lr(Some(HstParam { flags: 1, rates: 0x3C })));
        assert_eq!(Frame::decode(&r.encode(Header::Standard), Header::Standard), Some(r.clone()));
        assert_eq!(Frame::decode(&r.encode(Header::Standard), Header::Optimized), Some(r));
    }

    /// Two links joined directly, with frames dropped where `drop` says.
    fn run(a: &mut Link, b: &mut Link, steps: usize, drop: &mut dyn FnMut(usize) -> bool) {
        let mut n = 0;
        for _ in 0..steps {
            for (from, to) in [(0, 1), (1, 0)] {
                let (x, y) = if from == 0 { (&mut *a, &mut *b) } else { (&mut *b, &mut *a) };
                if let Some(f) = x.poll_transmit() {
                    n += 1;
                    if !drop(n) {
                        y.receive(&f);
                    }
                }
                let _ = to;
            }
            a.tick(50);
            b.tick(50);
        }
    }

    fn pair() -> (Link, Link) {
        let mut a = Link::new(Role::Originator, lr(Some(HstParam { flags: 1, rates: 0x7C })));
        let mut b = Link::new(Role::Responder, lr(Some(HstParam { flags: 1 | 8, rates: 0x1C })));
        a.connect();
        b.connect();
        (a, b)
    }

    #[test]
    fn two_ends_agree_hst_and_the_rates_both_allow() {
        let (mut a, mut b) = pair();
        run(&mut a, &mut b, 10, &mut |_| false);
        assert!(a.is_connected() && b.is_connected());
        let agreed = a.agreed().unwrap();
        assert_eq!(agreed, b.agreed().unwrap());
        assert_eq!(agreed.header, Header::Optimized);
        let hst = agreed.hst.unwrap();
        assert_eq!(hst.rates, 0x1C);
        assert_eq!(hst.best_rate(), Some(4));
        assert!(hst.flags & HstParam::BACK_300 != 0);
    }

    #[test]
    fn data_crosses_both_ways_in_order() {
        let (mut a, mut b) = pair();
        let one: Vec<u8> = (0..3000u32).map(|i| (i * 7 + 3) as u8).collect();
        let two: Vec<u8> = (0..700u32).map(|i| (i * 13 + 1) as u8).collect();
        a.send_data(&one);
        b.send_data(&two);
        run(&mut a, &mut b, 400, &mut |_| false);
        let (got_b, got_a) = (b.read(), a.read());
        assert!(got_b == one, "b got {} of {} octets", got_b.len(), one.len());
        assert!(got_a == two, "a got {} of {} octets", got_a.len(), two.len());
    }

    #[test]
    fn lost_frames_come_back() {
        let (mut a, mut b) = pair();
        let one: Vec<u8> = (0..4000u32).map(|i| (i * 31 + 5) as u8).collect();
        a.send_data(&one);
        // Lose one frame in nine, after the link is up.
        run(&mut a, &mut b, 3000, &mut |n| n > 6 && n % 9 == 0);
        let got = b.read();
        assert!(got == one, "got {} of {} octets", got.len(), one.len());
        assert_eq!(a.backlog(), 0);
        assert!(a.retransmitted() > 0);
    }

    #[test]
    fn attentions_are_delivered_once_and_acknowledged() {
        let (mut a, mut b) = pair();
        run(&mut a, &mut b, 10, &mut |_| false);
        while a.poll_event().is_some() {}
        while b.poll_event().is_some() {}
        a.attention(0x14);
        // Lose the first try at the attention.
        let mut first = true;
        run(&mut a, &mut b, 100, &mut |_| std::mem::take(&mut first));
        let b_events: Vec<Event> = std::iter::from_fn(|| b.poll_event()).collect();
        let a_events: Vec<Event> = std::iter::from_fn(|| a.poll_event()).collect();
        assert_eq!(b_events, vec![Event::Attention(0x14)]);
        assert_eq!(a_events, vec![Event::AttentionAcked(0x14)]);
        assert_eq!(a.attention_pending(), None);
    }

    #[test]
    fn sequence_numbers_wrap_without_loss() {
        let (mut a, mut b) = pair();
        let one: Vec<u8> = (0..40_000u32).map(|i| (i * 17 + 9) as u8).collect();
        a.send_data(&one);
        run(&mut a, &mut b, 20_000, &mut |n| n > 6 && n % 23 == 0);
        let got = b.read();
        assert!(got == one, "got {} of {} octets", got.len(), one.len());
    }

    #[test]
    fn a_lost_link_request_or_confirmation_is_recovered() {
        // Frames 1, 2, 3 are the originator's request, the responder's reply
        // and the confirmation; lose each in turn.
        for lost in 1..=3 {
            let (mut a, mut b) = pair();
            a.send_data(b"after the handshake");
            run(&mut a, &mut b, 300, &mut |n| n == lost);
            assert!(a.is_connected() && b.is_connected(), "losing frame {lost}");
            assert_eq!(b.read(), b"after the handshake", "losing frame {lost}");
        }
    }

    #[test]
    fn usr_frames_survive_their_layout() {
        let frames = vec![
            Frame::LtAck { seq: 9, nr: 3, credit: 8, data: b"piggy".to_vec() },
            Frame::LaAgain { seq: 4, credit: 8 },
            Frame::Short { low: 0xA, data: b"x".to_vec() },
            Frame::Short { low: 0x1, data: b"xyz".to_vec() },
        ];
        for f in &frames {
            assert_eq!(Frame::decode(&f.encode(Header::Optimized), Header::Optimized).as_ref(), Some(f), "{f:?}");
        }
        // 8000:66FB: the header is the low four bits of N(S), then 8 plus the
        // length.
        assert_eq!(Frame::Short { low: 5, data: vec![1, 2] }.encode(Header::Optimized), vec![0x5A, 1, 2]);
        // A link request whose length indication looks like a short header
        // is still a link request.
        let r = Frame::Lr(Lr { compression: 1, ..lr(None) });
        let b = r.encode(Header::Standard);
        assert_eq!(b[0] & 0x0F, 0x0A, "{b:02x?}");
        assert_eq!(Frame::decode(&b, Header::Optimized), Some(r));
    }

    #[test]
    fn short_frames_and_piggybacked_acknowledgements_carry_typing() {
        let (mut a, mut b) = pair();
        run(&mut a, &mut b, 10, &mut |_| false);
        a.set_short_frames(true);
        let mut sent = Vec::new();
        let mut seen_short = false;
        let mut seen_piggy = false;
        // Keystrokes one at a time from a, a file from b; lose one frame in
        // eleven.
        let file: Vec<u8> = (0..3000u32).map(|i| (i * 7) as u8).collect();
        b.send_data(&file);
        let mut n = 0;
        for i in 0..4000 {
            if i % 7 == 0 && sent.len() < 300 {
                let k = b'a' + (sent.len() % 26) as u8;
                sent.push(k);
                a.send_data(&[k]);
            }
            for from_a in [true, false] {
                let (x, y) = if from_a { (&mut a, &mut b) } else { (&mut b, &mut a) };
                if let Some(f) = x.poll_transmit() {
                    n += 1;
                    if from_a {
                        seen_short |= f[0] & 0x0F > 8;
                    }
                    seen_piggy |= f[0] == usr::LT_ACK;
                    if n % 11 != 0 {
                        y.receive(&f);
                    }
                }
            }
            a.tick(50);
            b.tick(50);
        }
        assert!(seen_short && seen_piggy, "short {seen_short} piggyback {seen_piggy}");
        assert_eq!(b.read(), sent);
        assert_eq!(a.read(), file);
    }

    #[test]
    fn a_disconnect_ends_both() {
        let (mut a, mut b) = pair();
        run(&mut a, &mut b, 10, &mut |_| false);
        a.disconnect(reason::USER);
        run(&mut a, &mut b, 5, &mut |_| false);
        assert_eq!(a.state(), State::Disconnected);
        assert_eq!(b.state(), State::Disconnected);
    }
}
