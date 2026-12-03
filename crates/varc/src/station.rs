//! A whole V.ARC end: octets in, octets out, over however many channels.
//!
//! Three things happen above the modulation and they happen here.
//!
//! **Tables.** Each end measures the line it is listening to and works out
//! what that line will bear, and then has to tell the *other* end, since it
//! is the other end that sends on it. So the table goes back the opposite
//! way as a frame, over and over until a superframe arrives marked as sent
//! with it. There is no acknowledgement and no countdown: the mark on the
//! sync symbol is the acknowledgement. If blocks then start arriving that
//! cannot be corrected, the receiver asks again with more in hand, and if it
//! finds itself listening to a table it has never heard of -- it was
//! restarted, say, and the far end was not -- it asks for the starting table.
//!
//! The awkward case is both directions failing at once, because then neither
//! end can tell the other anything. So an end that can read nothing does
//! two things without waiting to be asked: it goes back to the starting
//! table itself, which the far end can read if it can read anything, and on
//! that it asks the far end to do the same.
//!
//! **Retransmission.** The Reed-Solomon code deals with a wrong decision
//! here and there. It does not deal with a click that takes out a whole
//! symbol, and on a loaded line a whole symbol is a whole block. Data frames
//! are numbered, the far end says which it has, and the ones it has not are
//! sent again.
//!
//! **Bonding.** A stereo lead is two lines. Each is its own channel with its
//! own tables, loaded for what it measured, and the numbered frames are
//! dealt out to whichever has room next. They are put back in order by
//! their numbers at the far end, which retransmission needed anyway.

use std::collections::{BTreeMap, VecDeque};

use crate::frame::{Packer, Unpacker};
use crate::link::{Report, Arrived, Receiver, Sender, Table};
use crate::squeeze::Squeeze;

/// "Send with this table": a mark, then the table.
const TABLE: u8 = 2;
/// A numbered piece of the octet stream.
const DATA: u8 = 3;
/// Which numbered pieces have arrived.
const ACK: u8 = 4;
/// "Go back to the starting table; I cannot read you."
const RESET: u8 = 5;
/// What this end hears: a [`Report`], once a second on each channel.
const REPORT: u8 = 6;
/// "I have changed the level I send at: measure the line again."
const LEVEL: u8 = 7;
/// A table for another channel than the one it came in on: the channel's
/// number, then what a TABLE frame holds.
const TABLE_FOR: u8 = 8;
/// What this end can compress the stream with, and where it begins to:
/// see [`crate::squeeze`]. An end that does not know the kind ignores it.
const SQUEEZE: u8 = 9;

/// A sample this near full scale is the converter at its stops.
const FULL_SCALE: f64 = 0.999;
/// Where the far end's peaks are put when the level has to come down, in
/// decibels against its full scale, and the most the level will be trimmed.
const PEAK_AIM_DB: f64 = -4.0;
const MOST_TRIM_DB: f64 = 60.0;
/// Peaks this far down with trim still on mean the trim can come off again.
const PEAK_LOW_DB: f64 = -14.0;

/// Marks a table may be given. Zero is the starting table.
const MARKS: u8 = 4;

/// Data frames that may be out and unacknowledged at once.
const WINDOW: usize = 512;

/// The most octets of the stream in one data frame.
const CHUNK: usize = 1024;

#[derive(Debug)]
struct Sent {
    seq: u32,
    body: Vec<u8>,
    first: u64,
    last: u64,
    sends: u32,
    acked: bool,
    /// The far end has a later frame and not this one.
    overtaken: bool,
}

/// Selective-repeat retransmission of an octet stream.
#[derive(Debug)]
pub struct Arq {
    fs: f64,
    outbox: VecDeque<u8>,
    next_seq: u32,
    unacked: VecDeque<Sent>,
    /// The round trip, smoothed, in samples.
    srtt: f64,
    expected: u32,
    held: BTreeMap<u32, Vec<u8>>,
    inbox: Vec<u8>,
    ack_due: bool,
    /// Data frames sent a second time or more.
    pub resent: u64,
    /// Octets of the stream handed to the line for the first time.
    pub sent: u64,
    /// Octets of the stream delivered in order.
    pub delivered: u64,
    /// Compression of the stream, above the numbering: what is numbered
    /// and sent again is what it turned the stream into.
    pub squeeze: Squeeze,
}

impl Arq {
    pub fn new(fs: f64) -> Self {
        Self {
            fs,
            outbox: VecDeque::new(),
            next_seq: 0,
            unacked: VecDeque::new(),
            srtt: fs,
            expected: 0,
            held: BTreeMap::new(),
            inbox: Vec::new(),
            ack_due: false,
            resent: 0,
            sent: 0,
            delivered: 0,
            squeeze: Squeeze::new(0),
        }
    }

    pub fn write(&mut self, octets: &[u8]) {
        let line = self.squeeze.write(octets);
        self.outbox.extend(line);
    }

    pub fn read(&mut self) -> Vec<u8> {
        let line = std::mem::take(&mut self.inbox);
        self.squeeze.read(line)
    }

    /// The far end's word on compression.
    fn on_squeeze(&mut self, body: &[u8]) {
        let ready = self.squeeze.hear(body);
        self.outbox.extend(ready);
    }

    /// Octets written and not yet acknowledged by the far end.
    pub fn pending(&self) -> usize {
        self.squeeze.held() + self.outbox.len() + self.unacked.iter().filter(|s| !s.acked).map(|s| s.body.len() - 4).sum::<usize>()
    }

    /// The round trip as last measured, in seconds.
    pub fn round_trip(&self) -> f64 {
        self.srtt / self.fs
    }

