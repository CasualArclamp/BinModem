//! V.92 modem-on-hold between two whole modems (V.92 8.9 and 9.10, V.250
//! 6.8): one end asks with `AT+PMHR`, the other answers as its `+PMHT` says,
//! and the call either waits on hold and comes back, comes back at once after
//! a refusal, or ends when the hold time runs out.
//!
//! The two ends are on a four-wire line at 16 kHz with a round trip of about
//! 0.13 s, as in `v92_call.rs`.

use std::collections::VecDeque;

use modem::{Modem, State};

const FS: f64 = 16_000.0;

struct Pair {
    caller: Modem,
    host: Modem,
    to_host: VecDeque<f64>,
    to_caller: VecDeque<f64>,
    caller_said: Vec<u8>,
    host_said: Vec<u8>,
    /// What each end put on the line, for the stretch [`Pair::record`] asked
    /// for.
    caller_out: Vec<f64>,
    host_out: Vec<f64>,
    recording: bool,
    notes: String,
}

impl Pair {
    /// A V.92 pair with PCM upstream at both ends, not yet dialled.
    fn new() -> Self {
        let mut pair = Self {
            caller: Modem::new(FS),
            host: Modem::new(FS),
            to_host: VecDeque::from(vec![0.0; 1203]),
            to_caller: VecDeque::from(vec![0.0; 917]),
            caller_said: Vec::new(),
            host_said: Vec::new(),
            caller_out: Vec::new(),
            host_out: Vec::new(),
            recording: false,
            notes: String::new(),
        };
        pair.caller.set_pcm_upstream(true);
        pair.host.set_pcm_upstream(true);
        pair.type_caller("AT+MS=V92");
        pair.type_host("AT+MS=V92");
        pair.run(0.05);
        pair
    }

    fn type_at(modem: &mut Modem, line: &str) {
        for b in line.bytes() {
            modem.feed_dte(b);
        }
        modem.feed_dte(b'\r');
    }

    fn type_caller(&mut self, line: &str) {
        Self::type_at(&mut self.caller, line);
    }

    fn type_host(&mut self, line: &str) {
        Self::type_at(&mut self.host, line);
    }

    fn run(&mut self, seconds: f64) {
        for _ in 0..(seconds * FS) as usize {
            let heard = self.to_caller.pop_front().unwrap_or(0.0);
            let out = self.caller.step(heard);
            self.to_host.push_back(out);
            self.caller_said.extend(self.caller.take_dte());
            let heard = self.to_host.pop_front().unwrap_or(0.0);
            let back = self.host.step(heard);
            self.to_caller.push_back(back);
            self.host_said.extend(self.host.take_dte());
            if self.recording {
                self.caller_out.push(out);
                self.host_out.push(back);
            }
        }
        for (who, m) in [("caller", &mut self.caller), ("host", &mut self.host)] {
            for line in m.take_line_notes() {
                self.notes.push_str(&format!("{who}: {line}\n"));
            }
        }
    }

    /// Run until both ends are in data mode on V.92 with no retrain under
    /// way, or `seconds` have gone.
    fn settle(&mut self, seconds: u32) {
        for _ in 0..seconds {
            self.run(1.0);
            self.notes.push_str(&format!(
                "  caller {:?} {}, host {:?} {}\n",
                self.caller.state(),
                self.caller.line_phase(),
                self.host.state(),
                self.host.line_phase()
            ));
            let up = |m: &Modem| m.state() == State::Data && !m.retraining() && m.standard() == "V.92";
            if up(&self.caller) && up(&self.host) {
                return;
            }
        }
    }

    fn connect(&mut self) {
        self.type_host("ATA");
        self.type_caller("ATD5551234");
        self.settle(45);
        assert_eq!((self.caller.state(), self.host.state()), (State::Data, State::Data), "\n{}", self.notes);
        assert_eq!((self.caller.standard(), self.host.standard()), ("V.92", "V.92"), "\n{}", self.notes);
        // V.42 up at both ends, so what crosses is checked.
        self.run(2.0);
        assert!(self.caller.error_controlled() && self.host.error_controlled(), "\n{}", self.notes);
        self.caller_said.clear();
        self.host_said.clear();
    }

    /// `+++` with its guard times either side (V.250 6.1.4, S12 at one
    /// second), from the caller or the server.
    fn escape(&mut self, caller: bool) {
        self.run(1.2);
        let modem = if caller { &mut self.caller } else { &mut self.host };
        for b in b"+++" {
            modem.feed_dte(*b);
        }
        self.run(1.2);
        let modem = if caller { &self.caller } else { &self.host };
        assert_eq!(modem.state(), State::OnlineCommand, "\n{}", self.notes);
        self.caller_said.clear();
        self.host_said.clear();
    }

