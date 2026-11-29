//! Two V.26 ter ends on one pair of wires: each hears the far end 20 dB
//! down and its own signal 12 dB down, in the same band, and has to cancel
//! the second to hear the first.

use datapump::bell103::Role;
use datapump::framing::AsyncBits;
use datapump::v26::Status;
use datapump::v26::ter::Modem;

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
    fn new(role: Role, ceiling: u32, seed: u32, rms: f64) -> Self {
        Self {
            modem: Modem::new(role, ceiling, FS),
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
    trace: Vec<String>,
    far: f64,
}

impl Pair {
    fn new(caller_ceiling: u32, host_ceiling: u32, snr_db: Option<f64>) -> Self {
        let rms = snr_db.map_or(0.0, |db| FAR / 2f64.sqrt() / 10f64.powf(db / 20.0));
        Self {
            caller: End::new(Role::Originate, caller_ceiling, 11, rms),
            host: End::new(Role::Answer, host_ceiling, 2222, rms),
            trace: Vec::new(),
            far: FAR,
        }
    }

    fn run(&mut self, seconds: f64) {
        let mut last = (String::new(), String::new());
        for i in 0..(seconds * FS) as usize {
            let (a, b) = (self.caller.out, self.host.out);
            let at_caller = b * self.far + a * ECHO + self.caller.noise.next();
            let at_host = a * self.far + b * ECHO + self.host.noise.next();
            self.caller.out = self.caller.modem.step(at_caller);
            self.host.out = self.host.modem.step(at_host);
            self.caller.collect();
            self.host.collect();
            let now = (self.caller.modem.phase().to_owned(), self.host.modem.phase().to_owned());
            if now != last {
                self.trace.push(format!("{:6.3} caller {} / host {}", i as f64 / FS, now.0, now.1));
                last = now;
            }
        }
    }

    fn connect(caller_ceiling: u32, host_ceiling: u32, snr_db: Option<f64>, rate: u32) -> Self {
        Self::connect_on(FAR, caller_ceiling, host_ceiling, snr_db, rate)
    }

    fn connect_on(far: f64, caller_ceiling: u32, host_ceiling: u32, snr_db: Option<f64>, rate: u32) -> Self {
        let mut p = Self::new(caller_ceiling, host_ceiling, snr_db);
        p.far = far;
        p.run(12.0);
        let trace = p.trace.join("\n");
        assert_eq!(p.caller.modem.status(), Status::Connected(rate), "caller\n{trace}");
        assert_eq!(p.host.modem.status(), Status::Connected(rate), "host\n{trace}");
        p
    }
}

fn payload(len: usize) -> Vec<u8> {
    let mut data: Vec<u8> = (0..=255u8).collect();
    data.extend_from_slice(b"\r\nV.26 ter, both ways at once on two wires.\r\n");
    data.truncate(len);
    data
}

fn both_ways(caller_ceiling: u32, host_ceiling: u32, snr_db: Option<f64>, rate: u32) {
    both_ways_on(FAR, caller_ceiling, host_ceiling, snr_db, rate);
}

fn both_ways_on(far: f64, caller_ceiling: u32, host_ceiling: u32, snr_db: Option<f64>, rate: u32) {
    let mut p = Pair::connect_on(far, caller_ceiling, host_ceiling, snr_db, rate);
    // Whatever came before data is not data.
    p.caller.got.clear();
    p.host.got.clear();
    p.run(0.2);
    assert!(p.caller.got.is_empty() && p.host.got.is_empty(), "bytes from an idle line");
    let to_caller = payload(300);
    let to_host: Vec<u8> = payload(300).into_iter().rev().collect();
    p.host.send(&to_caller);
    p.caller.send(&to_host);
    p.run(10.0 * 300.0 / f64::from(rate) + 0.5);
    assert_eq!(p.caller.got, to_caller, "{rate} {snr_db:?}: to the caller");
    assert_eq!(p.host.got, to_host, "{rate} {snr_db:?}: to the host");
}

#[test]
fn both_ends_at_2400() {
    both_ways(2400, 2400, None, 2400);
}

#[test]
fn both_ends_at_2400_on_a_noisy_line() {
    both_ways(2400, 2400, Some(20.0), 2400);
}

#[test]
fn a_caller_held_to_1200_gets_1200() {
    both_ways(1200, 2400, None, 1200);
}

#[test]
fn an_answerer_held_to_1200_gets_1200() {
    both_ways(2400, 1200, Some(20.0), 1200);
}

#[test]
fn a_line_with_no_loss() {
    // The far end louder than the echo, as on a cable between two sound
    // cards: the order of the two is the other way round from a real line.
    both_ways_on(1.0, 2400, 2400, None, 2400);
}
