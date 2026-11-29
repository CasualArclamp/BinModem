//! V.33: 14 400 and 12 000 bit/s on a four-wire leased circuit.
//!
//! V.33 (1988) is where V.17 came from, and the symbols are the same: 2400
//! baud on an 1800 Hz carrier (2.1, 3), the eight-state trellis code of
//! Figure 1 with the differential coding of Table 1A, and the 128 and 64
//! points of Figures 2 and 3. Table 1A is V.17's Table 1 and V.32bis's, and
//! the two figures are V.32bis's Figures 2-1 and 2-2 point for point (the
//! tests below hold every point of Figure 3 and one quarter of Figure 2,
//! read off the scanned figures). The scrambler is 1 + x^-18 + x^-23
//! (clause 7), V.17's.
//!
//! The synchronizing signal of clause 8 is V.17's long train with one
//! change. Table 3/V.33 has the same four segments, 256, 2976, 64 and 48
//! symbols, and 8.1, 8.2 and 8.4 are 5.1.1, 5.1.2 and 5.1.4 of V.17. Segment
//! 3 is the rate signal (8.3): sixteen bits eight times, scrambled and coded
//! by quarter turns by Table 1B, which is Table 6/V.17. V.17 sends its bridge
//! there, and here the sixteen bits say the rate (Table 4A). So the V.17
//! transmitter and receiver do all of the line work, and this module adds
//! the rate signal and the procedure of clause 9.
//!
//! What V.17 does not have is a second direction. V.33 is duplex with a
//! continuous carrier (1 b), on four wires: each direction has its own pair,
//! so there is no echo and no echo canceller. Each end transmits all the time
//! and starts a synchronizing signal when clause 9 says so.
//!
//! The optional multiplexer of clause 10 is not here. The rate signal says
//! so: B14 is 0, which makes it Table 4A, rate only.

use std::collections::VecDeque;

use crate::v17;
pub use crate::v17::Rate;

/// Symbols a second (clause 3).
pub const BAUD: f64 = v17::BAUD;
/// Carrier, in hertz (2.1).
pub const CARRIER: f64 = v17::CARRIER;

/// The two rates of V.33, fastest first (clause 3).
pub const RATES: [u32; 2] = [14_400, 12_000];

/// The time clause 9 recommends for the longest round trip: an end that
/// sent a synchronizing signal and hears none back in this time sends
/// another, and an end does not send a new one within this time of the last.
pub const ROUND_TRIP_S: f64 = 1.2;

/// How long an end that lost the far signal waits for a synchronizing
/// signal from the far end before it starts one itself: one whole signal
/// (Table 3, 1393 ms) and a margin for the hunt to find segment 1.
const RESYNC_WAIT_S: f64 = 2.0;

/// How long a call has to connect, or to connect again after it lost the
/// far end, before it gives up.
const GIVE_UP_S: f64 = 30.0;

/// The mean distance from the nearest point, as a share of the closest
/// spacing, above which the receiver has lost equalization (clause 9).
///
/// A trained receiver at a working signal to noise is a tenth or less. The
/// four training states sit at least 0.4 of the spacing from every data
/// point at 12 000 and 14 400 (`v17` tests), so a new segment 1 from the far
/// end takes the error up to about that.
const LOST_SHARE: f64 = 0.28;

/// The same test made fast, for a new segment 1 from the far end: of the
/// last [`WIDE_OF`] symbols, [`WIDE_MANY`] or more each missed its nearest
/// point by more than [`WIDE_SHARE`] of the spacing.
///
/// Segment 1 is 256 symbols, 107 ms (Table 3), and the receiver must see
/// enough of it to find where it turns into segment 2. The average above
/// takes about 80 ms to rise, which leaves too little. And the core does not
/// wait: in about 20 ms it finds the alternations again, scaled and turned
/// onto data points, and from then on they miss by little. Sixteen symbols
/// are 7 ms. Segment 1 misses by 0.33 to 0.49 of the spacing at 14 400 until
/// the core moves. At the 28 dB of an M.1020 circuit a symbol of data misses
/// by more than 0.25 of the spacing about one time in seven, so twelve in
/// sixteen comes from noise about once in an hour and a half.
const WIDE_SHARE: f64 = 0.25;
const WIDE_OF: u32 = 16;
const WIDE_MANY: u32 = 12;

