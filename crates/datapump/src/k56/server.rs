//! The K56flex server from the end of phase 2 on: at the network's 8000 Hz,
//! one sample in and one octet's level out.
//!
//! ```text
//! server  silence R1 TRN1A TRN1B TRN1C Js  silence ....... R2 TRN2A MARK TRN2B ... MP MP' E B1 data
//! client  (quiet .........................) S S' PP TRN J24 ... J24 J' TRN MP ... MP' E B1 data
//! ```
//!
//! libv90modem's `docs/history/k56-facts.md`, "Training down", "Upstream and
//! J24" and "Phase 4". After a flagged INFO1a the client skips V.34's phase
//! 3 and waits for the server's PCM. Once it has our Js it sends V.34's
//! phase 3 as a call modem (S, S-bar, PP, TRN) and then J24: V.34's J with
//! an octet after it that says what the line does to our codes, the digital
//! pad and the robbed bits. It repeats J24 until it sees our TRN2A, then
//! sends J', TRN at the points its J asked for, and its MP until ours is in,
//! then MP', E and B1, as a V.34 call modem does. Its upstream is V.34 data,
//! scrambled with GPC, the call modem's polynomial, as our MP asks: 16
//! states, linear, minimum shaping.
//!
//! In data mode the client may renegotiate: S, S-bar, TRN on four points
//! and MP; the server answers at its next frame boundary with R2 and a short
//! phase 4 ("Rate renegotiation"). A client that sends tone B has asked for
//! a retrain: phase 2 again and the whole training (see
//! [`Modem::take_retrain`]). The server starts neither.

use std::collections::VecDeque;

use super::Code;
use super::encoder::{self, B1_FRAMES, Encoder, FRAME, Line};
use super::train::{Segment, Training};
use crate::v32::Mode;
use crate::v34::data::{Decoder as UpstreamDecoder, Params};
use crate::v34::frame::Framing;
use crate::v34::mp::{Finder, Found, Mp, Trellis};
use crate::v34::phase2::Role;
use crate::v34::qam::Band;
use crate::v34::receiver::{self, Heard, Receiver, Reference};
use crate::v34::signals::{self, Reader, Size};
use crate::v34::training::{RetrainWatch, SWatch, Watched};
use crate::v34::trellis::Code as TrellisCode;

/// The network's rate.
pub const FS: f64 = 8000.0;

/// The start-up's time limit. The reference call (the facts' "Harness")
/// took some 11 s from INFO1a to data.
const STARTUP: f64 = 30.0;
/// The client's J24 after silence 2 began: D-Modem's 3 s, after which R2
/// goes anyway ("Phase 4", D-Modem's waits).
const J_WAIT: f64 = 3.0;
/// The client's MP after TRN2B began: D-Modem's 8 s.
const MP_WAIT: f64 = 8.0;
/// A renegotiation's, from the client's S.
const RENEGOTIATION: f64 = 8.0;
/// The fastest downstream: rate code 13, 56000 bit/s.
pub const TOP: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    /// In data mode: the payload rates, downstream and upstream, in bit/s.
    Connected { downstream: u32, upstream: u32 },
    Failed(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The client's S and its turn to S-bar.
    AwaitS,
    Training,
    /// TRN, then J24 until J'.
    ReadJ,
    /// TRN, MP, MP' and E.
    Phase4,
    Data,
    /// The client's S in data mode: S-bar, then TRN, MP, MP' and E.
    RenegotiationS,
    Finished,
}

/// What the server knows of the call from phase 2.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// The upstream's symbol rate and carrier, as our INFO1a set them.
    pub band: Band,
    /// The fastest downstream rate to agree, 0 (32000) to [`TOP`] (56000).
    pub top: usize,
    /// The fastest upstream rate to agree, as a multiple of 2400.
    pub top_upstream: u8,
}

