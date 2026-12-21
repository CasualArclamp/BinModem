//! The DTE-facing AT command layer (ITU-T V.250).
//!
//! This crate owns command-line assembly, parsing, execution and response
//! formatting. It performs no telephony itself: commands that need the modem to
//! do something emit an [`Action`] for the caller to carry out, which keeps the
//! whole layer testable without audio, a line, or a serial port.

pub mod escape;
pub mod parse;
pub mod registers;
pub mod result;

use parse::{Command, ExtOp, ParseError, parse_body};
use registers::{RegError, Registers};
use result::{Formatter, ResultCode};

/// Something the modem must do that the AT layer cannot do itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `ATD` — dial. The string is verbatim, dial modifiers included.
    Dial(String),
    /// `ATA` — answer an incoming call.
    Answer,
    /// `ATH0` — go on hook.
    HangUp,
    /// `ATH1` — go off hook without dialling.
    OffHook,
    /// `ATO` — return from online command state to online data state.
    ReturnOnline,
    /// `ATZ<n>` — reset to stored profile `n`.
    ResetProfile(u8),
    /// `AT&F<n>` — restore factory configuration `n`.
    FactoryDefaults(u8),
    /// `AT+MS=` — which modulation to use on the next call (V.250 6.4.1).
    SelectModulation(Modulation),
    /// `AT+ES=` — how error control should be attempted (V.250 6.5.1).
    SelectErrorControl(ErrorControl),
    /// `AT+DS=` — whether to negotiate V.42bis (V.250 6.6.1).
    SelectCompression(Compression),
    /// `AT+DS44=` — whether to negotiate V.44, and within what (V.250 6.6.2).
    SelectV44(V44),
    /// `AT+FCLASS=` — data or facsimile (V.250 6.1.10).
    SelectServiceClass(ServiceClass),
    /// `AT+PMHR` — ask the far end to hold the call (V.250 6.8.4, V.92
    /// 9.10.2.1). The result comes later: `+PMHR: <n>` and OK, or ERROR.
    RequestHold,
    /// `AT+PMHF` — a hook flash while on hold (V.250 6.8.6). OK on hold,
    /// ERROR otherwise, which only the modem knows.
    HookFlash,
}

/// What the DCE is being asked to be.
///
/// V.250 6.1.10 gives `+FCLASS` the job of switching a modem between being a
/// modem and being a fax, and every fax program on earth begins by asking
/// for one. It is a mode and not a setting: nothing about a data call
/// survives the change, and nothing about a fax call is expressible in `+MS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServiceClass {
    /// Zero: an ordinary modem, and everything else in this interface.
    #[default]
    Data,
    /// One: facsimile, with the host running T.30 over the primitives of
    /// T.31. The modem sends and receives frames and data on command and
    /// keeps no state of its own about the procedure.
    Fax,
}

impl ServiceClass {
    pub fn number(self) -> u8 {
        match self {
            Self::Data => 0,
            Self::Fax => 1,
        }
    }
}

/// What `+MS` asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Modulation {
    /// One of the names in V.250 Table 13, or a manufacturer's own.
    pub carrier: String,
    /// Whether the DCE may fall back to another modulation on its own.
    pub automode: bool,
    /// The lowest and highest line rates the connection may use.
    ///
    /// Zero in either is not a rate. 6.4.1: "if unspecified (set to 0), they
    /// are determined by the modulation means selected in the `<carrier>` and
    /// `<automode>` settings" -- so zero is the absence of a limit, and
    /// anything comparing against these has to know that. An earlier default
    /// of 4800 here was a number nobody had asked for, and it quietly held
    /// V.32 to its slower rate for every terminal that had not said otherwise.
    pub min_rate: u32,
    pub max_rate: u32,
    /// The same for the receive direction alone, where it differs: 6.4.1,
    /// "these can be used to select either direction for asymmetric
    /// modulations like ITU-T Rec. V.23 with constant carrier". Zero is no
    /// limit, and the two above then apply both ways.
    pub min_rx_rate: u32,
    pub max_rx_rate: u32,
}

/// What `+ES` asked for, in the terms of V.250 Table 20.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorControl {
    /// `<orig_rqst>`: 0 direct, 1 buffered only, 2 V.42 without the detection
    /// phase, 3 V.42 with it, 4 the alternative protocol (MNP).
    pub request: u8,
    /// `<orig_fbk>`: 0 and 1 make error control optional, 2 and above require
    /// it and hang up if it cannot be established; 3 accepts only LAPM and 4
    /// only the alternative protocol.
    pub fallback: u8,
    /// `<ans_fbk>`: 0 direct, 1 buffered, 2 and 3 error control optional, 4
    /// required, 5 only LAPM, 6 only the alternative protocol.
    pub answer: u8,
    /// Whether MNP may follow when V.42 finds no LAPM at the far end.
    ///
    /// Not a V.250 value. Table 20's "either LAPM or Alternative acceptable"
    /// is the recommended default, and taken at its word it would put a link
    /// request on the line of every call to a far end without error control,
    /// and delay its CONNECT by seconds. So this DCE does that only when the
    /// terminal asks: `\N3` or `&Q5`, or a `+ES` value that names the
    /// alternative protocol.
    pub alternative: bool,
}

/// When MNP runs, for one end of a call (V.250 Table 20).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alternative {
    /// LAPM or nothing.
    Never,
    /// LAPM first, then MNP.
    Fallback,
    /// MNP only.
    Only,
}

impl Default for Modulation {
    fn default() -> Self {
        // V.250 6.4.1: automode on, and both rates unspecified. "If
        // unspecified (set to 0), they are determined by the modulation means
        // selected", so zero is the absence of a limit rather than a slow one.
        Self { carrier: "V22B".into(), automode: true, min_rate: 0, max_rate: 0, min_rx_rate: 0, max_rx_rate: 0 }
    }
}

impl ErrorControl {
    /// `\N<n>`, the error control modes of modems before V.250, as their
    /// `+ES` values: 0 buffered without error control, 1 direct, 2 MNP and
    /// nothing else, 3 V.42 then MNP then none, 4 LAPM and nothing else.
    pub fn from_n(n: u32) -> Option<Self> {
        let (request, fallback, answer, alternative) = match n {
            0 => (1, 0, 1, false),
            1 => (0, 1, 0, false),
            2 => (4, 4, 6, true),
            3 => (3, 0, 2, true),
            4 => (3, 3, 5, false),
            _ => return None,
        };
        Some(Self { request, fallback, answer, alternative })
    }

    /// When MNP runs on a call this end places or answers.
    pub fn alternative(self, answering: bool) -> Alternative {
        if answering {
            match self.answer {
                6 => Alternative::Only,
                2..=4 if self.alternative => Alternative::Fallback,
                _ => Alternative::Never,
            }
        } else {
            match (self.request, self.fallback) {
                (4, _) | (_, 4) => Alternative::Only,
                (2 | 3, 0..=2) if self.alternative => Alternative::Fallback,
                _ => Alternative::Never,
            }
        }
    }