    /// The next frame worth sending, if there is one: an acknowledgement
    /// that is owed, a frame that needs sending again, or new data.
    fn next_frame(&mut self, now: u64, chunk: usize) -> Option<(u8, Vec<u8>)> {
        if self.ack_due {
            self.ack_due = false;
            let mut body = self.expected.to_le_bytes().to_vec();
            if let Some((&last, _)) = self.held.last_key_value() {
                let span = last.wrapping_sub(self.expected) as usize;
                let mut map = vec![0u8; span.div_ceil(8).min(WINDOW / 8)];
                for &seq in self.held.keys() {
                    let i = seq.wrapping_sub(self.expected) as usize - 1;
                    if i / 8 < map.len() {
                        map[i / 8] |= 1 << (i % 8);
                    }
                }
                body.extend_from_slice(&map);
            }
            return Some((ACK, body));
        }
        if let Some(body) = self.squeeze.say(now, self.fs) {
            return Some((SQUEEZE, body));
        }
        // Twice the round trip and a little, or at once if the far end has
        // been seen to have a later frame without this one.
        let patience = (2.0 * self.srtt + 0.05 * self.fs) as u64;
        let quick = self.srtt as u64;
        for sent in &mut self.unacked {
            let waited = now.saturating_sub(sent.last);
            if !sent.acked && (waited > patience || (sent.overtaken && waited > quick)) {
                sent.last = now;
                sent.sends += 1;
                sent.overtaken = false;
                self.resent += 1;
                return Some((DATA, sent.body.clone()));
            }
        }
        if self.outbox.is_empty() || self.unacked.len() >= WINDOW {
            return None;
        }
        let take = self.outbox.len().min(chunk).min(CHUNK);
        let mut body = self.next_seq.to_le_bytes().to_vec();
        body.extend(self.outbox.drain(..take));
        self.sent += take as u64;
        self.unacked.push_back(Sent {
            seq: self.next_seq,
            body: body.clone(),
            first: now,
            last: now,
            sends: 1,
            acked: false,
            overtaken: false,
        });
        self.next_seq = self.next_seq.wrapping_add(1);
        Some((DATA, body))
    }

    fn on_data(&mut self, body: &[u8]) {
        if body.len() < 4 {
            return;
        }
        self.ack_due = true;
        let seq = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
        let ahead = seq.wrapping_sub(self.expected);
        if ahead as usize >= WINDOW {
            // Behind what has been delivered, or absurdly far in front.
            return;
        }
        self.held.entry(seq).or_insert_with(|| body[4..].to_vec());
        while let Some(piece) = self.held.remove(&self.expected) {
            self.delivered += piece.len() as u64;
            self.inbox.extend_from_slice(&piece);
            self.expected = self.expected.wrapping_add(1);
        }
    }

    fn on_ack(&mut self, now: u64, body: &[u8]) {
        if body.len() < 4 {
            return;
        }
        let expected = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
        let map = &body[4..];
        let mut highest: Option<u32> = None;
        for sent in &mut self.unacked {
            let behind = expected.wrapping_sub(sent.seq);
            let has = if behind != 0 && behind < 1 << 31 {
                true
            } else {
                let i = sent.seq.wrapping_sub(expected) as usize;
                i >= 1 && (i - 1) / 8 < map.len() && map[(i - 1) / 8] >> ((i - 1) % 8) & 1 != 0
            };
            if has && !sent.acked {
                sent.acked = true;
                if sent.sends == 1 {
                    let rtt = now.saturating_sub(sent.first) as f64;
                    self.srtt += (rtt - self.srtt) / 8.0;
                }
            }
            if has {
                highest = Some(sent.seq);
            }
        }
        if let Some(highest) = highest {
            for sent in &mut self.unacked {
                if !sent.acked && highest.wrapping_sub(sent.seq) < 1 << 31 {
                    sent.overtaken = true;
                }
            }
        }
        while self.unacked.front().is_some_and(|s| s.acked) {
            self.unacked.pop_front();
        }
    }
}

/// What a channel has seen go by.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    /// Blocks of octets that arrived.
    pub blocks: u64,
    /// Blocks that could not be read at all.
    pub lost: u64,
    /// Codewords in the blocks that arrived, and how many were beyond repair.
    pub words: u64,
    pub failed: u64,
    /// Octets the code put right.
    pub corrected: u64,
    /// Tables this end has asked the far end to send with.
    pub proposals: u64,
    /// Times this end gave up a table it could read nothing with and asked
    /// for the starting table.
    pub resets: u64,
}

/// One line each way: a transmitter, a receiver, and the tables between
/// them.
#[derive(Debug)]
pub struct Channel<T, R> {
    pub tx: T,
    pub rx: R,
    packer: Packer,
    unpacker: Unpacker,
    next_mark: u8,
    /// The table the far end has been asked to send with, until it does.
    offered: Option<(u8, Table)>,
    lost_run: usize,
    trouble: u32,
    /// Codewords since this end last weighed its table, how many of them
    /// failed, and when it weighed.
    words_lately: u64,
    failed_lately: u64,
    weighed_at: u64,
    /// Since when nearly every codeword has been beyond repair, if they are.
    starved_since: Option<u64>,
    /// The far end is to be asked for the starting table until it sends it.
    wants_reset: bool,
    /// Samples since a whole frame last arrived.
    silent_for: u64,
    /// When a table was last proposed, so that asking again waits to see
    /// what the last one did.
    proposed_at: u64,
    pub tally: Tally,
    /// What has arrived in the second being measured: the sum of squares,
    /// the largest, how many at full scale, and how many samples.
    heard: (f64, f64, u32, u32),
    /// The next sample as the converter delivered it, where what is fed to
    /// the receiver has had something done to it first.
    raw: Option<f64>,
    /// What this end heard in the last whole second, and whether the far
    /// end has still to be told.
    pub here: Option<Report>,
    report_owed: bool,
    /// What the far end last said it hears, which is this end's own signal.
    pub there: Option<Report>,
    /// Decibels this end sends below its made-for level, because the far
    /// end said it was too loud; and when that last changed.
    pub trim_db: f64,
    trimmed_at: u64,
    /// The least it is ever trimmed by: see [`Self::trim_at_least`].
    least_trim_db: f64,
    /// The level is not this end's to change: see [`Self::level_is_fixed`].
    level_fixed: bool,
    /// The far end is to be told the level changed until it has been.
    level_owed: bool,
    /// Tables that arrived on this channel for others: the channel, the
    /// mark and the table.
    foreign: Vec<(u8, u8, Table)>,
}

