use super::*;
use crate::v32::trellis;

/// Figure 3/V.33, read off the scanned figure (PDF page 7): the label at each
/// point, Q5 Q4 Q3 Y2 Y1 Y0, rows from Im = +7 down to -7 and in each row Re
/// from -7 to +7.
const FIGURE_3: [[&str; 8]; 8] = [
    ["010100", "010001", "111110", "000111", "011100", "011001", "110110", "010111"],
    ["110101", "110000", "111011", "000010", "100101", "100000", "110011", "010010"],
    ["011110", "100111", "001100", "001001", "101110", "001111", "111100", "111001"],
    ["011011", "100010", "101101", "101000", "101011", "001010", "000101", "000000"],
    ["000100", "000001", "001110", "101111", "101100", "101001", "100110", "011111"],
    ["111101", "111000", "001011", "101010", "001101", "001000", "100011", "011010"],
    ["010110", "110111", "100100", "100001", "000110", "111111", "110100", "110001"],
    ["010011", "110010", "011101", "011000", "000011", "111010", "010101", "010000"],
];

/// The upper-left quarter of Figure 2/V.33 (PDF page 6), Q6 Q5 Q4 Q3 Y2 Y1
/// Y0 at (Re, Im), with the points on the negative real axis.
const FIGURE_2_QUARTER: [(i32, i32, &str); 36] = [
    (-2, 9, "0000110"),
    (-3, 8, "0000011"),
    (-1, 8, "1001111"),
    (-4, 7, "1100100"),
    (-2, 7, "1001010"),
    (0, 7, "1110100"),
    (-5, 6, "1011101"),
    (-3, 6, "1100001"),
    (-1, 6, "1111101"),
    (-6, 5, "1010110"),
    (-4, 5, "1011000"),
    (-2, 5, "0010110"),
    (0, 5, "1111000"),
    (-7, 4, "1010011"),
    (-5, 4, "1101111"),
    (-3, 4, "0010011"),
    (-1, 4, "0101111"),
    (-8, 3, "1000100"),
    (-6, 3, "1101010"),
    (-4, 3, "0100100"),
    (-2, 3, "0101010"),
    (0, 3, "0110100"),
    (-9, 2, "0001101"),
    (-7, 2, "1000001"),
    (-5, 2, "0011101"),
    (-3, 2, "0100001"),
    (-1, 2, "0111101"),
    (-8, 1, "0001000"),
    (-6, 1, "1110110"),
    (-4, 1, "0011000"),
    (-2, 1, "0110110"),
    (0, 1, "0111000"),
    (-7, 0, "1110011"),
    (-5, 0, "1111111"),
    (-3, 0, "0110011"),
    (-1, 0, "0111111"),
];

/// The index `trellis` gives a printed label: the label backwards (Y0
/// first), as `v17`'s test of Figure 5 has it.
fn code_of(label: &str) -> usize {
    label.chars().rev().fold(0, |a, c| a << 1 | usize::from(c == '1'))
}

#[test]
fn figure_3_is_the_12000_constellation_of_v32bis() {
    let coded = trellis::AT_12000;
    // The figure's units: odd integers, two apart.
    let unit = coded.closest() / 2.0;
    for (row, labels) in FIGURE_3.iter().enumerate() {
        for (col, label) in labels.iter().enumerate() {
            let want = ((2 * col as i32 - 7) as f64, (7 - 2 * row as i32) as f64);
            let (x, y) = coded.point(code_of(label));
            let got = (x / unit, y / unit);
            assert!(
                (got.0 - want.0).abs() < 1e-9 && (got.1 - want.1).abs() < 1e-9,
                "{label} is drawn at {want:?} and trellis has it at {got:?}"
            );
        }
    }
}

#[test]
fn a_quarter_of_figure_2_is_the_14400_constellation_of_v32bis() {
    let coded = trellis::AT_14400;
    let unit = coded.closest() / 2f64.sqrt();
    for (re, im, label) in FIGURE_2_QUARTER {
        let (x, y) = coded.point(code_of(label));
        let got = (x / unit, y / unit);
        assert!(
            (got.0 - f64::from(re)).abs() < 1e-9 && (got.1 - f64::from(im)).abs() < 1e-9,
            "{label} is drawn at ({re}, {im}) and trellis has it at {got:?}"
        );
    }
}

#[test]
fn the_rate_signal_is_table_4a() {
    let fast = rate_signal(Rate::R14400);
    let slow = rate_signal(Rate::R12000);
    let ones = |b: &[bool; 16]| b.iter().enumerate().filter(|(_, x)| **x).map(|(i, _)| i).collect::<Vec<_>>();
    // B7, B11, B15 for the frame; B8 B9 = 11 at 14 400 and 10 at 12 000.
    assert_eq!(ones(&fast), vec![7, 8, 9, 11, 15]);
    assert_eq!(ones(&slow), vec![7, 8, 11, 15]);
}

