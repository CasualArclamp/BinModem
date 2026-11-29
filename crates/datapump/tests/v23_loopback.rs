//! Two V.23 ends on one pair of wires, in every plan and both directions.
//!
//! The line is the one the Bell 202 test uses: each end hears the far end 20
//! dB down and its own signal 12 dB down, as through a hybrid. Noise is added
//! at each end's input.

use datapump::bell103::Role;
use datapump::v23::{Modem, Plan, Speed, Status};

const FS: f64 = 16_000.0;
const ECHO: f64 = 0.251;
const FAR: f64 = 0.1;

/// A small, repeatable noise source: the sum of four uniform values, which
/// is near enough Gaussian for a line.
struct Noise {
    seed: u32,
    rms: f64,
}

impl Noise {
    fn new(seed: u32, rms: f64) -> Self {
        Self { seed, rms }
    }

    fn next(&mut self) -> f64 {
        let mut sum = 0.0;
        for _ in 0..4 {
            self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            sum += f64::from(self.seed >> 8) / f64::from(1u32 << 24) - 0.5;
        }
        // Four uniforms on (-0.5, 0.5) have a variance of 1/3.
        sum * self.rms * 3f64.sqrt()
    }
}

struct Pair {
    caller: Modem,
    host: Modem,
    from_caller: f64,
    from_host: f64,
    at_caller: Vec<u8>,
    at_host: Vec<u8>,
    noise_caller: Noise,
    noise_host: Noise,
    both_keyed: usize,
}

impl Pair {
    /// `snr_db` is the far signal against the noise; `None` is a clean line.
    fn new(plan: Plan, snr_db: Option<f64>) -> Self {
        // A tone of amplitude FAR has a power of FAR^2 / 2.
        let rms = snr_db.map_or(0.0, |db| FAR / 2f64.sqrt() / 10f64.powf(db / 20.0));
        Self {
            caller: Modem::new(plan, Role::Originate, FS),
            host: Modem::new(plan, Role::Answer, FS),
            from_caller: 0.0,
            from_host: 0.0,
            at_caller: Vec::new(),
            at_host: Vec::new(),
            noise_caller: Noise::new(7, rms),
            noise_host: Noise::new(1234, rms),
            both_keyed: 0,
        }
    }

    fn run(&mut self, seconds: f64) {
        for _ in 0..(seconds * FS) as usize {
            let (a, b) = (self.from_caller, self.from_host);
            self.from_caller = self.caller.step(b * FAR + a * ECHO + self.noise_caller.next());
            self.from_host = self.host.step(a * FAR + b * ECHO + self.noise_host.next());
            self.at_caller.extend(self.caller.take_bytes());
            self.at_host.extend(self.host.take_bytes());
            if self.caller.transmitting() && self.host.transmitting() {
                self.both_keyed += 1;
            }
        }
    }

    fn up(&self) -> bool {
        matches!(self.caller.status(), Status::Connected { .. })
            && matches!(self.host.status(), Status::Connected { .. })
    }

    /// Bring the call up and check the rates each end reports.
    fn connect(plan: Plan, snr_db: Option<f64>, caller_rates: (u32, u32)) -> Self {
        let mut p = Self::new(plan, snr_db);
        p.run(8.0);
        assert!(p.up(), "{plan:?}: caller {} host {}", p.caller.phase(), p.host.phase());
        assert_eq!(p.caller.rates(), caller_rates, "{plan:?}");
        assert_eq!(p.host.rates(), (caller_rates.1, caller_rates.0), "{plan:?}");
        assert!(p.at_caller.is_empty() && p.at_host.is_empty(), "{plan:?}: bytes before anything was sent");
        p
    }
}

/// Every byte value, then some text.
fn payload(len: usize) -> Vec<u8> {
    let mut data: Vec<u8> = (0..=255u8).collect();
    data.extend_from_slice(b"\x1b[2J3615 BINMODEM\r\n");
    data.truncate(len);
    data
}