    /// Whether V.42 should be attempted at all.
    pub fn wanted(self) -> bool {
        self.request >= 2
    }

    /// Whether the detection phase of V.42 7.2.1 should be run.
    ///
    /// Skipping it is what `<orig_rqst>` of 2 means: a DTE that already knows
    /// the far end does V.42 can save the three quarters of a second the
    /// detection phase costs.
    pub fn detect(self) -> bool {
        self.request >= 3
    }

    /// Whether to hang up if error control cannot be established.
    pub fn required(self) -> bool {
        self.fallback >= 2
    }
}

/// What `+DS` asked for, in the terms of V.250 Table 27.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compression {
    /// `<direction>`: 0 none, 1 transmit only, 2 receive only, 3 both.
    ///
    /// V.42bis P0. Only 0 and 3 are offered: it is negotiated as a pair, and
    /// offering half of it is a promise this DCE cannot keep.
    pub direction: u8,
    /// `<compression_negotiation>`: 1 disconnects if the far end will not.
    pub required: bool,
    /// `<max_dict>`: V.42bis P1, the number of codewords, 512 to 65535.
    pub max_dict: u16,
    /// `<max_string>`: V.42bis P2, the longest string, 6 to 250.
    pub max_string: u8,
}

impl Compression {
    /// Whether compression should be asked for at all.
    pub fn wanted(self) -> bool {
        self.direction != 0
    }
}

impl Default for Compression {
    fn default() -> Self {
        // V.250 6.6.1 leaves the default `<max_dict>` to the manufacturer and
        // points at Appendix II/V.42 bis, which says 2048 outright: "a value
        // for N2 of 2048 provides good compression performance across a wide
        // range of data types".
        //
        // `<max_string>` is a departure. V.250 recommends 6, which is also
        // V.42bis's minimum, and V.42bis 6.4 settles the parameter by taking
        // the lower of the two proposals -- so proposing the floor does not
        // protect anything, it decides the matter for both ends and decides it
        // badly. 250 is the top of the permitted range and a far end that can
        // only manage 6 still gets 6.
        Self { direction: 3, required: false, max_dict: 2048, max_string: 250 }
    }
}

/// What `+DS44` asked for, in the terms of V.250 Table 28.
///
/// Each parameter comes as a transmit and a receive value, and they are kept
/// that way: V.44 negotiates its two directions separately (7.4), so a
/// terminal can ask for a large dictionary one way and a small one the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V44 {
    /// `<direction>`: 0 none, 3 both. As with `+DS`, only the pair: one
    /// direction alone is a promise this DCE cannot keep.
    pub direction: u8,
    /// `<compression_negotiation>`: 1 disconnects if the far end will not.
    pub required: bool,
    /// `<capability>`: 0, the stream method. V.44 7.3 has the packet methods'
    /// bits "ignored for modem connections", so they are refused here rather
    /// than accepted and quietly not done.
    pub capability: u8,
    /// `<max_codewords_tx>`, `<max_codewords_rx>`: N2, 256 to 65535.
    pub max_codewords: (u16, u16),
    /// `<max_string_tx>`, `<max_string_rx>`: N7, 32 to 255.
    pub max_string: (u8, u8),
    /// `<max_history_tx>`, `<max_history_rx>`: N8, 512 and up.
    pub max_history: (u16, u16),
}

impl V44 {
    /// Whether V.44 should be asked for at all.
    pub fn wanted(self) -> bool {
        self.direction != 0
    }
}

impl Default for V44 {
    fn default() -> Self {
        // Table 28 recommends both directions, carrying on without it, and the
        // stream method, and leaves the sizes to the manufacturer (Appendix
        // I/V.44). These are the V.44 coder's own proposal: 2048 codewords,
        // the longest string there is, and a history three times the
        // dictionary, as Table 10 pairs them.
        Self {
            direction: 3,
            required: false,
            capability: 0,
            max_codewords: (2048, 2048),
            max_string: (255, 255),
            max_history: (6144, 6144),
        }
    }
}

impl Default for ErrorControl {
    fn default() -> Self {
        // V.42 with the detection phase, and a connection without it is still
        // acceptable, which is what almost every modem shipped configured for.
        // V.250's recommended 3,0,2.
        Self { request: 3, fallback: 0, answer: 2, alternative: false }
    }
}

impl Action {
    /// True when the result code arrives later rather than immediately.
    ///
    /// Dialling, answering and returning online all move the DCE out of command
    /// state, so their outcome is reported as CONNECT or NO CARRIER once the
    /// call resolves (V.250 5.7.1). Everything else completes at once: V.250
    /// 6.1.1 is explicit that Z finishes all its work before issuing OK.
    pub fn defers_result(&self) -> bool {
        matches!(self, Self::Dial(_) | Self::Answer | Self::ReturnOnline | Self::RequestHold | Self::HookFlash)
    }

    /// True when the remainder of the command line must not be executed.
    ///
    /// V.250 5.3.1 for A, 6.3.1 for D (the dial string consumes the line), and
    /// 6.1.1 for Z ("commands ... after the Z command ... may be ignored").
    /// `&F` is deliberately absent: `AT&F&C1&D2` is a common initialisation
    /// string and the settings after `&F` must take effect.
    pub fn terminates_line(&self) -> bool {
        matches!(
            self,
            Self::Dial(_) | Self::Answer | Self::ReturnOnline | Self::ResetProfile(_)
        )
    }
}

/// Identification strings reported by `ATI` and the `+G` commands.
#[derive(Debug, Clone)]
pub struct Identity {
    pub manufacturer: String,
    pub model: String,
    pub revision: String,
    pub serial: String,
}

impl Default for Identity {
    fn default() -> Self {
        Self {
            manufacturer: "BinModem".into(),
            model: "SOFTMODEM".into(),
            revision: env!("CARGO_PKG_VERSION").into(),
            serial: "0".into(),
        }
    }
}

