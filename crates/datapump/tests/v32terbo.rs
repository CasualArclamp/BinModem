//! V.32terbo calls between two BinModem ends, over a two-wire line.
//!
//! V.32terbo adds 16 800 and 19 200 bit/s to V.32bis. The rate bits are B13
//! and B14 of the V.32bis rate signal. A V.32bis far end ignores these bits.
//! Thus, it connects at 14 400 or less.

use datapump::v32::startup::{Modem, Rates, Role, Status, rate_signal};

const FS: f64 = 16_000.0;
/// Reflection off the hybrid: 20 dB down.
///
/// The 12 dB echo of `v32_call.rs`, 8 dB above the far end, limits even
/// 14 400 to 9600 at present. That is a limit of the echo canceller, not of
/// V.32terbo.
const ECHO: f64 = 0.1;
/// The far end after the network: 6 dB down.
const FAR: f64 = 0.5;

/// Some data that is not periodic.
fn payload(n: usize) -> Vec<u8> {
    let mut x = 0x2545_f491u32;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}

/// `bytes` read from `shift` bits in, most significant bit first, as the
/// receiver packs them.
fn shift_by(bytes: &[u8], shift: u32) -> Vec<u8> {
    bytes
        .windows(2)
        .map(|w| ((u16::from(w[0]) << 8 | u16::from(w[1])) << shift >> 8) as u8)
        .collect()
}

fn contains_at_any_bit_offset(haystack: &[u8], needle: &[u8]) -> bool {
    (0..8).any(|shift| {
        let shifted = shift_by(haystack, shift);
        shifted.windows(needle.len()).any(|w| w == needle)
    })
}

/// Where the start of `needle` is in `haystack`, and how many bytes after it
/// are different, at the bit offset where the start is.
fn byte_errors(haystack: &[u8], needle: &[u8]) -> Option<(usize, usize)> {
    for shift in 0..8 {
        let shifted = shift_by(haystack, shift);
        if let Some(at) = shifted.windows(16).position(|w| w == &needle[..16]) {
            let wrong = needle
                .iter()
                .enumerate()
                .filter(|&(i, b)| shifted.get(at + i) != Some(b))
                .count();
            return Some((at, wrong));
        }
    }
    None
}

/// Run a call with an offer at each end.
///
/// Gives the rate each end connected at, the bit/s that the calling end
/// received in one second of scrambled ones, and what each end received.
fn exchange(calling: u16, answering: u16, data: &[u8]) -> (u32, u32, f64, Vec<u8>, Vec<u8>) {
    let mut caller = Modem::new(Role::Calling, calling, FS);
    let mut host = Modem::new(Role::Answering, answering, FS);
    let (mut from_caller, mut from_host) = (0.0, 0.0);
    let (mut at_caller, mut at_host) = (Vec::new(), Vec::new());
    let (mut sent, mut settled) = (false, f64::NAN);
    let (mut counting_from, mut counted) = (f64::NAN, 0usize);

    for i in 0..(30.0 * FS) as usize {
        let (a, b) = (from_caller, from_host);
        from_caller = caller.step(b * FAR + a * ECHO);
        from_host = host.step(a * FAR + b * ECHO);
        let now = i as f64 / FS;

        let arrived = caller.take_bytes();
        let bits = arrived.len() * 8;
        at_caller.extend(arrived);
        at_host.extend(host.take_bytes());

        let up = matches!(caller.status(), Status::Connected(_))
            && matches!(host.status(), Status::Connected(_));
        if up && settled.is_nan() {
            settled = now;
        }
        if up && now > settled + 0.5 {
            if counting_from.is_nan() {
                counting_from = now;
            } else if now < counting_from + 1.0 {
                counted += bits;
            }
        }
        if up && !sent && now > settled + 1.5 {
            sent = true;
            caller.send(data);
            host.send(data);
        }
    }

    let rate = |m: &Modem| match m.status() {
        Status::Connected(r) => r,
        other => panic!("the call did not connect: {other:?}"),
    };
    (rate(&caller), rate(&host), counted as f64, at_caller, at_host)
}

