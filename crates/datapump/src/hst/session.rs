//! One end of an HST call: the two channels, HDLC, MNP and the handover.
//!
//! What it follows from the Courier's firmware:
//!
//! - The answering end holds the forward channel at the start and the caller
//!   the back channel, and the caller is the MNP originator: it sends the
//!   link request, on the back channel.
//! - The link request carries USR's parameter 0xC0. Once both ends have
//!   agreed, the forward channel is retrained at the fastest rate both allow
//!   (the firmware's connect at 8FBB:1C70 does the same: idle, then the
//!   agreed rate, then the forward transmitter).
//! - The end on the back channel asks for the forward channel with an
//!   attention of code 0x1R, R the rate code. The holder acknowledges, and
//!   once that acknowledgement has gone it drops the forward carrier and
//!   moves to the back channel; the requester, on the acknowledgement,
//!   drops the back channel and trains the forward one (firmware events 0x73
//!   and 0x76).
//!
//! What is this implementation's own: when to ask (a backlog over a
//! threshold, with a minimum time between handovers), starting the forward
//! channel at 7200 before the rates are agreed, how long the holder keeps the
//! forward channel while it has data of its own, and a watchdog that settles
//! the ends back into opposite roles if a handover is half lost.

use std::collections::VecDeque;

use ec::hdlc::{Decoder, Encoder, Fcs};
use ec::mnp::{self, Event as MnpEvent, HstParam, Link, Lr, Role, Timing};

use super::{BackRate, BackRx, BackTx, ForwardRx, ForwardTx, Rate, rate_code, rate_from_code};

/// Which end of the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Answered: holds the forward channel first; MNP responder.
    Answerer,
    /// Called: holds the back channel first; MNP originator.
    Caller,
}

/// Which channel this end transmits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holding {
    Forward,
    Back,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Forward rates this end allows; the fastest both allow is used.
    pub rates: &'static [Rate],
    pub back: BackRate,
    /// Octets waiting to go before the back-channel end asks for the forward
    /// channel.
    pub turnaround_backlog: usize,
    /// Least time between handovers, in milliseconds.
    pub min_hold_ms: u32,
    /// Let the receiving end move the forward rate down and up with the
    /// line, as the Courier's online fallback does.
    pub fallback: bool,
    /// Offer MNP class 5 compression in the link request (parameter 9, as
    /// the Courier's firmware builds it); it runs if the far end offers it
    /// too.
    pub mnp5: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            rates: &[Rate::R7200, Rate::R9600, Rate::R12000, Rate::R14400],
            back: BackRate::B450,
            turnaround_backlog: 256,
            min_hold_ms: 3000,
            fallback: true,
            mnp5: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// MNP is up; the forward channel will run at this rate.
    Connected { rate: Rate, back: BackRate },
    /// This end now transmits on this channel.
    Holding(Holding),
    /// The forward channel is retraining at this rate.
    Rate(Rate),
    Disconnected,
}

/// The rate the forward channel trains at before the rates are agreed.
const OPENING_RATE: Rate = Rate::R7200;
/// No carrier from the far end for this long, outside a handover, and the
/// roles are put back: the answerer takes the forward channel, the caller
/// the back.
const WATCHDOG_MS: u32 = 5000;
/// No carrier from the far end for this long, once the link is up, and the
/// call is over: long enough for the watchdog to put the roles back and the
/// far end to train again, which a far end that is still there always does.
const CARRIER_LOST_MS: u32 = 12_000;
/// After the last frame before a handover has left the transmitter, how long
/// to keep the carrier up so the far receiver's filters and trellis decoder
/// give it all up.
const DRAIN_MS: u32 = 120;
/// After a training, how long the forward receiver's figures are left to
/// settle before the fallback reads them.
const SETTLE_MS: u32 = 1000;
/// How long a rate change asked for goes unacknowledged before the asker
/// takes it as done.
const ASSUME_MS: u32 = 2500;

/// The signal to noise each forward rate works at, in dB: the figures the
/// V.17 tests run each rate at, 3 dB above where an ideal decoder reaches an
/// error rate of 1e-5.
fn working_snr(rate: Rate) -> f64 {
    match rate {
        Rate::R16800 => 30.0,
        Rate::R14400 => 27.0,
        Rate::R12000 => 24.0,
        Rate::R9600 => 21.0,
        Rate::R7200 => 18.0,
    }
}

