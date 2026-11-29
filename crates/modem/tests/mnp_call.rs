//! Two modems on MNP: V.42's alternative procedure (Annex A, 10/96) on each
//! modulation that carries V.42, in every class, byte for byte.
//!
//! The host offers MNP only (`+ES=4,4,6`), so it leaves the caller's ODP
//! unanswered. The caller runs V.42's detection phase first (`\N3`), hears
//! no ADP, and sends a link request (7.2.1.2).

use modem::{Modem, State};

const FS: f64 = 16_000.0;

struct Pair {
    caller: Modem,
    host: Modem,
    from_caller: f64,
    from_host: f64,
    at_caller: Vec<u8>,
    at_host: Vec<u8>,
}

impl Pair {
    fn new() -> Self {
        Self { caller: Modem::new(FS), host: Modem::new(FS), from_caller: 0.0, from_host: 0.0, at_caller: Vec::new(), at_host: Vec::new() }
    }

    fn type_at(modem: &mut Modem, line: &str) {
        for b in line.bytes() {
            modem.feed_dte(b);
        }
        modem.feed_dte(b'\r');
    }

    fn run_until(&mut self, seconds: f64, done: &dyn Fn(&Pair) -> bool) -> bool {
        let block = (FS / 10.0) as usize;
        for _ in 0..(seconds * 10.0) as usize {
            for _ in 0..block {
                let (a, b) = (self.from_caller, self.from_host);
                self.from_caller = self.caller.step(b);
                self.from_host = self.host.step(a);
                self.at_caller.extend(self.caller.take_dte());
                self.at_host.extend(self.host.take_dte());
            }
            if done(self) {
                return true;
            }
        }
        false
    }
}

fn text(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|i| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            if i % 3 == 0 { (x >> 16) as u8 } else { b"MNP on a V-series modem. "[i % 25] }
        })
        .collect()
}

/// One call on `carrier` (with its `+MS` rates) in MNP class `class`, 2 to
/// 5, carrying data both ways.
fn call(ms: &str, class: u8, rate: u32) {
    let what = format!("{ms} class {class}");
    let mut p = Pair::new();
    let (mnp, comp) = if class == 5 { (4, 1) } else { (class, 0) };
    Pair::type_at(&mut p.host, &format!("AT+MS={ms};+ES=4,4,6;+MNP={mnp};%C{comp};+ER=1"));
    Pair::type_at(&mut p.caller, &format!("AT\\N3%C1+ER=1;+MS={ms}"));
    Pair::type_at(&mut p.host, "ATA");
    Pair::type_at(&mut p.caller, "ATD5551234");
    let up = p.run_until(40.0, &|p| p.caller.state() == State::Data && p.host.state() == State::Data);
    let saw = String::from_utf8_lossy(&p.at_caller).into_owned();
    assert!(up, "{what}: no connection; caller saw {saw:?}, host saw {:?}, phases {} / {}", String::from_utf8_lossy(&p.at_host), p.caller.error_control_phase(), p.host.error_control_phase());
    assert_eq!(p.caller.rate(), Some(rate), "{what}");
    assert!(saw.contains("+ER: ALT"), "{what}: {saw:?}");
    let want = format!("MNP {class}");
    assert_eq!(p.caller.error_control_detail(), want, "{what}");
    assert_eq!(p.host.error_control_detail(), want, "{what}");
    p.at_caller.clear();
    p.at_host.clear();
    let down = text(3000, u32::from(class));
    let up_ = text(1200, 99);
    for &b in &down {
        p.host.feed_dte(b);
    }
    for &b in &up_ {
        p.caller.feed_dte(b);
    }
    let n = (down.len(), up_.len());
    let done = p.run_until(60.0, &|p| p.at_caller.len() >= n.0 && p.at_host.len() >= n.1);
    assert!(done, "{what}: caller got {} of {}, host {} of {}", p.at_caller.len(), n.0, p.at_host.len(), n.1);
    assert!(p.at_caller == down, "{what}: download corrupted");
    assert!(p.at_host == up_, "{what}: upload corrupted");
}

#[test]
fn mnp_on_v22() {
    for class in 2..=5 {
        call("V22B,0,1200,1200", class, 1200);
    }
}

#[test]
fn mnp_on_v22bis() {
    for class in 2..=5 {
        call("V22B,0", class, 2400);
    }
}

#[test]
fn mnp_on_v32() {
    for class in 2..=5 {
        call("V32", class, 9600);
    }
}

#[test]
fn mnp_on_v32bis() {
    for class in 2..=5 {
        call("V32B", class, 14_400);
    }
}

#[test]
fn mnp_on_v34() {
    for class in 2..=5 {
        call("V34", class, 33_600);
    }
}

#[test]
fn lapm_stays_the_default_between_two_modems_that_both_allow_mnp() {
    let mut p = Pair::new();
    Pair::type_at(&mut p.host, "AT\\N3+MS=V32B");
    Pair::type_at(&mut p.caller, "AT\\N3+MS=V32B");
    Pair::type_at(&mut p.host, "ATA");
    Pair::type_at(&mut p.caller, "ATD5551234");
    assert!(p.run_until(30.0, &|p| p.caller.state() == State::Data && p.host.state() == State::Data));
    assert!(p.caller.error_control_detail().starts_with("V.42"), "{}", p.caller.error_control_detail());
}
