//! Two modems on a V.33 leased circuit, driven from their terminals.
//!
//! `AT+MS=V33` at both ends, and `ATA` at one and `ATD` at the other to put
//! each on the line: V.33 has no dialling and no answer tone, and both ends
//! start their synchronizing signals at once (clause 8/V.33). The circuit is
//! four wires, a pair of virtual cables: what one end sends reaches only the
//! other, with loss, a delay and noise, and none of it comes back as echo.

use std::collections::VecDeque;

use modem::{Modem, State};

const FS: f64 = 16_000.0;

struct Circuit {
    caller: Modem,
    host: Modem,
    to_caller: VecDeque<f64>,
    to_host: VecDeque<f64>,
    at_caller: Vec<u8>,
    at_host: Vec<u8>,
    seed: u64,
    sigma: f64,
}

impl Circuit {
    /// A circuit with this signal to noise in each direction and 15 ms each
    /// way.
    fn new(snr_db: f64) -> Self {
        let delay = (0.015 * FS) as usize;
        Self {
            caller: Modem::new(FS),
            host: Modem::new(FS),
            to_caller: VecDeque::from(vec![0.0; delay]),
            to_host: VecDeque::from(vec![0.0; delay]),
            at_caller: Vec::new(),
            at_host: Vec::new(),
            seed: 0x5eed_0033,
            // The line signal is 0.707 rms, and the loss below halves it.
            sigma: 0.5 * 0.707 / 10f64.powf(snr_db / 20.0),
        }
    }

