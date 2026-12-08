//! DTMF: the sixteen key signals of ITU-T Q.23, sent and received.
//!
//! Each key is two tones at the same time. One tone comes from the low group
//! and one from the high group. The sender here makes the tones for a dial
//! string. The detector finds the keys in a line signal.
//!
//! The detector is a simple one. It measures the eight frequencies in short
//! blocks with the Goertzel recurrence. It is not a full ITU-T Q.24 receiver:
//! it does not reject all signals that are 3.5 % off frequency.
//!
//! Only DTMF is here. Other signalling tones are not part of this module.

use std::collections::VecDeque;
use std::f64::consts::TAU;

use crate::nco::Nco;

/// The low group of Q.23, in hertz. One for each row of the keypad.
pub const LOW: [f64; 4] = [697.0, 770.0, 852.0, 941.0];
/// The high group of Q.23, in hertz. One for each column of the keypad.
pub const HIGH: [f64; 4] = [1209.0, 1336.0, 1477.0, 1633.0];

/// The keys, by row (low group) and then by column (high group).
const KEYS: [[char; 4]; 4] = [
    ['1', '2', '3', 'A'],
    ['4', '5', '6', 'B'],
    ['7', '8', '9', 'C'],
    ['*', '0', '#', 'D'],
];

/// The amplitude of the low tone. The line's full scale is 1.
const LOW_LEVEL: f64 = 0.25;
/// The amplitude of the high tone: 2 dB more than the low tone. A line
/// decreases high frequencies more, and senders correct for that.
const HIGH_LEVEL: f64 = 0.315;
/// The time a tone uses to start and to stop, in seconds. A sudden edge is a
/// click, which is energy at all frequencies.
const EDGE_S: f64 = 0.001;

/// The row and the column of a key. Lower-case `a` to `d` are accepted.
fn place(key: char) -> Option<(usize, usize)> {
    let key = key.to_ascii_uppercase();
    for (row, keys) in KEYS.iter().enumerate() {
        if let Some(column) = keys.iter().position(|k| *k == key) {
            return Some((row, column));
        }
    }
    None
}

/// The two frequencies of a key, low then high. `None` if it is not a key.
pub fn frequencies(key: char) -> Option<(f64, f64)> {
    place(key).map(|(row, column)| (LOW[row], HIGH[column]))
}

/// Whether a character is one of the sixteen keys.
pub fn is_key(key: char) -> bool {
    place(key).is_some()
}

/// The durations a sender uses, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// The length of each tone.
    pub tone_ms: u32,
    /// The silence after each tone.
    pub gap_ms: u32,
    /// The silence for a comma in a dial string.
    pub pause_ms: u32,
}

impl Default for Timing {
    /// 95 ms on and 95 ms off, which is the usual default of register S11,
    /// and the 2 s comma of register S8.
    fn default() -> Self {
        Self { tone_ms: 95, gap_ms: 95, pause_ms: 2000 }
    }
}

#[derive(Debug, Clone, Copy)]
enum Item {
    Key(usize, usize),
    Silence(u32),
}

#[derive(Debug, Clone, Copy)]
enum Playing {
    Tone { at: u32, length: u32 },
    Silence { left: u32 },
}

/// Sends keys as DTMF, one sample at a time.
#[derive(Debug, Clone)]
pub struct Sender {
    fs: f64,
    timing: Timing,
    queue: VecDeque<Item>,
    playing: Option<Playing>,
    low: Nco,
    high: Nco,
}

impl Sender {
    pub fn new(fs: f64, timing: Timing) -> Self {
        Self {
            fs,
            timing,
            queue: VecDeque::new(),
            playing: None,
            low: Nco::new(LOW[0], fs),
            high: Nco::new(HIGH[0], fs),
        }
    }

    fn samples(&self, ms: u32) -> u32 {
        (f64::from(ms) * self.fs / 1000.0).round() as u32
    }

    /// Add one key to the queue. Returns `false` if it is not a key.
    pub fn key(&mut self, key: char) -> bool {
        let Some((row, column)) = place(key) else {
            return false;
        };
        self.queue.push_back(Item::Key(row, column));
        self.queue.push_back(Item::Silence(self.samples(self.timing.gap_ms)));
        true
    }

