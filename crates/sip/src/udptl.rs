//! UDPTL: T.38 fax packets over UDP (T.38 clause 9.1 and Annex C).
//!
//! A UDPTL datagram is the UDPTLPacket of T.38 Annex A: a sequence number,
//! one IFP packet (the "primary"), and then a choice of error recovery. One
//! choice is a list of earlier primaries again, newest first (9.1.4.1). The
//! other is Annex C's parity: the exclusive OR of some earlier primaries,
//! from which one lost primary of those can be built again.
//!
//! This layer does not read the IFP packets. It carries them as octets, and
//! the fax crate reads them (`fax::t38::ifp`). Its own encoding is ALIGNED
//! PER (X.691), and every part of it falls on an octet boundary except the
//! one bit of the error-recovery CHOICE, which is followed by padding:
//!
//! - seq-number INTEGER (0..65535): two octets (X.691 10.5.7.3).
//! - primary-ifp-packet, an open type: an unconstrained length determinant
//!   and the octets (X.691 10.2 and 10.9).
//! - error-recovery CHOICE: one bit, 0 for secondary-ifp-packets and 1 for
//!   fec-info, then pad to the octet for the length determinant after it.
//! - secondary-ifp-packets: a count, then each as an open type.
//! - fec-info: fec-npackets, an unconstrained INTEGER (a length of octets and
//!   the value, X.691 12.2.6), then a count of fec-data entries, then each
//!   as an OCTET STRING with a length determinant.

use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// The error correction of a session, as `a=T38FaxUdpEC` says it (Table
/// D.2/T.38).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCorrection {
    /// `t38UDPNoEC`: no secondaries.
    None,
    /// `t38UDPRedundancy`: earlier primaries again.
    Redundancy,
    /// `t38UDPFEC`: either, and this end sends parity (Annex C).
    Fec,
}

impl ErrorCorrection {
    /// The SDP token.
    pub fn token(self) -> &'static str {
        match self {
            Self::None => "t38UDPNoEC",
            Self::Redundancy => "t38UDPRedundancy",
            Self::Fec => "t38UDPFEC",
        }
    }

    /// Read the SDP token, ignoring case.
    pub fn from_token(token: &str) -> Option<Self> {
        [Self::None, Self::Redundancy, Self::Fec].into_iter().find(|ec| ec.token().eq_ignore_ascii_case(token.trim()))
    }
}

/// The error-recovery part of a datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    /// Earlier primaries, the newest first (9.1.4.1).
    Redundancy(Vec<Vec<u8>>),
    /// Annex C parity: each entry is the exclusive OR of `npackets`
    /// primaries.
    Fec { npackets: u32, entries: Vec<Vec<u8>> },
}

/// One UDPTL datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub seq: u16,
    pub primary: Vec<u8>,
    pub recovery: Recovery,
}

impl Packet {
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(self.primary.len() + 8);
        out.extend_from_slice(&self.seq.to_be_bytes());
        open_type(&mut out, &self.primary)?;
        match &self.recovery {
            Recovery::Redundancy(secondaries) => {
                // 0 for the first alternative, and seven bits of pad.
                out.push(0x00);
                length(&mut out, secondaries.len())?;
                for s in secondaries {
                    open_type(&mut out, s)?;
                }
            }
            Recovery::Fec { npackets, entries } => {
                out.push(0x80);
                // The INTEGER: its octets, then the value, two's complement
                // and as short as it goes.
                let value = npackets.to_be_bytes();
                let mut skip = 0;
                while skip < 3 && value[skip] == 0 && value[skip + 1] & 0x80 == 0 {
                    skip += 1;
                }
                length(&mut out, 4 - skip)?;
                out.extend_from_slice(&value[skip..]);
                length(&mut out, entries.len())?;
                for e in entries {
                    open_type(&mut out, e)?;
                }
            }
        }
        Ok(out)
    }

    pub fn decode(octets: &[u8]) -> Result<Self, String> {
        let mut at = 0usize;
        let seq = u16::from_be_bytes([byte(octets, &mut at)?, byte(octets, &mut at)?]);
        let primary = read_open_type(octets, &mut at)?;
        let choice = byte(octets, &mut at)?;
        let recovery = if choice & 0x80 == 0 {
            let n = read_length(octets, &mut at)?;
            let mut secondaries = Vec::with_capacity(n.min(16));
            for _ in 0..n {
                secondaries.push(read_open_type(octets, &mut at)?);
            }
            Recovery::Redundancy(secondaries)
        } else {
            let size = read_length(octets, &mut at)?;
            if size == 0 || size > 4 {
                return Err(format!("fec-npackets in {size} octets"));
            }
            let mut npackets = 0u32;
            for _ in 0..size {
                npackets = npackets << 8 | u32::from(byte(octets, &mut at)?);
            }
            let n = read_length(octets, &mut at)?;
            let mut entries = Vec::with_capacity(n.min(16));
            for _ in 0..n {
                entries.push(read_open_type(octets, &mut at)?);
            }
            Recovery::Fec { npackets, entries }
        };
        Ok(Self { seq, primary, recovery })
    }
}