/// A table is too high when one codeword in this many fails.
const FAILED_ONE_IN: u64 = 25;

impl<T: Sender, R: Receiver> Channel<T, R> {
    pub fn new(tx: T, rx: R) -> Self {
        Self::numbered(tx, rx, 0)
    }

    /// A channel that is one of several in the same lead.
    fn numbered(tx: T, rx: R, number: u32) -> Self {
        Self {
            tx,
            rx,
            packer: Packer::seeded(number.wrapping_mul(0x9e37_79b9)),
            unpacker: Unpacker::new(),
            next_mark: 1,
            offered: None,
            lost_run: 0,
            trouble: 0,
            words_lately: 0,
            failed_lately: 0,
            weighed_at: 0,
            starved_since: None,
            wants_reset: false,
            silent_for: 0,
            proposed_at: 0,
            tally: Tally::default(),
            heard: (0.0, 0.0, 0, 0),
            raw: None,
            here: None,
            report_owed: false,
            there: None,
            trim_db: 0.0,
            trimmed_at: 0,
            least_trim_db: 0.0,
            level_fixed: false,
            level_owed: false,
            foreign: Vec::new(),
        }
    }

    /// Listen with another receiver from here on: the far end is about to
    /// send something else, a slower version of the modulation say. What was
    /// known of the line was known of the old signal, and goes with it.
    pub fn listen_with(&mut self, rx: R) {
        self.rx = rx;
        self.unpacker = Unpacker::new();
        self.offered = None;
        self.lost_run = 0;
        self.trouble = 0;
        self.starved_since = None;
        self.wants_reset = false;
        self.silent_for = 0;
    }

    /// Send with another transmitter from here on, at the level this
    /// channel had been brought down to. It starts on the starting table,
    /// as any does; the frames in hand go with it.
    pub fn send_with(&mut self, mut tx: T) {
        tx.trim(self.trim_db);
        self.tx = tx;
    }

    /// Start the channel again with a new transmitter and a new receiver,
    /// at the level it had. Nothing measured or agreed is kept. Nor are the
    /// frames in hand: they were made up for a table that carried a
    /// thousand times what the starting table does, and the tables that the
    /// line now waits on would wait behind the end of one of them. What they
    /// held of the stream is sent again by the retransmission.
    pub fn start_again(&mut self, tx: T, rx: R) {
        self.send_with(tx);
        self.listen_with(rx);
        self.packer.start_again();
    }

    /// Whether both directions of this channel are running on tables made
    /// to measure: the far end is sending with the one this end asked for,
    /// and this end with one the far end asked for.
    pub fn loaded(&self) -> bool {
        self.hears_loaded() && self.sends_loaded()
    }

    /// The far end is sending on this channel with the table this end asked
    /// for. A channel can be loaded one way and not the other: a stereo
    /// cable one way and a single microphone back is two channels there and
    /// one here.
    pub fn hears_loaded(&self) -> bool {
        self.offered.as_ref().is_some_and(|(mark, _)| self.rx.id() == Some(*mark))
    }

    /// This end is sending on this channel with a table the far end asked
    /// for.
    pub fn sends_loaded(&self) -> bool {
        self.tx.id() != 0
    }

    /// The table this end has asked the far end to send with on this
    /// channel and has not yet seen it use, as a frame for another channel
    /// to carry.
    ///
    /// Only once it has gone two seconds unanswered down its own channel. A
    /// channel that works both ways answers in a fraction of that, and a
    /// table that also went round by another channel can arrive after a
    /// later one has: marks are few and are used again, so a late copy
    /// under a mark since given to another table had the far end sending
    /// with one table what this end was reading with another.
    fn offer_for(&self, number: u8, now: u64, fs: f64) -> Option<Vec<u8>> {
        if now.saturating_sub(self.proposed_at) < (2.0 * fs) as u64 {
            return None;
        }
        let (mark, table) = self.offered.as_ref().filter(|(mark, _)| self.rx.id() != Some(*mark))?;
        let mut body = vec![number, *mark];
        body.extend_from_slice(&table.encode());
        Some(body)
    }

    /// The table the far end has been asked for and is not yet using.
    pub fn waiting_for(&self) -> Option<u8> {
        self.offered.as_ref().map(|(mark, _)| *mark).filter(|&mark| self.rx.id() != Some(mark))
    }