/// Settings that survive within a session but are not S-parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// E — echo command characters back to the DTE (V.250 6.2.4).
    pub echo: bool,
    /// X — result code selection and call progress monitoring (V.250 6.2.7).
    pub x: u8,
    /// &C — circuit 109 (DCD) behaviour (V.250 6.2.8).
    pub dcd: u8,
    /// &D — circuit 108 (DTR) behaviour (V.250 6.2.9).
    pub dtr: u8,
    /// Speaker loudness, L (V.250 6.3.13). Stored; this DCE has no speaker.
    pub speaker_volume: u8,
    /// Speaker mode, M (V.250 6.3.14).
    pub speaker_mode: u8,
    /// Whether P or T last selected the default dialling method.
    pub pulse_dialling: bool,
    /// +ER — report the error control that was negotiated (V.250 6.5.5).
    pub report_error_control: bool,
    /// +DR — report the compression that was negotiated (V.250 6.6.3).
    pub report_compression: bool,
    /// +VARC — what a single-carrier V.ARC call is to be asked for by hand:
    /// the baud, the code as a percentage of each word that is data, and
    /// the bits a symbol. Nought leaves each to the modem. Not V.250's.
    pub varc: (u32, u8, u8),
    /// +VARCBIS — whether a V.8 bis transaction says this modem has V.ARC,
    /// and which: nought not at all, one the multicarrier mode, two QAM,
    /// three PCM; and whether on one pair of wires. Not V.250's.
    pub varc_bis: (u8, bool),
    /// +VARCZ — what a V.ARC call may compress its stream with: 0 nothing,
    /// 1 V.42bis and V.44 as `+DS` and `+DS44` allow them, 2 those and the
    /// long-history compressor of its own as well.
    pub varc_z: u8,
    /// +ECAN — when the echo canceller works, and its floor in decibels.
    /// 0 is never, 1 is while the echo is less than the floor below the far
    /// end's signal, 2 is always. Not V.250's.
    pub echo_canceller: (u8, u8),
    /// +PMH — V.92 modem-on-hold (V.250 6.8.2): note the sense, 0 enables
    /// and 1 disables. Held here as whether it is disabled.
    pub moh_disabled: bool,
    /// +PMHT — what an incoming hold request gets (V.250 6.8.3): 0 a
    /// refusal, 1 to 13 a grant with the timeout of V.92 Table 33 code `n`
    /// (10 s to 16 min, 13 no limit).
    pub moh_timeout: u8,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            echo: true,
            x: 4,
            dcd: 1,
            dtr: 2,
            speaker_volume: 2,
            speaker_mode: 1,
            pulse_dialling: false,
            // V.250 6.5.5 and 6.6.3 both recommend a default of 0. A terminal
            // that wants to be told asks to be told.
            report_error_control: false,
            report_compression: false,
            varc: (0, 0, 0),
            varc_bis: (0, false),
            varc_z: 2,
            echo_canceller: (1, 45),
            // V.250 6.8.2 gives 0, enabled, as the default.
            moh_disabled: false,
            // 6.8.3 gives none. A refusal is the answer that changes nothing
            // the terminal did not ask for: the far end gets MHnack and the
            // call comes back by fast reconnect.
            moh_timeout: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineState {
    /// Waiting for the `A` of a command line prefix.
    Idle,
    /// Seen `A`; expecting `T` or `/`.
    GotA,
    /// Inside the command line body.
    Body,
}

/// V.250 5.2.1 requires at least 40 body characters; we accept far more, and
/// report ERROR once the line is terminated if this is exceeded (V.250 5.5).
const MAX_BODY: usize = 256;

/// The AT command interpreter.
#[derive(Debug)]
pub struct Interpreter {
    pub regs: Registers,
    pub fmt: Formatter,
    pub config: Config,
    pub identity: Identity,
    /// Modulations this DCE can actually use, most capable first.
    ///
    /// Held rather than hard-coded because what a DCE can do is a property of
    /// the thing underneath it, and a command interpreter that guessed would
    /// be advertising capabilities the modem does not have. Which is precisely
    /// what `+GCAP` was doing until these commands existed.
    pub modulations: Vec<String>,
    /// What `+MS` last selected.
    pub modulation: Modulation,
    /// What `+ES` last selected.
    pub error_control: ErrorControl,
    /// What `+DS` last selected: whether V.42bis may be negotiated.
    pub compression: Compression,
    /// What `+DS44` last selected: whether V.44 may be negotiated.
    pub v44: V44,
    /// What `+FCLASS` last selected: a modem or a fax.
    pub service_class: ServiceClass,
    /// `+A8E`'s `<v8b>`: whether V.8 bis runs in front of V.8.
    pub v8bis: bool,
    /// `%C`'s MNP class 5: offered whenever MNP runs, unless `%C0` or `%C2`
    /// turned it off.
    pub mnp5: bool,
    /// `+MNP`'s highest MNP class, 2 to 4.
    pub mnp_class: u8,
    state: LineState,
    body: Vec<u8>,
    last_body: Vec<u8>,
    overflowed: bool,
    out: Vec<u8>,
    actions: Vec<Action>,
}

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

impl Interpreter {
    pub fn new() -> Self {
        Self {
            regs: Registers::default(),
            fmt: Formatter::default(),
            config: Config::default(),
            identity: Identity::default(),
            // What this DCE can originate. Plain V.22 is absent because
            // V.22bis at 1200 bit/s *is* V.22, and answering to both names
            // would be two entries for one thing. V.21 and Bell 103 are one
            // modem on two sets of tones, and both sets are there.
            // B212 is Bell 212A, with a Bell 103 inside it; B202 is Bell 202,
            // which V.250 has no name for and which takes the one others use.
            // V.32 and V.32bis are separate names because V.250 makes them
            // separate carriers, and the difference is real: V32 tops out at
            // 9600 and V32B at 14 400. A far end that will not hold the faster
            // rates is asked for the slower carrier and gets exactly it. V32T
            // is V.32terbo: V.32bis with 16 800 and 19 200 added. It is no
            // Recommendation, and V.8 has no code for it. V90 is
            // the analogue half of V.90 only: this modem dials a server, and
            // is not one. V91 is V.91, a digital modem at both ends of a
            // digital path, which over a sound card is a G.711 SIP call. V92
            // is V.90 with V.92's phase 2 in it, and with PCM
            // upstream when the far end offers it (V.92 9.3).
            //
            // V23C and V23S are V.23 with constant and with switched carrier,
            // and V26B is V.26 bis, by those names in V.250 Table 13. The
            // table has none for V.26 or V.26 ter, and the note under it
            // keeps names that begin with V for the Recommendations, so
            // V26, V26ALTB and V26T are this modem's own, after the pattern
            // the table sets: V.26 alternative A, V.26 alternative B, and
            // V.26 ter.
            //
            // HST is USRobotics' own: the Courier's asymmetric 14 400/450
            // modulation with MNP over it, and nobody's Recommendation.
            // HST96 is the first of them, the 1986 Courier HST: 9600 one
            // way and 300 back, and nothing else.
            //
            // V33 is V.33, 14 400 and 12 000 on a four-wire leased circuit:
            // no answer tone, no V.8 and no echo canceller, so it is for a
            // line whose two directions are two pairs.
            //
            // X2 is U.S. Robotics x2 and nothing else: a calling end dials
            // as an x2 client, and an answering end serves x2, whatever S70
            // says. A far end without x2 gets V.34. K56 is the same for
            // K56flex, whatever S71 says.
            //
            // The six before it are no Recommendation's either: V.ARC, this modem's
            // own mode for a sound card wired to another one, as its
            // multicarrier, QAM and baseband modulations. The three that
            // end in 2W said the line was one pair of wires. Every V.ARC
            // call finds that out for itself now, and they are the first
            // three under names that old settings still use.
            modulations: [
                "V92", "V91", "V90", "V34", "V32T", "V32B", "V32", "V22B", "V21", "B103", "B212", "B202", "V23C", "V23S", "V26",
                "V26ALTB", "V26B", "V26T", "HST", "HST96", "V33", "VARC", "VARCQ", "VARCP", "VARC2W", "VARCQ2W", "VARCP2W",
                "X2", "K56",
            ]
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            modulation: Modulation::default(),
            error_control: ErrorControl::default(),
            compression: Compression::default(),
            v44: V44::default(),
            service_class: ServiceClass::default(),
            v8bis: false,
            mnp5: true,
            mnp_class: 4,
            state: LineState::Idle,
            body: Vec::new(),
            last_body: Vec::new(),
            overflowed: false,
            out: Vec::new(),
            actions: Vec::new(),
        }
    }