/// A new segment 1 from the far end, seen as what it is: two points in turn
/// (8.1), so that each symbol is where the one two before it was and not
/// where the one before it was. The core may scale and turn the two onto
/// data points within 20 ms, and they still alternate. Random data does it
/// for one symbol in 128 at 14 400. [`ALTERNATING`] symbols in a row are 10
/// ms. The distances are at unit power: at 28 dB two copies of one point are
/// 0.05 apart, and A and B are 1.4.
const ALTERNATING: u32 = 24;
const SAME_WITHIN: f64 = 0.2;
const MOVED_BY: f64 = 0.5;

/// How long circuit 109 may be off, once the call has connected, before
/// the far end is taken to have gone. The carrier is continuous (1 b), and
/// a new synchronizing signal keeps it on, so its loss is the far end
/// stopping and not a retrain.
const CARRIER_GONE_S: f64 = 0.25;

/// The far carrier is there while the level is above this share of the
/// loudest it has been, twelve decibels down, as the V.17 receiver judges
/// its own bursts; and above this level at least. The loudest is forgotten
/// with a time constant of two seconds.
///
/// The V.17 receiver's own circuit 109 is no use through a retrain: a new
/// synchronizing signal gets a new core (`listen_again`), whose level starts
/// from nothing, and circuit 109 then waits for segment 4.
const CARRIER_SHARE: f64 = 0.25;
const CARRIER_FLOOR: f64 = 1.124e-3;
const LOUDEST_S: f64 = 2.0;

/// Symbol time after the receiver enters segment 4 in which the loss test is
/// not made: the error average is still that of the training.
const SETTLE_S: f64 = 0.1;

/// Table 4A/V.33: the rate signal for a rate.
///
/// B0 is the first bit in time. B0 to B3 are 0 and B7, B11 and B15 are 1,
/// for the receiver to find the frame. B8 says the modem can transmit and
/// receive at 12 000 and B9 at 14 400; the Note asks for B8 B9 = 11 or 01 when
/// segment 4 is at 14 400 and 10 when it is at 12 000. B14 = 0 makes this
/// Table 4A, with no multiplexer. The bits "not yet defined" are 0.
pub fn rate_signal(rate: Rate) -> [bool; 16] {
    let mut bits = [false; 16];
    for b in [7, 11, 15] {
        bits[b] = true;
    }
    bits[8] = true;
    bits[9] = rate == Rate::R14400;
    bits
}

/// The rate in a received rate signal, as 8.3 reads it: two consecutive
/// identical sixteen-bit sequences, each with B0 to B3, B7, B11 and B15 as
/// Table 4 has them. B9 = 1 is 14 400 (the Note: 11 or 01), and B8 B9 = 10 is
/// 12 000. Any other pattern, V.17's bridge among them, reads as nothing.
pub fn read_rate_signal(bits: &[bool]) -> Option<Rate> {
    let fits = |f: &[bool]| !f[0] && !f[1] && !f[2] && !f[3] && f[7] && f[11] && f[15];
    // Every start: a few symbols at the start of segment 3 can be read
    // wrongly while the descrambler fills, and the frame is wherever it is.
    for start in 0..bits.len().saturating_sub(31) {
        let a = &bits[start..start + 16];
        let b = &bits[start + 16..start + 32];
        if a == b && fits(a) {
            return match (a[8], a[9]) {
                (_, true) => Some(Rate::R14400),
                (true, false) => Some(Rate::R12000),
                (false, false) => None,
            };
        }
    }
    None
}

/// Whether a rate is one of V.33's.
pub fn is_v33_rate(rate: Rate) -> bool {
    matches!(rate, Rate::R14400 | Rate::R12000)
}

/// The slower of two rates.
fn slower(a: Rate, b: Rate) -> Rate {
    if a.bits_per_second() <= b.bits_per_second() { a } else { b }
}

/// Where the call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The synchronizing signals of the first connection.
    Negotiating,
    /// Data, at this rate in both directions.
    Connected(u32),
    /// Synchronizing again after the call was connected (clause 9).
    Retraining,
    /// No connection in [`GIVE_UP_S`].
    Failed,
}

