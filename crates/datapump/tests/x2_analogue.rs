//! The real x2 client, `datapump::x2::analogue`, on an analogue line: the
//! server's octets through a simulated G.711 network, its codec and a sound
//! card's clock, as the V.90 tests have them.
//!
//! The client and the server are written from the same facts, so this shows
//! that the client reads the server through a codec and a loop, not that
//! either is x2: only a real x2 server can show that.

use datapump::v34::info::X2Marker;
use datapump::v90::network::Network;
use datapump::v90::startup::{Digital, Status as ServerStatus};
use datapump::v90::ucode::Law;
use datapump::x2::analogue::{Line, MARKER, Modem, Status};
use datapump::x2::server::{self, Settings};

const FS: f64 = 16_000.0;

fn pattern(n: usize, seed: u64) -> Vec<bool> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x & 1 == 1
        })
        .collect()
}

fn contains(got: &[bool], sent: &[bool]) -> bool {
    got.windows(sent.len()).any(|w| w == sent)
}

/// The server from phase 3 on and the client from its marker on.
struct Call {
    net: Network,
    server: server::Modem,
    client: Modem,
    up: Vec<f64>,
}

impl Call {
    fn new(net: Network) -> Self {
        let marker = X2Marker::from_body(MARKER);
        Self { net, server: server::Modem::new(Settings { marker, round_trip: 0.03 }), client: Modem::new(FS), up: Vec::new() }
    }

    fn run(&mut self, seconds: f64, until: impl Fn(&Self) -> bool) -> bool {
        for _ in 0..(seconds * 8000.0) as usize {
            let to_server = self.net.up(&self.up);
            self.up.clear();
            let from_server = self.server.step(to_server);
            for x in self.net.down(from_server) {
                self.up.push(self.client.step(x));
            }
            if until(self) {
                return true;
            }
            if let server::Status::Failed(why) = self.server.status() {
                panic!("the server failed in {}: {why}; the client is at {}", self.server.phase(), self.client.phase());
            }
            if let Status::Failed(why) = self.client.status() {
                panic!("the client failed: {why}; the server is at {}", self.server.phase());
            }
        }
        false
    }

    fn connect(&mut self) {
        let ok = self.run(30.0, |c| matches!(c.server.status(), server::Status::Connected { .. }) && c.client.in_data());
        assert!(ok, "no connection: the server at {}, the client at {}", self.server.phase(), self.client.phase());
        let server::Status::Connected { downstream, upstream } = self.server.status() else { unreachable!() };
        assert_eq!(self.client.status(), Status::Connected { downstream, upstream });
    }

    fn carries(&mut self, n: usize) {
        let (down, up) = (pattern(n, 0x1357_9bdf), pattern(n, 0x2468_ace0));
        self.server.take_bits();
        self.client.take_bits();
        self.server.send_bits(&down);
        self.client.send_bits(&up);
        let (mut got_down, mut got_up) = (Vec::new(), Vec::new());
        for _ in 0..60 {
            self.run(0.05, |_| false);
            got_down.extend(self.client.take_bits());
            got_up.extend(self.server.take_bits());
        }
        assert!(
            contains(&got_down, &down),
            "downstream data did not arrive whole ({} bits, {} bad frames)",
            got_down.len(),
            self.client.bad_frames
        );
        assert!(contains(&got_up, &up), "upstream data did not arrive whole ({} bits)", got_up.len());
    }
}

/// A sound card 60 ppm off the network, and more noise: the client's clock
/// follows the server's, and it asks for a rate the noise leaves.
#[test]
fn a_drifting_noisy_line_connects_lower_and_carries_data() {
    let mut quiet = Call::new(Network::new(Law::Mu, FS).with_delay(0.010, FS).with_noise(1e-5));
    quiet.connect();
    let mut call = Call::new(Network::new(Law::Mu, FS).with_delay(0.020, FS).with_clock(60.0).with_noise(3e-4));
    call.connect();
    println!(
        "quiet index {}, noisy index {}, {:.1} dB",
        quiet.client.index(),
        call.client.index(),
        call.client.receiver().trained_snr_db()
    );
    assert!(call.client.index() < quiet.client.index(), "the noise did not cost rate: index {}", call.client.index());
    assert!((call.client.receiver().drift_ppm() - 60.0).abs() < 20.0, "drift read as {:.1} ppm", call.client.receiver().drift_ppm());
    call.carries(20_000);
}

