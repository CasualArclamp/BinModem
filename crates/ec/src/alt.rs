//! V.42's alternative error-correcting procedure (Annex A, 10/96 edition)
//! on a synchronous bit stream: MNP classes 2 to 5.
//!
//! [`crate::mnp::Link`] does what is inside a frame. This module puts frames
//! on the line and takes them off, in the two framing modes of A.6.4.1.5:
//!
//! - **Mode 2, start-stop octets** (A.3). Each octet has a start bit and a
//!   stop bit. A frame is SYN DLE STX, the body with each DLE doubled, DLE
//!   ETX, and a 16-bit FCS. The FCS polynomial is x^16 + x^15 + x^2 + 1 and
//!   it covers the body and the ETX, not the flags or the doubled DLEs
//!   (A.3.6). This is MNP class 2.
//! - **Mode 3, bit-oriented frames** (A.4): HDLC flags, zero insertion and
//!   the FCS of 8.1.1.6.1, which [`crate::hdlc`] already does. This is MNP
//!   class 3, and class 4 when the optimized data phase is agreed too.
//!
//! The link request and the confirming acknowledgement always go in mode 2
//! (A.6.4: "the protocol messages in the connection establishment message
//! exchange shall be transmitted in start-stop, octet-oriented mode"), and
//! the agreed mode takes over after them.
//!
//! Two details are not in Annex A, and are this implementation's: the FCS
//! register starts at zero and goes least significant octet first, which is
//! how this CRC is used elsewhere; and the receiver listens for both modes
//! all the time, so that a frame in the mode the far end chose is never lost
//! to the moment of the change.

use std::collections::VecDeque;

use crate::hdlc::{Decoder, Encoder, Fcs};
use crate::mnp::{self, Event, Link, Lr, Role, Timing};

/// The start flag (A.3.1) and stop flag (A.3.5) octets.
pub const SYN: u8 = 0x16;
pub const DLE: u8 = 0x10;
pub const STX: u8 = 0x02;
pub const ETX: u8 = 0x03;

/// The longest frame body the start-stop receiver takes, a 256-octet
/// information field with room for a header (A.6.4.1.8).
const MAX_BODY: usize = 300;

/// Marks between frames in mode 2, so that the far receiver finds the next
/// start bit cleanly.
const IDLE_MARKS: usize = 10;

/// CRC-16 with x^16 + x^15 + x^2 + 1 (A.3.6), reflected, from zero.
pub fn crc16(bytes: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in bytes {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
    }
    crc
}

/// A start-stop frame (A.3), as octets.
pub fn octet_frame(body: &[u8]) -> Vec<u8> {
    let mut out = vec![SYN, DLE, STX];
    for &b in body {
        out.push(b);
        if b == DLE {
            out.push(DLE);
        }
    }
    out.extend([DLE, ETX]);
    let mut covered = body.to_vec();
    covered.push(ETX);
    out.extend(crc16(&covered).to_le_bytes());
    out
}

/// Octets to start-stop bits: a 0, eight bits least significant first, a 1.
fn octet_bits(octets: &[u8], out: &mut VecDeque<bool>) {
    for &o in octets {
        out.push_back(false);
        for i in 0..8 {
            out.push_back(o >> i & 1 != 0);
        }
        out.push_back(true);
    }
}

/// Finds start-stop octets in a bit stream.
#[derive(Debug, Default)]
struct Octets {
    /// Bits of the octet so far, with the start bit counted: 0 is hunting.
    n: u32,
    value: u8,
    /// After a framing error, wait for a mark before hunting again.
    want_mark: bool,
}

impl Octets {
    fn feed(&mut self, bit: bool) -> Option<u8> {
        if self.want_mark {
            if bit {
                self.want_mark = false;
            }
            return None;
        }
        match self.n {
            0 => {
                if !bit {
                    self.n = 1;
                    self.value = 0;
                }
                None
            }
            1..=8 => {
                if bit {
                    self.value |= 1 << (self.n - 1);
                }
                self.n += 1;
                None
            }
            _ => {
                self.n = 0;
                if bit {
                    Some(self.value)
                } else {
                    self.want_mark = true;
                    None
                }
            }
        }
    }
}

/// Finds start-stop frames in a run of octets.
#[derive(Debug, Default)]
struct Deframer {
    state: Stage,
    body: Vec<u8>,
    fcs: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Stage {
    #[default]
    Hunt,
    Syn,
    SynDle,
    Body,
    BodyDle,
    Fcs,
}

/// What the deframer made of an octet.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    Frame(Vec<u8>),
    Damaged(Vec<u8>),
}