/// The same for the back channel, whose filters are slower.
const BACK_DRAIN_MS: u32 = 250;
/// How long the requester stays quiet between dropping the back channel and
/// starting the forward training, so the far end is off the forward channel
/// and listening before segment 1 begins: the far end's drain, and margin.
const TAKE_DELAY_MS: u32 = 400;
/// How long this end keeps the forward channel, from the end of its training,
/// while it has data for it and the far end asks for it. A handover takes
/// nearly 2 s, so shorter turns carry little (issue 189).
const KEEP_MS: u32 = 4000;
/// How long a request for the forward channel holds back this end's data: the
/// back channel stops as soon as the request is acknowledged, in the middle of
/// a frame if need be.
const TURN_WAIT_MS: u32 = 3000;
/// How long a rate the far end did not train at, though asked to, is not asked
/// for again.
const CEILING_MS: u32 = 60_000;
/// Bits kept queued in a transmitter.
const QUEUE_BITS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    None,
    /// The far end asked for the forward channel; give it up once the
    /// acknowledgement has gone, and then this many milliseconds more for
    /// the far receiver's pipeline to empty.
    GiveUp(Rate, Option<u32>),
    /// Our request was acknowledged: the back channel is down, and the
    /// forward channel starts after this many milliseconds more.
    Take(Rate, u32),
    /// The far end asked for a new forward rate: retrain at it once the
    /// acknowledgement has gone, and the far pipeline has emptied.
    Retrain(Rate, Option<u32>),
    /// The back channel is to change speed once what is queued has gone,
    /// and the far receiver's filters have given it up.
    Slow(BackRate, Option<u32>),
}

/// One end of an HST call.
#[derive(Debug)]
pub struct Session {
    fs: f64,
    side: Side,
    cfg: Config,
    link: Link,
    holding: Holding,
    rate: Rate,
    back: BackRate,
    ftx: ForwardTx,
    frx: ForwardRx,
    btx: BackTx,
    /// Both back-channel speeds are listened for at once, each through its
    /// own frame decoder, so a change of speed needs no coordination on the
    /// receiving side.
    brx: [BackRx; 2],
    bdec: [Decoder; 2],
    enc: Encoder,
    dec: Decoder,
    pending: Pending,
    events: VecDeque<Event>,
    samples_per_tick: usize,
    samples: usize,
    since_switch_ms: u32,
    quiet_ms: u32,
    /// Since the far end's carrier was last heard, not reset by the
    /// watchdog; and whether the call has been given up for that.
    deaf_ms: u32,
    lost: bool,
    /// The rates both ends allow, as a mask of rate codes.
    agreed_rates: u8,
    /// Since the forward receiver last went into data, in milliseconds, and
    /// since a rate change was asked for.
    in_data_ms: u32,
    asked_ms: u32,
    /// The retraining asked for that this end listens for already, though
    /// the far end has not acknowledged it.
    followed: Option<u8>,
    /// Since this end's forward training ended, and since it asked for the
    /// forward channel.
    kept_ms: u32,
    turn_ms: u32,
    /// The fastest rate the far end has shown it will train at, below one
    /// asked for, and how much longer that is believed.
    ceiling: Option<(Rate, u32)>,
}

fn rate_mask(rates: &[Rate]) -> u8 {
    rates.iter().fold(0, |m, &r| m | 1 << rate_code(r))
}

impl Session {
    pub fn new(fs: f64, side: Side, cfg: Config) -> Self {
        let ours = Lr {
            class: 3,
            window: 8,
            max_data: 64,
            optimize: 3,
            compression: if cfg.mnp5 { mnp::COMPRESSION_MNP5 } else { 0 },
            hst: Some(HstParam {
                flags: HstParam::HST | if cfg.back == BackRate::B300 { HstParam::BACK_300 } else { 0 },
                rates: rate_mask(cfg.rates),
            }),
        };
        let role = if side == Side::Caller { Role::Originator } else { Role::Responder };
        let mut link = Link::new(role, ours);
        // Long enough to cover a forward training and a handover.
        link.set_timing(Timing { retransmit_ms: 3000, retries: 15, ..Timing::default() });
        link.connect();
        let mut s = Self {
            fs,
            side,
            cfg,
            link,
            holding: Holding::Back,
            rate: OPENING_RATE,
            // The link request goes at 450 whatever is wanted; 300 is agreed
            // in it.
            back: BackRate::B450,
            ftx: ForwardTx::new(fs),
            frx: ForwardRx::new(fs),
            btx: BackTx::new(fs),
            brx: [BackRx::with_rate(fs, BackRate::B450), BackRx::with_rate(fs, BackRate::B300)],
            bdec: [Decoder::new(Fcs::Bits16), Decoder::new(Fcs::Bits16)],
            enc: Encoder::new(Fcs::Bits16),
            dec: Decoder::new(Fcs::Bits16),
            pending: Pending::None,
            events: VecDeque::new(),
            samples_per_tick: (fs / 100.0).round() as usize,
            samples: 0,
            since_switch_ms: 0,
            quiet_ms: 0,
            deaf_ms: 0,
            lost: false,
            agreed_rates: rate_mask(cfg.rates),
            in_data_ms: 0,
            asked_ms: 0,
            followed: None,
            kept_ms: 0,
            turn_ms: 0,
            ceiling: None,
        };
        let first = if side == Side::Answerer { Holding::Forward } else { Holding::Back };
        s.take(first);
        s
    }

