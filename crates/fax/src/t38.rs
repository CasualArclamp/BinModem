//! A fax call over T.38: the T.30 procedure with IFP packets in place of
//! the modulations.
//!
//! T.38 is written for a gateway between a telephone line and an IP
//! network. A terminal on the IP network itself is an "Internet-aware fax"
//! device (T.38 3.x and B.2), and it acts as its own gateway. This module
//! is that gateway, but without the modems: [`Call`] gives bits for the
//! control channel and the page, and this turns them into the indicators
//! and data of T.38 clause 7. In the other direction it turns the far end's
//! packets back into the bits that [`Call`] expects from a demodulator.
//!
//! [`Call`] is not changed for this. It runs the same procedure as on a
//! telephone line. Its timers run on the same clock, so [`Terminal::step`]
//! is called once for each sample at the rate that the call was made with.
//! Each step takes bits from the call at the bit rate of what the line
//! carries just now: 300 bit/s for V.21, or the page rate. Thus the packets
//! leave at the speed that a modem would send them, and the far end, which
//! is often a gateway with a real modem, sees data at the rate it expects.
//!
//! The mapping, by Table 5/T.38:
//!
//! - V.21 frames and an ECM partial page are HDLC. The bits from the call
//!   go through an HDLC decoder, and each frame goes as `hdlc-data` and
//!   then `hdlc-fcs-OK`. The end of the burst is `hdlc-sig-end`.
//! - A page without ECM and the training check (TCF, which T.38 8.2's
//!   method 2 sends across) are `t4-non-ecm-data`, and the last packet of
//!   the burst is `t4-non-ecm-sig-end`.
//! - Before each burst goes a T30_INDICATOR: `v21-preamble`, or the
//!   training of the page modulation (Table 3/T.38). The calling tone and
//!   the called tone go as `cng` and `ced`.
//!
//! Bit order is T.38 7.1.2: the first bit on the line is the most
//! significant bit of the first octet. An HDLC octet in this workspace has
//! its first bit in the least significant place (`ec::hdlc`), so each octet
//! of a frame is bit-reversed on the way out and on the way in.

pub mod ifp;

use std::collections::VecDeque;

use ec::hdlc::{self, Fcs};

use crate::call::{Call, Line, Phase, Speed};
use crate::t30::Modulation;
pub use ifp::{DataType, Field, FieldType, Ifp, Indicator, Kind, Syntax};

/// The bit rate of V.21 channel 2, which carries the control frames.
const CONTROL_RATE: f64 = 300.0;

/// How much page data, in seconds of the line, goes in one packet without
/// ECM. Twenty milliseconds is the packet time of an ordinary RTP voice
/// stream, and it keeps both the packet rate and the delay small.
const PAGE_PACKET_SECONDS: f64 = 0.02;

/// The longest HDLC frame that can arrive: an ECM frame of 256 octets with
/// its address, control, FCF and frame number (T.4 A.3.6).
const LONGEST_FRAME: usize = 300;

/// What a terminal counts, for a transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub packets_sent: u64,
    pub packets_received: u64,
    pub frames_sent: u64,
    pub frames_received: u64,
    /// Frames that arrived with `hdlc-fcs-BAD`, or with no end.
    pub frames_bad: u64,
    /// Octets of page data without ECM, in both directions.
    pub page_octets_sent: u64,
    pub page_octets_received: u64,
}

/// One end of a fax call over T.38.
#[derive(Debug)]
pub struct Terminal {
    fs: f64,
    /// What the call's line was doing at the last step.
    line: Line,

    // ---- what goes out ----
    /// Bits owed to the line: the bit rate over the sample rate, added at
    /// each step.
    credit: f64,
    /// Whether a burst is open: its indicator has gone and its end has not.
    open: bool,
    /// Whether the call had no bit to give at the last try.
    drained: bool,
    /// Whether the burst going out is HDLC, and what T30_DATA it is.
    framed: bool,
    data_type: DataType,
    /// Cuts the frames out of the call's HDLC bits.
    framer: hdlc::Decoder,
    /// Page bits without ECM, packed most significant first (7.1.2).
    octets: Vec<u8>,
    partial: u8,
    partial_bits: u32,
    /// The octets in one packet of page data at the rate in use.
    chunk: usize,
    /// The speed of the last V.17 long training, as `faxcall` keeps it.
    long_speed: Option<Speed>,
    out: VecDeque<Ifp>,