impl Deframer {
    fn feed(&mut self, o: u8) -> Option<Found> {
        match self.state {
            Stage::Hunt => {
                if o == SYN {
                    self.state = Stage::Syn;
                }
            }
            Stage::Syn => self.state = if o == DLE { Stage::SynDle } else if o == SYN { Stage::Syn } else { Stage::Hunt },
            Stage::SynDle => {
                if o == STX {
                    self.body.clear();
                    self.state = Stage::Body;
                } else {
                    self.state = if o == SYN { Stage::Syn } else { Stage::Hunt };
                }
            }
            Stage::Body => {
                if o == DLE {
                    self.state = Stage::BodyDle;
                } else if self.body.len() < MAX_BODY {
                    self.body.push(o);
                } else {
                    self.state = Stage::Hunt;
                }
            }
            Stage::BodyDle => match o {
                DLE => {
                    self.body.push(DLE);
                    self.state = Stage::Body;
                }
                ETX => {
                    self.fcs.clear();
                    self.state = Stage::Fcs;
                }
                // A start flag inside a frame: the frame before it was cut
                // short, and this is the next one.
                STX => self.body.clear(),
                _ => self.state = Stage::Hunt,
            },
            Stage::Fcs => {
                self.fcs.push(o);
                if self.fcs.len() == 2 {
                    self.state = Stage::Hunt;
                    let mut covered = std::mem::take(&mut self.body);
                    covered.push(ETX);
                    let got = u16::from_le_bytes([self.fcs[0], self.fcs[1]]);
                    let ok = crc16(&covered) == got;
                    covered.pop();
                    return Some(if ok { Found::Frame(covered) } else { Found::Damaged(covered) });
                }
            }
        }
        None
    }
}

/// What this end asks for, in the terms a terminal sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offer {
    /// The highest MNP class wanted: 2, 3 or 4. Class 2 offers framing mode
    /// 2, class 3 mode 3, and class 4 mode 3 with the optimized data phase.
    pub class: u8,
    /// MNP class 5 compression on top.
    pub mnp5: bool,
    /// k, the frames that may be outstanding (A.6.4.1.6).
    pub window: u8,
    /// N401, the largest information field (A.6.4.1.7). A.7.5.6 says
    /// applications should support 64.
    pub max_data: u16,
}

impl Default for Offer {
    fn default() -> Self {
        Self { class: 4, mnp5: false, window: 8, max_data: 64 }
    }
}

impl Offer {
    fn lr(self) -> Lr {
        let class = self.class.clamp(2, 4);
        Lr {
            class: class.min(3),
            window: self.window.max(1),
            max_data: self.max_data,
            optimize: if class >= 4 { mnp::optimize::N401_256 | mnp::optimize::FIXED } else { 0 },
            compression: if self.mnp5 { mnp::COMPRESSION_MNP5 } else { 0 },
            hst: None,
        }
    }
}

/// One frame as it crossed the line: sent or not, intact or not, the body.
pub type Crossed = (bool, bool, Vec<u8>);

/// One end of an alternative-procedure link on a bit stream.
#[derive(Debug)]
pub struct Alternative {
    link: Link,
    tx: VecDeque<bool>,
    hdlc_tx: Encoder,
    octets: Octets,
    deframer: Deframer,
    hdlc_rx: Decoder,
    damaged: u64,
    log: Vec<Crossed>,
    delivered: Vec<u8>,
    /// The link came up, and later whether it went down again.
    established: bool,
    released: bool,
    /// The link request was never answered.
    gave_up: bool,
    /// A frame was heard in mode 3, so the far end has changed over.
    heard_sync: bool,
}

impl Alternative {
    /// An end that starts: the originator sends its LR at once (A.7.1.2);
    /// the responder waits for one (A.7.1.3).
    pub fn new(role: Role, offer: Offer, timing: Timing) -> Self {
        let mut link = Link::annex_a(role, offer.lr());
        link.set_timing(timing);
        link.connect();
        Self {
            link,
            tx: VecDeque::new(),
            hdlc_tx: Encoder::new(Fcs::Bits16),
            octets: Octets::default(),
            deframer: Deframer::default(),
            hdlc_rx: Decoder::new(Fcs::Bits16),
            damaged: 0,
            log: Vec::new(),
            delivered: Vec::new(),
            established: false,
            released: false,
            gave_up: false,
            heard_sync: false,
        }
    }

    pub fn link(&self) -> &Link {
        &self.link
    }

    pub fn is_connected(&self) -> bool {
        self.link.is_connected()
    }

    /// The link came up and then went down: LD from the far end, or too many
    /// retransmissions.
    pub fn released(&self) -> bool {
        self.released
    }

    /// No link was ever established.
    pub fn gave_up(&self) -> bool {
        self.gave_up
    }