/// One call at `highest`, with the two ends offering 4800 to `highest`.
fn call_at(highest: u32) {
    let offer = rate_signal(Rates::between(4800, highest));
    let data = payload(4000);
    let (calling, answering, bits, at_caller, at_host) = exchange(offer, offer, &data);
    assert_eq!((calling, answering), (highest, highest), "the two ends did not settle on {highest}");
    let want = f64::from(highest);
    assert!(
        (want * 0.95..want * 1.05).contains(&bits),
        "the line carried {bits:.0} bit/s, which is not {highest}"
    );
    println!(
        "{highest}: (start, bytes wrong) host {:?} caller {:?}",
        byte_errors(&at_host, &data),
        byte_errors(&at_caller, &data)
    );
    assert!(contains_at_any_bit_offset(&at_host, &data), "the answering end lost data at {highest}");
    assert!(contains_at_any_bit_offset(&at_caller, &data), "the calling end lost data at {highest}");
}

#[test]
fn two_v32terbo_ends_connect_at_19200() {
    call_at(19_200);
}

#[test]
fn two_v32terbo_ends_limited_to_16800_connect_at_16800() {
    call_at(16_800);
}

#[test]
fn a_v32bis_far_end_gets_14400() {
    let terbo = rate_signal(Rates::between(4800, 19_200));
    let bis = rate_signal(Rates::between(4800, 14_400));
    let data = payload(1000);
    for (calling, answering) in [(terbo, bis), (bis, terbo)] {
        let (a, b, _, at_caller, at_host) = exchange(calling, answering, &data);
        assert_eq!((a, b), (14_400, 14_400));
        assert!(contains_at_any_bit_offset(&at_host, &data));
        assert!(contains_at_any_bit_offset(&at_caller, &data));
    }
}

#[test]
fn the_rate_signal_puts_16800_in_b13_and_19200_in_b14() {
    let bis = rate_signal(Rates::between(4800, 14_400));
    let terbo = rate_signal(Rates::between(4800, 19_200));
    assert_eq!(terbo ^ bis, 1 << (15 - 13) | 1 << (15 - 14));
    // The E words of the Agere modem: F993 at 19 200 and F995 at 16 800, with
    // B0 as the top bit, as here.
    let e = |rate| datapump::v32::startup::end_signal(rate_signal(Rates::only(rate)));
    assert_eq!(e(19_200), 0xf993, "{:016b}", e(19_200));
    assert_eq!(e(16_800), 0xf995, "{:016b}", e(16_800));
}

#[test]
#[ignore = "a trace for a person to read"]
fn trace() {
    let hi: u32 = std::env::var("HI").ok().and_then(|s| s.parse().ok()).unwrap_or(14_400);
    let offer = rate_signal(Rates::between(4800, hi));
    let mut caller = Modem::new(Role::Calling, offer, FS);
    let mut host = Modem::new(Role::Answering, offer, FS);
    let (mut a, mut b) = (0.0, 0.0);
    let mut last = String::new();
    let far: f64 = std::env::var("FAR").ok().and_then(|s| s.parse().ok()).unwrap_or(FAR);
    let echo: f64 = std::env::var("ECHO").ok().and_then(|s| s.parse().ok()).unwrap_or(ECHO);
    for i in 0..(20.0 * FS) as usize {
        let (x, y) = (a, b);
        a = caller.step(y * far + x * echo);
        b = host.step(x * far + y * echo);
        caller.take_bytes();
        host.take_bytes();
        let now = format!("{:?} / {:?}", caller.status(), host.status());
        if now != last {
            println!("{:7.3}s  {now}", i as f64 / FS);
            last = now;
        }
    }
}

#[test]
fn two_v32bis_ends_connect_at_14400() {
    call_at(14_400);
}

#[test]
fn two_v32bis_ends_connect_at_12000() {
    call_at(12_000);
}
