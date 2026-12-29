//! A first look at four-state symbols before anything has been trained.
//!
//! [`Core::train`] solves the equaliser on a sequence that is known before it
//! arrives. HST's training is not: how long it is, and what its scrambler
//! holds when it starts, differ from one far end to the next. It is on four
//! states a quarter turn apart, though, and those can be read through the
//! pulse's matched filter alone on any line a call works on. What they say
//! name the sequence, and the training can then be solved for as any other.

use super::blind::matched;
use super::train::ridge;
use super::{Core, REACH, apply};
use crate::{Complex, least_squares};

/// Places tried across one symbol for where the symbols fall.
const PLACES: usize = 8;

/// The matched filter leaves a sloped line's smear in the symbols, so they are
/// then equalised against their own decisions, this many times over, by taps
/// this many half symbols either side: few, for few symbols to solve on.
const PASSES: usize = 6;
const NEAR: usize = 7;

/// Symbols read by the matched filter.
#[derive(Debug, Clone)]
pub struct Rough {
    /// The symbols at unit power, with the carrier's turn out and the phase
    /// right to within a quarter turn.
    pub points: Vec<Complex>,
    /// The carrier's turn a symbol, in radians.
    pub turn: f64,
}

impl Core {
    /// Read `count` symbols from half-symbol sample `start`, give or take
    /// half a symbol, against the four quarter turns of `state`, which is at
    /// unit power. `turn` is the carrier's turn as the hunt measured it, and
    /// `rolloff` the far end's, or near enough. None if not all of the
    /// samples are kept.
    pub fn rough(&self, start: u64, count: usize, state: Complex, turn: f64, rolloff: f64) -> Option<Rough> {
        let first = start.checked_sub(self.front.first)? as usize;
        let t0 = *self.front.times.get(first)?;
        let step = self.front.half * (1.0 + self.front.drift);
        let taps = matched(rolloff);
        let fourth = |z: Complex| z * z * z * z;
        let reference = fourth(state).conj();
        let nearest = |z: Complex| {
            (0..4)
                .map(|q| state * Complex::from_polar(1.0, f64::from(q) * std::f64::consts::FRAC_PI_2))
                .min_by(|a, b| (z - *a).norm_sqr().total_cmp(&(z - *b).norm_sqr()))
                .unwrap_or(state)
        };
        let mut best: Option<(f64, Rough, Vec<Complex>)> = None;
        for place in 0..PLACES {
            // From half a symbol before `start` to half a symbol after it.
            let shift = 2.0 * place as f64 / PLACES as f64 - 1.0;
            let halves: Option<Vec<Complex>> = (0..2 * (count + REACH))
                .map(|h| self.front.interpolate(t0 + (h as f64 + shift - REACH as f64) * step))
                .collect();
            let halves = halves?;
            let mut points: Vec<Complex> = (0..count)
                .map(|k| apply(&taps, &halves[2 * k..=2 * k + 2 * REACH]) * Complex::from_polar(1.0, -turn * k as f64))
                .collect();
            let power = points.iter().map(|z| z.norm_sqr()).sum::<f64>() / count.max(1) as f64;
            if power <= 0.0 {
                return None;
            }
            // Raised to the fourth power the four states are one, so what is
            // left is the carrier: its phase, and how far it turns between
            // the halves of the stretch.
            let lean = |z: &[Complex]| z.iter().fold(Complex::ZERO, |sum, &z| sum + fourth(z)) * reference;
            let middle = count / 2;
            let left = (lean(&points[middle..]) * lean(&points[..middle]).conj()).arg() / (4 * middle.max(1)) as f64;
            for (k, z) in points.iter_mut().enumerate() {
                *z = *z * Complex::from_polar(1.0 / power.sqrt(), -left * k as f64);
            }
            let phase = Complex::from_polar(1.0, -lean(&points).arg() / 4.0);
            let mut error = 0.0;
            for z in &mut points {
                *z = *z * phase;
                error += (*z - nearest(*z)).norm_sqr();
            }
            if best.as_ref().is_none_or(|(least, ..)| error < *least) {
                best = Some((error, Rough { points, turn: turn + left }, halves));
            }
        }
        let (_, mut rough, halves) = best?;
        let middle = count / 2;
        for _ in 0..PASSES {
            let rows: Vec<Vec<Complex>> = (0..count)
                .map(|k| {
                    let spin = Complex::from_polar(1.0, -rough.turn * k as f64);
                    halves[2 * k + REACH - NEAR..=2 * k + REACH + NEAR].iter().map(|x| *x * spin).collect()
                })
                .collect();
            let rows: Vec<&[Complex]> = rows.iter().map(Vec::as_slice).collect();
            let wanted: Vec<Complex> = rough.points.iter().map(|z| nearest(*z)).collect();
            let Some(taps) = least_squares(&rows, &wanted, ridge(&rows)) else { break };
            for (z, row) in rough.points.iter_mut().zip(&rows) {
                *z = apply(&taps, row);
            }
            // The turn that is left leans the late symbols against the early.
            let lean = |range: std::ops::Range<usize>| range.fold(Complex::ZERO, |sum, k| sum + rough.points[k] * wanted[k].conj());
            let left = (lean(middle..count) * lean(0..middle).conj()).arg() / middle.max(1) as f64;
            rough.turn += left;
            for (k, z) in rough.points.iter_mut().enumerate() {
                *z = *z * Complex::from_polar(1.0, left * (middle as f64 - k as f64));
            }
        }
        Some(rough)
    }
}