    /// One sample in, and everything that follows from it.
    fn hear(&mut self, input: f64, arq: &mut Arq, now: u64, fs: f64) {
        // What arrives, as it arrives: before anything is made of it, and
        // before a canceller in front has taken this end's own echo out. It
        // is the converter that runs out of room, and what the converter
        // has to hold is everything on the line. Measured after cancelling,
        // two ends on one pair of wires each saw only the other, well inside
        // full scale, while the two together were flat against the stops.
        let line = self.raw.take().unwrap_or(input);
        let size = line.abs();
        self.heard.0 += line * line;
        self.heard.1 = self.heard.1.max(size);
        self.heard.2 += u32::from(size >= FULL_SCALE);
        self.heard.3 += 1;
        if self.heard.3 >= fs as u32 {
            let (squares, peak, clipped, count) = std::mem::replace(&mut self.heard, (0.0, 0.0, 0, 0));
            let db = |x: f64| (20.0 * x.max(1e-7).log10()).clamp(-127.5, 0.0);
            let health = self.rx.health();
            self.here = Some(Report {
                level_db: db((squares / f64::from(count)).sqrt()),
                peak_db: db(peak),
                clipped,
                snr_db: if health.steady { health.snr_db.max(0.0) } else { 0.0 },
                trim_db: self.trim_db,
            });
            self.report_owed = true;
        }
        self.rx.feed(input);
        if let Some(table) = self.rx.proposal() {
            // Never the mark now arriving. Marks are few and are used
            // again, and a table offered under the mark in use takes the
            // place of the table in use: this end then reads with the new
            // one what the far end still sends with the old, and the far
            // end, sending under that mark already, ignores the offer.
            let after = |mark: u8| if mark + 1 >= MARKS { 1 } else { mark + 1 };
            let mark = if self.rx.id() == Some(self.next_mark) { after(self.next_mark) } else { self.next_mark };
            self.next_mark = after(mark);
            self.rx.expect(mark, table.clone());
            self.offered = Some((mark, table));
            self.proposed_at = now;
            self.tally.proposals += 1;
        }
        while let Some(arrived) = self.rx.take() {
            match arrived {
                Arrived::Octets { line, layout, erased } => {
                    let report = self.unpacker.take(&line, &layout, erased.as_deref());
                    self.tally.blocks += 1;
                    self.tally.words += report.words as u64;
                    self.tally.failed += report.failed as u64;
                    self.tally.corrected += report.corrected as u64;
                    self.words_lately += report.words as u64;
                    self.failed_lately += report.failed as u64;
                    self.lost_run = 0;
                    self.trouble = if report.failed > 0 { self.trouble + 4 } else { self.trouble.saturating_sub(1) };
                    if report.failed * 4 >= report.words * 3 {
                        self.starved_since.get_or_insert(now);
                    } else {
                        self.starved_since = None;
                    }
                }
                Arrived::Lost => {
                    self.tally.lost += 1;
                    self.lost_run += 1;
                    self.unpacker.lost();
                }
            }
        }
        // Three bad blocks close together on a table of this end's own
        // choosing means it chose too high. Two seconds between changes of
        // mind, so that the last change has been heard before the next.
        let own = self.offered.as_ref().is_some_and(|(mark, _)| self.rx.id() == Some(*mark));
        // A far end that is heard says what it hears once a second, so a
        // channel on which no frame has arrived for this long is not being
        // read, whatever its codewords say. And with a table that has no
        // check octets they say nothing: there is no codeword to fail, and
        // a block of noise seldom looks enough like a frame to fail as one.
        // A call sat for good on a table of twenty bits a symbol that its
        // line bore ten of. Nor does the table have to be one this end still
        // has on offer: a table taken up late, after this end had given it
        // up, was read by nobody and mended by nothing.
        self.silent_for += 1;
        let unread = self.rx.id().is_some_and(|id| id != 0) && self.silent_for > (2.5 * fs) as u64;
        if unread {
            self.tally.resets += 1;
            self.silent_for = 0;
            self.starved_since = None;
            self.trouble = 0;
            self.offered = None;
            self.wants_reset = true;
            self.tx.reset();
            self.rx.remeasure(if own { 3.0 } else { 0.0 });
        } else if own && self.starved_since.is_some_and(|since| now - since > fs as u64) {
            // A second of nothing readable. The table was far too high, not
            // a little, and the far end may be as deaf as this one: start
            // again from the starting table, both ways.
            self.tally.resets += 1;
            self.starved_since = None;
            self.trouble = 0;
            self.offered = None;
            self.wants_reset = true;
            self.tx.reset();
            self.rx.remeasure(3.0);
        } else if self.trouble >= 12 && own && now - self.proposed_at.max(self.weighed_at) > (2.0 * fs) as u64 {
            // A step down is half a bit a symbol, which is three parts in
            // a hundred of what a wide line carries. A line with a burst
            // of noise now and then loses fewer codewords than that, the
            // link sends them again, and a lower table would lose nearly
            // as many: one codeword in twenty-five is where a step down
            // begins to pay.
            let many = self.failed_lately * FAILED_ONE_IN >= self.words_lately;
            self.trouble = 0;
            self.words_lately = 0;
            self.failed_lately = 0;
            self.weighed_at = now;
            if many {
                self.rx.back_off(1.5);
            }
        }
        if self.rx.id() == Some(0) {
            self.wants_reset = false;
        }
        while let Some((kind, body)) = self.unpacker.pop() {
            self.silent_for = 0;
            match kind {
                TABLE => {
                    if let Some((&mark, rest)) = body.split_first()
                        && (1..MARKS).contains(&mark)
                        && mark != self.tx.id()
                        && let Some(table) = Table::decode(rest)
                    {
                        self.tx.adopt(mark, table);
                    }
                }
                TABLE_FOR => {
                    if let Some((&[channel, mark], rest)) = body.split_first_chunk::<2>()
                        && (1..MARKS).contains(&mark)
                        && let Some(table) = Table::decode(rest)
                    {
                        self.foreign.push((channel, mark, table));
                    }
                }
                RESET => {
                    if self.tx.id() != 0 {
                        self.tx.reset();
                    }
                }
                REPORT => {
                    if let Some(report) = Report::decode(&body) {
                        self.there = Some(report);
                        self.mind_the_level(report, now, fs);
                    }
                }
                LEVEL => {
                    // The far end sends at another level from here on, and
                    // every figure this end has for the line was measured
                    // at the old one.
                    self.rx.remeasure(0.0);
                    self.offered = None;
                }
                DATA => arq.on_data(&body),
                ACK => arq.on_ack(now, &body),
                SQUEEZE => arq.on_squeeze(&body),
                _ => {}
            }
        }
    }

