//! V.23 and V.26 calls, driven from the terminal with `+MS`.
//!
//! Each end is a whole modem: AT commands in, a dial and an answer, and text
//! typed at one end that has to come out at the other. The line is a pair of
//! wires with no loss, as in `bell_call.rs`, except for V.26 ter, which gets
//! a hybrid's echo to cancel.

use modem::{Modem, State};

const FS: f64 = 16_000.0;

struct Pair {
    caller: Modem,
    host: Modem,
    from_caller: f64,
    from_host: f64,
    at_caller: Vec<u8>,
    at_host: Vec<u8>,
    /// Each end's own signal, as it comes back to it.
    echo: f64,
}

impl Pair {
    fn new(echo: f64) -> Self {
        Self {
            caller: Modem::new(FS),
            host: Modem::new(FS),
            from_caller: 0.0,
            from_host: 0.0,
            at_caller: Vec::new(),
            at_host: Vec::new(),
            echo,
        }
    }

    fn type_at(modem: &mut Modem, line: &str) {
        for b in line.bytes() {
            modem.feed_dte(b);
        }
        modem.feed_dte(b'\r');
    }

    fn run(&mut self, seconds: f64) {
        for _ in 0..(seconds * FS) as usize {
            let (a, b) = (self.from_caller, self.from_host);
            self.from_caller = self.caller.step(b + self.echo * a);
            self.from_host = self.host.step(a + self.echo * b);
            self.at_caller.extend(self.caller.take_dte());
            self.at_host.extend(self.host.take_dte());
        }
    }

    fn caller_saw(&self) -> String {
        String::from_utf8_lossy(&self.at_caller).into_owned()
    }

    fn host_saw(&self) -> String {
        String::from_utf8_lossy(&self.at_host).into_owned()
    }

    fn call_on(echo: f64, caller_ms: &str, host_ms: &str, seconds: f64) -> Self {
        let mut p = Self::new(echo);
        Self::type_at(&mut p.host, &format!("AT+MS={host_ms}"));
        Self::type_at(&mut p.caller, &format!("AT+MS={caller_ms}"));
        p.run(0.01);
        Self::type_at(&mut p.host, "ATA");
        Self::type_at(&mut p.caller, "ATD5551234");
        p.run(seconds);
        assert_eq!(p.caller.state(), State::Data, "caller: {:?} at {}", p.caller_saw(), p.caller.line_phase());
        assert_eq!(p.host.state(), State::Data, "host: {:?} at {}", p.host_saw(), p.host.line_phase());
        p
    }

    fn call(caller_ms: &str, host_ms: &str, seconds: f64) -> Self {
        Self::call_on(0.0, caller_ms, host_ms, seconds)
    }

    /// Type at each end in turn and see it come out at the other.
    fn converse(&mut self, settle: f64, wait: f64) {
        self.run(settle);
        self.at_caller.clear();
        self.at_host.clear();
        for b in b"cactus\r\n" {
            self.caller.feed_dte(*b);
        }
        self.run(wait);
        assert!(self.host_saw().contains("cactus"), "host saw {:?}", self.host_saw());
        for b in b"Password:" {
            self.host.feed_dte(*b);
        }
        self.run(wait);
        assert!(self.caller_saw().contains("Password:"), "caller saw {:?}", self.caller_saw());
    }
}

#[test]
fn v23c_is_videotex_the_caller_receives_1200() {
    let mut p = Pair::call("V23C", "V23C", 10.0);
    assert_eq!(p.caller.standard(), "V.23");
    assert_eq!(p.caller.rate(), Some(1200));
    assert_eq!(p.caller.transmit_rate(), Some(75));
    assert_eq!(p.host.rate(), Some(75));
    assert_eq!(p.host.transmit_rate(), Some(1200));
    assert!(p.caller_saw().contains("1200"), "{:?}", p.caller_saw());
    assert!(!p.caller.error_controlled());
    p.converse(0.2, 2.0);
}

#[test]
fn v23c_the_receive_rates_turn_it_round() {
    // V.250 6.4.1: <max_rx_rate> of 75 at the caller, 1200 at the host.
    let mut p = Pair::call("V23C,0,0,1200,0,75", "V23C,0,0,1200,0,1200", 10.0);
    assert_eq!(p.caller.rate(), Some(75));
    assert_eq!(p.caller.transmit_rate(), Some(1200));
    assert_eq!(p.host.rate(), Some(1200));
    p.converse(0.2, 2.0);
}

#[test]
fn v23c_held_to_600_is_mode_1() {
    let mut p = Pair::call("V23C,0,0,600", "V23C,0,0,600", 10.0);
    assert_eq!(p.caller.rate(), Some(600));
    p.converse(0.2, 2.0);
}

#[test]
fn v23s_takes_turns_at_1200() {
    let mut p = Pair::call("V23S", "V23S", 10.0);
    assert_eq!(p.caller.rate(), Some(1200));
    assert_eq!(p.caller.transmit_rate(), Some(1200));
    assert!(!p.caller.error_controlled(), "error control over half duplex");
    p.converse(0.2, 1.0);
}