/// An unconstrained length determinant (X.691 10.9.3.6 and 10.9.3.7).
fn length(out: &mut Vec<u8>, n: usize) -> Result<(), String> {
    if n < 128 {
        out.push(n as u8);
    } else if n < 16_384 {
        out.extend_from_slice(&(0x8000 | n as u16).to_be_bytes());
    } else {
        return Err(format!("{n} octets is too many for one UDPTL datagram"));
    }
    Ok(())
}

fn open_type(out: &mut Vec<u8>, octets: &[u8]) -> Result<(), String> {
    length(out, octets.len())?;
    out.extend_from_slice(octets);
    Ok(())
}

fn byte(octets: &[u8], at: &mut usize) -> Result<u8, String> {
    let b = *octets.get(*at).ok_or("the UDPTL datagram is cut short")?;
    *at += 1;
    Ok(b)
}

fn read_length(octets: &[u8], at: &mut usize) -> Result<usize, String> {
    let first = byte(octets, at)? as usize;
    if first & 0x80 == 0 {
        return Ok(first);
    }
    if first & 0x40 == 0 {
        return Ok((first & 0x3F) << 8 | byte(octets, at)? as usize);
    }
    Err("a fragmented length in a UDPTL datagram".to_owned())
}

fn read_open_type(octets: &[u8], at: &mut usize) -> Result<Vec<u8>, String> {
    let n = read_length(octets, at)?;
    let got = octets.get(*at..*at + n).ok_or("the UDPTL datagram is cut short")?;
    *at += n;
    Ok(got.to_vec())
}

/// Annex C's parity function: the octets of every packet laid one under
/// another, the short ones padded with zeros, and each column summed
/// without carry (Figure C.1).
pub fn parity<'a>(packets: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for p in packets {
        if p.len() > out.len() {
            out.resize(p.len(), 0);
        }
        for (o, b) in out.iter_mut().zip(p) {
            *o ^= b;
        }
    }
    out
}

/// The sequence numbers that FEC entry `entry` (from 1) of a datagram covers
/// (C.2.2): `StartSeq = Seq - I`, `EndSeq = Seq - I - (n - 1)m`, spaced by `m`.
pub fn fec_covers(seq: u16, entry: u16, entries: u16, npackets: u32) -> Vec<u16> {
    (0..npackets)
        .map(|k| seq.wrapping_sub(entry).wrapping_sub((k as u16).wrapping_mul(entries)))
        .collect()
}

/// How many earlier primaries go in a datagram as secondaries.
pub const REDUNDANCY_DEPTH: usize = 3;
/// Annex C: how many primaries one parity entry covers, and how many
/// entries go in a datagram (Figure C.3's interleave).
pub const FEC_SPAN: usize = 3;
pub const FEC_ENTRIES: usize = 1;

/// The datagram size assumed of a far end that did not say. A far end that
/// leaves out `a=T38FaxMaxDatagram` gets datagrams that fit an Ethernet
/// frame with room to spare.
pub const DEFAULT_MAX_DATAGRAM: usize = 1400;

/// Makes the datagrams of one direction of a session.
#[derive(Debug)]
pub struct Sender {
    seq: u16,
    /// Earlier primaries, the newest first.
    history: VecDeque<Vec<u8>>,
    mode: ErrorCorrection,
    max_datagram: usize,
}