    /// Add a dial string to the queue. Returns the number of keys in it.
    ///
    /// A comma is a pause. All other characters that are not keys are
    /// ignored: the spaces, the brackets and the dial modifiers.
    pub fn dial(&mut self, number: &str) -> usize {
        let mut keys = 0;
        for ch in number.chars() {
            if ch == ',' {
                self.queue.push_back(Item::Silence(self.samples(self.timing.pause_ms)));
            } else if self.key(ch) {
                keys += 1;
            }
        }
        keys
    }

    /// Whether there is nothing more to send.
    pub fn idle(&self) -> bool {
        self.playing.is_none() && self.queue.is_empty()
    }

    /// Remove all that is not sent.
    pub fn clear(&mut self) {
        self.queue.clear();
        self.playing = None;
    }

    /// The next sample for the line. Zero when the sender is idle.
    pub fn step(&mut self) -> f64 {
        loop {
            match self.playing {
                Some(Playing::Tone { at, length }) if at < length => {
                    self.playing = Some(Playing::Tone { at: at + 1, length });
                    let edge = (EDGE_S * self.fs).max(1.0);
                    let from_end = f64::from(length - at);
                    let gain = (f64::from(at + 1) / edge).min(from_end / edge).min(1.0);
                    let (_, low) = self.low.step();
                    let (_, high) = self.high.step();
                    return gain * (LOW_LEVEL * low + HIGH_LEVEL * high);
                }
                Some(Playing::Silence { left }) if left > 0 => {
                    self.playing = Some(Playing::Silence { left: left - 1 });
                    return 0.0;
                }
                _ => {}
            }
            self.playing = match self.queue.pop_front() {
                Some(Item::Key(row, column)) => {
                    self.low = Nco::new(LOW[row], self.fs);
                    self.high = Nco::new(HIGH[column], self.fs);
                    Some(Playing::Tone { at: 0, length: self.samples(self.timing.tone_ms) })
                }
                Some(Item::Silence(left)) => Some(Playing::Silence { left }),
                None => {
                    self.playing = None;
                    return 0.0;
                }
            };
        }
    }
}

/// The length of one detector block, in seconds: one cycle of 73 Hz.
///
/// 697 Hz and 770 Hz are 73 Hz apart, which is the smallest distance in the
/// two groups. With this length each of these two tones is in the null of the
/// other one. All other pairs leak 15 dB down or less.
const BLOCK_S: f64 = 1.0 / 73.0;
/// The smallest tone amplitude the detector accepts.
const FLOOR: f64 = 0.002;
/// The largest power ratio between the two tones of a key: 8 dB.
const TWIST: f64 = 6.31;
/// The power ratio between the strongest tone of a group and each other tone
/// of that group: 6 dB.
const ALONE: f64 = 4.0;
/// The part of the block's energy that the two tones must hold. Speech and
/// modem signals put their energy at many frequencies and fail this test.
const PURITY: f64 = 0.65;
/// The number of equal blocks that start a key, and the number of blocks
/// without the key that end it.
const BLOCKS: u8 = 2;

/// Finds DTMF keys in a signal, one sample at a time.
///
/// A key is reported one time, when two blocks in a row agree. A tone of
/// 42 ms or more is always found. The key ends after two blocks without it,
/// and then the same key can be reported again.
#[derive(Debug, Clone)]
pub struct Detector {
    length: usize,
    coefficient: [f64; 8],
    s1: [f64; 8],
    s2: [f64; 8],
    energy: f64,
    count: usize,
    candidate: Option<char>,
    run: u8,
    misses: u8,
    reported: bool,
}

impl Detector {
    pub fn new(fs: f64) -> Self {
        let mut coefficient = [0.0; 8];
        for (k, f) in LOW.iter().chain(HIGH.iter()).enumerate() {
            coefficient[k] = 2.0 * (TAU * f / fs).cos();
        }
        Self {
            length: (fs * BLOCK_S).round().max(8.0) as usize,
            coefficient,
            s1: [0.0; 8],
            s2: [0.0; 8],
            energy: 0.0,
            count: 0,
            candidate: None,
            run: 0,
            misses: 0,
            reported: false,
        }
    }

    /// Whether a key is on the line at this time.
    pub fn key_down(&self) -> bool {
        self.reported
    }

    /// Forget all that was heard.
    pub fn reset(&mut self) {
        self.s1 = [0.0; 8];
        self.s2 = [0.0; 8];
        self.energy = 0.0;
        self.count = 0;
        self.candidate = None;
        self.run = 0;
        self.misses = 0;
        self.reported = false;
    }

