//! A V.91 modem from the end of phase 1 (8.1) on, one codeword in and one out
//! at the network's 8000 Hz.
//!
//! ```text
//! this end  silence Ez INFO ... INFO' [J] [PHIL] Eu|Em DIL SCR CP ... CP' Es B1 data
//! far end   silence Ez INFO ... INFO' [J] [PHIL] Eu|Em DIL SCR CP ... CP' Es B1 data
//! ```
//!
//! The two ends do the same thing (8.2.1 is "Call and answer modem"), so one
//! type serves both. Each end asks in INFO for the DIL it wants to learn the
//! route from: the default one of Table 5 (bit 26 = 0), or one of its own,
//! which it then describes in J. Each sends the far end the DIL the far end
//! asked for, reads the one it asked for itself, and from that tells the far
//! end in CP which codewords to send it.
//!
//! Every symbol before the DIL, and SCR, CP and Es after it, carries one bit
//! as the sign of Ucode 66. INFO, Eu and Ez are not scrambled; J, PHIL, Em,
//! SCR, CP and Es are, with GPC (6.3.1). All of them but Ez are
//! differentially encoded. The receiver reads octets and not amplitudes, so
//! it needs no equaliser and no clock: the route is digital, and the DIL
//! tells it what the route does to each codeword.
//!
//! Frame alignment starts at the end of Eu or Em: "The first symbol
//! transmitted after Eu is defined to be transmitted in data frame interval
//! 0. The modem shall keep frame alignment from this point on" (7.4, 7.7).
//! Every sequence after it is a whole number of frames long, so B1 and data
//! start on interval 0 too.

use std::collections::VecDeque;

use super::{
    CONTROL_BITS, CONTROL_EVERY, Control, Cp, CpFinder, INFO_BITS, Info, K_RANGE, MOST_DRN, S, TRANSPARENT_DRN, U66,
    default_dil, descriptor_finder, drn_for, j_bits, k_for,
};
use crate::v32::{Mode, Scrambler};
use crate::v90::encoder::{Decoder, Encoder, Frame, Mapping};
use crate::v90::modulus::{self, Constellation};
use crate::v90::sequences::{Descriptor, DescriptorFinder, Mask};
use crate::v90::sign::Redundancy;
use crate::v90::ucode::{self, Law};
use crate::v90::{INTERVALS, POWER_LIMITS, dil};

/// Symbols a second (6.2).
const BAUD: f64 = 8000.0;

/// Ez: "24T of binary zeroes mapped as the sign bit of Ucode 66" (7.6).
const EZ_SYMBOLS: usize = 24;
/// Eu, Em and Es: 12T each (7.4, 7.7, 7.5).
const E_SYMBOLS: usize = 12;
/// B1: "12 PCM codewords" (7.1).
const B1_SYMBOLS: usize = 12;
/// SCR sent at least, in symbols: "an optional amount", "an integer multiple
/// of 6 symbols long" (7.11). Some, so that a far receiver that resets its
/// descrambler late is in step before CP.
const SCR_LEAST: usize = 48;

/// 8.3: no INFO' within 1.5 s of the start of 8.2.1.2, or no B1 within 10 s,
/// and the modem escapes to V.34.
const INFO_PRIME_WAIT: f64 = 1.5;
const B1_WAIT: f64 = 10.0;

/// Symbols of Ucode 66 in a row, in data mode, that are the far end's INFO:
/// the onset of a retrain (8.4.2). Random data is that for a long run once
/// in more than 10^70 symbols.
const INFO_ONSET: usize = 36;

/// PHIL in front of Em, at least, before a run of zeros is taken for Em: a
/// far end that is still sending INFO' frames, read through a descrambler,
/// can show twelve zeros by chance; PHIL lasts while a whole J crosses.
const PHIL_LEAST: usize = 24;

