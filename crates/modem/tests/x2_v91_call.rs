//! Two of these modems on a G.711 call, as two `modem-sip` processes are:
//! each hands the far end's G.711 octets to the modem as levels and sends
//! its own levels as octets, and everything else crosses as audio through
//! the same codec.
//!
//! - x2: one end dials with `ATS70=2` and `+MS=V34`, as a Courier without
//!   V.90 does; the other answers as a V.90 server with `ATS70=1`. And the
//!   same with `+MS=X2` at both ends.
//! - V.91: both ends with `+MS=V91`, both digital.

use std::collections::VecDeque;

use datapump::v90::network::Network;
use datapump::v90::ucode::Law as Ucodes;
use modem::{Modem, State};
use sip::Law;
use sip::g711::{decode_into, encode_into};

/// One line sample to a G.711 sample: both ends run at the network's rate,
/// as a SIP line does when nothing resamples.
const FS: f64 = 8000.0;

fn type_at(modem: &mut Modem, line: &str) {
    for b in line.bytes() {
        modem.feed_dte(b);
    }
    modem.feed_dte(b'\r');
}

/// One end of a G.711 call: what it sends, as octets, for one sample.
fn send(modem: &mut Modem, heard: u8) -> (u8, Vec<u8>) {
    let mut level = Vec::with_capacity(1);
    decode_into(Law::Mu, &[heard], &mut level);
    let levels = [f64::from(level[0])];
    modem.give_network_levels(&levels);
    let out = modem.step(levels[0]) as f32;
    let drive = if modem.exact_levels() { 1.0 } else { 0.1 };
    let said = match modem.take_network_levels() {
        Some(exact) if exact.len() == 1 => exact[0] as f32,
        _ => out * drive,
    };
    let mut octet = Vec::with_capacity(1);
    encode_into(Law::Mu, &[said], &mut octet);
    (octet[0], modem.take_dte())
}

struct Pair {
    caller: Modem,
    host: Modem,
    to_host: VecDeque<u8>,
    to_caller: VecDeque<u8>,
    caller_said: Vec<u8>,
    host_said: Vec<u8>,
}

impl Pair {
    /// `delay` octets each way.
    fn new(delay: usize) -> Self {
        Self {
            caller: Modem::new(FS),
            host: Modem::new(FS),
            to_host: vec![0xff; delay].into(),
            to_caller: vec![0xff; delay + 13].into(),
            caller_said: Vec::new(),
            host_said: Vec::new(),
        }
    }

    fn run(&mut self, seconds: f64) {
        for _ in 0..(seconds * FS) as usize {
            let (o, said) = send(&mut self.caller, self.to_caller.pop_front().unwrap_or(0xff));
            self.to_host.push_back(o);
            self.caller_said.extend(said);
            let (o, said) = send(&mut self.host, self.to_host.pop_front().unwrap_or(0xff));
            self.to_caller.push_back(o);
            self.host_said.extend(said);
        }
    }

    fn run_until_both_online(&mut self, seconds: f64) {
        for _ in 0..(seconds * 10.0) as usize {
            self.run(0.1);
            if self.caller.state() == State::Data && self.host.state() == State::Data {
                return;
            }
        }
    }

    fn texts_cross(&mut self) {
        self.run(2.0);
        for b in b"from the caller, whole" {
            self.caller.feed_dte(*b);
        }
        for b in b"from the host, whole" {
            self.host.feed_dte(*b);
        }
        self.run(3.0);
        let host = String::from_utf8_lossy(&self.host_said).into_owned();
        let caller = String::from_utf8_lossy(&self.caller_said).into_owned();
        assert!(host.contains("from the caller, whole"), "the host saw {host:?}");
        assert!(caller.contains("from the host, whole"), "the caller saw {caller:?}");
    }
}

#[test]
fn two_of_these_connect_on_v91_over_g711_and_carry_text() {
    let mut pair = Pair::new(160);
    type_at(&mut pair.host, "AT+MS=V91");
    type_at(&mut pair.caller, "AT+MS=V91");
    pair.run(0.05);
    type_at(&mut pair.host, "ATA");
    type_at(&mut pair.caller, "ATD100");
    pair.run_until_both_online(20.0);
    let said = String::from_utf8_lossy(&pair.caller_said).into_owned();
    assert_eq!(pair.caller.state(), State::Data, "the caller saw {said:?} at {}", pair.caller.line_phase());
    assert_eq!(pair.host.state(), State::Data, "the host is at {}", pair.host.line_phase());
    assert_eq!(pair.caller.standard(), "V.91");
    assert_eq!(pair.host.standard(), "V.91");
    // G.711 through 16-bit linear turns mu-law's negative zero positive, so
    // the route is not unrestricted and transparent mode is not granted;
    // Ucode 1 to 124 in every interval is 62 666 bit/s.
    assert_eq!(pair.caller.rate(), Some(62_666));
    assert_eq!(pair.caller.transmit_rate(), Some(62_666));
    assert!(said.contains("CONNECT 62666"), "{said:?}");
    pair.texts_cross();
}