#[test]
fn the_rate_signal_reads_back_from_any_start() {
    for rate in [Rate::R14400, Rate::R12000] {
        let bits: Vec<bool> = rate_signal(rate).iter().copied().cycle().take(128).collect();
        for skip in 0..20 {
            assert_eq!(read_rate_signal(&bits[skip..]), Some(rate), "{rate:?} from bit {skip}");
        }
    }
    // B8 B9 = 01 is 14 400 too (the Note to Table 4A).
    let mut other = rate_signal(Rate::R14400);
    other[8] = false;
    let bits: Vec<bool> = other.iter().copied().cycle().take(128).collect();
    assert_eq!(read_rate_signal(&bits), Some(Rate::R14400));
}

#[test]
fn v17s_bridge_is_no_rate_signal() {
    let bits: Vec<bool> = v17::BRIDGE_PATTERN.iter().copied().cycle().take(128).collect();
    assert_eq!(read_rate_signal(&bits), None);
    // Nor is one frame alone: 8.3 asks for two identical ones.
    let mut one: Vec<bool> = rate_signal(Rate::R14400).to_vec();
    one.extend([true; 16]);
    assert_eq!(read_rate_signal(&one), None);
}

/// A tiny noise source, the same every run.
struct Noise(u64);

impl Noise {
    fn gauss(&mut self) -> f64 {
        let mut u = || {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        };
        let (a, b) = (u(), u());
        (-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos()
    }
}

/// Two ends on a pair of virtual cables, each direction with its own delay,
/// loss and noise and nothing of the other in it.
struct Circuit {
    a: Modem,
    b: Modem,
    ab: VecDeque<f64>,
    ba: VecDeque<f64>,
    noise: Noise,
    sigma: f64,
    loss: f64,
}

const FS: f64 = 16_000.0;

impl Circuit {
    fn new(a: Rate, b: Rate, snr_db: f64, delay_s: f64) -> Self {
        let delay = (delay_s * FS) as usize;
        let loss = 0.5;
        // The line signal is 0.707 rms before the loss.
        let sigma = 0.707 * loss / 10f64.powf(snr_db / 20.0);
        Self {
            a: Modem::new(a, FS),
            b: Modem::new(b, FS),
            ab: VecDeque::from(vec![0.0; delay]),
            ba: VecDeque::from(vec![0.0; delay]),
            noise: Noise(7),
            sigma,
            loss,
        }
    }

    fn step(&mut self) {
        let into_a = self.ba.pop_front().unwrap_or(0.0) * self.loss + self.sigma * self.noise.gauss();
        let into_b = self.ab.pop_front().unwrap_or(0.0) * self.loss + self.sigma * self.noise.gauss();
        let from_a = self.a.step(into_a);
        let from_b = self.b.step(into_b);
        self.ab.push_back(from_a);
        self.ba.push_back(from_b);
    }