/// What this end asks for and offers.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub law: Law,
    /// The DIL to ask for: `None` for the default one (Table 5), or this
    /// end's own, described in J.
    pub dil: Option<Descriptor>,
    /// Ask for the control channel (6.4).
    pub control_channel: bool,
    /// Ask for transparent data mode (8.7), and clear down if it is not
    /// granted.
    pub transparent: bool,
    pub transparent_or_clear: bool,
    /// INFO bits 33:37: 0 unspecified, else -0.5 dBm0 steps from -1 dBm0.
    pub max_power: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self { law: Law::Mu, dil: None, control_channel: false, transparent: false, transparent_or_clear: false, max_power: 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    /// In data mode: the rates each way, in bit/s, and whether it is
    /// transparent mode.
    Connected { transmit: u32, receive: u32, transparent: bool },
    /// A retrain from data mode (8.4).
    Retraining,
    /// The far end cleared down (8.6), or this end did.
    ClearedDown,
    Failed(&'static str),
}

/// How the transmitter maps a bit onto the sign of Ucode 66.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coding {
    /// Differentially encoded: INFO, Eu.
    Plain,
    /// Scrambled, then differentially encoded: J, PHIL, Em, SCR, CP, Es.
    Scrambled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tx {
    /// Ucode 0 until the handover silence is over (8.1), in symbols left.
    Lead(usize),
    Ez(usize),
    Info,
    J,
    Phil,
    Eu,
    Em,
    Dil(usize),
    Scr(usize),
    Cp,
    Es,
    B1(usize),
    Data,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rx {
    /// Reading signs for INFO, and after the last INFO for Eu, J, PHIL or Em.
    Info,
    Dil(usize),
    /// SCR, CP and Es.
    Cp,
    B1(usize),
    Data,
    Idle,
}

/// For each interval, the code and sign each octet that can arrive stands for.
type Inverse = Vec<[Option<(u8, bool)>; 256]>;

/// What the far end's DIL showed of the route, interval by interval: the
/// octet each code arrived as, at each sign.
#[derive(Debug, Clone)]
struct Route {
    arrived: Vec<[[Option<u8>; 2]; 128]>,
    exact: bool,
}

impl Route {
    fn new() -> Self {
        Self { arrived: vec![[[None; 2]; 128]; INTERVALS], exact: true }
    }
}

/// After an INFO: what the far end sends before its DIL, and where that ends.
#[derive(Debug, Clone)]
struct Lead {
    /// Bits since the INFO ended.
    since: usize,
    /// Every one of them a zero, so far: Eu.
    all_zero: bool,
    descrambler: Scrambler,
    finder: DescriptorFinder,
    /// Where Em may start: after J, when the far end sent one.
    em_from: Option<usize>,
    ones: usize,
    zeros: usize,
}

impl Lead {
    fn new() -> Self {
        Self {
            since: 0,
            all_zero: true,
            descrambler: Scrambler::new(Mode::Call),
            finder: descriptor_finder(),
            em_from: None,
            ones: 0,
            zeros: 0,
        }
    }
}

/// The V.91 modem.
#[derive(Debug, Clone)]
pub struct Modem {
    settings: Settings,
    now: u64,
    status: Status,
    connected_once: bool,

    // The transmitter.
    tx: Tx,
    queue: VecDeque<bool>,
    coding: Coding,
    sign: bool,
    scrambler: Scrambler,
    info_from: Option<u64>,
    sent_info_prime: bool,
    sending_info_prime: bool,
    far_dil: Vec<(u8, bool)>,
    our_cp: Option<Cp>,
    sending_cp_prime: bool,
    sent_cp_prime: bool,
    encoder: Option<Encoder>,
    frame_out: VecDeque<u8>,
    frames_out: u64,
    to_send: VecDeque<bool>,
    control_out: VecDeque<bool>,
    control_cleardown: bool,
    /// The control channel sequence going out carries the cleardown bit.
    cleardown_going: bool,
    /// A clear down by CP: the next CP this end sends says drn = 0.
    clearing: bool,
    transparent: bool,

    // The receiver.
    rx: Rx,
    prev_sign: bool,
    window: VecDeque<bool>,
    far_info: Option<Info>,
    heard_info_prime: bool,
    m66: Option<u8>,
    lead: Option<Lead>,
    far_descriptor: Option<Descriptor>,
    dil_expected: Vec<(u8, bool)>,
    route: Route,
    descrambler: Scrambler,
    cp_finder: CpFinder,
    far_cp: Option<Cp>,
    heard_cp_prime: bool,
    es_zeros: Option<usize>,
    heard_es: bool,
    decoder: Option<Decoder>,
    inverse: Inverse,
    frame_in: Vec<u8>,
    frames_in: u64,
    received: Vec<bool>,
    control_in: VecDeque<bool>,
    controls_heard: u32,
    run66: usize,
}

impl Modem {
    /// From the end of V.8, with `lead_in` seconds of the handover silence
    /// still to send (8.1: "silence for 75 +/- 5 ms").
    pub fn new(settings: Settings, lead_in: f64) -> Self {
        Self {
            settings,
            now: 0,
            status: Status::Running,
            connected_once: false,
            tx: Tx::Lead((lead_in * BAUD).round() as usize),
            queue: VecDeque::new(),
            coding: Coding::Plain,
            sign: false,
            scrambler: Scrambler::new(Mode::Call),
            info_from: None,
            sent_info_prime: false,
            sending_info_prime: false,
            far_dil: Vec::new(),
            our_cp: None,
            sending_cp_prime: false,
            sent_cp_prime: false,
            encoder: None,
            frame_out: VecDeque::new(),
            frames_out: 0,
            to_send: VecDeque::new(),
            control_out: VecDeque::new(),
            control_cleardown: false,
            cleardown_going: false,
            clearing: false,
            transparent: false,
            rx: Rx::Info,
            prev_sign: false,
            window: VecDeque::with_capacity(INFO_BITS),
            far_info: None,
            heard_info_prime: false,
            m66: None,
            lead: None,
            far_descriptor: None,
            dil_expected: Vec::new(),
            route: Route::new(),
            descrambler: Scrambler::new(Mode::Call),
            cp_finder: CpFinder::default(),
            far_cp: None,
            heard_cp_prime: false,
            es_zeros: None,
            heard_es: false,
            decoder: None,
            inverse: Vec::new(),
            frame_in: Vec::with_capacity(INTERVALS),
            frames_in: 0,
            received: Vec::new(),
            control_in: VecDeque::new(),
            controls_heard: 0,
            run66: 0,
        }
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn phase(&self) -> &'static str {
        match (self.tx, self.rx) {
            (_, Rx::Idle) | (Tx::Idle, _) => "V.91 finished",
            (_, Rx::Data) if matches!(self.tx, Tx::Data) => "V.91 data",
            (Tx::Lead(_) | Tx::Ez(_), _) => "V.91 silence and Ez",
            (Tx::Info, _) => "V.91 INFO",
            (Tx::J | Tx::Phil | Tx::Eu | Tx::Em, _) => "V.91 J, PHIL, Eu and Em",
            (Tx::Dil(_), _) | (_, Rx::Dil(_)) => "V.91 DIL",
            (Tx::Scr(_) | Tx::Cp | Tx::Es, _) | (_, Rx::Cp) => "V.91 CP",
            _ => "V.91 B1",
        }
    }

    /// The far end's INFO, once read.
    pub fn far_info(&self) -> Option<Info> {
        self.far_info
    }

    /// The CP this end sent, once its DIL was read.
    pub fn our_cp(&self) -> Option<&Cp> {
        self.our_cp.as_ref()
    }

    /// The far end's CP, once read.
    pub fn far_cp(&self) -> Option<&Cp> {
        self.far_cp.as_ref()
    }

    /// Whether every symbol of the DIL arrived as the octet that was sent.
    pub fn route_exact(&self) -> bool {
        self.route.exact
    }

    /// Control channel sequences read so far.
    pub fn controls_heard(&self) -> u32 {
        self.controls_heard
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        self.to_send.extend(bits.iter().copied());
    }

    pub fn pending_bits(&self) -> usize {
        self.to_send.len()
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.received)
    }

    /// Whether data mode has been reached both ways.
    pub fn connected(&self) -> bool {
        matches!(self.status, Status::Connected { .. })
    }

    /// Start a retrain (8.4.1): back to INFO, the receiver to read INFO.
    pub fn start_retrain(&mut self) {
        if matches!(self.status, Status::Failed(_) | Status::ClearedDown) {
            return;
        }
        self.restart();
    }

    /// Clear down (8.6). Through the control channel when one goes to the
    /// far end, after the sequence in progress; otherwise by a retrain whose
    /// CP says drn = 0.
    pub fn clear_down(&mut self) {
        if self.tx == Tx::Data && self.far_info.is_some_and(|f| f.control_channel) {
            self.control_cleardown = true;
            return;
        }
        self.restart();
        self.clearing = true;
        self.status = Status::ClearedDown;
    }

    fn restart(&mut self) {
        let settings = self.settings.clone();
        let mut again = Self::new(settings, 0.0);
        again.tx = Tx::Info;
        again.begin_info();
        again.connected_once = self.connected_once;
        again.m66 = self.m66;
        again.clearing = self.clearing;
        again.status = if self.connected_once { Status::Retraining } else { Status::Running };
        *self = again;
    }

    fn fail(&mut self, why: &'static str) {
        self.status = Status::Failed(why);
        self.tx = Tx::Idle;
        self.rx = Rx::Idle;
    }

    /// One level from the network in, one out: a codeword's value over 32768,
    /// with negative zero for mu-law's 7F.
    pub fn step(&mut self, input: f64) -> f64 {
        let law = self.settings.law;
        let out = self.step_octet(to_octet(law, input));
        to_level(law, out)
    }

    /// One octet from the network in, one out.
    pub fn step_octet(&mut self, input: u8) -> u8 {
        self.now += 1;
        self.receive(input);
        if let Some(from) = self.info_from
            && !matches!(self.status, Status::Connected { .. } | Status::Failed(_) | Status::ClearedDown)
        {
            let waited = (self.now - from) as f64 / BAUD;
            if !self.heard_info_prime && waited > INFO_PRIME_WAIT {
                self.fail("no INFO' within 1.5 s; the escape to V.34 (8.3) is not built");
            } else if waited > B1_WAIT {
                self.fail("no B1 within 10 s (8.3)");
            }
        }
        self.transmit()
    }

    // ----- The transmitter -----

    fn begin_info(&mut self) {
        self.info_from = Some(self.now);
        self.coding = Coding::Plain;
        // "The differential encoder shall be initialized to zero prior to the
        // transmission of the first bit of INFO" (7.8).
        self.sign = false;
        self.queue.clear();
    }

    fn our_info(&self) -> Info {
        Info {
            specific_dil: self.settings.dil.is_some(),
            control_channel: self.settings.control_channel,
            acknowledge: self.sending_info_prime,
            max_power: self.settings.max_power,
            power_at_receiver: false,
            a_law: self.settings.law == Law::A,
            transparent: self.settings.transparent,
            transparent_or_clear: self.settings.transparent_or_clear,
        }
    }

    /// One sign-bit symbol.
    fn bit_symbol(&mut self, bit: bool) -> u8 {
        let bit = match self.coding {
            Coding::Plain => bit,
            Coding::Scrambled => self.scrambler.scramble(bit),
        };
        self.sign ^= bit;
        ucode::octet(self.settings.law, U66, !self.sign)
    }

    fn transmit(&mut self) -> u8 {
        let law = self.settings.law;
        loop {
            match self.tx {
                // The frame in progress goes out whole: its last octets may
                // be the end of a cleardown sequence.
                Tx::Idle => return self.frame_out.pop_front().unwrap_or(ucode::octet(law, 0, false)),
                Tx::Lead(left) => {
                    if left == 0 {
                        self.tx = Tx::Ez(0);
                        continue;
                    }
                    self.tx = Tx::Lead(left - 1);
                    return ucode::octet(law, 0, false);
                }
                Tx::Ez(n) => {
                    if n == EZ_SYMBOLS {
                        self.tx = Tx::Info;
                        self.begin_info();
                        continue;
                    }
                    self.tx = Tx::Ez(n + 1);
                    // Zeros as the sign bit itself: negative.
                    return ucode::octet(law, U66, true);
                }
                Tx::Info => {
                    if self.queue.is_empty() {
                        if self.sending_info_prime {
                            self.sent_info_prime = true;
                        }
                        if self.sent_info_prime && self.heard_info_prime {
                            self.after_info();
                            continue;
                        }
                        // 8.2.1.3: an INFO' once the far end's INFO is in.
                        self.sending_info_prime = self.far_info.is_some();
                        let bits = self.our_info().to_bits();
                        self.queue.extend(bits);
                    }
                    let bit = self.queue.pop_front().unwrap_or(true);
                    return self.bit_symbol(bit);
                }
                Tx::J => {
                    if self.queue.is_empty() {
                        self.after_j();
                        continue;
                    }
                    let bit = self.queue.pop_front().unwrap_or(true);
                    return self.bit_symbol(bit);
                }
                Tx::Phil => {
                    // 8.2.1.6: until this end has what the far end's DIL needs.
                    if self.far_dil_known() {
                        self.begin_em();
                        continue;
                    }
                    return self.bit_symbol(true);
                }
                Tx::Eu | Tx::Em => {
                    if self.queue.is_empty() {
                        self.tx = Tx::Dil(0);
                        continue;
                    }
                    let bit = self.queue.pop_front().unwrap_or(false);
                    return self.bit_symbol(bit);
                }
                Tx::Dil(k) => {
                    let Some(&(u, positive)) = self.far_dil.get(k) else {
                        // 7.11: SCR starts with the scrambler and the
                        // differential encoder at zero.
                        self.tx = Tx::Scr(0);
                        self.coding = Coding::Scrambled;
                        self.scrambler.reset();
                        self.sign = false;
                        continue;
                    };
                    self.tx = Tx::Dil(k + 1);
                    return ucode::octet(law, u, !positive);
                }
                Tx::Scr(n) => {
                    if n >= SCR_LEAST && n % INTERVALS == 0 && self.our_cp.is_some() {
                        self.tx = Tx::Cp;
                        continue;
                    }
                    self.tx = Tx::Scr(n + 1);
                    return self.bit_symbol(true);
                }
                Tx::Cp => {
                    if self.queue.is_empty() {
                        if self.sending_cp_prime {
                            self.sent_cp_prime = true;
                        }
                        // 8.2.1.10: CP' sent, and a CP' or Es heard: Es.
                        if self.sent_cp_prime && (self.heard_cp_prime || self.heard_es) {
                            self.tx = Tx::Es;
                            self.queue.extend([false; E_SYMBOLS]);
                            continue;
                        }
                        // 8.2.1.9: CP' once the far end's CP is in.
                        self.sending_cp_prime = self.far_cp.is_some();
                        let Some(cp) = self.our_cp.clone() else {
                            self.tx = Tx::Scr(INTERVALS);
                            continue;
                        };
                        let cp = if self.sending_cp_prime { cp.acknowledged() } else { cp };
                        self.queue.extend(cp.to_bits());
                    }
                    let bit = self.queue.pop_front().unwrap_or(false);
                    return self.bit_symbol(bit);
                }
                Tx::Es => {
                    if self.queue.is_empty() {
                        if let Err(why) = self.begin_data() {
                            self.fail(why);
                            continue;
                        }
                        self.tx = Tx::B1(0);
                        continue;
                    }
                    let bit = self.queue.pop_front().unwrap_or(false);
                    return self.bit_symbol(bit);
                }
                Tx::B1(n) => {
                    if n == B1_SYMBOLS {
                        self.tx = Tx::Data;
                        self.frames_out = 0;
                        continue;
                    }
                    self.tx = Tx::B1(n + 1);
                    return self.data_octet(true);
                }
                Tx::Data => return self.data_octet(false),
            }
        }
    }

    /// INFO' sent and heard: J, PHIL or Eu (8.2.1.4 to 8.2.1.7).
    fn after_info(&mut self) {
        let far = self.far_info.unwrap_or_default();
        if let Some(own) = self.settings.dil.clone() {
            // 7.9: J "differentially encoded scrambled ... The differential
            // encoder is initialized with the final bit of the transmitted
            // INFO. The scrambler shall be initiated to zero".
            self.tx = Tx::J;
            self.coding = Coding::Scrambled;
            self.scrambler.reset();
            self.queue.extend(j_bits(&own));
        } else if far.specific_dil {
            self.begin_phil(true);
        } else {
            // Both asked for the default DIL: Eu, then it (8.2.1.4).
            self.far_dil = default_dil().symbols().collect();
            self.tx = Tx::Eu;
            self.coding = Coding::Plain;
            self.queue.extend([false; E_SYMBOLS]);
        }
    }

    fn after_j(&mut self) {
        if self.far_dil_known() {
            self.begin_em();
        } else {
            // PHIL straight after J keeps the scrambler and the sign (7.10).
            self.begin_phil(false);
        }
    }

    fn begin_phil(&mut self, fresh: bool) {
        self.tx = Tx::Phil;
        self.coding = Coding::Scrambled;
        if fresh {
            // "initialized to zero prior to the first symbol of PHIL unless
            // PHIL is preceded by J" (7.10).
            self.scrambler.reset();
            self.sign = false;
        }
    }

    /// Whether this end knows which DIL the far end wants.
    fn far_dil_known(&self) -> bool {
        match self.far_info {
            Some(far) if far.specific_dil => self.far_descriptor.is_some(),
            Some(_) => true,
            None => false,
        }
    }

    fn begin_em(&mut self) {
        let far = self.far_info.unwrap_or_default();
        let descriptor = if far.specific_dil { self.far_descriptor.clone().unwrap_or_else(default_dil) } else { default_dil() };
        self.far_dil = descriptor.symbols().collect();
        // 7.7: "The scrambler shall not be initialized at the start of Em".
        self.tx = Tx::Em;
        self.coding = Coding::Scrambled;
        self.queue.extend([false; E_SYMBOLS]);
    }

    /// The far end's CP says what to send: the encoder for it, or transparent
    /// mode when both CPs grant it (8.7).
    fn begin_data(&mut self) -> Result<(), &'static str> {
        let far = self.far_cp.clone().ok_or("no CP from the far end")?;
        let ours = self.our_cp.clone().ok_or("no CP of our own")?;
        if far.drn == 0 || ours.drn == 0 {
            return Err("cleared down in CP (8.6)");
        }
        let asked = self.settings.transparent || self.far_info.is_some_and(|f| f.transparent);
        self.transparent = self.transparent_agreed();
        let must = (self.settings.transparent && self.settings.transparent_or_clear)
            || self.far_info.is_some_and(|f| f.transparent && f.transparent_or_clear);
        if asked && !self.transparent && must {
            return Err("transparent mode was not granted, and was asked for or nothing (8.7)");
        }
        if !self.transparent {
            let mapping = mapping_for(&far).ok_or("the far end's CP names constellations its rate does not fit")?;
            self.encoder = Some(Encoder::new(mapping, self.settings.law));
        }
        Ok(())
    }

    /// Whether transparent mode was asked for by either end and granted by
    /// both (8.7): "In order to enter transparent data mode, both modems must
    /// grant the request by setting bit 18".
    fn transparent_agreed(&self) -> bool {
        let asked = self.settings.transparent || self.far_info.is_some_and(|f| f.transparent);
        asked && self.far_cp.as_ref().is_some_and(|c| c.transparent) && self.our_cp.as_ref().is_some_and(|c| c.transparent)
    }

    /// The next data mode octet: B1's scrambled ones, or data.
    fn data_octet(&mut self, b1: bool) -> u8 {
        if self.transparent {
            // 6.5: "data bits are passed from the scrambler input to the
            // network interface transparently. The order of the bits in time
            // is preserved": the first bit in time is the octet's first, its
            // most significant.
            let mut o = 0u8;
            for _ in 0..8 {
                let bit = if b1 { true } else { self.to_send.pop_front().unwrap_or(true) };
                o = o << 1 | u8::from(bit);
            }
            return o;
        }
        if self.frame_out.is_empty() {
            let frame = self.next_frame(b1);
            self.frame_out.extend(frame.octets(self.settings.law));
        }
        self.frame_out.pop_front().unwrap_or(0xff)
    }

    fn next_frame(&mut self, b1: bool) -> Frame {
        let control = !b1 && self.far_info.is_some_and(|f| f.control_channel) && self.frames_out.is_multiple_of(CONTROL_EVERY);
        if !b1 {
            self.frames_out += 1;
        }
        let encoder = self.encoder.as_mut().expect("data mode has an encoder");
        let k = encoder.mapping().k as usize;
        let mut bits = Vec::with_capacity(k + S as usize);
        if control {
            // 6.3.9: the control channel takes all six sign bits, which are
            // differentially encoded but not scrambled.
            if self.control_out.is_empty() {
                // 8.6: the sequence in progress is completed first, so the
                // cleardown bit goes in the next one.
                self.cleardown_going = self.control_cleardown;
                let c = Control { cleardown: self.control_cleardown, ..Control::default() };
                self.control_out.extend(c.to_bits());
            }
            for _ in 0..S {
                bits.push(self.control_out.pop_front().unwrap_or(false));
            }
            if self.control_out.is_empty() && self.cleardown_going {
                self.status = Status::ClearedDown;
                self.tx = Tx::Idle;
            }
        }
        while bits.len() < k + S as usize {
            let bit = if b1 { true } else { self.to_send.pop_front().unwrap_or(true) };
            bits.push(self.scrambler.scramble(bit));
        }
        encoder.frame(&bits)
    }

    // ----- The receiver -----

    fn receive(&mut self, octet: u8) {
        let law = self.settings.law;
        let (u, negative) = ucode::from_octet(law, octet);
        match self.rx {
            Rx::Idle => {}
            Rx::Info => {
                let sign = !negative;
                let bit = sign ^ self.prev_sign;
                self.prev_sign = sign;
                self.info_bit(bit, u);
            }
            Rx::Dil(k) => {
                let (want, positive) = self.dil_expected[k];
                let interval = k % INTERVALS;
                self.route.arrived[interval][usize::from(want)][usize::from(positive)] = Some(octet);
                if octet != ucode::octet(law, want, !positive) {
                    self.route.exact = false;
                }
                if k + 1 == self.dil_expected.len() {
                    self.dil_read();
                } else {
                    self.rx = Rx::Dil(k + 1);
                }
            }
            Rx::Cp => {
                let sign = !negative;
                let bit = sign ^ self.prev_sign;
                self.prev_sign = sign;
                let bit = self.descrambler.descramble(bit);
                if let Some(zeros) = self.es_zeros {
                    if bit {
                        self.es_zeros = None;
                    } else if zeros + 1 == E_SYMBOLS {
                        // Es: B1 follows.
                        self.heard_es = true;
                        self.es_zeros = None;
                        self.transparent = self.transparent_agreed();
                        self.rx = Rx::B1(0);
                        self.frame_in.clear();
                        return;
                    } else {
                        self.es_zeros = Some(zeros + 1);
                    }
                }
                if let Some(cp) = self.cp_finder.feed(bit) {
                    if cp.drn == 0 {
                        self.status = Status::ClearedDown;
                        self.tx = Tx::Idle;
                        self.rx = Rx::Idle;
                        return;
                    }
                    self.heard_cp_prime |= cp.acknowledge;
                    self.far_cp = Some(cp);
                    self.es_zeros = Some(0);
                }
            }
            Rx::B1(n) => {
                // Read as data, for the signs' and the descrambler's sake.
                self.data_symbol(octet, true);
                self.rx = if n + 1 == B1_SYMBOLS { Rx::Data } else { Rx::B1(n + 1) };
                if self.rx == Rx::Data {
                    self.frames_in = 0;
                }
            }
            Rx::Data => {
                // The far end's Ucode 66 as it arrives, give or take a robbed
                // bit.
                if self.m66.is_some_and(|m| u.abs_diff(m) <= 1) {
                    self.run66 += 1;
                    if self.run66 >= INFO_ONSET {
                        // 8.4.2: "After detecting the onset of INFO".
                        self.restart();
                        self.rx = Rx::Info;
                        return;
                    }
                } else {
                    self.run66 = 0;
                }
                self.data_symbol(octet, false);
            }
        }
        if self.rx == Rx::Data
            && self.tx == Tx::Data
            && !matches!(self.status, Status::Connected { .. } | Status::ClearedDown | Status::Failed(_))
        {
            let transmit = self.far_cp.as_ref().map_or(0, Cp::rate);
            let receive = self.our_cp.as_ref().map_or(0, Cp::rate);
            self.status = Status::Connected { transmit, receive, transparent: self.transparent };
            self.connected_once = true;
            self.info_from = None;
        }
    }

    fn info_bit(&mut self, bit: bool, u: u8) {
        if self.window.len() == INFO_BITS {
            self.window.pop_front();
        }
        self.window.push_back(bit);
        if self.window.len() == INFO_BITS {
            let bits: Vec<bool> = self.window.iter().copied().collect();
            if let Some(info) = Info::from_bits(&bits) {
                self.far_info = Some(info);
                self.heard_info_prime |= info.acknowledge;
                self.m66 = Some(u);
                self.lead = Some(Lead::new());
                self.window.clear();
                return;
            }
        }
        let Some(far) = self.far_info else { return };
        if !self.heard_info_prime {
            return;
        }
        let ours_specific = self.settings.dil.is_some();
        let Some(lead) = self.lead.as_mut() else { return };
        lead.since += 1;
        lead.all_zero &= !bit;
        if !far.specific_dil && !ours_specific {
            // Eu: twelve zeros straight after the last INFO, not scrambled.
            if lead.all_zero && lead.since == E_SYMBOLS {
                self.begin_dil();
            }
            return;
        }
        let d = lead.descrambler.descramble(bit);
        if far.specific_dil && lead.em_from.is_none() {
            // J, from the first bit after INFO.
            if let Some(found) = lead.finder.feed(d) {
                lead.em_from = Some(j_bits(&found).len());
                self.far_descriptor = Some(found);
            }
            return;
        }
        let from = lead.em_from.unwrap_or(0);
        if lead.since <= from {
            return;
        }
        if d {
            lead.ones += 1;
            lead.zeros = 0;
            return;
        }
        // Em: twelve scrambled zeros. After J they may come at once; after
        // INFO they come behind PHIL.
        if lead.em_from.is_none() && lead.ones < PHIL_LEAST {
            return;
        }
        lead.zeros += 1;
        if lead.zeros == E_SYMBOLS {
            self.begin_dil();
        }
    }

    fn begin_dil(&mut self) {
        self.lead = None;
        let ours = self.settings.dil.clone().unwrap_or_else(default_dil);
        self.dil_expected = ours.symbols().collect();
        self.route = Route::new();
        self.rx = if self.dil_expected.is_empty() { Rx::Cp } else { Rx::Dil(0) };
        if self.dil_expected.is_empty() {
            self.dil_read();
        }
    }

    /// The far end's DIL is in: this end's CP, and SCR from here.
    fn dil_read(&mut self) {
        self.rx = Rx::Cp;
        self.descrambler.reset();
        self.prev_sign = false;
        self.cp_finder = CpFinder::default();
        match self.choose() {
            Ok((cp, inverse)) => {
                self.inverse = inverse;
                let Some(mapping) = mapping_for(&cp) else {
                    self.fail("the constellations chosen do not fit their rate");
                    return;
                };
                self.decoder = Some(Decoder::new(mapping));
                self.our_cp = Some(cp);
            }
            Err(why) => self.fail(why),
        }
    }

    /// The constellations the far end is to send with, from what its DIL
    /// showed, and the octet each one arrives as.
    fn choose(&self) -> Result<(Cp, Inverse), &'static str> {
        let law = self.settings.law;
        let far = self.far_info.unwrap_or_default();
        let mut sets: Vec<Vec<u8>> = Vec::with_capacity(INTERVALS);
        let mut inverse = vec![[None; 256]; INTERVALS];
        let grant = self.route.exact && (self.settings.transparent || far.transparent);
        for (table, arrived) in inverse.iter_mut().zip(&self.route.arrived) {
            let mut used = [false; 256];
            let mut set = Vec::new();
            // Loudest first: of two codes the route makes one, the louder
            // stands further from its neighbours.
            for u in (0..128u8).rev() {
                let arrived = arrived[usize::from(u)];
                let (Some(minus), Some(plus)) = (arrived[0], arrived[1]) else {
                    // Not in the DIL. On a route that changed nothing at all
                    // and is to carry transparent mode, it is the octet sent.
                    if grant {
                        set.push(u);
                        table[usize::from(ucode::octet(law, u, true))] = Some((u, false));
                        table[usize::from(ucode::octet(law, u, false))] = Some((u, true));
                    }
                    continue;
                };
                if minus == plus || used[usize::from(minus)] || used[usize::from(plus)] {
                    continue;
                }
                used[usize::from(minus)] = true;
                used[usize::from(plus)] = true;
                table[usize::from(minus)] = Some((u, false));
                table[usize::from(plus)] = Some((u, true));
                set.push(u);
            }
            set.sort_unstable();
            sets.push(set);
        }
        let mut sets: [Vec<u8>; INTERVALS] = std::array::from_fn(|i| sets[i].clone());
        let moduli = |sets: &[Vec<u8>; INTERVALS]| std::array::from_fn(|i| sets[i].len() as u16);
        let mut k = modulus::capacity(moduli(&sets)).min(K_RANGE.1);
        // INFO's maximum transmit power, which is the far end's limit on
        // what it sends: the loudest codes go until the data mode's average
        // power is inside it, as Table 15/V.90 has it at the same steps.
        if !grant && (1..=31).contains(&far.max_power) {
            let limit = f64::from(POWER_LIMITS[usize::from(far.max_power).min(POWER_LIMITS.len() - 1)]).powi(2);
            while k >= K_RANGE.0 && dil::average_power(law, &sets, k) > limit {
                let loudest = (0..INTERVALS).max_by_key(|&i| sets[i].last().copied().unwrap_or(0)).unwrap_or(0);
                sets[loudest].pop();
                k = modulus::capacity(moduli(&sets)).min(K_RANGE.1);
            }
        }
        if k < K_RANGE.0 {
            return Err("the DIL left too few codewords for 28 000 bit/s");
        }
        let drn = if self.clearing {
            0
        } else if grant {
            TRANSPARENT_DRN
        } else {
            drn_for(k).min(MOST_DRN)
        };
        // One mask a different set, up to six.
        let mut constellations: Vec<Mask> = Vec::new();
        let mut intervals = [0u8; 6];
        for (i, set) in sets.iter().enumerate() {
            let mask = set.iter().fold(0 as Mask, |m, &u| m | (1 as Mask) << u);
            let index = constellations.iter().position(|&m| m == mask).unwrap_or_else(|| {
                constellations.push(mask);
                constellations.len() - 1
            });
            intervals[i] = index as u8;
        }
        Ok((Cp { transparent: grant, drn, acknowledge: false, intervals, constellations }, inverse))
    }

    fn data_symbol(&mut self, octet: u8, b1: bool) {
        if self.transparent {
            if !b1 {
                self.received.extend((0..8).rev().map(|i| octet >> i & 1 == 1));
            }
            return;
        }
        self.frame_in.push(octet);
        if self.frame_in.len() < INTERVALS {
            return;
        }
        let law = self.settings.law;
        let mut ucodes = [0u8; INTERVALS];
        let mut positive = [false; INTERVALS];
        for (i, &o) in self.frame_in.iter().enumerate() {
            let (u, p) = self
                .inverse
                .get(i)
                .and_then(|t| t[usize::from(o)])
                .unwrap_or_else(|| {
                    let (u, negative) = ucode::from_octet(law, o);
                    (u, !negative)
                });
            ucodes[i] = u;
            positive[i] = p;
        }
        self.frame_in.clear();
        let Some(decoder) = self.decoder.as_mut() else { return };
        let bits = decoder.frame(Frame { ucodes, positive });
        let control = !b1 && self.settings.control_channel && self.frames_in.is_multiple_of(CONTROL_EVERY);
        if !b1 {
            self.frames_in += 1;
        }
        let (signs, rest) = bits.split_at(if control { S as usize } else { 0 });
        for &bit in signs {
            self.control_bit(bit);
        }
        for &bit in rest {
            let d = self.descrambler.descramble(bit);
            if !b1 {
                self.received.push(d);
            }
        }
    }

    fn control_bit(&mut self, bit: bool) {
        self.control_in.push_back(bit);
        if self.control_in.len() > CONTROL_BITS {
            self.control_in.pop_front();
        }
        if self.control_in.len() == CONTROL_BITS {
            let bits: Vec<bool> = self.control_in.iter().copied().collect();
            if let Some(c) = Control::from_bits(&bits) {
                self.controls_heard += 1;
                self.control_in.clear();
                if c.cleardown {
                    self.status = Status::ClearedDown;
                    self.tx = Tx::Idle;
                    self.rx = Rx::Idle;
                } else if c.retrain {
                    // 8.4.1: the retrain follows this sequence; INFO will say.
                }
            }
        }
    }
}

