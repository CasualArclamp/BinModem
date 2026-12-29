//! The forward channel's opening as other makes of modem send it (issue 189).
//!
//! The transmitter here is not the library's: it sends A and B, C and D and
//! TRN in the lengths `docs/design/hst.md` gives for a recorded Courier and
//! for libv90modem, at a Courier's pulse, and then data at 7200 to 16 800.

use std::collections::VecDeque;
use std::f64::consts::TAU;

use datapump::hst::{BackRate, BackRx, BackTx, Config, ForwardRx, ForwardTx, Holding, Rate, Session, Side, rate_from_code};
use datapump::v17::State;
use datapump::v32::trellis::Encoder;
use datapump::v32::{Mode, Scrambler};
use dsp::rrc_at;
use ec::hdlc::{Decoder, Encoder as Hdlc, Fcs};
use ec::mnp::{Event, HstParam, Link, Lr, Role};

const FS: f64 = 8000.0;
/// The Courier's pulse: flat to 1100 Hz, 3 dB down at 1200 Hz.
const ROLLOFF: f64 = 1.0 / 12.0;
const SPAN: usize = 14;
/// The training's root mean square is 0.22 on the line.
const LEVEL: f64 = 0.1;

struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
    fn gaussian(&mut self) -> f64 {
        (-2.0 * self.unit().max(1e-18).ln()).sqrt() * (TAU * self.unit()).cos()
    }
    fn bits(&mut self, n: usize) -> Vec<bool> {
        (0..n).map(|_| self.unit() < 0.5).collect()
    }
}

#[derive(Debug, Clone, Copy)]
struct Shape {
    ab: usize,
    cd: usize,
    marker: &'static [State],
    trn: usize,
    /// Whether the scrambler carries on from the bits before TRN.
    carried: bool,
}

const COURIER: Shape = Shape { ab: 72, cd: 8, marker: &[State::A, State::C, State::C, State::B], trn: 189, carried: true };
const LONG: Shape = Shape { ab: 180, cd: 72, marker: &[], trn: 3096, carried: false };
const SHORT: Shape = Shape { ab: 180, cd: 72, marker: &[], trn: 200, carried: false };

/// V.32's Table 4, first bit the higher.
const TABLE_4: [State; 4] = [State::A, State::B, State::D, State::C];

/// The far end's forward transmitter: a training, then data for ever.
struct Sender {
    training: VecDeque<(f64, f64)>,
    scrambler: Scrambler,
    encoder: Encoder,
    rate: Rate,
    /// The symbols the pulse reaches, oldest first, and how far into the
    /// middle one the next sample falls.
    near: VecDeque<(f64, f64)>,
    place: f64,
    carrier: f64,
    baud: f64,
    hertz: f64,
}

impl Sender {
    /// `ppm` fast and `offset` hertz high, `late` of a symbol in.
    fn new(shape: Shape, rate: Rate, ppm: f64, offset: f64, late: f64) -> Self {
        let mut states: Vec<State> = (0..shape.ab).map(|k| [State::A, State::B][k % 2]).collect();
        states.extend((0..shape.cd).map(|k| [State::C, State::D][k % 2]));
        states.extend(shape.marker);
        let mut scrambler = Scrambler::new(Mode::Call);
        if shape.carried {
            for &state in &states {
                let dibit = TABLE_4.iter().position(|&t| t == state).unwrap();
                scrambler.descramble(dibit & 2 != 0);
                scrambler.descramble(dibit & 1 != 0);
            }
        }
        for _ in 0..shape.trn {
            let first = usize::from(scrambler.scramble(true));
            states.push(TABLE_4[2 * first + usize::from(scrambler.scramble(true))]);
        }
        Self {
            training: states.iter().map(|s| s.point()).collect(),
            scrambler,
            encoder: Encoder::new(),
            rate,
            near: vec![(0.0, 0.0); 2 * SPAN + 1].into(),
            place: late,
            carrier: 0.0,
            baud: 2400.0 * (1.0 + ppm * 1e-6) / FS,
            hertz: (1800.0 + offset) / FS,
        }
    }