    // ---- what comes in ----
    /// The octets of the HDLC frame that is arriving.
    frame: Vec<u8>,
    control_carrier: bool,
    fast_carrier: bool,
    /// Whether the far end has sent its calling or called tone.
    heard_cng: bool,
    heard_ced: bool,

    counts: Counts,
}

impl Terminal {
    /// A terminal for a call made at `fs` samples a second.
    pub fn new(fs: f64) -> Self {
        Self {
            fs,
            line: Line::Quiet,
            credit: 0.0,
            open: false,
            drained: true,
            framed: true,
            data_type: DataType::V21,
            framer: new_framer(),
            octets: Vec::new(),
            partial: 0,
            partial_bits: 0,
            chunk: 8,
            long_speed: None,
            out: VecDeque::new(),
            frame: Vec::new(),
            control_carrier: false,
            fast_carrier: false,
            heard_cng: false,
            heard_ced: false,
            counts: Counts::default(),
        }
    }

    /// One sample of time: take the call's bits at the line rate, turn them
    /// into packets, and tick the call.
    pub fn step(&mut self, call: &mut Call) {
        let want = call.line();
        if want != self.line {
            self.change(want, call);
        }
        let idle = match want {
            Line::Control => self.pace(call, CONTROL_RATE, Call::next_control_bit),
            Line::Fast(speed) => self.pace(call, f64::from(speed.bits_per_second), Call::next_fast_bit),
            _ => true,
        };
        call.tick(idle);
    }

    /// The packets made since the last time this was asked.
    pub fn take(&mut self) -> Vec<Ifp> {
        self.counts.packets_sent += self.out.len() as u64;
        self.out.drain(..).collect()
    }

    /// Whether the far end has sent `cng`.
    pub fn heard_cng(&self) -> bool {
        self.heard_cng
    }

