//! Replay the far echo of a recorded SIP call through the echo canceller.
//!
//! Ignored, because it needs a capture.
//!
//! ```text
//! FAR_ECHO_CAPTURE=captures/live-1795862674.wav \
//!     cargo test --release -p datapump --test far_echo_replay -- --ignored --nocapture
//! ```
//!
//! Channel 1 of a live recording is what this end sent, and channel 0 is
//! what came back: the far modem, and the network's echo of channel 1. The
//! canceller here gets both, exactly as the modem gave them to it. So the
//! echo in the recording is the echo of what the canceller sees go out, and
//! where it moves, the canceller has to follow.
//!
//! The canceller learns the echo over the stretch where the far end is
//! silent and this end sends, as the modem's training segment does. Then
//! it holds its taps, follows the echo's jumps as the modem does on a
//! network echo, and the test prints each jump and the echo left each
//! second.

use dsp::{EchoCanceller, EchoFinder};

const FS: f64 = 16_000.0;

/// Where the far echo of a SIP trunk is looked for: 0.8 s to 1.1 s back.
const FIRST: usize = 12_800;
const LAST: usize = 17_600;

/// The far taps: 4 ms, centred on the reflection, as V.32 places them.
const FAR_TAPS: usize = 64;

/// The near taps and the step, as V.32 has them.
const NEAR_TAPS: usize = 64;
const STEP: f64 = 0.25;

/// Blocks the training stretch is found in: a quarter of a second.
const BLOCK: usize = 4_000;

fn power(x: &[f64]) -> f64 {
    x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64
}

/// The longest run of blocks where this end sends and the far end is
/// silent: what arrives is 15 dB or more under what goes out.
fn training(sent: &[f64], heard: &[f64]) -> (usize, usize) {
    let blocks = sent.len() / BLOCK;
    let loud: Vec<f64> = (0..blocks).map(|b| power(&sent[b * BLOCK..(b + 1) * BLOCK])).collect();
    let mut sorted = loud.clone();
    sorted.sort_by(f64::total_cmp);
    let typical = sorted[blocks / 2];
    let quiet = |b: usize| {
        let range = b * BLOCK..(b + 1) * BLOCK;
        loud[b] > 0.3 * typical && power(&heard[range]) < 0.03 * loud[b]
    };
    let (mut best, mut start) = ((0, 0), None);
    for b in 0..=blocks {
        match (b < blocks && quiet(b), start) {
            (true, None) => start = Some(b),
            (false, Some(s)) => {
                if b - s > best.1 - best.0 {
                    best = (s, b);
                }
                start = None;
            }
            _ => {}
        }
    }
    (best.0 * BLOCK, best.1 * BLOCK)
}

#[test]
#[ignore = "needs a capture"]
fn replay_the_far_echo() {
    let path = std::env::var("FAR_ECHO_CAPTURE").expect("set FAR_ECHO_CAPTURE to a stereo recording");
    let wav = line::wav::read(&path).expect("read the capture");
    let heard: Vec<f64> = wav.channel(0).iter().map(|&x| f64::from(x)).collect();
    let sent: Vec<f64> = wav.channel(1).iter().map(|&x| f64::from(x)).collect();

    let (from, to) = training(&sent, &heard);
    println!("training stretch {:.2} s to {:.2} s", from as f64 / FS, to as f64 / FS);
    assert!(to > from + FS as usize, "no training stretch a second long");

    let mut finder = EchoFinder::new(FIRST, LAST);
    for &x in &sent[from.saturating_sub(LAST)..from] {
        finder.remember(x);
    }
    for (&x, &y) in sent[from..to].iter().zip(&heard[from..to]) {
        finder.feed(x, y);
    }
    let found = finder.best().expect("no reflection");
    println!("reflection at {} samples ({:.2} ms), strength {:.2}", found.delay, found.delay as f64 / 16.0, found.strength);

    let mut ec = EchoCanceller::new(NEAR_TAPS, STEP);
    ec.remember(LAST);
    ec.watch_far_echo(found.delay - FAR_TAPS / 2, FAR_TAPS);
    let start = from.saturating_sub(LAST + 1);
    for i in start..to {
        ec.set_adapting(i >= from);
        ec.process(sent[i], heard[i]);
    }
    if std::env::var_os("FAR_ECHO_FROZEN").is_none() {
        ec.follow_drift(true);
        ec.hold_drift_rate();
    }
    ec.set_adapting(false);
    // The echo before and after the canceller: the correlation with what
    // went out, at the reflection, each second.
    let lags: Vec<usize> = (found.delay - 12..found.delay + 12).chain(found.delay + 148..found.delay + 172).collect();
    let mut before = vec![0.0; lags.len()];
    let mut after = vec![0.0; lags.len()];
    let mut sent_power = 0.0;

    let (mut jumps, mut heard_power, mut left_power) = (0, 0.0, 0.0);
    for i in to..sent.len() {
        let left = ec.process(sent[i], heard[i]);
        heard_power += heard[i] * heard[i];
        left_power += left * left;
        sent_power += sent[i] * sent[i];
        for (k, &l) in lags.iter().enumerate() {
            before[k] += heard[i] * sent[i - l];
            after[k] += left * sent[i - l];
        }
        if ec.jumps() != jumps {
            jumps = ec.jumps();
            println!("{:8.3} s  jump {jumps}", i as f64 / FS);
        }
        if (i - to + 1) % FS as usize == 0 {
            println!(
                "{:8.3} s  left {:.1} dB under what arrived",
                i as f64 / FS,
                10.0 * (heard_power / left_power.max(1e-30)).log10()
            );
            let echo = |c: &[f64], range: std::ops::Range<usize>, p: f64| {
                let (k, v) = c[range.clone()].iter().enumerate().fold((0, 0.0f64), |b, (k, v)| if v.abs() > b.1.abs() { (k, *v) } else { b });
                (lags[range.start + k] as i64 - found.delay as i64, 20.0 * (v.abs() / (p * sent_power).sqrt().max(1e-30)).log10())
            };
            println!(
                "           echo under heard: before {:?} / {:?}, after {:?} / {:?}",
                echo(&before, 0..24, heard_power), echo(&before, 24..48, heard_power),
                echo(&after, 0..24, left_power), echo(&after, 24..48, left_power)
            );
            before.iter_mut().chain(after.iter_mut()).for_each(|v| *v = 0.0);
            (heard_power, left_power, sent_power) = (0.0, 0.0, 0.0);
        }
    }
}