impl Sender {
    /// `max_datagram` is the far end's `a=T38FaxMaxDatagram`. Secondaries
    /// and parity are left out of a datagram rather than go past it.
    pub fn new(mode: ErrorCorrection, max_datagram: usize) -> Self {
        Self { seq: 0, history: VecDeque::new(), mode, max_datagram: max_datagram.max(32) }
    }

    /// The datagram that carries `ifp`. The first one has sequence number
    /// zero, and each after it one more (9.1.2.1).
    pub fn packet(&mut self, ifp: &[u8]) -> Vec<u8> {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let mut packet = Packet { seq, primary: ifp.to_vec(), recovery: Recovery::Redundancy(Vec::new()) };
        match self.mode {
            ErrorCorrection::None => {}
            ErrorCorrection::Redundancy => {
                let mut depth = REDUNDANCY_DEPTH.min(self.history.len());
                loop {
                    packet.recovery = Recovery::Redundancy(self.history.iter().take(depth).cloned().collect());
                    if depth == 0 || self.size(&packet) <= self.max_datagram {
                        break;
                    }
                    depth -= 1;
                }
            }
            ErrorCorrection::Fec => {
                let m = FEC_ENTRIES;
                let mut n = FEC_SPAN.min(self.history.len() / m);
                loop {
                    if n == 0 {
                        packet.recovery = Recovery::Redundancy(Vec::new());
                        break;
                    }
                    // Entry I (from 1) covers history[I-1], history[I-1+m], ...
                    let entries = (0..m)
                        .map(|i| parity((0..n).map(|k| self.history[i + k * m].as_slice())))
                        .collect();
                    packet.recovery = Recovery::Fec { npackets: n as u32, entries };
                    if self.size(&packet) <= self.max_datagram {
                        break;
                    }
                    n -= 1;
                }
            }
        }
        self.history.push_front(ifp.to_vec());
        self.history.truncate(REDUNDANCY_DEPTH.max(FEC_SPAN * FEC_ENTRIES));
        // An encoding can fail only on a datagram of 16 kB, which no IFP
        // packet here comes near.
        packet.encode().unwrap_or_default()
    }

    fn size(&self, packet: &Packet) -> usize {
        packet.encode().map_or(usize::MAX, |e| e.len())
    }
}

/// What a receiver counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReceiveCounts {
    pub datagrams: u64,
    pub delivered: u64,
    /// Primaries built again from a secondary or from parity.
    pub recovered: u64,
    /// Primaries that never arrived, and that nothing could build again.
    pub lost: u64,
    pub duplicates: u64,
    pub malformed: u64,
}

/// How long a receiver holds packets behind a gap before it gives up on the
/// gap. A datagram that arrives out of order arrives within a few
/// milliseconds; the next datagram, with the lost one in its secondaries,
/// comes one packet time later.
pub const GAP_HOLD: Duration = Duration::from_millis(100);

/// Puts the IFP packets of one direction back in order, and builds lost
/// ones again where the datagrams after them allow it.
#[derive(Debug)]
pub struct Receiver {
    /// The next sequence number to deliver, extended past 16 bits.
    next: Option<u64>,
    /// The largest sequence number seen, extended.
    highest: Option<u64>,
    /// Primaries waiting to be delivered, by extended sequence number.
    waiting: BTreeMap<u64, Vec<u8>>,
    /// Recent primaries already delivered, kept for parity (Annex C).
    recent: BTreeMap<u64, Vec<u8>>,
    /// When the packets now held behind a gap began to wait.
    held_since: Option<Instant>,
    counts: ReceiveCounts,
}

impl Default for Receiver {
    fn default() -> Self {
        Self::new()
    }
}

impl Receiver {
    pub fn new() -> Self {
        Self {
            next: None,
            highest: None,
            waiting: BTreeMap::new(),
            recent: BTreeMap::new(),
            held_since: None,
            counts: ReceiveCounts::default(),
        }
    }

    pub fn counts(&self) -> ReceiveCounts {
        self.counts
    }

    /// The sequence number nearest the largest one seen.
    fn extend(&self, seq: u16) -> u64 {
        let Some(high) = self.highest else { return u64::from(seq) + (1 << 16) };
        let base = high & !0xFFFF;
        let candidates = [base.wrapping_sub(1 << 16), base, base + (1 << 16)];
        candidates
            .into_iter()
            .map(|c| c | u64::from(seq))
            .min_by_key(|c| c.abs_diff(high))
            .unwrap_or(high)
    }