    /// Bytes queued for the DTE. Draining leaves the queue empty.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// Actions the completed command line asked for, in the order written.
    ///
    /// Usually empty or a single entry, but a line such as `AT&FH0` legitimately
    /// produces two, so this is a queue rather than a single value.
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// Restore the factory configuration (V.250 6.1.1, 6.1.2).
    /// `AT&F`: everything V.250 Table 4 marks as restored by it.
    ///
    /// Which is more than the S-parameters and the format. The table's
    /// "factory-defined configuration" column covers +MS, +ES, +DS, +ER and
    /// +DR as well, and leaving those alone made `&F` a reset that reset some
    /// of the modem -- so a session picked up settings from the one before it
    /// and there was no way to get back to a known state short of restarting
    /// the program.
    fn restore_defaults(&mut self) {
        self.regs = Registers::default();
        self.fmt = Formatter::default();
        self.config = Config::default();
        self.modulation = Modulation::default();
        self.error_control = ErrorControl::default();
        self.compression = Compression::default();
        self.v44 = V44::default();
        self.mnp5 = true;
        self.mnp_class = 4;
    }

    /// Queue an unsolicited or deferred result code, such as `RING` or the
    /// `CONNECT` that follows a successful dial.
    pub fn emit(&mut self, code: ResultCode) {
        self.fmt.result(&code, &self.regs, &mut self.out);
    }

    /// Feed one byte received from the DTE in command state.
    ///
    /// Responses are queued for [`take_output`](Self::take_output) and any
    /// requested actions for [`take_actions`](Self::take_actions).
    pub fn feed(&mut self, byte: u8) {
        // V.250 5.1: only the low seven bits are significant.
        let c = byte & 0x7f;

        match self.state {
            LineState::Idle => {
                if c.eq_ignore_ascii_case(&b'A') {
                    self.state = LineState::GotA;
                    self.echo(c);
                }
                // V.250 5.5: characters that are not part of a properly
                // formatted command line are ignored.
            }
            LineState::GotA => {
                if c.eq_ignore_ascii_case(&b'T') {
                    self.state = LineState::Body;
                    self.body.clear();
                    self.overflowed = false;
                    self.echo(c);
                } else if c == b'/' {
                    // V.250 5.2.4: "A/" immediately repeats the previous line.
                    // No termination character is needed.
                    self.echo(c);
                    self.state = LineState::Idle;
                    let body = self.last_body.clone();
                    self.execute_line(&body);
                } else if c.eq_ignore_ascii_case(&b'A') {
                    self.echo(c);
                } else {
                    self.state = LineState::Idle;
                }
            }
            LineState::Body => self.feed_body(c),
        }
    }

    fn feed_body(&mut self, c: u8) {
        // V.250 5.2.2: S3 is checked before S5, so if they are set to the same
        // value the character terminates the line rather than editing it.
        if c == self.regs.terminator() {
            self.echo(c);
            self.state = LineState::Idle;
            let body = std::mem::take(&mut self.body);
            self.last_body = body.clone();
            if self.overflowed {
                // V.250 5.5: exceeding the maximum body length is reported once
                // the line has been terminated.
                self.emit(ResultCode::Error);
                return;
            }
            self.execute_line(&body);
            return;
        }
        if c == self.regs.editor() {
            self.echo(c);
            self.body.pop();
            return;
        }
        self.echo(c);
        if self.body.len() < MAX_BODY {
            self.body.push(c);
        } else {
            self.overflowed = true;
        }
    }

    fn echo(&mut self, c: u8) {
        // V.250 5.2.3: echo during command state is controlled by E.
        if self.config.echo {
            self.out.push(c);
        }
    }

    fn execute_line(&mut self, body: &[u8]) {
        // V.250 5.2.2: control characters remaining in the line are ignored.
        let text: String = body
            .iter()
            .copied()
            .filter(|b| !(*b < 0x20 || *b == 0x7f))
            .map(char::from)
            .collect();

        // An empty body is legal and simply acknowledges (V.250 5.2.4).
        if text.trim().is_empty() {
            self.emit(ResultCode::Ok);
            return;
        }

        let commands = match parse_body(&text) {
            Ok(c) => c,
            Err(_e) => {
                self.emit(ResultCode::Error);
                return;
            }
        };

        let mut deferred = false;
        for cmd in &commands {
            match self.execute(cmd) {
                Ok(None) => {}
                Ok(Some(action)) => {
                    let stop = action.terminates_line();
                    deferred |= action.defers_result();
                    self.actions.push(action);
                    if stop {
                        break;
                    }
                }
                Err(code) => {
                    // A failed command abandons the rest of the line, and any
                    // actions already queued are discarded with it.
                    self.actions.clear();
                    self.emit(code);
                    return;
                }
            }
        }

        // Commands that leave command state report CONNECT or NO CARRIER when
        // the call resolves; everything else acknowledges now.
        if !deferred {
            self.emit(ResultCode::Ok);
        }
    }

