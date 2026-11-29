//! V.42's alternative procedure (Annex A, 10/96), MNP, between two whole
//! stacks: the detection phase, the move to MNP when there is no V.42, and
//! data both ways in every class.

use ec::alt::Offer;
use ec::stack::{AltUse, Phase};
use ec::{Params, Role, Stack};

/// Bits a millisecond: 9600 bit/s.
const PER_MS: usize = 10;

fn stack(role: Role, when: AltUse, offer: Offer) -> Stack {
    Stack::new(role, Params::default()).with_alternative(when, offer)
}

/// Run both ends for `ms` milliseconds, stopping early when `done` says.
fn run(a: &mut Stack, b: &mut Stack, ms: usize, done: &mut dyn FnMut(&mut Stack, &mut Stack) -> bool) {
    for _ in 0..ms {
        for _ in 0..PER_MS {
            let (x, y) = (a.next_bit(), b.next_bit());
            a.feed_bit(y);
            b.feed_bit(x);
        }
        a.tick(1);
        b.tick(1);
        if done(a, b) {
            return;
        }
    }
}

fn text(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|i| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            if i % 4 == 0 { (x >> 16) as u8 } else { b"Annex A, the alternative procedure. "[i % 36] }
        })
        .collect()
}

/// Carry data both ways and check it, octet for octet.
fn carries(a: &mut Stack, b: &mut Stack, what: &str) {
    let one = text(5000, 7);
    let two = text(2500, 8);
    a.send(&one);
    b.send(&two);
    let (mut got_a, mut got_b) = (Vec::new(), Vec::new());
    run(a, b, 30_000, &mut |a, b| {
        got_a.extend(a.take_received());
        got_b.extend(b.take_received());
        got_a.len() >= two.len() && got_b.len() >= one.len()
    });
    assert!(got_b == one, "{what}: answerer got {} of {}", got_b.len(), one.len());
    assert!(got_a == two, "{what}: originator got {} of {}", got_a.len(), two.len());
}

fn up(a: &mut Stack, b: &mut Stack) {
    run(a, b, 15_000, &mut |a, b| a.settled() && b.settled());
}

#[test]
fn a_far_end_with_only_mnp_still_gets_error_control() {
    // 7.2.1.2: the originator hears no ADP, since the far end does not do
    // V.42, and tries Annex A. The answerer leaves the ODP unanswered and
    // waits for the link request.
    for class in [2, 3, 4] {
        for mnp5 in [false, true] {
            let offer = Offer { class, mnp5, ..Offer::default() };
            let mut a = stack(Role::Originator, AltUse::Fallback, Offer { class: 4, mnp5: true, ..Offer::default() });
            let mut b = stack(Role::Answerer, AltUse::Only, offer);
            up(&mut a, &mut b);
            let what = format!("class {class}, MNP 5 {mnp5}");
            assert_eq!(a.phase(), Phase::Alternative, "{what}");
            assert!(a.is_connected() && b.is_connected(), "{what}");
            let want = if mnp5 { 5 } else { class };
            assert_eq!(a.alternative_class(), Some(want), "{what}");
            assert_eq!(b.alternative_class(), Some(want), "{what}");
            assert_eq!(a.compression_name(), mnp5.then_some("MNP 5"), "{what}");
            carries(&mut a, &mut b, &what);
        }
    }
}

#[test]
fn an_mnp_only_originator_is_answered_by_a_fallback_answerer() {
    // 7.2.1.3: the start of the protocol phase is "receipt of ... an
    // alternative procedure protocol frame". Here the LR comes with no ODP
    // in front of it, and the answerer finds it in what it heard.
    let mut a = stack(Role::Originator, AltUse::Only, Offer { mnp5: true, ..Offer::default() });
    let mut b = stack(Role::Answerer, AltUse::Fallback, Offer { mnp5: true, ..Offer::default() });
    up(&mut a, &mut b);
    assert_eq!(b.phase(), Phase::Alternative);
    assert_eq!(b.alternative_class(), Some(5));
    carries(&mut a, &mut b, "MNP-only originator");
}

#[test]
fn two_ends_that_both_do_v42_still_use_lapm() {
    let mut a = stack(Role::Originator, AltUse::Fallback, Offer::default());
    let mut b = stack(Role::Answerer, AltUse::Fallback, Offer::default());
    up(&mut a, &mut b);
    assert_eq!(a.phase(), Phase::Protocol);
    assert_eq!(b.phase(), Phase::Protocol);
    assert!(a.is_connected() && b.is_connected());
    assert_eq!(a.alternative_class(), None);
    carries(&mut a, &mut b, "LAPM");
}

