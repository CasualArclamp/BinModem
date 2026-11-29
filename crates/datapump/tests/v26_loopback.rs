//! Two V.26 ends, and two V.26 bis ends, in both directions.
//!
//! V.26 is a four-wire modem, so its line has no echo: each end hears only
//! the far end, 20 dB down. V.26 bis is half duplex on two wires, so each
//! end also hears itself 12 dB down, as through a hybrid. The bytes are
//! framed start-stop, as the modem above sends them over a synchronous pump,
//! and must come back exactly.

use datapump::bell103::Role;
use datapump::framing::AsyncBits;
use datapump::v26::{Coding, Modem, Plan, Status};

const FS: f64 = 16_000.0;
const ECHO: f64 = 0.251;
const FAR: f64 = 0.1;

struct Noise {
    seed: u32,
    rms: f64,
}

impl Noise {
    fn next(&mut self) -> f64 {
        let mut sum = 0.0;
        for _ in 0..4 {
            self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            sum += f64::from(self.seed >> 8) / f64::from(1u32 << 24) - 0.5;
        }
        sum * self.rms * 3f64.sqrt()
    }
}

struct End {
    modem: Modem,
    out: f64,
    framing: AsyncBits,
    got: Vec<u8>,
    noise: Noise,
}

impl End {
    fn new(plan: Plan, role: Role, seed: u32, rms: f64) -> Self {
        Self {
            modem: Modem::new(plan, role, FS),
            out: 0.0,
            framing: AsyncBits::new(8),
            got: Vec::new(),
            noise: Noise { seed, rms },
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        let bits: Vec<bool> = bytes.iter().flat_map(|&b| self.framing.encode(b)).collect();
        self.modem.send_bits(&bits);
    }

    fn collect(&mut self) {
        for bit in self.modem.take_bits() {
            if let Some(byte) = self.framing.feed(bit) {
                self.got.push(byte);
            }
        }
    }
}

struct Pair {
    caller: End,
    host: End,
    echo: f64,
    both_keyed: usize,
}

impl Pair {
    fn new(plan: Plan, snr_db: Option<f64>) -> Self {
        // The signal's power is FAR^2 / 2.
        let rms = snr_db.map_or(0.0, |db| FAR / 2f64.sqrt() / 10f64.powf(db / 20.0));
        let echo = match plan {
            Plan::FourWire(_) => 0.0,
            Plan::Bis { .. } => ECHO,
        };
        Self {
            caller: End::new(plan, Role::Originate, 3, rms),
            host: End::new(plan, Role::Answer, 4321, rms),
            echo,
            both_keyed: 0,
        }
    }

    fn run(&mut self, seconds: f64) {
        for _ in 0..(seconds * FS) as usize {
            let (a, b) = (self.caller.out, self.host.out);
            let at_caller = b * FAR + a * self.echo + self.caller.noise.next();
            let at_host = a * FAR + b * self.echo + self.host.noise.next();
            self.caller.out = self.caller.modem.step(at_caller);
            self.host.out = self.host.modem.step(at_host);
            self.caller.collect();
            self.host.collect();
            if self.caller.modem.transmitting() && self.host.modem.transmitting() {
                self.both_keyed += 1;
            }
        }
    }

    fn connect(plan: Plan, snr_db: Option<f64>, rate: u32) -> Self {
        let mut p = Self::new(plan, snr_db);
        p.run(8.0);
        assert_eq!(p.caller.modem.status(), Status::Connected(rate), "{plan:?}: caller {}", p.caller.modem.phase());
        assert_eq!(p.host.modem.status(), Status::Connected(rate), "{plan:?}: host {}", p.host.modem.phase());
        assert!(p.caller.got.is_empty() && p.host.got.is_empty(), "{plan:?}: bytes before anything was sent");
        p
    }
}

fn payload(len: usize) -> Vec<u8> {
    let mut data: Vec<u8> = (0..=255u8).collect();
    data.extend_from_slice(b"\r\nBinModem V.26 test text, with a few more words in it.\r\n");
    data.truncate(len);
    data
}

fn duplex(plan: Plan, snr_db: Option<f64>) {
    let mut p = Pair::connect(plan, snr_db, 2400);
    let to_caller = payload(300);
    let to_host: Vec<u8> = payload(300).into_iter().rev().collect();
    p.host.send(&to_caller);
    p.caller.send(&to_host);
    p.run(10.0 * 300.0 / 2400.0 + 0.5);
    assert_eq!(p.caller.got, to_caller, "{plan:?} {snr_db:?}: to the caller");
    assert_eq!(p.host.got, to_host, "{plan:?} {snr_db:?}: to the host");
}

#[test]
fn v26_alternative_a_both_ways_at_once() {
    duplex(Plan::FourWire(Coding::A), None);
    duplex(Plan::FourWire(Coding::A), Some(20.0));
}

#[test]
fn v26_alternative_b_both_ways_at_once() {
    duplex(Plan::FourWire(Coding::B), None);
    duplex(Plan::FourWire(Coding::B), Some(20.0));
}

fn takes_turns(rate: u32, snr_db: Option<f64>) {
    let plan = Plan::Bis { rate };
    let mut p = Pair::connect(plan, snr_db, rate);
    assert!(!p.caller.modem.transmitting() && !p.host.modem.transmitting());

    let banner = payload(256);
    p.host.send(&banner);
    p.run(10.0 * 256.0 / f64::from(rate) + 0.5);
    assert_eq!(p.caller.got, banner, "{rate} {snr_db:?}: the banner");
    p.caller.got.clear();

    let reply = b"guest\r\n".to_vec();
    p.caller.send(&reply);
    p.run(0.5);
    assert_eq!(p.host.got, reply, "{rate} {snr_db:?}: the reply");
    p.host.got.clear();

    // Both at once: the caller defers less and goes first.
    let a = payload(80);
    let b: Vec<u8> = payload(80).into_iter().rev().collect();
    p.caller.send(&a);
    p.host.send(&b);
    p.run(10.0 * 160.0 / f64::from(rate) + 1.0);
    assert_eq!(p.host.got, a, "{rate} {snr_db:?}: the caller's half of the collision");
    assert_eq!(p.caller.got, b, "{rate} {snr_db:?}: the host's half of the collision");
    assert_eq!(p.both_keyed, 0, "both ends had their carrier up at once");
}

#[test]
fn v26_bis_at_2400_takes_turns() {
    takes_turns(2400, None);
    takes_turns(2400, Some(20.0));
}

#[test]
fn v26_bis_at_1200_takes_turns() {
    takes_turns(1200, None);
    takes_turns(1200, Some(20.0));
}