#[test]
fn v26_on_four_wires_at_2400() {
    for carrier in ["V26", "V26ALTB"] {
        let mut p = Pair::call(carrier, carrier, 8.0);
        assert_eq!(p.caller.standard(), "V.26");
        assert_eq!(p.caller.rate(), Some(2400));
        // Duplex and synchronous, so V.42 runs over it.
        p.converse(2.0, 1.0);
    }
}

#[test]
fn v26b_takes_turns_at_2400_and_at_1200() {
    let mut p = Pair::call("V26B", "V26B", 10.0);
    assert_eq!(p.caller.standard(), "V.26 bis");
    assert_eq!(p.caller.rate(), Some(2400));
    assert!(!p.caller.error_controlled(), "error control over half duplex");
    p.converse(0.2, 1.0);

    let mut p = Pair::call("V26B,1,0,1200", "V26B,1,0,1200", 10.0);
    assert_eq!(p.caller.rate(), Some(1200));
    p.converse(0.2, 1.0);
}

#[test]
fn v26t_on_two_wires_with_echo() {
    let mut p = Pair::call_on(0.25, "V26T", "V26T", 14.0);
    assert_eq!(p.caller.standard(), "V.26 ter");
    assert_eq!(p.caller.rate(), Some(2400));
    assert_eq!(p.host.rate(), Some(2400));
    p.converse(2.0, 1.0);
}

#[test]
fn v26t_held_to_1200_at_one_end() {
    let mut p = Pair::call_on(0.25, "V26T,1,0,1200", "V26T", 14.0);
    assert_eq!(p.caller.rate(), Some(1200));
    assert_eq!(p.host.rate(), Some(1200));
    p.converse(2.0, 1.5);
}

#[test]
fn an_automode_caller_hears_a_v23_answer() {
    // V.32bis with automode dials a videotex service: the plain answer tone,
    // which sends it on to V.32bis's start-up and its ear for an answerer
    // from before V.8, then 1300 Hz at mark, and it becomes a V.23 terminal.
    let mut p = Pair::call("V32B", "V23C", 16.0);
    assert_eq!(p.caller.standard(), "V.23");
    assert_eq!(p.caller.rate(), Some(1200));
    p.converse(0.2, 2.0);
}

#[test]
fn an_automode_answerer_offers_v23_and_v26_ter() {
    // A V.22bis answerer with automode, called by a V.23 terminal and by a
    // V.26 ter modem, reaches each in its list of offers.
    let mut p = Pair::call("V23C", "V22B", 30.0);
    assert_eq!(p.host.standard(), "V.23");
    assert_eq!(p.host.transmit_rate(), Some(1200));
    p.converse(0.2, 2.0);

    let mut p = Pair::call_on(0.25, "V26T", "V22B", 40.0);
    assert_eq!(p.host.standard(), "V.26 ter");
    p.converse(2.0, 1.0);
}

#[test]
fn v26t_over_g711_with_delay() {
    // A SIP line: G.711 mu-law at 8 kHz, a one-way delay, and the window's
    // drive of a tenth. The calling end used to lose the answering end in
    // the 25 ms gap before its scrambled zeros (6.3.1.3.1 b) and never find
    // it again: it stayed at "awaiting zeros", and the answering end at
    // "scrambled zeros". 15 and 20 ms were the delays that did it. Behind
    // two jitter buffers the delay is 350 ms, and the round trip is then as
    // long as the calling end's echo cancellation sequence: it trained while
    // the answering end's zeros were still arriving.
    fn g711(x: f64) -> f64 {
        let v = (x * 32767.0).clamp(-32768.0, 32767.0) as i16;
        f64::from(sip::g711::ulaw_decode(sip::g711::ulaw_encode(v))) / 32767.0
    }
    const FS: f64 = 8000.0;
    for delay_ms in [15.0, 20.0, 60.0, 200.0, 350.0, 500.0] {
        let mut caller = Modem::new(FS);
        let mut host = Modem::new(FS);
        Pair::type_at(&mut caller, "AT+MS=V26T");
        Pair::type_at(&mut host, "AT+MS=V26T");
        Pair::type_at(&mut host, "ATA");
        Pair::type_at(&mut caller, "ATD5551234");
        let delay = (delay_ms * FS / 1000.0) as usize;
        let mut to_host = std::collections::VecDeque::from(vec![0.0; delay]);
        let mut to_caller = std::collections::VecDeque::from(vec![0.0; delay]);
        let (mut from_caller, mut from_host) = (0.0, 0.0);
        for _ in 0..(30.0 * FS) as usize {
            to_host.push_back(g711(0.1 * from_caller));
            to_caller.push_back(g711(0.1 * from_host));
            from_caller = caller.step(to_caller.pop_front().unwrap_or(0.0));
            from_host = host.step(to_host.pop_front().unwrap_or(0.0));
            caller.take_dte();
            host.take_dte();
        }
        assert_eq!(caller.state(), State::Data, "{delay_ms} ms: caller at {}", caller.line_phase());
        assert_eq!(host.state(), State::Data, "{delay_ms} ms: host at {}", host.line_phase());
        // And V.42 is on: the detection phase waits a round trip longer.
        assert!(caller.error_controlled() && host.error_controlled(), "{delay_ms} ms: no error control");
    }
}