/// The K56flex server, phase 3 on.
#[derive(Debug, Clone)]
pub struct Modem {
    settings: Settings,
    now: u64,
    stage: Stage,
    status: Status,
    deadline: Option<(u64, &'static str)>,
    training: Training,
    in_training: bool,
    encoder: Option<Encoder>,
    frame: VecDeque<Code>,
    /// B1's frames still to send downstream.
    b1_frames: usize,
    /// A renegotiation asked for, to start at the next frame boundary.
    renegotiate: bool,
    line: Line,
    /// Silence 2's symbols, for the J's wait.
    silence_2: usize,
    trn2b: usize,
    rx: Receiver,
    reader: Reader,
    size: Size,
    trn: bool,
    grace: usize,
    trn_symbols: usize,
    bits: VecDeque<bool>,
    j: Option<[bool; 16]>,
    finder: Finder,
    client_mp: Option<Mp>,
    ours: Option<Mp>,
    decoder: Option<UpstreamDecoder>,
    b1_up: usize,
    received: Vec<bool>,
    to_send: VecDeque<bool>,
    downstream: u32,
    upstream: u32,
    renegotiations: u32,
    retrain: bool,
    s_watch: SWatch,
    retrain_watch: RetrainWatch,
    trace: bool,
    notes: Vec<String>,
}

impl Modem {
    pub fn new(settings: Settings) -> Self {
        let mut rx = Receiver::new(settings.band, FS);
        rx.hunt();
        Self {
            settings,
            now: 0,
            stage: Stage::AwaitS,
            status: Status::Running,
            deadline: Some(((STARTUP * FS) as u64, "the K56flex start-up did not finish")),
            training: Training::new(),
            in_training: true,
            encoder: None,
            frame: VecDeque::with_capacity(FRAME),
            b1_frames: 0,
            renegotiate: false,
            line: Line::default(),
            silence_2: 0,
            trn2b: 0,
            rx,
            // The client is V.34's call modem: GPC.
            reader: Reader::new(Mode::Call),
            size: Size::Four,
            trn: true,
            grace: 0,
            trn_symbols: 0,
            bits: VecDeque::with_capacity(48),
            j: None,
            finder: Finder::new(),
            client_mp: None,
            ours: None,
            decoder: None,
            b1_up: 0,
            received: Vec::new(),
            to_send: VecDeque::new(),
            downstream: 0,
            upstream: 0,
            renegotiations: 0,
            retrain: false,
            s_watch: SWatch::default(),
            retrain_watch: RetrainWatch::new(Role::Call, FS),
            trace: std::env::var_os("K56_TRACE").is_some(),
            notes: Vec::new(),
        }
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn phase(&self) -> &'static str {
        match self.stage {
            Stage::AwaitS | Stage::Training | Stage::ReadJ if self.training.segment() == Segment::Silence2 => {
                "K56flex phase 3: the client's training"
            }
            Stage::AwaitS | Stage::Training | Stage::ReadJ => "K56flex phase 3: training",
            Stage::Phase4 | Stage::RenegotiationS if self.training.is_renegotiation() => "K56flex rate renegotiation",
            Stage::Phase4 | Stage::RenegotiationS => "K56flex phase 4",
            Stage::Data if self.in_training => "K56flex rate renegotiation",
            Stage::Data => "K56flex data",
            Stage::Finished => "K56flex finished",
        }
    }

    /// The line the client's J24 reported.
    pub fn line(&self) -> Line {
        self.line
    }

    pub fn client_mp(&self) -> Option<Mp> {
        self.client_mp
    }

    pub fn renegotiations(&self) -> u32 {
        self.renegotiations
    }

    /// Whether the client has asked for a retrain since this was last asked:
    /// the call goes back to phase 2.
    pub fn take_retrain(&mut self) -> bool {
        std::mem::take(&mut self.retrain)
    }

    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    pub fn last_point(&self) -> Option<(f64, f64)> {
        self.rx.last_point().map(Into::into)
    }