    /// Execute one command. `Err` carries the result code to report.
    fn execute(&mut self, cmd: &Command) -> Result<Option<Action>, ResultCode> {
        match cmd {
            Command::Dial(s) => Ok(Some(Action::Dial(s.clone()))),
            Command::ReadS(n) => {
                let v = self.regs.get(*n).map_err(reg_error)?;
                // V.250 5.3.2: the text is exactly three characters, in decimal
                // with leading zeroes included.
                let text = format!("{v:03}");
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            Command::SetS(n, value) => {
                // V.250 5.3.2 permits treating a missing value as 0 or as an
                // error. Taking it as 0 and letting the range check decide gives
                // both: S0= is accepted, S7= is rejected because 0 is below S7's
                // minimum of 1.
                self.regs.set(*n, value.unwrap_or(0)).map_err(reg_error)?;
                Ok(None)
            }
            Command::Basic { amp, letter, number } => self.basic(*amp, *letter, *number),
            Command::Prefixed { prefix, letter, number } => self.prefixed(*prefix, *letter, *number),
            Command::Extended { name, op } => self.extended(name, op),
        }
    }

    fn basic(&mut self, amp: bool, letter: char, number: Option<u32>) -> Result<Option<Action>, ResultCode> {
        // V.250 5.3.1: a missing <number> means zero.
        let n = number.unwrap_or(0);
        let small = u8::try_from(n).map_err(|_| ResultCode::Error)?;

        if amp {
            return match letter {
                // V.250 6.2.8 / 6.2.9.
                'C' if n <= 1 => { self.config.dcd = small; Ok(None) }
                'D' if n <= 2 => { self.config.dtr = small; Ok(None) }
                // V.250 6.1.2. The reset applies here so that later commands
                // on the same line, as in "AT&F&C1&D2", act on the fresh state.
                'F' if n == 0 => {
                    self.restore_defaults();
                    Ok(Some(Action::FactoryDefaults(0)))
                }
                // Hayes' `&Q`: 0 direct, 5 error control (V.42, then MNP,
                // then none), 6 buffered without it. 1 to 4 are synchronous
                // modes this DCE does not have.
                'Q' => {
                    let e = match n {
                        0 => 1,
                        5 => 3,
                        6 => 0,
                        _ => return Err(ResultCode::Error),
                    };
                    self.select_error_control(ErrorControl::from_n(e).ok_or(ResultCode::Error)?)
                }
                _ => Err(ResultCode::Error),
            };
        }

        match letter {
            // V.250 6.3.5: answer. The rest of the line is ignored.
            'A' => Ok(Some(Action::Answer)),
            // V.250 6.2.4.
            'E' if n <= 1 => { self.config.echo = n == 1; Ok(None) }
            // V.250 6.3.6.
            'H' if n == 0 => Ok(Some(Action::HangUp)),
            'H' if n == 1 => Ok(Some(Action::OffHook)),
            // V.250 6.1.3.
            'I' => { let t = self.identify(small); self.fmt.info(&t, &self.regs, &mut self.out); Ok(None) }
            // V.250 6.3.13 / 6.3.14: accepted and stored; this DCE has no speaker.
            'L' if n <= 3 => { self.config.speaker_volume = small; Ok(None) }
            'M' if n <= 3 => { self.config.speaker_mode = small; Ok(None) }
            // V.250 6.3.7.
            'O' if n == 0 => Ok(Some(Action::ReturnOnline)),
            // V.250 6.3.3 / 6.3.2.
            'P' => { self.config.pulse_dialling = true; Ok(None) }
            'T' => { self.config.pulse_dialling = false; Ok(None) }
            // V.250 6.2.5.
            'Q' if n <= 1 => { self.fmt.quiet = n == 1; Ok(None) }
            // V.250 6.2.6.
            'V' if n <= 1 => { self.fmt.verbose = n == 1; Ok(None) }
            // V.250 6.2.7.
            'X' if n <= 4 => { self.config.x = small; Ok(None) }
            // V.250 6.1.1. The OK that follows must use the new Q, V, S3 and
            // S4 values, which it does because the reset happens here and the
            // result code is formatted afterwards.
            'Z' if n <= 1 => {
                self.restore_defaults();
                Ok(Some(Action::ResetProfile(small)))
            }
            _ => Err(ResultCode::Error),
        }
    }

    fn select_error_control(&mut self, e: ErrorControl) -> Result<Option<Action>, ResultCode> {
        self.error_control = e;
        Ok(Some(Action::SelectErrorControl(e)))
    }

    /// `\N` and `%C`, the error control and compression commands of the
    /// modems before V.250 gave them `+ES` and `+DS`.
    fn prefixed(&mut self, prefix: char, letter: char, number: Option<u32>) -> Result<Option<Action>, ResultCode> {
        let n = number.unwrap_or(0);
        match (prefix, letter) {
            ('\\', 'N') => self.select_error_control(ErrorControl::from_n(n).ok_or(ResultCode::Error)?),
            // 0 none, 1 MNP 5, 2 V.42bis, 3 both.
            ('%', 'C') if n <= 3 => {
                self.mnp5 = n & 1 != 0;
                self.compression.direction = if n & 2 != 0 { 3 } else { 0 };
                Ok(Some(Action::SelectCompression(self.compression)))
            }
            _ => Err(ResultCode::Error),
        }
    }

    /// `+FCLASS` — which service class is in use (V.250 6.1.10).
    ///
    /// Zero is data and one is facsimile. Claiming a class that is not there
    /// is a lie a fax program acts on, so this said zero and only zero until
    /// there was a T.30 behind it.
    fn fclass(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read => {
                let text = format!("+FCLASS: {}", self.service_class.number());
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                self.fmt.info("+FCLASS: (0,1)", &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(v) => {
                let want = match v.trim() {
                    "0" => ServiceClass::Data,
                    "1" => ServiceClass::Fax,
                    _ => return Err(ResultCode::Error),
                };
                self.service_class = want;
                Ok(Some(Action::SelectServiceClass(want)))
            }
            _ => Err(ResultCode::Error),
        }
    }

    /// `+MS` — modulation selection (V.250 6.4.1).
    fn modulation_select(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read => {
                let m = &self.modulation;
                let mut text = format!(
                    "+MS: {},{},{},{}",
                    m.carrier,
                    u8::from(m.automode),
                    m.min_rate,
                    m.max_rate
                );
                // The receive rates only where they were set: a terminal that
                // never used them reads back the four it wrote.
                if m.min_rx_rate != 0 || m.max_rx_rate != 0 {
                    text.push_str(&format!(",{},{}", m.min_rx_rate, m.max_rx_rate));
                }
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                let text = format!(
                    "+MS: ({}),(0,1),(300-4800),(300-4800)",
                    self.modulations.join(",")
                );
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(value) => {
                let mut parts = value.split(',');
                let carrier = parts.next().unwrap_or("").trim().to_ascii_uppercase();
                if !self.modulations.contains(&carrier) {
                    // V.250 5.4.2: a subparameter outside the range the DCE
                    // reported for it is an error, and reporting one thing in
                    // +MS=? and accepting another is how a DTE ends up
                    // believing a connection is something it is not.
                    return Err(ResultCode::Error);
                }
                let number = |p: Option<&str>, default: u32| -> Result<u32, ResultCode> {
                    match p.map(str::trim) {
                        None | Some("") => Ok(default),
                        Some(v) => v.parse().map_err(|_| ResultCode::Error),
                    }
                };
                let automode = number(parts.next(), 1)?;
                if automode > 1 {
                    return Err(ResultCode::Error);
                }
                // Omitted is unspecified, which is zero, which is no limit.
                let min_rate = number(parts.next(), 0)?;
                let max_rate = number(parts.next(), 0)?;
                if max_rate != 0 && min_rate > max_rate {
                    return Err(ResultCode::Error);
                }
                let min_rx_rate = number(parts.next(), 0)?;
                let max_rx_rate = number(parts.next(), 0)?;
                if max_rx_rate != 0 && min_rx_rate > max_rx_rate {
                    return Err(ResultCode::Error);
                }
                self.modulation = Modulation {
                    carrier,
                    automode: automode == 1,
                    min_rate,
                    max_rate,
                    min_rx_rate,
                    max_rx_rate,
                };
                Ok(Some(Action::SelectModulation(self.modulation.clone())))
            }
            ExtOp::Execute => Err(ResultCode::Error),
        }
    }

    /// `+ES` — error control selection (V.250 6.5.1, Table 20).
    fn error_control_select(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read => {
                let e = self.error_control;
                let text = format!("+ES: {},{},{}", e.request, e.fallback, e.answer);
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                // All of Table 20: the alternative protocol is MNP, V.42
                // Annex A of the 10/96 edition.
                self.fmt
                    .info("+ES: (0-4),(0-4),(0-6)", &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(value) => {
                let mut parts = value.split(',');
                let number = |p: Option<&str>, default: u8| -> Result<u8, ResultCode> {
                    match p.map(str::trim) {
                        None | Some("") => Ok(default),
                        Some(v) => v.parse().map_err(|_| ResultCode::Error),
                    }
                };
                let request = number(parts.next(), 3)?;
                let fallback = number(parts.next(), 0)?;
                let answer = number(parts.next(), 2)?;
                if request > 4 || fallback > 4 || answer > 6 {
                    return Err(ResultCode::Error);
                }
                // MNP only where a value names it.
                let alternative = request == 4 || fallback == 4 || answer == 6;
                self.select_error_control(ErrorControl { request, fallback, answer, alternative })
            }
            ExtOp::Execute => Err(ResultCode::Error),
        }
    }

    /// `+A8E=<v8o>,<v8a>,<v8cf>,<v8b>`: V.8 and V.8 bis operation controls.
    ///
    /// The command is V.251's, which V.8 bis clause 11 names as where the
    /// DTE's side of it is specified. Only `<v8b>` is acted on: 0 for no
    /// V.8 bis and 1 for V.8 bis run by the DCE. The others are taken at the
    /// values this DCE already works at -- V.8 originating and answering
    /// both under the DCE's control, which is 1 and 1 -- and anything else in
    /// them is refused rather than accepted and ignored. V.8 itself is
    /// turned off with `+MS`'s automode, as it always was.
    /// The V.92 modem-on-hold commands (V.250 6.8.2 to 6.8.4 and 6.8.6).
    ///
    /// `+PMH` and `+PMHT` are parameters. `+PMHR` and `+PMHF` are actions,
    /// whose result codes the modem gives once it knows them: `+PMHR: <n>`
    /// with the granted Table 33 code (0 for a refusal) and OK, and for
    /// `+PMHF` OK on hold or ERROR.
    fn modem_on_hold(&mut self, name: &str, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        let set = |value: &str, most: u8| -> Result<Option<u8>, ResultCode> {
            match value.trim() {
                // 5.4.2.1: an omitted value keeps what is there.
                "" => Ok(None),
                v => v.parse::<u8>().ok().filter(|n| *n <= most).map(Some).ok_or(ResultCode::Error),
            }
        };
        match (name, op) {
            ("PMH", ExtOp::Read) => {
                let text = format!("+PMH: {}", u8::from(self.config.moh_disabled));
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ("PMH", ExtOp::Test) => {
                self.fmt.info("+PMH: (0,1)", &self.regs, &mut self.out);
                Ok(None)
            }
            ("PMH", ExtOp::Set(value)) => {
                if let Some(n) = set(value, 1)? {
                    self.config.moh_disabled = n == 1;
                }
                Ok(None)
            }
            ("PMHT", ExtOp::Read) => {
                let text = format!("+PMHT: {}", self.config.moh_timeout);
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ("PMHT", ExtOp::Test) => {
                self.fmt.info("+PMHT: (0-13)", &self.regs, &mut self.out);
                Ok(None)
            }
            ("PMHT", ExtOp::Set(value)) => {
                if let Some(n) = set(value, 13)? {
                    self.config.moh_timeout = n;
                }
                Ok(None)
            }
            // 6.8.4: "If MOH is disabled ... ERROR".
            ("PMHR", ExtOp::Execute) if self.config.moh_disabled => Err(ResultCode::Error),
            ("PMHR", ExtOp::Execute) => Ok(Some(Action::RequestHold)),
            ("PMHF", ExtOp::Execute) => Ok(Some(Action::HookFlash)),
            ("PMHR" | "PMHF", ExtOp::Test) => Ok(None),
            _ => Err(ResultCode::Error),
        }
    }

    fn v8_controls(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read => {
                let text = format!("+A8E: 1,1,0,{}", u8::from(self.v8bis));
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                self.fmt.info("+A8E: (1),(1),(0),(0,1)", &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(value) => {
                let mut parts = value.split(',').map(str::trim);
                let fixed = |p: Option<&str>, only: &str| matches!(p, None | Some("")) || p == Some(only);
                if !fixed(parts.next(), "1") || !fixed(parts.next(), "1") {
                    return Err(ResultCode::Error);
                }
                // <v8cf> is the call function, which for this DCE is always
                // data; whatever is there is left alone.
                parts.next();
                match parts.next() {
                    None | Some("") => {}
                    Some("0") => self.v8bis = false,
                    Some("1") => self.v8bis = true,
                    Some(_) => return Err(ResultCode::Error),
                }
                Ok(None)
            }
            ExtOp::Execute => Err(ResultCode::Error),
        }
    }

    /// `+ER` and `+DR` — reporting parameters (V.250 6.5.5, 6.6.3).
    ///
    /// Identical in shape: one numeric parameter, 0 or 1, off by default. What
    /// differs is only which intermediate result code it lets out, and that is
    /// the caller's business rather than this one's.
    fn reporting(
        &mut self,
        op: &ExtOp,
        name: &str,
        current: bool,
    ) -> Result<Option<bool>, ResultCode> {
        match op {
            ExtOp::Read => {
                let text = format!("+{name}: {}", u8::from(current));
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                self.fmt.info(&format!("+{name}: (0,1)"), &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(value) => match value.trim() {
                // V.250 5.4.2.1: an omitted subparameter takes its default,
                // and the recommended default here is 0.
                "" | "0" => Ok(Some(false)),
                "1" => Ok(Some(true)),
                _ => Err(ResultCode::Error),
            },
            ExtOp::Execute => Err(ResultCode::Error),
        }
    }

    /// `+DS` — data compression selection (V.250 6.6.1, Table 27).
    fn compression_select(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read => {
                let c = self.compression;
                let text = format!(
                    "+DS: {},{},{},{}",
                    c.direction,
                    u8::from(c.required),
                    c.max_dict,
                    c.max_string
                );
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                // Only what this DCE can actually honour. The one-directional
                // values of 1 and 2 are absent because V.42bis is negotiated
                // as a pair and offering half of it would be a promise this
                // DCE cannot keep; the ranges are V.42bis 6.4's own.
                self.fmt.info(
                    "+DS: (0,3),(0,1),(512-65535),(6-250)",
                    &self.regs,
                    &mut self.out,
                );
                Ok(None)
            }
            ExtOp::Set(value) => {
                let mut parts = value.split(',');
                let field = |p: Option<&str>| -> Option<Option<u32>> {
                    match p.map(str::trim) {
                        // 5.4.2.1: an omitted subparameter keeps its value.
                        None | Some("") => Some(None),
                        Some(v) => v.parse().ok().map(Some),
                    }
                };
                let mut next = || field(parts.next()).ok_or(ResultCode::Error);
                let direction = next()?;
                let required = next()?;
                let max_dict = next()?;
                let max_string = next()?;
                if parts.next().is_some() {
                    return Err(ResultCode::Error);
                }

                let mut c = self.compression;
                if let Some(d) = direction {
                    // Table 27: 0 is no compression, 3 is both directions.
                    if d != 0 && d != 3 {
                        return Err(ResultCode::Error);
                    }
                    c.direction = d as u8;
                }
                if let Some(r) = required {
                    if r > 1 {
                        return Err(ResultCode::Error);
                    }
                    c.required = r == 1;
                }
                if let Some(n) = max_dict {
                    // V.42bis 6.4: "P1 shall have a default value of 512,
                    // which is its minimum value ... any attempt to specify
                    // less than the minimum value shall be considered a
                    // procedural error".
                    c.max_dict = u16::try_from(n)
                        .ok()
                        .filter(|n| *n >= 512)
                        .ok_or(ResultCode::Error)?;
                }
                if let Some(n) = max_string {
                    // 6.4 again: "the permitted range is from 6 to 250. The
                    // values outside this range are invalid".
                    c.max_string = u8::try_from(n)
                        .ok()
                        .filter(|n| (6..=250).contains(n))
                        .ok_or(ResultCode::Error)?;
                }
                self.compression = c;
                Ok(Some(Action::SelectCompression(c)))
            }
            ExtOp::Execute => Err(ResultCode::Error),
        }
    }

    /// `+DS44` — V.44 data compression (V.250 6.6.2, Table 28).
    /// `+VARC=<baud>,<code>,<bits>`: this modem's own, for its own mode.
    ///
    /// What a V.ARC/QAM or V.ARC/PCM call asks the far end to send with,
    /// where somebody wants to choose and not have the receiver choose:
    /// the baud, the code as the percentage of each codeword that is data,
    /// and the bits a symbol. Nought, or leaving one out of a first
    /// setting, leaves that one to the modem.
    fn varc_select(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read | ExtOp::Execute => {
                let (baud, code, bits) = self.config.varc;
                self.fmt.info(&format!("+VARC: {baud},{code},{bits}"), &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                self.fmt.info("+VARC: (0,250-128000),(0,25,33,50,75,93),(0-24)", &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(value) => {
                let mut parts = value.split(',');
                let mut field = |was: u32, most: u32| -> Result<u32, ResultCode> {
                    match parts.next().map(str::trim) {
                        // 5.4.2.1: an omitted subparameter keeps its value.
                        None | Some("") => Ok(was),
                        Some(v) => v.parse::<u32>().ok().filter(|n| *n <= most).ok_or(ResultCode::Error),
                    }
                };
                let (was_baud, was_code, was_bits) = self.config.varc;
                let baud = field(was_baud, 128_000)?;
                let code = field(u32::from(was_code), 99)?;
                let bits = field(u32::from(was_bits), 24)?;
                self.config.varc = (baud, code as u8, bits as u8);
                Ok(None)
            }
        }
    }

    /// `+VARCBIS=<mode>,<wires>`: this modem's own.
    ///
    /// Whether an ordinary call's V.8 bis transaction lists V.ARC, in the
    /// non-standard field, beside whatever `+MS` allows. Two modems that
    /// both do go to V.ARC and not to V.8; with one that does not, the call
    /// is what it would have been. `<mode>` is nought for no, one for the
    /// multicarrier mode, two for QAM and three for PCM; `<wires>` is one
    /// for a line that is one pair of wires and has an echo to cancel.
    fn varc_bis_select(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read | ExtOp::Execute => {
                let (mode, two_wire) = self.config.varc_bis;
                self.fmt.info(&format!("+VARCBIS: {mode},{}", u8::from(two_wire)), &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                self.fmt.info("+VARCBIS: (0-3),(0,1)", &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(value) => {
                let mut parts = value.split(',');
                let mut field = |was: u32, most: u32| -> Result<u32, ResultCode> {
                    match parts.next().map(str::trim) {
                        // 5.4.2.1: an omitted subparameter keeps its value.
                        None | Some("") => Ok(was),
                        Some(v) => v.parse::<u32>().ok().filter(|n| *n <= most).ok_or(ResultCode::Error),
                    }
                };
                let (was_mode, was_wires) = self.config.varc_bis;
                let mode = field(u32::from(was_mode), 3)?;
                let wires = field(u32::from(was_wires), 1)?;
                self.config.varc_bis = (mode as u8, wires == 1);
                Ok(None)
            }
        }
    }

    /// `+VARCZ=<n>`: this modem's own. Compression of a V.ARC call's
    /// stream, which has no V.42 under it for `+DS` to be about.
    /// `+MNP=<class>`: the highest MNP class offered, 2 to 4. Not V.250's,
    /// which has no word for it: 2 is start-stop framing, 3 bit-oriented
    /// framing, 4 that with the optimized data phase (V.42 A.6.4.1.5 and
    /// A.6.4.1.8). Class 5 is `%C`.
    fn mnp_select(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read | ExtOp::Execute => {
                self.fmt.info(&format!("+MNP: {}", self.mnp_class), &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                self.fmt.info("+MNP: (2-4)", &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(value) => {
                self.mnp_class = match value.trim() {
                    "" => 4,
                    v => v.parse::<u8>().ok().filter(|n| (2..=4).contains(n)).ok_or(ResultCode::Error)?,
                };
                Ok(None)
            }
        }
    }

    /// `+ECAN=<mode>[,<floor>]`: this modem's own. The echo canceller is
    /// the most expensive part of a V.32 or V.34 receiver, and on a line with
    /// no echo it does nothing. Mode 0 switches it off, mode 2 keeps it on,
    /// and mode 1 lets it rest when its echo estimate is `<floor>` decibels
    /// or more below the far end's signal.
    fn echo_canceller_select(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read | ExtOp::Execute => {
                let (mode, floor) = self.config.echo_canceller;
                self.fmt.info(&format!("+ECAN: {mode},{floor}"), &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                self.fmt.info("+ECAN: (0-2),(10-90)", &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(value) => {
                let (was_mode, was_floor) = self.config.echo_canceller;
                let mut fields = value.split(',').map(str::trim);
                let mut field = |was: u8, range: std::ops::RangeInclusive<u8>| match fields.next() {
                    None | Some("") => Ok(was),
                    Some(v) => v.parse::<u8>().ok().filter(|n| range.contains(n)).ok_or(ResultCode::Error),
                };
                let mode = field(was_mode, 0..=2)?;
                let floor = field(was_floor, 10..=90)?;
                self.config.echo_canceller = (mode, floor);
                Ok(None)
            }
        }
    }

    fn varc_z_select(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read | ExtOp::Execute => {
                self.fmt.info(&format!("+VARCZ: {}", self.config.varc_z), &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                self.fmt.info("+VARCZ: (0-2)", &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(value) => {
                self.config.varc_z = match value.trim() {
                    "" => self.config.varc_z,
                    v => v.parse::<u8>().ok().filter(|n| *n <= 2).ok_or(ResultCode::Error)?,
                };
                Ok(None)
            }
        }
    }

    fn v44_select(&mut self, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        match op {
            ExtOp::Read => {
                let v = self.v44;
                // The read syntax prints no comma after <direction>; its own
                // example does, and a list a DTE can split is the one to send.
                let text = format!(
                    "+DS44: {},{},{},{},{},{},{},{},{}",
                    v.direction,
                    u8::from(v.required),
                    v.capability,
                    v.max_codewords.0,
                    v.max_codewords.1,
                    v.max_string.0,
                    v.max_string.1,
                    v.max_history.0,
                    v.max_history.1
                );
                self.fmt.info(&text, &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                // What this DCE honours. Table 28 allows 65536 codewords, but
                // XID carries N2 in sixteen bits (V.44 7.3), so 65535 is the
                // most two modems can agree.
                self.fmt.info(
                    "+DS44: (0,3),(0,1),(0),(256-65535),(256-65535),(32-255),(32-255),(512-65535),(512-65535)",
                    &self.regs,
                    &mut self.out,
                );
                Ok(None)
            }
            ExtOp::Set(value) => {
                let mut parts = value.split(',');
                let field = |p: Option<&str>| -> Option<Option<u32>> {
                    match p.map(str::trim) {
                        // 5.4.2.1: an omitted subparameter keeps its value.
                        None | Some("") => Some(None),
                        Some(v) => v.parse().ok().map(Some),
                    }
                };
                let mut values = [None; 9];
                for slot in &mut values {
                    *slot = field(parts.next()).ok_or(ResultCode::Error)?;
                }
                if parts.next().is_some() {
                    return Err(ResultCode::Error);
                }
                let in_range = |n: u32, low: u32, high: u32| (low..=high).contains(&n).then_some(n).ok_or(ResultCode::Error);
                let mut v = self.v44;
                if let Some(d) = values[0] {
                    if d != 0 && d != 3 {
                        return Err(ResultCode::Error);
                    }
                    v.direction = d as u8;
                }
                if let Some(r) = values[1] {
                    v.required = in_range(r, 0, 1)? == 1;
                }
                if let Some(c) = values[2] {
                    v.capability = in_range(c, 0, 0)? as u8;
                }
                if let Some(n) = values[3] {
                    v.max_codewords.0 = in_range(n, 256, 65535)? as u16;
                }
                if let Some(n) = values[4] {
                    v.max_codewords.1 = in_range(n, 256, 65535)? as u16;
                }
                if let Some(n) = values[5] {
                    v.max_string.0 = in_range(n, 32, 255)? as u8;
                }
                if let Some(n) = values[6] {
                    v.max_string.1 = in_range(n, 32, 255)? as u8;
                }
                if let Some(n) = values[7] {
                    v.max_history.0 = in_range(n, 512, 65535)? as u16;
                }
                if let Some(n) = values[8] {
                    v.max_history.1 = in_range(n, 512, 65535)? as u16;
                }
                self.v44 = v;
                Ok(Some(Action::SelectV44(v)))
            }
            ExtOp::Execute => Err(ResultCode::Error),
        }
    }

    fn extended(&mut self, name: &str, op: &ExtOp) -> Result<Option<Action>, ResultCode> {
        // V.250 6.1.4 to 6.1.9. These are all read-only identification actions,
        // so Execute and Read behave alike and Test reports support.
        let value = match name {
            "GMI" => self.identity.manufacturer.clone(),
            "GMM" => self.identity.model.clone(),
            "GMR" => self.identity.revision.clone(),
            "GSN" => self.identity.serial.clone(),
            // V.250 6.1.9: the list of capability commands this DCE supports.
            // Everything named here is answered below; a DCE that lists a
            // command it does not implement is worse than one that lists
            // nothing, because a DTE will believe it.
            "GCAP" => "+GCAP: +FCLASS,+MS,+ES,+ER,+DS,+DS44,+DR".into(),
            "FCLASS" => return self.fclass(op),
            "MS" => return self.modulation_select(op),
            "ES" => return self.error_control_select(op),
            "DS" => return self.compression_select(op),
            "DS44" => return self.v44_select(op),
            "VARC" => return self.varc_select(op),
            "VARCBIS" => return self.varc_bis_select(op),
            "VARCZ" => return self.varc_z_select(op),
            "ECAN" => return self.echo_canceller_select(op),
            "MNP" => return self.mnp_select(op),
            "A8E" => return self.v8_controls(op),
            "PMH" | "PMHT" | "PMHR" | "PMHF" => return self.modem_on_hold(name, op),
            // V.250 6.5.5 and 6.6.3. The same parameter twice over: one bit,
            // defaulting to off, saying whether the DCE should report what it
            // negotiated with the far end before it says CONNECT.
            "ER" => {
                if let Some(on) = self.reporting(op, "ER", self.config.report_error_control)? {
                    self.config.report_error_control = on;
                }
                return Ok(None);
            }
            "DR" => {
                if let Some(on) = self.reporting(op, "DR", self.config.report_compression)? {
                    self.config.report_compression = on;
                }
                return Ok(None);
            }
            _ => return Err(ResultCode::Error),
        };
        match op {
            ExtOp::Execute | ExtOp::Read => {
                self.fmt.info(&value, &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Test => {
                self.fmt.info(&format!("+{name}: (0)"), &self.regs, &mut self.out);
                Ok(None)
            }
            ExtOp::Set(_) => Err(ResultCode::Error),
        }
    }

    /// `ATI<n>` (V.250 6.1.3). The content of each value is manufacturer-specific.
    fn identify(&self, n: u8) -> String {
        match n {
            0 => self.identity.model.clone(),
            1 => self.identity.revision.clone(),
            2 => self.identity.manufacturer.clone(),
            3 => self.identity.serial.clone(),
            _ => "0".into(),
        }
    }
}

fn reg_error(_e: RegError) -> ResultCode {
    // V.250 5.3.2 and 5.6.2 both call for ERROR.
    ResultCode::Error
}

/// Convenience for tests and callers that want a parse diagnostic.
pub fn parse_line(body: &str) -> Result<Vec<Command>, ParseError> {
    parse_body(body)
}