/// A V.91 caller and an answerer that offers V.34 alone: no PCM category
/// comes back, and the call is V.34's.
#[test]
fn a_v91_caller_meets_a_v34_answerer_as_v34() {
    let mut pair = Pair::new(40);
    type_at(&mut pair.host, "AT+MS=V34");
    type_at(&mut pair.caller, "AT+MS=V91");
    pair.run(0.05);
    type_at(&mut pair.host, "ATA");
    type_at(&mut pair.caller, "ATD100");
    pair.run_until_both_online(20.0);
    assert_eq!(pair.caller.state(), State::Data, "{}", pair.caller.line_phase());
    assert_eq!(pair.caller.standard(), "V.34");
}

/// The x2 client dialling the x2 server, both of them these modems: the
/// caller's line through a codec and a loop at 16 kHz, the server on the
/// network's side handing over its codewords.
#[test]
fn an_x2_client_dials_the_x2_server_and_carries_text() {
    x2_call(&["AT+MS=V90", "ATS70=1"], &["AT+MS=V34", "ATS70=2"], "x2");
}

/// The same call with x2 as a modulation of its own: `+MS=X2` at both ends,
/// and S70 left at nought.
#[test]
fn ms_x2_is_x2_at_both_ends_with_s70_clear() {
    x2_call(&["AT+MS=X2"], &["AT+MS=X2"], "x2");
}

/// An x2 server called by a modem with no x2 gives it V.34.
#[test]
fn an_ms_x2_server_gives_a_v34_caller_v34() {
    x2_call(&["AT+MS=X2"], &["AT+MS=V34"], "V.34");
}

fn x2_call(host_typed: &[&str], caller_typed: &[&str], standard: &str) {
    const LINE: f64 = 16_000.0;
    let mut net = Network::new(Ucodes::Mu, LINE).with_delay(0.015, LINE).with_noise(1e-5);
    let mut caller = Modem::new(LINE);
    let mut host = Modem::new(FS);
    for line in host_typed {
        type_at(&mut host, line);
    }
    for line in caller_typed {
        type_at(&mut caller, line);
    }
    type_at(&mut host, "ATA");
    type_at(&mut caller, "ATD100");
    let (mut caller_said, mut host_said) = (Vec::new(), Vec::new());
    let mut up = Vec::new();
    let mut run = |seconds: f64, caller: &mut Modem, host: &mut Modem, caller_said: &mut Vec<u8>, host_said: &mut Vec<u8>| {
        for _ in 0..(seconds * FS) as usize {
            let heard = net.up(&up);
            up.clear();
            host.give_network_levels(&[heard]);
            let out = host.step(heard);
            let level = match host.take_network_levels() {
                Some(exact) if exact.len() == 1 => exact[0],
                _ => out * if host.exact_levels() { 1.0 } else { 0.1 },
            };
            host_said.extend(host.take_dte());
            for x in net.down(level) {
                up.push(caller.step(x));
                caller_said.extend(caller.take_dte());
            }
        }
    };
    for _ in 0..400 {
        run(0.1, &mut caller, &mut host, &mut caller_said, &mut host_said);
        if caller.state() == State::Data && host.state() == State::Data {
            break;
        }
    }
    let said = String::from_utf8_lossy(&caller_said).into_owned();
    assert_eq!(caller.state(), State::Data, "the caller saw {said:?} at {}", caller.line_phase());
    assert_eq!(host.state(), State::Data, "the host is at {}", host.line_phase());
    assert_eq!(caller.standard(), standard);
    assert_eq!(host.standard(), standard);
    let down = caller.rate().expect("a rate");
    assert!(down > if standard == "x2" { 32_000 } else { 20_000 }, "{down}");
    assert!(said.contains(&format!("CONNECT {down}")), "{said:?}");
    run(2.0, &mut caller, &mut host, &mut caller_said, &mut host_said);
    for b in b"up through x2" {
        caller.feed_dte(*b);
    }
    for b in b"down through x2" {
        host.feed_dte(*b);
    }
    run(3.0, &mut caller, &mut host, &mut caller_said, &mut host_said);
    let h = String::from_utf8_lossy(&host_said).into_owned();
    let c = String::from_utf8_lossy(&caller_said).into_owned();
    assert!(h.contains("up through x2"), "the host saw {h:?}");
    assert!(c.contains("down through x2"), "the caller saw {c:?}");
    if standard == "x2" {
        // The scope of the client: PCM samples in pairs, in the data levels.
        assert!(caller.states() > 16, "{} levels", caller.states());
        let mut seen = Vec::new();
        for _ in 0..200 {
            run(0.002, &mut caller, &mut host, &mut caller_said, &mut host_said);
            let (x, y) = caller.constellation_point().expect("a pair of samples");
            assert!(x.abs() < 1.2 && y.abs() < 1.2, "({x}, {y}) is off the scope");
            if !seen.iter().any(|&(a, b): &(f64, f64)| (a - x).abs() < 1e-3 && (b - y).abs() < 1e-3) {
                seen.push((x, y));
            }
        }
        assert!(seen.len() > 100, "{} different points of 200", seen.len());
    }
}
