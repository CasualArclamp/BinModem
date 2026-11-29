//! A V.91 modem on a line that runs at its own rate: a sound card, or a VoIP
//! call whose G.711 octets the line can hand over as they are.
//!
//! V.91 wants a digital path, and the only digital path a softmodem has is a
//! VoIP call carrying G.711. Then both directions are exact, and what goes
//! through [`Line::give_exact`] and [`Line::take_exact`] is the network's own
//! levels at 8000 Hz. On anything else -- a sound card, a call that is
//! transcoded -- the levels go through a rate conversion and arrive blurred,
//! and V.91's start-up fails, as it should: the route is not digital.

use std::collections::VecDeque;

use dsp::Resampler;

use super::FS;
use super::modem::{Modem, Settings, Status};

/// Output samples kept in hand (as [`crate::v90::server`] keeps them).
const SLACK: usize = 8;

#[derive(Debug, Clone)]
pub struct Line {
    modem: Modem,
    down: Resampler,
    up: Resampler,
    arrived: Vec<f64>,
    made: Vec<f64>,
    out: VecDeque<f64>,
    exact: Vec<f64>,
    exact_in: VecDeque<f64>,
}

impl Line {
    /// From the end of V.8, with `lead_in` seconds of its handover silence
    /// still to run.
    pub fn new(fs: f64, settings: Settings, lead_in: f64) -> Self {
        Self {
            modem: Modem::new(settings, lead_in),
            down: Resampler::new(fs, FS),
            up: Resampler::new(FS, fs),
            arrived: Vec::with_capacity(4),
            made: Vec::with_capacity(8),
            out: VecDeque::from(vec![0.0; SLACK]),
            exact: Vec::new(),
            exact_in: VecDeque::new(),
        }
    }

    pub fn modem(&self) -> &Modem {
        &self.modem
    }

    pub fn modem_mut(&mut self) -> &mut Modem {
        &mut self.modem
    }

    /// What the network delivered, one level an 8000 Hz sample, for the
    /// samples [`Line::step`] is about to be given.
    pub fn give_exact(&mut self, levels: &[f64]) {
        self.exact_in.extend(levels.iter().copied());
        while self.exact_in.len() > 4096 {
            self.exact_in.pop_front();
        }
    }

    /// The levels the modem made since the last call, one an 8000 Hz
    /// sample, appended to `into`.
    pub fn take_exact(&mut self, into: &mut Vec<f64>) {
        into.append(&mut self.exact);
    }

    /// One line sample in, one out.
    pub fn step(&mut self, line: f64) -> f64 {
        self.arrived.clear();
        self.down.process(line, &mut self.arrived);
        for i in 0..self.arrived.len() {
            let arrived = self.exact_in.pop_front().unwrap_or(self.arrived[i]);
            let level = self.modem.step(arrived);
            self.exact.push(level);
            if self.exact.len() > 4096 {
                self.exact.drain(..2048);
            }
            self.made.clear();
            self.up.process(level, &mut self.made);
            self.out.extend(self.made.iter().copied());
        }
        while self.out.len() > 2 * SLACK {
            self.out.pop_front();
        }
        self.out.pop_front().unwrap_or(0.0)
    }

    pub fn status(&self) -> Status {
        self.modem.status()
    }

    pub fn phase(&self) -> &'static str {
        self.modem.phase()
    }
}
