//! A call that loses the line for a moment and has to come through it.
//!
//! A SIP route drops packets in bursts. The far end's jitter buffer then
//! plays silence, and on resynchronisation it can also slip in time. A modem
//! on copper met the same thing as a "hit". The call must not end on one.

use modem::{Modem, State};

const FS: f64 = 16_000.0;

/// What the dip does to the line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Dip {
    /// Silence both ways, then the line as it was.
    Silence,
    /// Silence both ways, and the line comes back this many samples late.
    Slip(usize),
}

#[derive(Debug)]
pub struct Outcome {
    pub connected: bool,
    /// Both ends in data state at the end.
    pub survived: bool,
    /// The text typed after the dip, as each end received it.
    pub at_host: Vec<u8>,
    pub at_caller: Vec<u8>,
    pub notes: Vec<String>,
}

/// Two modems, a call in `ms` (an `AT+MS=` argument), a dip of `dip_ms`
/// that starts 3 s after both are in data state, and text typed after it.
pub fn call_with_dip(ms: &str, setup: &str, dip_ms: usize, kind: Dip, after_s: f64) -> Outcome {
    let mut caller = Modem::new(FS);
    let mut host = Modem::new(FS);
    for m in [&mut caller, &mut host] {
        for b in format!("AT{setup}+MS={ms}\r").bytes() {
            m.feed_dte(b);
        }
        m.take_dte();
    }
    for b in b"ATA\r" {
        host.feed_dte(*b);
    }
    for b in b"ATD5551234\r" {
        caller.feed_dte(*b);
    }
    let mut out = Outcome { connected: false, survived: false, at_host: Vec::new(), at_caller: Vec::new(), notes: Vec::new() };
    let (mut from_caller, mut from_host) = (0.0, 0.0);
    let mut up_at: Option<usize> = None;
    let dip = (dip_ms as f64 * FS / 1000.0) as usize;
    let slip = if let Dip::Slip(n) = kind { n } else { 0 };
    let mut delay_c: std::collections::VecDeque<f64> = std::collections::VecDeque::new();
    let mut delay_h: std::collections::VecDeque<f64> = std::collections::VecDeque::new();
    let mut typed = false;
    let mut carriers = (true, true);
    let text: Vec<u8> = b"The quick brown fox jumps over the lazy dog. ".repeat(6);
    let mut end_at = usize::MAX;
    for i in 0..(180.0 * FS) as usize {
        let (mut a, mut b) = (from_caller, from_host);
        if let Some(t) = up_at.and_then(|up| i.checked_sub(up)) {
            let start = (3.0 * FS) as usize;
            if t >= start && t < start + dip {
                a = 0.0;
                b = 0.0;
            } else if t >= start + dip && slip > 0 {
                delay_c.push_back(a);
                delay_h.push_back(b);
                a = if delay_c.len() > slip { delay_c.pop_front().unwrap() } else { 0.0 };
                b = if delay_h.len() > slip { delay_h.pop_front().unwrap() } else { 0.0 };
            }
            if t == start + dip + (1.0 * FS) as usize && !typed {
                typed = true;
                caller.take_dte();
                host.take_dte();
                for &c in &text {
                    caller.feed_dte(c);
                    host.feed_dte(c);
                }
                end_at = i + (after_s * FS) as usize;
            }
        }
        from_caller = caller.step(b);
        from_host = host.step(a);
        // The detectors, for whoever reads a failure.
        if out.connected && (caller.carrier(), host.carrier()) != carriers && out.notes.len() < 40 {
            carriers = (caller.carrier(), host.carrier());
            let t = up_at.map_or(0.0, |u| (i as f64 - u as f64) / FS - 3.0);
            out.notes.push(format!("{t:.2} s from the dip: carrier at caller {}, at host {}", carriers.0, carriers.1));
        }
        if up_at.is_none() && caller.state() == State::Data && host.state() == State::Data && caller.rate().is_some() && host.rate().is_some() {
            // Let error control settle before the clock for the dip starts.
            up_at = Some(i + (4.0 * FS) as usize);
            out.connected = true;
        }
        if let Some(up) = up_at
            && i < up
        {
            continue;
        }
        if typed {
            out.at_caller.extend(caller.take_dte());
            out.at_host.extend(host.take_dte());
            let got = |v: &Vec<u8>| v.windows(text.len()).any(|w| w == &text[..]);
            if got(&out.at_caller) && got(&out.at_host) {
                out.survived = true;
                out.notes.push(format!("text through {:.1} s after the dip", (i + (after_s * FS) as usize - end_at) as f64 / FS + 1.0));
                break;
            }
            if caller.state() != State::Data || host.state() != State::Data {
                out.notes.push(format!("call ended {:.1} s after the dip: caller {:?} host {:?}", (i + (after_s * FS) as usize - end_at) as f64 / FS + 1.0, caller.state(), host.state()));
                break;
            }
        } else if out.connected && (caller.state() != State::Data || host.state() != State::Data) {
            let t = up_at.map_or(0.0, |u| (i as f64 - u as f64) / FS - 3.0);
            out.notes.push(format!("call ended {t:.2} s from the dip start: caller {:?} host {:?}", caller.state(), host.state()));
            break;
        }
        if i > end_at {
            out.notes.push("text did not arrive in time".to_owned());
            break;
        }
    }
    out
}