    pub fn side(&self) -> Side {
        self.side
    }

    pub fn holding(&self) -> Holding {
        self.holding
    }

    pub fn rate(&self) -> Rate {
        self.rate
    }

    /// The back channel's speed.
    pub fn back_rate(&self) -> BackRate {
        self.back
    }

    /// Whether the far end's carrier is being heard on the channel this end
    /// listens to.
    pub fn hearing(&self) -> bool {
        match self.holding {
            Holding::Forward => self.brx.iter().any(BackRx::carrier),
            Holding::Back => self.frx.carrier(),
        }
    }

    /// The back-channel receiver for the far end's speed: the one with a
    /// carrier, and the agreed speed's when both or neither have one.
    fn back_listener(&self) -> &BackRx {
        let agreed = usize::from(self.back == BackRate::B300);
        if self.brx[agreed].carrier() {
            &self.brx[agreed]
        } else {
            self.brx.iter().find(|rx| rx.carrier()).unwrap_or(&self.brx[agreed])
        }
    }

    /// The last point the receiver this end listens with made, for a
    /// constellation scope. The forward channel gives its equalised symbol;
    /// the back channel, which is differential, gives the turn from one
    /// symbol to the next.
    pub fn constellation_point(&self) -> Option<(f64, f64)> {
        match self.holding {
            Holding::Forward => self.back_listener().turn(),
            Holding::Back => self.frx.making_symbols().then(|| self.frx.constellation_point()),
        }
    }

    /// How many points that receiver decides between.
    pub fn points(&self) -> usize {
        match self.holding {
            Holding::Forward => 8,
            Holding::Back => self.frx.rate().points(),
        }
    }

    /// How far out those points reach, in the units of
    /// [`Self::constellation_point`].
    pub fn constellation_peak(&self) -> f64 {
        match self.holding {
            Holding::Forward => 1.0,
            Holding::Back => self.frx.constellation_peak(),
        }
    }

    /// Signal to noise of the channel this end listens to, in dB.
    pub fn snr_db(&self) -> f64 {
        match self.holding {
            Holding::Forward => self.back_listener().snr_db(),
            Holding::Back => self.frx.snr_db(),
        }
    }

    /// Whether the forward channel is training, or a handover or rate change
    /// is under way: what a Courier blinks its MR lamp for.
    pub fn training(&self) -> bool {
        self.pending != Pending::None
            || match self.holding {
                Holding::Forward => !self.ftx.trained(),
                Holding::Back => !self.frx.in_data(),
            }
    }

    pub fn is_connected(&self) -> bool {
        self.link.is_connected()
    }

    /// Whether MNP class 5 compression runs on the link.
    pub fn compressing(&self) -> bool {
        self.link.compressing()
    }

    /// Octets queued to send and not yet acknowledged.
    pub fn backlog(&self) -> usize {
        self.link.backlog()
    }

    /// Data frames this end has had to send again.
    pub fn retransmitted(&self) -> u64 {
        self.link.retransmitted()
    }

    pub fn send(&mut self, data: &[u8]) {
        self.link.send_data(data);
    }

