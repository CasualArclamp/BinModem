//! A ZMODEM sender and receiver on a line that has a clock.
//!
//! `loopback` moves bytes as fast as the two ends make them, and time passes
//! only when nothing crosses. A real line is the other way about: time passes
//! always, and a file takes minutes. Every timer here runs as it runs in the
//! window, a tick for each round, so a timer that fires when it should not is
//! seen -- and so is a line that goes dead for some seconds and comes back,
//! which is what a burst of lost packets on a SIP route is to a transfer.

use transfer::zmodem::send::Failure;
use transfer::zmodem::{FileInfo, Receiver, Sender, State};

/// One round of the line, in milliseconds.
const ROUND_MS: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    ToReceiver,
    ToSender,
}

struct Ran {
    tx: Sender,
    rx: Receiver,
    /// How long the session took, in milliseconds of the line's clock.
    ms: u32,
}

/// Run a transfer on a line that carries `rate` bytes a second each way.
///
/// `fault` sees each piece as it leaves the line, with the time and the way
/// it is going, and may change it or empty it. The sender is held to two
/// seconds of queue, as the window holds it.
fn run<F>(data: &[u8], rate: usize, limit_s: u32, mut fault: F) -> Ran
where
    F: FnMut(u32, Way, &mut Vec<u8>),
{
    let file = FileInfo { name: "TIMED.BIN".into(), length: Some(data.len() as u64), modified: None, mode: 0 };
    let mut tx = Sender::new(file, data.to_vec(), (rate * 8) as u32);
    let mut rx = Receiver::default();
    let (mut to_rx, mut to_tx): (Vec<u8>, Vec<u8>) = (Vec::new(), Vec::new());
    let piece = (rate * ROUND_MS as usize / 1000).max(1);
    let queue = rate * 2;
    let mut ms = 0;
    while ms < limit_s * 1000 {
        tx.tick(ROUND_MS);
        rx.tick(ROUND_MS);
        tx.set_room(queue.saturating_sub(to_rx.len()));
        to_rx.extend(tx.take_out());
        to_tx.extend(rx.take_out());

        let mut going: Vec<u8> = to_rx.drain(..to_rx.len().min(piece)).collect();
        let mut coming: Vec<u8> = to_tx.drain(..to_tx.len().min(piece)).collect();
        fault(ms, Way::ToReceiver, &mut going);
        fault(ms, Way::ToSender, &mut coming);
        if !going.is_empty() {
            rx.feed(&going);
        }
        if !coming.is_empty() {
            tx.feed(&coming);
        }
        ms += ROUND_MS;
        let over = |s: State| matches!(s, State::Done | State::Failed(_));
        if over(tx.state()) && over(rx.state()) {
            break;
        }
    }
    Ran { tx, rx, ms }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect()
}

fn arrived(ran: &Ran, data: &[u8]) {
    assert_eq!(ran.tx.state(), State::Done, "the sender: after {} s", ran.ms / 1000);
    assert_eq!(ran.rx.state(), State::Done, "the receiver: after {} s", ran.ms / 1000);
    let got = ran.rx.finished().expect("no file");
    assert!(got.data == data, "what arrived is not what was sent");
}

#[test]
fn a_file_that_takes_minutes_is_not_given_up_on() {
    // 8.2: a ZCRCG subpacket "does not elicit a response". On a clean line
    // the receiver says nothing from its ZRPOS to the end of the file, and
    // that silence is not a far end that has gone.
    let data = pattern(300_000);
    let ran = run(&data, 1200, 600, |_, _, _| {});
    arrived(&ran, &data);
    assert!(ran.ms > 240_000, "the line was faster than it should be: {} ms", ran.ms);
}

#[test]
fn a_clean_line_costs_no_rewinds() {
    // The receiver's timer is for a line that has gone quiet. One that ran
    // from the last thing the receiver said asked for a rewind every ten
    // seconds of a perfectly good transfer.
    let data = pattern(120_000);
    let ran = run(&data, 1200, 600, |_, _, _| {});
    arrived(&ran, &data);
    assert_eq!(ran.tx.progress().rewinds, 0, "the sender was sent back on a clean line");
    assert_eq!(ran.tx.progress().resent, 0);
    assert_eq!(ran.rx.damaged(), 0);
}

/// A line that carries nothing, either way, between two times.
fn dead(from_s: u32, to_s: u32) -> impl FnMut(u32, Way, &mut Vec<u8>) {
    move |ms, _, piece| {
        if ms >= from_s * 1000 && ms < to_s * 1000 {
            piece.clear();
        }
    }
}

#[test]
fn a_line_that_goes_dead_for_some_seconds_is_come_back_from() {
    // Issue 165. The data that was in flight is lost, and so is the ZRPOS
    // the receiver sent when it saw the gap. Asked once and never again,
    // that ZRPOS was the end of the transfer.
    let data = pattern(60_000);
    for (from, to) in [(10, 12), (10, 15), (20, 45)] {
        let ran = run(&data, 1200, 900, dead(from, to));
        arrived(&ran, &data);
        assert!(ran.tx.progress().rewinds > 0, "nothing was lost from {from} to {to} s");
    }
}