    fn next_sample(&mut self, bit: &mut dyn FnMut() -> bool) -> f64 {
        self.place += self.baud;
        while self.place >= 1.0 {
            self.place -= 1.0;
            let symbol = self.training.pop_front().unwrap_or_else(|| {
                let coded = self.rate.coded();
                let group: Vec<bool> = (0..self.rate.bits()).map(|_| self.scrambler.scramble(bit())).collect();
                let (x, y) = coded.point(self.encoder.encode(&coded, &group));
                (self.rate.lift() * x, self.rate.lift() * y)
            });
            self.near.pop_front();
            self.near.push_back(symbol);
        }
        let (mut re, mut im) = (0.0, 0.0);
        for (i, (x, y)) in self.near.iter().enumerate() {
            let tap = rrc_at(self.place + SPAN as f64 - i as f64, ROLLOFF);
            re += x * tap;
            im += y * tap;
        }
        self.carrier = (self.carrier + self.hertz).fract();
        let (sin, cos) = (TAU * self.carrier).sin_cos();
        LEVEL * (re * cos - im * sin)
    }

    /// The samples that send `data`, and the pulse's tail after it.
    fn send(mut self, data: &[bool]) -> Vec<f64> {
        let mut data = data.iter().copied();
        let symbols = self.training.len() + data.len() / self.rate.bits() + 2 * SPAN;
        (0..(symbols as f64 / self.baud) as usize).map(|_| self.next_sample(&mut || data.next().unwrap_or(true))).collect()
    }
}

/// Errors in `want` where it fits `got` best, past the first few symbols,
/// which the receiver may lose finding out where the data starts.
fn errors(got: &[bool], want: &[bool]) -> usize {
    let want = &want[120..want.len() - 400];
    (0..got.len().saturating_sub(want.len()))
        .map(|o| got[o..o + want.len()].iter().zip(want).filter(|(a, b)| a != b).count())
        .min()
        .unwrap_or(usize::MAX)
}

/// A line that falls 5 dB across the band and has an echo.
fn sloped(signal: &[f64]) -> Vec<f64> {
    let ago = |i: usize, n: usize| i.checked_sub(n).map_or(0.0, |i| signal[i]);
    (0..signal.len()).map(|i| signal[i] + 0.35 * ago(i, 1) - 0.14 * ago(i, 4)).collect()
}

fn noisy(signal: &[f64], snr_db: f64, rng: &mut Rng) -> Vec<f64> {
    let power = signal.iter().map(|x| x * x).sum::<f64>() / signal.len() as f64;
    let sigma = (power * 10f64.powf(-snr_db / 10.0)).sqrt();
    signal.iter().map(|x| x + sigma * rng.gaussian()).collect()
}

#[test]
fn any_opening_is_trained_on_and_its_rate_found() {
    let mut rng = Rng(0x189);
    for shape in [COURIER, LONG, SHORT] {
        for rate in [Rate::R7200, Rate::R9600] {
            for (i, (ppm, offset)) in [(0.0, 0.0), (100.0, 3.0), (-100.0, -3.0), (30.0, 1.0)].into_iter().enumerate() {
                let data = rng.bits(4000);
                let signal = Sender::new(shape, rate, ppm, offset, i as f64 / 4.0).send(&data);
                let signal = if i % 2 == 0 { signal } else { sloped(&signal) };
                let mut rx = ForwardRx::new(FS);
                rx.open();
                let mut got = Vec::new();
                for x in noisy(&signal, 26.0, &mut rng) {
                    rx.feed(x);
                    got.extend(rx.take_bits());
                }
                println!("{shape:?} {rate:?} {ppm} ppm {offset} Hz: {} errors, {:.1} dB", errors(&got, &data), rx.snr_db());
                assert_eq!(rx.rate(), rate, "{shape:?}");
                assert!(rx.heard_hst(), "{shape:?} {rate:?}");
                assert_eq!(errors(&got, &data), 0, "{shape:?} {rate:?} {ppm} ppm {offset} Hz");
            }
        }
    }
}

/// The training after the rates are agreed is at a rate known already, and
/// may be the short one.
#[test]
fn the_short_training_carries_every_rate() {
    let mut rng = Rng(0x200);
    for rate in [Rate::R7200, Rate::R9600, Rate::R12000, Rate::R14400, Rate::R16800] {
        let data = rng.bits(6000);
        let mut rx = ForwardRx::new(FS);
        rx.set_rate(rate);
        let mut got = Vec::new();
        for x in noisy(&sloped(&Sender::new(SHORT, rate, 30.0, 1.0, 0.3).send(&data)), 36.0, &mut rng) {
            rx.feed(x);
            got.extend(rx.take_bits());
        }
        println!("{rate:?}: {} errors, {:.1} dB", errors(&got, &data), rx.snr_db());
        assert_eq!(errors(&got, &data), 0, "{rate:?}");
    }
}