    pub fn read(&mut self) -> Vec<u8> {
        self.link.read()
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// Ask for a retraining of the forward channel at its rate, with
    /// attention 0x2R. The holder retrains once the attention is
    /// acknowledged, from whichever end it was asked.
    pub fn request_retrain(&mut self) {
        if self.link.is_connected() && self.pending == Pending::None {
            self.asked_ms = 0;
            self.link.attention(0x20 | rate_code(self.rate));
        }
    }

    pub fn hang_up(&mut self) {
        self.link.disconnect(mnp::reason::USER);
    }

    /// Start transmitting on `which`, and listening on the other.
    fn take(&mut self, which: Holding) {
        self.holding = which;
        // USR's short data frames go on the back channel (see `ec::mnp`).
        self.link.set_short_frames(which == Holding::Back);
        // The back channel stops in the middle of a frame, and one lost
        // frame has the far end refuse all that follow it. The forward
        // channel has room to send them all again.
        self.link.channel_changed(which == Holding::Forward);
        self.kept_ms = 0;
        self.enc = Encoder::new(Fcs::Bits16);
        self.dec = Decoder::new(Fcs::Bits16);
        match which {
            Holding::Forward => {
                self.btx.stop();
                self.ftx.start(self.rate);
                for (rx, dec) in self.brx.iter_mut().zip(&mut self.bdec) {
                    rx.restart();
                    *dec = Decoder::new(Fcs::Bits16);
                }
            }
            Holding::Back => {
                self.ftx.abort();
                self.btx.start(self.back);
                if self.link.is_connected() {
                    self.frx.expect(self.rate);
                } else {
                    self.frx.open();
                }
            }
        }
        self.since_switch_ms = 0;
        self.quiet_ms = 0;
        self.events.push_back(Event::Holding(which));
    }

    /// Retrain the forward channel at a rate, new or the same, from
    /// whichever end.
    fn retrain(&mut self, rate: Rate) {
        self.events.push_back(Event::Rate(rate));
        self.rate = rate;
        match self.holding {
            Holding::Forward => {
                self.enc = Encoder::new(Fcs::Bits16);
                self.ftx.start(rate);
            }
            Holding::Back => {
                self.dec = Decoder::new(Fcs::Bits16);
                self.frx.expect(rate);
            }
        }
    }

    fn trained(&self) -> bool {
        match self.holding {
            Holding::Forward => self.ftx.trained(),
            Holding::Back => self.btx.trained(),
        }
    }

    /// Whether this end has just asked for the forward channel.
    fn awaiting_turn(&self) -> bool {
        self.holding == Holding::Back
            && self.turn_ms < TURN_WAIT_MS
            && self.link.attention_pending().is_some_and(|code| code & 0xF0 == 0x10)
    }

    fn queued_bits(&self) -> usize {
        match self.holding {
            Holding::Forward => self.ftx.pending_bits(),
            Holding::Back => self.btx.pending_bits(),
        }
    }

    fn top_up(&mut self) {
        if !self.trained() || self.queued_bits() >= QUEUE_BITS {
            return;
        }
        if self.enc.is_empty() {
            if self.pending == Pending::None && self.awaiting_turn() {
                match self.link.poll_control() {
                    Some(f) => self.enc.frame(&f),
                    None => self.enc.idle(1),
                }
            } else if self.pending == Pending::None {
                match self.link.poll_transmit() {
                    Some(f) => self.enc.frame(&f),
                    None => self.enc.idle(1),
                }
            } else {
                // A handover is waiting: control frames only, and once they
                // are gone let the queue run dry.
                match self.link.poll_control() {
                    Some(f) => self.enc.frame(&f),
                    None => return,
                }
            }
        }
        let bits: Vec<bool> = std::iter::from_fn(|| self.enc.next_bit()).take(QUEUE_BITS).collect();
        match self.holding {
            Holding::Forward => self.ftx.push_bits(&bits),
            Holding::Back => self.btx.push_bits(&bits),
        }
    }

    pub fn next_sample(&mut self) -> f64 {
        self.top_up();
        match self.holding {
            Holding::Forward => self.ftx.next_sample(),
            Holding::Back => self.btx.next_sample(),
        }
    }

    pub fn feed(&mut self, sample: f64) {
        self.frx.feed(sample);
        for rx in &mut self.brx {
            rx.feed(sample);
        }
        match self.holding {
            Holding::Forward => {
                for (rx, dec) in self.brx.iter_mut().zip(&mut self.bdec) {
                    for bit in rx.take_bits() {
                        if let Some(Ok(frame)) = dec.feed(bit) {
                            self.link.receive(&frame);
                        }
                    }
                }
            }
            Holding::Back => {
                let bits = self.frx.take_bits();
                for rx in &mut self.brx {
                    rx.take_bits();
                }
                if self.frx.in_data() {
                    // The far end chose the opening rate, and may train at
                    // a slower rate than it was asked for.
                    let rate = self.frx.rate();
                    if rate != self.rate && self.link.is_connected() {
                        self.ceiling = (rate.bits() < self.rate.bits()).then_some((rate, CEILING_MS));
                        self.events.push_back(Event::Rate(rate));
                    }
                    self.rate = rate;
                    for bit in bits {
                        if let Some(Ok(frame)) = self.dec.feed(bit) {
                            self.link.receive(&frame);
                        }
                    }
                }
            }
        }
        self.samples += 1;
        if self.samples >= self.samples_per_tick {
            self.samples = 0;
            self.tick(10);
        }
    }

    fn tick(&mut self, ms: u32) {
        self.link.tick(ms);
        self.turn_ms = self.turn_ms.saturating_add(ms);
        self.ceiling = self.ceiling.and_then(|(rate, left)| (left > ms).then(|| (rate, left - ms)));
        if self.holding == Holding::Forward && self.ftx.trained() {
            self.kept_ms = self.kept_ms.saturating_add(ms);
        }
        self.link.keep_turn(self.holding == Holding::Forward && self.kept_ms < KEEP_MS && self.link.backlog() > 0);
        self.since_switch_ms = self.since_switch_ms.saturating_add(ms);
        while let Some(e) = self.link.poll_event() {
            self.on_link(e);
        }
        // A handover waiting on its acknowledgement going out.
        if let Pending::GiveUp(rate, drain) = self.pending {
            match drain {
                None if self.enc.is_empty() && self.queued_bits() == 0 => {
                    self.pending = Pending::GiveUp(rate, Some(DRAIN_MS));
                }
                Some(left) if left <= ms => {
                    self.pending = Pending::None;
                    self.rate = rate;
                    self.take(Holding::Back);
                }
                Some(left) => self.pending = Pending::GiveUp(rate, Some(left - ms)),
                None => {}
            }
        }
        if let Pending::Retrain(rate, drain) = self.pending {
            match drain {
                None if self.enc.is_empty() && self.queued_bits() == 0 => {
                    self.pending = Pending::Retrain(rate, Some(DRAIN_MS));
                }
                Some(left) if left <= ms => {
                    self.pending = Pending::None;
                    self.retrain(rate);
                }
                Some(left) => self.pending = Pending::Retrain(rate, Some(left - ms)),
                None => {}
            }
        }
        if let Pending::Slow(back, drain) = self.pending {
            match drain {
                None if self.enc.is_empty() && self.queued_bits() == 0 => {
                    self.pending = Pending::Slow(back, Some(BACK_DRAIN_MS));
                }
                Some(left) if left <= ms => {
                    self.pending = Pending::None;
                    self.btx.start(back);
                }
                Some(left) => self.pending = Pending::Slow(back, Some(left - ms)),
                None => {}
            }
        }
        if let Pending::Take(rate, left) = self.pending {
            if left <= ms {
                self.pending = Pending::None;
                self.rate = rate;
                self.take(Holding::Forward);
            } else {
                self.pending = Pending::Take(rate, left - ms);
            }
        }
        // Ask for the forward channel when there is a backlog.
        if self.link.is_connected()
            && self.holding == Holding::Back
            && self.pending == Pending::None
            && self.link.attention_pending().is_none()
            && self.since_switch_ms >= self.cfg.min_hold_ms
            && self.link.backlog() > self.cfg.turnaround_backlog
        {
            self.turn_ms = 0;
            self.link.attention(0x10 | rate_code(self.rate));
        }
        self.fallback(ms);
        // The watchdog.
        let hearing = match self.holding {
            Holding::Forward => self.brx.iter().any(BackRx::carrier),
            Holding::Back => self.frx.carrier(),
        };
        self.quiet_ms = if hearing { 0 } else { self.quiet_ms.saturating_add(ms) };
        self.deaf_ms = if hearing || !self.link.is_connected() { 0 } else { self.deaf_ms.saturating_add(ms) };
        if self.deaf_ms >= CARRIER_LOST_MS && !self.lost {
            self.lost = true;
            self.events.push_back(Event::Disconnected);
        }
        if self.quiet_ms >= WATCHDOG_MS && self.pending == Pending::None {
            let should = if self.side == Side::Answerer { Holding::Forward } else { Holding::Back };
            if self.holding != should {
                self.take(should);
            } else {
                self.quiet_ms = 0;
            }
        }
    }

    /// The receiving end's half of the online fallback: watch the forward
    /// channel's signal to noise and ask for the rate it will carry.
    fn fallback(&mut self, ms: u32) {
        if !self.cfg.fallback || self.holding != Holding::Back || !self.link.is_connected() {
            return;
        }
        // Not while a handover or retraining is under way: the receiver can
        // stay in data a moment after the far carrier has gone, and its
        // figures then are of nothing (issue 84). An attention asked here
        // would go out after the handover, to a far end that waits for a
        // training at its rate.
        if self.pending != Pending::None {
            self.in_data_ms = 0;
            return;
        }
        if !self.frx.in_data() {
            self.in_data_ms = 0;
            return;
        }
        self.in_data_ms = self.in_data_ms.saturating_add(ms);
        // An attention for a rate that is not acknowledged in time is
        // assumed to have been acted on: the far end retrains on receiving
        // it, and its acknowledgement may then be at the rate we are not
        // yet listening for.
        if let Some(code) = self.link.attention_pending() {
            self.asked_ms = self.asked_ms.saturating_add(ms);
            // A far end that trains as a Courier does may train before its
            // acknowledgement is read. Its training breaks off the data.
            if code & 0xF0 == 0x20
                && self.frx.heard_hst()
                && self.frx.is_lost()
                && let Some(rate) = rate_from_code(code & 0x0F)
            {
                self.followed = Some(code);
                self.retrain(rate);
                self.in_data_ms = 0;
                return;
            }
            if self.asked_ms >= ASSUME_MS
                && let Some(rate) = rate_from_code(code & 0x0F)
                && (code & 0xF0 == 0x20 || (code & 0xF0 == 0x30 && rate != self.rate))
            {
                self.asked_ms = 0;
                self.retrain(rate);
                self.in_data_ms = 0;
            }
            return;
        }
        // Give the loops a second to settle after a training.
        if self.in_data_ms < SETTLE_MS {
            return;
        }
        let snr = self.frx.snr_db();
        let allowed = |r: Rate| self.agreed_rates & (1 << rate_code(r)) != 0;
        let ladder = [Rate::R7200, Rate::R9600, Rate::R12000, Rate::R14400, Rate::R16800];
        let here = ladder.iter().position(|&r| r == self.rate).unwrap_or(0);
        let lowest = ladder.iter().copied().find(|&r| allowed(r)).unwrap_or(Rate::R7200);
        if self.rate == lowest && snr < working_snr(lowest) - 6.0 {
            // Nowhere slower to go and the receiver has lost the line:
            // retrain at the same rate so it can lock on again.
            self.asked_ms = 0;
            self.link.attention(0x20 | rate_code(self.rate));
            return;
        }
        let target = if snr < working_snr(self.rate) - 2.0 {
            // Down as far as the line needs, at once.
            ladder[..here].iter().rev().copied().find(|&r| allowed(r) && working_snr(r) - 1.0 <= snr).or_else(|| ladder.first().copied())
        } else {
            // Up one step, when the line has room for it.
            let known = |r: Rate| self.ceiling.is_none_or(|(most, _)| r.bits() <= most.bits());
            ladder.get(here + 1).copied().filter(|&r| allowed(r) && known(r) && snr > working_snr(r) + 1.0)
        };
        if let Some(rate) = target
            && rate != self.rate {
                self.asked_ms = 0;
                // A far end that trains as a Courier does answers 0x3R by
                // changing the bits a symbol carries with no training, which
                // this receiver cannot follow. 0x2R has it train at the rate.
                let action = if self.frx.heard_hst() { 0x20 } else { 0x30 };
                self.link.attention(action | rate_code(rate));
            }
    }

    fn on_link(&mut self, e: MnpEvent) {
        match e {
            MnpEvent::Connected(agreed) => {
                if let Some(h) = agreed.hst {
                    self.agreed_rates = h.rates;
                }
                let best = agreed.hst.and_then(|h| h.best_rate()).and_then(rate_from_code).unwrap_or(OPENING_RATE);
                if let Some(h) = agreed.hst {
                    let back = if h.flags & HstParam::BACK_300 != 0 { BackRate::B300 } else { self.cfg.back };
                    if back != self.back {
                        self.back = back;
                        if self.holding == Holding::Back {
                            // After the confirmation has gone: see Pending.
                            self.pending = Pending::Slow(back, None);
                        }
                    }
                }
                // A far end that trains as a Courier does trains again once the
                // rates are agreed, at the opening rate too.
                if best != self.rate || (self.holding == Holding::Back && self.frx.heard_hst()) {
                    self.retrain(best);
                }
                self.events.push_back(Event::Connected { rate: best, back: self.back });
            }
            MnpEvent::Attention(code) if code & 0xF0 == 0x10 && self.holding == Holding::Forward => {
                let rate = rate_from_code(code & 0x0F).unwrap_or(self.rate);
                self.pending = Pending::GiveUp(rate, None);
            }
            MnpEvent::Attention(code) if code & 0xF0 == 0x30 && self.holding == Holding::Forward => {
                if let Some(rate) = rate_from_code(code & 0x0F)
                    && rate != self.rate && self.pending == Pending::None {
                        self.pending = Pending::Retrain(rate, None);
                    }
            }
            // The far end asks for a retraining at a rate, maybe the same.
            MnpEvent::Attention(code) if code & 0xF0 == 0x20 && self.holding == Holding::Forward => {
                if let Some(rate) = rate_from_code(code & 0x0F)
                    && self.pending == Pending::None {
                        self.pending = Pending::Retrain(rate, None);
                    }
            }
            // The holder tells us it retrains at a rate: listen for it.
            MnpEvent::Attention(code) if matches!(code & 0xF0, 0x20 | 0x30) && self.holding == Holding::Back => {
                if let Some(rate) = rate_from_code(code & 0x0F)
                    && self.pending == Pending::None {
                        self.retrain(rate);
                        self.in_data_ms = 0;
                    }
            }
            MnpEvent::AttentionAcked(code) if code & 0xF0 == 0x30 && self.holding == Holding::Back => {
                if let Some(rate) = rate_from_code(code & 0x0F)
                    && rate != self.rate {
                        self.retrain(rate);
                        self.in_data_ms = 0;
                    }
            }
            // The acknowledgement of a retraining followed already.
            MnpEvent::AttentionAcked(code) if self.followed.take() == Some(code) && self.holding == Holding::Back => {}
            MnpEvent::AttentionAcked(code) if code & 0xF0 == 0x20 && self.holding == Holding::Back => {
                if let Some(rate) = rate_from_code(code & 0x0F) {
                    self.retrain(rate);
                    self.in_data_ms = 0;
                }
            }
            // Our own attention for a rate, acknowledged now that we hold the
            // forward channel (it was asked before a handover or the
            // watchdog): the far end waits for a training at that rate, so
            // give it one (issue 84).
            MnpEvent::AttentionAcked(code) if matches!(code & 0xF0, 0x20 | 0x30) && self.holding == Holding::Forward => {
                if let Some(rate) = rate_from_code(code & 0x0F)
                    && self.pending == Pending::None {
                        self.pending = Pending::Retrain(rate, None);
                    }
            }
            MnpEvent::AttentionAcked(code) if code & 0xF0 == 0x10 && self.holding == Holding::Back => {
                let rate = rate_from_code(code & 0x0F).unwrap_or(self.rate);
                self.btx.stop();
                self.pending = Pending::Take(rate, TAKE_DELAY_MS);
            }
            MnpEvent::Disconnected { .. } => self.events.push_back(Event::Disconnected),
            _ => {}
        }
    }

    /// Sample rate this session runs at.
    pub fn sample_rate(&self) -> f64 {
        self.fs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 16_000.0;

    /// Two ends on a two-wire line with loss, hybrid echo and noise, as in
    /// `tests/hst_session.rs`.
    struct Line {
        answerer: Session,
        caller: Session,
        seed: u64,
        noise: f64,
        a_out: f64,
        c_out: f64,
        at_caller: Vec<u8>,
        answerer_events: Vec<Event>,
        caller_events: Vec<Event>,
    }

    impl Line {
        fn new() -> Self {
            Self {
                answerer: Session::new(FS, Side::Answerer, Config::default()),
                caller: Session::new(FS, Side::Caller, Config::default()),
                seed: 0xCA11 | 1,
                noise: 0.006,
                a_out: 0.0,
                c_out: 0.0,
                at_caller: Vec::new(),
                answerer_events: Vec::new(),
                caller_events: Vec::new(),
            }
        }

        fn unit(&mut self) -> f64 {
            let mut x = self.seed;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.seed = x;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
        }

        fn gaussian(&mut self) -> f64 {
            let u1 = self.unit().max(1e-18);
            (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * self.unit()).cos()
        }

        /// One sample each way.
        fn step(&mut self) {
            let to_caller = 0.3 * self.a_out + 0.5 * self.c_out + self.noise * self.gaussian();
            let to_answerer = 0.3 * self.c_out + 0.5 * self.a_out + self.noise * self.gaussian();
            self.caller.feed(to_caller);
            self.answerer.feed(to_answerer);
            self.a_out = self.answerer.next_sample();
            self.c_out = self.caller.next_sample();
        }

        /// Run for `seconds`; `watch` sees both ends after each sample.
        fn run(&mut self, seconds: f64, watch: &mut dyn FnMut(&Self)) {
            for _ in 0..(seconds * FS) as usize {
                self.step();
                watch(self);
            }
            self.at_caller.extend(self.caller.read());
            self.answerer.read();
            self.answerer_events.extend(std::iter::from_fn(|| self.answerer.poll_event()));
            self.caller_events.extend(std::iter::from_fn(|| self.caller.poll_event()));
        }

        fn run_until(&mut self, limit: f64, done: &dyn Fn(&Self) -> bool) -> bool {
            let mut t = 0.0;
            while t < limit {
                self.run(0.5, &mut |_| {});
                t += 0.5;
                if done(self) {
                    return true;
                }
            }
            false
        }

        fn connect(&mut self) {
            assert!(self.run_until(10.0, &|l| l.answerer.is_connected() && l.caller.is_connected()), "no connection");
            // The agreed rate trained, and the minimum hold run out.
            self.run(4.0, &mut |_| {});
        }
    }

    fn bytes(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 56) as u8
            })
            .collect()
    }

    /// Issue 84, part 1: while an end waits to take the forward channel, its
    /// receiver can still be in data on the far carrier as it goes, and the
    /// fallback must not ask for a rate off that.
    #[test]
    fn no_rate_is_asked_while_taking_the_forward_channel() {
        let mut line = Line::new();
        // Noise the agreed 14 400 cannot carry, so the fallback is busy.
        line.noise = 0.035;
        line.connect();
        let mut asked_in_take = Vec::new();
        let mut takes = 0;
        for round in 0..3u64 {
            // Upload: the caller takes the forward channel.
            line.caller.send(&bytes(round + 1, 3000));
            let mut was_take = false;
            for _ in 0..40 {
                line.run(0.5, &mut |l| {
                    if let Pending::Take(..) = l.caller.pending {
                        if !was_take {
                            takes += 1;
                        }
                        was_take = true;
                        if let Some(code) = l.caller.link.attention_pending()
                            && code & 0xF0 == 0x30
                            && !asked_in_take.contains(&code)
                        {
                            asked_in_take.push(code);
                        }
                    } else {
                        was_take = false;
                    }
                });
                if line.caller.backlog() == 0 && line.caller.holding() == Holding::Forward {
                    break;
                }
            }
            // Download: the answerer takes it back.
            line.answerer.send(&bytes(round + 9, 3000));
            line.run_until(20.0, &|l| l.answerer.backlog() == 0 && l.answerer.holding() == Holding::Forward);
        }
        println!("takes {takes}; rate asked in a take: {asked_in_take:x?}; caller events {:?}", line.caller_events);
        assert!(takes >= 2, "the caller took the forward channel only {takes} times");
        assert!(asked_in_take.is_empty(), "rate asked while taking the forward channel: {asked_in_take:x?}");
    }

    /// Issue 84, part 1, the other half: an attention for a rate that is
    /// acknowledged while this end holds the forward channel is carried
    /// out, so the far end, which follows it, is not left waiting.
    #[test]
    fn a_rate_acknowledged_while_holding_forward_is_trained() {
        let mut line = Line::new();
        line.connect();
        assert_eq!(line.answerer.holding(), Holding::Forward);
        assert_eq!(line.answerer.rate(), Rate::R14400);
        line.answerer.link.attention(0x30 | rate_code(Rate::R12000));
        let both = line.run_until(10.0, &|l| l.answerer.rate() == Rate::R12000 && l.caller.rate() == Rate::R12000);
        println!("answerer events {:?}; caller events {:?}", line.answerer_events, line.caller_events);
        assert!(both, "rates {:?} / {:?}", line.answerer.rate(), line.caller.rate());
        let file = bytes(4, 4000);
        line.answerer.send(&file);
        assert!(line.run_until(20.0, &|l| l.at_caller.len() >= 4000), "no data after the retraining");
        assert!(line.at_caller == file);
    }

    /// Issue 84, part 2: attention 0x2R retrains the forward channel at the
    /// rate, whichever end asks for it.
    #[test]
    fn a_retrain_is_carried_out_whichever_end_asks() {
        for asker in [Side::Caller, Side::Answerer] {
            let mut line = Line::new();
            line.connect();
            let rate = line.answerer.rate();
            let (a0, c0) = (line.answerer_events.len(), line.caller_events.len());
            match asker {
                Side::Caller => line.caller.request_retrain(),
                Side::Answerer => line.answerer.request_retrain(),
            }
            let retrained = line.run_until(10.0, &|l| {
                l.answerer_events[a0..].contains(&Event::Rate(rate)) && l.caller_events[c0..].contains(&Event::Rate(rate))
            });
            println!("{asker:?} asked: answerer {:?}; caller {:?}", &line.answerer_events[a0..], &line.caller_events[c0..]);
            assert!(retrained, "{asker:?} asked and the forward channel did not retrain");
            assert_eq!((line.answerer.rate(), line.caller.rate()), (rate, rate));
            let file = bytes(6, 4000);
            line.answerer.send(&file);
            assert!(line.run_until(20.0, &|l| l.at_caller.len() >= 4000), "{asker:?}: no data after the retraining");
            assert!(line.at_caller == file, "{asker:?}: data corrupted");
        }
    }
}