#[test]
fn a_reply_that_is_lost_is_asked_for_again() {
    // One way only: the file goes on arriving, damaged once, and nothing the
    // receiver says gets back for a while.
    let data = pattern(60_000);
    let mut spoiled = false;
    let ran = run(&data, 1200, 900, |ms, way, piece| match way {
        Way::ToReceiver if !spoiled && ms > 10_000 && piece.len() > 4 => {
            piece[2] ^= 0xFF;
            spoiled = true;
        }
        Way::ToSender if (10_000..18_000).contains(&ms) => piece.clear(),
        _ => {}
    });
    assert!(spoiled);
    arrived(&ran, &data);
}

#[test]
fn the_end_of_the_file_lost_is_sent_again() {
    // The ZEOF, or the ZRINIT that answers it. The sender's answer to that
    // silence was ZFIN, which ends the session without the file.
    let data = pattern(12_000);
    // 12 000 bytes at 1200 a second: the ZEOF leaves at about 10.5 s.
    for (from, to) in [(9, 13), (10, 12), (11, 14)] {
        let ran = run(&data, 1200, 900, dead(from, to));
        arrived(&ran, &data);
    }
}

#[test]
fn a_dip_at_any_moment_is_come_back_from() {
    // Three seconds of nothing, begun at every half second of a transfer
    // that takes about twelve: the start, the offer, the file and the end.
    let data = pattern(12_000);
    for half in 0..32 {
        let from = half * 500;
        let ran = run(&data, 1200, 900, |ms, _, piece| {
            if ms >= from && ms < from + 3000 {
                piece.clear();
            }
        });
        assert_eq!(ran.tx.state(), State::Done, "the sender, dip at {from} ms");
        assert_eq!(ran.rx.state(), State::Done, "the receiver, dip at {from} ms");
        assert!(ran.rx.finished().is_some_and(|f| f.data == data), "the file, dip at {from} ms");
    }
}

#[test]
fn noise_at_any_moment_is_come_back_from() {
    // The same, with the line carrying rubbish instead of nothing: what a
    // receiver hands up while it finds the signal again.
    let data = pattern(12_000);
    for half in 0..32 {
        let from = half * 500;
        let mut seed = 0x2545_F491u32;
        let ran = run(&data, 1200, 900, |ms, _, piece| {
            if ms >= from && ms < from + 3000 {
                for b in piece.iter_mut() {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    // Never CAN: five of those in a row is a cancel, and
                    // that is a different test.
                    *b = (seed >> 8) as u8 | 0x20;
                }
            }
        });
        assert_eq!(ran.tx.state(), State::Done, "the sender, noise at {from} ms");
        assert!(ran.rx.finished().is_some_and(|f| f.data == data), "the file, noise at {from} ms");
    }
}

#[test]
fn a_line_that_stays_dead_is_given_up_on() {
    // Coming back from a dip is not waiting for ever.
    let data = pattern(60_000);
    let ran = run(&data, 1200, 900, dead(10, 900));
    assert_eq!(ran.rx.state(), State::Failed(Failure::NoAnswer));
    assert!(ran.rx.finished().is_none());
    assert!(matches!(ran.tx.state(), State::Failed(_)), "the sender is still going: {:?}", ran.tx.state());
    assert!(ran.ms < 400_000, "it took {} s to give up", ran.ms / 1000);
}

#[test]
fn a_receiver_that_wants_an_answer_to_each_subpacket_gets_its_file() {
    // 8.2: without overlapped I/O the sender ends each subpacket ZCRCW and
    // waits for the ZACK. The frame ended with that subpacket, so what comes
    // next is a new ZDATA header and not more data.
    use transfer::zmodem::{Header, Kind, Style, subpacket};
    let data = pattern(5000);
    let file = FileInfo { name: "WAIT.BIN".into(), length: Some(data.len() as u64), modified: None, mode: 0 };
    let mut tx = Sender::new(file, data.clone(), 9600);
    tx.set_room(1 << 20);
    tx.take_out();
    // A receiver with a 16-bit check and no overlapped I/O.
    tx.feed(&Header::flags(Kind::Rinit, 0, 0, 0, 0).encode(Style::Hex));
    tx.take_out();
    tx.feed(&Header::position(Kind::Rpos, 0).encode(Style::Hex));
    let mut got = Vec::new();
    for _ in 0..100 {
        let out = tx.take_out();
        if out.is_empty() {
            break;
        }
        // Each burst is one header and one subpacket.
        let start = transfer::zmodem::header::find(&out).expect("data with no header in front of it");
        let (h, _, used) = transfer::zmodem::header::decode(&out[start..]).expect("a header");
        if h.kind == Kind::Eof {
            assert_eq!(h.to_position() as usize, got.len());
            break;
        }
        assert_eq!(h.kind, Kind::Data);
        assert_eq!(h.to_position() as usize, got.len(), "the frame starts where the last ended");
        let (packet, _) = subpacket::decode(&out[start + used..], false).expect("a subpacket");
        got.extend_from_slice(&packet.data);
        tx.feed(&Header::position(Kind::Ack, got.len() as u32).encode(Style::Hex));
    }
    assert!(got == data, "{} of {} bytes", got.len(), data.len());
}