/// V.17's long train, which this implementation sends, at either rate.
#[test]
fn v17s_training_is_still_taken_and_its_rate_found() {
    let mut rng = Rng(0x17);
    for rate in [Rate::R7200, Rate::R9600] {
        let data = rng.bits(4000);
        let mut tx = ForwardTx::new(FS);
        tx.start(rate);
        tx.push_bits(&data);
        let mut rx = ForwardRx::new(FS);
        rx.open();
        let mut got = Vec::new();
        for _ in 0..(2.2 * FS) as usize {
            rx.feed(0.3 * tx.next_sample() + 0.003 * rng.gaussian());
            got.extend(rx.take_bits());
        }
        assert_eq!(rx.rate(), rate);
        assert!(!rx.heard_hst());
        assert_eq!(errors(&got, &data), 0, "{rate:?}");
    }
}

/// The whole of issue 189: a far end that opens at 9600 with its own
/// training, answers the link request, and trains again, briefly, at the
/// agreed rate once the caller has confirmed it.
#[test]
fn a_caller_links_to_a_far_end_that_opens_at_9600() {
    let quiet = 0.0005;
    // The last two at 23 dB, too noisy for 14 400: the caller has to have the far
    // end train at a rate, as it would not follow a change without one. The
    // far end does so 200 ms after it is asked, or before it can answer.
    let noisy = 0.016 * (FS / 8000.0).sqrt();
    for (opening, agreed, noise, after) in [
        (LONG, Rate::R14400, quiet, 0),
        (COURIER, Rate::R14400, quiet, 0),
        (LONG, Rate::R9600, quiet, 0),
        (LONG, Rate::R14400, noisy, 1600),
        (LONG, Rate::R14400, noisy, 1),
    ] {
        let rates = if agreed == Rate::R9600 { 0x1C } else { 0x7C };
        let mut caller = Session::new(FS, Side::Caller, Config::default());
        let mut link = Link::new(
            Role::Responder,
            Lr { class: 3, window: 8, max_data: 64, optimize: 3, compression: 0, hst: Some(HstParam { flags: HstParam::HST, rates }) },
        );
        link.connect();
        let mut back = BackRx::new(FS);
        let (mut dec, mut enc) = (Decoder::new(Fcs::Bits16), Hdlc::new(Fcs::Bits16));
        let mut forward = Sender::new(opening, Rate::R9600, 0.0, 0.0, 0.0);
        let mut again = false;
        let mut asked = Vec::new();
        let mut asked_at = 0;
        let mut rng = Rng(0x9600);
        let text: Vec<u8> = b"what the far end sends. ".iter().copied().cycle().take(2400).collect();
        let (mut got, mut out, mut n) = (Vec::new(), 0.0, 0);
        while got.len() < text.len() && n < (20.0 * FS) as usize {
            n += 1;
            back.feed(0.3 * out);
            for bit in back.take_bits() {
                if let Some(Ok(frame)) = dec.feed(bit) {
                    link.receive(&frame);
                }
            }
            if n % 80 == 0 {
                link.tick(10);
            }
            if link.is_connected() && !again {
                again = true;
                link.send_data(&text);
                enc = Hdlc::new(Fcs::Bits16);
                forward = Sender::new(SHORT, agreed, 0.0, 0.0, 0.0);
            }
            while let Some(event) = link.poll_event() {
                if let Event::Attention(code) = event {
                    asked.push(code);
                    asked_at = n;
                }
            }
            if let Some(code) = asked.last()
                && n == asked_at + after
            {
                let rate = rate_from_code(code & 0x0F).expect("a rate");
                enc = Hdlc::new(Fcs::Bits16);
                forward = Sender::new(SHORT, rate, 0.0, 0.0, 0.0);
            }
            let heard = forward.next_sample(&mut || {
                if enc.is_empty() {
                    match link.poll_transmit() {
                        Some(frame) => enc.frame(&frame),
                        None => enc.idle(1),
                    }
                }
                enc.next_bit().unwrap_or(true)
            });
            caller.feed(heard + 0.1 * out + noise * rng.gaussian());
            out = caller.next_sample();
            got.extend(caller.read());
        }
        println!("{opening:?} then {agreed:?}: {} octets in {:.1} s, asked {asked:x?}", got.len(), n as f64 / FS);
        assert!(caller.is_connected(), "{opening:?}: no link");
        if noise == quiet {
            assert_eq!(caller.rate(), agreed);
            assert!(asked.is_empty(), "asked {asked:x?}");
        } else {
            assert!(caller.rate() != agreed && !asked.is_empty(), "no slower rate");
            assert!(asked.iter().all(|code| code & 0xF0 == 0x20), "asked {asked:x?}");
        }
        assert!(got == text, "{opening:?} then {agreed:?}: {} octets", got.len());
    }
}