/// Send `data` from the end that sends at `fast` bit/s and `back` the
/// other way, at the same time, and check both arrive byte for byte.
fn both_ways(plan: Plan, snr_db: Option<f64>, caller_rates: (u32, u32)) {
    let mut p = Pair::connect(plan, snr_db, caller_rates);
    let (caller_rx, caller_tx) = caller_rates;
    // Sized so that each direction takes about four seconds.
    let to_caller = payload((caller_rx as usize / 10 * 4).min(275));
    let to_host = payload((caller_tx as usize / 10 * 4).min(275));
    p.host.send(&to_caller);
    p.caller.send(&to_host);
    let seconds = 1.0 + 10.0 * to_caller.len().max(to_host.len()) as f64
        / f64::from(caller_rx.min(caller_tx));
    p.run(seconds.max(to_caller.len() as f64 * 10.0 / f64::from(caller_rx) + 1.0));
    assert_eq!(p.at_caller, to_caller, "{plan:?} {snr_db:?}: to the caller");
    assert_eq!(p.at_host, to_host, "{plan:?} {snr_db:?}: to the host");
}

#[test]
fn videotex_the_caller_receives_1200_and_sends_75() {
    both_ways(Plan::VIDEOTEX, None, (1200, 75));
}

#[test]
fn videotex_on_a_noisy_line() {
    both_ways(Plan::VIDEOTEX, Some(20.0), (1200, 75));
}

#[test]
fn the_caller_sends_1200_and_receives_75() {
    let plan = Plan::Asymmetric { speed: Speed::Mode2, caller_receives_forward: false };
    both_ways(plan, None, (75, 1200));
    both_ways(plan, Some(20.0), (75, 1200));
}

#[test]
fn mode_1_both_ways_round() {
    for caller_receives_forward in [true, false] {
        let plan = Plan::Asymmetric { speed: Speed::Mode1, caller_receives_forward };
        let rates = if caller_receives_forward { (600, 75) } else { (75, 600) };
        both_ways(plan, Some(20.0), rates);
    }
}

/// Half duplex: each end in turn, then both at once, which the two ends
/// must sort out between them.
fn takes_turns(speed: Speed, snr_db: Option<f64>) {
    let plan = Plan::HalfDuplex { speed };
    let rate = speed.baud() as u32;
    let mut p = Pair::connect(plan, snr_db, (rate, rate));
    assert!(!p.caller.transmitting() && !p.host.transmitting());

    let banner = payload(256);
    p.host.send(&banner);
    p.run(10.0 * 256.0 / f64::from(rate) + 0.5);
    assert_eq!(p.at_caller, banner, "{speed:?} {snr_db:?}: the banner");
    p.at_caller.clear();

    let reply = b"guest\r\n".to_vec();
    p.caller.send(&reply);
    p.run(0.5);
    assert_eq!(p.at_host, reply, "{speed:?} {snr_db:?}: the reply");
    p.at_host.clear();

    // Both at once: the caller defers less, so it goes first and the host
    // waits for the line to be quiet.
    let a = payload(60);
    let b: Vec<u8> = payload(60).into_iter().rev().collect();
    p.caller.send(&a);
    p.host.send(&b);
    p.run(10.0 * 120.0 / f64::from(rate) + 1.0);
    assert_eq!(p.at_host, a, "{speed:?} {snr_db:?}: the caller's half of the collision");
    assert_eq!(p.at_caller, b, "{speed:?} {snr_db:?}: the host's half of the collision");
    assert_eq!(p.both_keyed, 0, "both ends had their carrier up at once");
}

#[test]
fn half_duplex_at_1200_takes_turns() {
    takes_turns(Speed::Mode2, None);
}

#[test]
fn half_duplex_at_1200_on_a_noisy_line() {
    takes_turns(Speed::Mode2, Some(20.0));
}

#[test]
fn half_duplex_at_600_takes_turns() {
    takes_turns(Speed::Mode1, Some(20.0));
}

#[test]
fn nobody_answering_is_a_failure() {
    let mut caller = Modem::new(Plan::VIDEOTEX, Role::Originate, FS);
    for _ in 0..(61.0 * FS) as usize {
        caller.step(0.0);
    }
    assert_eq!(caller.status(), Status::Failed);
}
