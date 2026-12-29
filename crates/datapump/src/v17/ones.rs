//! HST's training, read without knowing it in advance.
//!
//! A Courier opens the forward channel with A and B in turn, C and D in turn,
//! and then TRN: ones through V.17's scrambler, two bits a symbol, on the four
//! states by V.32's Table 4. Neither the lengths nor what the scrambler holds
//! at the start of TRN is the same at every far end. A recorded Courier sends
//! 72 + 8 symbols, four more (A C C B) and about 189 of TRN, and its scrambler
//! carries on from the bits before TRN. The Courier's firmware has 180 + 72 +
//! 200 or 3096, and libv90modem sends those with the scrambler from zero.
//! `docs/design/hst.md` has the sources.
//!
//! None of that has to be known. The scrambler makes each bit from the 23
//! before it on the line, so once 23 bits have been read right every bit of
//! TRN is known, before and after them. [`find`] looks for the longest run
//! that agrees with itself and works out the rest from it.

use super::State;

/// Bits the scrambler reaches back (clause 4).
const MEMORY: usize = 23;

/// Bits in a row that must agree with the ones before them. A wrong bit in
/// the 23 a run is worked out from would break the run within 23 bits.
const RUN: usize = 24;

/// Where TRN was found, and every symbol of it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Found {
    /// The first symbol, counted from the first one read, that is TRN's.
    pub first: usize,
    /// The next 23 bits before `sent.len()`, newest last.
    memory: Vec<bool>,
    /// The states from the first symbol read on. Those before `first` are
    /// what TRN would have been there, and not what was sent.
    pub states: Vec<State>,
}

impl Found {
    /// The next symbol of TRN, after the last in `states`.
    fn step(&mut self) {
        let mut bit = || {
            let n = self.memory.len();
            let out = !(self.memory[n - 18] ^ self.memory[n - 23]);
            self.memory.remove(0);
            self.memory.push(out);
            out
        };
        let (a, b) = (bit(), bit());
        self.states.push(state(a, b));
    }

    /// Symbol `k` of TRN, counted as `states` is.
    pub fn state(&mut self, k: usize) -> State {
        while self.states.len() <= k {
            self.step();
        }
        self.states[k]
    }
}

/// V.32's Table 4: 00 is A, 01 B, 11 C and 10 D, the first bit in time first.
fn state(first: bool, second: bool) -> State {
    match (first, second) {
        (false, false) => State::A,
        (false, true) => State::B,
        (true, true) => State::C,
        (true, false) => State::D,
    }
}

fn bits(state: State) -> [bool; 2] {
    match state {
        State::A => [false, false],
        State::B => [false, true],
        State::C => [true, true],
        State::D => [true, false],
    }
}

/// Look for TRN in `read`, each symbol the label of its nearest state, right
/// to within one quarter turn for all of them.
pub(super) fn find(read: &[usize]) -> Option<Found> {
    let line = |turn: usize| -> Vec<bool> { read.iter().flat_map(|&label| bits(State::ALL[(label + turn) % 4])).collect() };
    // The longest run, where it ends, and the turn it was read with.
    let mut best = (0, 0, 0);
    for turn in 0..4 {
        let line = line(turn);
        let mut run = 0;
        for n in MEMORY..line.len() {
            run = if line[n] != (line[n - 18] ^ line[n - 23]) { run + 1 } else { 0 };
            best = best.max((run, n + 1, turn));
        }
    }
    let (run, end, turn) = best;
    if run < RUN {
        return None;
    }
    let line = line(turn);
    // Back from the run's own 23 bits, and on to the end of what was read.
    let mut sent = line.clone();
    for n in (0..end - run - MEMORY).rev() {
        sent[n] = !(sent[n + 23] ^ sent[n + 5]);
    }
    for n in end..sent.len() {
        sent[n] = !(sent[n - 18] ^ sent[n - 23]);
    }
    // TRN begins where the symbols stop agreeing, looking back. Chance makes
    // one in two or four of the others agree and noise makes few of TRN's
    // disagree, so one that does not counts against three that do.
    let sure = (end - run - MEMORY).div_ceil(2);
    let (mut first, mut score, mut best) = (sure, 0, 0);
    for k in (0..sure).rev() {
        score += if sent[2 * k..2 * k + 2] == line[2 * k..2 * k + 2] { 1 } else { -3 };
        if score > best {
            (first, best) = (k, score);
        }
    }
    let states = sent.as_chunks::<2>().0.iter().map(|&[a, b]| state(a, b)).collect();
    let memory = sent[sent.len() - MEMORY..].to_vec();
    Some(Found { first, memory, states })
}

#[cfg(test)]
mod tests {
    use super::super::{Conditioning, scrambler};
    use super::*;

    /// C and D in turn, what follows them, and `n` symbols of TRN.
    fn training(cd: usize, marker: &[State], n: usize, carried: bool) -> Vec<State> {
        let mut out: Vec<State> = (0..cd).map(|k| if k % 2 == 0 { State::C } else { State::D }).collect();
        out.extend(marker);
        let mut s = scrambler();
        if carried {
            for bit in out.iter().flat_map(|&s| bits(s)) {
                s.descramble(bit);
            }
        }
        out.extend((0..n).map(|_| {
            let first = s.scramble(true);
            state(first, s.scramble(true))
        }));
        out
    }

    fn check(sent: &[State], first: usize) {
        for turn in 0..4 {
            let mut read: Vec<usize> = sent.iter().take(112).map(|&s| (s as usize + turn) % 4).collect();
            // A symbol in thirty wrong; a run needs 24 right.
            for k in (15..read.len()).step_by(30) {
                read[k] = (read[k] + 1) % 4;
            }
            let mut found = find(&read).expect("TRN is there");
            // A scrambler that carries on has the symbols before TRN in it, so
            // those can be told too. A wrong one near the start can hide a few.
            assert!(found.first <= first + 4, "TRN from {}, not {first}", found.first);
            for (k, &s) in sent.iter().enumerate().skip(found.first + 1) {
                assert_eq!(found.state(k), s, "symbol {k}, turned by {turn}");
            }
        }
    }

    #[test]
    fn a_recorded_couriers_training_is_worked_out() {
        use State::{A, B, C};
        check(&training(8, &[A, C, C, B], 189, true), 12);
    }

    #[test]
    fn the_firmwares_lengths_from_a_cleared_scrambler_are_too() {
        check(&training(72, &[], 200, false), 72);
        check(&training(72, &[], 3096, false), 72);
    }

    #[test]
    fn v17s_segment_two_is_the_same_signal_half_a_turn_round() {
        let mut two = Conditioning::new();
        let read: Vec<usize> = (0..112).map(|_| two.next_state() as usize).collect();
        assert_eq!(find(&read).map(|f| f.first), Some(0));
    }

    #[test]
    fn data_is_not_taken_for_it() {
        let mut seed = 0x2545_f491u32;
        for _ in 0..2000 {
            let read: Vec<usize> = (0..112)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    (seed >> 30) as usize
                })
                .collect();
            assert_eq!(find(&read), None);
        }
    }
}