/// Each training after the first may be at another rate than was asked for,
/// and is read all the same.
#[test]
fn a_training_at_another_rate_than_expected_is_read() {
    let mut rng = Rng(0x25);
    let rates = [(Rate::R7200, 20.0), (Rate::R9600, 23.0), (Rate::R12000, 26.0), (Rate::R14400, 29.0), (Rate::R16800, 33.0)];
    for (rate, snr) in rates {
        for (expected, _) in rates {
            for own in [true, false] {
                let data = rng.bits(6000);
                let signal = if own {
                    Sender::new(LONG, rate, 30.0, 1.0, 0.3).send(&data)
                } else {
                    let mut tx = ForwardTx::new(FS);
                    tx.start(rate);
                    tx.push_bits(&data);
                    (0..(2.6 * FS) as usize).map(|_| 0.3 * tx.next_sample()).collect()
                };
                let mut rx = ForwardRx::new(FS);
                rx.expect(expected);
                let mut got = Vec::new();
                for x in noisy(&signal, snr, &mut rng) {
                    rx.feed(x);
                    got.extend(rx.take_bits());
                }
                assert_eq!(rx.rate(), rate, "expected {expected:?}, HST's own training {own}");
                let wrong = errors(&got, &data);
                assert!(wrong < 30, "{rate:?}, expected {expected:?}, HST's own training {own}: {wrong} errors");
            }
        }
    }
}

/// An answerer with libv90modem's rules: it opens at 9600, trains at 14 400
/// once linked, and after that at 9600 at most, whatever it is asked for. It
/// gives the forward channel up as soon as it is asked, and asks for it back
/// 2 s after it gave it up.
struct Far {
    link: Link,
    holding: Holding,
    forward: Option<Sender>,
    back: BackTx,
    enc: Hdlc,
    frx: ForwardRx,
    brx: BackRx,
    dec: Decoder,
    linked: bool,
    /// What it does next, and in how many samples.
    next: Option<(u8, usize)>,
    since: usize,
    got: Vec<u8>,
}

impl Far {
    fn new() -> Self {
        let rates = 0x7C;
        let mut link = Link::new(
            Role::Responder,
            Lr { class: 3, window: 8, max_data: 64, optimize: 3, compression: 0, hst: Some(HstParam { flags: HstParam::HST, rates }) },
        );
        link.connect();
        Self {
            link,
            holding: Holding::Forward,
            forward: Some(Sender::new(LONG, Rate::R9600, 0.0, 0.0, 0.0)),
            back: BackTx::new(FS),
            enc: Hdlc::new(Fcs::Bits16),
            frx: ForwardRx::new(FS),
            brx: BackRx::new(FS),
            dec: Decoder::new(Fcs::Bits16),
            linked: false,
            next: None,
            since: 0,
            got: Vec::new(),
        }
    }

    fn train(&mut self, rate: Rate) {
        self.enc = Hdlc::new(Fcs::Bits16);
        // Something to lose while the receiver finds where the data starts.
        self.enc.idle(20);
        self.forward = Some(Sender::new(SHORT, rate, 0.0, 0.0, 0.0));
    }

    fn frame(link: &mut Link, enc: &mut Hdlc, control: bool) {
        if !enc.is_empty() {
            return;
        }
        match if control { link.poll_control() } else { link.poll_transmit() } {
            Some(mut frame) => {
                // It does not have the acknowledgement that asks for data
                // again.
                if frame[0] == 3 {
                    frame[0] = 5;
                }
                enc.frame(&frame);
            }
            None => enc.idle(1),
        }
    }