/// One end of a V.33 circuit.
#[derive(Debug)]
pub struct Modem {
    fs: f64,
    tx: v17::Transmitter,
    rx: v17::Receiver,
    /// The highest rate this end will use.
    most: Rate,
    /// The rate of the synchronizing signal now going out, or last sent.
    sending: Rate,
    /// The rate the far end's last synchronizing signal said it can do, and
    /// the rate its segment 4 was at.
    far_most: Option<Rate>,
    far_sending: Option<Rate>,
    /// This end started a synchronizing signal on its own and waits for one
    /// from the far end (clause 9).
    initiated: bool,
    /// Samples since the start of the call, since our last synchronizing
    /// signal started, and since it ended.
    t: u64,
    sync_started: u64,
    sync_ended: Option<u64>,
    /// When the receiver lost the far signal, while it waits for the far end
    /// to synchronize.
    lost_at: Option<u64>,
    /// When the receiver entered segment 4 last.
    rx_data_at: Option<u64>,
    /// Since when the call has been without a connection.
    unconnected_since: Option<u64>,
    connected_once: bool,
    /// When the far carrier went after the call had connected, and the
    /// loudest level it has had.
    carrier_gone_at: Option<u64>,
    loudest: f64,
    connected: bool,
    failed: bool,
    rx_was_data: bool,
    syncs_sent: u32,
    syncs_heard: u32,
    /// Bits from above, waiting for data mode, and bits for above.
    outgoing: VecDeque<bool>,
    incoming: Vec<bool>,
    /// Bits of segment 4 still to come out of the receiver: binary ones
    /// (8.4), and at their start whatever the descrambler had before it
    /// filled. None of them is data.
    segment_four: usize,
    /// The last [`WIDE_OF`] symbols, one bit each: set where the symbol
    /// missed by more than [`WIDE_SHARE`]. And the receiver's symbol count
    /// at the last one looked at.
    wide: u32,
    seen: u64,
    /// The last two symbols, and how many in a row have alternated.
    before: [(f64, f64); 2],
    alternating: u32,
}

impl Modem {
    /// An end that will run at `most` at the highest. It starts its first
    /// synchronizing signal at once (clause 8: "may be initiated by the
    /// modem").
    pub fn new(most: Rate, fs: f64) -> Self {
        let most = if is_v33_rate(most) { most } else { Rate::R12000 };
        let mut rx = v17::Receiver::new(fs);
        // A new receiver does not hunt until it is told to listen.
        rx.restart();
        rx.set_rate(most);
        rx.read_rate_from_segment_three(read_rate_signal);
        let mut modem = Self {
            fs,
            tx: v17::Transmitter::new(fs),
            rx,
            most,
            sending: most,
            far_most: None,
            far_sending: None,
            initiated: false,
            t: 0,
            sync_started: 0,
            sync_ended: None,
            lost_at: None,
            rx_data_at: None,
            unconnected_since: Some(0),
            connected_once: false,
            carrier_gone_at: None,
            loudest: 0.0,
            connected: false,
            failed: false,
            rx_was_data: false,
            syncs_sent: 0,
            syncs_heard: 0,
            outgoing: VecDeque::new(),
            incoming: Vec::new(),
            segment_four: 0,
            wide: 0,
            seen: 0,
            before: [(0.0, 0.0); 2],
            alternating: 0,
        };
        modem.synchronize(most, true);
        modem
    }

    /// The highest rate the two ends have in common, as far as this end
    /// knows yet.
    fn common(&self) -> Rate {
        self.far_most.map_or(self.most, |far| slower(self.most, far))
    }

    fn seconds(&self, samples: u64) -> f64 {
        samples as f64 / self.fs
    }

    /// Start a synchronizing signal at `rate`. `initiated` is clause 9's: on
    /// this end's own account, so a synchronizing signal is expected back.
    fn synchronize(&mut self, rate: Rate, initiated: bool) {
        self.sending = rate;
        self.tx.set_segment_three(rate_signal(rate));
        self.tx.start(rate, v17::Training::Long);
        self.initiated = initiated;
        self.sync_started = self.t;
        self.sync_ended = None;
        self.syncs_sent += 1;
        self.set_connected(false);
    }

    fn set_connected(&mut self, on: bool) {
        if on && !self.connected {
            self.connected_once = true;
            self.unconnected_since = None;
        }
        if !on && self.connected {
            self.unconnected_since = Some(self.t);
        }
        if !on && self.unconnected_since.is_none() {
            self.unconnected_since = Some(self.t);
        }
        self.connected = on;
    }

