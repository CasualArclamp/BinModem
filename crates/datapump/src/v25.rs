//! The V.25 answering sequence, for the modems that open a call with it and
//! nothing else: V.23, V.26 bis and V.26 ter.
//!
//! V.23 clause 10, V.26 bis clause 9 and V.26 ter 6.2 each say that, where
//! echo control has to be disabled, "the procedures specified in
//! Recommendation V.25" apply. A call on the switched network cannot know
//! that it does not have to, so the answering modem always sends it:
//!
//! - silence for 1.8 to 2.5 s after it goes off hook (V.25 4.3);
//! - the 2100 Hz answering tone for 3.3 +/- 0.7 s (V.25 2.2, note 1);
//! - silence for 75 +/- 20 ms (V.25 4.4).
//!
//! The calling modem hears the tone, waits for it to stop, and then the two
//! modems are free to send their own signals.
//!
//! Bell 103 and V.21 have their own copy of these numbers in
//! `bell103::timing`. They are not moved here, because that modem is
//! live-proven and this module is new.

use dsp::FskDetector;
use dsp::filter::OnePole;

use crate::v21::{self, Tone};

/// V.25 4.3: silence "for a period between 1.8 and 2.5 s" before the tone.
/// The middle of it.
pub const SILENCE: f64 = 2.15;
/// V.25 2.2 note 1: the answering tone lasts 3.3 +/- 0.7 s.
pub const TONE: f64 = 3.3;
/// V.25 4.4: "a silent period for 75 +/- 20 ms" after the tone.
pub const GAP: f64 = 0.075;

/// The tone is heard this long before the calling end believes it.
const HEARD: f64 = 0.3;
/// And gone this long before the calling end takes it as finished: the
/// shortest gap V.25 4.4 allows, less a margin for the detector's own delay.
const GONE: f64 = 0.040;

/// The most the smoothed, squared discriminator reading may be for what is
/// heard to be the tone: a quarter of the way to the edge of its band.
const WANDER: f64 = 0.0625;

/// The answering end of V.25: silence, tone, silence.
#[derive(Debug)]
pub struct Answerer {
    step: f64,
    elapsed: f64,
    tone: Tone,
}

impl Answerer {
    pub fn new(fs: f64) -> Self {
        Self { step: 1.0 / fs, elapsed: 0.0, tone: Tone::new(v21::ANSWER_TONE, fs) }
    }

    /// One sample to put on the line.
    pub fn next_sample(&mut self) -> f64 {
        self.elapsed += self.step;
        if self.sending_tone() { self.tone.next_sample() } else { 0.0 }
    }

    /// Whether the 2100 Hz tone is on the line now.
    pub fn sending_tone(&self) -> bool {
        self.elapsed >= SILENCE && self.elapsed < SILENCE + TONE
    }

    /// Whether the whole sequence, with the gap after the tone, is over.
    pub fn done(&self) -> bool {
        self.elapsed >= SILENCE + TONE + GAP
    }

    pub fn phase(&self) -> &'static str {
        if self.elapsed < SILENCE {
            "billing delay"
        } else if self.sending_tone() {
            "answer tone"
        } else {
            "after tone"
        }
    }
}

/// The calling end of V.25: hear the tone, then hear it stop.
#[derive(Debug)]
pub struct Listener {
    step: f64,
    /// A discriminator either side of 2100 Hz: a tone reads near its centre.
    ear: FskDetector,
    /// The discriminator's reading squared and smoothed: a tone at 2100 Hz
    /// holds it near nothing, and noise does not.
    wander: OnePole,
    held: f64,
    heard: bool,
    done: bool,
}

impl Listener {
    pub fn new(fs: f64) -> Self {
        Self {
            step: 1.0 / fs,
            ear: FskDetector::new(v21::ANSWER_TONE - 100.0, v21::ANSWER_TONE + 100.0, 300.0, fs),
            wander: OnePole::starting_at(1.0, 0.010, fs),
            held: 0.0,
            heard: false,
            done: false,
        }
    }

    /// One sample from the line. True once the tone has come and gone.
    pub fn feed(&mut self, line: f64) -> bool {
        let level = self.ear.feed(line);
        if self.done {
            return true;
        }
        // The level detector alone is not enough: its threshold is sixty
        // decibels down, and hiss on a real line keeps it up after the tone
        // has gone. A tone also holds the discriminator still.
        let wander = self.wander.process(level.min(4.0).powi(2));
        let tone = self.ear.carrier() && wander < WANDER;
        if !self.heard {
            self.held = if tone { self.held + self.step } else { 0.0 };
            if self.held >= HEARD {
                self.heard = true;
                self.held = 0.0;
            }
        } else {
            self.held = if tone { 0.0 } else { self.held + self.step };
            if self.held >= GONE {
                self.done = true;
            }
        }
        self.done
    }

    /// Whether the tone has been heard, gone or not.
    pub fn heard(&self) -> bool {
        self.heard
    }

    pub fn done(&self) -> bool {
        self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 16_000.0;

    #[test]
    fn the_sequence_has_the_lengths_v25_gives() {
        let mut a = Answerer::new(FS);
        let mut tone_samples = 0usize;
        let mut total = 0usize;
        while !a.done() {
            if a.next_sample() != 0.0 {
                tone_samples += 1;
            }
            total += 1;
        }
        let tone = tone_samples as f64 / FS;
        let all = total as f64 / FS;
        assert!((tone - TONE).abs() < 0.01, "tone {tone}");
        assert!((all - (SILENCE + TONE + GAP)).abs() < 0.01, "all {all}");
    }

    #[test]
    fn the_caller_hears_the_tone_and_then_its_end() {
        let mut a = Answerer::new(FS);
        let mut l = Listener::new(FS);
        let mut done_at = None;
        for i in 0..(7.0 * FS) as usize {
            let s = a.next_sample() * 0.1;
            if l.feed(s) && done_at.is_none() {
                done_at = Some(i as f64 / FS);
            }
        }
        let t = done_at.expect("the caller never heard the end of the tone");
        let end = SILENCE + TONE;
        assert!(t > end && t < end + GAP, "heard the end at {t}, it ended at {end}");
    }

    #[test]
    fn a_v21_mark_is_not_the_answer_tone() {
        let mut l = Listener::new(FS);
        let mut tone = Tone::new(1650.0, FS);
        for _ in 0..(2.0 * FS) as usize {
            l.feed(tone.next_sample() * 0.1);
        }
        assert!(!l.heard());
    }
}
