//! V.34 between two of these modems on one pair of wires.
//!
//! Both directions of V.34 are in the same band. On a line that brings this
//! end's own signal back, the only thing that separates the far end from the
//! echo is an echo canceller. Before V.34 had one, an echo 20 dB below the
//! far end took a call from 33 600 bit/s to 14 400, and an echo 10 dB below
//! it ended the call in NO CARRIER.

use modem::{Modem, State};
use std::collections::VecDeque;

const FS: f64 = 16_000.0;

/// Headroom for the sum of two modems on one pair, as `modem-loop` applies it.
const HEADROOM: f64 = 0.45;

/// One crossing of a sound card's cable, in samples: 44 ms, as measured.
const CROSSING: usize = 700;

/// What an end's own signal comes back as.
#[derive(Clone)]
struct Echo {
    /// Samples before it comes back.
    delay: usize,
    /// What it comes back through.
    shape: Vec<f64>,
    /// How fast it moves, in parts per million: a sound card with two clocks.
    drift_ppm: f64,
}

impl Echo {
    /// A copy at `level`, `delay` samples later.
    fn copy(delay: usize, level: f64) -> Self {
        Self { delay, shape: vec![level], drift_ppm: 0.0 }
    }

    /// A hybrid: it reflects at once, through a filter of a millisecond.
    fn hybrid(level: f64) -> Self {
        let shape = (0..16).map(|i| level * (-(i as f64) / 4.0).exp() * (0.8 * i as f64).cos()).collect();
        Self { delay: 2, shape, drift_ppm: 0.0 }
    }
}

/// One end's echo path.
struct Path {
    echo: Echo,
    sent: VecDeque<f64>,
    moved: f64,
}

/// Samples either side of the point that a moving echo is read between.
const BETWEEN: i64 = 16;

/// The weight of a sample `t` samples from the point read: a sinc in a Hann
/// window.
fn between(t: f64) -> f64 {
    let window = 0.5 + 0.5 * (std::f64::consts::PI * t / (BETWEEN + 1) as f64).cos();
    if t.abs() < 1e-12 { 1.0 } else { (std::f64::consts::PI * t).sin() / (std::f64::consts::PI * t) * window }
}

impl Path {
    fn new(echo: Echo) -> Self {
        let reach = echo.delay + echo.shape.len() + 64 + BETWEEN as usize;
        Self { echo, sent: VecDeque::from(vec![0.0; reach]), moved: 0.0 }
    }

    /// What comes back now, and then the sample that was just sent goes in.
    ///
    /// An echo that moves is read between samples as a sound card's
    /// converter reads it, with the band kept whole. A straight line between
    /// two samples is a filter as well as a delay: half way between them it
    /// takes 15 dB off at 3000 Hz, which no clock does, and a canceller that
    /// follows a delay cannot follow that.
    fn back(&mut self, sent: f64) -> f64 {
        self.moved += self.echo.drift_ppm * 1e-6;
        let (whole, part) = (self.moved.floor() as i64, self.moved.fract());
        let at = |lag: i64| -> f64 {
            let from = (self.echo.delay as i64 + lag) as usize;
            self.echo.shape.iter().enumerate().map(|(i, s)| s * self.sent[from + i]).sum()
        };
        let heard = if part == 0.0 {
            at(whole)
        } else {
            (1 - BETWEEN..=BETWEEN).map(|j| between(j as f64 - part) * at(whole + j)).sum()
        };
        self.sent.pop_back();
        self.sent.push_front(sent);
        heard
    }
}

/// Two modems on one line. Each hears the far end after a crossing, and its
/// own signal through its echo path.
struct Pair {
    caller: Modem,
    host: Modem,
    to_host: VecDeque<f64>,
    to_caller: VecDeque<f64>,
    own_caller: Path,
    own_host: Path,
    last: (f64, f64),
    at_caller: Vec<u8>,
    at_host: Vec<u8>,
}

impl Pair {
    fn new(echo: Echo) -> Self {
        Self::over(echo, CROSSING)
    }

    /// Two modems a `crossing` apart, in samples.
    fn over(echo: Echo, crossing: usize) -> Self {
        let mut caller = Modem::new(FS);
        let mut host = Modem::new(FS);
        for m in [&mut caller, &mut host] {
            for b in b"AT+MS=V34\r" {
                m.feed_dte(*b);
            }
            m.take_dte();
        }
        for b in b"ATA\r" {
            host.feed_dte(*b);
        }
        for b in b"ATD5551234\r" {
            caller.feed_dte(*b);
        }
        Self {
            caller,
            host,
            to_host: VecDeque::from(vec![0.0; crossing]),
            to_caller: VecDeque::from(vec![0.0; crossing]),
            own_caller: Path::new(echo.clone()),
            own_host: Path::new(echo),
            last: (0.0, 0.0),
            at_caller: Vec::new(),
            at_host: Vec::new(),
        }
    }