    /// Act on what the far end says it hears.
    ///
    /// A signal that reaches the far converter's stops is the one fault no
    /// table can load around: the tops of the waveform are simply gone, on
    /// every carrier at once. So when the far end reports samples at full
    /// scale, or peaks within a decibel of it, this end sends lower, by
    /// enough to put the peaks at [`PEAK_AIM_DB`]. If it later hears that
    /// the peaks are far down and it is still trimmed, some comes back off.
    /// It never sends above the level it was made for, since that level is
    /// already as much as its own converter has room for.
    ///
    /// A change of level moves everything the far receiver has learned, so
    /// each one starts the line again from the starting table and tells
    /// the far end to measure afresh; and they are kept three seconds
    /// apart, so the report acted on is of the level now being sent.
    /// Leave the level alone whatever the far end reports. For a line whose
    /// samples are the data: full scale is then a value like any other, and
    /// a far end that reports hearing it is not reporting a fault.
    pub fn level_is_fixed(&mut self, fixed: bool) {
        self.level_fixed = fixed;
    }

    /// Send this many decibels below the made-for level at the least,
    /// whatever room the far end reports; and at that from now, if it was
    /// sending higher.
    ///
    /// For one pair of wires. What the far end hears there is both ends
    /// together, and what it reports is its own converter. That says
    /// nothing of this end's: two signals at the level one is made for do
    /// not fit in one converter, or in one mixer. On a sound card shared by
    /// two ends each end was told there was room and took back the 6 dB the
    /// call had started it down by. The two together then reached full scale
    /// where they were added, a few times a second, for 20 ms to 60 ms at a
    /// time, and a line good for 68 dB read 25 dB through each of those.
    pub fn trim_at_least(&mut self, db: f64) {
        self.least_trim_db = db.max(0.0);
        if self.trim_db < self.least_trim_db {
            self.trim_db = self.least_trim_db;
            self.tx.trim(self.trim_db);
        }
    }

    fn mind_the_level(&mut self, report: Report, now: u64, fs: f64) {
        if self.level_fixed {
            return;
        }
        if now.saturating_sub(self.trimmed_at) < (3.0 * fs) as u64 && self.trimmed_at != 0 {
            return;
        }
        let change = if report.clipped > 0 || report.peak_db > -1.0 {
            // A clipped peak reads as full scale however far over it was,
            // so the more of them there are the further down to go.
            let over = if report.clipped > 100 { 9.0 } else { 3.0 };
            (report.peak_db - PEAK_AIM_DB).max(0.0) + if report.clipped > 0 { over } else { 0.0 }
        } else if self.trim_db > 0.0 && report.peak_db < PEAK_LOW_DB && report.level_db > -60.0 {
            // (Not when what it hears is nothing at all: an end keeping
            // silent for the far end's turn would be told there was room.)
            -(PEAK_AIM_DB - 2.0 - report.peak_db).min(self.trim_db)
        } else {
            0.0
        };
        let trim = (self.trim_db + change).clamp(self.least_trim_db, MOST_TRIM_DB);
        // Half a decibel is as fine as a report says anything.
        if (trim - self.trim_db).abs() < 0.5 {
            return;
        }
        self.trim_db = trim;
        self.trimmed_at = now.max(1);
        self.tx.trim(trim);
        self.tx.reset();
        self.level_owed = true;
    }

    /// One sample out. `others` are tables the far end has been asked for
    /// on other channels and is not yet using, for this channel to carry.
    fn speak(&mut self, arq: &mut Arq, now: u64, others: &[Vec<u8>]) -> f64 {
        if let Some(layout) = self.tx.wants() {
            if !self.packer.urgent_waiting() {
                // A table goes back down the channel it is for, and that is
                // the one way it cannot arrive if the channel only works one
                // way: two channels of cable out, one microphone back. So it
                // goes down every other channel as well, and whichever of
                // them the far end can hear delivers it.
                for body in others {
                    self.packer.push_urgent(TABLE_FOR, body);
                }
                if self.lost_run >= 2 || self.wants_reset {
                    self.packer.push_urgent(RESET, &[]);
                } else if let Some((mark, table)) = &self.offered
                    && self.rx.id() != Some(*mark)
                {
                    let mut body = vec![*mark];
                    body.extend_from_slice(&table.encode());
                    self.packer.push_urgent(TABLE, &body);
                }
                // The change of level is told on the starting table, which
                // is what the far end can read whatever the level did.
                if self.level_owed && self.tx.id() == 0 {
                    self.level_owed = false;
                    self.packer.push_urgent(LEVEL, &[]);
                }
                if self.report_owed
                    && let Some(report) = self.here
                {
                    self.report_owed = false;
                    self.packer.push_urgent(REPORT, &Report { trim_db: self.trim_db, ..report }.encode());
                }
            }
            let room = layout.payload();
            let chunk = room.saturating_sub(16).clamp(32, CHUNK);
            // The stream goes only down a channel that is alive. A lead with
            // one channel connected is a perfectly good line, and the other
            // channel's transmitter would otherwise take its share of the
            // frames and send them to nobody. This end cannot see whether
            // the far end hears it; it can see whether it hears the far
            // end on the same channel, and a channel is usually a wire each
            // way. Or the far end has asked for a table on it, which it
            // could only have measured by hearing it.
            let live = self.rx.health().locked || self.sends_loaded();
            while live && self.packer.backlog() < room {
                match arq.next_frame(now, chunk) {
                    Some((kind @ (ACK | SQUEEZE), body)) => self.packer.push_urgent(kind, &body),
                    Some((kind, body)) => self.packer.push(kind, &body),
                    None => break,
                }
            }
            let line = self.packer.fill(&layout);
            self.tx.give(line);
        }
        self.tx.next_sample()
    }
}

/// A V.ARC end: one octet stream over one channel or several.
#[derive(Debug)]
pub struct Station<T, R> {
    pub channels: Vec<Channel<T, R>>,
    pub arq: Arq,
    fs: f64,
    now: u64,
}

impl<T: Sender, R: Receiver> Station<T, R> {
    /// [`Channel::level_is_fixed`] for every channel.
    pub fn level_is_fixed(&mut self, fixed: bool) {
        for channel in &mut self.channels {
            channel.level_is_fixed(fixed);
        }
    }