    pub fn upstream_peak(&self) -> f64 {
        match self.decoder.as_ref() {
            Some(decoder) => decoder.peak(),
            None if self.size == Size::Sixteen => 3.0 / 10f64.sqrt(),
            None => std::f64::consts::FRAC_1_SQRT_2,
        }
    }

    pub fn upstream_points(&self) -> usize {
        match self.decoder.as_ref() {
            Some(decoder) => decoder.params().framing.l,
            None if self.size == Size::Sixteen => 16,
            None => 4,
        }
    }

    pub fn snr_db(&self) -> f64 {
        self.rx.snr_db()
    }

    pub fn take_bits(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.received)
    }

    pub fn send_bits(&mut self, bits: &[bool]) {
        self.to_send.extend(bits.iter().copied());
    }

    pub fn pending_bits(&self) -> usize {
        self.to_send.len()
    }

    /// End the call where it is, with nothing sent: no K56flex cleardown is
    /// known, and V.42's DISC comes first in practice (the facts'
    /// "Retrain").
    pub fn end(&mut self) {
        self.note("ended".to_owned());
        self.status = Status::Failed("cleared down");
        self.stage = Stage::Finished;
    }

    fn note(&mut self, text: String) {
        if self.trace {
            eprintln!("[k56 {:8.3}] {text}", self.now as f64 / FS);
        }
        self.notes.push(format!("K56flex: {text}"));
    }

    fn fail(&mut self, why: &'static str) {
        self.note(format!("failed: {why}"));
        self.status = Status::Failed(why);
        self.stage = Stage::Finished;
    }

    /// One network sample in, one level out (a codeword's value over 32768).
    pub fn step(&mut self, input: f64) -> f64 {
        self.now += 1;
        self.rx.feed(input);
        if matches!(self.stage, Stage::Data | Stage::RenegotiationS) && self.retrain_watch.feed(input, FS) {
            // V.34 11.5: tone B from the call modem. Phase 2 again, and the
            // whole training after it ("Retrain").
            self.note("the client's tone B: a retrain".to_owned());
            self.retrain = true;
            self.stage = Stage::Finished;
            self.status = Status::Running;
        }
        while let Some(heard) = self.rx.heard() {
            if self.stage != Stage::Finished {
                self.heard(heard);
            }
        }
        if let Some((at, why)) = self.deadline
            && self.now > at
            && self.stage != Stage::Finished
        {
            self.fail(why);
        }
        if self.stage == Stage::Finished {
            return 0.0;
        }
        let code = self.next_code();
        super::level(code)
    }

    /// The next code downstream.
    fn next_code(&mut self) -> Code {
        if self.in_training {
            match self.training.segment() {
                Segment::Silence2 if self.training.awaits_j() => {
                    self.silence_2 += 1;
                    if self.silence_2 as f64 > J_WAIT * FS {
                        self.note("no J24 from the client: R2 anyway, with no pad".to_owned());
                        self.training.heard_j(0, true);
                    }
                }
                Segment::Trn2b => {
                    self.trn2b += 1;
                    if self.training.wants_mp() && self.trn2b as f64 > MP_WAIT * FS {
                        self.fail("the client's MP did not come");
                        return 0x80;
                    }
                }
                _ => {}
            }
            if let Some(code) = self.training.next_symbol() {
                return code;
            }
            self.begin_data();
        }
        if self.frame.is_empty() {
            if self.renegotiate {
                self.renegotiate = false;
                self.start_renegotiation();
                return self.next_code();
            }
            self.fill_frame();
        }
        self.training.data_symbol();
        self.frame.pop_front().unwrap_or(0x80)
    }

    fn begin_data(&mut self) {
        self.in_training = false;
        let Some(mp) = self.client_mp else {
            self.fail("data mode with no MP from the client");
            return;
        };
        let index = self.down_index(&mp);
        let encoder = Encoder::new(index, self.line);
        self.downstream = encoder.rate();
        self.note(format!(
            "data downstream at {} bit/s, pad {}, robbed {:02x}",
            self.downstream, self.line.pad, self.line.robbed
        ));
        self.encoder = Some(encoder);
        self.b1_frames = B1_FRAMES;
        self.frame.clear();
        self.connect();
    }