/// The encoder's mapping for a CP: its constellations, K from its drn, and
/// no shaping (Sr = 0, 6.3.2).
pub fn mapping_for(cp: &Cp) -> Option<Mapping> {
    let sets: [Constellation; INTERVALS] = std::array::from_fn(|i| Constellation::new(cp.points(i)));
    let k = k_for(cp.drn);
    let mapping = Mapping { sets, k, redundancy: Redundancy::None, lookahead: 0, shaping: [0; 4] };
    modulus::fits(mapping.moduli(), k).then_some(mapping)
}

/// The octet a level from the network is, mu-law's 7F as negative zero.
pub fn to_octet(law: Law, level: f64) -> u8 {
    let value = (level * 32768.0).round();
    let negative = level.is_sign_negative();
    let (u, _) = ucode::nearest(law, value.abs() as i32);
    ucode::octet(law, u, negative)
}

/// An octet's level, over 32768, mu-law's 7F as negative zero.
pub fn to_level(law: Law, octet: u8) -> f64 {
    let (u, negative) = ucode::from_octet(law, octet);
    let level = f64::from(ucode::amplitude(law, u, negative)) / 32768.0;
    if negative && level == 0.0 { -0.0 } else { level }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two ends over a digital path with `delay` octets each way, through
    /// `route` (what the network does to each octet in each interval of the
    /// network's own frame).
    struct Pair {
        a: Modem,
        b: Modem,
        to_a: VecDeque<u8>,
        to_b: VecDeque<u8>,
        route: fn(u64, u8) -> u8,
        now: u64,
    }

    impl Pair {
        fn new(a: Settings, b: Settings, delay: usize, route: fn(u64, u8) -> u8) -> Self {
            let silence = ucode::octet(Law::Mu, 0, false);
            Self {
                a: Modem::new(a, 0.075),
                b: Modem::new(b, 0.075),
                to_a: vec![silence; delay].into(),
                to_b: vec![silence; delay + 37].into(),
                route,
                now: 0,
            }
        }

        fn run(&mut self, seconds: f64, until: impl Fn(&Self) -> bool) -> bool {
            for _ in 0..(seconds * BAUD) as usize {
                let x = self.a.step_octet(self.to_a.pop_front().unwrap());
                let y = self.b.step_octet(self.to_b.pop_front().unwrap());
                self.now += 1;
                self.to_b.push_back((self.route)(self.now, x));
                self.to_a.push_back((self.route)(self.now + 3, y));
                if until(self) {
                    return true;
                }
            }
            false
        }

        fn connect(&mut self) {
            let ok = self.run(6.0, |p| {
                p.a.connected() && p.b.connected() || matches!(p.a.status(), Status::Failed(_)) || matches!(p.b.status(), Status::Failed(_))
            });
            assert!(ok && self.a.connected() && self.b.connected(), "a {:?} at {}, b {:?} at {}", self.a.status(), self.a.phase(), self.b.status(), self.b.phase());
        }

        /// What each end sends, the other reads, byte for byte.
        fn carries(&mut self, n: usize) {
            let pattern = |seed: u64| -> Vec<bool> {
                let mut x = seed;
                (0..n)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x & 1 == 1
                    })
                    .collect()
            };
            let (ab, ba) = (pattern(0x1234_5678_9abc_def1), pattern(0x0fed_cba9_8765_4321));
            self.a.take_bits();
            self.b.take_bits();
            self.a.send_bits(&ab);
            self.b.send_bits(&ba);
            let (mut at_b, mut at_a) = (Vec::new(), Vec::new());
            for _ in 0..40 {
                self.run(0.05, |_| false);
                at_b.extend(self.b.take_bits());
                at_a.extend(self.a.take_bits());
            }
            let find = |got: &[bool], sent: &[bool]| got.windows(sent.len()).any(|w| w == sent);
            assert!(find(&at_b, &ab), "a to b did not arrive whole ({} bits read)", at_b.len());
            assert!(find(&at_a, &ba), "b to a did not arrive whole ({} bits read)", at_a.len());
        }
    }

    fn clear(_: u64, o: u8) -> u8 {
        o
    }

    /// The mu-law path BinModem's SIP line is: a level, through 16-bit
    /// linear, back to a codeword, which loses the sign of zero.
    fn through_linear(_: u64, o: u8) -> u8 {
        if o == 0x7f { 0xff } else { o }
    }

    /// A T1 robbing the least significant bit of every sixth octet.
    fn robbed(now: u64, o: u8) -> u8 {
        if now % 6 == 2 { o | 1 } else { o }
    }

    #[test]
    fn a_clean_path_connects_at_62666_both_ways_and_carries_data() {
        let mut pair = Pair::new(Settings::default(), Settings::default(), 40, clear);
        pair.connect();
        assert_eq!(pair.a.status(), Status::Connected { transmit: 62_666, receive: 62_666, transparent: false });
        assert_eq!(pair.b.status(), Status::Connected { transmit: 62_666, receive: 62_666, transparent: false });
        assert!(pair.a.route_exact() && pair.b.route_exact());
        pair.carries(20_000);
    }

    #[test]
    fn transparent_mode_carries_64000() {
        let wants = Settings { transparent: true, ..Settings::default() };
        let mut pair = Pair::new(wants, Settings::default(), 25, clear);
        pair.connect();
        assert_eq!(pair.a.status(), Status::Connected { transmit: 64_000, receive: 64_000, transparent: true });
        assert_eq!(pair.b.status(), Status::Connected { transmit: 64_000, receive: 64_000, transparent: true });
        pair.carries(20_000);
    }

    /// A route that turns mu-law's negative zero positive is not an
    /// unrestricted 64 kbit/s channel (6.5, Note), so transparent mode is not
    /// granted; the call goes on without it, and without Ucode 0.
    #[test]
    fn transparent_mode_is_refused_on_a_route_that_changes_an_octet() {
        let wants = Settings { transparent: true, ..Settings::default() };
        let mut pair = Pair::new(wants.clone(), wants, 25, through_linear);
        pair.connect();
        let Status::Connected { transmit, receive, transparent } = pair.a.status() else { unreachable!() };
        assert!(!transparent);
        assert_eq!((transmit, receive), (62_666, 62_666));
        assert!(!pair.a.our_cp().unwrap().points(0).contains(&0), "Ucode 0 cannot carry a sign here");
        pair.carries(10_000);
        // And with clear down asked for, the call ends instead.
        let mut strict = Pair::new(Settings { transparent: true, transparent_or_clear: true, ..Settings::default() }, Settings::default(), 25, through_linear);
        strict.run(4.0, |p| matches!(p.a.status(), Status::Failed(_)));
        assert!(matches!(strict.a.status(), Status::Failed(_)), "{:?}", strict.a.status());
    }

    #[test]
    fn a_robbed_bit_costs_rate_in_one_interval_and_nothing_else() {
        let mut pair = Pair::new(Settings::default(), Settings::default(), 40, robbed);
        pair.connect();
        let Status::Connected { receive, .. } = pair.b.status() else { unreachable!() };
        assert!((56_000..62_666).contains(&receive), "{receive}");
        assert!(!pair.b.route_exact());
        pair.carries(20_000);
    }

    /// One end asks for a DIL of its own in J (8.2.1.5); the other sends it
    /// after PHIL and Em, and reads the default one behind J and Em.
    #[test]
    fn a_dil_asked_for_in_j_is_sent_and_read() {
        let own = Settings { dil: Some(super::super::own_dil()), ..Settings::default() };
        let mut pair = Pair::new(own.clone(), Settings::default(), 40, clear);
        pair.connect();
        pair.carries(5000);
        // Both asking for their own.
        let mut both = Pair::new(own.clone(), own, 40, clear);
        both.connect();
        both.carries(5000);
    }

    #[test]
    fn the_control_channel_goes_both_ways_and_clears_down() {
        let control = Settings { control_channel: true, ..Settings::default() };
        let mut pair = Pair::new(control.clone(), control, 40, clear);
        pair.connect();
        pair.carries(5000);
        assert!(pair.a.controls_heard() > 0 && pair.b.controls_heard() > 0);
        pair.a.clear_down();
        pair.run(2.0, |p| p.b.status() == Status::ClearedDown);
        assert_eq!(pair.b.status(), Status::ClearedDown, "a {:?}, b heard {}", pair.a.status(), pair.b.controls_heard());
    }

    #[test]
    fn a_retrain_from_data_mode_comes_back_to_data() {
        let mut pair = Pair::new(Settings::default(), Settings::default(), 40, clear);
        pair.connect();
        pair.a.start_retrain();
        pair.run(0.2, |_| false);
        assert_eq!(pair.b.status(), Status::Retraining, "{}", pair.b.phase());
        pair.connect();
        pair.carries(5000);
    }

    /// A far end that never answers INFO: 8.3's limit.
    #[test]
    fn no_info_prime_within_one_and_a_half_seconds_fails() {
        let mut m = Modem::new(Settings::default(), 0.075);
        for _ in 0..(2.0 * BAUD) as usize {
            m.step_octet(0xff);
        }
        assert!(matches!(m.status(), Status::Failed(_)), "{:?}", m.status());
    }

    #[test]
    fn negative_zero_survives_as_a_level() {
        assert_eq!(to_octet(Law::Mu, to_level(Law::Mu, 0x7f)), 0x7f);
        assert_eq!(to_octet(Law::Mu, to_level(Law::Mu, 0xff)), 0xff);
        for o in 0..=255u8 {
            assert_eq!(to_octet(Law::Mu, to_level(Law::Mu, o)), o, "{o:02x}");
            assert_eq!(to_octet(Law::A, to_level(Law::A, o)), o, "{o:02x}");
        }
    }
}