    /// An end with a channel for each transmitter and receiver given.
    pub fn new(fs: f64, pairs: Vec<(T, R)>) -> Self {
        Self {
            channels: pairs.into_iter().zip(0..).map(|((tx, rx), c)| Channel::numbered(tx, rx, c)).collect(),
            arq: Arq::new(fs),
            fs,
            now: 0,
        }
    }

    /// One sample of every channel in, one of every channel out.
    pub fn step(&mut self, input: &[f64], output: &mut [f64]) {
        self.hear(input);
        self.speak(output);
    }

    /// Tables that came in on one channel for another go to the one they
    /// are for.
    fn deliver(&mut self) {
        for from in 0..self.channels.len() {
            for (to, mark, table) in std::mem::take(&mut self.channels[from].foreign) {
                if let Some(channel) = self.channels.get_mut(usize::from(to))
                    && mark != channel.tx.id()
                {
                    channel.tx.adopt(mark, table);
                }
            }
        }
    }

    /// One sample of every channel in and none out: for an end whose two
    /// directions run at different rates, as they do when it hears on one
    /// sound device and sends on another. Time is counted here, in samples
    /// heard.
    pub fn hear(&mut self, input: &[f64]) {
        self.now += 1;
        for (channel, &x) in self.channels.iter_mut().zip(input) {
            channel.hear(x, &mut self.arq, self.now, self.fs);
        }
        if self.channels.iter().any(|c| !c.foreign.is_empty()) {
            self.deliver();
        }
    }

    /// The next frame as the converter delivered it, for an end that hands
    /// [`Self::hear`] something else: the line with its own echo taken
    /// out. What the far end is told about levels is measured on this.
    pub fn line(&mut self, raw: &[f64]) {
        for (channel, &x) in self.channels.iter_mut().zip(raw) {
            channel.raw = Some(x);
        }
    }

    /// One sample of every channel out; the other half of [`Self::hear`].
    pub fn speak(&mut self, output: &mut [f64]) {
        for (i, y) in output.iter_mut().enumerate().take(self.channels.len()) {
            // Only when a block is about to be filled, which is seldom.
            let others: Vec<Vec<u8>> = if self.channels.len() > 1 && self.channels[i].tx.wants().is_some() {
                (0..self.channels.len())
                    .filter(|&j| j != i)
                    .filter_map(|j| self.channels[j].offer_for(j as u8, self.now, self.fs))
                    .collect()
            } else {
                Vec::new()
            };
            *y = self.channels[i].speak(&mut self.arq, self.now, &others);
        }
    }

    /// The methods this end will compress the stream with if the far end
    /// has them too, as [`crate::squeeze`]'s bits. None unless this is
    /// called.
    pub fn compress(&mut self, can: u8) {
        self.arq.squeeze.offer(can);
    }

    /// Octets for the far end.
    pub fn write(&mut self, octets: &[u8]) {
        self.arq.write(octets);
    }

