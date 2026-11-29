//! How much line the V.23 and V.26 modems take: every mode at both sample
//! rates the modem runs at, across noise levels and noise seeds. Slow, so
//! ignored by default:
//!
//! ```text
//! cargo test -p datapump --release --test v23_v26_sweep -- --ignored --nocapture
//! ```
//!
//! The line is two wires: the far end 20 dB down, the end's own signal 12
//! dB down, and noise at each input.

use datapump::bell103::Role;
use datapump::framing::AsyncBits;
use datapump::{v23, v26};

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

/// One end, whatever the modem: a sample in, a sample out, bits each way.
trait End {
    fn step(&mut self, line: f64) -> f64;
    fn up(&self) -> bool;
    fn send(&mut self, bytes: &[u8]);
    fn take(&mut self) -> Vec<u8>;
}

struct Sync<M> {
    modem: M,
    framing: AsyncBits,
    got: Vec<u8>,
}

impl End for v23::Modem {
    fn step(&mut self, line: f64) -> f64 {
        v23::Modem::step(self, line)
    }
    fn up(&self) -> bool {
        matches!(self.status(), v23::Status::Connected { .. })
    }
    fn send(&mut self, bytes: &[u8]) {
        v23::Modem::send(self, bytes);
    }
    fn take(&mut self) -> Vec<u8> {
        self.take_bytes()
    }
}

macro_rules! sync_end {
    ($t:ty) => {
        impl End for Sync<$t> {
            fn step(&mut self, line: f64) -> f64 {
                let out = self.modem.step(line);
                for bit in self.modem.take_bits() {
                    if let Some(b) = self.framing.feed(bit) {
                        self.got.push(b);
                    }
                }
                out
            }
            fn up(&self) -> bool {
                matches!(self.modem.status(), v26::Status::Connected(_))
            }
            fn send(&mut self, bytes: &[u8]) {
                let bits: Vec<bool> = bytes.iter().flat_map(|&b| self.framing.encode(b)).collect();
                self.modem.send_bits(&bits);
            }
            fn take(&mut self) -> Vec<u8> {
                std::mem::take(&mut self.got)
            }
        }
    };
}
sync_end!(v26::Modem);
sync_end!(v26::ter::Modem);

fn sync<M>(modem: M) -> Sync<M> {
    Sync { modem, framing: AsyncBits::new(8), got: Vec::new() }
}

/// Connect, send a block each way at once (or in turn, for half duplex),
/// and say whether both arrived exactly.
fn run(caller: &mut dyn End, host: &mut dyn End, fs: f64, rms: f64, seed: u32, half: bool, bytes: (usize, usize)) -> bool {
    let mut nc = Noise { seed, rms };
    let mut nh = Noise { seed: seed.wrapping_mul(7919), rms };
    let (mut a, mut b) = (0.0, 0.0);
    let mut step = |caller: &mut dyn End, host: &mut dyn End, seconds: f64, got: &mut (Vec<u8>, Vec<u8>)| {
        for _ in 0..(seconds * fs) as usize {
            let na = caller.step(b * FAR + a * ECHO + nc.next());
            let nb = host.step(a * FAR + b * ECHO + nh.next());
            a = na;
            b = nb;
            got.0.extend(caller.take());
            got.1.extend(host.take());
        }
    };
    let mut got = (Vec::new(), Vec::new());
    step(caller, host, 14.0, &mut got);
    if !caller.up() || !host.up() {
        if std::env::var_os("SWEEP_TRACE").is_some() { eprintln!("fs {fs} seed {seed}: not up"); }
        return false;
    }
    got = (Vec::new(), Vec::new());
    let to_caller: Vec<u8> = (0..bytes.0).map(|i| (i * 31 + 7) as u8).collect();
    let to_host: Vec<u8> = (0..bytes.1).map(|i| (i * 17 + 3) as u8).collect();
    host.send(&to_caller);
    if half {
        step(caller, host, 3.0, &mut got);
    }
    caller.send(&to_host);
    step(caller, host, 4.0, &mut got);
    if std::env::var_os("SWEEP_TRACE").is_some() && (got.0 != to_caller || got.1 != to_host) {
        let diff = |a: &[u8], b: &[u8]| a.iter().zip(b).position(|(x, y)| x != y);
        eprintln!("fs {fs} seed {seed}: to caller {}/{} first diff {:?}; to host {}/{} first diff {:?}", got.0.len(), to_caller.len(), diff(&got.0, &to_caller), got.1.len(), to_host.len(), diff(&got.1, &to_host));
    }
    got.0 == to_caller && got.1 == to_host
}

#[test]
#[ignore = "a sweep of every mode; run it in release"]
fn every_mode_across_noise_and_sample_rates() {
    let mut report = Vec::new();
    for fs in [8000.0, 16_000.0] {
        for snr in [20.0, 15.0, 12.0] {
            let rms = FAR / 2f64.sqrt() / 10f64.powf(snr / 20.0);
            let mut row = format!("{fs:>6} Hz {snr:>4} dB:");
            // V.26 is a four-wire modem with no canceller, and has its own
            // loop test on a line with no echo (`v26_loopback`).
            for mode in ["V23C", "V23S", "V26B", "V26T"] {
                let mut passed = 0;
                for seed in 1..=5u32 {
                    let ok = match mode {
                        "V23C" => run(
                            &mut v23::Modem::new(v23::Plan::VIDEOTEX, Role::Originate, fs),
                            &mut v23::Modem::new(v23::Plan::VIDEOTEX, Role::Answer, fs),
                            fs, rms, seed, false, (300, 20),
                        ),
                        "V23S" => {
                            let plan = v23::Plan::HalfDuplex { speed: v23::Speed::Mode2 };
                            run(&mut v23::Modem::new(plan, Role::Originate, fs), &mut v23::Modem::new(plan, Role::Answer, fs), fs, rms, seed, true, (200, 100))
                        }
                        "V26B" => {
                            let plan = v26::Plan::Bis { rate: 2400 };
                            run(&mut sync(v26::Modem::new(plan, Role::Originate, fs)), &mut sync(v26::Modem::new(plan, Role::Answer, fs)), fs, rms, seed, true, (300, 200))
                        }
                        _ => run(
                            &mut sync(v26::ter::Modem::new(Role::Originate, 2400, fs)),
                            &mut sync(v26::ter::Modem::new(Role::Answer, 2400, fs)),
                            fs, rms, seed, false, (500, 500),
                        ),
                    };
                    passed += usize::from(ok);
                }
                row.push_str(&format!(" {mode} {passed}/5"));
            }
            println!("{row}");
            report.push(row);
        }
    }
    // The bar, as measured when this was written: every mode at 20 dB at
    // both rates; V.26 bis and V.26 ter at 15 dB at both; V.23 at 15 dB at
    // 16 kHz. V.23 at 8 kHz loses a character or two in 300 at 15 dB: its
    // start-stop framer has under seven samples to a bit there.
    for row in &report {
        let floor = |mode: &str| row.contains(&format!("{mode} 5/5"));
        let rate_8k = row.trim_start().starts_with("8000");
        if row.contains(" 20 dB") {
            assert!(["V23C", "V23S", "V26B", "V26T"].iter().all(|m| floor(m)), "{row}");
        }
        if row.contains(" 15 dB") {
            assert!(floor("V26B") && floor("V26T"), "{row}");
            if !rate_8k {
                assert!(floor("V23C") && floor("V23S"), "{row}");
            }
        }
    }
}