    fn fill_frame(&mut self) {
        let Some(encoder) = self.encoder.as_mut() else {
            self.frame.extend([0x80; FRAME]);
            return;
        };
        let n = encoder.frame_bits();
        let bits: Vec<bool> = if self.b1_frames > 0 {
            self.b1_frames -= 1;
            vec![true; n]
        } else {
            // Ones when nothing is waiting: the line's idle.
            (0..n).map(|_| self.to_send.pop_front().unwrap_or(true)).collect()
        };
        self.frame.extend(encoder.frame(&bits));
        if self.b1_frames == 0 {
            self.connect();
        }
    }

    /// Connected, once both directions are past B1.
    fn connect(&mut self) {
        if self.status == Status::Running
            && !self.in_training
            && self.b1_frames == 0
            && self.decoder.is_some()
            && self.b1_up == 0
            && self.stage == Stage::Data
        {
            self.status = Status::Connected { downstream: self.downstream, upstream: self.upstream };
            self.deadline = None;
        }
    }

    /// The downstream rate's index: the client's `rate_ac` (1 to 13 for
    /// 32000 to 56000), within ours.
    fn down_index(&self, mp: &Mp) -> usize {
        usize::from(mp.answer_to_call.clamp(1, 13) - 1).min(self.settings.top)
    }

    /// The upstream rate: the highest the client's mask allows, up to its
    /// `rate_ca` and ours, that has a framing at the symbol rate ("Phase 4",
    /// "Rates").
    fn up_rate(&self, mp: &Mp) -> Option<u8> {
        let top = mp.call_to_answer.min(self.settings.top_upstream).min(14);
        (1..=top).rev().find(|&n| {
            mp.rates & 0x3fff & (1 << (n - 1)) != 0 && Framing::new(self.settings.band.rate, u32::from(n) * 2400, false, false).is_some()
        })
    }

    /// For the client's tests: a renegotiation this end starts, R2 at the
    /// next frame boundary, as the facts say a server may and this one never
    /// does (decision 13).
    #[cfg(test)]
    pub(crate) fn renegotiate_for_test(&mut self) {
        self.decoder = None;
        self.ours = None;
        self.client_mp = None;
        self.renegotiations += 1;
        self.renegotiate = true;
        self.stage = Stage::RenegotiationS;
    }

    fn start_renegotiation(&mut self) {
        self.note("the client's renegotiation: R2".to_owned());
        self.in_training = true;
        self.encoder = None;
        self.trn2b = 0;
        self.ours = None;
        self.training.renegotiate();
        self.status = Status::Running;
        self.deadline = Some((self.now + (RENEGOTIATION * FS) as u64, "the client's renegotiation did not finish"));
    }

    fn heard(&mut self, heard: Heard) {
        match heard {
            Heard::Reversal { at } if self.stage == Stage::AwaitS => {
                self.rx.train(Reference::PpThenTrn, Mode::Call, at);
                self.stage = Stage::Training;
            }
            Heard::Trained { snr_db } if self.stage == Stage::Training => {
                self.note(format!("trained on the client's PP and TRN, {snr_db:.1} dB"));
                self.begin_trn(Size::Four);
                self.stage = Stage::ReadJ;
            }
            Heard::Untrained if self.stage == Stage::Training => {
                self.fail("the client's training sequence did not train this end");
            }
            Heard::Symbol(symbol) => self.symbol(symbol),
            _ => {}
        }
    }

    /// TRN at `size` from here, from a scrambler the descrambler has not
    /// followed.
    fn begin_trn(&mut self, size: Size) {
        self.size = size;
        self.rx.set_size(size);
        self.trn = true;
        self.grace = 24 / size.bits() + 1;
        self.trn_symbols = 0;
        self.bits.clear();
        self.finder = Finder::new();
    }