    fn escape_caller(&mut self) {
        self.escape(true);
    }

    fn escape_host(&mut self) {
        self.escape(false);
    }

    fn caller_saw(&self) -> String {
        String::from_utf8_lossy(&self.caller_said).into_owned()
    }

    fn host_saw(&self) -> String {
        String::from_utf8_lossy(&self.host_said).into_owned()
    }

    /// Run until `modem` has said `wanted`, or `seconds` have gone.
    fn wait_for(&mut self, caller: bool, wanted: &str, seconds: f64) -> bool {
        for _ in 0..(seconds * 10.0) as usize {
            self.run(0.1);
            let saw = if caller { self.caller_saw() } else { self.host_saw() };
            if saw.contains(wanted) {
                return true;
            }
        }
        false
    }
}

/// A block of every octet value, scrambled, so that a byte dropped, doubled
/// or changed anywhere shows.
fn block(length: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.max(1);
    (0..length)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}

/// Send `data` from one end and check the other's terminal gets exactly it.
fn crosses(pair: &mut Pair, from_caller: bool, data: &[u8], what: &str) {
    pair.caller_said.clear();
    pair.host_said.clear();
    let sender = if from_caller { &mut pair.caller } else { &mut pair.host };
    for &b in data {
        sender.feed_dte(b);
    }
    for _ in 0..20 {
        pair.run(0.5);
        let got = if from_caller { &pair.host_said } else { &pair.caller_said };
        if got.len() >= data.len() {
            break;
        }
    }
    let got = if from_caller { &pair.host_said } else { &pair.caller_said };
    assert!(got.as_slice() == data, "{what}: {} octets sent, {} arrived\n{}", data.len(), got.len(), pair.notes);
}