    /// Whether the agreed framing is mode 3.
    pub fn bit_oriented(&self) -> bool {
        self.link.agreed().is_some_and(|a| a.class >= 3)
    }

    /// The MNP class the call is running, as a modem reports it: 2 or 3 for
    /// the framing, 4 with the optimized data phase, 5 with compression.
    pub fn class(&self) -> Option<u8> {
        let a = self.link.agreed()?;
        Some(if a.mnp5 {
            5
        } else if a.optimize != 0 {
            4
        } else {
            a.class.clamp(2, 3)
        })
    }

    pub fn damaged_frames(&self) -> u64 {
        self.damaged
    }

    pub fn take_log(&mut self) -> Vec<Crossed> {
        std::mem::take(&mut self.log)
    }

    pub fn send(&mut self, data: &[u8]) {
        self.link.send_data(data);
    }

    pub fn queued(&self) -> usize {
        self.link.backlog()
    }

    pub fn take_received(&mut self) -> Vec<u8> {
        self.delivered.extend(self.link.read());
        std::mem::take(&mut self.delivered)
    }

    /// A break, as an LN of type 2: non-destructive and expedited (Table A.7).
    pub fn send_break(&mut self) -> bool {
        if !self.link.is_connected() {
            return false;
        }
        self.link.attention(2);
        true
    }

    /// End the link. A.7.2.1 recommends no LD "in order to promote proper
    /// interworking with the installed base", so none goes.
    pub fn disconnect(&mut self) {
        self.released = self.established;
        self.link = Link::annex_a(self.link.role(), Offer::default().lr());
    }

    pub fn tick(&mut self, dt_ms: u32) {
        self.link.tick(dt_ms);
        self.events();
    }

    fn events(&mut self) {
        while let Some(e) = self.link.poll_event() {
            match e {
                Event::Connected(_) => self.established = true,
                Event::Disconnected { .. } => {
                    if self.established {
                        self.released = true;
                    } else {
                        self.gave_up = true;
                    }
                }
                Event::Attention(_) | Event::AttentionAcked(_) => {}
            }
        }
    }

    /// Whether a frame goes in mode 3.
    fn goes_sync(&self, frame: &[u8]) -> bool {
        if !self.bit_oriented() || !self.link.is_connected() {
            return false;
        }
        let ty = frame.get(1).copied();
        // The link request, and an acknowledgement that answers one, belong
        // to the establishment exchange.
        !(ty == Some(mnp::kind::LR) || ty == Some(mnp::kind::LA) && self.link.heard_lr())
    }

    pub fn next_bit(&mut self) -> bool {
        if self.tx.is_empty() && self.hdlc_tx.is_empty() {
            if let Some(f) = self.link.poll_transmit() {
                self.log.push((true, true, f.clone()));
                if self.goes_sync(&f) {
                    self.hdlc_tx.frame(&f);
                } else {
                    octet_bits(&octet_frame(&f), &mut self.tx);
                    self.tx.extend(std::iter::repeat_n(true, IDLE_MARKS));
                }
            } else if self.bit_oriented() && self.link.is_connected() {
                self.hdlc_tx.idle(1);
            } else {
                self.tx.push_back(true);
            }
            self.events();
        }
        if let Some(b) = self.tx.pop_front() {
            return b;
        }
        self.hdlc_tx.next_bit().unwrap_or(true)
    }

    pub fn feed_bit(&mut self, bit: bool) {
        if let Some(o) = self.octets.feed(bit) {
            match self.deframer.feed(o) {
                Some(Found::Frame(body)) => self.receive(body),
                Some(Found::Damaged(body)) => {
                    if !self.heard_sync {
                        self.damaged += 1;
                    }
                    self.log.push((false, false, body));
                }
                None => {}
            }
        }
        match self.hdlc_rx.feed(bit) {
            Some(Ok(body)) => {
                self.heard_sync = true;
                self.receive(body);
            }
            Some(Err(_)) if self.heard_sync => {
                self.damaged += 1;
                let d = self.hdlc_rx.discarded().to_vec();
                self.log.push((false, false, d));
            }
            _ => {}
        }
    }