    /// Bits of a symbol, past TRN: an empty list while TRN lasts.
    fn bits_of(&mut self, point: crate::v34::constellation::Point) -> Vec<bool> {
        if self.trn {
            let before = self.reader.clone();
            let bits = self.reader.trn(point, self.size);
            if self.grace > 0 {
                self.grace -= 1;
                return Vec::new();
            }
            self.trn_symbols += 1;
            if bits.iter().all(|b| *b) {
                return Vec::new();
            }
            self.reader = before;
            self.trn = false;
        }
        self.reader.differential(point, self.size)
    }

    fn symbol(&mut self, symbol: receiver::Symbol) {
        match self.stage {
            Stage::ReadJ => {
                for bit in self.bits_of(symbol.decided) {
                    self.bits.push_back(bit);
                    if self.bits.len() > 40 {
                        self.bits.pop_front();
                    }
                    if self.bits.len() == 40 && self.j24() {
                        return;
                    }
                }
            }
            Stage::Phase4 => {
                for bit in self.bits_of(symbol.decided) {
                    match self.finder.feed(bit) {
                        Some(Found::Mp(mp)) => self.heard_mp(mp),
                        Some(Found::E) if self.client_mp.is_some() => {
                            self.heard_e();
                            return;
                        }
                        _ => {}
                    }
                }
            }
            Stage::RenegotiationS => {
                if self.s_watch.feed(symbol.point) == Watched::SBar {
                    // TRN on four points follows S-bar (11.6.1.1/V.34).
                    self.begin_trn(Size::Four);
                    self.stage = Stage::Phase4;
                }
            }
            Stage::Data => {
                if self.s_watch.feed(symbol.point) == Watched::S {
                    self.decoder = None;
                    self.ours = None;
                    self.client_mp = None;
                    self.renegotiations += 1;
                    self.renegotiate = true;
                    self.stage = Stage::RenegotiationS;
                    self.status = Status::Running;
                    return;
                }
                if let Some(decoder) = self.decoder.as_mut() {
                    decoder.feed(symbol.point);
                    for bit in decoder.take_bits() {
                        if self.b1_up > 0 {
                            self.b1_up -= 1;
                            if self.b1_up == 0 {
                                self.connect();
                            }
                        } else {
                            self.received.push(bit);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Looks at the last 40 bits for J24: a J word, an octet, and the same J
    /// word again; or a J word, an octet, and J'. Whether J' was it.
    fn j24(&mut self) -> bool {
        let w: Vec<bool> = self.bits.iter().copied().collect();
        let first: [bool; 16] = w[..16].try_into().expect("16");
        let last: [bool; 16] = w[24..40].try_into().expect("16");
        let is_j = |j: &[bool; 16]| *j == signals::J_FOUR || *j == signals::J_SIXTEEN;
        if !is_j(&first) {
            return false;
        }
        if last == first && self.j.is_none() {
            let octet = (0..8).fold(0u8, |o, i| o | u8::from(w[16 + i]) << i);
            let sixteen = first == signals::J_SIXTEEN;
            let Some(line) = Line::from_octet(octet) else {
                self.fail("the client's J24 reports a pad that is not defined");
                return true;
            };
            self.line = line;
            self.j = Some(first);
            self.note(format!(
                "the client's J24: {} points, octet {octet:02x} (pad {}, robbed {:02x})",
                if sixteen { 16 } else { 4 },
                line.pad,
                line.robbed
            ));
            self.training.heard_j(line.pad, sixteen);
            return false;
        }
        if last == signals::J_PRIME && self.j.is_some() {
            let size = if self.j == Some(signals::J_SIXTEEN) { Size::Sixteen } else { Size::Four };
            self.note("the client's J'".to_owned());
            self.begin_trn(size);
            self.stage = Stage::Phase4;
            return true;
        }
        false
    }

    fn heard_mp(&mut self, mp: Mp) {
        if self.trace && self.client_mp != Some(mp) {
            eprintln!(
                "[k56 {:8.3}] MP: rate_ca {} rate_ac {} mask {:04x} ack {}",
                self.now as f64 / FS, mp.call_to_answer, mp.answer_to_call, mp.rates, mp.acknowledge
            );
        }
        if self.ours.is_some() {
            self.client_mp = Some(mp);
            return;
        }
        // The client clears down when a rate is 0 or the mask is; this end
        // does the same with its ("Phase 4"). Both 0 is V.34's cleardown.
        if mp.call_to_answer == 0 || mp.answer_to_call == 0 || mp.rates & 0x3fff == 0 {
            self.fail("the client's MP allows no rate");
            return;
        }
        let Some(upstream) = self.up_rate(&mp) else {
            self.fail("the client's MP allows no upstream rate at its symbol rate");
            return;
        };
        let index = self.down_index(&mp);
        let ours = Mp {
            call_to_answer: upstream,
            answer_to_call: index as u8 + 1,
            auxiliary: false,
            trellis: Trellis::States16,
            non_linear: false,
            expanded_shaping: false,
            acknowledge: false,
            rates: 0x3fff,
            asymmetric: true,
            precoding: None,
        };
        self.note(format!(
            "the client's MP: up to {} bit/s down and {} up; ours: {} and {}",
            encoder::rate_of(usize::from(mp.answer_to_call.clamp(1, 13) - 1)),
            u32::from(mp.call_to_answer) * 2400,
            encoder::rate_of(index),
            u32::from(upstream) * 2400
        ));
        self.client_mp = Some(mp);
        self.ours = Some(ours);
        self.training.send_mp(ours.to_bits(), ours.acknowledged().to_bits());
    }

    fn heard_e(&mut self) {
        let Some(ours) = self.ours else { return };
        let rate = u32::from(ours.call_to_answer) * 2400;
        let Some(framing) = Framing::new(self.settings.band.rate, rate, false, false) else {
            self.fail("the upstream rate has no framing at its symbol rate");
            return;
        };
        let params = Params { framing, code: TrellisCode::States16, nonlinear: false, precoding: [(0, 0); 3], mode: Mode::Call };
        let decoder = UpstreamDecoder::new(params);
        self.rx.set_bent_grid(decoder.grid_scale(), decoder.extent(), decoder.warp());
        self.b1_up = framing.n;
        self.decoder = Some(decoder);
        self.upstream = rate;
        self.note(format!("the client's E: upstream at {rate} bit/s"));
        self.s_watch = SWatch::default();
        self.stage = Stage::Data;
        self.connect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v34::info::SymbolRate;

    fn settings() -> Settings {
        Settings { band: Band::new(SymbolRate::S3200, false), top: TOP, top_upstream: 13 }
    }

    /// With nothing from the client the training runs to silence 2, waits 3
    /// s for a J24, then goes on to R2 and waits for an MP that does not
    /// come.
    #[test]
    fn with_no_client_the_training_runs_and_then_gives_up() {
        let mut m = Modem::new(settings());
        let mut levels = 0;
        for _ in 0..(20.0 * FS) as usize {
            if m.step(0.0).abs() > 0.0 {
                levels += 1;
            }
            if matches!(m.status(), Status::Failed(_)) {
                break;
            }
        }
        assert_eq!(m.status(), Status::Failed("the client's MP did not come"));
        assert!(levels > 50_000);
    }

    #[test]
    fn the_mp_answer_follows_the_client() {
        let m = Modem::new(settings());
        let client = Mp { call_to_answer: 13, answer_to_call: 7, rates: 0x3fff, asymmetric: true, ..Mp::default() };
        assert_eq!(m.down_index(&client), 6);
        assert_eq!(m.up_rate(&client), Some(13));
        let fewer = Mp { rates: 0x0fff, ..client };
        assert_eq!(m.up_rate(&fewer), Some(12));
    }
}