fn rms(x: &[f64]) -> f64 {
    (x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// How much of `x` stands at 2100 Hz: ANSam's tone.
fn at_2100(x: &[f64]) -> f64 {
    let mut d = dsp::ToneDetector::new(2100.0, 30.0, FS);
    for &v in x {
        d.feed(v);
    }
    d.amplitude()
}

/// The whole of it: data, a hold granted for 30 s, four seconds with the
/// caller silent and the server sending ANSam, the call back with `ATO`, and
/// data after -- byte for byte, both ways, with the text the server typed
/// while it was held arriving once the call is back.
#[test]
fn a_v92_call_put_on_hold_waits_quietly_and_comes_back_with_its_data() {
    let mut pair = Pair::new();
    pair.type_host("AT+PMHT=3");
    pair.run(0.1);
    pair.connect();
    crosses(&mut pair, true, &block(600, 1), "before the hold, caller to server");
    crosses(&mut pair, false, &block(600, 2), "before the hold, server to caller");

    pair.escape_caller();
    pair.type_caller("AT+PMHR");
    let granted = pair.wait_for(true, "+PMHR: 3", 10.0);
    assert!(granted, "the caller saw {:?}\n{}", pair.caller_saw(), pair.notes);
    assert!(pair.wait_for(true, "OK", 1.0));
    assert_eq!(pair.caller.hold_state(), Some("on hold (this end away)"));

    // The held server waits out 2 s of silence before ANSam (9.10.2.1).
    pair.run(3.0);
    assert_eq!(pair.host.hold_state(), Some("on hold (holding the far end)"), "\n{}", pair.notes);
    // The server's terminal types while it is held.
    let while_held = b"typed while held".to_vec();
    for &b in &while_held {
        pair.host.feed_dte(b);
    }
    pair.recording = true;
    pair.run(4.0);
    pair.recording = false;
    // The line is quiet from the caller, and ANSam from the server; neither
    // terminal has been told the call has gone.
    assert!(rms(&pair.caller_out) < 1e-6, "the caller sent {}", rms(&pair.caller_out));
    assert!(at_2100(&pair.host_out) > 0.05, "the server sent {} at 2100 Hz", at_2100(&pair.host_out));
    assert!(!pair.caller_saw().contains("NO CARRIER") && !pair.host_saw().contains("NO CARRIER"));
    assert_eq!((pair.caller.state(), pair.host.state()), (State::OnlineCommand, State::Data));

    // Back: the caller's ATO is a retrain, and the call is what it was.
    pair.caller_said.clear();
    pair.type_caller("ATO");
    pair.run(0.5);
    assert!(pair.caller_saw().contains("CONNECT"), "{:?}", pair.caller_saw());
    pair.caller_said.clear();
    pair.settle(30);
    assert!(pair.caller.hold_state().is_none() && pair.host.hold_state().is_none(), "\n{}", pair.notes);
    for _ in 0..10 {
        if pair.caller_said.len() >= while_held.len() {
            break;
        }
        pair.run(0.5);
    }
    assert_eq!(pair.caller_said, while_held, "what the server typed on hold\n{}", pair.notes);
    crosses(&mut pair, true, &block(1500, 3), "after the hold, caller to server");
    crosses(&mut pair, false, &block(1500, 4), "after the hold, server to caller");
    assert!(!pair.caller_saw().contains("NO CARRIER") && !pair.host_saw().contains("NO CARRIER"));
    assert!(pair.notes.contains("V.92 hold: Holding"), "\n{}", pair.notes);
    println!("{}", pair.notes);
}

/// The server may ask too: the digital modem's MHreq, the caller grants it.
#[test]
fn the_server_can_put_the_caller_on_hold() {
    let mut pair = Pair::new();
    pair.type_caller("AT+PMHT=13");
    pair.run(0.1);
    pair.connect();
    pair.escape_host();
    pair.type_host("AT+PMHR");
    assert!(pair.wait_for(false, "+PMHR: 13", 10.0), "the server saw {:?}\n{}", pair.host_saw(), pair.notes);
    pair.run(4.0);
    assert_eq!(pair.caller.hold_state(), Some("on hold (holding the far end)"), "\n{}", pair.notes);
    pair.type_host("ATO");
    pair.settle(30);
    crosses(&mut pair, true, &block(800, 5), "after the hold, caller to server");
    crosses(&mut pair, false, &block(800, 6), "after the hold, server to caller");
}

/// `+PMHT=0` at the far end: MHnack, `+PMHR: 0`, and the call comes back by
/// fast reconnect (MHfrr, ANSam, a retrain) with its data.
#[test]
fn a_refused_hold_comes_back_at_once_with_its_data() {
    let mut pair = Pair::new();
    pair.type_host("AT+PMHT=0");
    pair.run(0.1);
    pair.connect();
    pair.escape_caller();
    pair.type_caller("AT+PMHR");
    assert!(pair.wait_for(true, "+PMHR: 0", 10.0), "the caller saw {:?}\n{}", pair.caller_saw(), pair.notes);
    pair.type_caller("ATO");
    pair.settle(30);
    assert!(pair.notes.contains("V.92 hold: Refused"), "\n{}", pair.notes);
    crosses(&mut pair, true, &block(800, 7), "after the refusal, caller to server");
    crosses(&mut pair, false, &block(800, 8), "after the refusal, server to caller");
    assert!(!pair.caller_saw().contains("NO CARRIER") && !pair.host_saw().contains("NO CARRIER"));
}

/// `+PMHT=1` grants 10 s. Nobody comes back: the held server hangs up when T1
/// has run from the end of its first MHack (9.10.2.1), and the caller a
/// little after, both with NO CARRIER.
#[test]
fn a_hold_that_runs_out_ends_the_call_at_both_ends() {
    let mut pair = Pair::new();
    pair.type_host("AT+PMHT=1");
    pair.run(0.1);
    pair.connect();
    pair.escape_caller();
    pair.type_caller("AT+PMHR");
    assert!(pair.wait_for(true, "+PMHR: 1", 10.0), "the caller saw {:?}\n{}", pair.caller_saw(), pair.notes);
    // Not yet at 8 s.
    pair.run(8.0);
    assert_eq!((pair.caller.state(), pair.host.state()), (State::OnlineCommand, State::Data), "\n{}", pair.notes);
    assert!(pair.wait_for(false, "NO CARRIER", 4.0), "the server saw {:?}\n{}", pair.host_saw(), pair.notes);
    assert!(pair.wait_for(true, "NO CARRIER", 4.0), "the caller saw {:?}\n{}", pair.caller_saw(), pair.notes);
    assert_eq!((pair.caller.state(), pair.host.state()), (State::Command, State::Command));
}

/// `+PMHF` is OK on hold and ERROR otherwise (V.250 6.8.6); `+PMHR` is ERROR
/// with hold disabled (6.8.4) or with no call.
#[test]
fn the_hold_commands_answer_error_where_v250_says() {
    let mut pair = Pair::new();
    pair.type_caller("AT+PMHR");
    pair.run(0.1);
    assert!(pair.caller_saw().contains("ERROR"), "idle: {:?}", pair.caller_saw());
    pair.caller_said.clear();
    pair.type_caller("AT+PMHF");
    pair.run(0.1);
    assert!(pair.caller_saw().contains("ERROR"), "not on hold: {:?}", pair.caller_saw());
    pair.caller_said.clear();
    pair.type_caller("AT+PMH=1");
    pair.type_caller("AT+PMHR");
    pair.run(0.1);
    assert!(pair.caller_saw().ends_with("ERROR\r\n"), "disabled: {:?}", pair.caller_saw());
}