    fn run(&mut self, seconds: f64) {
        for _ in 0..(seconds * FS) as usize {
            let at_caller = self.to_caller.pop_front().unwrap_or(0.0) + self.own_caller.back(self.last.0);
            let at_host = self.to_host.pop_front().unwrap_or(0.0) + self.own_host.back(self.last.1);
            let a = self.caller.step(at_caller) * HEADROOM;
            let b = self.host.step(at_host) * HEADROOM;
            self.to_host.push_back(a);
            self.to_caller.push_back(b);
            self.last = (a, b);
            self.at_caller.extend(self.caller.take_dte());
            self.at_host.extend(self.host.take_dte());
        }
    }

    fn up(&self) -> bool {
        self.caller.state() == State::Data && self.host.state() == State::Data
    }

    /// Run until both ends are in data mode, then send a line each way.
    fn connect_and_talk(&mut self, what: &str) {
        for _ in 0..40 {
            if self.up() {
                break;
            }
            self.run(1.0);
        }
        assert!(
            self.up(),
            "{what}: the caller stopped at {} and the host at {}
{}
--
{}
{}",
            self.caller.line_phase(),
            self.host.line_phase(),
            self.caller.take_line_notes().join("
"),
            self.host.take_line_notes().join("
"),
            String::from_utf8_lossy(&self.at_caller)
        );
        self.run(1.0);
        self.at_caller.clear();
        self.at_host.clear();
        for b in b"login: " {
            self.host.feed_dte(*b);
        }
        for b in b"guest\r" {
            self.caller.feed_dte(*b);
        }
        self.run(4.0);
        assert_eq!(String::from_utf8_lossy(&self.at_caller), "login: ", "{what}");
        assert_eq!(String::from_utf8_lossy(&self.at_host), "guest\r", "{what}");
    }
}

/// The line that a sound card's cable makes: each end's own signal comes
/// back as loud as the far end, a crossing later. Neither rate falls.
#[test]
fn an_echo_as_loud_as_the_far_end_costs_nothing() {
    let mut pair = Pair::new(Echo::copy(CROSSING, 1.0));
    pair.connect_and_talk("a cable");
    assert_eq!((pair.caller.rate(), pair.host.rate()), (Some(33_600), Some(33_600)));
    for (who, modem) in [("caller", &pair.caller), ("host", &pair.host)] {
        // The reflection is found where it is, past the first run of taps.
        let found = modem.reflection().unwrap_or_else(|| panic!("{who}: no reflection found"));
        assert!(found.delay.abs_diff(CROSSING) < 4, "{who}: found at {}", found.delay);
        // The least mean squares rule leaves some 30 dB of the training
        // segment; the fit takes all of it.
        let (learned, fitted) = modem.echo_fit().unwrap_or_else(|| panic!("{who}: no fit"));
        assert!(learned < 45.0 && fitted > 60.0, "{who}: {learned:.1} dB learned, {fitted:.1} dB fitted");
        assert!(!modem.echo_following(), "{who}: the echo does not move");
    }
}

/// An echo at any distance from the far end. These failed before the call
/// modem hunted for the S of phase 4 afresh: its receiver had followed this
/// end's own phase 3 while the canceller learned it.
#[test]
fn an_echo_at_another_distance_from_the_far_end_is_taken_out() {
    for delay in [300, 500, 900] {
        let mut pair = Pair::new(Echo::copy(delay, 1.0));
        let what = format!("an echo {delay} samples away");
        pair.connect_and_talk(&what);
        assert_eq!((pair.caller.rate(), pair.host.rate()), (Some(33_600), Some(33_600)), "{what}");
        let found = pair.caller.reflection().map(|r| r.delay);
        assert!(found.is_some_and(|d| d.abs_diff(delay) < 4), "{what}: found at {found:?}");
    }
}

/// A SIP trunk: half a second each way, and no hybrid at this end. The
/// only echo is the far hybrid's, 16.5 dB down and a second after it went
/// out. This is the line of a live call that showed "reflection not found":
/// the search scored the first half of a TRN of 1 s, and the echo of that
/// TRN only comes back a second after it starts.
#[test]
fn a_far_echo_a_second_away_is_found() {
    const ROUND_TRIP: usize = 2 * 8_000;
    let mut pair = Pair::over(Echo::copy(ROUND_TRIP, 0.15), ROUND_TRIP / 2);
    pair.connect_and_talk("a SIP trunk");
    assert_eq!((pair.caller.rate(), pair.host.rate()), (Some(33_600), Some(33_600)));
    for (who, modem) in [("caller", &pair.caller), ("host", &pair.host)] {
        let found = modem.reflection().unwrap_or_else(|| panic!("{who}: no reflection found"));
        assert!(found.delay.abs_diff(ROUND_TRIP) < 4, "{who}: found at {}", found.delay);
        let trained = modem.echo_return_loss().unwrap_or(0.0);
        assert!(trained > 20.0, "{who}: {trained:.1} dB taken out in training");
    }
}

/// The SIP trunk of NIST's time service: the far echo is there while the
/// far end is silent, and a canceller in the network takes it out once the
/// far end talks. Taps held from training then put back an echo that is not
/// on the line, 16.5 dB under the far end. The canceller scales them to the
/// echo that is left, and the call holds its rate with no retrain.
#[test]
fn a_far_echo_that_goes_in_double_talk_is_not_put_back() {
    const ROUND_TRIP: usize = 2 * 8_000;
    let mut pair = Pair::over(Echo::copy(ROUND_TRIP, 0.15), ROUND_TRIP / 2);
    for _ in 0..40 {
        if pair.up() {
            break;
        }
        pair.run(1.0);
    }
    assert!(pair.up(), "the caller stopped at {} and the host at {}", pair.caller.line_phase(), pair.host.line_phase());
    let rates = (pair.caller.rate(), pair.host.rate());
    let retrains = (pair.caller.retrains(), pair.host.retrains());
    for path in [&mut pair.own_caller, &mut pair.own_host] {
        path.echo.shape = vec![0.0];
    }
    pair.run(10.0);
    assert!(pair.up(), "the caller is in {} and the host in {}", pair.caller.line_phase(), pair.host.line_phase());
    assert_eq!((pair.caller.rate(), pair.host.rate()), rates, "the rates fell");
    assert_eq!((pair.caller.retrains(), pair.host.retrains()), retrains, "the call retrained");
    pair.at_caller.clear();
    for b in b"still here" {
        pair.host.feed_dte(*b);
    }
    pair.run(4.0);
    assert_eq!(String::from_utf8_lossy(&pair.at_caller), "still here");
}

/// The SIP trunk of a live V.32bis call to NIST on 2026-11-28: the far echo
/// a second back and 21 dB under the far end, and then in data it moved
/// later by 10 ms and by 20 ms more. The far end talks all through, so what
/// is left hardly changes when the echo moves. The canceller must find the
/// echo where it has gone to, and the call holds its rate with no retrain.
#[test]
fn a_far_echo_that_steps_in_double_talk_is_found_again() {
    const ROUND_TRIP: usize = 2 * 8_000;
    let mut pair = Pair::over(Echo::copy(ROUND_TRIP, 0.09), ROUND_TRIP / 2);
    for path in [&mut pair.own_caller, &mut pair.own_host] {
        path.sent.resize(path.sent.len() + 1_000, 0.0);
    }
    for _ in 0..40 {
        if pair.up() {
            break;
        }
        pair.run(1.0);
    }
    assert!(pair.up(), "the caller stopped at {} and the host at {}", pair.caller.line_phase(), pair.host.line_phase());
    let rates = (pair.caller.rate(), pair.host.rate());
    let retrains = (pair.caller.retrains(), pair.host.retrains());
    pair.run(2.0);
    for step in [160, 320] {
        for path in [&mut pair.own_caller, &mut pair.own_host] {
            path.echo.delay += step;
        }
        pair.run(6.0);
    }
    assert!(pair.up(), "the caller is in {} and the host in {}", pair.caller.line_phase(), pair.host.line_phase());
    assert_eq!((pair.caller.retrains(), pair.host.retrains()), retrains, "the call retrained");
    assert_eq!((pair.caller.rate(), pair.host.rate()), rates, "the rates fell");
    pair.at_caller.clear();
    for b in b"still here" {
        pair.host.feed_dte(*b);
    }
    pair.run(4.0);
    assert_eq!(String::from_utf8_lossy(&pair.at_caller), "still here");
}

/// One cable, as `modem-loop` and two windows use it: both ends send into
/// it and both hear the sum, a crossing later. The VB-Audio cable here is
/// 180 ms long, and with the canceller a call on it connects at 33 600.
#[test]
fn one_long_cable_carries_33600_both_ways() {
    for crossing in [1000, 2850] {
        let mut caller = Modem::new(FS);
        let mut host = Modem::new(FS);
        for m in [&mut caller, &mut host] {
            for b in b"AT+MS=V34\r" {
                m.feed_dte(*b);
            }
            m.take_dte();
        }
        for b in b"ATA\r" {
            host.feed_dte(*b);
        }
        for b in b"ATD5551234\r" {
            caller.feed_dte(*b);
        }
        let mut wire = VecDeque::from(vec![0.0; crossing]);
        for _ in 0..(20.0 * FS) as usize {
            let heard = wire.pop_front().unwrap_or(0.0);
            let a = caller.step(heard);
            let b = host.step(heard);
            wire.push_back((a + b) * HEADROOM);
            caller.take_dte();
            host.take_dte();
        }
        assert_eq!(caller.state(), State::Data, "a cable {crossing} samples long: the caller is in {}", caller.line_phase());
        assert_eq!((caller.rate(), host.rate()), (Some(33_600), Some(33_600)), "a cable {crossing} samples long");
    }
}

/// A faint echo is found too. It was not, at the call modem: the answer
/// modem's J was still arriving when the search started, and next to a
/// faint echo that was most of the line.
#[test]
fn a_faint_echo_is_found_and_taken_out() {
    let mut pair = Pair::new(Echo::copy(CROSSING, 0.03));
    pair.connect_and_talk("a faint echo");
    assert_eq!((pair.caller.rate(), pair.host.rate()), (Some(33_600), Some(33_600)));
    assert!(pair.caller.reflection().is_some() && pair.host.reflection().is_some());
}

/// A hybrid: the echo comes back at once, through a filter. The first run
/// of taps has it.
#[test]
fn a_hybrid_echo_is_taken_out() {
    let mut pair = Pair::new(Echo::hybrid(0.5));
    pair.connect_and_talk("a hybrid");
    assert_eq!((pair.caller.rate(), pair.host.rate()), (Some(33_600), Some(33_600)));
    for modem in [&pair.caller, &pair.host] {
        assert!(modem.echo_fit().is_some_and(|(_, fitted)| fitted > 60.0), "{:?}", modem.echo_fit());
    }
}

/// A line with no echo has no canceller: one that trained on nothing has
/// learned the line's noise.
#[test]
fn a_line_with_no_echo_keeps_no_canceller() {
    let mut pair = Pair::new(Echo::copy(CROSSING, 0.0));
    pair.connect_and_talk("no echo");
    assert_eq!((pair.caller.rate(), pair.host.rate()), (Some(33_600), Some(33_600)));
    assert_eq!((pair.caller.echo_fit(), pair.host.echo_fit()), (None, None));
    assert_eq!(pair.caller.reflection(), None);
}

/// A sound card with two clocks: the echo comes back later and later. Taps
/// that stay where training put them are useless in seconds. The canceller
/// finds that out and changes to taps that follow the echo, and the call
/// stays up.
///
/// Before the canceller learned how fast the echo moves from this end's own
/// TRN, the start-up through this echo got to data mode at one of these
/// drifts only: with the taps where training put them until well into
/// phase 4, one receiver or the other lost the far end there, and its MP
/// with it. The auxiliary channel changes the MP, and with it the signal,
/// so each drift is tried with it and without it.
#[test]
fn an_echo_that_moves_is_followed() {
    for auxiliary in [false, true] {
        for drift_ppm in [18.0, 19.0, 20.0, 21.0, 22.0] {
            let what = format!("an echo that moves {drift_ppm} ppm, auxiliary channel {auxiliary}");
            let mut pair = Pair::new(Echo { drift_ppm, ..Echo::copy(CROSSING, 1.0) });
            pair.caller.set_v34_auxiliary(auxiliary);
            pair.host.set_v34_auxiliary(auxiliary);
            pair.connect_and_talk(&what);
            pair.run(20.0);
            assert!(pair.up(), "{what}: the caller is in {} and the host in {}", pair.caller.line_phase(), pair.host.line_phase());
            assert!(pair.caller.echo_following() && pair.host.echo_following(), "{what}");
            pair.at_caller.clear();
            for b in b"still here" {
                pair.host.feed_dte(*b);
            }
            pair.run(4.0);
            assert_eq!(String::from_utf8_lossy(&pair.at_caller), "still here", "{what}");
            eprintln!("{what}: {:?} and {:?} bit/s", pair.caller.rate(), pair.host.rate());
        }
    }
}