    /// Octets from the far end, in the order they were written there.
    pub fn read(&mut self) -> Vec<u8> {
        self.arq.read()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dmt::{self, Plan};
    use crate::interp::Interp;

    struct Noise(u64);
    impl Noise {
        fn uniform(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        }
        fn gaussian(&mut self) -> f64 {
            (-2.0 * self.uniform().ln()).sqrt() * (std::f64::consts::TAU * self.uniform()).cos()
        }
    }

    /// A wire one way: a clock that disagrees, noise, and a switch to cut it.
    pub(super) struct Wire {
        clock: Interp,
        noise: Noise,
        sigma: f64,
        pub(super) cut: bool,
        /// What the line multiplies by, before a converter that stops at
        /// full scale.
        pub(super) gain: f64,
        pending: VecDeque<f64>,
    }

    impl Wire {
        fn new(seed: u64, snr_db: f64, ppm: f64) -> Self {
            let mut clock = Interp::new();
            clock.adjust_step(ppm * 1e-6);
            Self {
                clock,
                noise: Noise(seed),
                sigma: dmt::LEVEL * 10f64.powf(-snr_db / 20.0),
                cut: false,
                gain: 1.0,
                // A real far end samples at its own rate and never runs
                // short. Here both ends are stepped together, so the wire
                // starts with enough in hand that a slow clock does not
                // empty it before the test is over.
                pending: VecDeque::from(vec![0.0; 256]),
            }
        }

        /// A sample in at one end; a sample out at the other, the far end's
        /// clock being what it is.
        fn carry(&mut self, x: f64) -> f64 {
            let x = if self.cut { 0.0 } else { x };
            let (pending, noise, sigma, gain) = (&mut self.pending, &mut self.noise, self.sigma, self.gain);
            self.clock.feed(x, |y| pending.push_back((y * gain + sigma * noise.gaussian()).clamp(-1.0, 1.0)));
            self.pending.pop_front().expect("the wire ran dry: the test is too long for its slack")
        }
    }

    pub(super) type End = Station<dmt::Tx, dmt::Rx>;

    fn end(channels: usize) -> End {
        let plan = Plan::for_rate(48_000.0);
        Station::new(48_000.0, (0..channels).map(|_| (dmt::Tx::new(plan.clone()), dmt::Rx::new(plan.clone()))).collect())
    }

    pub(super) fn stream(seed: usize, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 131 + seed * 17 + (i >> 5) * 3 + (i >> 11)) as u8).collect()
    }

    pub(super) struct Pair {
        pub(super) a: End,
        pub(super) b: End,
        /// Wires from A to B and from B to A, one of each a channel.
        pub(super) there: Vec<Wire>,
        pub(super) back: Vec<Wire>,
        from_a: Vec<f64>,
        from_b: Vec<f64>,
        pub(super) at_a: Vec<u8>,
        pub(super) at_b: Vec<u8>,
    }

    impl Pair {
        pub(super) fn new(channels: usize, snr_db: &[f64], ppm: f64) -> Self {
            Self {
                a: end(channels),
                b: end(channels),
                there: (0..channels).map(|c| Wire::new(11 + c as u64, snr_db[c], ppm)).collect(),
                back: (0..channels).map(|c| Wire::new(23 + c as u64, snr_db[c], -ppm)).collect(),
                from_a: vec![0.0; channels],
                from_b: vec![0.0; channels],
                at_a: Vec::new(),
                at_b: Vec::new(),
            }
        }

        pub(super) fn run(&mut self, seconds: f64) {
            let channels = self.there.len();
            let mut to_a = vec![0.0; channels];
            let mut to_b = vec![0.0; channels];
            for _ in 0..(seconds * 48_000.0) as usize {
                for c in 0..channels {
                    to_b[c] = self.there[c].carry(self.from_a[c]);
                    to_a[c] = self.back[c].carry(self.from_b[c]);
                }
                self.a.step(&to_a, &mut self.from_a);
                self.b.step(&to_b, &mut self.from_b);
                self.at_a.extend(self.a.read());
                self.at_b.extend(self.b.read());
            }
        }
    }

    #[test]
    fn two_ends_load_each_others_lines_and_carry_a_stream_each_way() {
        let mut pair = Pair::new(1, &[50.0], 40.0);
        let (to_b, to_a) = (stream(1, 400_000), stream(2, 150_000));
        pair.a.write(&to_b);
        pair.b.write(&to_a);
        pair.run(25.0);
        assert_eq!(pair.at_b.len(), to_b.len());
        assert!(pair.at_b == to_b);
        assert!(pair.at_a == to_a);
        for end in [&pair.a, &pair.b] {
            let channel = &end.channels[0];
            assert_eq!(channel.tally.proposals, 1);
            assert_eq!(channel.tx.id(), 1);
            assert_eq!(channel.waiting_for(), None);
            assert_eq!(channel.tally.failed, 0);
        }
        assert!(pair.a.arq.round_trip() < 0.3, "{} s", pair.a.arq.round_trip());
    }

    #[test]
    fn a_cut_in_the_line_costs_time_and_no_octets() {
        let mut pair = Pair::new(1, &[45.0], -25.0);
        let to_b = stream(3, 300_000);
        pair.a.write(&to_b);
        pair.run(8.0);
        // A fifth of a second of nothing: several whole blocks gone.
        pair.there[0].cut = true;
        pair.run(0.2);
        pair.there[0].cut = false;
        pair.run(20.0);
        assert!(pair.at_b == to_b, "{} of {} octets", pair.at_b.len(), to_b.len());
        assert!(pair.a.arq.resent > 0);
    }

    #[test]
    fn a_stereo_pair_is_two_lines_each_loaded_for_itself() {
        let mut pair = Pair::new(2, &[60.0, 35.0], 15.0);
        let to_b = stream(4, 600_000);
        pair.a.write(&to_b);
        pair.run(20.0);
        assert!(pair.at_b == to_b, "{} of {} octets", pair.at_b.len(), to_b.len());
        let plan = Plan::for_rate(48_000.0);
        let rate = |c: usize| plan.net(pair.a.channels[c].tx.table());
        assert!(rate(0) > 1.5 * rate(1), "{} and {}", rate(0), rate(1));
    }

    #[test]
    fn an_end_that_starts_again_is_sent_the_starting_table_and_recovers() {
        let mut pair = Pair::new(1, &[50.0], 0.0);
        pair.run(6.0);
        assert_eq!(pair.a.channels[0].tx.id(), 1);
        // B is switched off and on. A is still sending with a table the new
        // B has never seen.
        pair.b = end(1);
        pair.at_b.clear();
        let to_b = stream(5, 100_000);
        pair.a.write(&to_b);
        pair.run(15.0);
        assert!(pair.at_b == to_b, "{} of {} octets", pair.at_b.len(), to_b.len());
        assert!(pair.b.channels[0].tally.lost > 0);
    }

    #[test]
    fn a_table_chosen_too_high_is_chosen_again_lower() {
        let mut pair = Pair::new(1, &[45.0], 0.0);
        pair.run(6.0);
        let plan = Plan::for_rate(48_000.0);
        let before = plan.net(pair.a.channels[0].tx.table());
        // The line gets six decibels noisier than it was when measured.
        pair.there[0].sigma *= 2.0;
        let to_b = stream(6, 200_000);
        pair.a.write(&to_b);
        pair.run(30.0);
        let after = plan.net(pair.a.channels[0].tx.table());
        assert!(after < before, "{before} then {after}");
        assert!(pair.b.channels[0].tally.proposals > 1);
        assert!(pair.at_b == to_b, "{} of {} octets", pair.at_b.len(), to_b.len());
    }
}

#[cfg(test)]
mod reports {
    use super::tests::*;
    use super::*;

    #[test]
    fn each_end_is_told_what_the_other_hears() {
        let mut pair = Pair::new(1, &[45.0], 20.0);
        pair.run(8.0);
        let said = pair.a.channels[0].there.expect("a report from the far end");
        let heard = pair.b.channels[0].here.expect("a second measured");
        // To the half decibel a report is sent in, and a second apart.
        assert!((said.level_db - heard.level_db).abs() < 1.0, "{said:?} against {heard:?}");
        assert!((said.snr_db - 45.0).abs() < 2.0, "{said:?}");
        // The level it was sent at, near enough: -16 dBFS.
        assert!((said.level_db + 16.0).abs() < 1.0, "{said:?}");
        assert!(said.peak_db < -2.0 && said.peak_db > -10.0, "{said:?}");
        assert_eq!(said.clipped, 0);
        // Nothing wrong, so nothing changed.
        assert_eq!(pair.a.channels[0].trim_db, 0.0);
        assert_eq!(pair.b.channels[0].trim_db, 0.0);
        assert_eq!(pair.b.channels[0].tally.proposals, 1);
    }