fn comes_through(ms: &str) {
    // A second of silence: a burst of lost packets on a SIP route. More than
    // any carrier detector here rides out by itself, and less than S10.
    let o = call_with_dip(ms, "", 1000, Dip::Silence, 30.0);
    assert!(o.connected, "{ms}: no connection: {o:?}");
    assert!(o.survived, "{ms}: a second of silence ended the call: {:?}", o.notes);
}

#[test]
fn a_v22bis_call_comes_through_a_second_of_silence() {
    // Automode off: with it on, two of these agree on something faster.
    comes_through("V22B,0");
}

#[test]
fn a_v32bis_call_comes_through_a_second_of_silence() {
    comes_through("V32B,0");
}

#[test]
fn a_v34_call_comes_through_a_second_of_silence() {
    comes_through("V34");
}

#[test]
fn a_v90_call_comes_through_a_second_of_silence() {
    comes_through("V90");
}

#[test]
fn the_line_coming_back_late_is_come_through_too() {
    // A jitter buffer that emptied does not always pick up where it left
    // off: here the line is 20 ms later after the dip than before it.
    let o = call_with_dip("V34", "", 300, Dip::Slip(320), 30.0);
    assert!(o.survived, "{:?}", o.notes);
}

#[test]
fn s10_is_how_long_the_call_is_held() {
    // V.250 6.3.12. Two tenths of a second is less than the dip, so the
    // call ends; the default, 1.4 s, is more, and it does not.
    let o = call_with_dip("V22B,0", "S10=2", 1000, Dip::Silence, 10.0);
    assert!(o.connected, "{o:?}");
    assert!(!o.survived, "S10=2 held the call through a second of silence");
    assert!(o.notes.iter().any(|n| n.contains("call ended")), "{:?}", o.notes);
}

#[test]
fn a_line_that_stays_silent_still_ends_the_call() {
    // The hold time is not a way to never hang up: a far end that has gone
    // is gone 1.4 s after the detector says so. V.32 is the one to ask,
    // because it starts a retrain in the silence, and a retrain used to
    // excuse a missing carrier for as long as it ran -- a minute.
    for ms in ["V22B,0", "V32B,0", "V34"] {
        let o = call_with_dip(ms, "", 20_000, Dip::Silence, 10.0);
        assert!(o.connected, "{ms}: {o:?}");
        assert!(!o.survived, "{ms}: twenty seconds of silence and the call is still up");
        let ended_soon = o.notes.iter().any(|n| {
            n.strip_prefix("call ended ")
                .and_then(|n| n.split(" s from the dip start").next())
                .and_then(|t| t.parse::<f64>().ok())
                .is_some_and(|t| t < 3.0)
        });
        assert!(ended_soon, "{ms}: {:?}", o.notes);
    }
}

/// Not a test of anything: a table, for whoever is working on this.
///
/// `cargo test --release -p modem --test line_dip survey -- --ignored --nocapture`
#[test]
#[ignore = "a survey that prints a table"]
fn survey() {
    let modes: Vec<String> = std::env::var("DIP_MODES")
        .unwrap_or_else(|_| "V34;V32B;V32,0,9600,9600;V22B;V90".to_owned())
        .split(';')
        .map(str::to_owned)
        .collect();
    let dips: Vec<usize> = std::env::var("DIP_MS")
        .unwrap_or_else(|_| "20,100,300,1000,3000".to_owned())
        .split(',')
        .filter_map(|s| s.parse().ok())
        .collect();
    let slip: usize = std::env::var("DIP_SLIP").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    for mode in &modes {
        for &d in &dips {
            let kind = if slip > 0 { Dip::Slip(slip) } else { Dip::Silence };
            let o = call_with_dip(mode, "", d, kind, 60.0);
            println!("{mode:>18} dip {d:>5} ms {kind:?}: connected {} survived {} {:?}", o.connected, o.survived, o.notes);
        }
    }
}