    /// Whether the far end has sent `ced`.
    pub fn heard_ced(&self) -> bool {
        self.heard_ced
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// A packet from the far end.
    pub fn receive(&mut self, call: &mut Call, packet: &Ifp) {
        self.counts.packets_received += 1;
        match packet.kind {
            Kind::Indicator(indicator) => self.indicator(call, indicator),
            Kind::Data(data) => {
                let control = data == DataType::V21;
                // T.38 7.4: a data packet with no indicator before it is
                // allowed, so data says that the signal is up too.
                self.carrier(call, control, true);
                for field in &packet.fields {
                    self.field(call, control, field);
                }
            }
        }
    }

    fn indicator(&mut self, call: &mut Call, indicator: Indicator) {
        match indicator {
            Indicator::NoSignal => {
                self.frame.clear();
                self.carrier(call, true, false);
                self.carrier(call, false, false);
            }
            Indicator::Cng => self.heard_cng = true,
            Indicator::Ced | Indicator::V8Ansam => self.heard_ced = true,
            Indicator::V21Preamble => {
                self.frame.clear();
                self.carrier(call, true, true);
            }
            Indicator::V27_2400
            | Indicator::V27_4800
            | Indicator::V29_7200
            | Indicator::V29_9600
            | Indicator::V17_7200Short
            | Indicator::V17_7200Long
            | Indicator::V17_9600Short
            | Indicator::V17_9600Long
            | Indicator::V17_12000Short
            | Indicator::V17_12000Long
            | Indicator::V17_14400Short
            | Indicator::V17_14400Long => {
                self.frame.clear();
                // The control channel has stopped when the page carrier
                // starts: one end has one signal at a time.
                self.carrier(call, true, false);
                self.carrier(call, false, true);
            }
            // V.8 and V.34 are not done over T.38 here (version 3 of T.38,
            // clause 10); V.33 is not a modulation this workspace has. T.38
            // 7.2.2: what is not known is ignored.
            _ => {}
        }
    }

    fn field(&mut self, call: &mut Call, control: bool, field: &Field) {
        match field.kind {
            FieldType::HdlcData => {
                self.frame.extend(field.data.iter().map(|o| o.reverse_bits()));
                if self.frame.len() > LONGEST_FRAME {
                    // A frame with no end in sight is not a frame.
                    self.frame.clear();
                    self.counts.frames_bad += 1;
                }
            }
            FieldType::HdlcFcsOk | FieldType::HdlcFcsOkSigEnd => {
                let frame = std::mem::take(&mut self.frame);
                if !frame.is_empty() {
                    self.counts.frames_received += 1;
                    self.deliver_frame(call, control, &frame);
                }
                if field.kind == FieldType::HdlcFcsOkSigEnd {
                    self.carrier(call, control, false);
                }
            }
            FieldType::HdlcFcsBad | FieldType::HdlcFcsBadSigEnd => {
                // A frame the far gateway could not read is lost, as it is
                // on a telephone line. Under ECM the PPR asks for it again.
                self.frame.clear();
                self.counts.frames_bad += 1;
                if field.kind == FieldType::HdlcFcsBadSigEnd {
                    self.carrier(call, control, false);
                }
            }
            FieldType::HdlcSigEnd => {
                if !self.frame.is_empty() {
                    self.frame.clear();
                    self.counts.frames_bad += 1;
                }
                self.carrier(call, control, false);
            }
            FieldType::T4NonEcmData | FieldType::T4NonEcmSigEnd => {
                if !field.data.is_empty() {
                    self.counts.page_octets_received += field.data.len() as u64;
                    let bits: Vec<bool> = field
                        .data
                        .iter()
                        .flat_map(|o| (0..8).rev().map(move |i| o >> i & 1 == 1))
                        .collect();
                    call.fast_bits(&bits);
                }
                if field.kind == FieldType::T4NonEcmSigEnd {
                    self.carrier(call, false, false);
                }
            }
            // V.8 messages and unknown fields are skipped (T.38 7.4, Note).
            _ => {}
        }
    }

    /// A whole frame from the far end, as the bits a demodulator would give.
    fn deliver_frame(&mut self, call: &mut Call, control: bool, frame: &[u8]) {
        let mut encoder = hdlc::Encoder::new(Fcs::Bits16);
        encoder.frame(frame);
        let bits: Vec<bool> = std::iter::from_fn(|| encoder.next_bit()).collect();
        if control {
            // Only while this end listens, as on a two-wire line: a frame
            // that arrives while this end talks is lost in the collision on
            // a real line, and `faxcall` does not hear it there either.
            if hears_control(self.line) {
                for bit in bits {
                    call.control_bit(bit);
                }
            }
        } else {
            call.fast_bits(&bits);
        }
    }

    fn carrier(&mut self, call: &mut Call, control: bool, up: bool) {
        if control {
            if self.control_carrier != up {
                self.control_carrier = up;
                call.set_control_carrier(up);
            }
        } else if self.fast_carrier != up {
            self.fast_carrier = up;
            call.set_fast_carrier(up);
        }
    }

    // ---- what goes out ----------------------------------------------

    /// The call's line has changed.
    fn change(&mut self, want: Line, call: &Call) {
        // A burst that the call left before its end went out: end it now,
        // so the far end does not wait for the rest of it.
        if self.open {
            self.close();
        }
        self.credit = 0.0;
        self.drained = false;
        match want {
            Line::CallingTone => self.out.push_back(Ifp::indicator(Indicator::Cng)),
            Line::CalledTone => self.out.push_back(Ifp::indicator(Indicator::Ced)),
            Line::Control => {
                self.framed = true;
                self.data_type = DataType::V21;
            }
            Line::Fast(speed) => {
                self.framed = call.fast_is_framed();
                self.data_type = data_type(speed);
                self.chunk = ((f64::from(speed.bits_per_second) * PAGE_PACKET_SECONDS / 8.0) as usize).max(8);
            }
            _ => {}
        }
        self.line = want;
    }

    /// Take bits from the call at `rate` bit/s. True when the call has
    /// nothing more to give: the burst is over, and the call may go on.
    fn pace(&mut self, call: &mut Call, rate: f64, next: fn(&mut Call) -> Option<bool>) -> bool {
        self.credit += rate / self.fs;
        while self.credit >= 1.0 {
            self.credit -= 1.0;
            match next(call) {
                Some(bit) => {
                    if !self.open {
                        self.open(call);
                    }
                    self.drained = false;
                    if self.bit(bit) && self.line == Line::Control {
                        // The final frame of a V.21 burst (T.30 5.3.6.1, the
                        // final bit of the control field) has gone, and only
                        // the closing flags are left. Flags carry nothing
                        // over T.38, and the far end acts on the frame the
                        // moment it arrives: after a DCN it hangs up. So the
                        // rest of the burst is taken now, and the call goes
                        // on at once rather than one flag time later.
                        while next(call).is_some() {}
                        self.close();
                        self.drained = true;
                        self.credit = 0.0;
                    }
                }
                None => {
                    if self.open {
                        self.close();
                    }
                    self.drained = true;
                    self.credit = 0.0;
                }
            }
        }
        self.drained
    }

    /// The first bit of a burst: its indicator.
    fn open(&mut self, call: &Call) {
        self.open = true;
        self.framer = new_framer();
        self.octets.clear();
        self.partial = 0;
        self.partial_bits = 0;
        let indicator = match self.line {
            Line::Fast(speed) => {
                // T.30 5.1 Note 5, as `faxcall` reads it: the long training
                // for a training check and for a new speed, the short one
                // otherwise. Only V.17 has two.
                let long = call.phase() == Phase::Training || self.long_speed != Some(speed);
                if long && speed.modulation == Modulation::V17 {
                    self.long_speed = Some(speed);
                }
                training(speed, long)
            }
            _ => Indicator::V21Preamble,
        };
        self.out.push_back(Ifp::indicator(indicator));
    }

    /// One bit of a burst. True when it ended a frame with the final bit set.
    fn bit(&mut self, bit: bool) -> bool {
        if self.framed {
            if let Some(Ok(frame)) = self.framer.feed(bit) {
                let data: Vec<u8> = frame.iter().map(|o| o.reverse_bits()).collect();
                self.counts.frames_sent += 1;
                self.out.push_back(Ifp::data(
                    self.data_type,
                    vec![Field::new(FieldType::HdlcData, &data), Field::bare(FieldType::HdlcFcsOk)],
                ));
                return frame.get(1) == Some(&crate::t30::CONTROL_FINAL);
            }
            return false;
        }
        self.partial = self.partial << 1 | u8::from(bit);
        self.partial_bits += 1;
        if self.partial_bits == 8 {
            self.octets.push(self.partial);
            self.partial = 0;
            self.partial_bits = 0;
            if self.octets.len() >= self.chunk {
                let data = std::mem::take(&mut self.octets);
                self.counts.page_octets_sent += data.len() as u64;
                self.out.push_back(Ifp::data(self.data_type, vec![Field::new(FieldType::T4NonEcmData, &data)]));
            }
        }
        false
    }

    /// The end of a burst.
    fn close(&mut self) {
        self.open = false;
        if self.framed {
            self.out.push_back(Ifp::data(self.data_type, vec![Field::bare(FieldType::HdlcSigEnd)]));
            return;
        }
        if self.partial_bits > 0 {
            // The last bits, with zeros after them to fill the octet. Zeros
            // after the end of a page are fill (T.4 4.1.3), and after a
            // training check they are more of it.
            self.octets.push(self.partial << (8 - self.partial_bits));
            self.partial = 0;
            self.partial_bits = 0;
        }
        let data = std::mem::take(&mut self.octets);
        self.counts.page_octets_sent += data.len() as u64;
        self.out.push_back(Ifp::data(self.data_type, vec![Field::new(FieldType::T4NonEcmSigEnd, &data)]));
    }
}

fn new_framer() -> hdlc::Decoder {
    hdlc::Decoder::new(Fcs::Bits16).with_max_octets(LONGEST_FRAME)
}

/// Whether a line state is one in which `faxcall` feeds the V.21 receiver.
fn hears_control(line: Line) -> bool {
    matches!(line, Line::Quiet | Line::Listen | Line::CallingTone | Line::FastListen(_))
}

/// The T30_DATA value of a page speed (Table 4/T.38).
pub fn data_type(speed: Speed) -> DataType {
    match (speed.modulation, speed.bits_per_second) {
        (Modulation::V27ter, 2400) => DataType::V27_2400,
        (Modulation::V27ter, _) => DataType::V27_4800,
        (Modulation::V29, 7200) => DataType::V29_7200,
        (Modulation::V29, _) => DataType::V29_9600,
        (Modulation::V17, 7200) => DataType::V17_7200,
        (Modulation::V17, 9600) => DataType::V17_9600,
        (Modulation::V17, 12_000) => DataType::V17_12000,
        (Modulation::V17, _) => DataType::V17_14400,
    }
}

/// The T30_INDICATOR value of a page speed's training (Table 3/T.38).
pub fn training(speed: Speed, long: bool) -> Indicator {
    match (speed.modulation, speed.bits_per_second, long) {
        (Modulation::V27ter, 2400, _) => Indicator::V27_2400,
        (Modulation::V27ter, _, _) => Indicator::V27_4800,
        (Modulation::V29, 7200, _) => Indicator::V29_7200,
        (Modulation::V29, _, _) => Indicator::V29_9600,
        (Modulation::V17, 7200, false) => Indicator::V17_7200Short,
        (Modulation::V17, 7200, true) => Indicator::V17_7200Long,
        (Modulation::V17, 9600, false) => Indicator::V17_9600Short,
        (Modulation::V17, 9600, true) => Indicator::V17_9600Long,
        (Modulation::V17, 12_000, false) => Indicator::V17_12000Short,
        (Modulation::V17, 12_000, true) => Indicator::V17_12000Long,
        (Modulation::V17, _, false) => Indicator::V17_14400Short,
        (Modulation::V17, _, true) => Indicator::V17_14400Long,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::{Page, Resolution, WIDTH};
    use crate::t30::Modulation;

    const FS: f64 = 8000.0;

    /// A page with a pattern that changes from line to line.
    fn a_page(lines: usize, seed: usize) -> Page {
        Page {
            lines: (0..lines)
                .map(|y| (0..WIDTH).map(|x| (x / 24 + y / 6 + seed).is_multiple_of(3) && x % 24 < 18).collect())
                .collect(),
            resolution: Resolution::Standard,
        }
    }

    /// Two ends, the packets between them through the encoder and decoder,
    /// `delay` samples on the way and `lose` deciding which are lost.
    fn run(
        caller: &mut Call,
        answerer: &mut Call,
        syntax: Syntax,
        delay: usize,
        seconds: f64,
        lose: &mut dyn FnMut(usize) -> bool,
    ) -> (Terminal, Terminal) {
        let mut a = Terminal::new(FS);
        let mut b = Terminal::new(FS);
        let mut to_b: VecDeque<(usize, Vec<u8>)> = VecDeque::new();
        let mut to_a: VecDeque<(usize, Vec<u8>)> = VecDeque::new();
        let mut n = 0usize;
        let trace = std::env::var("FAX_TRACE").is_ok();
        for t in 0..(seconds * FS) as usize {
            a.step(caller);
            b.step(answerer);
            for p in a.take() {
                if trace {
                    eprintln!("{:6.2} a> {p}", t as f64 / FS);
                }
                n += 1;
                if !lose(n) {
                    to_b.push_back((t + delay, p.encode(syntax).unwrap()));
                }
            }
            for p in b.take() {
                if trace {
                    eprintln!("{:6.2} b> {p}", t as f64 / FS);
                }
                n += 1;
                if !lose(n) {
                    to_a.push_back((t + delay, p.encode(syntax).unwrap()));
                }
            }
            while to_b.front().is_some_and(|(at, _)| *at <= t) {
                let (_, octets) = to_b.pop_front().unwrap();
                b.receive(answerer, &Ifp::decode(&octets, syntax).unwrap());
            }
            while to_a.front().is_some_and(|(at, _)| *at <= t) {
                let (_, octets) = to_a.pop_front().unwrap();
                a.receive(caller, &Ifp::decode(&octets, syntax).unwrap());
            }
            if caller.phase().is_over() && answerer.phase().is_over() {
                break;
            }
        }
        (a, b)
    }

    fn pages_arrived(answerer: &mut Call, sent: &[Page]) {
        let mut got = Vec::new();
        while let Some((_, page)) = answerer.take_received() {
            got.push(page);
        }
        assert_eq!(got.len(), sent.len(), "pages received");
        for (n, (got, sent)) in got.iter().zip(sent).enumerate() {
            assert_eq!(got.lines, sent.lines, "page {} differs", n + 1);
        }
    }

    #[test]
    fn two_pages_with_ecm_go_across_at_v17() {
        let pages = vec![a_page(120, 0), a_page(90, 1)];
        let mut caller = Call::originate_pages(FS, "CALLER", pages.clone());
        let mut answerer = Call::answer(FS, "ANSWERER");
        for call in [&mut caller, &mut answerer] {
            call.set_available(&[Modulation::V27ter, Modulation::V29, Modulation::V17]);
            call.set_offer(&[Modulation::V27ter, Modulation::V29, Modulation::V17]);
            call.set_error_correction(true);
        }
        let (a, b) = run(&mut caller, &mut answerer, Syntax::Y2002, 400, 90.0, &mut |_| false);
        assert_eq!(caller.phase(), Phase::Done, "{:?}", caller.trouble);
        assert!(caller.error_correction(), "the call used ECM");
        assert_eq!(caller.rate(), 14_400);
        pages_arrived(&mut answerer, &pages);
        assert!(a.counts().frames_sent > 10);
        assert_eq!(b.counts().frames_bad, 0);
    }

    #[test]
    fn a_page_without_ecm_goes_across_in_the_1998_form() {
        let pages = vec![a_page(100, 2)];
        let mut caller = Call::originate_pages(FS, "CALLER", pages.clone());
        let mut answerer = Call::answer(FS, "ANSWERER");
        caller.set_error_correction(false);
        answerer.set_error_correction(false);
        let (a, _) = run(&mut caller, &mut answerer, Syntax::Y1998, 160, 90.0, &mut |_| false);
        assert_eq!(caller.phase(), Phase::Done, "{:?}", caller.trouble);
        assert!(!caller.error_correction());
        pages_arrived(&mut answerer, &pages);
        assert!(a.counts().page_octets_sent > 1000, "the training check and the page went as T.4 data");
    }

    #[test]
    fn a_lost_ecm_frame_is_asked_for_again() {
        let pages = vec![a_page(200, 3)];
        let mut caller = Call::originate_pages(FS, "CALLER", pages.clone());
        let mut answerer = Call::answer(FS, "ANSWERER");
        // Lose one packet in forty after the call is well under way: some of
        // them are ECM frames, and the PPR brings them back.
        let mut lose = |n: usize| n > 60 && n.is_multiple_of(40);
        run(&mut caller, &mut answerer, Syntax::Y2002, 200, 120.0, &mut lose);
        assert_eq!(caller.phase(), Phase::Done, "{:?}", caller.trouble);
        pages_arrived(&mut answerer, &pages);
    }

    #[test]
    fn the_tones_go_as_indicators() {
        let mut caller = Call::originate(FS, "CALLER", None);
        let mut answerer = Call::answer(FS, "ANSWERER");
        let mut a = Terminal::new(FS);
        let mut b = Terminal::new(FS);
        a.step(&mut caller);
        b.step(&mut answerer);
        assert_eq!(a.take(), [Ifp::indicator(Indicator::Cng)]);
        assert_eq!(b.take(), [Ifp::indicator(Indicator::Ced)]);
        b.receive(&mut answerer, &Ifp::indicator(Indicator::Cng));
        assert!(b.heard_cng());
    }

    #[test]
    fn hdlc_octets_are_bit_reversed_as_clause_7_1_2_has_it() {
        // The answering end's first burst is CSI, DIS: the DIS frame starts
        // 0xFF 0x13 0x80 here (frames.rs), so 0xFF 0xC8 0x01 in T.38.
        let mut answerer = Call::answer(FS, "ANSWERER");
        let mut b = Terminal::new(FS);
        let mut frames = Vec::new();
        for _ in 0..(FS * 8.0) as usize {
            b.step(&mut answerer);
            for p in b.take() {
                if let (Kind::Data(DataType::V21), Some(f)) = (p.kind, p.fields.first())
                    && f.kind == FieldType::HdlcData
                {
                    frames.push(f.data.clone());
                }
            }
        }
        let dis = frames.iter().find(|f| f.get(2) == Some(&0x01)).expect("a DIS went out");
        assert_eq!(&dis[..2], [0xFF, 0xC8]);
    }
}