    /// Whether a synchronizing signal was started in the last 1.2 s.
    fn synced_lately(&self) -> bool {
        self.seconds(self.t - self.sync_started) < ROUND_TRIP_S
    }

    /// A synchronizing signal from the far end has ended in segment 4: what
    /// clause 9 says to do.
    fn heard_sync(&mut self) {
        self.syncs_heard += 1;
        self.lost_at = None;
        let read = self.rx.rate_read().flatten();
        let Some(far) = read else {
            // "fails to detect the rate signal": another synchronizing
            // signal, unless one went out in the last 1.2 s.
            self.far_sending = None;
            if !self.synced_lately() {
                self.synchronize(self.common(), true);
            }
            return;
        };
        // B8 B9 = 11 or 01 at 14 400 says this end can do both; 10, only
        // 12 000.
        self.far_most = Some(far);
        self.far_sending = Some(far);
        let common = self.common();
        let sending_now = !self.tx.trained();
        if self.sending.bits_per_second() > common.bits_per_second() {
            // "is transmitting at a rate higher than the requested rate".
            self.synchronize(common, true);
        } else if self.initiated || sending_now {
            // The answer to ours, or one that crossed ours on the line.
            self.initiated = false;
        } else {
            // "returns only one synchronizing sequence".
            self.synchronize(common, false);
        }
    }

    /// One sample in from the line and one out.
    pub fn step(&mut self, line: f64) -> f64 {
        self.t += 1;
        self.rx.feed(line);
        let out = self.tx.next_sample();
        if self.failed {
            return out;
        }
        if self.tx.trained() && self.sync_ended.is_none() {
            self.sync_ended = Some(self.t);
        }

        let rx_data = self.rx.stage() == v17::Stage::Data;
        if rx_data && !self.rx_was_data {
            self.rx_data_at = Some(self.t);
            self.incoming.clear();
            self.rx.take_bits();
            self.segment_four = v17::train::SCRAMBLED_ONES as usize * self.rx.rate().bits();
            self.heard_sync();
        }
        self.rx_was_data = rx_data;

        // Loss of equalization, or the far end starting again: listen for
        // its synchronizing signal, and send one if none comes (clause 9).
        if self.rx.symbols_made() != self.seen {
            self.seen = self.rx.symbols_made();
            let wide = rx_data && self.rx.last_miss() > WIDE_SHARE * self.rx.point_spacing();
            self.wide = (self.wide << 1 | u32::from(wide)) & ((1 << WIDE_OF) - 1);
            let z = self.rx.constellation_point();
            let apart = |a: (f64, f64), b: (f64, f64)| ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt();
            let alternates = apart(z, self.before[0]) < SAME_WITHIN && apart(z, self.before[1]) > MOVED_BY;
            self.alternating = if rx_data && alternates { self.alternating + 1 } else { 0 };
            self.before = [self.before[1], z];
        }
        if rx_data
            && self.rx_data_at.is_some_and(|at| self.seconds(self.t - at) > SETTLE_S)
            && (self.rx.is_lost()
                || self.wide.count_ones() >= WIDE_MANY
                || self.alternating >= ALTERNATING
                || self.rx.residual_error() > LOST_SHARE * self.rx.point_spacing())
        {
            self.wide = 0;
            self.alternating = 0;
            self.rx.listen_again();
            self.rx_was_data = false;
            self.far_sending = None;
            self.lost_at = Some(self.t);
            self.set_connected(false);
        }
        if let Some(at) = self.lost_at
            && self.seconds(self.t - at) > RESYNC_WAIT_S
            && !self.synced_lately()
        {
            self.lost_at = None;
            self.synchronize(self.common(), true);
        }
        // Ours has had no answer in 1.2 s: another. An answer that has
        // begun to arrive is an answer: the far end can only start its own
        // once it has heard the rate signal in ours, so it reaches here a
        // whole synchronizing signal after ours ended, 1393 ms and more.
        let hearing = matches!(self.rx.stage(), v17::Stage::Training | v17::Stage::Telling);
        if hearing && let Some(end) = self.sync_ended.as_mut() {
            *end = self.t;
        }
        if self.initiated
            && let Some(end) = self.sync_ended
            && self.seconds(self.t - end) > ROUND_TRIP_S
            && self.lost_at.is_none()
        {
            self.synchronize(self.common(), true);
        }

        let common = self.common();
        let up = self.tx.trained()
            && !self.initiated
            && self.rx.stage() == v17::Stage::Data
            && self.far_sending == Some(common)
            && self.sending == common;
        if up != self.connected {
            self.set_connected(up);
        }
        if let Some(since) = self.unconnected_since
            && self.seconds(self.t - since) > GIVE_UP_S
        {
            self.failed = true;
        }
        let level = self.rx.level();
        self.loudest = level.max(self.loudest * (1.0 - 1.0 / (LOUDEST_S * self.fs)));
        let present = level > CARRIER_FLOOR.max(CARRIER_SHARE * self.loudest);
        if self.connected_once && !present {
            let gone = *self.carrier_gone_at.get_or_insert(self.t);
            if self.seconds(self.t - gone) > CARRIER_GONE_S {
                self.failed = true;
            }
        } else {
            self.carrier_gone_at = None;
        }

        if self.rx.stage() == v17::Stage::Data {
            let bits = self.rx.take_bits();
            let skip = self.segment_four.min(bits.len());
            self.segment_four -= skip;
            self.incoming.extend(&bits[skip..]);
        } else {
            self.rx.take_bits();
        }
        // Circuit 106 is on only in data: bits go to the transmitter one
        // symbol's worth at a time, so that a new synchronizing signal finds
        // few of them in it.
        if self.connected {
            let want = self.sending.bits();
            while self.tx.pending_bits() < want {
                let Some(bit) = self.outgoing.pop_front() else { break };
                self.tx.push_bits(&[bit]);
            }
        }
        out
    }