    fn known(&self, seq: u64) -> Option<&Vec<u8>> {
        self.waiting.get(&seq).or_else(|| self.recent.get(&seq))
    }

    fn put(&mut self, seq: u64, ifp: Vec<u8>, rebuilt: bool) {
        if self.next.is_some_and(|next| seq < next) || self.waiting.contains_key(&seq) {
            return;
        }
        if rebuilt {
            self.counts.recovered += 1;
        }
        self.waiting.insert(seq, ifp);
    }

    /// A datagram. What comes back is every IFP packet that is now ready,
    /// in order.
    pub fn push(&mut self, datagram: &[u8], now: Instant) -> Vec<Vec<u8>> {
        let packet = match Packet::decode(datagram) {
            Ok(p) => p,
            Err(_) => {
                self.counts.malformed += 1;
                return self.ready(now);
            }
        };
        self.counts.datagrams += 1;
        let seq = self.extend(packet.seq);
        if self.next.is_some_and(|next| seq < next) || self.waiting.contains_key(&seq) {
            self.counts.duplicates += 1;
        }
        if self.highest.is_none_or(|h| seq > h) {
            self.highest = Some(seq);
        }
        if self.next.is_none() {
            // The earliest packet this datagram knows of is where the
            // session starts for this end.
            let back = match &packet.recovery {
                Recovery::Redundancy(s) => s.len() as u64,
                Recovery::Fec { .. } => 0,
            };
            self.next = Some(seq.saturating_sub(back));
        }
        self.put(seq, packet.primary, false);
        match packet.recovery {
            Recovery::Redundancy(secondaries) => {
                for (i, s) in secondaries.into_iter().enumerate() {
                    let at = seq.wrapping_sub(i as u64 + 1);
                    if self.known(at).is_none() {
                        self.put(at, s, true);
                    }
                }
            }
            Recovery::Fec { npackets, entries } => {
                let m = entries.len() as u64;
                for (i, entry) in entries.into_iter().enumerate() {
                    let covered: Vec<u64> = (0..u64::from(npackets))
                        .map(|k| seq.wrapping_sub(i as u64 + 1).wrapping_sub(k * m))
                        .collect();
                    let missing: Vec<u64> = covered.iter().copied().filter(|s| self.known(*s).is_none()).collect();
                    // C.2.2: one, and only one, missing.
                    if let [lost] = missing[..] {
                        let mut rebuilt = entry;
                        for s in covered.iter().filter(|s| **s != lost) {
                            if let Some(p) = self.known(*s) {
                                for (r, b) in rebuilt.iter_mut().zip(p) {
                                    *r ^= b;
                                }
                            }
                        }
                        self.put(lost, rebuilt, true);
                    }
                }
            }
        }
        self.ready(now)
    }

    /// Whatever is ready now: the packets in order from the next one, and,
    /// once a gap has held them for [`GAP_HOLD`], the packets after the gap.
    pub fn ready(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let Some(mut next) = self.next else { return out };
        loop {
            while let Some(ifp) = self.waiting.remove(&next) {
                self.recent.insert(next, ifp.clone());
                out.push(ifp);
                next += 1;
            }
            let Some(&first) = self.waiting.keys().next() else {
                self.held_since = None;
                break;
            };
            let since = *self.held_since.get_or_insert(now);
            if now.duration_since(since) < GAP_HOLD {
                break;
            }
            // The gap will not fill now: give it up and go on.
            self.counts.lost += first - next;
            next = first;
            self.held_since = None;
        }
        self.next = Some(next);
        self.counts.delivered += out.len() as u64;
        // Enough for any parity entry this end can read.
        let keep = next.saturating_sub(64);
        self.recent = self.recent.split_off(&keep);
        out
    }
}

/// The socket a session uses, and both directions of it.
#[derive(Debug)]
pub struct Socket {
    socket: UdpSocket,
    remote: Option<SocketAddr>,
    sender: Sender,
    receiver: Receiver,
    /// Whether a datagram of this session has arrived yet.
    heard: bool,
    /// Times the far end's datagrams came from somewhere other than the
    /// address in the SDP and were followed there: once at most, before the
    /// first one, as a far end behind a router does it.
    pub latched: u64,
    /// Datagrams from anywhere else after that, dropped.
    pub strangers: u64,
}