    #[test]
    fn an_end_that_is_deafening_the_other_turns_itself_down() {
        // Twenty decibels of gain on the way to B, into a converter that
        // stops at full scale: most of every symbol is flat against it.
        let mut pair = Pair::new(1, &[50.0], 0.0);
        pair.there[0].gain = 10.0;
        let to_b = stream(4, 200_000);
        pair.a.write(&to_b);
        pair.run(40.0);
        let trim = pair.a.channels[0].trim_db;
        assert!((18.0..34.0).contains(&trim), "trimmed {trim} dB");
        let now = pair.b.channels[0].here.expect("a second measured");
        assert_eq!(now.clipped, 0, "{now:?}");
        assert!(now.peak_db < -1.0 && now.peak_db > -16.0, "{now:?}");
        // And the far end knows it is being sent to more quietly.
        assert_eq!(pair.a.channels[0].there.map(|r| r.clipped), Some(0));
        assert_eq!(pair.b.channels[0].there.map(|r| r.trim_db), Some(trim));
        assert_eq!(pair.a.channels[0].there.map(|r| r.trim_db), Some(0.0));
        assert!(pair.at_b == to_b, "{} of {} octets", pair.at_b.len(), to_b.len());
        // The way back was never touched.
        assert_eq!(pair.b.channels[0].trim_db, 0.0);
    }

    /// Two channels of cable one way and one microphone back: the second
    /// channel is heard by B and not by A. B's table for it cannot go back
    /// down the channel it is for, so it goes down the other, and A loads
    /// both of the channels it sends on.
    #[test]
    fn a_channel_that_works_one_way_is_loaded_that_way() {
        let mut pair = Pair::new(2, &[50.0, 50.0], 0.0);
        pair.back[1].cut = true;
        let to_b = stream(8, 600_000);
        pair.a.write(&to_b);
        pair.run(20.0);
        // Both of A's transmitters are on tables B asked for.
        assert!(pair.a.channels[0].sends_loaded() && pair.a.channels[1].sends_loaded());
        assert!(pair.b.channels[1].hears_loaded());
        // And neither end thinks the dead way is alive.
        assert!(!pair.a.channels[1].hears_loaded() && !pair.b.channels[1].sends_loaded());
        assert!(!pair.a.channels[1].loaded());
        // The stream went down both.
        assert!(pair.at_b == to_b, "{} of {} octets", pair.at_b.len(), to_b.len());
        assert!(pair.b.channels[1].tally.blocks > 100, "{:?}", pair.b.channels[1].tally);
    }

    #[test]
    fn a_report_survives_its_eight_octets() {
        let report = Report { level_db: -23.5, peak_db: -11.0, clipped: 312, snr_db: 54.3, trim_db: 6.5 };
        assert_eq!(Report::decode(&report.encode()), Some(report));
        assert_eq!(report.encode().len(), 8);
        assert_eq!(Report::decode(&[2, 0, 0, 0, 0, 0, 0, 0]), None);
    }
}

#[cfg(test)]
mod crosstalk {
    use super::*;
    use crate::dmt::{self, Plan};

    type End = Station<dmt::Tx, dmt::Rx>;

    fn stream(seed: usize, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 131 + seed * 17 + (i >> 5) * 3 + (i >> 11)) as u8).collect()
    }

    /// Two ends on one stereo lead, one sending on each channel, with a
    /// little of each channel leaking into the other: what a loop test on a
    /// real sound card is.
    fn leaky(coloured: bool, seconds: f64) -> (End, End, Vec<u8>, Vec<u8>) {
        let plan = Plan::for_rate(48_000.0);
        let end = |tx: u8, rx: u8| {
            Station::new(
                48_000.0,
                vec![(dmt::Tx::new(plan.clone().coloured(tx)), dmt::Rx::new(plan.clone().coloured(rx)))],
            )
        };
        let (mut a, mut b) = if coloured { (end(0, 1), end(1, 0)) } else { (end(0, 0), end(0, 0)) };
        let sent = stream(9, 150_000);
        a.write(&sent);
        let leak = 10f64.powf(-45.0 / 20.0);
        let (mut from_a, mut from_b) = ([0.0], [0.0]);
        let mut got = Vec::new();
        for _ in 0..(seconds * 48_000.0) as usize {
            let (left, right) = (from_a[0] + leak * from_b[0], from_b[0] + leak * from_a[0]);
            a.step(&[right], &mut from_a);
            b.step(&[left], &mut from_b);
            got.extend(b.read());
        }
        (a, b, sent, got)
    }

    #[test]
    fn a_leak_from_the_other_channel_is_measured_when_the_lines_are_told_apart() {
        let (a, b, sent, got) = leaky(true, 14.0);
        assert!(got == sent, "{} of {} octets", got.len(), sent.len());
        assert_eq!(b.channels[0].tally.proposals, 1);
        assert_eq!(b.channels[0].tally.failed, 0);
        let snr = b.channels[0].rx.health().snr_db;
        assert!((snr - 45.0).abs() < 2.0, "measured {snr:.1} dB against a leak 45 dB down");
        assert_eq!(a.channels[0].tx.id(), 1);
    }

    #[test]
    fn a_leak_is_measured_even_when_the_lines_are_not_told_apart() {
        // Two ends with the same known points once measured a perfect line
        // here, since what leaked across was a faint copy of what each was
        // expecting; loaded it to the limit; and could then read nothing,
        // either way. The starting table now puts data on nearly every
        // carrier while the line is measured, and the two ends' data
        // differs, so the leak is noise from the first symbol.
        let (a, b, sent, got) = leaky(false, 14.0);
        assert!(got == sent, "{} of {} octets", got.len(), sent.len());
        assert_eq!(b.channels[0].tally.proposals, 1);
        assert_eq!(b.channels[0].tally.failed, 0);
        let snr = b.channels[0].rx.health().snr_db;
        assert!((snr - 45.0).abs() < 2.0, "measured {snr:.1} dB against a leak 45 dB down");
        assert_ne!(a.channels[0].tx.id(), 0);
    }
}