    pub fn status(&self) -> Status {
        if self.failed {
            Status::Failed
        } else if self.connected {
            Status::Connected(self.sending.bits_per_second())
        } else if self.connected_once {
            Status::Retraining
        } else {
            Status::Negotiating
        }
    }

    /// What the call is doing, in a word or two.
    pub fn phase(&self) -> &'static str {
        if self.failed {
            "failed"
        } else if self.connected {
            "data"
        } else if !self.tx.trained() {
            "synchronizing signal"
        } else if self.lost_at.is_some() {
            "far signal lost"
        } else {
            "waiting for far synchronizing signal"
        }
    }

    /// Start a synchronizing signal now, as a change of rate or a loss of
    /// equalization does (clause 9).
    pub fn retrain(&mut self) {
        self.synchronize(self.common(), true);
    }

    /// Circuit 109: the far carrier, which on a continuous carrier stays on
    /// through a new synchronizing signal.
    pub fn carrier(&self) -> bool {
        if self.connected_once {
            !self.failed
        } else {
            self.rx.carrier()
        }
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.incoming)
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        self.outgoing.extend(bits.iter().copied());
    }

    /// Push octets, most significant bit first.
    pub fn send_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            for i in (0..8).rev() {
                self.outgoing.push_back(byte >> i & 1 != 0);
            }
        }
    }

    /// Take whole received octets, most significant bit first.
    pub fn take_bytes(&mut self) -> Vec<u8> {
        let whole = self.incoming.len() / 8;
        let bits: Vec<bool> = self.incoming.drain(..whole * 8).collect();
        bits.chunks(8).map(|c| c.iter().fold(0u8, |acc, &b| (acc << 1) | u8::from(b))).collect()
    }

    pub fn pending_bits(&self) -> usize {
        self.outgoing.len() + self.tx.pending_bits()
    }

    /// The rate data goes at, once connected.
    pub fn rate(&self) -> Option<Rate> {
        self.connected.then_some(self.sending)
    }

    pub fn constellation_point(&self) -> (f64, f64) {
        self.rx.constellation_point()
    }

    pub fn constellation_size(&self) -> usize {
        if self.rx.stage() == v17::Stage::Data { self.rx.rate().points() } else { 4 }
    }

    pub fn constellation_peak(&self) -> f64 {
        self.rx.constellation_peak()
    }

    pub fn residual_error(&self) -> f64 {
        self.rx.residual_error()
    }

    pub fn point_spacing(&self) -> f64 {
        self.rx.point_spacing()
    }

    pub fn snr_db(&self) -> f64 {
        self.rx.snr_db()
    }

    /// Synchronizing signals sent and received in the call.
    pub fn syncs(&self) -> (u32, u32) {
        (self.syncs_sent, self.syncs_heard)
    }

    pub fn receiver(&self) -> &v17::Receiver {
        &self.rx
    }
}

#[cfg(test)]
mod tests;