impl Socket {
    /// Bind `port` on every address, or any free port if that one is taken
    /// or `port` is 0.
    pub fn open(port: u16) -> Result<Self, String> {
        let socket = UdpSocket::bind(("0.0.0.0", port))
            .or_else(|_| UdpSocket::bind(("0.0.0.0", 0)))
            .map_err(|e| format!("no UDP port for T.38: {e}"))?;
        socket.set_nonblocking(true).map_err(|e| format!("the T.38 socket: {e}"))?;
        Ok(Self {
            socket,
            remote: None,
            sender: Sender::new(ErrorCorrection::Redundancy, DEFAULT_MAX_DATAGRAM),
            receiver: Receiver::new(),
            heard: false,
            latched: 0,
            strangers: 0,
        })
    }

    pub fn local_port(&self) -> u16 {
        self.socket.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    /// Start a session to `remote`, from sequence number zero both ways.
    ///
    /// What is waiting in the socket is kept: the far end starts to send the
    /// moment it has the answer, which can be before this end has read its
    /// own agent's news.
    pub fn start(&mut self, remote: SocketAddr, mode: ErrorCorrection, max_datagram: usize) {
        self.remote = Some(remote);
        self.heard = false;
        self.sender = Sender::new(mode, max_datagram);
        self.receiver = Receiver::new();
    }

    /// End the session. Whatever is left in the socket is the session's,
    /// and goes with it.
    pub fn stop(&mut self) {
        if self.remote.take().is_some() {
            let mut sink = [0u8; 4096];
            while self.socket.recv_from(&mut sink).is_ok() {}
        }
    }

    pub fn active(&self) -> bool {
        self.remote.is_some()
    }

    pub fn remote(&self) -> Option<SocketAddr> {
        self.remote
    }

    pub fn send(&mut self, ifp: &[u8]) {
        let Some(remote) = self.remote else { return };
        let datagram = self.sender.packet(ifp);
        let _ = self.socket.send_to(&datagram, remote);
    }

    /// Every IFP packet that has arrived and is ready, in order.
    pub fn receive(&mut self) -> Vec<Vec<u8>> {
        let now = Instant::now();
        let mut out = Vec::new();
        let Some(remote) = self.remote else { return out };
        let mut buffer = [0u8; 4096];
        loop {
            match self.socket.recv_from(&mut buffer) {
                Ok((n, from)) => {
                    if from != remote {
                        if self.heard {
                            self.strangers += 1;
                            continue;
                        }
                        self.remote = Some(from);
                        self.latched += 1;
                    }
                    self.heard = true;
                    out.extend(self.receiver.push(&buffer[..n], now));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                // A port unreachable from the far end's ICMP arrives as an
                // error on Windows. It says nothing about the next datagram.
                Err(_) => break,
            }
        }
        out.extend(self.receiver.ready(now));
        out
    }

    pub fn counts(&self) -> ReceiveCounts {
        self.receiver.counts()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_datagram_with_no_recovery() {
        // seq 0, a one-octet primary (the CED indicator, 0x04), then the
        // first CHOICE alternative and a count of none.
        let p = Packet { seq: 0, primary: vec![0x04], recovery: Recovery::Redundancy(Vec::new()) };
        let octets = p.encode().unwrap();
        assert_eq!(octets, [0x00, 0x00, 0x01, 0x04, 0x00, 0x00]);
        assert_eq!(Packet::decode(&octets).unwrap(), p);
    }

    #[test]
    fn redundancy_as_figure_8_shows_it() {
        // Figure 8/T.38: the datagram with sequence number 45 carries 45 as
        // its primary and 44 and 43 after it, newest first.
        let p = Packet {
            seq: 45,
            primary: vec![0x06],
            recovery: Recovery::Redundancy(vec![vec![0x04], vec![0x02]]),
        };
        let octets = p.encode().unwrap();
        assert_eq!(octets, [0x00, 0x2D, 0x01, 0x06, 0x00, 0x02, 0x01, 0x04, 0x01, 0x02]);
        assert_eq!(Packet::decode(&octets).unwrap(), p);
    }

    #[test]
    fn parity_as_figure_c1_shows_it() {
        // Figure C.1/T.38, with its frames of 16, 9 and 12 bits written as
        // octets, the short ones padded with zeros.
        // Frame 2 is 101110001 and frame 3 is 000110100100: the figure pads
        // them with zeros to 10111000 10000000 and 00011010 01000000.
        let frames: [&[u8]; 3] = [&[0b0100_1110, 0b1000_1011], &[0b1011_1000, 0b1000_0000], &[0b0001_1010, 0b0100_0000]];
        assert_eq!(parity(frames), [0b1110_1100, 0b0100_1011]);
    }

    #[test]
    fn the_fec_ranges_of_clause_c_2_2() {
        // Figure C.3/T.38: datagram 45 with three entries, each covering
        // three primaries: 44, 41, 38; then 43, 40, 37; then 42, 39, 36.
        assert_eq!(fec_covers(45, 1, 3, 3), [44, 41, 38]);
        assert_eq!(fec_covers(45, 2, 3, 3), [43, 40, 37]);
        assert_eq!(fec_covers(45, 3, 3, 3), [42, 39, 36]);
        // One entry: the n before it.
        assert_eq!(fec_covers(10, 1, 1, 3), [9, 8, 7]);
    }

    #[test]
    fn a_datagram_with_parity() {
        let p = Packet {
            seq: 300,
            primary: vec![0xC0, 0x01],
            recovery: Recovery::Fec { npackets: 3, entries: vec![vec![1, 2, 3]] },
        };
        let octets = p.encode().unwrap();
        // 0x80: the second alternative. Then fec-npackets as one octet of 3,
        // one entry of three octets.
        assert_eq!(octets, [0x01, 0x2C, 0x02, 0xC0, 0x01, 0x80, 0x01, 0x03, 0x01, 0x03, 1, 2, 3]);
        assert_eq!(Packet::decode(&octets).unwrap(), p);
        // A value of 128 needs a second octet, because the INTEGER is signed.
        let big = Packet { recovery: Recovery::Fec { npackets: 128, entries: vec![] }, ..p };
        let octets = big.encode().unwrap();
        assert_eq!(&octets[5..9], [0x80, 0x02, 0x00, 0x80]);
        assert_eq!(Packet::decode(&octets).unwrap(), big);
    }

    #[test]
    fn a_long_primary_has_a_two_octet_length() {
        let p = Packet { seq: 7, primary: vec![9; 200], recovery: Recovery::Redundancy(Vec::new()) };
        let octets = p.encode().unwrap();
        assert_eq!(&octets[2..4], [0x80, 200]);
        assert_eq!(Packet::decode(&octets).unwrap(), p);
    }

    fn packets(n: usize) -> Vec<Vec<u8>> {
        (0..n).map(|i| vec![0xC0, i as u8, (i * 7) as u8, 0x55].into_iter().take(2 + i % 3).collect()).collect()
    }

    /// Send `n` packets with `mode`, lose those `lose` says, and see what the
    /// far end gets.
    fn across(mode: ErrorCorrection, n: usize, lose: impl Fn(usize) -> bool) -> (Vec<Vec<u8>>, ReceiveCounts) {
        let mut tx = Sender::new(mode, DEFAULT_MAX_DATAGRAM);
        let mut rx = Receiver::new();
        let start = Instant::now();
        let mut got = Vec::new();
        for (i, p) in packets(n).iter().enumerate() {
            let d = tx.packet(p);
            let now = start + Duration::from_millis(20 * i as u64);
            if !lose(i) {
                got.extend(rx.push(&d, now));
            } else {
                got.extend(rx.ready(now));
            }
        }
        got.extend(rx.ready(start + Duration::from_secs(60)));
        (got, rx.counts())
    }

    #[test]
    fn redundancy_brings_back_two_lost_in_a_row() {
        let (got, counts) = across(ErrorCorrection::Redundancy, 40, |i| i == 10 || i == 11 || i == 25);
        assert_eq!(got, packets(40));
        assert_eq!(counts.recovered, 3);
        assert_eq!(counts.lost, 0);
    }

    #[test]
    fn parity_brings_back_one_lost_in_its_span() {
        let (got, counts) = across(ErrorCorrection::Fec, 40, |i| i == 10 || i == 20);
        let want = packets(40);
        assert_eq!(got.len(), want.len());
        for (got, want) in got.iter().zip(&want) {
            // A rebuilt packet is as long as the longest one in its span,
            // with zeros after it (Figure C.1); IFP ignores them.
            assert!(got.starts_with(want) && got[want.len()..].iter().all(|b| *b == 0), "{got:?} for {want:?}");
        }
        assert_eq!(counts.recovered, 2);
    }

    #[test]
    fn without_recovery_a_lost_packet_is_given_up_on() {
        let (got, counts) = across(ErrorCorrection::None, 20, |i| i == 5);
        let mut want = packets(20);
        want.remove(5);
        assert_eq!(got, want);
        assert_eq!(counts.lost, 1);
    }

    #[test]
    fn a_packet_out_of_order_is_put_back() {
        let mut tx = Sender::new(ErrorCorrection::None, 1400);
        let mut rx = Receiver::new();
        let now = Instant::now();
        let p = packets(4);
        let d: Vec<Vec<u8>> = p.iter().map(|x| tx.packet(x)).collect();
        assert_eq!(rx.push(&d[0], now), [p[0].clone()]);
        assert!(rx.push(&d[2], now).is_empty());
        assert_eq!(rx.push(&d[1], now), [p[1].clone(), p[2].clone()]);
        assert_eq!(rx.push(&d[1], now), Vec::<Vec<u8>>::new(), "a duplicate is dropped");
        assert_eq!(rx.counts().duplicates, 1);
    }

    #[test]
    fn the_sequence_number_wraps() {
        let mut tx = Sender::new(ErrorCorrection::Redundancy, 1400);
        tx.seq = 65_534;
        let mut rx = Receiver::new();
        let now = Instant::now();
        let p = packets(5);
        let mut got = Vec::new();
        for x in &p {
            got.extend(rx.push(&tx.packet(x), now));
        }
        assert_eq!(got, p);
    }

    #[test]
    fn secondaries_are_dropped_to_fit_the_far_datagram() {
        let mut tx = Sender::new(ErrorCorrection::Redundancy, 300);
        let big = vec![0xAA; 200];
        let _ = tx.packet(&big);
        let d = tx.packet(&big);
        assert!(d.len() <= 300);
        assert_eq!(Packet::decode(&d).unwrap().recovery, Recovery::Redundancy(Vec::new()));
    }

    #[test]
    fn two_sockets_carry_a_session() {
        let mut a = Socket::open(0).unwrap();
        let mut b = Socket::open(0).unwrap();
        let to_b: SocketAddr = ([127, 0, 0, 1], b.local_port()).into();
        let to_a: SocketAddr = ([127, 0, 0, 1], a.local_port()).into();
        a.start(to_b, ErrorCorrection::Redundancy, 1400);
        b.start(to_a, ErrorCorrection::Redundancy, 1400);
        a.send(&[0x04]);
        a.send(&[0x06]);
        let mut got = Vec::new();
        for _ in 0..200 {
            got.extend(b.receive());
            if got.len() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got, [vec![0x04], vec![0x06]]);

        // A third socket is not the far end, once the far end has spoken.
        let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
        stranger.send_to(&Sender::new(ErrorCorrection::None, 1400).packet(&[0x02]), to_b).unwrap();
        a.send(&[0x08]);
        let mut more = Vec::new();
        for _ in 0..200 {
            more.extend(b.receive());
            if !more.is_empty() && b.strangers == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(more, [vec![0x08]]);
        assert_eq!(b.remote(), Some(to_a));
    }

    #[test]
    fn what_arrives_before_the_session_starts_is_kept() {
        let mut a = Socket::open(0).unwrap();
        let mut b = Socket::open(0).unwrap();
        let to_b: SocketAddr = ([127, 0, 0, 1], b.local_port()).into();
        let to_a: SocketAddr = ([127, 0, 0, 1], a.local_port()).into();
        a.start(to_b, ErrorCorrection::None, 1400);
        a.send(&[0x04]);
        std::thread::sleep(Duration::from_millis(50));
        b.start(to_a, ErrorCorrection::None, 1400);
        let mut got = Vec::new();
        for _ in 0..200 {
            got.extend(b.receive());
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got, [vec![0x04]]);
    }
}