    fn receive(&mut self, body: Vec<u8>) {
        self.link.receive(&body);
        self.log.push((false, true, body));
        self.events();
        self.delivered.extend(self.link.read());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_stop_frame_doubles_its_dles_and_checks() {
        let body = [0x02, DLE, 0x05, DLE, DLE];
        let f = octet_frame(&body);
        assert_eq!(&f[..3], &[SYN, DLE, STX]);
        assert_eq!(&f[3..11], &[0x02, DLE, DLE, 0x05, DLE, DLE, DLE, DLE]);
        let mut d = Deframer::default();
        let mut got = None;
        for &o in &f {
            if let Some(x) = d.feed(o) {
                got = Some(x);
            }
        }
        assert_eq!(got, Some(Found::Frame(body.to_vec())));
        // One bit wrong anywhere in the body is caught.
        let mut bad = f.clone();
        bad[3] ^= 0x40;
        let mut d = Deframer::default();
        let found: Vec<Found> = bad.iter().filter_map(|&o| d.feed(o)).collect();
        assert!(matches!(found.as_slice(), [Found::Damaged(_)]));
    }

    #[test]
    fn the_crc_is_x16_x15_x2_1() {
        // CRC-16/ARC's check value: the same polynomial, reflected, from zero.
        assert_eq!(crc16(b"123456789"), 0xBB3D);
    }

    #[test]
    fn octets_come_back_from_their_bits() {
        let mut bits = VecDeque::new();
        bits.extend([true, true, true]);
        octet_bits(&[0x00, 0xFF, 0x55, SYN], &mut bits);
        let mut o = Octets::default();
        let got: Vec<u8> = bits.into_iter().filter_map(|b| o.feed(b)).collect();
        assert_eq!(got, vec![0x00, 0xFF, 0x55, SYN]);
    }

    fn pair(a: Offer, b: Offer) -> (Alternative, Alternative) {
        let t = Timing { retransmit_ms: 400, retries: 12, connect_ms: Some(500), connect_retries: Some(10) };
        (Alternative::new(Role::Originator, a, t), Alternative::new(Role::Responder, b, t))
    }

    /// Run two ends bit by bit, one millisecond per `per_ms` bits, with bit
    /// errors where `hit` says.
    fn run(a: &mut Alternative, b: &mut Alternative, bits: usize, per_ms: usize, hit: &mut dyn FnMut(usize) -> bool) {
        for i in 0..bits {
            let x = a.next_bit();
            let y = b.next_bit();
            b.feed_bit(x ^ hit(2 * i));
            a.feed_bit(y ^ hit(2 * i + 1));
            if i % per_ms == 0 {
                a.tick(1);
                b.tick(1);
            }
        }
    }

    fn data(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|i| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                if i % 5 < 2 { b"MNP over V.42 Annex A "[i % 22] } else { (x >> 16) as u8 }
            })
            .collect()
    }

    #[test]
    fn every_class_carries_data_both_ways() {
        for (class, mnp5) in [(2, false), (3, false), (4, false), (2, true), (3, true), (4, true)] {
            let offer = Offer { class, mnp5, ..Offer::default() };
            let (mut a, mut b) = pair(offer, Offer { class: 4, mnp5: true, ..Offer::default() });
            let one = data(6000, 1);
            let two = data(3000, 2);
            a.send(&one);
            b.send(&two);
            run(&mut a, &mut b, 9600 * 12, 10, &mut |_| false);
            let (got_b, got_a) = (b.take_received(), a.take_received());
            assert!(got_b == one, "class {class} mnp5 {mnp5}: {} of {}", got_b.len(), one.len());
            assert!(got_a == two, "class {class} mnp5 {mnp5}: {} of {}", got_a.len(), two.len());
            let want = if mnp5 { 5 } else { class };
            assert_eq!(a.class(), Some(want));
            assert_eq!(b.class(), Some(want));
            assert_eq!(a.bit_oriented(), class >= 3);
            assert_eq!(a.link().compressing(), mnp5);
        }
    }

    #[test]
    fn a_noisy_line_loses_nothing() {
        for class in [2, 4] {
            let (mut a, mut b) = pair(Offer { class, mnp5: true, ..Offer::default() }, Offer { class, mnp5: true, ..Offer::default() });
            let one = data(8000, 3);
            a.send(&one);
            let mut x = 99u32;
            run(&mut a, &mut b, 9600 * 30, 10, &mut |_| {
                x = x.wrapping_mul(69_069).wrapping_add(1);
                x.is_multiple_of(6000)
            });
            let got = b.take_received();
            assert!(got == one, "class {class}: {} of {}", got.len(), one.len());
            assert!(a.damaged_frames() + b.damaged_frames() > 0, "class {class}: the line hurt nothing");
        }
    }

    #[test]
    fn an_unanswered_request_gives_up() {
        let t = Timing { connect_ms: Some(200), connect_retries: Some(2), ..Timing::default() };
        let mut a = Alternative::new(Role::Originator, Offer::default(), t);
        for i in 0..20_000 {
            a.next_bit();
            a.feed_bit(true);
            if i % 10 == 0 {
                a.tick(1);
            }
        }
        assert!(a.gave_up() && !a.is_connected());
    }
}