    /// Take one sample. Returns a key at the moment the detector is sure of
    /// it, one time for each press.
    pub fn feed(&mut self, x: f64) -> Option<char> {
        for k in 0..8 {
            let s = x + self.coefficient[k] * self.s1[k] - self.s2[k];
            self.s2[k] = self.s1[k];
            self.s1[k] = s;
        }
        self.energy += x * x;
        self.count += 1;
        if self.count < self.length {
            return None;
        }
        let heard = self.decide();
        self.s1 = [0.0; 8];
        self.s2 = [0.0; 8];
        self.energy = 0.0;
        self.count = 0;
        self.follow(heard)
    }

    /// The key in the block that just ended, if the block is a clean key.
    fn decide(&self) -> Option<char> {
        let mut power = [0.0; 8];
        for (k, p) in power.iter_mut().enumerate() {
            let (s1, s2) = (self.s1[k], self.s2[k]);
            *p = s1 * s1 + s2 * s2 - self.coefficient[k] * s1 * s2;
        }
        let strongest = |group: &[f64]| {
            let mut best = 0;
            for (k, p) in group.iter().enumerate() {
                if *p > group[best] {
                    best = k;
                }
            }
            best
        };
        let (low, high) = power.split_at(4);
        let (row, column) = (strongest(low), strongest(high));
        let (p_low, p_high) = (low[row], high[column]);

        // A sine of amplitude A reads as (A N / 2) squared.
        let n = self.length as f64;
        let floor = (FLOOR * n / 2.0).powi(2);
        if p_low < floor || p_high < floor {
            return None;
        }
        if p_low > TWIST * p_high || p_high > TWIST * p_low {
            return None;
        }
        let alone = |group: &[f64], best: usize| {
            group.iter().enumerate().all(|(k, p)| k == best || *p * ALONE < group[best])
        };
        if !alone(low, row) || !alone(high, column) {
            return None;
        }
        // The same sine has an energy of A squared N / 2 in the block.
        if 2.0 * (p_low + p_high) / n < PURITY * self.energy {
            return None;
        }
        Some(KEYS[row][column])
    }