    fn run_until(&mut self, seconds: f64, mut done: impl FnMut(&Self) -> bool) -> bool {
        for i in 0..(seconds * FS) as usize {
            self.step();
            if i % 96 == 0 && done(self) {
                return true;
            }
        }
        done(self)
    }
}

fn connected(c: &Circuit) -> bool {
    matches!(c.a.status(), Status::Connected(_)) && matches!(c.b.status(), Status::Connected(_))
}

/// Data both ways after the two ends connect, compared octet for octet.
fn carry(c: &mut Circuit, octets: usize) {
    let from_a: Vec<u8> = (0..octets).map(|i| (i * 37 + 11) as u8).collect();
    let from_b: Vec<u8> = (0..octets).map(|i| (i * 91 + 5) as u8 ^ 0x5a).collect();
    // Idle ones lead in, as the receiver hands them up: a start octet that is
    // not all ones marks where the data begins.
    c.a.take_bytes();
    c.b.take_bytes();
    let mut lead = vec![0x00u8];
    lead.extend(&from_a);
    c.a.send_bytes(&lead);
    let mut lead = vec![0x00u8];
    lead.extend(&from_b);
    c.b.send_bytes(&lead);
    let mut at_a = Vec::new();
    let mut at_b = Vec::new();
    let seconds = (octets * 8) as f64 / 12_000.0 + 1.0;
    c.run_until(seconds, |_| false);
    at_a.extend(c.a.take_bits());
    at_b.extend(c.b.take_bits());
    for (name, bits, want) in [("a", at_a, from_b), ("b", at_b, from_a)] {
        let start = bits.iter().position(|b| !*b).unwrap_or_else(|| panic!("{name} heard only idle"));
        let got: Vec<u8> =
            bits[start + 8..].as_chunks::<8>().0.iter().map(|c| c.iter().fold(0u8, |a, &b| a << 1 | u8::from(b))).collect();
        assert!(got.len() >= want.len(), "{name} got {} of {} octets", got.len(), want.len());
        let wrong = got.iter().zip(&want).filter(|(g, w)| g != w).count();
        assert_eq!(wrong, 0, "{name}: {wrong} of {} octets wrong", want.len());
    }
}

#[test]
fn two_ends_connect_at_14400_and_carry_data_both_ways() {
    let mut c = Circuit::new(Rate::R14400, Rate::R14400, 60.0, 0.02);
    assert!(c.run_until(6.0, connected), "{:?} {:?}", c.a.phase(), c.b.phase());
    assert_eq!(c.a.status(), Status::Connected(14_400));
    assert_eq!(c.b.status(), Status::Connected(14_400));
    // One synchronizing signal each: they crossed on the line.
    assert_eq!(c.a.syncs(), (1, 1));
    assert_eq!(c.b.syncs(), (1, 1));
    carry(&mut c, 4000);
}

#[test]
fn two_ends_connect_at_12000_and_carry_data_both_ways() {
    let mut c = Circuit::new(Rate::R12000, Rate::R12000, 60.0, 0.02);
    assert!(c.run_until(6.0, connected), "{:?} {:?}", c.a.phase(), c.b.phase());
    assert_eq!(c.a.status(), Status::Connected(12_000));
    carry(&mut c, 4000);
}

#[test]
fn data_survives_line_noise_at_each_rate() {
    // M.1020 asks for a signal to noise of 28 dB on the circuit.
    for (rate, snr) in [(Rate::R14400, 28.0), (Rate::R12000, 25.0)] {
        let mut c = Circuit::new(rate, rate, snr, 0.03);
        assert!(c.run_until(6.0, connected), "{rate:?}: {:?} {:?}", c.a.phase(), c.b.phase());
        assert_eq!(c.a.rate(), Some(rate));
        carry(&mut c, 6000);
    }
}

#[test]
fn an_end_that_can_only_do_12000_brings_the_other_down_to_it() {
    let mut c = Circuit::new(Rate::R14400, Rate::R12000, 50.0, 0.05);
    assert!(c.run_until(10.0, connected), "{:?} {:?}", c.a.phase(), c.b.phase());
    assert_eq!(c.a.status(), Status::Connected(12_000));
    assert_eq!(c.b.status(), Status::Connected(12_000));
    carry(&mut c, 2000);
}

#[test]
fn an_end_that_starts_late_still_connects() {
    let mut c = Circuit::new(Rate::R14400, Rate::R14400, 50.0, 0.02);
    // b comes up 0.7 s after a, in the middle of a's segment 2.
    for _ in 0..(0.7 * FS) as usize {
        let from_a = c.a.step(0.0);
        c.ab.push_back(from_a);
        c.ab.pop_front();
    }
    c.b = Modem::new(Rate::R14400, FS);
    assert!(c.run_until(12.0, connected), "{:?} {:?}", c.a.phase(), c.b.phase());
    carry(&mut c, 2000);
}

#[test]
fn a_retrain_from_one_end_reconnects_both() {
    let mut c = Circuit::new(Rate::R14400, Rate::R14400, 40.0, 0.02);
    assert!(c.run_until(6.0, connected));
    c.a.retrain();
    c.run_until(0.2, |_| false);
    assert_eq!(c.a.status(), Status::Retraining);
    assert!(c.run_until(8.0, connected), "{:?} {:?}", c.a.phase(), c.b.phase());
    carry(&mut c, 2000);
}

#[test]
fn an_end_with_no_far_end_gives_up() {
    let mut a = Modem::new(Rate::R14400, FS);
    for _ in 0..((GIVE_UP_S + 1.0) * FS) as usize {
        a.step(0.0);
    }
    assert_eq!(a.status(), Status::Failed);
}

#[test]
fn a_far_end_that_stops_is_a_failed_call_and_not_a_retrain() {
    let mut c = Circuit::new(Rate::R14400, Rate::R14400, 50.0, 0.02);
    assert!(c.run_until(6.0, connected));
    for _ in 0..(0.6 * FS) as usize {
        c.a.step(0.0);
    }
    assert_eq!(c.a.status(), Status::Failed);
    assert!(!c.a.carrier());
}

#[test]
fn the_receiver_reads_the_rate_out_of_segment_three() {
    // A receiver set to the other rate learns the one the signal says, and
    // decodes segment 4 at it.
    for (sent, set) in [(Rate::R14400, Rate::R12000), (Rate::R12000, Rate::R14400)] {
        let mut tx = v17::Transmitter::new(FS);
        let mut rx = v17::Receiver::new(FS);
        rx.restart();
        rx.set_rate(set);
        rx.read_rate_from_segment_three(read_rate_signal);
        tx.set_segment_three(rate_signal(sent));
        tx.start(sent, v17::Training::Long);
        for _ in 0..(0.05 * FS) as usize {
            rx.feed(0.0);
        }
        for _ in 0..(1.6 * FS) as usize {
            rx.feed(0.4 * tx.next_sample());
        }
        assert_eq!(rx.stage(), v17::Stage::Data, "{sent:?}");
        assert_eq!(rx.rate_read(), Some(Some(sent)));
        assert_eq!(rx.rate(), sent);
        let want: Vec<bool> = rate_signal(sent).iter().copied().cycle().take(128).collect();
        // The first dibit or two may be read while the descrambler fills;
        // the rest is the sixteen bits eight times.
        assert_eq!(rx.segment_three()[16..], want[16..], "{sent:?}");
    }
}