    fn step(&mut self, heard: f64, n: usize) -> f64 {
        self.since += 1;
        let bits = match self.holding {
            Holding::Forward => {
                self.brx.feed(heard);
                self.brx.take_bits()
            }
            Holding::Back => {
                self.frx.feed(heard);
                self.frx.take_bits()
            }
        };
        for bit in bits {
            if let Some(Ok(frame)) = self.dec.feed(bit) {
                self.link.receive(&frame);
            }
        }
        self.got.extend(self.link.read());
        if n % 80 == 0 {
            self.link.tick(10);
            let turn = self.holding == Holding::Back && self.since > (2.0 * FS) as usize;
            if turn && self.next.is_none() && self.link.attention_pending().is_none() && self.link.backlog() > 112 {
                self.link.attention(0x14);
            }
        }
        if self.link.is_connected() && !self.linked {
            self.linked = true;
            self.train(Rate::R14400);
        }
        while let Some(event) = self.link.poll_event() {
            match event {
                Event::Attention(code) if self.holding == Holding::Forward => self.next = Some((code, (0.15 * FS) as usize)),
                Event::AttentionAcked(code) if self.holding == Holding::Back => {
                    self.back.stop();
                    self.next = Some((code, (0.2 * FS) as usize));
                }
                _ => {}
            }
        }
        self.next = match self.next {
            Some((code, 0)) => {
                let rate = rate_from_code(code & 0x0F).expect("a rate");
                let least = if rate.bits() < Rate::R9600.bits() { rate } else { Rate::R9600 };
                if code & 0xF0 != 0x10 {
                    self.train(least);
                } else {
                    self.since = 0;
                    self.dec = Decoder::new(Fcs::Bits16);
                    self.enc = Hdlc::new(Fcs::Bits16);
                    self.link.channel_changed(false);
                    if self.holding == Holding::Forward {
                        self.holding = Holding::Back;
                        self.forward = None;
                        self.back.start(BackRate::B450);
                        self.frx.expect(rate);
                    } else {
                        self.holding = Holding::Forward;
                        self.brx.restart();
                        self.train(least);
                    }
                }
                None
            }
            // The acknowledgement goes first, after any training under way.
            Some((code, left)) if self.forward.as_ref().is_none_or(|f| f.training.is_empty()) => Some((code, left - 1)),
            waits => waits,
        };
        let waiting = self.next.is_some() || self.link.attention_pending().is_some();
        match (&mut self.forward, self.holding) {
            (Some(forward), Holding::Forward) => forward.next_sample(&mut || {
                Self::frame(&mut self.link, &mut self.enc, waiting);
                self.enc.next_bit().unwrap_or(true)
            }),
            (_, Holding::Back) => {
                while self.next.is_none() && self.back.trained() && self.back.pending_bits() < 8 {
                    Self::frame(&mut self.link, &mut self.enc, waiting);
                    self.back.push_bits(&[self.enc.next_bit().unwrap_or(true)]);
                }
                self.back.next_sample()
            }
            _ => 0.0,
        }
    }
}

/// The upload of issue 189: 4096 octets from the caller while the far end
/// has a screen of 2514 to send, each end asking for the forward channel.
#[test]
fn an_upload_and_a_download_share_the_forward_channel() {
    let mut rng = Rng(0x1890);
    for when in [0.0, 0.7, 1.3] {
        let mut caller = Session::new(FS, Side::Caller, Config { mnp5: false, ..Config::default() });
        let mut far = Far::new();
        let up: Vec<u8> = (0..4096).map(|_| (rng.unit() * 256.0) as u8).collect();
        let down: Vec<u8> = (0..2514).map(|_| (rng.unit() * 256.0) as u8).collect();
        far.link.send_data(&down);
        let (mut got, mut out, mut from, mut sent, mut turns) = (Vec::new(), 0.0, 0.0, None, 0);
        let mut events = Vec::new();
        let mut n = 0;
        while (got.len() < down.len() || far.got.len() < up.len()) && n < (60.0 * FS) as usize {
            n += 1;
            from = far.step(0.3 * out + 0.1 * from, n);
            caller.feed(from + 0.1 * out + 0.0005 * rng.gaussian());
            out = caller.next_sample();
            got.extend(caller.read());
            if caller.is_connected() && sent.is_none() {
                sent = Some(n + (when * FS) as usize);
            }
            if sent == Some(n) {
                caller.send(&up);
            }
            while let Some(event) = caller.poll_event() {
                turns += usize::from(event == datapump::hst::session::Event::Holding(Holding::Forward));
                events.push((n as f64 / FS, event));
            }
        }
        let took = (n - sent.unwrap_or(0)) as f64 / FS;
        println!("{when} s: up {} down {} in {took:.1} s, {turns} turns, sent again {} and {}", far.got.len(), got.len(), caller.retransmitted(), far.link.retransmitted());
        for e in &events {
            println!("  {e:?}");
        }
        assert!(far.got == up, "{} octets up", far.got.len());
        assert!(got == down, "{} octets down", got.len());
        assert!(took < 20.0, "{took} s");
    }
}