    fn unit(&mut self) -> f64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        ((self.seed >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    fn gauss(&mut self) -> f64 {
        let (a, b) = (self.unit(), self.unit());
        (-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos()
    }

    fn type_at(modem: &mut Modem, line: &str) {
        for b in line.bytes() {
            modem.feed_dte(b);
        }
        modem.feed_dte(b'\r');
    }

    fn run_until(&mut self, seconds: f64, mut done: impl FnMut(&Self) -> bool) -> bool {
        for i in 0..(seconds * FS) as usize {
            let into_caller = 0.5 * self.to_caller.pop_front().unwrap_or(0.0) + self.sigma * self.gauss();
            let into_host = 0.5 * self.to_host.pop_front().unwrap_or(0.0) + self.sigma * self.gauss();
            let from_caller = self.caller.step(into_caller);
            let from_host = self.host.step(into_host);
            self.to_host.push_back(from_caller);
            self.to_caller.push_back(from_host);
            self.at_caller.extend(self.caller.take_dte());
            self.at_host.extend(self.host.take_dte());
            if i % 160 == 0 && done(self) {
                return true;
            }
        }
        done(self)
    }

    fn saw(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    /// Put both ends on the line, `extra` typed at each first.
    fn start(&mut self, caller_ms: &str, host_ms: &str, extra: &str) {
        Self::type_at(&mut self.host, &format!("AT+MS={host_ms}"));
        Self::type_at(&mut self.caller, &format!("AT+MS={caller_ms}"));
        if !extra.is_empty() {
            Self::type_at(&mut self.host, extra);
            Self::type_at(&mut self.caller, extra);
        }
        self.run_until(0.05, |_| false);
        self.at_caller.clear();
        self.at_host.clear();
        Self::type_at(&mut self.host, "ATA");
        Self::type_at(&mut self.caller, "ATD");
        let up = self.run_until(30.0, |c| c.caller.state() == State::Data && c.host.state() == State::Data);
        assert!(
            up,
            "no connection: caller {:?} ({}) said {:?}, host {:?} ({}) said {:?}",
            self.caller.state(),
            self.caller.line_phase(),
            Self::saw(&self.at_caller),
            self.host.state(),
            self.host.line_phase(),
            Self::saw(&self.at_host)
        );
    }
}

fn connect(caller_ms: &str, host_ms: &str, snr_db: f64) -> Circuit {
    let mut c = Circuit::new(snr_db);
    c.start(caller_ms, host_ms, "");
    c
}

/// Text each way at once, compared octet for octet.
fn both_ways(c: &mut Circuit, octets: usize) {
    c.run_until(0.3, |_| false);
    c.at_caller.clear();
    c.at_host.clear();
    let from_caller: Vec<u8> = (0..octets).map(|i| b"the caller sends a page of text. "[i % 33]).collect();
    let from_host: Vec<u8> = (0..octets).map(|i| b"and the host answers with another one, "[i % 39]).collect();
    for &b in &from_caller {
        c.caller.feed_dte(b);
    }
    for &b in &from_host {
        c.host.feed_dte(b);
    }
    let crossed = c.run_until(30.0, |c| c.at_caller.len() >= octets && c.at_host.len() >= octets);
    assert!(crossed, "caller got {} and host got {} of {octets} octets", c.at_caller.len(), c.at_host.len());
    assert_eq!(Circuit::saw(&c.at_host[..octets]), Circuit::saw(&from_caller), "what the host got");
    assert_eq!(Circuit::saw(&c.at_caller[..octets]), Circuit::saw(&from_host), "what the caller got");
}

#[test]
fn v33_is_a_modulation_the_terminal_can_ask_for() {
    let mut c = Circuit::new(60.0);
    Circuit::type_at(&mut c.caller, "AT+MS=?");
    c.run_until(0.05, |_| false);
    assert!(Circuit::saw(&c.at_caller).contains("V33"), "{:?}", Circuit::saw(&c.at_caller));
}

#[test]
fn a_v33_circuit_connects_at_14400_and_carries_data_both_ways() {
    let mut c = connect("V33", "V33", 45.0);
    for (name, saw) in [("caller", Circuit::saw(&c.at_caller)), ("host", Circuit::saw(&c.at_host))] {
        assert!(saw.contains("CONNECT 14400"), "the {name} was told {saw:?}");
    }
    assert_eq!(c.caller.rate(), Some(14_400));
    assert_eq!(c.host.rate(), Some(14_400));
    assert_eq!(c.caller.standard(), "V.33");
    assert_eq!(c.caller.shape(), "128TCM");
    both_ways(&mut c, 3000);
}

#[test]
fn a_ceiling_of_12000_gives_12000_at_both_ends() {
    let mut c = connect("V33,0,12000,12000", "V33", 45.0);
    assert!(Circuit::saw(&c.at_caller).contains("CONNECT 12000"), "{:?}", Circuit::saw(&c.at_caller));
    assert!(Circuit::saw(&c.at_host).contains("CONNECT 12000"), "{:?}", Circuit::saw(&c.at_host));
    assert_eq!(c.host.shape(), "64TCM");
    both_ways(&mut c, 3000);
}

#[test]
fn data_crosses_a_noisy_circuit_at_each_rate() {
    // M.1020's 28 dB at 14 400, and 25 dB at 12 000. The datapump's own
    // tests carry the same with nothing over it (`datapump::v33`); here V.42
    // runs over it as on any call.
    for (ms, snr, rate) in [("V33", 28.0, "CONNECT 14400"), ("V33,0,12000,12000", 25.0, "CONNECT 12000")] {
        let mut c = Circuit::new(snr);
        c.start(ms, ms, "");
        assert!(Circuit::saw(&c.at_caller).contains(rate), "{:?}", Circuit::saw(&c.at_caller));
        both_ways(&mut c, 4000);
    }
}

#[test]
fn hanging_up_one_end_drops_the_other() {
    let mut c = connect("V33", "V33", 45.0);
    c.run_until(1.2, |_| false);
    for b in b"+++" {
        c.caller.feed_dte(*b);
    }
    c.run_until(1.5, |_| false);
    assert_eq!(c.caller.state(), State::OnlineCommand, "{:?}", Circuit::saw(&c.at_caller));
    Circuit::type_at(&mut c.caller, "ATH");
    let gone = c.run_until(10.0, |c| c.caller.state() == State::Command && c.host.state() == State::Command);
    assert!(gone, "host is still {:?} and said {:?}", c.host.state(), Circuit::saw(&c.at_host));
    assert!(Circuit::saw(&c.at_host).contains("NO CARRIER"), "{:?}", Circuit::saw(&c.at_host));
}