#[test]
fn without_mnp_a_silent_far_end_means_no_error_control_as_before() {
    // The default: LAPM or nothing. A far end that sends only marks leaves
    // the originator transparent after T400, with no link request sent.
    let mut a = Stack::new(Role::Originator, Params::default());
    let mut sent = Vec::new();
    for ms in 0..3000 {
        for _ in 0..PER_MS {
            sent.push(a.next_bit());
            a.feed_bit(true);
        }
        a.tick(1);
        if a.phase() == Phase::Transparent && ms > 1000 {
            break;
        }
    }
    assert_eq!(a.phase(), Phase::Transparent);
}

#[test]
fn an_mnp_originator_with_nobody_there_gives_up_and_goes_on() {
    // A.7.2.2: T401 expired and nothing received, so "terminate operation
    // without sending an LD", and the connection goes on without error
    // control.
    let mut a = stack(Role::Originator, AltUse::Fallback, Offer::default());
    let mut seen_alt = false;
    for _ in 0..15_000 {
        for _ in 0..PER_MS {
            a.next_bit();
            a.feed_bit(true);
        }
        a.tick(1);
        seen_alt |= a.phase() == Phase::Alternative;
        if a.phase() == Phase::Transparent {
            break;
        }
    }
    assert!(seen_alt, "it never tried MNP");
    assert_eq!(a.phase(), Phase::Transparent);
    assert!(a.settled());
}

#[test]
fn an_answerer_waiting_for_mnp_hands_text_to_the_terminal() {
    // A far end without error control types a banner. The answerer waits for
    // a link request that never comes, and the banner is not lost.
    // Short enough that the detection phase does not take it for text, so
    // the answerer is still listening for a link request when T400 ends.
    let mut b = stack(Role::Answerer, AltUse::Fallback, Offer::default());
    let banner = b"login: ";
    let mut waited = false;
    let mut bits = std::collections::VecDeque::new();
    for _ in 0..100 {
        bits.push_back(true);
    }
    for &c in banner {
        bits.push_back(false);
        for i in 0..8 {
            bits.push_back(c >> i & 1 != 0);
        }
        bits.push_back(true);
        bits.push_back(true);
    }
    for _ in 0..20_000 {
        for _ in 0..PER_MS {
            b.next_bit();
            b.feed_bit(bits.pop_front().unwrap_or(true));
        }
        b.tick(1);
        waited |= b.phase() == Phase::Alternative;
        if b.phase() == Phase::Transparent && bits.is_empty() {
            break;
        }
    }
    assert!(waited, "it never listened for a link request");
    assert_eq!(b.phase(), Phase::Transparent);
    let heard = b.take_unclaimed();
    let mut chars = Vec::new();
    let mut i = 0;
    while i + 10 <= heard.len() {
        if !heard[i] {
            let c = (0..8).fold(0u8, |c, k| c | u8::from(heard[i + 1 + k]) << k);
            if heard[i + 9] {
                chars.push(c);
                i += 10;
                continue;
            }
        }
        i += 1;
    }
    assert!(chars.windows(banner.len()).any(|w| w == banner), "banner lost: {:?}", String::from_utf8_lossy(&chars));
}

#[test]
fn a_noisy_line_still_delivers_everything() {
    for class in [2, 4] {
        let offer = Offer { class, mnp5: true, ..Offer::default() };
        let mut a = stack(Role::Originator, AltUse::Only, offer);
        let mut b = stack(Role::Answerer, AltUse::Only, offer);
        up(&mut a, &mut b);
        assert!(a.is_connected() && b.is_connected(), "class {class}");
        let one = text(6000, 11);
        a.send(&one);
        let mut got = Vec::new();
        let mut n = 0u32;
        for _ in 0..60_000 {
            for _ in 0..PER_MS {
                n = n.wrapping_mul(69_069).wrapping_add(1);
                let flip = n.is_multiple_of(4000);
                let (x, y) = (a.next_bit(), b.next_bit());
                a.feed_bit(y);
                b.feed_bit(x ^ flip);
            }
            a.tick(1);
            b.tick(1);
            got.extend(b.take_received());
            if got.len() >= one.len() {
                break;
            }
        }
        assert!(got == one, "class {class}: {} of {}", got.len(), one.len());
        assert!(b.damaged_frames() > 0, "class {class}: no frame was hurt");
    }
}