#[test]
fn a_rate_change_from_data_mode_is_followed() {
    let mut call = Call::new(Network::new(Law::Mu, FS).with_delay(0.010, FS).with_noise(1e-5));
    call.connect();
    let before = call.client.index();
    call.run(1.0, |_| false);
    call.client.change_rate(before - 3);
    call.run(8.0, |c| {
        c.server.rate_changes() == 1 && matches!(c.server.status(), server::Status::Connected { .. }) && c.client.in_data()
    });
    assert_eq!(call.server.rate_changes(), 1);
    let server::Status::Connected { downstream, .. } = call.server.status() else { unreachable!() };
    assert_eq!(call.client.bank().rate(), downstream);
    assert!(matches!(call.client.status(), Status::Connected { downstream: d, .. } if d == downstream));
    call.carries(20_000);
}

/// From the end of V.8: V.34's phase 2 to the server's L1, the marker, and
/// x2, against the server as the modem runs it.
#[test]
fn the_line_dials_an_x2_server_from_phase_2() {
    let mut net = Network::new(Law::Mu, FS).with_delay(0.015, FS).with_noise(1e-5);
    let mut server = Digital::x2(0.0);
    let mut client = Line::new(FS);
    let mut up = Vec::new();
    for _ in 0..(40.0 * 8000.0) as usize {
        let to_server = net.up(&up);
        up.clear();
        let from_server = server.step(to_server);
        for x in net.down(from_server) {
            up.push(client.step(x));
        }
        let done = matches!(server.status(), ServerStatus::Connected { .. }) && client.x2().is_some_and(Modem::in_data);
        if done || matches!(server.status(), ServerStatus::Failed(_)) {
            break;
        }
    }
    assert!(server.is_x2(), "the server did not take the marker: {}", server.phase());
    assert!(client.is_x2());
    let ServerStatus::Connected { transmit, receive } = server.status() else {
        panic!("{:?} at {}; the client at {}", server.status(), server.phase(), client.phase())
    };
    assert_eq!(client.x2().unwrap().status(), Status::Connected { downstream: transmit, upstream: receive });
    assert!(transmit > 32_000, "{transmit}");
}

/// A V.34 answerer shows no x2 in INFO0a, so the line stays V.34's.
///
/// At 5 ms each way: at 15 ms a plain V.34 caller fails phase 4 against
/// this answerer on this network too ("no E from the answer modem"), with
/// or without x2 in front of it.
#[test]
fn the_line_meets_a_v34_answerer_as_v34() {
    use datapump::v34::phase2::Role;
    use datapump::v34::startup::Modem as V34;
    let mut net = Network::new(Law::Mu, FS).with_delay(0.005, FS).with_noise(1e-5);
    let mut answerer = V34::new(Role::Answer, 8000.0);
    let mut client = Line::new(FS);
    let mut up = Vec::new();
    let connected = |m: &V34| format!("{:?}", m.status()).starts_with("Connected");
    for _ in 0..(20.0 * 8000.0) as usize {
        let to_answerer = net.up(&up);
        up.clear();
        let from = answerer.step(to_answerer);
        for x in net.down(from) {
            up.push(client.step(x));
        }
        if connected(&answerer) && client.v34().is_some_and(connected) {
            break;
        }
    }
    assert!(!client.is_x2());
    let v34 = client.v34().expect("still V.34's");
    assert!(connected(v34), "{:?} at {}", v34.status(), client.phase());
}