    /// Change the block decisions into key presses.
    fn follow(&mut self, heard: Option<char>) -> Option<char> {
        if heard.is_some() && heard == self.candidate {
            self.misses = 0;
            if self.reported {
                return None;
            }
            self.run += 1;
            if self.run >= BLOCKS {
                self.reported = true;
                return heard;
            }
            return None;
        }
        if self.reported {
            // A key that is down stays down through one bad block.
            self.misses += 1;
            if self.misses < BLOCKS {
                return None;
            }
        }
        self.candidate = heard;
        self.run = u8::from(heard.is_some());
        self.misses = 0;
        self.reported = false;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &str = "1234567890*#ABCD";

    /// A small repeatable noise source, uniform in -1 to 1.
    struct Noise(u64);
    impl Noise {
        fn next(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
        }
    }

    fn send(number: &str, fs: f64, timing: Timing) -> Vec<f64> {
        let mut sender = Sender::new(fs, timing);
        sender.dial(number);
        let mut out = vec![0.0; (fs * 0.03) as usize];
        while !sender.idle() {
            out.push(sender.step());
        }
        out
    }

    fn hear(signal: &[f64], fs: f64) -> String {
        let mut detector = Detector::new(fs);
        signal.iter().filter_map(|x| detector.feed(*x)).collect()
    }

    /// Two tones of a given length, with no sender between them and the test.
    fn pair(low: f64, high: f64, a_low: f64, a_high: f64, ms: f64, fs: f64) -> Vec<f64> {
        let n = (fs * ms / 1000.0) as usize;
        let mut out: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / fs;
                a_low * (TAU * low * t).sin() + a_high * (TAU * high * t).sin()
            })
            .collect();
        out.extend(vec![0.0; (fs * 0.1) as usize]);
        out
    }

    #[test]
    fn the_frequencies_are_those_of_q23() {
        assert_eq!(frequencies('1'), Some((697.0, 1209.0)));
        assert_eq!(frequencies('0'), Some((941.0, 1336.0)));
        assert_eq!(frequencies('#'), Some((941.0, 1477.0)));
        assert_eq!(frequencies('d'), Some((941.0, 1633.0)));
        assert_eq!(frequencies('E'), None);
        assert!(!is_key(','));
    }

    #[test]
    fn every_key_goes_there_and_back_at_each_rate() {
        for fs in [8000.0, 9600.0, 16000.0, 44100.0, 48000.0] {
            let signal = send(ALL, fs, Timing::default());
            assert_eq!(hear(&signal, fs), ALL, "at {fs} Hz");
        }
    }

    #[test]
    fn fast_dialling_is_heard_and_a_repeated_key_is_two_keys() {
        let timing = Timing { tone_ms: 50, gap_ms: 50, pause_ms: 100 };
        let signal = send("5551234,,99##", 8000.0, timing);
        assert_eq!(hear(&signal, 8000.0), "555123499##");
    }

    #[test]
    fn a_dial_string_keeps_its_keys_and_drops_the_rest() {
        let mut sender = Sender::new(8000.0, Timing::default());
        assert_eq!(sender.dial("T (03) 9876-5432 w"), 10);
        assert!(!sender.key('x'));
        assert!(!sender.idle());
        sender.clear();
        assert!(sender.idle());
        assert_eq!(sender.step(), 0.0);
    }

    #[test]
    fn the_keys_are_heard_through_noise() {
        let mut noise = Noise(7);
        // Tones of 0.25 and 0.315 in noise of 0.03 RMS: about 16 dB.
        let signal: Vec<f64> = send(ALL, 8000.0, Timing::default())
            .iter()
            .map(|x| x + 0.052 * noise.next())
            .collect();
        assert_eq!(hear(&signal, 8000.0), ALL);
    }

    #[test]
    fn a_quiet_line_and_a_loud_line_read_the_same() {
        for gain in [0.02, 0.5, 1.5] {
            let signal: Vec<f64> = send(ALL, 8000.0, Timing::default()).iter().map(|x| x * gain).collect();
            assert_eq!(hear(&signal, 8000.0), ALL, "gain {gain}");
        }
    }

    #[test]
    fn noise_alone_is_no_key() {
        let mut noise = Noise(1);
        let signal: Vec<f64> = (0..8000 * 30).map(|_| 0.3 * noise.next()).collect();
        assert_eq!(hear(&signal, 8000.0), "");
    }

    #[test]
    fn one_tone_alone_is_no_key() {
        for f in LOW.iter().chain(HIGH.iter()) {
            assert_eq!(hear(&pair(*f, 0.0, 0.3, 0.0, 200.0, 8000.0), 8000.0), "", "{f} Hz");
        }
        // Nor are a modem's answer tone and its carriers.
        for f in [1100.0, 1800.0, 2100.0, 2225.0] {
            assert_eq!(hear(&pair(f, 0.0, 0.3, 0.0, 500.0, 8000.0), 8000.0), "", "{f} Hz");
        }
    }

    #[test]
    fn a_short_burst_is_no_key() {
        assert_eq!(hear(&pair(770.0, 1336.0, 0.25, 0.3, 12.0, 8000.0), 8000.0), "");
    }

    #[test]
    fn frequency_tolerance() {
        // Q.24 wants 1.5 % accepted.
        for off in [0.985, 1.015] {
            for key in ALL.chars() {
                let (low, high) = frequencies(key).unwrap();
                let signal = pair(low * off, high * off, 0.25, 0.3, 100.0, 8000.0);
                assert_eq!(hear(&signal, 8000.0), key.to_string(), "{key} at {off}");
            }
        }
        // A high tone 3.5 % off is not the key.
        let signal = pair(697.0, 1633.0 * 1.035, 0.25, 0.3, 100.0, 8000.0);
        assert_eq!(hear(&signal, 8000.0), "");
    }

    #[test]
    fn twist() {
        // 6 dB each way is a key.
        assert_eq!(hear(&pair(852.0, 1477.0, 0.3, 0.15, 100.0, 8000.0), 8000.0), "9");
        assert_eq!(hear(&pair(852.0, 1477.0, 0.15, 0.3, 100.0, 8000.0), 8000.0), "9");
        // 12 dB is not.
        assert_eq!(hear(&pair(852.0, 1477.0, 0.4, 0.1, 100.0, 8000.0), 8000.0), "");
    }

    #[test]
    fn a_key_held_down_is_one_key() {
        assert_eq!(hear(&pair(941.0, 1209.0, 0.25, 0.3, 3000.0, 8000.0), 8000.0), "*");
    }
}
