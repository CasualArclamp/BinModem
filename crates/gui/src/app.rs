//! The scope window.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use eframe::egui::{self, Color32, FontId, RichText};
use line::{AudioSink, Monitor};
use telemetry::{Direction, Frame, LogEntry, Subscriber};

use crate::console::{self, Console, Mode};
use crate::engine::{Control, FFT_SIZE, SCOPE_LEN, SPECTRUM_BINS};
use crate::live;
use crate::net;
use crate::scopes::{self, Waterfall};
use crate::grade;
use crate::theme;
use crate::speed;
use proxy::Route;

/// Where what is on the scope comes from.
pub enum Source {
    /// A recording of a call someone else placed. It can be watched, paused
    /// and slowed down, and nothing typed at it can have any effect.
    Capture,
    /// A modem of our own on a real line. The terminal below is its DTE: what
    /// is typed goes to the modem, and the modem answers for itself.
    Live(Arc<live::Session>),
    /// A board over a socket, with no modem and no line anywhere in it. For
    /// working on the terminal itself: every byte a board sends arrives
    /// intact, so anything that draws wrongly is the terminal's fault and
    /// nothing else's.
    Telnet(Arc<net::Session>),
}

impl Source {
    fn is_live(&self) -> bool {
        matches!(self, Self::Live(_))
    }

    fn is_telnet(&self) -> bool {
        matches!(self, Self::Telnet(_))
    }

    /// Whether something at the far end owns the state.
    ///
    /// True of both a call and a socket, and the distinction that matters to
    /// the console: with a far end, what arrives is drawn exactly as it
    /// arrives and nothing on this side interprets it. A capture has no far
    /// end, so this side has to play one.
    fn is_line(&self) -> bool {
        !matches!(self, Self::Capture)
    }

    /// Send bytes to whatever is at the far end, if anything is.
    fn send(&self, bytes: &[u8]) {
        match self {
            Self::Live(session) => session.type_bytes(bytes),
            Self::Telnet(session) => session.type_bytes(bytes),
            Self::Capture => {}
        }
    }
}

/// What the terminal's Ctrl + right-click menu sends.
enum Send {
    Bytes(Vec<u8>),
    /// A break, this many milliseconds long.
    Break(u32),
    /// A Telnet command, after an IAC.
    Telnet(u8),
}

/// A break as the BREAK key of a terminal sends it.
const BREAK_MS: u32 = 250;
/// A long ("hard") break, for equipment that ignores a short one.
const HARD_BREAK_MS: u32 = 3500;

/// The subparameters of `AT+MS`, as V.250 6.4.1 defines them.
///
/// The command carries four things: which modulation, whether the modem may
/// fall back to another on its own, and the range of line rates it is allowed
/// to use. The last two are the ones worth having a window for.
///
/// A rate ceiling is not a speed limit for the timid. The sixteen points of
/// V.22bis at 2400 need something like 20 dB of signal to noise to be told
/// apart, and the four at 1200 need about 13. On a line that cannot give the
/// first, 2400 is not the faster connection -- it is the one that carries
/// nothing, byte after byte of it, while 1200 would have carried the call.
/// Measured on a recorded call through a real trunk, 2400 got the far end
/// nought times in eight and 1200 got it eight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Modulation {
    /// Whether the modem may choose a different modulation than the one asked
    /// for. The Recommendation defaults this on.
    automode: bool,
    min_rate: u32,
    max_rate: u32,
}

/// The `AT+ES` and `AT+DS` subparameters the protection window is composing,
/// and the two reporting parameters that say what came of them.
///
/// Everything here is settled between the two modems and none of it is visible
/// from the terminal, which sees a CONNECT and a rate. The window is the only
/// place a person can say what they want of it before the call rather than
/// find out afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Protection {
    /// `+ES` `<orig_rqst>`, V.250 Table 20.
    request: u8,
    /// `+ES` `<orig_fbk>`: 0 carries on without, 2 hangs up.
    fallback: u8,
    /// `+ER`: report which error control was negotiated.
    report_error_control: bool,
    /// `+DS44` `<direction>`: 3 both ways or 0 not at all, and its
    /// `<compression_negotiation>`.
    v44: bool,
    v44_required: bool,
    /// `+DS` `<direction>`: 3 both ways or 0 not at all.
    compress: bool,
    /// `+DS` `<compression_negotiation>`: 1 hangs up if the far end will not.
    compress_required: bool,
    /// `+DS` `<max_dict>`, V.42bis P1.
    max_dict: u16,
    /// `+DS` `<max_string>`, V.42bis P2.
    max_string: u8,
    /// `+DR`: report which compression was negotiated.
    report_compression: bool,
}

impl Default for Protection {
    fn default() -> Self {
        // The modem's own defaults, so the window opens agreeing with it.
        Self {
            request: 3,
            fallback: 0,
            report_error_control: false,
            v44: true,
            v44_required: false,
            compress: true,
            compress_required: false,
            max_dict: 2048,
            max_string: 250,
            report_compression: false,
        }
    }
}

impl Protection {
    /// Dictionary sizes worth offering.
    ///
    /// V.42bis Appendix II.1: "if values of N2 in the range 2^n + 1 to
    /// approximately 1.3 x 2^n are selected, no performance improvement will
    /// be gained over the selection of the value 2^n". So the powers of two,
    /// and nothing between them.
    const DICTIONARIES: [u16; 7] = [512, 1024, 2048, 4096, 8192, 16384, 32768];
    /// String lengths, from V.42bis 6.4's floor to its ceiling.
    const STRINGS: [u8; 6] = [6, 16, 32, 64, 128, 250];

    /// Whether error control is being asked for at all.
    fn wants_error_control(self) -> bool {
        self.request >= 2
    }

    /// The command lines this composes, in the order they should be sent.
    ///
    /// `+ES` first, because turning error control off is also turning
    /// compression off -- V.42bis rides on LAPM and there is nowhere else for
    /// it to be -- and a terminal reading these back should see them settle in
    /// an order that makes sense.
    fn commands(self) -> Vec<String> {
        vec![
            format!("AT+ES={},{}", self.request, self.fallback),
            format!(
                "AT+DS={},{},{},{}",
                if self.compress { 3 } else { 0 },
                u8::from(self.compress_required),
                self.max_dict,
                self.max_string
            ),
            format!(
                "AT+DS44={},{}",
                if self.v44 { 3 } else { 0 },
                u8::from(self.v44_required)
            ),
            format!(
                "AT+ER={};+DR={}",
                u8::from(self.report_error_control),
                u8::from(self.report_compression)
            ),
        ]
    }
}

impl Default for Modulation {
    fn default() -> Self {
        // V.250 6.4.1: automode on, and both rates unspecified. Zero is not a
        // rate -- "if unspecified (set to 0), they are determined by the
        // modulation means selected" -- so this is the widest range there is,
        // and `fit` turns it into the chosen modulation's own the moment the
        // window opens.
        Self { automode: true, min_rate: 0, max_rate: 0 }
    }
}

impl Modulation {
    /// The line rates a modulation actually has.
    ///
    /// This is what makes the window worth opening rather than typing the
    /// command: the rates are not free numbers, they belong to the modulation,
    /// and asking Bell 103 for 2400 is not a slow connection but an error.
    fn rates(carrier: usize) -> &'static [u32] {
        match carrier {
            0 => &[300],
            1 => &[1200, 2400],
            2 => &[4800, 9600],
            // V.32bis 2.3: the two V.32 rates and the three it adds, all at
            // the same 2400 baud.
            3 => &[4800, 7200, 9600, 12_000, 14_400],
            6 => &[300],
            // V.ARC has no rates to choose among: each end loads the line
            // for what it measures, and nought is how +MS says "unspecified".
            8..=10 => &[0],
            // Bell 212A, and the Bell 103 it carries for a far end that is
            // one: a ceiling of 300 asks for the 103 outright.
            11 => &[300, 1200],
            12 => &[1200],
            // HST's forward channel: V.17's four trellis rates, 2400 baud.
            13 => &[7200, 9600, 12_000, 14_400],
            // The 1986 HST: 9600 and nothing else.
            14 => &[9600],
            // V.33 clause 3: 14 400, and 12 000 to fall back to.
            15 => &[12_000, 14_400],
            // V.23 clause 2: mode 1 up to 600 and mode 2 up to 1200. The
            // backward channel's 75 goes with either.
            16 | 17 => &[600, 1200],
            // V.26 clause 3: 2400 and nothing else.
            18 | 19 => &[2400],
            // V.26 bis 1 b) and V.26 ter 2.5.1: 2400, and 1200 to fall back to.
            20 | 21 => &[1200, 2400],
            // V.32terbo: the rates of V.32bis, and 16 800 and 19 200.
            24 => &[4800, 7200, 9600, 12_000, 14_400, 16_800, 19_200],
            // V.34 5.1: "2400 bit/s to 33 600 bit/s in multiples of 2400".
            _ => &[
                2400, 4800, 7200, 9600, 12_000, 14_400, 16_800, 19_200, 21_600, 24_000, 26_400,
                28_800, 31_200, 33_600,
            ],
        }
    }

    /// Move the range inside what this modulation can do.
    ///
    /// Called whenever the modulation changes, so the boxes can never be left
    /// showing a rate the chosen modulation has never heard of.
    fn fit(&mut self, carrier: usize) {
        let rates = Self::rates(carrier);
        let (lowest, highest) = (rates[0], rates[rates.len() - 1]);
        // Membership first, and no clamping to the nearest. A rate the new
        // modulation does not have says nothing about what was wanted, so the
        // answer is its widest range rather than whichever of its numbers the
        // old one happened to be closest to -- otherwise stepping through
        // Bell 103 on the way to V.32 would leave V.32 held to 4800 by a
        // 300 nobody meant as a ceiling.
        if !rates.contains(&self.min_rate) {
            self.min_rate = lowest;
        }
        if !rates.contains(&self.max_rate) {
            self.max_rate = highest;
        }
        // 5.4.2 makes a minimum above the maximum an error, so it is not
        // something to let the window compose in the first place.
        if self.min_rate > self.max_rate {
            self.min_rate = self.max_rate;
        }
    }

    /// The command this composes.
    ///
    /// The rates are left off when nobody has chosen any. V.250 6.4.1 makes an
    /// omitted rate unspecified -- "determined by the modulation means
    /// selected" -- and that is not the same as naming the chosen modulation's
    /// own range. Naming V.22bis's rates would hold a negotiation to V.22bis,
    /// which is the opposite of what a terminal that has not asked for a
    /// ceiling wants.
    fn command(&self, carrier: &str) -> String {
        let automode = u8::from(self.automode);
        if self.min_rate == 0 && self.max_rate == 0 {
            return format!("AT+MS={carrier},{automode}");
        }
        format!(
            "AT+MS={carrier},{automode},{},{}",
            self.min_rate, self.max_rate
        )
    }
}

/// What the mode box should change to, when the modem's `+MS` has changed.
///
/// `seen` is what the modem held a frame ago and `now` what it holds. Nothing
/// when it has not changed, when it changed to what the window already shows
/// (the window's own command arriving), or when it names a carrier the box
/// has no entry for.
fn follow(
    seen: Option<&at::Modulation>,
    now: &at::Modulation,
    carrier: usize,
    held: Modulation,
) -> Option<(usize, Modulation)> {
    if seen == Some(now) {
        return None;
    }
    let index = ScopeApp::CARRIERS.iter().position(|(name, _)| *name == now.carrier.trim_end_matches("2W"))?;
    let modulation =
        Modulation { automode: now.automode, min_rate: now.min_rate, max_rate: now.max_rate };
    (index != carrier || modulation != held).then_some((index, modulation))
}

/// Which view fills the lower panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Terminal,
    Transcript,
    /// The signal path, drawn: not there for a socket, which has none.
    Scopes,
    /// T.30: the page going or arriving, the far end, and how each call
    /// went. Only on a live line, which is the only thing that places one.
    Fax,
    /// A recording of somebody else's call, read and laid out.
    Review,
}

/// The colours of the faceplate, said once.
const PLATE: Color32 = Color32::from_rgb(35, 38, 45);
const BEZEL: Color32 = Color32::from_rgb(58, 62, 72);
const READOUT: Color32 = Color32::from_rgb(7, 11, 8);
const READOUT_EDGE: Color32 = Color32::from_rgb(44, 70, 52);
const READOUT_LIT: Color32 = Color32::from_rgb(125, 255, 163);
const READOUT_UNLIT: Color32 = Color32::from_rgb(52, 92, 66);
const HANG_UP: Color32 = Color32::from_rgb(112, 46, 42);

/// How tall the faceplate is: the lamps, the level under them, and the
/// readout beside both.
const FACE_H: f32 = 116.0;

/// One of the keys a call is made with. Large, because they are the ones
/// reached for without looking.
const FACE_KEY: egui::Vec2 = egui::vec2(116.0, 36.0);

/// One of the keys under them, which open things rather than do things.
const SMALL_KEY: egui::Vec2 = egui::vec2(92.0, 24.0);
/// Each half of the Modem or Fax switch: larger than a face key is tall, so
/// that what the modem is can be read from across the room.
const CLASS_KEY: egui::Vec2 = egui::vec2(96.0, 40.0);
/// The fax class's colour: the amber the scopes already draw fax in.
const FAX_CLASS: Color32 = Color32::from_rgb(245, 180, 70);

const WATERFALL_W: usize = 720;
const WATERFALL_H: usize = 260;

/// Height of the strip under the terminal that says how far the call has got.
const TIMELINE_H: f32 = 74.0;

/// Width of the panel holding the far end's account of itself.
const DISTANT_W: f32 = 250.0;

/// One key of the dialler's keypad. Big enough to be hit with a mouse without
/// aiming, which is the whole point of a keypad over a text box.
const KEY_W: f32 = 74.0;
const KEY_H: f32 = 34.0;

/// How far the digit sits from the left edge of its own key.
///
/// The same on every key, which is the only arrangement in which twelve of
/// them line up: a digit centred in its key sits in a different place from one
/// centred beside its letters, and the column wanders down the grid.
const KEY_INSET: f32 = 10.0;

/// The digit, and the letters that were printed under it.
const DIGIT_PT: f32 = 17.0;
const LETTERS_PT: f32 = 9.0;

/// How wide a box in the credentials form is. A registrar's name is the
/// longest thing typed into one.
const FIELD_W: f32 = 240.0;

/// The key that empties the number display.
const CLEAR: char = 'C';

pub struct ScopeApp {
    rx: Subscriber,
    control: Arc<Control>,
    frame: Frame,
    waterfall: Waterfall,
    /// Show the line after the echo canceller in the waterfall, the spectrum
    /// and the line scope, rather than as it came.
    after_echo_canceller: bool,
    log: Vec<LogEntry>,
    last_seq: u64,
    /// Sequence of the newest transcript line known to be finished. Anything
    /// after it may still be growing and is re-read each frame.
    frozen_seq: u64,
    follow_log: bool,
    // Monitoring. The cpal stream is not Send on Windows, so it has to live on
    // the thread that created it: this one.
    sink: Arc<AudioSink>,
    monitor: Option<Monitor>,
    devices: Vec<String>,
    chosen_device: usize,
    audio_error: Option<String>,
    sample_rate: f64,
    console: Console,
    source: Source,
    /// The line side of a live call: which devices are picked in the boxes,
    /// and which modulation the next call will use.
    line_inputs: Vec<String>,
    line_outputs: Vec<String>,
    chosen_input: usize,
    chosen_output: usize,
    /// The SIP accounts from the account file, and which kind of line is
    /// picked: zero for the sound card, one for a call over the network.
    ///
    /// A kind and not an account. The box used to list the accounts by name,
    /// which made two questions one -- what sort of line this is, and whose
    /// it is -- and named a trunk where it should have named a mechanism.
    /// Which account is [`sip_chosen`](Self::sip_chosen), the one the
    /// credentials window and the dialler already show.
    sip_accounts: Vec<String>,
    chosen_line: usize,
    /// EasySip: the far end's address as typed, and the port this end hears
    /// calls on.
    easy_peer: String,
    easy_port: u16,
    /// And what its calls are carried in: one of `live::EASY_CODINGS`.
    easy_coding: &'static str,
    /// And whether the router is asked to let its calls in.
    easy_upnp: bool,
    /// The open EasySip line those were last made to agree with.
    easy_shown: String,
    /// The same accounts in full, as the credentials window is editing them,
    /// and which of them it is showing.
    ///
    /// The names above are the names of these, and are put back in step when
    /// the file is written rather than as the boxes are typed into: the line
    /// row opens an account by name out of the file, so a picker offering one
    /// that exists only in a box would open a line on nothing.
    sip_edit: Vec<sip::Account>,
    sip_chosen: usize,
    sip_open: bool,
    /// What the last save, or the read at start-up, came to: something to say
    /// in green, or a complaint to say in red.
    ///
    /// Worth the field. This is the one file in the program whose contents
    /// are a password, and a save that quietly did nothing shows up much
    /// later as a trunk that will not register, with nothing to say why.
    sip_note: Option<Result<String, String>>,
    /// The dialler: whether it is open, what is on its display, and the last
    /// number it dialled, for the redial key.
    dial_open: bool,
    dial_number: String,
    dial_last: String,
    /// The dialler's DTMF strip: whether Call dials the number as DTMF on a
    /// sound card, and whether each keypad key sends its tones at once.
    dtmf_dial: bool,
    dtmf_live: bool,
    /// The dialler's contacts (see `contacts`), and the row being edited:
    /// which one (None for a new one), its name, its number and its login.
    contacts: Vec<crate::contacts::Contact>,
    contact_edit: Option<(Option<usize>, String, String, String)>,
    /// The PPP logins (see `logins`), and the name being typed for a new one
    /// or a renamed one: which one (None for a new one), and the name.
    logins: Vec<crate::logins::Login>,
    /// A domain being typed into the PPP window's blocked list.
    block_entry: String,
    login_edit: Option<(Option<usize>, String)>,
    /// Whether the call now up has been noted against its contact.
    call_noted: bool,
    /// The SIP account the line is open on, which is what the next run puts
    /// back; and the name the last run left, until the start-up has had its
    /// one chance to act on it.
    ///
    /// Two fields rather than one because they answer different questions.
    /// The first is what is true now and goes in the settings file; the second
    /// is a thing to do once, and is taken rather than read.
    sip_line: Option<String>,
    sip_restore: Option<String>,
    carrier: usize,
    /// The `AT+MS` subparameters the advanced window is composing, and whether
    /// it is open.
    modulation: Modulation,
    /// `+A8E` `<v8b>`: whether a call opens with a V.8 bis transaction in
    /// front of V.8 (V.251). On unless turned off in the modulation window;
    /// the modem's own factory setting is off.
    v8bis: bool,
    /// `AT+ECAN`: when the echo canceller works (0 never, 1 while the echo
    /// is above the floor, 2 always), and the floor in decibels.
    echo_canceller: (u8, u8),
    /// `+VARC`: what a single-carrier V.ARC call is asked for by hand. The
    /// baud, the percentage of each codeword that is data, and the bits a
    /// symbol; nought leaves that one to the modem.
    varc_asks: (u32, u8, u8),
    /// `+VARCBIS`: whether V.8 bis lists V.ARC, and which: nought not at
    /// all, then the multicarrier mode, QAM and PCM; and whether on one
    /// pair of wires.
    varc_bis: (u8, bool),
    advanced: bool,
    /// Whether the AT+MS window was open last frame, so that the frame it
    /// opens on can bring the chosen modulation into view in its list.
    advanced_was: bool,
    /// The same, for `AT+ES` and `AT+DS`.
    protection: Protection,
    /// The network window changed `protection` and the modem has not been
    /// told. It is told on hook: typed during a call, the commands would go
    /// down the line as data.
    protection_owed: bool,
    protection_open: bool,
    /// The PPP window.
    network_open: bool,
    /// The constellation drawn large, in a window of its own.
    constellation_open: bool,
    /// Whether the DIL scope is drawn large in a window of its own.
    dil_open: bool,
    /// The About window is open.
    about_open: bool,
    /// Whether the line's own row is showing: which line, its devices and
    /// levels. Shown regardless while there is no line, since that row is
    /// the only way to get one.
    setup_open: bool,
    /// Whether the window has asked for a stream of echoes rather than one.
    ping_repeatedly: bool,
    /// And whether it has asked for web traffic to be carried.
    carry_web: bool,
    /// Whether to ask the far end to compress the headers (RFC 1144). On
    /// unless somebody turns it off, because there is no reason to want forty
    /// octets of header on a link this slow.
    compress_headers: bool,
    /// The account, the command typed after logging in, and whether calls
    /// are answered with a login prompt; and what the line thread was last
    /// told of them.
    dialin: crate::dialin::Settings,
    dialin_sent: Option<crate::dialin::Settings>,
    /// The Fax tab: a picture, the page it becomes, the machine at the far
    /// end of the call, and how each call went.
    fax: crate::faxwin::Fax,
    /// What the Fax tab asked of the modem, for the controls to do: the tab
    /// draws where the session is not to hand.
    fax_start: Option<crate::faxwin::Start>,
    /// A SIP call ringing here, and the question it puts.
    prompt: crate::callprompt::CallPrompt,
    /// The ring, while one is ringing, and whether the monitor was opened
    /// for it and so is to be shut again after.
    ringer: Option<crate::callprompt::Ringer>,
    ring_opened_monitor: bool,
    /// What `--answer-as` said to press, for a call with nobody at the
    /// keyboard: pressed once the question has been up for a moment.
    answer_as: Option<crate::callprompt::Choice>,
    /// The file transfer window, and the two paths it works with.
    transfer_open: bool,
    send_path: String,
    receive_dir: String,
    /// Whether the line was open on the last frame, for noticing when it opens.
    line_was_open: bool,
    /// What the modem's `+MS` held on the last frame, for noticing when a
    /// command changes it.
    selected_seen: Option<at::Modulation>,
    /// Where a telnet connection is aimed.
    host: String,
    tab: Tab,
    font_size: f32,
    /// How the terminal reads and sends characters: 8N1, 7E1 and so on.
    char_format: terminal::CharFormat,
    /// Whether XON and XOFF from the far end are obeyed.
    flow: terminal::Flow,
    /// What was typed while the far end had sent XOFF, to go at its XON.
    held: Vec<u8>,
    /// Whether the character format panel is open.
    format_open: bool,
    last_repaint: std::time::Instant,
    /// The highest each spectrum bin has been lately, falling slowly.
    hold: Vec<f32>,
    /// How long a waterfall row lasts, measured from the frames arriving,
    /// and when the last one did.
    row_secs: f32,
    /// The running measurement behind `row_secs`, which is only moved to it
    /// when the two have come apart (see `poll`).
    row_measured: f32,
    /// The line's figures, averaged for reading: see [`Calm`].
    calm: Calm,
    /// How PCM is drawn on the symbol scope.
    pcm_view: scopes::PcmView,
    /// Whether the SIP line had a call's audio the last time it was looked
    /// at, and the frame the scopes were emptied on when it stopped (see
    /// `clear_scopes`).
    sip_call_was_up: bool,
    /// Whether choosing V.92 asks for PCM upstream as well (the tick under
    /// the mode list).
    pcm_up: bool,
    /// Whether a second V.92 call to the same place may start up the short
    /// way (the other tick under the mode list).
    quick_connect: bool,
    /// Offer U.S. Robotics x2 as a V.90 or V.92 server (S70).
    x2: bool,
    /// K56flex (S71), experimental: offer it as a V.90 or V.92 server, and
    /// select it when calling a server that offers it.
    k56: bool,
    blank_seq: Option<u64>,
    last_row: Option<std::time::Instant>,
    /// When the call reached data, for how long it has been there.
    connected_at: Option<std::time::Instant>,
    /// The byte counts a few moments ago, for a rate: when, received, sent.
    marks: std::collections::VecDeque<(std::time::Instant, u64, u64)>,
    /// Lines still to be typed at the modem by `--type`, and when the next
    /// is due.
    script: std::collections::VecDeque<String>,
    script_due: Option<std::time::Instant>,
    /// What has come in from the line lately, for a script's `@until`, and
    /// how much of it an `@until` has already used.
    heard: Vec<u8>,
    heard_from: usize,
    /// Keys a script's `@type` or `@key` has still to press, and when the
    /// next is due.
    typing: std::collections::VecDeque<u8>,
    type_due: Option<std::time::Instant>,
    /// Whether the terminal's type is sized to the room it has.
    fit: bool,
    /// When the call first reached each step of the timeline, by the step's
    /// number; nought, on hook, is never timed.
    step_at: [Option<std::time::Instant>; 6],
    /// What was written out last, so that a frame which changed nothing does
    /// not rewrite the file sixty times a second.
    remembered: String,
    /// Dark, light, or as Windows is; and the one egui was last told.
    theme: theme::Choice,
    theme_set: Option<theme::Choice>,
    /// The Review tab: a recording of a call, read.
    review: crate::review::ReviewPane,
}

/// The line's figures as a person can read them.
///
/// Each frame's level, its largest sample and its spectrum are measurements
/// of an eighth of a second, and from one to the next they differ by a
/// decibel or two for no reason but that noise is noise. Printed as they
/// came, the level and the crest factor flickered, and the strongest
/// frequency of a signal that fills its band flat jumped from one end of
/// the band to the other, since which bin of a flat spectrum is a hair above
/// the rest is chance.
///
/// So the spectrum and the levels are averaged over about a second before
/// anything is read off them; a level that moves a long way at once is
/// taken at once, so that a call starting does not creep up the meter; and
/// the strongest frequency stays where it was unless another is clearly
/// stronger.
#[derive(Debug, Default)]
struct Calm {
    spectrum_db: Vec<f32>,
    level_db: f32,
    rms_db: f32,
    peak_db: f32,
    /// Where the strongest bin was last said to be.
    peak_hz: f64,
    hz_per_bin: f64,
    /// The receiver's signal to noise, averaged over five seconds, and how
    /// far it misses by, as the call card's bar shows them: averaged a
    /// little, so the bar does not flicker with each symbol.
    snr_db: Option<f32>,
    reception: Option<f64>,
}

impl Calm {
    /// Seconds a figure takes to come most of the way to a new value.
    const SECONDS: f32 = 1.0;

    /// The same for the call card's bar, which has to keep up with a call
    /// going bad: a small amount of averaging only.
    const BAR_SECONDS: f32 = 0.4;

    /// The same for the signal to noise that is shown as a number: a
    /// figure to read, which a line's own bumps move by a decibel or two
    /// several times a second. A change of more than [`Self::SNR_JUMP_DB`]
    /// is taken at once, so that a call that starts, trains again or goes
    /// bad does not take five seconds to say so.
    const SNR_SECONDS: f32 = 5.0;
    const SNR_JUMP_DB: f32 = 6.0;

    /// Take a frame in; what the averaged spectrum says of itself.
    fn update(&mut self, f: &Frame, dt: f32) -> Option<scopes::Measured> {
        let share = 1.0 - (-dt / Self::SECONDS).exp();
        // A different spectrum altogether, another rate or another span, is
        // not averaged with the last one.
        let fresh = self.spectrum_db.len() != f.spectrum_db.len() || self.hz_per_bin != f.hz_per_bin;
        let follow = |was: &mut f32, now: f32, fresh: bool| {
            // Ten decibels at once is a change and not noise.
            *was = if fresh || (now - *was).abs() > 10.0 { now } else { *was + (now - *was) * share };
        };
        follow(&mut self.level_db, f.rx_level_db, fresh);
        // A reading that comes or goes starts again from the new one.
        let bar = 1.0 - (-dt / Self::BAR_SECONDS).exp();
        let slow = 1.0 - (-dt / Self::SNR_SECONDS).exp();
        self.snr_db = match (self.snr_db, f.snr_db) {
            (Some(was), Some(now)) if now.is_finite() && was.is_finite() && (now - was).abs() <= Self::SNR_JUMP_DB => {
                Some(was + (now - was) * slow)
            }
            (_, now) => now,
        };
        self.reception = match (self.reception, f.reception) {
            (Some(was), Some(now)) if now.is_finite() && was.is_finite() => {
                Some(was + (now - was) * f64::from(bar))
            }
            (_, now) => now,
        };
        if let Some(wave) = scopes::wave(&f.waveform) {
            follow(&mut self.rms_db, wave.rms_db, fresh);
            follow(&mut self.peak_db, wave.peak_db, fresh);
        }
        if fresh {
            self.spectrum_db.clone_from(&f.spectrum_db);
            self.hz_per_bin = f.hz_per_bin;
            self.peak_hz = 0.0;
        } else {
            for (was, &now) in self.spectrum_db.iter_mut().zip(&f.spectrum_db) {
                *was = if (now - *was).abs() > 20.0 { now } else { *was + (now - *was) * share };
            }
        }
        let mut measured = scopes::measure(&self.spectrum_db, f.hz_per_bin, f.display_hz)?;
        // The strongest stays the strongest until another is a decibel and a
        // half above it.
        let held = (self.peak_hz / f.hz_per_bin).round() as usize;
        match self.spectrum_db.get(held) {
            Some(&db) if self.peak_hz > 0.0 && db > measured.peak_db - 1.5 && self.peak_hz <= f.display_hz => {
                measured.peak_hz = self.peak_hz;
                measured.peak_db = db;
            }
            _ => self.peak_hz = measured.peak_hz,
        }
        Some(measured)
    }
}

impl ScopeApp {
    pub fn new(
        rx: Subscriber,
        control: Arc<Control>,
        sink: Arc<AudioSink>,
        sample_rate: f64,
        source: Source,
    ) -> Self {
        let inputs = line::input_devices();
        let outputs = line::output_devices();
        // Two cables if there are two, and the right way round.
        //
        // One cable is a two-wire line: everything written to it comes back,
        // so a modem on one hears its own transmission at full strength. That
        // is a fine model of a telephone pair with two modems across it and
        // useless for reaching anything outside the machine, where what is
        // wanted is a hybrid and there is none. Two cables are the hybrid: the
        // far end's audio arrives on one and ours leaves on the other, and
        // neither modem ever hears itself.
        //
        // So A carries what the softphone plays, and B carries what this modem
        // says. Named first because a machine with A and B has usually got
        // them for this, and the plain names are what a single-cable
        // installation offers.
        let chosen_in = live::named(&inputs, live::LINE_IN).unwrap_or(0);
        let chosen_out = live::named(&outputs, live::LINE_OUT).unwrap_or(0);
        let mut app = Self {
            rx,
            control,
            frame: Frame::new(SCOPE_LEN, SPECTRUM_BINS, sample_rate),
            waterfall: Waterfall::new(WATERFALL_W, WATERFALL_H),
            after_echo_canceller: false,
            log: Vec::new(),
            last_seq: 0,
            frozen_seq: 0,
            follow_log: true,
            sink,
            monitor: None,
            devices: line::output_devices(),
            chosen_device: 0,
            audio_error: None,
            sample_rate,
            // A live console is a dumb terminal onto a modem that
            // answers for itself; a capture console has to pretend to
            // be one, so they open with different things to say.
            console: match source {
                Source::Live(_) => Console::live(),
                Source::Telnet(_) => Console::telnet(),
                Source::Capture => Console::new(),
            },
            host: Self::BOARDS[0].to_owned(),
            source,
            line_inputs: inputs,
            line_outputs: outputs,
            // A virtual cable is almost always the right answer, so it starts
            // selected where there is one.
            chosen_input: chosen_in,
            chosen_output: chosen_out,
            // Read once, here, because reading it means touching the disk and
            // a file that appears mid-session is a file somebody is still
            // editing. Reopening the window is the way to pick up a new
            // account, which is also when its password is most likely to be
            // right.
            sip_accounts: live::sip_accounts(),
            chosen_line: 0,
            easy_peer: String::new(),
            easy_port: 5060,
            easy_coding: live::EASY_CODINGS[0].0,
            easy_upnp: true,
            easy_shown: String::new(),
            // Filled by `load_accounts` below, out of the same file the names
            // above came from.
            sip_edit: Vec::new(),
            sip_chosen: 0,
            sip_open: false,
            sip_note: None,
            dial_open: false,
            dial_number: String::new(),
            dial_last: String::new(),
            dtmf_dial: false,
            dtmf_live: false,
            contacts: crate::contacts::load(),
            contact_edit: None,
            logins: crate::logins::load(),
            block_entry: String::new(),
            login_edit: None,
            call_noted: false,
            // Both filled by `recall` below, out of the settings file.
            sip_line: None,
            sip_restore: None,
            carrier: 1,
            modulation: Modulation::default(),
            v8bis: true,
            echo_canceller: (1, 45),
            varc_asks: (0, 0, 0),
            varc_bis: (0, false),
            advanced: false,
            advanced_was: false,
            protection: Protection::default(),
            protection_owed: false,
            protection_open: false,
            network_open: false,
            constellation_open: false,
            // For a picture taken with nobody at the mouse.
            dil_open: std::env::var_os("BINMODEM_DIL_OPEN").is_some(),
            about_open: false,
            setup_open: false,
            ping_repeatedly: false,
            carry_web: false,
            compress_headers: true,
            dialin: crate::dialin::Settings::default(),
            dialin_sent: None,
            fax: crate::faxwin::Fax::new(),
            fax_start: None,
            prompt: crate::callprompt::CallPrompt::default(),
            ringer: None,
            ring_opened_monitor: false,
            answer_as: None,
            transfer_open: false,
            line_was_open: false,
            selected_seen: None,
            send_path: String::new(),
            receive_dir: "downloads".to_owned(),
            tab: Tab::Terminal,
            font_size: 14.0,
            char_format: terminal::CharFormat::default(),
            flow: terminal::Flow::default(),
            held: Vec::new(),
            format_open: false,
            last_repaint: std::time::Instant::now(),
            hold: vec![-120.0; SPECTRUM_BINS],
            row_secs: 1.0 / 30.0,
            row_measured: 1.0 / 30.0,
            calm: Calm::default(),
            // `BINMODEM_PCM_VIEW=ladder` or `error` starts on that one.
            pcm_view: match std::env::var("BINMODEM_PCM_VIEW").as_deref() {
                Ok("ladder") => scopes::PcmView::Ladder,
                Ok("error") => scopes::PcmView::Error,
                _ => scopes::PcmView::Pairs,
            },
            sip_call_was_up: false,
            pcm_up: true,
            x2: false,
            k56: false,
            quick_connect: !matches!(
                std::env::var("BINMODEM_V92_QC").as_deref().map(str::trim),
                Ok("0" | "off" | "no" | "false")
            ),
            blank_seq: None,
            last_row: None,
            connected_at: None,
            marks: std::collections::VecDeque::new(),
            script: std::collections::VecDeque::new(),
            script_due: None,
            heard: Vec::new(),
            heard_from: 0,
            typing: std::collections::VecDeque::new(),
            type_due: None,
            fit: true,
            step_at: [None; 6],
            remembered: String::new(),
            theme: theme::Choice::default(),
            theme_set: None,
            review: crate::review::ReviewPane::default(),
        };
        // Before anything is drawn, so the first frame shows what the modem
        // will actually be set to rather than the defaults it never used.
        app.recall();
        // A capture is there to be looked at, and the scopes are what there
        // is to look at.
        if !app.source.is_line() {
            app.tab = Tab::Scopes;
        }
        app.load_accounts();
        app
    }

    /// Read the SIP account file into the window.
    ///
    /// Once, at start-up, for the same reason the names beside it are read
    /// once: reading means touching the disk, and a file that appears or
    /// changes mid-session is a file somebody is still editing.
    ///
    /// A file that will not parse leaves the list empty and says why in the
    /// parser's own words. Those name the line, which is the whole reason it
    /// refuses an unknown key rather than dropping it.
    fn load_accounts(&mut self) {
        match sip::Account::load_default() {
            Ok(accounts) => {
                self.sip_edit = accounts;
                self.refresh_account_names();
            }
            Err(why) => self.sip_note = Some(Err(why)),
        }
    }

    /// Put the names of the accounts back where the line row reads them.
    ///
    /// These used to be followed from one list to the other by name, because
    /// the row picked a line by its place in this one and an account added or
    /// taken out from under it left the box naming somebody else's. The row
    /// picks a kind of line now, and the only place a chosen account is kept
    /// is the one the credentials window edits -- so the two cannot fall out
    /// of step, and all that is left is keeping the choice inside the list.
    fn refresh_account_names(&mut self) {
        self.sip_accounts = self.sip_edit.iter().map(|a| a.name.clone()).collect();
        self.sip_chosen = self
            .sip_chosen
            .min(self.sip_edit.len().saturating_sub(1));
    }

    /// Carry out what the AT layer asked for.
    fn perform(&mut self, actions: Vec<at::Action>) {
        for action in actions {
            match action {
                at::Action::Dial(number) => {
                    // A dial here replays the capture: what this window is for
                    // is looking at a recording of a call, so the far end is
                    // the recording. Placing a real one is the `modem` crate's
                    // business and wants a line to place it down.
                    self.control.restart.store(true, Ordering::Relaxed);
                    self.control.running.store(true, Ordering::Relaxed);
                    self.console.connect("300");
                    self.console
                        .term
                        .feed_bytes(format!("[replaying capture for {number}]
").as_bytes());
                }
                at::Action::Answer => {
                    self.control.restart.store(true, Ordering::Relaxed);
                    self.control.running.store(true, Ordering::Relaxed);
                    self.console.connect("300");
                }
                at::Action::HangUp => {
                    self.control.running.store(false, Ordering::Relaxed);
                    if self.console.mode == Mode::Online {
                        self.console.disconnect(at::result::ResultCode::NoCarrier);
                    }
                }
                at::Action::ReturnOnline => self.console.resume_online(),
                // A recording cannot be put on hold (V.250 6.8.4, 6.8.6).
                at::Action::RequestHold | at::Action::HookFlash => self.console.refuse(),
                // Settings that apply to the next call rather than this one.
                // The interpreter has already recorded them; the scope has no
                // call of its own to apply them to, since what it is looking at
                // is a recording of somebody else's.
                at::Action::SelectServiceClass(_)
                | at::Action::SelectModulation(_)
                | at::Action::SelectErrorControl(_)
                | at::Action::SelectCompression(_)
                | at::Action::SelectV44(_)
                | at::Action::OffHook
                | at::Action::ResetProfile(_)
                | at::Action::FactoryDefaults(_) => {}
            }
        }
    }

    fn terminal_pane(&mut self, ui: &mut egui::Ui) {
        self.console.term.set_format(self.char_format);
        self.console.term.set_flow(self.flow);
        if !self.console.term.stopped() && !self.held.is_empty() {
            let held = std::mem::take(&mut self.held);
            self.type_into_terminal(&held);
        }
        let view = console::view(ui, &self.console.term, self.font_size);
        let response = view.response;
        if response.clicked() {
            response.request_focus();
        }
        // Ctrl and the right button: the menu of what the keyboard cannot
        // type. A right click without Ctrl stays the far end's, for a board
        // that reads the mouse.
        let ctrl = ui.input(|i| i.modifiers.ctrl);
        let open = if response.secondary_clicked() && ctrl {
            Some(egui::SetOpenCommand::Bool(true))
        } else if response.clicked() {
            Some(egui::SetOpenCommand::Bool(false))
        } else {
            None
        };
        let mut chosen: Option<Send> = None;
        egui::Popup::context_menu(&response).open_memory(open).show(|ui| {
            chosen = self.send_menu(ui);
        });
        if let Some(chosen) = chosen {
            response.request_focus();
            match chosen {
                Send::Bytes(bytes) => self.type_into_terminal(&bytes),
                Send::Break(ms) => match &self.source {
                    Source::Live(session) => session.send_break(ms),
                    Source::Telnet(session) => session.send_command(telnet::BRK),
                    Source::Capture => {}
                },
                Send::Telnet(command) => {
                    if let Source::Telnet(session) = &self.source {
                        session.send_command(command);
                    }
                }
            }
        }
        // Straight into the terminal, which knows which of these the far end
        // asked for and drops the rest. What it decides to report joins the
        // answerback in the same queue and goes out by the same route, so a
        // board hears about the mouse over a call exactly as it does over a
        // socket.
        for event in view.mouse {
            if ctrl && event.button == Some(terminal::Button::Right) {
                continue;
            }
            self.console.term.mouse(event);
        }
        if response.has_focus() {
            // Keep the keys a terminal needs instead of letting them move the
            // focus. egui spends the arrows and Tab on walking between widgets
            // and Escape on giving focus up, which are the right defaults for
            // a form and wrong for this: a board's menus are driven with the
            // arrows, and Escape is how half of them are left. Pressing either
            // put the cursor somewhere else in the window and sent nothing
            // down the line, so an arrow-key menu could not be used at all.
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                );
            });
            let typed = console::keys_to_bytes(ui);
            self.type_into_terminal(&typed);
        }
    }

    /// The Ctrl + right-click menu. Returns what was chosen, if anything.
    fn send_menu(&self, ui: &mut egui::Ui) -> Option<Send> {
        let mut chosen = None;
        let live = self.source.is_live();
        let telnet = self.source.is_telnet();
        ui.label(RichText::new("Send").strong());
        let can_break = live || telnet;
        let why = if telnet {
            "Telnet IAC BRK"
        } else {
            "On a V.42 call a BRK message, otherwise the line held at space"
        };
        if ui
            .add_enabled(can_break, egui::Button::new("Break (250 ms)"))
            .on_hover_text(why)
            .clicked()
        {
            chosen = Some(Send::Break(BREAK_MS));
        }
        if ui
            .add_enabled(can_break, egui::Button::new("Hard break (3.5 s)"))
            .on_hover_text(why)
            .clicked()
        {
            chosen = Some(Send::Break(HARD_BREAK_MS));
        }
        ui.separator();
        ui.menu_button("Control characters", |ui| {
            egui::ScrollArea::vertical().max_height(480.0).show(ui, |ui| {
                for (byte, caret, name, what) in console::CONTROL_CHARACTERS {
                    let label = format!("{caret:<3} {name:<4} {what}");
                    if ui.button(RichText::new(label).monospace()).clicked() {
                        chosen = Some(Send::Bytes(vec![byte]));
                    }
                }
            });
        });
        if telnet {
            ui.menu_button("Telnet commands", |ui| {
                for (command, label) in [
                    (telnet::IP, "IP   interrupt process"),
                    (telnet::AO, "AO   abort output"),
                    (telnet::AYT, "AYT  are you there"),
                    (telnet::EC, "EC   erase character"),
                    (telnet::EL, "EL   erase line"),
                    (telnet::NOP, "NOP  no operation"),
                ] {
                    if ui.button(RichText::new(label).monospace()).clicked() {
                        chosen = Some(Send::Telnet(command));
                    }
                }
            });
        }
        chosen
    }

    /// Bytes typed at the terminal, or chosen from its menu, to wherever they
    /// go.
    fn type_into_terminal(&mut self, typed: &[u8]) {
        // The far end said XOFF: hold it all until XON.
        let line = self.source.is_live() || self.source.is_telnet();
        if line && self.console.term.stopped() {
            self.held.extend_from_slice(typed);
            return;
        }
        {
            if !typed.is_empty() {
                // The parity of the character format, on everything that
                // goes down a line. A capture has no line.
                let typed: Vec<u8> = if self.source.is_live() || self.source.is_telnet() {
                    typed.iter().map(|&b| self.char_format.encode(b)).collect()
                } else {
                    typed.to_vec()
                };
                match &self.source {
                    // Straight to the modem, which has an AT interpreter of
                    // its own and will echo, answer, and decide for itself
                    // what is a command and what is data. Nothing is parsed
                    // on this side of the line.
                    Source::Live(_) => self.source.send(&typed),
                    Source::Telnet(session) => {
                        let session = std::sync::Arc::clone(session);
                        session.type_bytes(&typed);
                        // RFC 857: until the far end says it will echo, this
                        // end has to, or typing goes into a screen that never
                        // changes. Boards almost always do, so this is the
                        // path taken for the first moment of a connection and
                        // then not again -- but that moment is the login
                        // prompt, and a login prompt that swallows what is
                        // typed at it looks exactly like a dead connection.
                        if !session.state().echo {
                            for &b in &typed {
                                // A bare return leaves the cursor on the same
                                // line, so echoing one verbatim would draw
                                // every line of typing over the last.
                                if b == b'\r' {
                                    self.console.term.feed_bytes(b"\r\n");
                                } else {
                                    self.console.term.feed(b);
                                }
                            }
                        }
                    }
                    Source::Capture => {
                        let actions = self.console.typed(&typed);
                        self.perform(actions);
                    }
                }
            }
        }
    }

    /// Start or stop monitoring on the selected device.
    fn set_listening(&mut self, on: bool) {
        self.audio_error = None;
        if !on {
            // Dropping the stream stops it; clearing the sink discards audio
            // queued but never played.
            self.monitor = None;
            self.sink.set_enabled(false);
            return;
        }
        let device = self.devices.get(self.chosen_device).map(String::as_str);
        // Enable before opening, so the callback finds samples waiting rather
        // than starting on an empty buffer.
        self.sink.set_enabled(true);
        match line::listen(self.sink.clone(), device, self.sample_rate) {
            Ok(monitor) => self.monitor = Some(monitor),
            Err(e) => {
                self.sink.set_enabled(false);
                self.audio_error = Some(e);
            }
        }
    }

    /// Rows of the modulation list that show at one time in the AT+MS window.
    const CARRIER_ROWS: f32 = 10.0;

    /// The most height a window of settings can have and still be all on
    /// the screen: the program's own window, less a title bar and a margin.
    /// Past this the window scrolls.
    fn window_room(ctx: &egui::Context) -> f32 {
        (ctx.content_rect().height() - 72.0).max(200.0)
    }

    /// Modulations the modem will accept, in the order the box shows them.
    ///
    /// Positions are what the rate lists, the ceilings and the default go by,
    /// so a new one goes on the end rather than where it might read best.
    const CARRIERS: [(&'static str, &'static str); 25] = [
        ("B103", "Bell 103 - 300 bit/s"),
        ("V22B", "V.22bis - 1200 or 2400"),
        ("V32", "V.32 - 4800 or 9600"),
        ("V32B", "V.32bis - 4800 to 14400"),
        (
            "V34",
            "V.34 - up to 33600, the rate settled from what the line measures. A far end without V.34 gets V.32bis",
        ),
        (
            "V90",
            "V.90 - up to 56000 from an ISP's server and 33600 back. A far end that is no V.90 server gets V.34",
        ),
        ("V21", "V.21 - 300 bit/s, Bell 103's counterpart outside North America"),
        (
            "V92",
            "V.92 - V.90's 56000 with V.92's own start-up. A server that is no V.92 server gets V.90",
        ),
        (
            "VARC",
            "V.ARC - our own, for a sound card wired to another of these, or a SIP call in any coding. The call starts with V.8, and a far end with no V.ARC gets an ordinary call. Hundreds of carriers, each loaded for what the line measures. On one pair of wires each end takes its own echo out; the call finds that out for itself",
        ),
        ("VARCQ", "V.ARC/QAM - the same line with one carrier, at a third of the sample rate in baud"),
        (
            "VARCP",
            "V.ARC/PCM - the same line with levels at baseband, at two-thirds of the sample rate in baud. On a call in G.711 the levels are the codec's own, one in each sample, as V.90 has them: up to 53 312 bit/s. A call that will not carry that goes back to 5333 baud",
        ),
        (
            "B212",
            "Bell 212A - 1200 bit/s, V.22's DPSK with Bell's own handshake. A far end that is a Bell 103 gets 300",
        ),
        (
            "B202",
            "Bell 202 - 1200 bit/s FSK on one band, half duplex: the two ends take turns. No error control",
        ),
        (
            "HST",
            "HST - USRobotics' own: 14400 one way and 450 the other, the two swapping ends as the traffic does, with MNP over both. Only another HST modem answers it",
        ),
        (
            "HST96",
            "HST 9600 - the first Courier HST, of 1986: 9600 one way and 300 the other, with the channels swapping as the traffic does. Only another HST modem answers it",
        ),
        (
            "V33",
            "V.33 - 14400 or 12000 on a four-wire leased line: one pair of wires each way, no dialling, no answer tone and no echo canceller. For two sound cards wired out to in, or another V.33 modem on a leased circuit",
        ),
        (
            "V23C",
            "V.23 - 1200 bit/s one way and 75 back, as Prestel and Minitel: the end that calls receives 1200. No error control",
        ),
        (
            "V23S",
            "V.23 half duplex - 1200 bit/s FSK both ways, one end at a time. No error control",
        ),
        (
            "V26",
            "V.26 - 2400 bit/s four-phase DPSK both ways, alternative A. For four wires or a cable: it does not cancel echo",
        ),
        (
            "V26ALTB",
            "V.26 alternative B - the same, with each phase change an eighth of a turn more",
        ),
        (
            "V26B",
            "V.26 bis - 2400 or 1200 bit/s DPSK, half duplex: the two ends take turns. No error control",
        ),
        (
            "V26T",
            "V.26 ter - 2400 or 1200 bit/s DPSK both ways at once on two wires, each end cancelling its own echo",
        ),
        (
            "X2",
            "x2 - U.S. Robotics' own 56k of 1997, from before V.90: up to 56000 down and V.34 up. Calling, this end dials as an x2 client; answering, it serves x2. A far end without x2 gets V.34. Mu-law lines only",
        ),
        (
            "K56",
            "K56flex - Rockwell's and Lucent's own 56k of 1997, from before V.90: up to 56000 down and V.34 up. Experimental. Calling, this end selects K56flex when the server offers it, as Netstalgia Online does; answering, it offers K56flex. A far end without K56flex gets V.34. Mu-law lines only",
        ),
        (
            "V32T",
            "V.32terbo - AT&T's V.32bis with 16800 and 19200 added, from 1993. A far end without it gets V.32bis",
        ),
    ];

    /// Boards to start from, because a text box on its own is a box nobody
    /// can type an answer into.
    ///
    /// These rot. Boards move, change port and close, and none of that is
    /// worth pinning a build to -- which is why the box beside them is
    /// editable and is the real interface. The first is Synchronet's own
    /// board, which is as close to a reference target as this has: it is run
    /// by the author of the software a great many of the surviving boards run
    /// on, and it answers with a great deal of ANSI.
    const BOARDS: [&'static str; 5] = [
        "vert.synchro.net",
        "blackflag.acid.org",
        "xibalba.l33t.codes:44510",
        "bbs.fozztexx.com",
        "heatwavebbs.com",
    ];

    /// Choosing a board, and connecting to it.
    fn net_controls(&mut self, ui: &mut egui::Ui) {
        let Source::Telnet(session) = &self.source else { return };
        let session = Arc::clone(session);
        let state = session.state();
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("host").monospace().color(dim));
            let editable = !state.connected;
            let entry = ui.add_enabled(
                editable,
                egui::TextEdit::singleline(&mut self.host)
                    .desired_width(230.0)
                    .hint_text("host or host:port"),
            );
            // Enter connects, because a box you have just typed an address
            // into and then have to go and find a button for is a box that
            // gets typed into twice.
            let entered = editable
                && entry.lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter));

            egui::ComboBox::from_id_salt("boards")
                .selected_text("...")
                .width(34.0)
                .show_ui(ui, |ui| {
                    for board in Self::BOARDS {
                        if ui.selectable_label(self.host == board, board).clicked() {
                            self.host = board.to_owned();
                        }
                    }
                });

            if state.connected {
                if ui.button("Disconnect").clicked() {
                    session.disconnect();
                }
            } else if (ui.button("Connect").clicked() || entered)
                && !self.host.trim().is_empty()
            {
                // A board draws its opening screen over whatever was there,
                // so start it on a clean one rather than on the last one.
                self.console.term.reset();
                self.console.term.clear_scrollback();
                session.connect(&self.host);
            }

            ui.separator();
            if state.connected {
                ui.label(
                    RichText::new(format!("connected to {}", state.peer))
                        .monospace()
                        .color(theme::ink(Color32::from_rgb(90, 220, 130))),
                );
                // The two options that decide whether anything looks right.
                // Without eight-bit data the art loses its top bits and every
                // box is drawn out of question marks; without the far end
                // echoing, nothing typed appears at all.
                let flag = |on: bool, yes: &str, no: &str| {
                    if on {
                        RichText::new(yes.to_owned()).monospace().color(dim)
                    } else {
                        RichText::new(no.to_owned())
                            .monospace()
                            .color(theme::ink(Color32::from_rgb(240, 180, 90)))
                    }
                };
                ui.label(flag(state.binary, "8-bit", "7-bit!"));
                ui.label(flag(state.echo, "remote echo", "local echo"));
            } else if let Some(e) = &state.error {
                ui.label(RichText::new(e).monospace().color(theme::ink(Color32::from_rgb(240, 120, 120))));
            } else {
                ui.label(RichText::new("not connected").monospace().color(dim));
            }

            ui.separator();
            // The whole reason this mode exists: what arrived, beside what it
            // drew. Off by default because an opening screen is thousands of
            // bytes and would bury every notice in the transcript.
            let mut logging = session.logging();
            if ui
                .checkbox(&mut logging, "log bytes")
                .on_hover_text("put everything the board sends in the transcript as well")
                .changed()
            {
                session.set_logging(logging);
            }
            self.font_controls(ui);
        });
    }

    /// Choosing the line, and driving the call on it.
    ///
    /// The buttons do nothing the keyboard could not: each one types the
    /// command it is named after. That is not a shortcut taken, it is the only
    /// honest way to build them — the modem has one interface, and a button
    /// that reached past it into the state machine would be able to ask for
    /// things a terminal could not, and would drift from what the terminal
    /// sees the moment either changed.
    fn line_controls(&mut self, ui: &mut egui::Ui) {
        let Source::Live(session) = &self.source else { return };
        let session = Arc::clone(session);
        let state = session.state();

        // The line the last run had open, put back into the gap where there
        // is one. Here because this is where the line is dealt with, and
        // because the line row below has to follow whatever comes of it.
        self.restore_line(&session, &state);

        // Follow the line rather than the boxes. A line opened from the
        // command line was never chosen here, and a box showing something
        // other than what is open is a box that will reopen the wrong device
        // the moment anything else on this row is touched.
        if state.open {
            match &state.sip {
                // A call rather than a pair of devices: follow which account
                // it is on, for the same reason -- and the account belongs to
                // the dialler's picker now, not to the box.
                Some(progress) if progress.account.starts_with(live::EASY_SIP) => {
                    self.chosen_line = 2;
                    // A line this row did not open -- one named on the
                    // command line, or restored -- is what its boxes say
                    // from then on, or the row would reopen it as whatever
                    // they happened to hold.
                    if self.easy_shown != progress.account {
                        if let Some((peer, port)) = live::easy_sip_parts(&progress.account) {
                            self.easy_peer = peer;
                            self.easy_port = port;
                            self.easy_coding = live::easy_sip_coding(&progress.account);
                            self.easy_upnp = live::easy_sip_upnp(&progress.account);
                        }
                        self.easy_shown.clone_from(&progress.account);
                    }
                }
                Some(progress) => {
                    self.chosen_line = 1;
                    if let Some(i) = self
                        .sip_edit
                        .iter()
                        .position(|a| a.name == progress.account)
                    {
                        self.sip_chosen = i;
                    }
                }
                None => {
                    self.chosen_line = 0;
                    if let Some(i) = self.line_inputs.iter().position(|n| *n == state.input) {
                        self.chosen_input = i;
                    }
                    if let Some(i) = self.line_outputs.iter().position(|n| *n == state.output) {
                        self.chosen_output = i;
                    }
                }
            }
        }

        // A line that has just opened gets told everything, once. Otherwise
        // what the window shows and what the modem is running are two
        // different things that happen to have started the same, and they
        // drift the moment anything is typed at the terminal.
        if state.open && !self.line_was_open {
            self.assert_settings(&session);
        }
        // What the network window changed, once there is no call for the
        // commands to go down instead.
        if self.protection_owed && state.open && self.frame.state == telemetry::CallState::Idle {
            self.protection_owed = false;
            for line in self.protection.commands() {
                session.type_bytes(format!("{line}\r").as_bytes());
            }
        }
        // And after that the window follows the modem. `AT+MS=V34` typed at
        // the terminal changes what the next call is, and a mode box still
        // showing the old one is the drift the paragraph above is about.
        // Only on a line that was already open: what a modem holds before the
        // window has told it anything is a default, not somebody's choice.
        if state.open
            && self.line_was_open
            && let Some(now) = &state.selected
            && let Some((carrier, modulation)) =
                follow(self.selected_seen.as_ref(), now, self.carrier, self.modulation)
        {
            self.carrier = carrier;
            self.modulation = modulation;
        }
        self.selected_seen.clone_from(&state.selected);
        self.line_was_open = state.open;

        self.masthead(ui, Some(&state));
        // No line, or a line with something wrong with it, and this row is
        // where both are dealt with: hiding it then would hide the way out.
        let show_setup = self.setup_open || !state.open || state.error.is_some();
        if show_setup {
        ui.horizontal_wrapped(|ui| {
            let dim = theme::ink(Color32::from_rgb(140, 150, 165));
            ui.label(RichText::new("line").monospace().color(dim));

            // Which kind of line. A sound card is two devices that between
            // them make a two-wire pair; SIP is a call placed directly, with
            // no cable and no softphone in the path -- which is the only way
            // the far end's G.711 codewords reach the modem as they were
            // sent.
            let line_before = self.chosen_line;
            egui::ComboBox::from_id_salt("line-kind")
                .width(150.0)
                .selected_text(["sound card", "SIP", "EasySip"][self.chosen_line.min(2)])
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.chosen_line, 0, "sound card")
                        .on_hover_text("Two audio devices as one two-wire line");
                    ui.selectable_value(&mut self.chosen_line, 1, "SIP").on_hover_text(
                        "Place the call from this machine, with no softphone in the \
                         path. Which account, and its credentials, are \
                         in the dialler",
                    );
                    ui.selectable_value(&mut self.chosen_line, 2, "EasySip").on_hover_text(
                        "A call straight to another BinModem: type its address and \
                         that is all. No account, no registrar, no password. Linear \
                         samples are offered first unless a coding is chosen",
                    );
                });
            let easy = self.chosen_line == 2;
            let on_sip = self.chosen_line == 1 || easy;
            if easy {
                ui.label(RichText::new("far end").monospace().color(dim));
                ui.add(egui::TextEdit::singleline(&mut self.easy_peer).desired_width(170.0).hint_text("192.168.1.20"))
                    .on_hover_text(
                        "The other BinModem's address, as it is reached from here: an IP \
                         address or a name, with :port after it if it does not listen on 5060",
                    );
                ui.label(RichText::new("my port").monospace().color(dim));
                ui.add(egui::DragValue::new(&mut self.easy_port).range(1024..=65535)).on_hover_text(
                    "The port this end hears calls on, which is what the far end puts \
                     after your address if it is not 5060. Two on one machine want two \
                     different ones",
                );
            }
            if easy {
                ui.label(RichText::new("coding").monospace().color(dim));
                egui::ComboBox::from_id_salt("easysip coding")
                    .width(150.0)
                    .selected_text(live::EASY_CODINGS.iter().find(|c| c.0 == self.easy_coding).map_or("", |c| c.1))
                    .show_ui(ui, |ui| {
                        for (token, said) in live::EASY_CODINGS {
                            ui.selectable_value(&mut self.easy_coding, token, said);
                        }
                    })
                    .response
                    .on_hover_text(
                        "What the call is carried in. Linear PCM arrives exactly as sent, \
                         which V.ARC/L16 needs; G.711 is what a telephone network carries, \
                         for the ordinary modes as they would be on a real call, and every \
                         V.ARC mode runs in it at 8 kHz. The \
                         caller's choice is the one tried first; a far end that chose a \
                         different linear rate gets G.711",
                    );
            }
            if easy {
                ui.checkbox(&mut self.easy_upnp, "UPnP").on_hover_text(
                    "Ask the router to forward this end's two ports and to say what its \
                     outside address is, so that a far end across the internet can call \
                     this one and be heard by it. Each end gives the other its router's \
                     outside address, which the transcript says when the line opens. The \
                     ports are closed again when the line is. Not used when the far end \
                     is on this network or this machine",
                );
            }
            let easy_name = live::easy_sip_name(&self.easy_peer, self.easy_port, self.easy_coding, self.easy_upnp);
            // Whose call it would be, beside the box rather than in it: an
            // account is not a kind of line. But a row that says nothing
            // about it leaves somebody with two accounts no way of telling
            // which one Open would use.
            if on_sip && !easy {
                let whose = self
                    .sip_edit
                    .get(self.sip_chosen)
                    .map_or("no accounts", |a| a.name.as_str());
                ui.label(RichText::new(whose).monospace().color(dim)).on_hover_text(
                    "The account the dialler is showing. Change it there, under \
                     Credentials",
                );
            }

            let before = (self.chosen_input, self.chosen_output);
            if !on_sip {
            egui::ComboBox::from_id_salt("line-input")
                .width(230.0)
                .selected_text(
                    self.line_inputs
                        .get(self.chosen_input)
                        .map(String::as_str)
                        .unwrap_or("no input devices"),
                )
                .show_ui(ui, |ui| {
                    for (i, name) in self.line_inputs.iter().enumerate() {
                        ui.selectable_value(&mut self.chosen_input, i, name);
                    }
                });
            egui::ComboBox::from_id_salt("line-output")
                .width(230.0)
                .selected_text(
                    self.line_outputs
                        .get(self.chosen_output)
                        .map(String::as_str)
                        .unwrap_or("no output devices"),
                )
                .show_ui(ui, |ui| {
                    for (i, name) in self.line_outputs.iter().enumerate() {
                        ui.selectable_value(&mut self.chosen_output, i, name);
                    }
                });
            }

            let picked = (self.chosen_input, self.chosen_output);
            let have_both =
                !self.line_inputs.is_empty() && !self.line_outputs.is_empty();
            // Changing a device while the line is open moves the call onto the
            // new one, which is what picking it means. Changing the kind of
            // line does the same, and is the one case where what is open is
            // put down first: a call and a sound card cannot both be the
            // line.
            let moved = picked != before || self.chosen_line != line_before;
            if moved && state.open {
                if easy {
                    session.open_sip(&easy_name);
                } else if on_sip {
                    if let Some(account) = self.sip_edit.get(self.sip_chosen) {
                        session.open_sip(&account.name);
                    }
                } else if have_both {
                    session.open(
                        &self.line_inputs[self.chosen_input],
                        &self.line_outputs[self.chosen_output],
                    );
                }
            }

            if state.open {
                if ui.button("Close").on_hover_text("Put the line down").clicked() {
                    session.close();
                }
            } else if ui
                .add_enabled(
                    if easy {
                        !self.easy_peer.trim().is_empty()
                    } else if on_sip {
                        self.sip_chosen < self.sip_edit.len()
                    } else {
                        have_both
                    },
                    egui::Button::new("Open"),
                )
                .on_hover_text(if easy {
                    "Listen for the far end's call, and wait for ATD to place one"
                } else if on_sip {
                    "Register the dialler's account and wait for ATD"
                } else {
                    "Open these two devices as one two-wire line"
                })
                .on_disabled_hover_text(if easy {
                    "Type the far end's address first"
                } else if on_sip {
                    "There are no accounts. Open the dialler, then Credentials, and \
                     add one"
                } else {
                    "There is no pair of devices to open"
                })
                .clicked()
            {
                if easy {
                    session.open_sip(&easy_name);
                } else if on_sip {
                    if let Some(account) = self.sip_edit.get(self.sip_chosen) {
                        session.open_sip(&account.name);
                    }
                } else {
                    session.open(
                        &self.line_inputs[self.chosen_input],
                        &self.line_outputs[self.chosen_output],
                    );
                }
            }
            // An EasySip line that is open follows what is typed, once
            // typing has stopped: Enter, or the box losing the cursor.
            if easy
                && state.open
                && state.sip.as_ref().is_some_and(|progress| progress.account != easy_name)
                && !ui.ctx().egui_wants_keyboard_input()
            {
                session.open_sip(&easy_name);
            }

            if state.open {
                match &state.sip {
                    // A call says what it is doing, because none of it is
                    // visible anywhere else: whether the trunk believes who
                    // we are, where the call has got to, and what the far end
                    // is actually sending. A modem that will not train on a
                    // line that is not registered is not a modem fault.
                    Some(progress) => {
                        let good = theme::ink(Color32::from_rgb(120, 200, 130));
                        let bad = theme::ink(Color32::from_rgb(235, 100, 90));
                        // EasySip has nobody to register with, and that is
                        // not a fault to be shown in red.
                        let direct = progress.account.starts_with(live::EASY_SIP);
                        ui.label(
                            RichText::new(if direct {
                                "direct"
                            } else if progress.registered {
                                "registered"
                            } else {
                                "not registered"
                            })
                            .monospace()
                            .color(if progress.registered || direct { good } else { bad }),
                        )
                        .on_hover_text(match &progress.public {
                            Some(address) => format!(
                                "The trunk sees this machine at {address}; renewing in {} s",
                                progress.registration_left
                            ),
                            None => "The trunk has not said what address it sees us at".to_owned(),
                        });
                        let call = match (&progress.peer, &progress.law) {
                            (Some(peer), Some(law)) => {
                                format!("{} with {peer} in {law}", progress.call)
                            }
                            (Some(peer), None) => format!("{} {peer}", progress.call),
                            _ => progress.call.clone(),
                        };
                        ui.label(RichText::new(call).monospace().color(dim))
                            .on_hover_text(format!(
                                "{} packets in, {} out",
                                progress.packets_received, progress.packets_sent
                            ));
                        // The number that decides whose fault a failed call
                        // was. Silence handed to the modem is a hole in the
                        // line that nothing above can tell from noise.
                        if progress.concealed > 0 || progress.lost > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "{} lost, {:.0} ms of silence",
                                    progress.lost,
                                    progress.concealed as f64 / 8.0
                                ))
                                .monospace()
                                .color(bad),
                            )
                            .on_hover_text(
                                "Packets the network did not deliver, and the silence handed to the modem in their place. A call that failed with none of this failed in the modem",
                            );
                        }
                        if let Some(error) = &progress.last_error {
                            ui.label(RichText::new(error).monospace().color(bad));
                        }
                    }
                    None => {
                        ui.label(
                            RichText::new(format!(
                                "{} / {} Hz",
                                state.input_rate, state.output_rate
                            ))
                            .monospace()
                            .color(dim),
                        );
                    }
                }
                // The gaps that cut into something. On a SIP line most
                // underruns happen before the far end's audio has come
                // through the jitter buffer, when the modem has not been
                // stepped and has nothing to say -- silence into a gap that
                // was already silent. Counting those in red made the first
                // live call over this crate look like it had transmitted 760
                // ms of holes when almost none of it cut into anything.
                let (gaps, of_total) = match &state.sip {
                    Some(progress) => (progress.underruns_mid_call, Some(progress.underruns)),
                    None => (state.underruns, None),
                };
                if gaps > 0 {
                    ui.label(
                        RichText::new(format!("{gaps} gaps sent"))
                            .monospace()
                            .color(theme::ink(Color32::from_rgb(235, 100, 90))),
                    )
                    .on_hover_text(match of_total {
                        Some(total) => format!(
                            "Times the line had nothing to send and sent silence into audio \
                             the modem was producing. The far end hears a dropout. {total} \
                             packets of silence were sent in all, the rest before the modem \
                             had anything to say",
                        ),
                        None => "Times the line had nothing to send and sent silence. The far \
                                 end hears a dropout"
                            .to_owned(),
                    });
                }
                if state.framing_errors > 0 {
                    ui.label(
                        RichText::new(format!(
                            "{} bad frames ({:.0}/s)",
                            state.framing_errors, state.framing_errors_per_second
                        ))
                        .monospace()
                        .color(theme::ink(Color32::from_rgb(230, 180, 90))),
                    )
                    .on_hover_text(
                        "Characters whose stop bit was in the wrong place. A few a second is noise on the line; dozens at once with quiet in between is a network dropping packets, which only error control hides",
                    );
                }
                if state.dropped > 0 {
                    // Not a warning to be dismissed. Timing recovery cannot
                    // know a sample went missing and reads the gap as the
                    // clock having moved.
                    ui.label(
                        RichText::new(format!("{} samples lost", state.dropped))
                            .monospace()
                            .color(theme::ink(Color32::from_rgb(235, 100, 90))),
                    );
                }
            }
            if let Some(err) = &state.error {
                ui.label(RichText::new(err).color(theme::ink(Color32::from_rgb(235, 100, 90))));
            }
            if let Some(path) = &state.recorded_to {
                ui.label(
                    RichText::new(path)
                        .monospace()
                        .color(theme::ink(Color32::from_rgb(120, 200, 150))),
                );
            }

            // Transmit level. On a real line this is not decoration: too low
            // and the far end cannot hear the modem over what the network
            // adds, too high and something in between clips or pulls its gain
            // control down over the whole call. In decibels because that is
            // how line levels are talked about everywhere else.
            let mut db = 20.0 * session.drive().max(1.0e-4).log10();
            if ui
                .add(
                    egui::Slider::new(&mut db, -30.0..=0.0)
                        .text("drive")
                        .suffix(" dB"),
                )
                .on_hover_text("How hard to drive the line, relative to what the modem hands over")
                .changed()
            {
                session.set_drive(10.0f32.powf(db / 20.0));
            }
            if state.open {
                // The number the slider is for. Above about a decibel down
                // the peaks are into the top of the scale and anything
                // digital between here and the far end will flatten them.
                let peak_db = 20.0 * state.tx_peak.max(1.0e-4).log10();
                let hot = state.tx_peak > 0.89;
                ui.label(
                    RichText::new(format!("peak {peak_db:>5.1} dBFS"))
                        .monospace()
                        .color(if hot {
                            theme::ink(Color32::from_rgb(235, 100, 90))
                        } else {
                            theme::ink(Color32::from_rgb(140, 150, 165))
                        }),
                )
                .on_hover_text(
                    "Loudest sample going out. Frequency shift keying sits at its \
                     peak permanently; a shaped constellation goes nearly three \
                     times above its own average, so the same drive is not the \
                     same peak",
                );

                // The comparison, which is the thing the slider is really for.
                // A transmit level is neither right nor wrong on its own; it
                // is right or wrong against what is arriving.
                if state.rx_rms > 1.0e-4 && state.tx_rms > 1.0e-4 {
                    let over = 20.0 * (state.tx_rms / state.rx_rms).log10();
                    // Wrong in either direction, and it was only ever flagged
                    // in one. Twenty decibels under the far end is as broken as
                    // six over it and looks like nothing at all on a meter: the
                    // handshake still happens, because the parts of it that are
                    // tones survive anything, and then the far end spends eight
                    // seconds deciding whether it can hear an 1800 Hz carrier
                    // that is barely above its own noise floor. One call went
                    // out at 20 dB down and this sat there in grey.
                    let wrong = over > 6.0 || over < -10.0;
                    ui.label(
                        RichText::new(format!("{over:+5.1} dB vs far end"))
                            .monospace()
                            .color(if wrong {
                                theme::ink(Color32::from_rgb(235, 100, 90))
                            } else {
                                theme::ink(Color32::from_rgb(140, 150, 165))
                            }),
                    )
                    .on_hover_text(
                        "How this modem's level compares with the one it is \
                         talking to, which is the thing the slider is for -- a \
                         transmit level is neither right nor wrong on its own. \
                         Well above zero and something in the path is being \
                         driven past what it can carry cleanly, which does not \
                         sound like silence at the far end, it sounds like a far \
                         end that answers the robust parts of a handshake and none \
                         of the delicate ones. Well below zero and the far end is \
                         reading a signal near its own noise floor, with the same \
                         result. V.21 at 300 bit/s survives either; a \
                         hundred-and-twenty-eight-point constellation survives \
                         neither",
                    );
                }
            }
        });

        self.monitor_row(ui);
        }

        ui.add_space(4.0);
        self.faceplate(ui);
        ui.add_space(6.0);

        let online = self.frame.state == telemetry::CallState::Connected;
        let on_hook = self.frame.state == telemetry::CallState::Idle;
        // A call on a line made of packets can outlive the modem being on
        // hook -- the modem hangs up, the trunk does not hear about it,
        // and the call goes on. Force hang up is the way out of that, so
        // it must not be greyed out by the very condition it exists to
        // rescue.
        let call_up = state.sip.as_ref().is_some_and(|p| p.media);
        // A call over SIP that has ended sends nothing more, not even
        // silence, so the scopes would go on showing its last moment for as
        // long as the window stayed open.
        if self.sip_call_was_up && !call_up {
            self.clear_scopes();
        }
        self.sip_call_was_up = call_up;

        // The keys a call is made with. In fax class (+FCLASS=1) the same
        // keys make fax calls, so the row says so: an amber edge round it,
        // and the keys named for what they now do.
        let fax_class = self.frame.fax_class;
        let edge = if fax_class { FAX_CLASS } else { Color32::TRANSPARENT };
        egui::Frame::new()
            .stroke(egui::Stroke::new(2.0, edge))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::symmetric(6, 5))
            .show(ui, |ui| {
        ui.horizontal(|ui| {
            if ui
                .add(face_key("Dial").selected(self.dial_open))
                .on_hover_text(
                    "The keypad, and the trunk the call goes out over: a number \
                     to dial, whether the account is registered, and the \
                     credentials behind it",
                )
                .clicked()
            {
                self.dial_open = !self.dial_open;
            }
            if fax_class {
                if ui
                    .add_enabled(on_hook, face_key("Send fax"))
                    .on_hover_text(
                        "ATD in fax class - send the Fax tab's pages to the dialler's \
                         number. The Modem key on the right makes this Originate again",
                    )
                    .clicked()
                {
                    self.fax_start = Some(crate::faxwin::Start::Dial(self.dial_number.trim().to_owned()));
                    self.tab = Tab::Fax;
                }
                if ui
                    .add_enabled(on_hook, face_key("Wait for a fax"))
                    .on_hover_text(
                        "ATA in fax class - answer with the 2100 Hz tone and keep whatever \
                         arrives. The Modem key on the right makes this Answer again",
                    )
                    .clicked()
                {
                    self.fax_start = Some(crate::faxwin::Start::Answer);
                    self.tab = Tab::Fax;
                }
            } else {
                if ui
                    .add_enabled(on_hook, face_key("Originate"))
                    .on_hover_text(
                        "ATD - be the calling modem. The softphone places the call; \
                         this only decides which end of it this is",
                    )
                    .clicked()
                {
                    session.type_bytes(b"ATD\r");
                }
                if ui
                    .add_enabled(on_hook, face_key("Answer"))
                    .on_hover_text("ATA - be the answering modem, and go first")
                    .clicked()
                {
                    session.type_bytes(b"ATA\r");
                }
            }
            // Two steps out of data state, and the key says which one it is
            // on. A modem in data state is not listening for commands at all:
            // the escape has to come first, and it wants a second of quiet
            // either side, so this is deliberately two presses and not one.
            if online {
                if ui
                    .add(face_key("Escape"))
                    .on_hover_text(
                        "+++ - back to command state without dropping the call. \
                         Wants a second of quiet either side, so give it a moment",
                    )
                    .clicked()
                {
                    session.type_bytes(b"+++");
                }
            } else if ui
                .add_enabled(!on_hook, face_key("Hang up").fill(HANG_UP))
                .on_hover_text("ATH - put the line down")
                .clicked()
            {
                if fax_class {
                    // A fax call does not read the command line: the line
                    // thread puts it down, as the Fax tab's Stop does.
                    self.fax_start = Some(crate::faxwin::Start::HangUp);
                } else {
                    session.type_bytes(b"ATH\r");
                }
            }

            // Which modulation, and the three things that are on or off: one
            // box where there were two rows.
            let mode = Self::MODES
                .iter()
                .find(|(carrier, _)| self.carrier == *carrier)
                .map_or(Self::CARRIERS[self.carrier].0, |(_, label)| label);
            // A fax settles its own modulation, in V.8 and the DIS: the box
            // has nothing to choose while the modem is one.
            let mode = if fax_class { "fax" } else { mode };
            ui.add_enabled_ui(!fax_class, |ui| {
                ui.spacing_mut().interact_size.y = FACE_KEY.y;
                egui::ComboBox::from_id_salt("mode")
                    .width(220.0)
                    .height(460.0)
                    .selected_text(RichText::new(format!("mode  {mode}")).monospace())
                    // Three of the things in it are ticked rather than
                    // chosen, and a box that shut on every tick would have to
                    // be opened three times.
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show_ui(ui, |ui| self.call_settings(ui))
                    .response
                    .on_hover_text(
                        "The modulation to offer, and whether to negotiate, \
                         correct errors and compress",
                    );
            });

            // What the modem is: a modem or a fax (V.250 6.1.10, +FCLASS).
            // At the right-hand end of the row, large, and following the
            // class whoever set it -- these keys, the Fax tab, or the
            // command typed at the terminal. Not while a call is up: the
            // class decides what a call is, and that one has been decided.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let fax = egui::Button::new(RichText::new("Fax").size(17.0).strong().color(if fax_class {
                    Color32::from_rgb(40, 26, 4)
                } else {
                    theme::DIM
                }))
                .min_size(CLASS_KEY)
                .corner_radius(egui::CornerRadius { nw: 0, sw: 0, ne: 6, se: 6 })
                .fill(if fax_class { FAX_CLASS } else { PLATE });
                if ui
                    .add_enabled(on_hook || fax_class, fax)
                    .on_hover_text(
                        "AT+FCLASS=1 - the modem is a fax. Send fax and Wait for a fax make \
                         fax calls, and the Fax tab opens",
                    )
                    .clicked()
                {
                    if on_hook && !fax_class {
                        session.type_bytes(b"AT+FCLASS=1\r");
                    }
                    self.tab = Tab::Fax;
                }
                let modem = egui::Button::new(RichText::new("Modem").size(17.0).strong().color(if fax_class {
                    theme::DIM
                } else {
                    Color32::from_rgb(8, 30, 14)
                }))
                .min_size(CLASS_KEY)
                .corner_radius(egui::CornerRadius { nw: 6, sw: 6, ne: 0, se: 0 })
                .fill(if fax_class { PLATE } else { theme::GOOD });
                if ui
                    .add_enabled(on_hook || !fax_class, modem)
                    .on_hover_text(
                        "AT+FCLASS=0 - the modem is a modem. Originate and Answer make data \
                         calls again",
                    )
                    .clicked()
                {
                    if on_hook && fax_class {
                        session.type_bytes(b"AT+FCLASS=0\r");
                    }
                    if self.tab == Tab::Fax {
                        self.tab = Tab::Terminal;
                    }
                }
            });
        });
            });

        // And the ones that open something.
        ui.horizontal_wrapped(|ui| {
            if small_key(ui, self.tab == Tab::Scopes, "Scopes")
                .on_hover_text(
                    "The waterfall, the spectrum, the constellation, and the \
                     numbers the receiver has for the call, where the terminal \
                     is. Again for the terminal back",
                )
                .clicked()
            {
                self.toggle_scopes();
            }
            if small_key(ui, self.transfer_open, "Files")
                .on_hover_text("ZMODEM: send a file to the far end, or take one it offers")
                .clicked()
            {
                self.transfer_open = !self.transfer_open;
            }
            if small_key(ui, self.tab == Tab::Fax, "Fax")
                .on_hover_text(
                    "T.30: send a picture or a PDF as a fax, receive one, and see what the \
                     machine at the far end can do and how each call went. Again for the \
                     terminal back",
                )
                .clicked()
            {
                self.tab = if self.tab == Tab::Fax { Tab::Terminal } else { Tab::Fax };
            }
            if small_key(ui, self.network_open, "Network")
                .on_hover_text(
                    "PPP over the call: log in, give the two ends addresses, \
                     ping between them, and answer calls with a login prompt",
                )
                .clicked()
            {
                self.network_open = !self.network_open;
            }
            if small_key(ui, self.protection_open, "Error control")
                .on_hover_text(
                    "AT+ES and AT+DS: V.42 error control and V.44 or V.42bis compression, \
                     and whether the modem should report what it negotiated",
                )
                .clicked()
            {
                self.protection_open = !self.protection_open;
            }
            if small_key(ui, self.advanced, "Advanced")
                .on_hover_text(
                    "the rest of AT+MS: a modulation by name, and the range of line rates",
                )
                .clicked()
            {
                self.advanced = !self.advanced;
                self.modulation.fit(self.carrier);
            }
            ui.separator();
            if state.open {
                // Both directions, kept apart. What makes a call worth
                // keeping is usually not obvious until it has gone wrong.
                let recording = session.recording();
                let label = match state.recording {
                    Some(secs) => format!("Stop  {secs:.0} s"),
                    None => "Record".to_owned(),
                };
                if small_key(ui, recording, &label)
                    .on_hover_text(
                        "Keep the call as a stereo file: what arrived on one channel, what was sent on the other, so it can be run through a receiver again afterwards",
                    )
                    .clicked()
                {
                    session.set_recording(!recording);
                }
            }
            let listening = self.monitor.is_some();
            if small_key(ui, listening, if listening { "Listening" } else { "Listen" })
                .on_hover_text(
                    "Play the line audio through an output device. Which one \
                     is under Setup",
                )
                .clicked()
            {
                self.set_listening(!listening);
            }
            // How loud, beside the key that turns it on: the same setting as
            // the slider under Setup, short and without its number so that it
            // costs the row no more than a key does.
            let mut volume = self.sink.volume();
            let width = ui.spacing().slider_width;
            ui.spacing_mut().slider_width = 70.0;
            let slid = ui
                .add(egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false))
                .on_hover_text(format!(
                    "Monitor volume, {:.0}%. How loud the line plays in the room; the line itself is not affected",
                    volume * 100.0
                ));
            ui.spacing_mut().slider_width = width;
            if slid.changed() {
                self.sink.set_volume(volume);
            }
            ui.separator();
            // One press, in any state. The keys above go through the command
            // interpreter, which a modem in data state is not listening to
            // until the escape has had its second of quiet either side -- and
            // a call whose far end has gone, or whose error control is still
            // sending, is exactly the one that never gives it that.
            if ui
                .add_enabled(
                    !on_hook || call_up,
                    egui::Button::new("Force hang up").min_size(SMALL_KEY),
                )
                .on_hover_text(
                    "Put the line down now, whatever the modem is doing: no escape, \
                     no ATH, nothing more sent to the far end. For a call that will not end",
                )
                .clicked()
            {
                session.hang_up();
            }
        });

        self.advanced_modulation(ui, &session);
        self.advanced_protection(ui, &session);
        self.transfer_window(ui, &session);
        self.network_window(ui, &session);
        // Both take the call rather than the line: everything they show and
        // everything they can do is about an account and a number, and a
        // sound-card line has neither.
        self.dialler_window(ui, &session, &state);
        self.credentials_window(ui, &session, state.sip.as_ref());
        let now = ui.input(|i| i.time);
        self.fax.observe(&self.frame, now);
        self.fax.exchanged(session.take_fax_exchange());
        // Lines before the page they belong to: a page handed over first
        // would be drawn from scratch and then its own last lines ignored.
        if let Some(lines) = session.take_fax_lines()
            && self.fax.arriving(lines, now)
        {
            // The tab for a page as it starts rather than once it is over.
            self.tab = Tab::Fax;
        }
        while let Some((sheet, page, picture)) = session.take_fax_received() {
            self.fax.arrived_in_tone(sheet, page, picture);
        }
        if let Some(start) = self.fax_start.take() {
            self.start_fax(start, &session);
        }
        self.incoming_call(ui, &session, state.sip.as_ref(), now);
    }

    /// What the Fax tab or the call prompt asked of the modem.
    fn start_fax(&mut self, start: crate::faxwin::Start, session: &Arc<live::Session>) {
        if matches!(start, crate::faxwin::Start::HangUp) {
            // Not an AT command: a fax call sits in the handshake state
            // where the interpreter does not read one, so the line thread
            // puts it down directly.
            self.fax.stopped();
            session.hang_up();
            return;
        }
        self.fax.trouble = None;
        if let crate::faxwin::Start::Dial(number) = &start {
            self.fax.dialled.clone_from(number);
            self.dial_last.clone_from(number);
        } else {
            self.fax.dialled.clear();
        }
        self.arm_fax(session);
        session.type_bytes(crate::faxwin::Fax::commands(&start).as_bytes());
    }

    /// Who this end says it is, and what it offers and sends, before the
    /// call rather than in it: all of it goes out inside the first frames
    /// this modem sends, which is well before the tab is asked anything
    /// again.
    fn arm_fax(&self, session: &Arc<live::Session>) {
        session.set_fax_identification(self.fax.identification.trim());
        session.set_fax_offer(&self.fax.ours());
        session.set_fax_error_correction(self.fax.error_correction);
        session.set_fax_jbig(self.fax.jbig);
        session.set_fax_colour(self.fax.colour);
        session.set_fax_v34(self.fax.v34);
        session.set_fax_pages(self.fax.pages().to_vec());
        session.set_fax_pictures(self.fax.pictures());
    }

    /// A SIP call ringing here: ring, ask, and do what was chosen.
    ///
    /// Nothing answers by itself. The question stays in the middle of the
    /// window until a button is pressed or the caller gives up.
    fn incoming_call(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<live::Session>,
        sip: Option<&sip::Progress>,
        now: f64,
    ) {
        let call = sip.map(|p| p.call.as_str());
        let caller = sip.and_then(|p| p.caller.as_deref());
        self.prompt.observe(call, caller, now);
        let ctx = ui.ctx().clone();
        match (self.prompt.ringing().is_some(), self.ringer.is_some()) {
            (true, false) => {
                self.ringer = Some(crate::callprompt::Ringer::new(self.sample_rate));
                // The ring goes out where the line is heard. Not listening,
                // it is opened for the ring and shut again after.
                if self.monitor.is_none() {
                    self.set_listening(true);
                    self.ring_opened_monitor = self.monitor.is_some();
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Critical,
                ));
            }
            (false, true) => {
                self.ringer = None;
                if std::mem::take(&mut self.ring_opened_monitor) {
                    self.set_listening(false);
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Reset,
                ));
            }
            _ => {}
        }
        let Some((who, since)) = self.prompt.ringing() else { return };
        let who = who.to_owned();
        if let Some(ringer) = self.ringer.as_mut() {
            let mut ring = Vec::new();
            ringer.fill(now, &mut ring);
            self.sink.push(&ring);
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(30));
        let fax_class = self.frame.fax_class;
        let pressed = crate::callprompt::dialog(&ctx, &who, now - since, fax_class);
        // Long enough that the question is seen, the way a person would
        // take it.
        let scripted = self.answer_as.filter(|_| now - since > 2.5);
        if let Some(choice) = pressed.or(scripted)
            && let Some(choice) = self.prompt.choose(choice, now)
        {
            self.take_call(choice, session);
        }
    }

    /// Do what the call prompt was told.
    fn take_call(&mut self, choice: crate::callprompt::Choice, session: &Arc<live::Session>) {
        use crate::callprompt::Choice;
        let on_hook = self.frame.state == telemetry::CallState::Idle;
        match choice {
            Choice::Decline => session.hang_up(),
            // On hook, the class first and then ATA, whose answer request is
            // what picks the SIP call up. A modem already off hook and
            // answering -- Wait for a fax pressed before the call came --
            // is left as it is and only the call is picked up.
            Choice::Modem if on_hook => session.type_bytes(b"AT+FCLASS=0\rATA\r"),
            Choice::Fax if on_hook => {
                self.fax.dialled.clear();
                self.arm_fax(session);
                session.type_bytes(crate::faxwin::Fax::commands(&crate::faxwin::Start::Answer).as_bytes());
                self.tab = Tab::Fax;
            }
            Choice::Fax => {
                self.tab = Tab::Fax;
                session.answer_call();
            }
            Choice::Modem => session.answer_call(),
        }
    }

    /// The Fax tab, laid out as the Scopes tab is: on the left the call
    /// card, the constellation and the far end; in the middle the page, as
    /// large as there is room for, over the waterfall; on the right the
    /// number, the progress, how the last call went, the document, the rates
    /// and the calls so far.
    fn fax_pane(&mut self, ui: &mut egui::Ui) {
        const CARD_W: f32 = 420.0;
        const SIDE_W: f32 = 340.0;
        const WATERFALL: f32 = 150.0;
        let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.25);
        let measured = self.calm.update(&self.frame, dt);
        let on_hook = self.frame.state == telemetry::CallState::Idle;
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(CARD_W);
                egui::ScrollArea::vertical()
                    .id_salt("fax-card")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(CARD_W - 14.0);
                        self.call_card(ui, measured);
                        ui.add_space(8.0);
                        self.symbol_row(ui);
                        self.fax.far_panel(ui);
                    });
            });
            ui.separator();
            let middle = (ui.available_width() - SIDE_W - 16.0).max(240.0);
            ui.vertical(|ui| {
                ui.set_width(middle);
                let height = ui.available_height();
                let page = egui::vec2(middle, (height - WATERFALL - 26.0).max(160.0));
                ui.allocate_ui(page, |ui| {
                    // The whole of the room, whatever is in it, so that the
                    // waterfall stays put under it.
                    ui.set_min_size(page);
                    self.fax.page_panel(ui);
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("waterfall").strong());
                    ui.label(
                        RichText::new(format!("0 - {:.0} Hz · newest at the top", self.frame.display_hz))
                            .small()
                            .color(theme::dim()),
                    );
                });
                self.waterfall.paint(ui, WATERFALL, self.frame.modulation, self.row_secs);
            });
            ui.separator();
            ui.vertical(|ui| {
                ui.set_width(SIDE_W);
                egui::ScrollArea::vertical()
                    .id_salt("fax-side")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(SIDE_W - 14.0);
                        if let Some(start) = self.fax.side_panel(ui, on_hook, &mut self.dial_number) {
                            self.fax_start = Some(start);
                        }
                    });
            });
        });
    }

    /// PPP over the call, and a ping over that.
    ///
    /// The point of the window is the two numbers at the bottom: an address
    /// this end was given rather than configured, and a round trip measured
    /// over a modem. Between them they say the call is carrying IP, which is
    /// not something any amount of staring at a constellation will tell you.
    ///
    /// Above them, who is calling: the account this end logs in with, and
    /// whether a call it answers gets a login prompt first.
    fn network_window(&mut self, ui: &mut egui::Ui, session: &Arc<live::Session>) {
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));
        let bright = theme::ink(Color32::from_rgb(220, 225, 235));
        let good = theme::ink(Color32::from_rgb(90, 220, 130));
        let bad = theme::ink(Color32::from_rgb(235, 100, 90));
        // The line thread reads these when a call arrives or a link starts,
        // which may be long after they were last touched here.
        if self.dialin_sent.as_ref() != Some(&self.dialin) {
            proxy::block::set(&self.dialin.blocked);
            session.set_dialin(self.dialin.clone());
            self.dialin_sent = Some(self.dialin.clone());
        }
        let mut open = self.network_open;
        let link = session.network();
        let logging_in = session.login();
        egui::Window::new("PPP - network")
            .open(&mut open)
            .resizable(false)
            .default_width(440.0)
            .show(ui.ctx(), |ui| {
                let online = self.frame.state == telemetry::CallState::Connected;
                let on_hook = self.frame.state == telemetry::CallState::Idle;
                ui.horizontal(|ui| {
                    if let Some(stage) = &logging_in {
                        if ui.button("Stop").clicked() {
                            session.stop_network();
                        }
                        ui.label(RichText::new(stage).monospace().color(bright));
                    } else if link.is_none() {
                        if ui
                            .add_enabled(online, egui::Button::new("Bring PPP up"))
                            .on_hover_text(
                                "RFC 1661: the terminal stops being a terminal and \
                                 the call starts carrying frames",
                            )
                            .clicked()
                        {
                            session.start_network();
                        }
                        if ui
                            .add_enabled(online, egui::Button::new("Log in, then PPP"))
                            .on_hover_text(
                                "answer the far end's login: and Password: prompts \
                                 with the account below, type the command after them, \
                                 and start PPP when the far end does",
                            )
                            .clicked()
                        {
                            session.log_in();
                        }
                    } else if ui.button("Put it down").clicked() {
                        self.ping_repeatedly = false;
                        session.stop_network();
                    }
                    if let Some(view) = &link {
                        ui.label(
                            RichText::new(&view.phase)
                                .monospace()
                                .color(if view.up { good } else { dim }),
                        );
                        ui.label(
                            RichText::new(if view.serving {
                                "handing out an address"
                            } else {
                                "asking for one"
                            })
                            .small()
                            .color(dim),
                        );
                    }
                });

                if !online && link.is_none() && logging_in.is_none() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("There is no call. PPP needs one under it.")
                            .small()
                            .color(dim),
                    );
                }

                ui.separator();
                self.login_picker(ui, dim);
                egui::Grid::new("ppp account")
                    .num_columns(2)
                    .spacing([10.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("name").monospace().color(dim));
                        ui.add(egui::TextEdit::singleline(&mut self.dialin.account.name).desired_width(180.0))
                            .on_hover_text(
                                "the account: what this end logs in with when it \
                                 calls, and what a caller must give when it answers",
                            );
                        ui.end_row();
                        ui.label(RichText::new("password").monospace().color(dim));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.dialin.account.password)
                                .password(true)
                                .desired_width(180.0),
                        )
                        .on_hover_text(
                            "kept between runs in BinModem's settings file, and in \
                             logins.txt for the login chosen above, in plain text: use \
                             one made up for this",
                        );
                        ui.end_row();
                        ui.label(RichText::new("then type").monospace().color(dim));
                        ui.add(egui::TextEdit::singleline(&mut self.dialin.command).desired_width(180.0))
                            .on_hover_text(
                                "what Log in, then PPP types at the far end's prompt \
                                 once it is logged in. Empty starts PPP at the prompt",
                            );
                        ui.end_row();
                    });
                self.keep_login_in_step();
                ui.checkbox(&mut self.dialin.serve, "answer calls with a login prompt")
                    .on_hover_text(
                        "a caller gets login: and Password:, then a prompt where ppp \
                         starts PPP. A dialler that goes straight to PPP is asked \
                         for the same account with CHAP or PAP instead. The call is \
                         put down when the caller logs out or the link ends",
                    );
                if self.dialin.serve {
                    let (text, colour) = if self.dialin.account.name.trim().is_empty() {
                        ("set a name first: without an account nobody can log in".to_owned(), bad)
                    } else {
                        (format!("callers log in as {}", self.dialin.account.name.trim()), dim)
                    };
                    ui.label(RichText::new(text).small().color(colour));
                }
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut self.compress_headers, "compress headers")
                        .on_hover_text(
                            "RFC 1144: every TCP segment carries forty octets of IP \
                             and TCP header, and almost nothing in one changes from \
                             the segment before. What crosses instead is three or \
                             four octets saying what did. Agreed when the link \
                             starts, so this applies to the next one",
                        )
                        .changed()
                    {
                        session.compress_headers(self.compress_headers);
                    }
                    if let Some(v) = link.as_ref().filter(|v| !v.headers.is_empty()) {
                        let colour = if v.headers.starts_with("compressed,") { dim } else { bad };
                        ui.label(RichText::new(&v.headers).small().color(colour));
                    }
                });
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut self.carry_web, "carry web traffic")
                        .on_hover_text(
                            "An HTTP proxy for a browser, http and https alike. On the \
                             end that dialled, set the browser's HTTP proxy to the \
                             address shown, and use it for https too. Pages go through \
                             the far end if it is a BinModem carrying web traffic, and \
                             otherwise straight to the internet over this end's own \
                             TCP/IP. On the end that answered, it offers this \
                             machine's internet to a BinModem that calls",
                        )
                        .changed()
                    {
                        session.carry_web(self.carry_web);
                    }
                    if let Some(p) = link.as_ref().and_then(|v| v.proxy.as_ref()) {
                        if let Some(why) = &p.trouble {
                            ui.label(RichText::new(why).small().color(bad));
                        } else if !p.at.is_empty() {
                            ui.label(
                                RichText::new(if p.serving {
                                    format!("offering the internet at {}", p.at)
                                } else {
                                    format!("HTTP proxy at {}", p.at)
                                })
                                .monospace()
                                .small()
                                .color(bright),
                            );
                        }
                    }
                });
                // Error control's window can hold a link far below the line
                // (see `Modem::error_control_ceiling`). This is the same
                // setting as the V.42 tick in the mode box, said from the
                // side that matters here, and beside the figure that says
                // when to use it.
                ui.horizontal(|ui| {
                    let mut none = !self.protection.wants_error_control();
                    if ui
                        .checkbox(&mut none, "no error control")
                        .on_hover_text(
                            "V.42 lets the far end send a set number of frames and \
                             then wait a round trip for the acknowledgement. On a \
                             call that goes as packets the round trip is long, and a \
                             far end with the default window fills a third of the \
                             line. With no error control the line is filled, the \
                             modem corrects nothing and compresses nothing, and PPP \
                             and TCP repair what is damaged. For every call while it \
                             is ticked, so untick it for a bulletin board. The same \
                             setting as V.42 in the mode box (AT+ES). Applies to the \
                             next call",
                        )
                        .changed()
                    {
                        // 3 is V.250's own default: ask the far end first.
                        self.protection.request = if none { 0 } else { 3 };
                        self.protection_owed = true;
                    }
                    if let Some(percent) = link.as_ref().and_then(|v| v.held) {
                        ui.label(
                            RichText::new(format!("error control holds this link to {percent} % of the line"))
                                .small()
                                .color(bad),
                        );
                    } else if self.protection_owed && !on_hook {
                        ui.label(RichText::new("from the next call").small().color(dim));
                    }
                });
                // What the next link starts with. Kept with the account, and
                // sent to the line thread the same way.
                ui.horizontal(|ui| {
                    ui.label(RichText::new("pages go").small().color(dim));
                    egui::ComboBox::from_id_salt("proxy route")
                        .selected_text(self.dialin.link.route.name())
                        .show_ui(ui, |ui| {
                            for route in [Route::Auto, Route::FarEnd, Route::Direct] {
                                ui.selectable_value(&mut self.dialin.link.route, route, route.name());
                            }
                        })
                        .response
                        .on_hover_text(
                            "find out: the far end is offered a connection on port \
                             1080, which a BinModem carrying web traffic answers and \
                             a provider's router does not. Settled when the proxy \
                             starts",
                        );
                    ui.label(RichText::new("port").small().color(dim));
                    ui.add(egui::DragValue::new(&mut self.dialin.link.port).range(1024..=65535))
                        .on_hover_text("the browser's HTTP proxy port, on 127.0.0.1. Used when the proxy starts");
                    ui.label(RichText::new("MRU").small().color(dim));
                    egui::ComboBox::from_id_salt("ppp mru")
                        .selected_text(self.dialin.link.mru.to_string())
                        .show_ui(ui, |ui| {
                            for mru in [1500u16, 1006, 576, 296] {
                                ui.selectable_value(&mut self.dialin.link.mru, mru, mru.to_string());
                            }
                        })
                        .response
                        .on_hover_text(
                            "RFC 1661 6.1: the largest frame the far end is asked to \
                             send, and TCP's segment size follows it. 1500 suits web \
                             pages over a long round trip; smaller answers typing \
                             sooner (RFC 1144 5.2). Settled when the link starts",
                        );
                });

                let Some(view) = link else { return };
                let client = view.proxy.as_ref().and_then(|p| p.client.as_ref());
                if let Some(c) = client {
                    ui.label(
                        RichText::new(format!(
                            "pages go {}; {} browser connections, {} waiting",
                            c.route, c.browsers, c.waiting
                        ))
                        .small()
                        .color(dim),
                    );
                    // Asked to go through a far end that is not answering:
                    // the connections are not refused, they go unanswered,
                    // and a browser is left with a socket that carried
                    // nothing.
                    if c.asked == Route::FarEnd && c.waiting > 0 && !c.answered {
                        ui.label(
                            RichText::new(format!(
                                "{} is not answering. Tick carry web traffic on the machine \
                                 that answered the call, or let pages go straight out.",
                                view.remote
                            ))
                            .small()
                            .color(bad),
                        );
                    }
                } else if let Some(p) = view.proxy.as_ref().filter(|p| p.serving && p.open > 0) {
                    ui.label(
                        RichText::new(format!("{} connections being carried", p.open))
                            .small()
                            .color(dim),
                    );
                }
                ui.separator();
                egui::Grid::new("ppp addresses")
                    .num_columns(2)
                    .spacing([10.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("this end").monospace().color(dim));
                        ui.label(RichText::new(&view.local).monospace().color(bright));
                        ui.end_row();
                        ui.label(RichText::new("far end").monospace().color(dim));
                        ui.label(RichText::new(&view.remote).monospace().color(bright));
                        ui.end_row();
                        if view.asking || view.who.is_some() {
                            ui.label(RichText::new("caller").monospace().color(dim));
                            ui.label(
                                RichText::new(view.who.as_deref().unwrap_or("not yet said who"))
                                    .monospace()
                                    .color(if view.who.is_some() { bright } else { dim }),
                            );
                            ui.end_row();
                        }
                        ui.label(RichText::new("frames").monospace().color(dim));
                        ui.label(
                            RichText::new(format!(
                                "{} octets out, {} in",
                                view.tx_bytes, view.rx_bytes
                            ))
                            .monospace()
                            .small()
                            .color(dim),
                        );
                        ui.end_row();
                    });
                if let Some(why) = &view.trouble {
                    ui.label(RichText::new(why).small().color(bad));
                }
                Self::link_monitor(ui, &view, client, &mut self.dialin.blocked, &mut self.block_entry);

                ui.separator();
                ui.add_enabled_ui(view.up, |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .button("Ping")
                            .on_hover_text("RFC 792: one echo request to the far end")
                            .clicked()
                        {
                            session.ping_once();
                        }
                        if ui
                            .checkbox(&mut self.ping_repeatedly, "one a second")
                            .changed()
                        {
                            session.ping_repeatedly(self.ping_repeatedly);
                        }
                        if view.in_flight > 0 {
                            ui.label(
                                RichText::new(format!("{} in flight", view.in_flight))
                                    .small()
                                    .color(dim),
                            );
                        }
                    });
                });

                let s = view.stats;
                if s.sent == 0 {
                    return;
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "{} sent, {} back, {} lost ({:.0}%)",
                        s.sent,
                        s.received,
                        s.lost,
                        s.loss() * 100.0
                    ))
                    .monospace()
                    .small()
                    .color(if s.lost > 0 {
                        theme::ink(Color32::from_rgb(240, 200, 120))
                    } else {
                        dim
                    }),
                );
                if let Some(average) = s.average_ms() {
                    ui.label(
                        RichText::new(format!(
                            "round trip {} ms, best {}, worst {}, mean {average:.0}",
                            s.last_ms, s.best_ms, s.worst_ms
                        ))
                        .monospace()
                        .color(bright),
                    );
                }
            });
        self.network_open = open;
    }

    /// The keys of the pad, and the letters that were printed under them.
    ///
    /// The letters are not decoration. They are most of what makes a keypad
    /// read as a telephone rather than as a calculator, and a PBX extension
    /// is quite often given out as a word.
    const KEYPAD: [[(char, &'static str); 3]; 4] = [
        [('1', ""), ('2', "ABC"), ('3', "DEF")],
        [('4', "GHI"), ('5', "JKL"), ('6', "MNO")],
        [('7', "PQRS"), ('8', "TUV"), ('9', "WXYZ")],
        [('*', ""), ('0', ""), ('#', "")],
    ];

    /// The dialler: a number, a keypad, and the button that places the call.
    ///
    /// Shaped like the softphone it replaces, because what it replaces is a
    /// softphone: the number at the top, the keys under it, and at the bottom
    /// whether the trunk believes who we are -- which is the one thing about
    /// an account that has to be visible before a call rather than worked out
    /// from a failed one afterwards.
    ///
    /// Every button here types what a person would have typed. `ATD` goes
    /// through the terminal's own path rather than into the SIP line, so the
    /// modem sees the same command whichever way the call was placed, the
    /// terminal shows it going out, and there is one way to place a call
    /// instead of two that can drift apart.
    fn dialler_window(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<live::Session>,
        state: &live::LineState,
    ) {
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));
        let bright = theme::ink(Color32::from_rgb(220, 225, 235));
        let good = theme::ink(Color32::from_rgb(90, 220, 130));
        let bad = theme::ink(Color32::from_rgb(235, 100, 90));
        let line = state.sip.as_ref();

        // A call on its way up counts as a call. `is_a_call` is false for one
        // on its way out and for none at all, and the button wanted while a
        // far end is ringing is the one that stops it ringing.
        // A sound card is a line too. It has no call state of its own, thus
        // the modem says whether there is a call.
        let card = state.open && line.is_none();
        let on_a_call =
            line.is_some_and(|p| sip::ua::state::is_a_call(&p.call)) || (card && state.busy);
        // Whose call it would be: the account the line is open on, or, with
        // no line open, the one the credentials window is showing, which is
        // the one an Open would use next.
        let account = line
            .map(|p| p.account.clone())
            .or_else(|| self.sip_edit.get(self.sip_chosen).map(|a| a.name.clone()));
        let held = account
            .as_ref()
            .and_then(|name| self.sip_edit.iter().find(|a| a.name == *name));
        let missing: Vec<String> = held.map(sip::Account::what_is_missing).unwrap_or_default();
        // An account that does not register is not offline. A PBX on the
        // local network usually wants no registration and will take a call
        // from an address it knows already, and reporting that as a fault
        // would be reporting a setting.
        let registers = held.is_none_or(|a| a.register);

        let mut open = self.dial_open;
        egui::Window::new("dialler")
            .open(&mut open)
            .resizable(false)
            .default_width(3.0 * KEY_W)
            .show(ui.ctx(), |ui| {
                // The keypad on the left and the contacts on the right. A
                // contact double-clicked is a call placed from here, once the
                // keypad side has said whether one can be.
                let mut from_contacts = None;
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        // The keypad's own width: a separator or a label in
                        // here would otherwise take the whole row.
                        ui.set_max_width(3.0 * KEY_W + 2.0 * ui.spacing().item_spacing.x);
                        let width = 3.0 * KEY_W + 2.0 * ui.spacing().item_spacing.x;

                        // The number. Monospaced and large, because it is the one
                        // thing in this window that gets read back digit by digit
                        // before anybody presses anything.
                        let entry = ui
                            .add(
                                egui::TextEdit::singleline(&mut self.dial_number)
                                    .desired_width(width)
                                    .font(egui::FontId::monospace(17.0))
                                    .hint_text("number"),
                            )
                            .on_hover_text(
                                "A telephone number as it is written down: the spaces, \
                                 brackets and dashes come out on the way to a URI. Or a \
                                 whole SIP address, which goes through untouched, so \
                                 sip:1000@pbx.local reaches an extension that has no \
                                 number at all",
                            );
                        // Return dials, because a box somebody has just typed a
                        // number into and then has to go and find a button for is a
                        // box that gets typed into twice.
                        let entered =
                            entry.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                        ui.add_space(4.0);
                        for row in Self::KEYPAD {
                            ui.horizontal(|ui| {
                                for (digit, letters) in row {
                                    if key(ui, digit, letters).clicked() {
                                        self.dial_number = keypad(&self.dial_number, digit);
                                        if card && self.dtmf_live && !state.busy {
                                            session.press_dtmf(digit);
                                        }
                                    }
                                }
                            });
                        }

                        ui.horizontal(|ui| {
                            // R was a hook flash: a quarter of a second on-hook, which
                            // told a switch something and tells a packet network
                            // nothing whatever. So it redials instead -- a number that
                            // did not answer is the one most likely to be wanted again
                            // -- rather than sitting there as a key that does nothing.
                            let redial = ui
                                .add_enabled_ui(!self.dial_last.is_empty(), |ui| {
                                    ui.add_sized(
                                        [KEY_W, KEY_H],
                                        egui::Button::new(RichText::new("R").size(15.0).color(bright)),
                                    )
                                })
                                .inner
                                .on_hover_text("Put the last number dialled back on the display")
                                .on_disabled_hover_text("Nothing has been dialled yet");
                            if redial.clicked() {
                                self.dial_number.clone_from(&self.dial_last);
                            }
                            if ui
                                .add_sized(
                                    [KEY_W, KEY_H],
                                    egui::Button::new(RichText::new("+").size(15.0).color(bright)),
                                )
                                .on_hover_text(
                                    "The plus of an international number, which survives \
                                     into the URI where the brackets and dashes do not",
                                )
                                .clicked()
                            {
                                self.dial_number = keypad(&self.dial_number, '+');
                            }
                            if ui
                                .add_sized(
                                    [KEY_W, KEY_H],
                                    egui::Button::new(RichText::new("C").size(15.0).color(bright)),
                                )
                                .on_hover_text("Clear the display")
                                .clicked()
                            {
                                self.dial_number = keypad(&self.dial_number, CLEAR);
                            }
                        });

                        ui.add_space(6.0);
                        if on_a_call {
                            if ui
                                .add_sized(
                                    [width, 30.0],
                                    egui::Button::new(RichText::new("Hang up").size(15.0)),
                                )
                                .on_hover_text(
                                    "Put the call down: the modem, and the call under it, \
                                     in one click and whatever either of them is doing",
                                )
                                .clicked()
                            {
                                // Not `ATH`, which is what this used to type. ATH ends
                                // the modem's call and says nothing to the trunk, so
                                // once the modem was on hook with a call still up --
                                // which happened on a live call -- this button typed a
                                // command that did nothing at all, and went on offering
                                // to do it. This path puts down both.
                                session.hang_up();
                            }
                        } else {
                            let ready = (card || (line.is_some() && missing.is_empty()))
                                && !self.dial_number.trim().is_empty();
                            // A greyed-out button that does not say why is a fault
                            // report with the fault left out.
                            let why_not = if line.is_none() && !card {
                                "There is no line open. Press Connect, below, or open \
                                 the sound card line"
                                    .to_owned()
                            } else if !missing.is_empty() {
                                format!(
                                    "{} still needs {}",
                                    account.as_deref().unwrap_or("the account"),
                                    missing.join(", ")
                                )
                            } else {
                                "Type a number first".to_owned()
                            };
                            let call = ui
                                .add_enabled_ui(ready, |ui| {
                                    ui.add_sized(
                                        [width, 30.0],
                                        egui::Button::new(RichText::new("Call").size(15.0)),
                                    )
                                })
                                .inner
                                .on_hover_text(
                                    "ATD -- place the call. It goes out through the \
                                     terminal below, which is where a call placed by hand \
                                     goes out from, so the transcript reads the same either \
                                     way",
                                )
                                .on_disabled_hover_text(why_not);
                            if (call.clicked() || entered) && ready {
                                self.dial_last.clone_from(&self.dial_number);
                                self.use_contact_login();
                                session.type_bytes(dial_command(&self.dial_number).as_bytes());
                            }
                        }

                        ui.add_space(6.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            let registered = line.is_some_and(|p| p.registered);
                            let (colour, word) = match (registers, registered) {
                                _ if card => (good, "Sound card"),
                                (false, _) => (dim, "No registration"),
                                (true, true) => (good, "Online"),
                                (true, false) => (bad, "Offline"),
                            };
                            // A dot as well as a word, and painted rather than
                            // written: what fonts are loaded here is the default set,
                            // and a round glyph is not something to take on trust from
                            // them.
                            dot(ui, colour);
                            let explained = match line {
                                None if card => "The line is the sound card. Call starts the \
                                                 modem on it"
                                    .to_owned(),
                                None => "No SIP line is open. Connect, below, opens one on \
                                         the account named here"
                                    .to_owned(),
                                Some(progress) => match &progress.public {
                                    Some(address) => format!(
                                        "The trunk sees this machine at {address}. A wrong \
                                         one is the usual reason a call connects and carries \
                                         no audio"
                                    ),
                                    None => "The trunk has not said what address it sees us \
                                             at. Until it has, a call can connect and carry \
                                             nothing"
                                        .to_owned(),
                                },
                            };
                            ui.label(RichText::new(word).monospace().color(colour))
                                .on_hover_text(explained);
                            if let Some(name) = account.as_ref().filter(|_| !card) {
                                ui.label(RichText::new(name).monospace().color(dim));
                            }
                        });
                        // The two buttons on a row of their own, under the state they
                        // act on. Beside it they made the row wider than the keypad,
                        // and a window wider than the thing it is for looks like an
                        // accident.
                        ui.horizontal(|ui| {
                            // Opening the line from the window somebody is actually
                            // looking at. The line row above does the same thing, and
                            // the two are two views of one line rather than two lines.
                            if line.is_some() {
                                if ui
                                    .add(egui::Button::new("Disconnect").small())
                                    .on_hover_text(
                                        "Put the line down. The registration goes with it, \
                                         so the trunk stops offering calls to this machine",
                                    )
                                    .clicked()
                                {
                                    session.close();
                                }
                            } else {
                                let ready = account.is_some() && missing.is_empty();
                                // A trunk answers a placeholder password with a refusal
                                // and no explanation, so the button says what is wrong
                                // rather than letting the trunk say nothing.
                                let why_not = match &account {
                                    None => "There are no accounts. Open Credentials and add \
                                             one"
                                        .to_owned(),
                                    Some(name) => {
                                        format!("{name} still needs {}", missing.join(", "))
                                    }
                                };
                                let connect = ui
                                    .add_enabled(ready, egui::Button::new("Connect").small())
                                    .on_hover_text(if state.open {
                                        "Register with the trunk and wait for a number to \
                                         dial. This takes the line off the sound card: a call \
                                         and a pair of devices cannot both be the line"
                                    } else {
                                        "Register with the trunk and wait for a number to dial"
                                    })
                                    .on_disabled_hover_text(why_not);
                                if connect.clicked()
                                    && let Some(name) = &account
                                {
                                    session.open_sip(name);
                                    // The row shows the kind of line; which account
                                    // it is on is this picker, so point it at the one
                                    // the call is going out on.
                                    self.chosen_line = 1;
                                    if let Some(i) =
                                        self.sip_edit.iter().position(|a| a.name == *name)
                                    {
                                        self.sip_chosen = i;
                                    }
                                }
                            }
                            if ui
                                .small_button("Credentials")
                                .on_hover_text(
                                    "What the provider gave us: the SIP server, the \
                                     username, the password and which transport to reach it \
                                     over",
                                )
                                .clicked()
                            {
                                self.sip_open = !self.sip_open;
                            }
                        });
                        // Where the call has got to, in the agent's own words, and
                        // who is at the other end of it.
                        if let Some(progress) = line.filter(|p| p.call != sip::ua::state::IDLE) {
                            let said = match &progress.peer {
                                Some(peer) => format!("{} -- {peer}", progress.call),
                                None => progress.call.clone(),
                            };
                            ui.label(RichText::new(said).monospace().small().color(bright));
                        }
                        if let Some(why) = line.and_then(|p| p.last_error.as_ref()) {
                            ui.label(RichText::new(why).small().color(bad));
                        }

                        // The DTMF strip. All that is DTMF is here, and the
                        // keypad above stays as it was.
                        ui.add_space(4.0);
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("DTMF").monospace().small().color(dim));
                            if ui
                                .checkbox(&mut self.dtmf_dial, RichText::new("on Call").small())
                                .on_hover_text(
                                    "On a sound card line: Call and ATD send the number as \
                                     DTMF tones first, and then start the modem. Use it when \
                                     the sound card is wired to a telephone line. A comma in \
                                     the number is a pause of S8 seconds. A SIP line does not \
                                     use this: its number goes in the call request",
                                )
                                .changed()
                            {
                                session.set_dtmf_dial(self.dtmf_dial);
                            }
                            ui.checkbox(&mut self.dtmf_live, RichText::new("live keys").small())
                                .on_hover_text(
                                    "On a sound card line with no call: each keypad key \
                                     sends its DTMF tones at once, as a telephone does",
                                );
                        });
                        let heard = session.dtmf_heard();
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("heard").monospace().small().color(dim))
                                .on_hover_text(
                                    "The DTMF keys heard on the line while the modem has no \
                                     call. The terminal log shows them too",
                                );
                            // The last keys only: the strip is as wide as the keypad.
                            let skip = heard.chars().count().saturating_sub(18);
                            let tail: String = heard.chars().skip(skip).collect();
                            ui.label(RichText::new(tail).monospace().color(good));
                            if !heard.is_empty() && ui.small_button("clear").clicked() {
                                session.clear_dtmf_heard();
                            }
                        });
                    });
                    ui.separator();
                    from_contacts = self.contacts_column(ui, dim);
                });
                if let Some(number) = from_contacts {
                    self.dial_number = number;
                    if (card || (line.is_some() && missing.is_empty())) && !on_a_call {
                        self.dial_last.clone_from(&self.dial_number);
                        self.use_contact_login();
                        session.type_bytes(dial_command(&self.dial_number).as_bytes());
                    }
                }
            });
        self.dial_open = open;
    }

    /// The dialler's right-hand column: the contacts, each with how the last
    /// call to it went. A click puts the number on the display; a double
    /// click asks for it to be called, which is returned for the caller to
    /// place, since only the keypad side knows whether a call can go out.
    fn contacts_column(&mut self, ui: &mut egui::Ui, dim: Color32) -> Option<String> {
        const WIDTH: f32 = 250.0;
        let mut call = None;
        let mut changed = false;
        let now = crate::contacts::now();
        ui.vertical(|ui| {
            ui.set_width(WIDTH);
            ui.label(RichText::new("contacts").monospace().color(dim));
            if self.contacts.is_empty() && self.contact_edit.is_none() {
                ui.label(
                    RichText::new("None yet. Type a number and press Add.")
                        .small()
                        .color(dim),
                );
            }
            egui::ScrollArea::vertical().max_height(KEY_H * 6.0).show(ui, |ui| {
                // Full width, text from the left: a list, not a row of buttons.
                ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| {
                for (i, contact) in self.contacts.iter().enumerate() {
                    let selected = crate::contacts::key(&contact.number)
                        == crate::contacts::key(&self.dial_number)
                        && !self.dial_number.trim().is_empty();
                    let mut under = contact
                        .last
                        .as_ref()
                        .map_or_else(|| "not called yet".to_owned(), |l| crate::contacts::describe(l, now));
                    if let Some(login) = &contact.login {
                        under.push_str(&format!(" · {login}"));
                    }
                    let mut text = egui::text::LayoutJob::default();
                    let body = ui.style().text_styles[&egui::TextStyle::Body].clone();
                    let colour = ui.visuals().text_color();
                    text.append(&contact.name, 0.0, egui::TextFormat::simple(body, colour));
                    text.append(
                        &format!("   {}\n", contact.number),
                        0.0,
                        egui::TextFormat::simple(egui::FontId::monospace(12.0), dim),
                    );
                    text.append(&under, 0.0, egui::TextFormat::simple(egui::FontId::monospace(11.0), dim));
                    let row = ui
                        .add(egui::Button::selectable(selected, text))
                        .on_hover_text("Click to put the number on the display, double-click to call it");
                    if row.double_clicked() {
                        call = Some(contact.number.clone());
                    } else if row.clicked() {
                        self.dial_number.clone_from(&contact.number);
                        self.contact_edit = None;
                    }
                    if row.secondary_clicked() {
                        self.contact_edit = Some((
                            Some(i),
                            contact.name.clone(),
                            contact.number.clone(),
                            contact.login.clone().unwrap_or_default(),
                        ));
                    }
                }
                });
            });

            let chosen = crate::contacts::find(&self.contacts, &self.dial_number);
            if let Some((which, name, number, login)) = self.contact_edit.as_mut() {
                ui.add(egui::TextEdit::singleline(name).desired_width(WIDTH).hint_text("name"));
                ui.add(
                    egui::TextEdit::singleline(number)
                        .desired_width(WIDTH)
                        .font(egui::FontId::monospace(13.0))
                        .hint_text("number"),
                );
                ui.horizontal(|ui| {
                    ui.label(RichText::new("PPP login").monospace().color(dim));
                    egui::ComboBox::from_id_salt("contact login")
                        .selected_text(if login.is_empty() { "none" } else { login.as_str() })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(login, String::new(), "none");
                            for l in &self.logins {
                                ui.selectable_value(login, l.name.clone(), &l.name);
                            }
                        })
                        .response
                        .on_hover_text(
                            "the login a call to this contact uses: placing the call \
                             chooses it in the PPP - network window",
                        );
                });
                let which = *which;
                let (name, number) = (name.trim().to_owned(), number.trim().to_owned());
                let login = Some(login.trim().to_owned()).filter(|l| !l.is_empty());
                ui.horizontal(|ui| {
                    let can_save = !number.is_empty();
                    if ui.add_enabled(can_save, egui::Button::new("Save").small()).clicked() {
                        let name = if name.is_empty() { number.clone() } else { name.clone() };
                        match which {
                            Some(i) if i < self.contacts.len() => {
                                // A changed number is a different place: what
                                // the last call there did says nothing of it.
                                if crate::contacts::key(&self.contacts[i].number) != crate::contacts::key(&number) {
                                    self.contacts[i].last = None;
                                }
                                self.contacts[i].name = name;
                                self.contacts[i].number = number.clone();
                                self.contacts[i].login = login;
                            }
                            _ => self.contacts.push(crate::contacts::Contact {
                                name,
                                number: number.clone(),
                                last: None,
                                login,
                            }),
                        }
                        self.dial_number = number.clone();
                        self.contact_edit = None;
                        changed = true;
                    }
                    if ui.small_button("Cancel").clicked() {
                        self.contact_edit = None;
                    }
                    if let Some(i) = which
                        && ui.small_button("Delete").clicked()
                    {
                        if i < self.contacts.len() {
                            self.contacts.remove(i);
                        }
                        self.contact_edit = None;
                        changed = true;
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    if ui
                        .small_button("Add")
                        .on_hover_text("A new contact, starting from the number on the display")
                        .clicked()
                    {
                        self.contact_edit = Some((None, String::new(), self.dial_number.trim().to_owned(), String::new()));
                    }
                    if let Some(i) = chosen
                        && ui
                            .small_button("Edit")
                            .on_hover_text("Change the name or number of the contact on the display (or right-click it)")
                            .clicked()
                    {
                        let c = &self.contacts[i];
                        self.contact_edit = Some((Some(i), c.name.clone(), c.number.clone(), c.login.clone().unwrap_or_default()));
                    }
                });
            }
        });
        if changed && let Err(e) = crate::contacts::save(&self.contacts) {
            self.contact_edit = None;
            eprintln!("contacts: could not save: {e}");
        }
        call
    }

    /// The PPP login row of the network window: which login the fields
    /// under it belong to, and New, Rename and Delete.
    fn login_picker(&mut self, ui: &mut egui::Ui, dim: Color32) {
        let chosen = crate::logins::find(&self.logins, &self.dialin.login);
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("login").monospace().color(dim));
            let mut pick = chosen;
            egui::ComboBox::from_id_salt("ppp login")
                .width(150.0)
                .selected_text(chosen.map_or("none", |i| self.logins[i].name.as_str()))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut pick, None, "none");
                    for (i, l) in self.logins.iter().enumerate() {
                        let user = if l.account.name.is_empty() { "no user" } else { l.account.name.as_str() };
                        ui.selectable_value(&mut pick, Some(i), format!("{}  ({user})", l.name));
                    }
                })
                .response
                .on_hover_text(
                    "the PPP login the fields below belong to: changes to them are \
                     kept in that login. None is the fields alone",
                );
            if pick != chosen {
                self.choose_login(pick);
                self.login_edit = None;
            }
            if self.login_edit.is_none() {
                if ui
                    .small_button("New")
                    .on_hover_text("a new login, starting from the fields below")
                    .clicked()
                {
                    self.login_edit = Some((None, String::new()));
                }
                if let Some(i) = chosen {
                    if ui.small_button("Rename").clicked() {
                        self.login_edit = Some((Some(i), self.logins[i].name.clone()));
                    }
                    if ui
                        .small_button("Delete")
                        .on_hover_text("forget this login; the fields below stay as they are")
                        .clicked()
                    {
                        let name = self.logins.remove(i).name;
                        self.dialin.login.clear();
                        // A contact that named it has nothing to name now.
                        for c in &mut self.contacts {
                            if c.login.as_deref().is_some_and(|l| l.trim().eq_ignore_ascii_case(name.trim())) {
                                c.login = None;
                            }
                        }
                        if let Err(e) = crate::contacts::save(&self.contacts) {
                            eprintln!("contacts: could not save: {e}");
                        }
                        changed = true;
                    }
                }
            }
        });
        if let Some((which, name)) = self.login_edit.as_mut() {
            let which = *which;
            let mut done = false;
            ui.horizontal(|ui| {
                let field = ui.add(
                    egui::TextEdit::singleline(name)
                        .desired_width(150.0)
                        .hint_text(if which.is_some() { "new name" } else { "name of the new login" }),
                );
                let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let typed = name.trim().to_owned();
                if (ui.add_enabled(!typed.is_empty(), egui::Button::new("Save").small()).clicked() || entered)
                    && !typed.is_empty()
                {
                    let unique = crate::logins::unique_name(&self.logins, &typed, which);
                    match which {
                        Some(i) if i < self.logins.len() => {
                            let old = std::mem::replace(&mut self.logins[i].name, unique.clone());
                            let mut moved = false;
                            for c in &mut self.contacts {
                                if c.login.as_deref().is_some_and(|l| l.trim().eq_ignore_ascii_case(old.trim())) {
                                    c.login = Some(unique.clone());
                                    moved = true;
                                }
                            }
                            if moved && let Err(e) = crate::contacts::save(&self.contacts) {
                                eprintln!("contacts: could not save: {e}");
                            }
                        }
                        _ => self.logins.push(crate::logins::Login {
                            name: unique.clone(),
                            account: self.dialin.account.clone(),
                            command: self.dialin.command.clone(),
                        }),
                    }
                    self.dialin.login = unique;
                    changed = true;
                    done = true;
                }
                if ui.small_button("Cancel").clicked() {
                    done = true;
                }
            });
            if done {
                self.login_edit = None;
            }
        }
        if changed {
            self.save_logins();
        }
    }

    /// Make login `i` the one in use: its account and command go into the
    /// fields of the network window. None keeps the fields as they are.
    fn choose_login(&mut self, i: Option<usize>) {
        match i.and_then(|i| self.logins.get(i)) {
            Some(l) => {
                self.dialin.login.clone_from(&l.name);
                self.dialin.account = l.account.clone();
                self.dialin.command.clone_from(&l.command);
            }
            None => self.dialin.login.clear(),
        }
    }

    /// A call is going out to the number on the display: if a contact with a
    /// PPP login has that number, the login is the one to use.
    fn use_contact_login(&mut self) {
        let login = crate::contacts::find(&self.contacts, &self.dial_number)
            .and_then(|c| self.contacts[c].login.clone())
            .and_then(|name| crate::logins::find(&self.logins, &name));
        if login.is_some() {
            self.choose_login(login);
        }
    }

    /// The fields of the network window were typed into: keep what they now
    /// say in the login they belong to, and write the file.
    fn keep_login_in_step(&mut self) {
        let Some(i) = crate::logins::find(&self.logins, &self.dialin.login) else { return };
        let l = &mut self.logins[i];
        if l.account != self.dialin.account || l.command != self.dialin.command {
            l.account = self.dialin.account.clone();
            l.command.clone_from(&self.dialin.command);
            self.save_logins();
        }
    }

    fn save_logins(&mut self) {
        if let Err(e) = crate::logins::save(&self.logins) {
            eprintln!("logins: could not save: {e}");
        }
    }

    /// A call this end placed has come up: note how against its contact.
    /// Once a call, when the rates are known; answered calls are not
    /// anybody's last call out.
    fn note_last_call(&mut self) {
        let f = &self.frame;
        match f.state {
            telemetry::CallState::Idle => self.call_noted = false,
            telemetry::CallState::Connected if !self.call_noted && !f.leds.aa && !self.dial_last.is_empty() => {
                if let Some(down) = f.bit_rate {
                    self.call_noted = true;
                    let last = crate::contacts::Last {
                        mode: f.modulation.replace(' ', ""),
                        down,
                        up: f.tx_bit_rate.unwrap_or(down),
                        when: crate::contacts::now(),
                    };
                    if crate::contacts::record(&mut self.contacts, &self.dial_last, last)
                        && let Err(e) = crate::contacts::save(&self.contacts)
                    {
                        eprintln!("contacts: could not save: {e}");
                    }
                }
            }
            _ => {}
        }
    }

    /// The accounts themselves: what the provider gave us, and what this end
    /// calls itself.
    ///
    /// A window of its own rather than a fold inside the dialler, because the
    /// dialler is a keypad and is the width of a keypad, and this is a form
    /// whose boxes have to hold a registrar's name. One of them would have had
    /// to be the wrong shape.
    ///
    /// The file it writes is still a text file in the user's profile
    /// directory, still readable and still what is loaded. This window only
    /// saves somebody having to go and find it -- and it is honest about what
    /// it costs, since a save rewrites the whole file and comments added there
    /// by hand do not survive that.
    fn credentials_window(
        &mut self,
        ui: &mut egui::Ui,
        session: &Arc<live::Session>,
        line: Option<&sip::Progress>,
    ) {
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));
        let good = theme::ink(Color32::from_rgb(90, 220, 130));
        let bad = theme::ink(Color32::from_rgb(235, 100, 90));
        let mut open = self.sip_open;
        egui::Window::new("SIP - credentials")
            .open(&mut open)
            .resizable(false)
            .default_width(420.0)
            .show(ui.ctx(), |ui| {
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("sip-account")
                        .width(200.0)
                        .selected_text(
                            self.sip_edit
                                .get(self.sip_chosen)
                                .map_or("no accounts", |a| a.name.as_str()),
                        )
                        .show_ui(ui, |ui| {
                            for (i, account) in self.sip_edit.iter().enumerate() {
                                ui.selectable_value(&mut self.sip_chosen, i, &account.name);
                            }
                        });
                    if ui
                        .button("Add")
                        .on_hover_text(
                            "Another account, with the defaults an ordinary trunk \
                             wants. It needs a server, a username and a password \
                             before it can place a call",
                        )
                        .clicked()
                    {
                        self.sip_edit.push(sip::Account {
                            name: unused_name(&self.sip_edit),
                            ..sip::Account::default()
                        });
                        self.sip_chosen = self.sip_edit.len() - 1;
                        self.sip_note = None;
                    }
                    let there = self.sip_chosen < self.sip_edit.len();
                    if ui
                        .add_enabled(there, egui::Button::new("Delete"))
                        .on_hover_text(
                            "Take this account out of the list. The file still has \
                             it until Save",
                        )
                        .clicked()
                    {
                        let gone = self.sip_edit.remove(self.sip_chosen);
                        self.sip_chosen = self
                            .sip_chosen
                            .min(self.sip_edit.len().saturating_sub(1));
                        // A line open on the account that has just gone is the
                        // case worth saying something about: nothing changes
                        // on the line now, and everything changes when the
                        // file is written, at which point the account it is
                        // running on has stopped existing.
                        self.sip_note = line
                            .filter(|p| p.account == gone.name)
                            .map(|p| {
                                Ok(format!(
                                    "{} is out of the list; the line open on it goes \
                                     down when this is saved",
                                    p.account
                                ))
                            });
                    }
                });

                ui.separator();
                // What the account still needs before it could place a call,
                // and what it is called: both taken out of the borrow, so that
                // Save below can have them. Nothing is said at all when it is
                // ready, because a form that reports everything is fine is a
                // form nobody reads.
                let (mut missing, mut name) = (Vec::new(), String::new());
                match self.sip_edit.get_mut(self.sip_chosen) {
                    Some(account) => {
                        credentials_form(ui, account);
                        missing = account.what_is_missing();
                        name.clone_from(&account.name);
                    }
                    None => {
                        ui.label(
                            RichText::new(
                                "No accounts. Add one, or put a [section] in the \
                                 file by hand and start the program again.",
                            )
                            .small()
                            .color(dim),
                        );
                    }
                }
                if !missing.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("before it can place a call it still needs")
                            .small()
                            .color(dim),
                    );
                    for what in &missing {
                        ui.label(RichText::new(format!("- {what}")).small().color(bad));
                    }
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .button("Save")
                        .on_hover_text(
                            "Write every account to the file, having first read back \
                             what is about to be written to check it says what it was \
                             given. The whole file is rewritten, so comments put there \
                             by hand do not survive it",
                        )
                        .clicked()
                    {
                        let outcome = match sip::Account::save_default(&self.sip_edit) {
                            Err(why) => Err(why),
                            Ok(()) => {
                                self.refresh_account_names();
                                let file = sip::Account::default_path()
                                    .map_or_else(
                                        || "the account file".to_owned(),
                                        |p| p.display().to_string(),
                                    );
                                match line.map(|p| p.account.as_str()) {
                                    // The line is running on an account that
                                    // has just stopped existing. Leaving it up
                                    // would leave a call on credentials
                                    // nothing in the window shows any more.
                                    Some(on)
                                        if !self.sip_accounts.iter().any(|n| n == on) =>
                                    {
                                        session.close();
                                        Ok(format!(
                                            "written to {file}; the line was open on \
                                             {on}, which is gone, so it has been put \
                                             down"
                                        ))
                                    }
                                    // A password changed under a line that is
                                    // already open does nothing until the line
                                    // is opened again -- and somebody who is
                                    // told nothing concludes the save did not
                                    // work and types it in again.
                                    Some(on) if on == name => {
                                        session.open_sip(on);
                                        Ok(format!(
                                            "written to {file}, and the line reopened \
                                             on {on}"
                                        ))
                                    }
                                    _ => Ok(format!("written to {file}")),
                                }
                            }
                        };
                        self.sip_note = Some(outcome);
                    }
                });
                // Under the button rather than beside it, and wrapped: the
                // path to the file is most of a line on its own, and the
                // parser's complaints are sentences.
                if let Some(note) = &self.sip_note {
                    let (said, colour) = match note {
                        Ok(said) => (said, good),
                        Err(why) => (why, bad),
                    };
                    ui.add(
                        egui::Label::new(RichText::new(said).small().color(colour)).wrap(),
                    );
                }
            });
        self.sip_open = open;
    }

    /// What the link agreed and what has crossed it, and every connection
    /// over it.
    ///
    /// Folded away until wanted. When a page will not load, these are the
    /// numbers that say where: a frame size the far end would not take,
    /// frames arriving broken, datagrams for somebody else, a router saying
    /// an address is unreachable, or a connection resending into silence.
    fn link_monitor(
        ui: &mut egui::Ui,
        view: &crate::network::View,
        client: Option<&proxy::View>,
        blocked: &mut Vec<String>,
        entry: &mut String,
    ) {
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));
        let bright = theme::ink(Color32::from_rgb(220, 225, 235));
        let warn = theme::ink(Color32::from_rgb(240, 200, 120));
        egui::CollapsingHeader::new("link and IP").id_salt("ppp link monitor").show(ui, |ui| {
            egui::Grid::new("ppp link").num_columns(2).spacing([10.0, 2.0]).show(ui, |ui| {
                let mut row = |k: &str, v: String, trouble: bool| {
                    ui.label(RichText::new(k).monospace().small().color(dim));
                    ui.label(RichText::new(v).monospace().small().color(if trouble { warn } else { bright }));
                    ui.end_row();
                };
                let l = view.lcp;
                row("MRU", format!("{} in, {} out", l.mru_in, l.mru_out), false);
                row("char map", format!("{:08x} in, {:08x} out", l.accm_in, l.accm_out), false);
                row(
                    "fields",
                    format!(
                        "{}, {} protocol",
                        if l.acfc { "no address or control" } else { "address and control" },
                        if l.pfc { "short" } else { "full" }
                    ),
                    false,
                );
                if !view.headers.is_empty() {
                    row("headers", view.headers.clone(), false);
                }
                let n = view.counters;
                row("frames", format!("{} in, {} out, {} bad", n.frames_in, n.frames_out, n.bad_frames), n.bad_frames > 0);
                row("datagrams", format!("{} in, {} out", n.datagrams_in, n.datagrams_out), false);
                row("IP octets", format!("{} in, {} out", n.octets_in, n.octets_out), false);
                row(
                    "not taken",
                    format!("{} dropped, {} too large to send", n.dropped_in, n.too_large),
                    n.dropped_in > 0 || n.too_large > 0,
                );
                row("ICMP errors", n.problems.to_string(), n.problems > 0);
                if let Some(c) = client {
                    row("TCP MSS", format!("asks for {}, sends at most {}", c.mss.0, c.mss.1), false);
                    row(
                        "names",
                        format!("{} looked up, {} not found", c.lookups, c.lookup_failures),
                        c.lookup_failures > 0,
                    );
                    row("browser", format!("{} octets to it, {} from it", c.to_browsers, c.from_browsers), false);
                }
            });
        });
        // Domains the proxy on this end refuses. Only the end that dialled
        // has a browser behind it.
        if let Some(c) = client {
            egui::CollapsingHeader::new(format!("blocked ({}), {} refused", blocked.len(), c.refused))
                .id_salt("ppp blocked")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let typed = ui
                            .add(egui::TextEdit::singleline(entry).hint_text("domain").desired_width(200.0))
                            .on_hover_text(
                                "A domain to refuse, with everything inside it: example.com also blocks ads.example.com. The proxy here answers 403 at once, and nothing for that domain goes onto the line. For the things a browser fetches on its own",
                            );
                        let entered = typed.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if (ui.small_button("Block").clicked() || entered)
                            && let Some(domain) = proxy::block::tidy(entry)
                        {
                            if !blocked.contains(&domain) {
                                blocked.push(domain);
                                blocked.sort();
                            }
                            entry.clear();
                        }
                    });
                    let mut freed = None;
                    for (i, domain) in blocked.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui.small_button("Allow").on_hover_text("Take this domain off the list").clicked() {
                                freed = Some(i);
                            }
                            ui.label(RichText::new(domain).monospace().small().color(bright));
                        });
                    }
                    if let Some(i) = freed {
                        blocked.remove(i);
                    }
                });
        }
        let Some(c) = client.filter(|c| !c.carried.is_empty()) else { return };
        egui::CollapsingHeader::new(format!("connections ({})", c.carried.len()))
            .id_salt("ppp connections")
            .default_open(true)
            .show(ui, |ui| {
                egui::ScrollArea::horizontal().show(ui, |ui| {
                    egui::Grid::new("tcp connections").striped(true).num_columns(9).spacing([10.0, 2.0]).show(ui, |ui| {
                        for heading in ["", "for", "to", "state", "rtt", "rto", "resent", "window", "out / in"] {
                            ui.label(RichText::new(heading).small().color(dim));
                        }
                        ui.end_row();
                        for t in &c.carried {
                            let cell = |ui: &mut egui::Ui, text: String, colour: Color32| {
                                ui.label(RichText::new(text).monospace().small().color(colour));
                            };
                            // The block is the first cell: the row is wider
                            // than the window, and its end is out of sight.
                            match t.host.as_ref().filter(|host| !proxy::block::refuses(host)) {
                                Some(host) => {
                                    if ui
                                        .small_button("Block")
                                        .on_hover_text(format!("Refuse every request for {host} from now on"))
                                        .clicked()
                                        && let Some(domain) = proxy::block::tidy(host)
                                        && !blocked.contains(&domain)
                                    {
                                        blocked.push(domain);
                                        blocked.sort();
                                    }
                                }
                                None => {
                                    ui.label("");
                                }
                            }
                            cell(ui, t.name.clone(), bright);
                            cell(ui, t.address.clone(), dim);
                            cell(ui, t.state.to_owned(), bright);
                            cell(ui, if t.srtt_ms == 0 { "-".to_owned() } else { format!("{} ms", t.srtt_ms) }, dim);
                            cell(ui, format!("{} ms", t.rto_ms), dim);
                            cell(ui, t.resent.to_string(), if t.resent > 0 { warn } else { dim });
                            cell(ui, format!("{} / {}", t.cwnd, t.send_mss), dim);
                            cell(ui, format!("{} / {}", t.sent, t.received), bright);
                            ui.end_row();
                        }
                    });
                });
            });
    }

    /// The rest of `AT+MS`, in a window rather than typed.
    ///
    /// Everything here composes one command and sends it. That is the same
    /// rule the buttons on the row above follow, and for the same reason: the
    /// modem has one interface, and a control that reached past it into the
    /// state machine could ask for things a terminal could not and would drift
    /// from what the terminal sees the moment either changed. The command being
    /// composed is on the face of the window, so nothing here is hidden.
    fn advanced_modulation(&mut self, ui: &mut egui::Ui, session: &Arc<live::Session>) {
        // Copied out because the window's own close button wants `&mut bool`
        // and so does everything inside it.
        let mut open = self.advanced;
        // The frame the window opens on, and only that one.
        let opening = self.advanced && !self.advanced_was;
        self.advanced_was = self.advanced;
        egui::Window::new("AT+MS - modulation")
            .open(&mut open)
            .resizable(false)
            .default_width(460.0)
            // Room to be as tall as what is in it; it is never taller.
            .default_height(Self::window_room(ui.ctx()))
            .show(ui.ctx(), |ui| {
                // As tall as what is in it, and never taller than the
                // screen: past that it scrolls. With bars that are there to
                // be seen, here and on the list inside: the ordinary ones
                // show only under the pointer, and a list that does not look
                // as if it scrolls is a list with ten modulations in it.
                ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                egui::ScrollArea::vertical()
                    .max_height(Self::window_room(ui.ctx()))
                    .show(ui, |ui| self.modulation_form(ui, session, opening));
            });
        self.advanced = open;
    }

    /// What the AT+MS window holds.
    fn modulation_form(&mut self, ui: &mut egui::Ui, session: &Arc<live::Session>, opening: bool) {
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));
        egui::Grid::new("ms")
            .num_columns(2)
            .spacing([14.0, 10.0])
            .show(ui, |ui| {
                ui.label(RichText::new("modulation").monospace().color(dim));
                ui.vertical(|ui| {
                    // A list that scrolls, a line for each. All of
                    // them written out in full was twenty-five
                    // paragraphs, and a window taller than the
                    // screen it was on: its Send button could not
                    // be reached. What a modulation is, in full, is
                    // on its row to hover over and under the list
                    // for the one chosen.
                    let row = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
                    let mut list = egui::ScrollArea::vertical()
                        .id_salt("ms-carriers")
                        .max_height(row * Self::CARRIER_ROWS)
                        .auto_shrink([false, true])
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible);
                    if opening {
                        // The one chosen, in the middle of what shows.
                        let above = (self.carrier as f32 - (Self::CARRIER_ROWS - 1.0) / 2.0).max(0.0);
                        list = list.vertical_scroll_offset(above * row);
                    }
                    list.show(ui, |ui| {
                            for (i, (name, label)) in Self::CARRIERS.iter().enumerate() {
                                let chosen = self.carrier == i;
                                let key = ui
                                    .radio(chosen, format!("{}  ({name})", brief(label)))
                                    .on_hover_text(*label);
                                if key.clicked() {
                                    self.carrier = i;
                                    self.modulation.fit(i);
                                }
                            }
                        });
                    ui.label(RichText::new(Self::CARRIERS[self.carrier].1).small().color(dim));
                });
                ui.end_row();

                ui.label(RichText::new("negotiate").monospace().color(dim));
                ui.checkbox(
                    &mut self.modulation.automode,
                    "ask the far end first, and use what both have (V.8)",
                )
                .on_hover_text(
                    "V.250 6.4.1: automode enables or disables automatic modulation negotiation, e.g. ITU-T Rec. V.8. With it on, the two modems exchange call menus over V.21 and both enter the same modulation instead of each guessing. Off means the one chosen above and nothing else",
                );
                ui.end_row();

                ui.label(RichText::new("echo").monospace().color(dim));
                ui.horizontal(|ui| {
                    let (mode, floor) = &mut self.echo_canceller;
                    let mut on = *mode != 0;
                    ui.checkbox(&mut on, "cancel this end's echo").on_hover_text(
                        "AT+ECAN (BinModem's own). V.26 ter, V.32 and V.34 send and receive in one band, and on two wires each end hears itself. Off saves processor time on a slow computer. Use off only on a line with no echo, such as a direct SIP call: with an echo, the call does not connect",
                    );
                    *mode = match (on, *mode) {
                        (false, _) => 0,
                        (true, 0) => 1,
                        (true, was) => was,
                    };
                    ui.add_enabled_ui(on, |ui| {
                        let mut rests = *mode == 1;
                        ui.checkbox(&mut rests, "rest below").on_hover_text(
                            "AT+ECAN=1,<dB>. After the training, the canceller stops its work if the echo is this far below the far end's signal, and starts again at the next retrain. Without the tick (AT+ECAN=2) the canceller works for the whole call",
                        );
                        if on {
                            *mode = if rests { 1 } else { 2 };
                        }
                        ui.add_enabled(rests, egui::DragValue::new(floor).range(10..=90).suffix(" dB"));
                    });
                });
                ui.end_row();

                ui.label(RichText::new("V.8 bis").monospace().color(dim));
                ui.checkbox(&mut self.v8bis, "open the call with a V.8 bis transaction, in front of V.8")
                    .on_hover_text(
                        "AT+A8E=,,,1 (V.251). The answering end asks what the caller can do, the caller chooses a mode, and V.8 then follows that choice. A far end with no V.8 bis is heard answering and gets V.8 as before; answering one, this end tries three times first, which is some seconds before its answer tone",
                    );
                ui.end_row();

                // V.ARC through V.8 bis: for a call that is not
                // dialled as V.ARC, and becomes one if the far end
                // turns out to be another of these.
                ui.label("");
                ui.add_enabled_ui(self.v8bis, |ui| {
                    ui.horizontal(|ui| {
                        const OFFERS: [(u8, bool, &str); 4] = [
                            (0, false, "do not list V.ARC"),
                            (1, false, "list V.ARC"),
                            (2, false, "list V.ARC/QAM"),
                            (3, false, "list V.ARC/PCM"),
                        ];
                        // A setting saved when one pair of wires was
                        // a choice is the same mode now.
                        self.varc_bis.1 = false;
                        let name = OFFERS.iter().find(|o| (o.0, o.1) == self.varc_bis).map_or(OFFERS[0].2, |o| o.2);
                        egui::ComboBox::from_id_salt("varc-bis")
                            .width(190.0)
                            .selected_text(name)
                            .show_ui(ui, |ui| {
                                for (mode, two_wire, name) in OFFERS {
                                    ui.selectable_value(&mut self.varc_bis, (mode, two_wire), name);
                                }
                            })
                            .response
                            .on_hover_text(
                                "AT+VARCBIS. Say in the V.8 bis transaction, in its non-standard field, that this modem has V.ARC as well as what is chosen above. If the far end says the same the call goes to V.ARC, by V.8 and then V.ARC's own handshake; if it does not, or is not BinModem, the call is what it would have been. Set it at both ends",
                            );
                        ui.label(RichText::new("in the transaction, and go to it if the far end does too").small().color(dim));
                    });
                });
                ui.end_row();

                // V.ARC's single-carrier modes: the three things the
                // receiver would otherwise choose for itself.
                if let Some(levels) = self.single_carrier() {
                    ui.label(RichText::new("by hand").monospace().color(dim));
                    ui.horizontal(|ui| {
                        let (baud, code, bits) = &mut self.varc_asks;
                        egui::ComboBox::from_id_salt("varc-baud")
                            .width(96.0)
                            .selected_text(if *baud == 0 { "baud: auto".to_owned() } else { format!("{baud} baud") })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(baud, 0, "auto");
                                for choice in [128_000u32, 64_000, 32_000, 16_000, 8_000, 4_000, 2_000, 1_000] {
                                    ui.selectable_value(baud, choice, choice.to_string());
                                }
                            })
                            .response
                            .on_hover_text(
                                "The symbol rate this end asks to be sent to at. The nearest the sound card has is used: its rate over three for QAM, twice that for PCM, and halves of those. Auto is the fastest, slowed only if nothing is heard",
                            );
                        egui::ComboBox::from_id_salt("varc-code")
                            .width(88.0)
                            .selected_text(if *code == 0 { "code: auto".to_owned() } else { format!("code 0.{code:02}") })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(code, 0, "auto");
                                for choice in [93u8, 75, 50, 33, 25] {
                                    ui.selectable_value(code, choice, format!("0.{choice:02}"));
                                }
                            })
                            .response
                            .on_hover_text(
                                "How much of each Reed-Solomon codeword is data. 0.93 for a good line; 0.25 reads a line at 6 dB. Auto is whichever carries most",
                            );
                        let most = if levels { 16u8 } else { 24 };
                        let least = if levels { 1u8 } else { 2 };
                        *bits = if *bits == 0 { 0 } else { (*bits).clamp(least, most) };
                        let name = |b: u8| format!("{}{}", 1u64 << b, if levels { "PCM" } else { "QAM" });
                        egui::ComboBox::from_id_salt("varc-bits")
                            .width(120.0)
                            .selected_text(if *bits == 0 { "grid: auto".to_owned() } else { name(*bits) })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(bits, 0, "auto");
                                for choice in least..=most {
                                    ui.selectable_value(bits, choice, format!("{} ({choice} bits)", name(choice)));
                                }
                            })
                            .response
                            .on_hover_text(
                                "Bits a symbol, whatever the line measures. Ask for more than it bears and nothing arrives: each bit wants about 3 dB for QAM and 6 dB for PCM",
                            );
                    });
                    ui.end_row();
                    ui.label("");
                    ui.label(
                        RichText::new("AT+VARC. What this end asks the far end to send it; set the other window for the other way")
                            .small()
                            .color(dim),
                    );
                    ui.end_row();
                }

                ui.label(RichText::new("line rate").monospace().color(dim));
                ui.horizontal(|ui| {
                    // Only the rates this modulation has. They are not
                    // free numbers -- asking Bell 103 for 2400 is not a
                    // slow connection, it is an error, and V.250 5.4.2
                    // says a modem should refuse it.
                    let rates = Modulation::rates(self.carrier);
                    if rates == [0] {
                        ui.label(RichText::new("whatever the lead measures").color(dim));
                        return;
                    }
                    let before =
                        (self.modulation.min_rate, self.modulation.max_rate);
                    ui.label(RichText::new("from").color(dim));
                    rate_box(ui, "ms-min", &mut self.modulation.min_rate, rates);
                    ui.label(RichText::new("to").color(dim));
                    rate_box(ui, "ms-max", &mut self.modulation.max_rate, rates);
                    // Keep the pair the right way round by moving
                    // whichever one was not just touched.
                    if self.modulation.min_rate > self.modulation.max_rate {
                        if self.modulation.min_rate != before.0 {
                            self.modulation.max_rate = self.modulation.min_rate;
                        } else {
                            self.modulation.min_rate = self.modulation.max_rate;
                        }
                    }
                    if rates.len() == 1 {
                        ui.label(
                            RichText::new("the only rate it has")
                                .small()
                                .color(dim),
                        );
                    }
                });
                ui.end_row();
            });

        let rates = Modulation::rates(self.carrier);
        let top = rates[rates.len() - 1];
        ui.add_space(4.0);
        if top == 0 {
            ui.label(
                RichText::new(
                    "V.ARC is for a stereo lead between two sound cards: line out to the far end's line in, each way. It also runs on a SIP call in any coding. Dial to call and answer at the other end: the call starts with V.8, then V.ARC's own handshake. Dial LOOP on a lead that comes straight back.",
                )
                .small()
                .color(dim),
            );
        } else if self.modulation.max_rate < top {
            ui.label(
                RichText::new(format!(
                    "Held to {}. On a line that cannot carry {top}, that is not the slower connection -- it is the one that works.",
                    self.modulation.max_rate
                ))
                .small()
                .color(theme::ink(Color32::from_rgb(240, 200, 120))),
            );
        } else {
            ui.label(
                RichText::new(
                    "A ceiling is worth setting on purpose. Every rate here is 2400 baud and they differ only in how crowded the constellation is: four points at 4800, a hundred and twenty-eight at 14 400, and about 20 dB more signal to noise wanted across that span.",
                )
                .small()
                .color(dim),
            );
        }

        ui.separator();
        let command = self.modulation.command(Self::CARRIERS[self.carrier].0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(&command)
                    .monospace()
                    .color(theme::ink(Color32::from_rgb(220, 225, 235))),
            );
            if ui
                .button("Send")
                .on_hover_text("Takes effect on the next call, not this one")
                .clicked()
            {
                session.type_bytes(format!("{command}\r").as_bytes());
            }
            if ui
                .button("Ask")
                .on_hover_text("AT+MS? - what the modem currently has")
                .clicked()
            {
                session.type_bytes(b"AT+MS?\r");
            }
        });
    }

    /// Every setting the window holds, as command lines.
    ///
    /// Put back what the last run was set to.
    fn recall(&mut self) {
        let loaded = crate::remembered::Remembered::load();
        let (carrier, modulation, protection) = from_remembered(&loaded);
        self.carrier = carrier;
        self.modulation = modulation;
        self.protection = protection;
        self.dialin = crate::dialin::Settings::recall(&loaded);
        // The logins file wins over what the settings file kept of the login
        // in use, so that a login edited by hand there is what is used.
        let login = crate::logins::find(&self.logins, &self.dialin.login);
        self.choose_login(login);
        // The line the last run had open. A name and nothing else: whether
        // the account still exists, and whether anything else has claimed the
        // line since, are questions for `restore_line` when it is asked.
        self.sip_restore = loaded
            .text("sip_line")
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        self.sip_line.clone_from(&self.sip_restore);
        if let Some(peer) = loaded.text("easysip_peer") {
            self.easy_peer = peer.to_owned();
        }
        if let Some(port) = loaded.get::<u16>("easysip_port") {
            self.easy_port = port;
        }
        if let Some(on) = loaded.get::<u8>("easysip_upnp") {
            self.easy_upnp = on != 0;
        }
        if let Some(coding) = loaded.text("easysip_coding") {
            self.easy_coding = live::easy_sip_coding(&live::easy_sip_name("x", 0, coding, false));
        }
        if let Some(choice) = loaded.text("theme").and_then(theme::Choice::parse) {
            self.theme = choice;
        }
        if let Some(format) = loaded.text("char_format").and_then(terminal::CharFormat::parse) {
            self.char_format = format;
        }
        if let Some(flow) = loaded.text("flow_control").and_then(terminal::Flow::parse) {
            self.flow = flow;
        }
        self.remembered = self.settings().join("\n")
            + &self.dialin.fingerprint()
            + &self.line_fingerprint();
    }

    /// The line, as something to compare from one frame to the next.
    fn line_fingerprint(&self) -> String {
        format!("\u{1}{}{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}", self.char_format.name(), self.flow.name(), self.theme.name(), self.sip_line.as_deref().unwrap_or(""), self.easy_peer, self.easy_port) + self.easy_coding + if self.easy_upnp { "u" } else { "" }
    }

    /// Write the settings out if they have moved since they were last written.
    ///
    /// Compared as the commands they compose rather than field by field, which
    /// is the comparison that matters: two states that assert identically are
    /// the same state as far as the modem is concerned.
    fn remember(&mut self) {
        // Which account the line is on, once the start-up restore has had its
        // chance. Not before: the line is not open yet at that point, and
        // writing "no line" over the name that is about to be put back would
        // forget it a frame before using it.
        //
        // And only on a live window. A capture has no line and never had one,
        // and a run of one would otherwise wipe what a modem run had left.
        if self.sip_restore.is_none()
            && let Source::Live(session) = &self.source
        {
            self.sip_line = session.state().sip.map(|progress| progress.account);
        }
        let now = self.settings().join("\n")
            + &self.dialin.fingerprint()
            + &self.line_fingerprint();
        if now != self.remembered {
            self.remembered = now;
            let mut r = to_remember(self.carrier, self.modulation, self.protection);
            self.dialin.remember(&mut r);
            // Left out rather than written empty when there is no line, so
            // that "nothing was open" and "this account was open" are not the
            // same line in the file with different spacing.
            if let Some(name) = &self.sip_line {
                r.set("sip_line", name);
            }
            if !self.easy_peer.trim().is_empty() {
                r.set("easysip_peer", self.easy_peer.trim());
            }
            r.set("easysip_port", self.easy_port);
            r.set("easysip_coding", self.easy_coding);
            r.set("easysip_upnp", u8::from(self.easy_upnp));
            r.set("theme", self.theme.name());
            r.set("char_format", self.char_format.name());
            r.set("flow_control", self.flow.name());
            r.save();
        }
    }

    /// Put back the SIP line the last run had open.
    ///
    /// Once, and only where nobody asked for anything else. The line thread is
    /// what opens a line, and `main` may have named one before the window
    /// existed -- `--sip`, or a pair of devices with `--in` and `--out` -- so
    /// the thread records whether it began with a line waiting for it. That
    /// one question settles it: a line somebody named is a line somebody
    /// wanted, and a line the thread chose for itself is a guess that a
    /// remembered account beats.
    fn restore_line(&mut self, session: &Arc<live::Session>, state: &live::LineState) {
        let Some(name) = self.sip_restore.clone() else { return };
        // Once, whatever comes of it. A restore that found nothing to do is
        // not one to try again next frame, and the frame after that, for ever.
        self.sip_restore = None;
        if let Some((peer, port)) = live::easy_sip_parts(&name) {
            if should_restore(state, session.was_asked_for_a_line()) {
                self.easy_peer = peer;
                self.easy_port = port;
                self.easy_coding = live::easy_sip_coding(&name);
                self.easy_upnp = live::easy_sip_upnp(&name);
                session.open_sip(&name);
                self.chosen_line = 2;
            }
            return;
        }
        let Some(i) = self.sip_accounts.iter().position(|n| *n == name) else {
            // Renamed, or deleted, between one run and the next. Nothing to
            // say about it: the line row is standing there with the list.
            return;
        };
        if !should_restore(state, session.was_asked_for_a_line()) {
            return;
        }
        session.open_sip(&name);
        // The row says which kind of line and the dialler which account, and
        // the two are two views of one thing.
        self.chosen_line = 1;
        self.sip_chosen = i;
    }

    /// Whether the mode chosen is one of V.ARC's single-carrier ones, and if
    /// so whether it is the baseband one.
    fn single_carrier(&self) -> Option<bool> {
        let carrier = Self::CARRIERS[self.carrier].0;
        if carrier.starts_with("VARCQ") {
            Some(false)
        } else if carrier.starts_with("VARCP") {
            Some(true)
        } else {
            None
        }
    }

    /// `&F` first, and then all of it. The window's controls are the ones a
    /// person has actually looked at, so they are what the modem should be
    /// running -- and anything not represented here should be a default rather
    /// than whatever the last call left behind.
    fn settings(&self) -> Vec<String> {
        let mut out = vec!["AT&F".to_owned()];
        out.push(self.modulation.command(Self::CARRIERS[self.carrier].0));
        out.push(format!("AT+A8E=,,,{}", u8::from(self.v8bis)));
        out.push(format!("AT+ECAN={},{}", self.echo_canceller.0, self.echo_canceller.1));
        // Only for the modes it means anything to: under any other it is
        // put back to the modem's own choice.
        let (baud, code, bits) = if self.single_carrier().is_some() { self.varc_asks } else { (0, 0, 0) };
        out.push(format!("AT+VARC={baud},{code},{bits}"));
        let (mode, two_wire) = if self.v8bis { self.varc_bis } else { (0, false) };
        out.push(format!("AT+VARCBIS={mode},{}", u8::from(two_wire)));
        out.extend(self.protection.commands());
        // After AT&F, which puts S70 back to 0.
        out.push(format!("ATS70={}", u8::from(self.x2)));
        // Bits 0 and 3: offer K56flex answering, and take it calling.
        out.push(format!("ATS71={}", if self.k56 { 9 } else { 0 }));
        out
    }

    /// V.92 chosen in the window means V.92 with PCM upstream unless the
    /// tick beside it says otherwise. Said only while V.92 is the mode, so
    /// that a terminal typing `AT+MS=V92` under another mode still gets what
    /// `BINMODEM_V92_PCM_UP` set.
    fn assert_pcm_upstream(&self, session: &Arc<live::Session>) {
        if Self::CARRIERS[self.carrier].0 == "V92" {
            session.set_pcm_upstream(self.pcm_up);
        }
    }

    /// Put the modem into the state the window is showing.
    fn assert_settings(&self, session: &Arc<live::Session>) {
        self.assert_pcm_upstream(session);
        for command in self.settings() {
            session.type_bytes(format!("{command}\r").as_bytes());
        }
    }

    /// Sending a file, or taking one.
    fn transfer_window(&mut self, ui: &mut egui::Ui, session: &Arc<live::Session>) {
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));
        let mut open = self.transfer_open;
        let running = session.transfer();
        egui::Window::new("ZMODEM - files")
            .open(&mut open)
            .resizable(false)
            .default_width(520.0)
            .show(ui.ctx(), |ui| {
                let busy = running.as_ref().is_some_and(|t| !t.finished);
                let online = self.frame.state == telemetry::CallState::Connected;

                ui.add_enabled_ui(!busy, |ui| {
                    egui::Grid::new("xfer")
                        .num_columns(4)
                        .spacing([8.0, 8.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new("send").monospace().color(dim));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.send_path)
                                    .desired_width(300.0)
                                    .hint_text("path to a file"),
                            );
                            // Browsing works with no call up: choosing the
                            // file first is the natural order.
                            if browse_button(ui, "Choose a file to send")
                                && let Some(chosen) = rfd::FileDialog::new().pick_file()
                            {
                                self.send_path = chosen.display().to_string();
                            }
                            if ui.add_enabled(online, egui::Button::new("Send")).clicked() && !self.send_path.trim().is_empty() {
                                session.send_file(self.send_path.trim().into());
                            }
                            ui.end_row();

                            ui.label(RichText::new("receive").monospace().color(dim));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.receive_dir)
                                    .desired_width(300.0)
                                    .hint_text("directory to keep files in"),
                            );
                            if browse_button(ui, "Choose the folder received files go in")
                                && let Some(chosen) = rfd::FileDialog::new().pick_folder()
                            {
                                self.receive_dir = chosen.display().to_string();
                            }
                            if ui
                                .add_enabled(online, egui::Button::new("Receive"))
                                .on_hover_text(
                                    "Wait for the far end to start sending. Tell the \
                                     board to send first: this end answers, it does \
                                     not ask",
                                )
                                .clicked()
                            {
                                session.receive_into(self.receive_dir.trim().into());
                            }
                            ui.end_row();
                        });
                });

                if !online {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("There is no call. A transfer needs one.")
                            .small()
                            .color(dim),
                    );
                }

                let Some(t) = running else { return };
                ui.separator();
                let bright = theme::ink(Color32::from_rgb(220, 225, 235));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if t.sending { "sending" } else { "receiving" })
                            .monospace()
                            .color(dim),
                    );
                    ui.label(
                        RichText::new(if t.name.is_empty() { "-" } else { &t.name })
                            .monospace()
                            .color(bright),
                    );
                    if let Some(total) = t.total.filter(|n| *n > 0) {
                        ui.label(RichText::new(speed::bytes(total as f64)).monospace().color(dim));
                    }
                });
                ui.add_space(4.0);

                // A total is what the far end said, and 13 calls it "an
                // estimate only" -- so a bar is drawn where there is one and a
                // running count where there is not, rather than a bar that
                // pretends to know.
                match t.total.filter(|n| *n > 0) {
                    Some(total) => {
                        let part = (t.position as f32 / total as f32).clamp(0.0, 1.0);
                        ui.add(
                            egui::ProgressBar::new(part)
                                .desired_width(480.0)
                                .text(format!(
                                    "{} of {}  ({:.0}%)",
                                    speed::bytes(t.position as f64),
                                    speed::bytes(total as f64),
                                    part * 100.0
                                )),
                        );
                    }
                    None => {
                        ui.label(
                            RichText::new(speed::bytes(t.position as f64))
                                .monospace()
                                .color(dim),
                        );
                    }
                }

                // How fast: the last few seconds, which is the line now, and
                // the whole file, which is what the transfer will come to.
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let big = |ui: &mut egui::Ui, label: &str, rate: Option<f64>| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(label).small().color(dim));
                            ui.label(
                                RichText::new(rate.map_or("-".to_owned(), |r| format!("{}/s", speed::bytes(r))))
                                    .monospace()
                                    .size(18.0)
                                    .color(bright),
                            );
                        });
                    };
                    big(ui, "now", if t.finished { None } else { t.recent });
                    ui.add_space(18.0);
                    big(ui, "average", t.average);
                    ui.add_space(18.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new(if t.finished { "took" } else { "left" }).small().color(dim));
                        let time = if t.finished {
                            speed::clock(t.elapsed)
                        } else {
                            t.remaining.map_or("-".to_owned(), speed::clock)
                        };
                        ui.label(RichText::new(time).monospace().size(18.0).color(bright));
                    });
                    // What share of the line's bits the file is getting: eight
                    // a byte, so async framing's ten and V.42's overhead show
                    // as less than all of it, and V.42bis as more.
                    if let (Some(rate), Some(line)) = (t.recent.or(t.average), t.line_bps.filter(|l| *l > 0)) {
                        ui.add_space(18.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new(format!("of {line} bit/s")).small().color(dim));
                            ui.label(
                                RichText::new(format!("{:.0}%", rate * 8.0 / f64::from(line) * 100.0))
                                    .monospace()
                                    .size(18.0)
                                    .color(bright),
                            );
                        });
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let stat = |ui: &mut egui::Ui, text: String, warn: bool| {
                        ui.label(RichText::new(text).monospace().small().color(if warn {
                            theme::ink(Color32::from_rgb(240, 200, 120))
                        } else {
                            dim
                        }));
                    };
                    stat(ui, format!("{} so far", speed::clock(t.elapsed)), false);
                    ui.separator();
                    // What an error costs, which is the number worth watching:
                    // 8.2 recovers by sending the sender back, so a rewind is
                    // ground covered twice.
                    stat(ui, format!("{} rewinds", t.rewinds), t.rewinds > 0);
                    if t.sending {
                        ui.separator();
                        stat(ui, format!("{} bytes resent", t.resent), t.resent > 0);
                    } else {
                        ui.separator();
                        stat(ui, format!("{} damaged", t.damaged), t.damaged > 0);
                    }
                });

                if !t.outcome.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(&t.outcome)
                            .monospace()
                            .color(if t.finished && t.outcome == "done" {
                                theme::ink(Color32::from_rgb(90, 220, 130))
                            } else if t.finished {
                                theme::ink(Color32::from_rgb(235, 100, 90))
                            } else {
                                dim
                            }),
                    );
                }
                if let Some(where_to) = &t.written_to {
                    ui.label(RichText::new(where_to).monospace().small().color(dim));
                }
                if !t.finished {
                    ui.add_space(4.0);
                    if ui
                        .button("Cancel")
                        .on_hover_text("Eight CAN characters, which is how ZMODEM stops")
                        .clicked()
                    {
                        session.cancel_transfer();
                    }
                }
            });
        self.transfer_open = open;
    }

    /// `AT+ES` and `AT+DS`, and the two parameters that report on them.
    fn advanced_protection(&mut self, ui: &mut egui::Ui, session: &Arc<live::Session>) {
        let mut open = self.protection_open;
        egui::Window::new("AT+ES / AT+DS - error control")
            .open(&mut open)
            .resizable(false)
            .default_width(520.0)
            .default_height(Self::window_room(ui.ctx()))
            // Beside the AT+MS window and not on it: the Advanced key
            // opens both.
            .default_pos([540.0, 16.0])
            .show(ui.ctx(), |ui| {
                ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                egui::ScrollArea::vertical()
                    .max_height(Self::window_room(ui.ctx()))
                    .show(ui, |ui| self.protection_form(ui, session));
            });
        self.protection_open = open;
    }

    /// What the AT+ES / AT+DS window holds.
    fn protection_form(&mut self, ui: &mut egui::Ui, session: &Arc<live::Session>) {
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));
        let p = &mut self.protection;
        egui::Grid::new("es")
            .num_columns(2)
            .spacing([14.0, 10.0])
            .show(ui, |ui| {
                ui.label(RichText::new("error control").monospace().color(dim));
                ui.vertical(|ui| {
                    // V.250 Table 20. Values 0 and 1 differ in what the
                    // DTE interface does, which is nothing here: both
                    // mean a connection with no protocol on it.
                    ui.radio_value(&mut p.request, 3, "V.42, asking the far end first")
                        .on_hover_text(
                            "Initiate V.42 with Detection Phase. The two modems \
                             exchange the patterns of V.42 7.2.1 to find out \
                             whether the other does error control at all, which \
                             costs up to three quarters of a second and is what \
                             makes a far end without it work rather than fail",
                        );
                    ui.radio_value(&mut p.request, 2, "V.42, without asking")
                        .on_hover_text(
                            "Initiate V.42 without Detection Phase. For a far end \
                             already known to do V.42 -- and what V.92 requires \
                             once V.8 has settled it. Against a far end that does \
                             not, the fallback below is what happens instead",
                        );
                    ui.radio_value(&mut p.request, 0, "none")
                        .on_hover_text(
                            "Direct mode: the line carries start-stop characters \
                             and nothing checks them. Which is how every modem \
                             worked before 1989, and how Bell 103 still works here",
                        );
                });
                ui.end_row();

                ui.label(RichText::new("if there is none").monospace().color(dim));
                ui.add_enabled_ui(p.wants_error_control(), |ui| {
                    ui.vertical(|ui| {
                        ui.radio_value(&mut p.fallback, 0, "carry on without it")
                            .on_hover_text(
                                "Error control optional. A far end without V.42 is \
                                 a perfectly ordinary far end -- V.42 7.2.1 exists \
                                 to find that out rather than to fail on it",
                            );
                        ui.radio_value(&mut p.fallback, 2, "hang up")
                            .on_hover_text(
                                "Error control required; if not established, \
                                 disconnect. For a call whose whole point is that \
                                 what arrives is what was sent",
                            );
                    });
                });
                ui.end_row();

                ui.label(RichText::new("compression").monospace().color(dim));
                ui.add_enabled_ui(p.wants_error_control(), |ui| {
                    ui.vertical(|ui| {
                        ui.checkbox(&mut p.v44, "V.44, both directions")
                            .on_hover_text(
                                "AT+DS44. The newer of the two and the better on \
                                 text and web pages, used whenever the far end has \
                                 it too",
                            );
                        ui.add_enabled_ui(p.v44, |ui| {
                            ui.checkbox(&mut p.v44_required, "hang up without V.44")
                                .on_hover_text(
                                    "V.250 Table 28: disconnect if V.44 is not \
                                     negotiated by the remote DCE as specified",
                                );
                        });
                        ui.checkbox(&mut p.compress, "V.42bis, both directions")
                            .on_hover_text(
                                "AT+DS. The older one, for a far end without V.44. \
                                 Both ride on LAPM and there is nowhere else for \
                                 them to be, so error control off is compression \
                                 off. Negotiated as a pair: one direction only is \
                                 a promise this modem cannot keep",
                            );
                        ui.add_enabled_ui(p.compress, |ui| {
                            ui.checkbox(
                                &mut p.compress_required,
                                "hang up if the far end will not",
                            )
                            .on_hover_text(
                                "V.250 Table 27: disconnect if V.42bis is not \
                                 negotiated by the remote DCE as specified",
                            );
                        });
                    });
                });
                ui.end_row();

                ui.label(RichText::new("dictionary").monospace().color(dim));
                ui.add_enabled_ui(p.wants_error_control() && p.compress, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("codewords").color(dim));
                        combo(ui, "ds-dict", &mut p.max_dict, &Protection::DICTIONARIES);
                        ui.label(RichText::new("longest string").color(dim));
                        combo(ui, "ds-str", &mut p.max_string, &Protection::STRINGS);
                    });
                });
                ui.end_row();

                ui.label(RichText::new("tell me").monospace().color(dim));
                ui.vertical(|ui| {
                    ui.checkbox(
                        &mut p.report_error_control,
                        "which error control was agreed  (+ER)",
                    )
                    .on_hover_text(
                        "Prints +ER: LAPM or +ER: NONE to the terminal just \
                         before the CONNECT. V.250 6.5.5 puts it there on \
                         purpose: the modem has settled which protocol it will \
                         use by then, and CONNECT is the last thing said, so \
                         what is above it describes the call about to start. \
                         The window's own log line says more than this; it is \
                         for a terminal program reading the modem, or for a \
                         transcript that has to hold the answer",
                    );
                    ui.checkbox(
                        &mut p.report_compression,
                        "which compression was agreed  (+DR)",
                    )
                    .on_hover_text(
                        "Prints +DR: V42B or +DR: NONE, between the error \
                         control report and the CONNECT (V.250 6.6.3)",
                    );
                });
                ui.end_row();
            });

        ui.add_space(4.0);
        let p = self.protection;
        if p.report_error_control || p.report_compression {
            // What the terminal will actually see, since the point of
            // the setting is a line of text and nothing else.
            let mut shown = String::new();
            if p.report_error_control {
                shown.push_str(if p.wants_error_control() {
                    "+ER: LAPM   "
                } else {
                    "+ER: NONE   "
                });
            }
            if p.report_compression {
                shown.push_str(
                    if p.wants_error_control() && p.compress {
                        "+DR: V42B   "
                    } else {
                        "+DR: NONE   "
                    },
                );
            }
            shown.push_str("CONNECT 9600");
            ui.label(
                RichText::new(format!("the terminal will see:  {shown}"))
                    .small()
                    .monospace()
                    .color(dim),
            );
        }
        // The one thing worth saying out loud, because the numbers
        // look like they are being given away and they are not.
        let note = if !p.wants_error_control() {
            "Nothing checks what arrives. Every byte the line damages is a byte \
             the terminal reads."
        } else if p.max_dict <= 512 {
            "512 codewords is V.42bis's floor. The lower of the two ends is what \
             runs, so this decides it for both."
        } else {
            "The lower of the two ends is what runs, so asking for more than the \
             far end has costs nothing and asking for less decides it for both."
        };
        ui.label(RichText::new(note).small().color(if p.wants_error_control() {
            dim
        } else {
            theme::ink(Color32::from_rgb(240, 200, 120))
        }));

        ui.separator();
        for command in p.commands() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&command)
                        .monospace()
                        .color(theme::ink(Color32::from_rgb(220, 225, 235))),
                );
                if ui
                    .button("Send")
                    .on_hover_text("Takes effect on the next call, not this one")
                    .clicked()
                {
                    session.type_bytes(format!("{command}\r").as_bytes());
                }
            });
        }
        ui.horizontal(|ui| {
            if ui
                .button("Send all")
                .on_hover_text("All three, in order")
                .clicked()
            {
                for command in p.commands() {
                    session.type_bytes(format!("{command}\r").as_bytes());
                }
            }
            if ui
                .button("Reset and send everything")
                .on_hover_text(
                    "AT&F and then every setting this window holds, \
                     modulation included. What the line gets when it \
                     opens, and the way back to a known state",
                )
                .clicked()
            {
                self.assert_settings(session);
            }
            if ui
                .button("Ask")
                .on_hover_text("What the modem currently has")
                .clicked()
            {
                session.type_bytes(b"AT+ES?;+DS?;+ER?;+DR?\r");
            }
        });
    }

    /// The name on the box, and beside it which line there is and how it is.
    ///
    /// The line's whole row used to be the top of the window. Most of it is
    /// set once and then left, so what stays here is the answer to the one
    /// question asked of it afterwards -- is there a line -- and the key that
    /// brings the rest back.
    fn masthead(&mut self, ui: &mut egui::Ui, state: Option<&live::LineState>) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("BINMODEM").monospace().size(16.0).strong().color(theme::bright()));
            ui.label(RichText::new("56K softmodem").monospace().color(theme::dim()));
            // Which build: two windows that will not talk are often two
            // builds, one of them left open from before a change.
            ui.label(RichText::new(concat!("build ", env!("BINMODEM_BUILD"))).monospace().size(11.0).color(theme::dim()))
                .on_hover_text(
                    "The commit this program was built from and when that commit was made. \
                     Both ends of a V.ARC call have to be the same build.",
                );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let Some(state) = state else {
                    ui.label(RichText::new("a capture, replayed").monospace().color(theme::dim()));
                    return;
                };
                if ui
                    .add(egui::Button::new("Setup").selected(self.setup_open))
                    .on_hover_text(
                        "Which line, its devices, how hard it is driven, and \
                         what the monitor and the scopes are set to",
                    )
                    .clicked()
                {
                    self.setup_open = !self.setup_open;
                }
                // Right to left, so the last thing added is the first read.
                let (what, how, colour) = match (&state.sip, state.open) {
                    (_, false) => (String::new(), "no line open", theme::warn()),
                    (Some(progress), true) if progress.account.starts_with(live::EASY_SIP) => (
                        format!(
                            "EasySip to {}{}",
                            live::easy_sip_parts(&progress.account).map_or_else(String::new, |(peer, _)| peer),
                            coding_of(progress)
                        ),
                        "direct",
                        theme::good(),
                    ),
                    (Some(progress), true) => (
                        format!("SIP {}{}", progress.account, coding_of(progress)),
                        if progress.registered { "registered" } else { "not registered" },
                        if progress.registered { theme::good() } else { theme::bad() },
                    ),
                    (None, true) => ("sound card".to_owned(), "open", theme::good()),
                };
                ui.label(RichText::new(how).monospace().color(colour));
                if !what.is_empty() {
                    ui.label(RichText::new(what).monospace().color(theme::bright()));
                }
                ui.label(RichText::new("line").monospace().color(theme::dim()));
            });
        });
    }

    /// The lamps, the level arriving, and the rate in figures large enough
    /// to read from across the room.
    fn faceplate(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let gap = ui.spacing().item_spacing.x;
            let total = ui.available_width();
            let readout_w = (total * 0.36).clamp(280.0, 440.0);
            let plate_w = (total - readout_w - gap).max(240.0);

            ui.allocate_ui_with_layout(
                egui::vec2(plate_w, FACE_H),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    egui::Frame::new()
                        .fill(PLATE)
                        .stroke(egui::Stroke::new(1.0, BEZEL))
                        .corner_radius(6.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.set_width(plate_w - 22.0);
                            ui.set_height(FACE_H - 22.0);
                            if self.frame.hst.is_some() || self.frame.modulation.starts_with("HST") {
                                // HST gets its own panel: twelve lamps and
                                // the two channels, because which end has the
                                // fast one is the thing worth seeing.
                                scopes::hst_faceplate(
                                    ui,
                                    &self.frame.leds,
                                    self.frame.hst.as_ref(),
                                    FACE_H - 22.0,
                                    self.frame.modulation == "HST 9600",
                                );
                            } else {
                                scopes::faceplate(ui, &self.frame.leds);
                                ui.add_space(6.0);
                                ui.label(RichText::new("receive level").monospace().small().color(theme::DIM));
                                scopes::level_meter(ui, self.frame.rx_level_db);
                            }
                        });
                },
            );
            self.readout(ui, egui::vec2(readout_w, FACE_H));
        });
    }

    /// The rate, and above and below it what the call is doing.
    ///
    /// The receive rate is the large one because it is the one a call is
    /// spoken of by; V.34 settles the two directions separately, so the other
    /// goes underneath rather than being assumed the same.
    fn readout(&self, ui: &mut egui::Ui, size: egui::Vec2) {
        let f = &self.frame;
        let connected = f.state == telemetry::CallState::Connected;
        let on_hook = f.state == telemetry::CallState::Idle;

        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 6.0, READOUT);
        painter.rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(1.0, READOUT_EDGE),
            egui::StrokeKind::Inside,
        );
        let left = rect.left() + 14.0;

        let state = if connected { "CONNECT".to_owned() } else { f.state.label().to_uppercase() };
        painter.text(
            egui::pos2(left, rect.top() + 9.0),
            egui::Align2::LEFT_TOP,
            state,
            FontId::monospace(12.0),
            if on_hook { READOUT_UNLIT } else { READOUT_LIT },
        );

        // A rate only while there is a call for it to be the rate of. One
        // left over from the last call would be a number about nothing.
        let (figures, colour) = match f.bit_rate {
            Some(rate) if connected => (rate.to_string(), READOUT_LIT),
            _ => ("-----".to_owned(), READOUT_UNLIT),
        };
        painter.text(
            egui::pos2(left, rect.center().y + 2.0),
            egui::Align2::LEFT_CENTER,
            figures,
            FontId::monospace(44.0),
            colour,
        );

        let under = if connected {
            match f.tx_bit_rate {
                Some(tx) => format!("{}  tx {tx}", f.modulation),
                None => f.modulation.to_owned(),
            }
        } else if !on_hook && f.line_phase != "-" {
            // Which start-up, and where inside it. A call that will not come
            // up is always stuck somewhere particular.
            // A phase that already names its start-up ("V.8 bis: listening",
            // "V.90 phase 3: DIL") is not given the name a second time.
            if f.line_phase.starts_with(f.modulation) {
                f.line_phase.to_owned()
            } else {
                format!("{}: {}", f.modulation, f.line_phase)
            }
        } else if self.source.is_live() {
            self.modulation.command(Self::CARRIERS[self.carrier].0)
        } else {
            f.modulation.to_owned()
        };
        painter.text(
            egui::pos2(left, rect.bottom() - 9.0),
            egui::Align2::LEFT_BOTTOM,
            under,
            FontId::monospace(12.0),
            if on_hook { READOUT_UNLIT } else { Color32::from_rgb(90, 168, 115) },
        );
    }

    /// What the monitor plays through and how loud, and what the scopes take
    /// for their floor and ceiling. Set once, so under Setup with the line.
    fn monitor_row(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("monitor").monospace().color(theme::dim()));
            self.audio_controls(ui);
            ui.separator();
            self.scope_range(ui);
        });
    }

    fn scope_range(&mut self, ui: &mut egui::Ui) {
        ui.add(
            egui::Slider::new(&mut self.waterfall.floor_db, -140.0..=-40.0)
                .text("floor")
                .suffix(" dB"),
        );
        ui.add(
            egui::Slider::new(&mut self.waterfall.ceiling_db, -60.0..=0.0)
                .text("ceiling")
                .suffix(" dB"),
        );
    }

    /// The Scopes key: to the scopes, and from them back to the terminal.
    fn toggle_scopes(&mut self) {
        self.tab = if self.tab == Tab::Scopes { Tab::Terminal } else { Tab::Scopes };
    }

    /// The scopes and the receiver's own numbers, as a tab beside the
    /// terminal.
    ///
    /// They were the main window, and the faceplate is now. Everything that
    /// was there is here: the constellation, the status grid with the V.90
    /// rate menu in it, the retrain, the waterfall and the spectrum.
    fn scopes_pane(&mut self, ui: &mut egui::Ui) {
        const CARD_W: f32 = 420.0;
        let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.25);
        let measured = self.calm.update(&self.frame, dt);
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(CARD_W);
                egui::ScrollArea::vertical()
                    .id_salt("call-card")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Clear of the scroll bar, which egui floats over
                        // the content.
                        ui.set_width(CARD_W - 14.0);
                        self.call_card(ui, measured);
                        ui.add_space(8.0);
                        self.symbol_row(ui);
                        self.distant(ui);
                    });
            });
            ui.separator();
            ui.vertical(|ui| {
                let caption = |ui: &mut egui::Ui, name: &str, about: String| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).strong());
                        ui.label(RichText::new(about).small().color(theme::dim()));
                    });
                };
                // Which signal the three views show: the line as it came, or
                // as the receiver hears it with this end's echo taken out.
                let source = match (self.after_echo_canceller, self.frame.after_echo_canceller) {
                    (false, _) => "the line as it came",
                    (true, true) => "after the echo canceller",
                    (true, false) => "the line: no echo canceller running",
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new("waterfall").strong());
                    ui.label(
                        RichText::new(format!(
                            "0 - {:.0} Hz · newest at the top · {:.0} s deep · {:.0} rows a second · {source}",
                            self.frame.display_hz,
                            WATERFALL_H as f32 * self.row_secs,
                            1.0 / self.row_secs
                        ))
                        .small()
                        .color(theme::dim()),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut after = self.after_echo_canceller;
                        if ui
                            .selectable_label(after, "after EC")
                            .on_hover_text(
                                "The waterfall, the spectrum and the line scope show what the \
                                 receiver hears: the line with this end's echo taken out. On V.32 \
                                 and V.34 calls; the line as it came otherwise",
                            )
                            .clicked()
                        {
                            after = true;
                        }
                        if ui
                            .selectable_label(!after, "line")
                            .on_hover_text("The waterfall, the spectrum and the line scope show the line as it came")
                            .clicked()
                        {
                            after = false;
                        }
                        if after != self.after_echo_canceller {
                            self.after_echo_canceller = after;
                            if let Source::Live(session) = &self.source {
                                session.set_after_echo_canceller(after);
                            }
                        }
                    });
                });
                let available = (ui.available_height() - 50.0).max(140.0);
                self.waterfall
                    .paint(ui, available * 0.58, self.frame.modulation, self.row_secs);
                ui.add_space(4.0);
                caption(
                    ui,
                    "spectrum",
                    format!(
                        "{FFT_SIZE}-point FFT · {:.1} Hz a bin · faint trace: the peak, held",
                        self.frame.hz_per_bin
                    ),
                );
                scopes::spectrum(
                    ui,
                    (available * 0.42).max(90.0),
                    scopes::Trace {
                        bins: &self.frame.spectrum_db,
                        hold: &self.hold,
                        hz_per_bin: self.frame.hz_per_bin,
                        span_hz: self.frame.display_hz,
                        floor: self.waterfall.floor_db,
                        ceiling: self.waterfall.ceiling_db,
                        modulation: self.frame.modulation,
                        measured,
                    },
                );
            });
        });
    }

    /// The symbol scope and, beside it, the line as an oscilloscope has it.
    fn symbol_row(&mut self, ui: &mut egui::Ui) {
        const SIDE: f32 = 190.0;
        // PCM has no plane to be points on, and no one picture of it says
        // everything: which is wanted depends on the question.
        if self.frame.symbol_label == "PCM" {
            ui.horizontal(|ui| {
                ui.label(RichText::new("PCM drawn as").size(12.0).color(theme::dim()));
                egui::ComboBox::from_id_salt("pcm-view")
                    .width(120.0)
                    .selected_text(self.pcm_view.name())
                    .show_ui(ui, |ui| {
                        for view in scopes::PcmView::ALL {
                            ui.selectable_value(&mut self.pcm_view, view, view.name());
                        }
                    })
                    .response
                    .on_hover_text(
                        "Pairs: each sample against the next, a grid of every pair of levels. Ladder: the levels up the side with time across. Error by level: how far each sample fell from its level, the full height being one decision line to the next",
                    );
            });
        }
        ui.horizontal_top(|ui| {
            let label = self.symbol_label();
            let scope = ui
                .allocate_ui(egui::vec2(SIDE, SIDE), |ui| {
                    scopes::symbol_scope(
                        ui,
                        &self.frame.symbols,
                        scopes::Constellation {
                            points: &self.frame.constellation,
                            tones: self.frame.tones,
                            peak: self.frame.constellation_peak,
                            pcm: (self.frame.symbol_label == "PCM").then_some(self.pcm_view),
                        },
                        &label,
                        self.frame.symbol_quality(),
                        SIDE,
                    )
                })
                .inner;
            if scope.on_hover_text("Click to draw it large").clicked() {
                self.constellation_open = !self.constellation_open;
            }
            scopes::oscilloscope(
                ui,
                &self.frame.waveform,
                self.frame.sample_rate,
                egui::vec2(ui.available_width(), SIDE),
                if self.frame.after_echo_canceller { "after EC" } else { "line" },
            );
        });
        // Two more for a mode that has something to put in them: how the
        // band is loaded, and the echo a two-wire call is taking out.
        if !self.frame.carriers.is_empty() || !self.frame.echo.is_empty() {
            const LOWER: f32 = 130.0;
            ui.add_space(4.0);
            ui.horizontal_top(|ui| {
                ui.allocate_ui(egui::vec2(SIDE, LOWER), |ui| {
                    scopes::loading(ui, &self.frame.carriers, egui::vec2(SIDE, LOWER));
                });
                scopes::echo(
                    ui,
                    &self.frame.echo,
                    self.frame.echo_delay_ms,
                    egui::vec2(ui.available_width(), LOWER),
                );
            });
        }
        // And one for a V.90 call: what its DIL showed of the route.
        if let Some(probe) = self.dil_probe() {
            ui.add_space(4.0);
            let size = egui::vec2(ui.available_width(), 266.0);
            if scopes::dil(ui, &probe, size, "Click to draw it large").clicked() {
                self.dil_open = !self.dil_open;
            }
        }
    }

    /// What the last V.90 DIL showed, on a line of our own.
    fn dil_probe(&self) -> Option<Arc<datapump::v90::dil::Probe>> {
        match &self.source {
            Source::Live(session) => session.dil_probe(),
            _ => None,
        }
    }

    /// The DIL scope large: at the card's size a codeword is a pixel or two
    /// wide, and which codeword moved cannot be read off it.
    fn dil_window(&mut self, ui: &mut egui::Ui) {
        let Some(probe) = self.dil_probe() else { return };
        let mut open = self.dil_open;
        egui::Window::new("DIL")
            .open(&mut open)
            .resizable(true)
            .default_size([980.0, 560.0])
            .show(ui.ctx(), |ui| {
                let size = egui::vec2(ui.available_width().max(480.0), ui.available_height().max(300.0));
                scopes::dil(ui, &probe, size, "");
            });
        self.dil_open = open;
    }

    fn audio_controls(&mut self, ui: &mut egui::Ui) {
        let listening = self.monitor.is_some();
        if ui
            .selectable_label(listening, if listening { "Listening" } else { "Listen" })
            .on_hover_text("Play the line audio through an output device")
            .clicked()
        {
            self.set_listening(!listening);
        }

        let previous = self.chosen_device;
        egui::ComboBox::from_id_salt("output-device")
            .width(220.0)
            .selected_text(
                self.devices
                    .get(self.chosen_device)
                    .map(String::as_str)
                    .unwrap_or("no output devices"),
            )
            .show_ui(ui, |ui| {
                for (i, name) in self.devices.iter().enumerate() {
                    ui.selectable_value(&mut self.chosen_device, i, name);
                }
            });
        // Switching device while listening reopens the stream on the new one.
        if self.chosen_device != previous && self.monitor.is_some() {
            self.set_listening(false);
            self.set_listening(true);
        }

        if let Some(monitor) = &self.monitor {
            ui.label(
                RichText::new(format!("{} Hz", monitor.sample_rate))
                    .monospace()
                    .color(theme::ink(Color32::from_rgb(140, 150, 165))),
            );
        }

        // Nothing to do with the level on the line: this is how loud it is in
        // the room, and a handshake at full scale through headphones is
        // genuinely unpleasant.
        let mut volume = self.sink.volume();
        if ui
            .add(egui::Slider::new(&mut volume, 0.0..=1.0).text("volume"))
            .on_hover_text("How loud the monitor plays. The line is not affected")
            .changed()
        {
            self.sink.set_volume(volume);
        }
        if let Some(err) = &self.audio_error {
            ui.label(RichText::new(err).color(theme::ink(Color32::from_rgb(235, 100, 90))));
        }
    }

    /// Leave the Setup row showing with a line open, as its button does.
    pub fn keep_setup_showing(&mut self, on: bool) {
        self.setup_open |= on;
    }

    /// What `--advanced` asked for: the AT+MS and error control windows open.
    pub fn open_advanced(&mut self, open: bool) {
        if open {
            self.advanced = true;
            self.protection_open = true;
            self.modulation.fit(self.carrier);
        }
    }

    /// What `--about` asked for: the About window open.
    pub fn open_about(&mut self, open: bool) {
        self.about_open |= open;
    }

    /// What `--dialler` and `--dtmf` asked for: the dialler open, and its
    /// DTMF "on Call" tick set.
    pub fn open_dialler(&mut self, open: bool, dtmf: bool) {
        self.dial_open |= open;
        if dtmf {
            self.dtmf_dial = true;
            if let Source::Live(session) = &self.source {
                session.set_dtmf_dial(true);
            }
        }
    }

    /// What `--type` and `--scopes` asked for: lines to type at the modem
    /// once its line is open, and the scopes as the tab to open on.
    pub fn script(&mut self, typed: Vec<String>, scopes: bool) {
        self.script = typed.into();
        if scopes && !self.source.is_telnet() {
            self.tab = Tab::Scopes;
        }
    }

    /// What `--answer-as` asked for.
    pub fn answer_as(&mut self, how: &str) -> Result<(), String> {
        use crate::callprompt::Choice;
        self.answer_as = Some(match how {
            "fax" => Choice::Fax,
            "modem" => Choice::Modem,
            other => return Err(format!("--answer-as is fax or modem, not {other}")),
        });
        Ok(())
    }

    /// What `--review` asked for: the Review tab, and a recording read
    /// into it if one was named.
    pub fn open_review(&mut self, recording: Option<&std::path::Path>) {
        self.tab = Tab::Review;
        if let Some(path) = recording {
            self.review.open(path);
        }
    }

    /// What `--fax` asked for: the Fax tab as the one to open on.
    pub fn open_fax_tab(&mut self, fax: bool) {
        if fax && self.source.is_live() {
            self.tab = Tab::Fax;
        }
    }

    /// Type the next scripted line when it is due: the first a second and a
    /// half after the line opens, and one a second after that, which is
    /// longer than the modem takes to answer any command but a dial.
    fn run_script(&mut self) {
        let Source::Live(session) = &self.source else { return };
        let session = Arc::clone(session);
        if !session.state().open {
            return;
        }
        let now = std::time::Instant::now();
        // A line being typed, a key at a time at a person's speed.
        if let Some(&key) = self.typing.front() {
            if self.type_due.is_none_or(|due| now >= due) {
                session.type_bytes(&[key]);
                self.typing.pop_front();
                self.type_due = Some(now + std::time::Duration::from_millis(key_gap(key)));
                if self.typing.is_empty() {
                    self.script_due = Some(now + std::time::Duration::from_millis(500));
                }
            }
            return;
        }
        let due = *self.script_due.get_or_insert(now + std::time::Duration::from_millis(1500));
        if now < due {
            return;
        }
        let Some(line) = self.script.front().cloned() else { return };
        match script_step(&line) {
            Step::Until(text) => {
                let looked = &self.heard[self.heard_from.min(self.heard.len())..];
                if let Some(at) = looked.windows(text.len().max(1)).position(|w| w == text.as_bytes()) {
                    self.heard_from += at + text.len();
                    self.script.pop_front();
                }
                return;
            }
            Step::Wait(seconds) => {
                self.script_due = Some(now + std::time::Duration::from_secs_f64(seconds));
            }
            Step::Type(keys) => self.typing.extend(keys),
            Step::Files(open) => self.transfer_open = open,
            Step::Network(open) => self.network_open = open,
            Step::Receive => session.receive_into(self.receive_dir.trim().into()),
            Step::LogIn(name) => {
                let found = name.as_deref().map(|n| crate::logins::find(&self.logins, n));
                match found {
                    Some(None) => {
                        eprintln!("script: no PPP login named {}", name.unwrap_or_default());
                    }
                    Some(Some(i)) => {
                        self.choose_login(Some(i));
                        // The window hands settings to the line thread once a
                        // frame; this login must not wait for that.
                        session.set_dialin(self.dialin.clone());
                        self.dialin_sent = Some(self.dialin.clone());
                        session.log_in();
                    }
                    None => session.log_in(),
                }
            }
            Step::Web => {
                self.carry_web = true;
                session.carry_web(true);
            }
            Step::Tab(name) => {
                self.tab = match name.as_str() {
                    "scopes" => Tab::Scopes,
                    "fax" => Tab::Fax,
                    "review" => Tab::Review,
                    "transcript" => Tab::Transcript,
                    _ => Tab::Terminal,
                };
            }
            Step::Now(bytes) => {
                session.type_bytes(&bytes);
                self.script_due = Some(now + std::time::Duration::from_secs(1));
            }
        }
        self.script.pop_front();
    }

    /// The character format and flow control: a button that names the
    /// format, and a panel of four rows under it.
    fn format_button(&mut self, ui: &mut egui::Ui) {
        use terminal::{CharFormat, Flow, Parity};
        let mut label = self.char_format.name();
        if self.flow == Flow::XonXoff {
            label.push_str(" XON");
        }
        let button = ui
            .button(format!("{label} \u{23f7}"))
            .on_hover_text("Data bits, stop bits, parity and flow control");
        // Open and shut by this window, not by egui's memory of popups.
        // egui keeps one popup open at a time, so the list of a box in the
        // panel shut the panel when it opened, and the choice was lost.
        //
        // Read before anything below can open a list: a click that shuts a
        // list is a click on the list, not a click away from the panel.
        let list_was_open = egui::Popup::is_any_open(ui.ctx());
        if button.clicked() {
            self.format_open = !self.format_open;
        }
        let mut open = self.format_open;
        let shown = egui::Popup::menu(&button)
            .open_bool(&mut open)
            .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
            .show(|ui| {
                // A menu draws its buttons without frames or fill. These are
                // boxes to choose from, so they get the window's own style.
                *ui.style_mut() = (*ui.ctx().global_style()).clone();
                let mut f = self.char_format;
                egui::Grid::new("char_format_grid")
                    .num_columns(2)
                    .spacing([24.0, 8.0])
                    .show(ui, |ui| {
                        let width = 130.0;
                        ui.label("Data bits");
                        egui::ComboBox::from_id_salt("data_bits")
                            .selected_text(f.data_bits.to_string())
                            .width(width)
                            .show_ui(ui, |ui| {
                                for bits in CharFormat::DATA_BITS {
                                    let fits = CharFormat { data_bits: bits, ..f }.carried();
                                    ui.add_enabled_ui(fits, |ui| {
                                        ui.selectable_value(&mut f.data_bits, bits, bits.to_string());
                                    });
                                }
                            });
                        ui.end_row();

                        ui.label("Stop bits");
                        egui::ComboBox::from_id_salt("stop_bits")
                            .selected_text(f.stop_bits.to_string())
                            .width(width)
                            .show_ui(ui, |ui| {
                                for bits in CharFormat::STOP_BITS {
                                    let fits = CharFormat { stop_bits: bits, ..f }.carried();
                                    ui.add_enabled_ui(fits, |ui| {
                                        ui.selectable_value(&mut f.stop_bits, bits, bits.to_string());
                                    });
                                }
                            });
                        ui.end_row();

                        ui.label("Parity");
                        egui::ComboBox::from_id_salt("parity")
                            .selected_text(f.parity.name())
                            .width(width)
                            .show_ui(ui, |ui| {
                                for parity in Parity::ALL {
                                    let fits = CharFormat { parity, ..f }.carried();
                                    ui.add_enabled_ui(fits, |ui| {
                                        ui.selectable_value(&mut f.parity, parity, parity.name());
                                    });
                                }
                            });
                        ui.end_row();

                        ui.label("Flow control");
                        egui::ComboBox::from_id_salt("flow_control")
                            .selected_text(self.flow.name())
                            .width(width)
                            .show_ui(ui, |ui| {
                                for flow in Flow::ALL {
                                    ui.selectable_value(&mut self.flow, flow, flow.name());
                                }
                            });
                        ui.end_row();
                    });
                if f.carried() {
                    self.char_format = f;
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Greyed choices need 11 bits for each character,\n\
                         and the line carries 8.",
                    )
                    .small()
                    .weak(),
                );
            });
        // A click away from the panel shuts it. A click on the button has
        // already toggled it, and a click on an open list only shuts the list.
        if let Some(panel) = shown {
            let clicked_away = ui.input(|i| {
                i.pointer.any_click()
                    && i.pointer.interact_pos().is_some_and(|p| !panel.response.rect.contains(p))
            });
            if clicked_away && !list_was_open && !button.clicked() {
                open = false;
            }
        }
        self.format_open = open;
    }

    /// The type's size: fitted to the room, or set by hand.
    fn font_controls(&mut self, ui: &mut egui::Ui) {
        ui.checkbox(&mut self.fit, "fit")
            .on_hover_text("Size the type so the whole screen fills the room there is for it");
        ui.add_enabled(
            !self.fit,
            egui::Slider::new(&mut self.font_size, 9.0..=22.0).text("font"),
        );
        self.format_button(ui);
    }

    /// How far the call has got, as the timeline numbers it: on hook, off
    /// hook, negotiating, training, connected, and connected with error
    /// control running.
    fn step(&self) -> usize {
        use telemetry::CallState as S;
        match self.frame.state {
            S::Idle => 0,
            S::OffHook | S::Dialling | S::Ringing | S::Disconnecting => 1,
            // The modem calls the whole start-up negotiating. On the
            // timeline that is V.8 only; once a modulation has been agreed
            // and its own start-up is running, the call is training.
            S::Negotiating if self.frame.modulation.starts_with("V.8") => 2,
            S::Negotiating | S::Training => 3,
            S::Connected if self.frame.leds.ec => 5,
            S::Connected => 4,
        }
    }

    /// The strip under the terminal: the call as five steps in a row, each
    /// lit when it is done, with what it settled and how long it took.
    ///
    /// A call that is not coming up is stuck at one of these, and from the
    /// terminal alone there is no telling which: the screen shows nothing
    /// until the last of them is over. This is the same question the scopes'
    /// card answers at length, in the one line there is room for here.
    fn timeline(&self, ui: &mut egui::Ui) {
        use telemetry::CallState as S;
        let f = &self.frame;
        let step = self.step();
        let grey = theme::ink(Color32::from_rgb(110, 115, 130));
        let now = std::time::Instant::now();
        let phase = if f.line_phase == "-" { "" } else { f.line_phase };

        let line = match f.state {
            S::Idle => "on hook".to_owned(),
            S::Dialling => "dialling".to_owned(),
            S::Ringing => "ringing".to_owned(),
            S::Disconnecting => "hanging up".to_owned(),
            _ => "off hook".to_owned(),
        };
        let agreed = match step {
            0 | 1 => "–".to_owned(),
            2 => f.modulation.to_owned(),
            _ => format!("agreed {}", f.modulation),
        };
        let training = match step {
            3 if !phase.is_empty() => phase.to_owned(),
            3 => "training".to_owned(),
            4 | 5 => "done".to_owned(),
            _ => "–".to_owned(),
        };
        let rate = match (step, f.bit_rate, f.tx_bit_rate) {
            (4 | 5, Some(rx), Some(tx)) if rx != tx => format!("{rx} in, {tx} out"),
            (4 | 5, Some(rx), _) => format!("{rx} bit/s"),
            (4 | 5, None, _) => "connected".to_owned(),
            _ => "–".to_owned(),
        };
        let control = match step {
            5 => "running".to_owned(),
            4 => "none".to_owned(),
            _ => "–".to_owned(),
        };
        let steps: [(&str, String); 5] = [
            ("Line", line),
            ("Negotiate", agreed),
            ("Train", training),
            ("Connect", rate),
            ("Error control", control),
        ];

        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), TIMELINE_H - 8.0),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(rect);
        let cell = rect.width() / steps.len() as f32;
        let y = rect.top() + 16.0;
        let dot_x = |i: usize| rect.left() + cell * i as f32 + 12.0;
        for (i, (name, about)) in steps.iter().enumerate() {
            let k = i + 1;
            // Connected is where a call stays, so reaching it is having done
            // it; every other step is done once the call is past it.
            let done = step > k || (k >= 4 && step == k);
            let current = step == k && !done;
            let colour = if done {
                theme::good()
            } else if current {
                theme::warn()
            } else {
                grey
            };
            // The rule to the next step, lit once this one is behind.
            if i + 1 < steps.len() {
                painter.line_segment(
                    [egui::pos2(dot_x(i) + 9.0, y), egui::pos2(dot_x(i + 1) - 9.0, y)],
                    egui::Stroke::new(2.0, if step > k { theme::good().gamma_multiply(0.6) } else { BEZEL }),
                );
            }
            let centre = egui::pos2(dot_x(i), y);
            if current {
                // A slow pulse on the step the call is at.
                let beat = (ui.input(|i| i.time) * 3.0).sin() as f32 * 0.5 + 0.5;
                painter.circle_filled(centre, 7.0 + 3.0 * beat, colour.gamma_multiply(0.25));
            }
            if done || current {
                painter.circle_filled(centre, 6.0, colour);
            } else {
                painter.circle_stroke(centre, 5.5, egui::Stroke::new(1.5, colour));
            }

            // Its name over the rule's start, cut to its own cell so a long
            // phase does not write over the next step.
            let cut = egui::Rect::from_min_max(
                egui::pos2(rect.left() + cell * i as f32, rect.top()),
                egui::pos2(rect.left() + cell * (i + 1) as f32 - 6.0, rect.bottom()),
            );
            let inside = painter.with_clip_rect(cut);
            // How long it took, or has taken so far.
            let took = self.step_at[k].and_then(|from| {
                let until = self.step_at[k + 1..].iter().flatten().next().copied();
                match until {
                    Some(until) => Some(until - from),
                    None if current => Some(now - from),
                    None => None,
                }
            });
            let title = match took {
                Some(took) if k == 2 || k == 3 => format!("{name}  {:.1} s", took.as_secs_f32()),
                _ => (*name).to_owned(),
            };
            inside.text(
                egui::pos2(centre.x - 6.0, y + 12.0),
                egui::Align2::LEFT_TOP,
                title,
                FontId::proportional(13.0),
                if done || current { theme::bright() } else { grey },
            );
            inside.text(
                egui::pos2(centre.x - 6.0, y + 29.0),
                egui::Align2::LEFT_TOP,
                about,
                FontId::proportional(11.5),
                if done || current { theme::dim() } else { grey.gamma_multiply(0.7) },
            );
        }
    }

    /// How long the call has been up, and the byte counts of the last few
    /// seconds for a rate to be taken from.
    fn keep_time(&mut self) {
        let now = std::time::Instant::now();
        if self.frame.state == telemetry::CallState::Connected {
            self.connected_at.get_or_insert(now);
        } else {
            self.connected_at = None;
        }
        let (rx, tx) = (self.frame.rx_bytes, self.frame.tx_bytes);
        // Counts that went backwards are a new call's.
        // The timeline's clock: each step timed from when the call first
        // reached it. Back on hook forgets the lot, and a call that goes
        // back a step -- a retrain -- times what follows afresh.
        let step = self.step();
        for (k, at) in self.step_at.iter_mut().enumerate() {
            if k == 0 || k > step {
                *at = None;
            } else {
                at.get_or_insert(now);
            }
        }
        if self.marks.back().is_some_and(|m| rx < m.1 || tx < m.2) {
            self.marks.clear();
        }
        if self.marks.back().is_none_or(|m| (now - m.0).as_secs_f32() >= 0.25) {
            self.marks.push_back((now, rx, tx));
        }
        while self.marks.front().is_some_and(|m| (now - m.0).as_secs_f32() > 3.0) {
            self.marks.pop_front();
        }
    }

    /// Bytes a second each way over the last few seconds: received, sent.
    fn byte_rates(&self) -> (f64, f64) {
        match (self.marks.front(), self.marks.back()) {
            (Some(a), Some(b)) if b.0 > a.0 => {
                let secs = (b.0 - a.0).as_secs_f64();
                ((b.1 - a.1) as f64 / secs, (b.2 - a.2) as f64 / secs)
            }
            _ => (0.0, 0.0),
        }
    }

    /// Empty the waterfall, the spectrum and the scopes, until the engine
    /// has something new to show: what a call's end looks like on a line
    /// that goes quiet by stopping rather than by sending silence.
    fn clear_scopes(&mut self) {
        self.waterfall.clear();
        self.hold.fill(-120.0);
        self.blank_seq = Some(self.frame.seq);
        self.blank_frame();
    }

    fn blank_frame(&mut self) {
        self.frame.spectrum_db.fill(-120.0);
        self.frame.waveform.fill(0.0);
        self.frame.constellation.clear();
        self.frame.symbols.clear();
    }

    /// Pull whatever the engine has published since the last repaint.
    fn poll(&mut self) {
        if self.rx.read(&mut self.frame) && self.frame.seq != self.last_seq {
            self.last_seq = self.frame.seq;
            self.waterfall
                .push_row(&self.frame.spectrum_db, self.frame.hz_per_bin, self.frame.display_hz);
            // A row's length, smoothed; a gap of a second is a pause, not a
            // slow row.
            let now = std::time::Instant::now();
            if let Some(before) = self.last_row.replace(now) {
                let gap = (now - before).as_secs_f32();
                if gap < 1.0 {
                    self.row_measured += (gap - self.row_measured) * 0.02;
                    // What is drawn from it -- the seconds down the side of
                    // the waterfall, and the figures in the captions -- stays
                    // put until the measurement has really moved. Following
                    // every repaint's worth of it had the labels trembling.
                    if (self.row_measured - self.row_secs).abs() > 0.05 * self.row_secs {
                        self.row_secs = self.row_measured;
                    }
                }
            }
            for (held, &now) in self.hold.iter_mut().zip(&self.frame.spectrum_db) {
                *held = (*held - 0.15).max(now);
            }
        }
        // `read` copies the engine's frame whether or not it is a new one, so
        // scopes that were emptied are emptied again until one is.
        match self.blank_seq {
            Some(seq) if seq == self.frame.seq => self.blank_frame(),
            Some(_) => self.blank_seq = None,
            None => {}
        }
        self.keep_time();
        self.run_script();
        // Only the final line can still be growing, so re-read from there
        // rather than treating everything already copied as settled.
        let tail = self.rx.log_after(self.frozen_seq);
        self.log.retain(|e| e.seq <= self.frozen_seq);
        self.log.extend(tail);
        self.frozen_seq = match self.log.last() {
            Some(e) if e.complete => e.seq,
            _ if self.log.len() >= 2 => self.log[self.log.len() - 2].seq,
            _ => self.frozen_seq,
        };

        let data = self.rx.take_line_data();
        if self.source.is_line() {
            // Everything the modem says, whether that is an OK of its own or
            // a byte off the line. It keeps the command and online states and
            // runs its own escape timer, so this side only follows along far
            // enough to label which one it is in.
            if !data.is_empty() {
                self.console.feed_screen(&data);
                if !self.script.is_empty() || !self.typing.is_empty() {
                    self.heard.extend_from_slice(&data);
                    const KEEP: usize = 64 * 1024;
                    if self.heard.len() > KEEP {
                        let gone = self.heard.len() - KEEP;
                        self.heard.drain(..gone);
                        self.heard_from = self.heard_from.saturating_sub(gone);
                    }
                }
            }
            // Some of what arrives is a question rather than something to
            // draw, and a board that asks one and hears nothing concludes it
            // is talking to a teletype. Only while there is a call, though:
            // in command state this would go to the AT interpreter, which
            // would rightly make nothing of it.
            if self.frame.state == telemetry::CallState::Connected {
                let reply = self.console.term.take_reply();
                if !reply.is_empty() {
                    let reply: Vec<u8> = reply.into_iter().map(|b| self.char_format.encode(b)).collect();
                    self.source.send(&reply);
                }
            }
            self.console
                .follow(self.frame.state == telemetry::CallState::Connected);
            self.last_repaint = std::time::Instant::now();
            return;
        }

        // Everything the far end sent goes to the terminal verbatim.
        if !data.is_empty() {
            self.console.line_rx(&data);
        }

        // A capture has no far end to echo what is typed at it, so it is
        // echoed locally. Draining it also stops the queue growing without
        // bound.
        let outbound = self.console.take_tx();
        if !outbound.is_empty() {
            self.console.term.feed_bytes(&outbound);
        }

        // The escape sequence is timed, so the guard needs real elapsed time.
        let dt = self.last_repaint.elapsed().as_millis().min(1000) as u32;
        self.last_repaint = std::time::Instant::now();
        if self.console.idle(dt) {
            self.console.notice("[escaped to command state; ATO to resume]");
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        if self.source.is_telnet() {
            // Nothing else is about a socket. There is no line to open, no
            // audio to monitor, and no lamps for a modem that is not there.
            self.net_controls(ui);
            return;
        }
        if self.source.is_live() {
            // The line and the call: on a live window they are the controls
            // that matter and the rest is instrumentation.
            self.line_controls(ui);
            return;
        }

        self.masthead(ui, None);
        ui.add_space(4.0);
        self.faceplate(ui);
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            // A capture can be paused, restarted and slowed down, which a
            // live line cannot: that one is happening, at the rate the sound
            // card is happening at.
            let running = self.control.running.load(Ordering::Relaxed);
            if ui.button(if running { "Pause" } else { "Play" }).clicked() {
                self.control.running.store(!running, Ordering::Relaxed);
            }
            if ui.button("Restart").clicked() {
                self.control.restart.store(true, Ordering::Relaxed);
                self.control.running.store(true, Ordering::Relaxed);
                self.log.clear();
            }

            ui.separator();
            let mut speed = self.control.speed_pct.load(Ordering::Relaxed) as f32 / 100.0;
            if ui
                .add(
                    egui::Slider::new(&mut speed, 0.1..=4.0)
                        .logarithmic(true)
                        .text("speed")
                        .suffix("x"),
                )
                .changed()
            {
                self.control
                    .speed_pct
                    .store((speed * 100.0) as u32, Ordering::Relaxed);
            }

            ui.separator();
            if small_key(ui, self.tab == Tab::Scopes, "Scopes").clicked() {
                self.toggle_scopes();
            }
            ui.separator();
            self.audio_controls(ui);
            ui.separator();
            self.scope_range(ui);
        });
    }

    /// The modulations, fastest first, as the mode box lists them: which
    /// carrier each is, and what it is called there.
    ///
    /// A modulation and nothing else. The rate is the modem's to find: every
    /// one of these settles on the fastest the line will carry, and a ceiling
    /// set on purpose is in the Advanced window with the rest of AT+MS.
    const MODES: [(usize, &'static str); 25] = [
        (7, "V.92"),
        (5, "V.90"),
        (22, "x2"),
        (23, "K56flex"),
        (4, "V.34"),
        (24, "V.32terbo"),
        (3, "V.32bis"),
        (2, "V.32"),
        (1, "V.22bis"),
        (21, "V.26 ter"),
        (20, "V.26 bis"),
        (18, "V.26"),
        (19, "V.26 alt B"),
        (11, "Bell 212A"),
        (12, "Bell 202"),
        (16, "V.23"),
        (17, "V.23 half duplex"),
        (6, "V.21"),
        (0, "Bell 103"),
        // Not a Recommendation's, and only for another of its kind.
        (13, "HST"),
        (14, "HST 9600"),
        // A leased line, not a call.
        (15, "V.33"),
        // Not slower than the rest: not for the same kind of line at all.
        (8, "V.ARC"),
        (9, "V.ARC/QAM"),
        (10, "V.ARC/PCM"),
    ];

    /// How fast at most, and the three things that are simply on or off.
    ///
    /// V.250 makes this three commands across two clauses and a person does
    /// not think of it that way. What they want to say is how fast at most and
    /// whether to use the things that make a call reliable, and every one of
    /// those is one click here.
    ///
    /// Nothing new is settable that was not settable before -- the modulation
    /// box and the two windows write the same subparameters and are still
    /// there for the rest of them. What is new is that the common answer does
    /// not need a window opened to give it.
    fn call_settings(&mut self, ui: &mut egui::Ui) {
        let Source::Live(session) = &self.source else { return };
        let session = Arc::clone(session);
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));

        ui.vertical(|ui| {
            ui.label(RichText::new("modulation").monospace().color(dim));

            let mut picked = None;
            for (carrier, label) in Self::MODES {
                if ui
                    .radio(self.carrier == carrier, label)
                    .on_hover_text(Self::CARRIERS[carrier].1)
                    .clicked()
                {
                    picked = Some(carrier);
                }
            }
            if let Some(carrier) = picked {
                self.carrier = carrier;
                // No rates named. V.250 6.4.1 has an unspecified rate
                // "determined by the modulation means selected", which is
                // the whole of what is wanted: the fastest the line carries.
                self.modulation.min_rate = 0;
                self.modulation.max_rate = 0;
                self.assert_pcm_upstream(&session);
                session.type_bytes(
                    format!(
                        "{}\r",
                        self.modulation.command(Self::CARRIERS[carrier].0)
                    )
                    .as_bytes(),
                );
            }

            // What makes V.92 more than V.90 with a quicker start. Both ends
            // have to want it, and the calling side sends it without an echo
            // canceller or a clock of its own to follow, so there is a way to
            // have V.92 without it.
            let v92 = Self::CARRIERS[self.carrier].0 == "V92";
            let mut pcm_up = self.pcm_up;
            if ui
                .add_enabled(v92, egui::Checkbox::new(&mut pcm_up, "PCM upstream"))
                .on_hover_text(
                    "V.92 only: PCM going up the line as well as down. Both ends have to ask for it. \
                     Off, a V.92 call sends V.34 upstream as V.90 does. Takes effect from the next call.",
                )
                .on_disabled_hover_text("Choose V.92 above to have PCM upstream")
                .clicked()
            {
                self.pcm_up = pcm_up;
                self.assert_pcm_upstream(&session);
            }
            // The short start-up is automatic: nothing has to be pressed for
            // a second call to use it. The tick is the way to have the full
            // one every time.
            let mut quick = self.quick_connect;
            if ui
                .add_enabled(v92, egui::Checkbox::new(&mut quick, "Quick connect"))
                .on_hover_text(
                    "V.92 only: a call to somewhere a V.92 call has connected before starts up the short way, about three seconds sooner. Automatic: the first call to a place is always the full start-up. Off, every call is. Takes effect from the next call.",
                )
                .on_disabled_hover_text("Choose V.92 above to have quick connect")
                .clicked()
            {
                self.quick_connect = quick;
                session.set_quick_connect(quick);
            }
            // U.S. Robotics' own 56k of 1997, for its modems that never had
            // V.90. Only a server can offer it, and only to a caller that
            // offers V.34 and no PCM: a V.90 caller still gets V.90.
            let server = matches!(Self::CARRIERS[self.carrier].0, "V90" | "V92");
            let mut x2 = self.x2;
            if ui
                .add_enabled(server, egui::Checkbox::new(&mut x2, "x2"))
                .on_hover_text(
                    "Answering as a V.90 or V.92 server: offer U.S. Robotics x2 to a caller that offers V.34 and no V.90, as a USR modem from before its V.90 upgrade does. Up to 56000 down, V.34 up. Mu-law lines only. Same as ATS70=1. Takes effect from the next call.",
                )
                .on_disabled_hover_text("Choose V.90 or V.92 above to offer x2 as a server")
                .clicked()
            {
                self.x2 = x2;
                session.set_x2(x2);
            }
            // Rockwell's and Lucent's 56k of 1997, before V.90. Experimental:
            // the server is tested against simulated clients only, the client
            // against Netstalgia Online's server.
            let mut k56 = self.k56;
            if ui
                .add_enabled(server, egui::Checkbox::new(&mut k56, "K56flex"))
                .on_hover_text(
                    "Experimental. Answering as a V.90 or V.92 server: open the call with V.8 bis and offer K56flex, to a Rockwell or Lucent modem from before its V.90 upgrade. A caller without K56flex hears the answer tone about 2 s later and connects as it would. Calling: select K56flex when the server offers it in V.8 bis, as Netstalgia Online does. Up to 56000 down, V.34 up. Mu-law lines only. Same as ATS71=9. Takes effect from the next call.",
                )
                .on_disabled_hover_text("Choose V.90 or V.92 above to use K56flex")
                .clicked()
            {
                self.k56 = k56;
                session.set_k56(k56);
            }

            ui.separator();

            // V.250 6.4.1: with automode on, the box above is where the call
            // starts rather than where it ends up.
            let mut automode = self.modulation.automode;
            if ui
                .checkbox(&mut automode, "V.8")
                .on_hover_text(
                    "Negotiate the modulation with the far end (AT+MS <automode>). Off means the one chosen above and nothing else.",
                )
                .clicked()
            {
                self.modulation.automode = automode;
                session.type_bytes(
                    format!(
                        "{}\r",
                        self.modulation.command(Self::CARRIERS[self.carrier].0)
                    )
                    .as_bytes(),
                );
            }

            let mut protect = self.protection.wants_error_control();
            if ui
                .checkbox(&mut protect, "V.42")
                .on_hover_text(
                    "Error control: what arrives is what was sent, or the call ends (AT+ES).",
                )
                .clicked()
            {
                // 3 is the Recommendation's own default and the one the
                // window's first radio button offers: ask the far end first.
                self.protection.request = if protect { 3 } else { 0 };
                for line in self.protection.commands() {
                    session.type_bytes(format!("{line}\r").as_bytes());
                }
            }

            // V.42bis rides on LAPM and has nowhere else to be, so without
            // error control there is nothing for this to be checked against.
            let mut compress = self.protection.compress && protect;
            let response = ui
                .add_enabled(protect, egui::Checkbox::new(&mut compress, "compress"))
                .on_hover_text(
                    "Compression, which needs error control underneath it (AT+DS).",
                )
                .on_disabled_hover_text(
                    "V.44 and V.42bis both ride on LAPM and there is nowhere \
                     else for them to be, so error control off is compression \
                     off. Both are offered and the far end picks the one it \
                     knows; V.44 is much the better of the two on text.",
                );
            if response.clicked() {
                self.protection.compress = compress;
                for line in self.protection.commands() {
                    session.type_bytes(format!("{line}\r").as_bytes());
                }
            }

            ui.separator();
            ui.label(
                RichText::new(self.modulation.command(Self::CARRIERS[self.carrier].0))
                    .monospace()
                    .color(dim),
            );
        });
    }

    /// The call's card, laid out as DecSAT lays out a DVB carrier's.
    ///
    /// A title bar in the modulation's colour -- lit on a call that is up,
    /// half lit while it is coming up, grey with no call -- naming the
    /// modulation and the state, with the symbol rate and the bit rate at the
    /// right. Under it what the receiver is slicing, large, and beside that
    /// how much it has in hand; a bar of the same; and then the receive
    /// chain, a line a stage with a health dot, on a rule down the left.
    fn call_card(&self, ui: &mut egui::Ui, measured: Option<scopes::Measured>) {
        let f = &self.frame;
        let grey = theme::ink(Color32::from_rgb(110, 115, 130));
        let connected = f.state == telemetry::CallState::Connected;
        let coming_up = matches!(
            f.state,
            telemetry::CallState::Negotiating | telemetry::CallState::Training
        );
        let (standard, baud, about) = family(f.modulation);
        let standard = theme::ink(standard);
        let colour = match f.state {
            telemetry::CallState::Connected => standard,
            telemetry::CallState::Idle => grey,
            _ => standard.gamma_multiply(0.55),
        };

        // ---- the title bar
        let title = if f.modulation == "-" {
            f.state.label().to_owned()
        } else {
            format!("{} · {}", f.modulation, f.state.label())
        };
        let bar = egui::Frame::new()
            .fill(colour.gamma_multiply(0.15))
            .inner_margin(egui::Margin { left: 8, right: 8, top: 3, bottom: 3 })
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(title).monospace().size(14.0).strong().color(colour));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("bit/s").size(11.0).color(theme::dim()));
                        ui.label(
                            RichText::new(f.bit_rate.map_or("–".to_owned(), |r| r.to_string()))
                                .monospace()
                                .size(20.0)
                                .color(theme::bright()),
                        );
                        // V.34 has no one symbol rate: phase 2 chooses it for
                        // the call, and the far modem's panel has it as the
                        // first figure of what comes to this end (INFO1,
                        // V.34 10.1.2.3.4).
                        let baud = baud.or_else(|| {
                            let (_, words) = f.distant.iter().find(|(label, _)| *label == "V.34 to this end")?;
                            words.split(" symbols/s").next()?.trim().parse().ok()
                        });
                        if let Some(baud) = baud {
                            ui.add_space(10.0);
                            ui.label(RichText::new("Bd").size(11.0).color(theme::dim()));
                            ui.label(
                                RichText::new(baud.to_string()).monospace().size(16.0).color(theme::bright()),
                            );
                        }
                    });
                });
            })
            .response;
        ui.painter()
            .hline(bar.rect.x_range(), bar.rect.bottom(), egui::Stroke::new(2.0, colour));
        if !about.is_empty() {
            bar.on_hover_text(about);
        }
        ui.add_space(4.0);

        // ---- what is being sliced, and how much there is in hand.
        //
        // The reading is how far the receiver misses by against the gap
        // between points, and this modem gives a rate up at a quarter: so
        // the margin is the reading against that quarter, in decibels, and
        // means the same at 4800 as at 33 600. FSK has no such reading and
        // shows its slicer's quality out of a hundred.
        //
        // PCM has neither: what it has is the rate menu, which says of every
        // downstream rate whether the levels the line probe found carry it
        // with room. So its bar is the rate in use along the rates on offer,
        // ticked at the fastest one predicted clean.
        let pcm = match &self.source {
            Source::Live(session) if f.modulation == "V.90" => session.rate_menu(),
            _ => None,
        }
        .and_then(|menu| {
            use datapump::v90::analogue::Outlook;
            let now = menu.current?;
            let rate = |drn: u8| menu.rates.iter().find(|r| r.0 == drn).map(|r| r.1);
            let carried = |o: &Outlook| matches!(o, Outlook::Good | Outlook::Bad);
            let slowest = menu.rates.iter().find(|r| carried(&r.2))?.1;
            let fastest = menu.rates.iter().rfind(|r| carried(&r.2))?.1;
            let clean = menu.rates.iter().rfind(|r| r.2 == Outlook::Good).map(|r| r.1);
            Some((rate(now)?, menu.outlook(now)?, slowest, fastest, clean))
        });
        // V.92 has no rate menu's predictions, and no DIL to make them from:
        // its bar is the rate this end is receiving along the rates it could
        // be sent at, the downstream's ladder for a caller and the upstream's
        // for a server.
        let v92 = f.pcm.filter(|_| f.modulation == "V.92").zip(f.bit_rate);
        // The bar's two readings, averaged a little (see `Calm`).
        let (reception, snr_db) = (self.calm.reception, self.calm.snr_db);
        let (merit, merit_colour, fill, tick, left, right) = match (reception, f.symbol_quality()) {
            _ if v92.is_some() => {
                let (levels, rate) = v92.unwrap_or_default();
                let along = (rate.saturating_sub(levels.slowest) as f32
                    / levels.fastest.saturating_sub(levels.slowest).max(1) as f32)
                    .clamp(0.0, 1.0);
                let top = rate >= levels.fastest;
                (
                    Some(if top { "top rate" } else { "PCM" }.to_owned()),
                    theme::good(),
                    along,
                    None,
                    format!("{rate} of {} - {} bit/s", levels.slowest, levels.fastest),
                    if levels.sending { "PCM coming up" } else { "PCM coming down" },
                )
            }
            _ if pcm.is_some() => {
                use datapump::v90::analogue::Outlook;
                let (rate, outlook, slowest, fastest, clean) = pcm.unwrap_or((0, Outlook::Good, 0, 1, None));
                let along = |r: u32| {
                    (r.saturating_sub(slowest) as f32 / fastest.saturating_sub(slowest).max(1) as f32)
                        .clamp(0.0, 1.0)
                };
                let (word, c) = match (outlook, clean) {
                    (Outlook::Good, Some(clean)) if clean > rate => ("room above", theme::good()),
                    (Outlook::Good, _) => ("clean", theme::good()),
                    _ => ("tight", theme::warn()),
                };
                (
                    Some(word.to_owned()),
                    c,
                    along(rate),
                    clean.map(along),
                    format!("{rate} of {slowest} - {fastest} bit/s"),
                    match clean {
                        Some(_) => "tick: fastest clean",
                        None => "none predicted clean",
                    },
                )
            }
            (Some(miss), _) if miss > 0.0 => {
                let db = 20.0 * (0.25 / miss).log10();
                let c = margin_colour(db as f32);
                (
                    Some(format!("{db:+5.1} dB")),
                    c,
                    (1.0 - miss / 0.5).clamp(0.0, 1.0) as f32,
                    Some(0.5),
                    format!("missing by {miss:.2} of the gap between points"),
                    "retrains at 0.25",
                )
            }
            (_, Some(q)) => {
                let c = if q >= 80 {
                    theme::good()
                } else if q >= 50 {
                    theme::warn()
                } else {
                    theme::bad()
                };
                (
                    Some(format!("Q {q}")),
                    c,
                    q as f32 / 100.0,
                    None,
                    format!("slicer margin {q} of 100"),
                    "0 is a coin flip",
                )
            }
            // Neither, but the receiver's own error against its decisions:
            // as decibels, so a tighter constellation is a larger number.
            // V.ARC: the ratio its receiver measured, against the most any
            // of its grids can use, which is 80 dB for sixteen million
            // points. How good is good depends on the grid, so the colour
            // only says whether there is a line at all.
            // Both of these have a margin point when the grid is a QAM one:
            // the tick, and the colour is the room above it.
            _ if snr_db.is_some() && f.modulation.starts_with("V.ARC") => {
                let db = snr_db.unwrap_or(0.0);
                let point = margin_point_db(f.tones);
                let c = match point {
                    Some(point) => margin_colour(db - point),
                    None if db >= 12.0 => theme::good(),
                    None if db >= 6.0 => theme::warn(),
                    None => theme::bad(),
                };
                (
                    Some(format!("{db:.1} dB")),
                    c,
                    (db / 80.0).clamp(0.0, 1.0),
                    point.map(|p| (p / 80.0).clamp(0.0, 1.0)),
                    match point {
                        Some(point) => over_the_margin_point(db - point),
                        None => format!("Es/N0 {db:.1} dB: a symbol against the noise under it"),
                    },
                    if point.is_some() { "tick: margin point" } else { "scale 0 - 80 dB" },
                )
            }
            _ if snr_db.is_some() => {
                let db = snr_db.unwrap_or(0.0);
                // A bare "QAM" is V.34's data mode, and V.90's V.34 upstream:
                // always trellis coded, so its margin point is lower by what
                // the code gives.
                let trellis = if f.symbol_label == "QAM" { V34_TRELLIS_DB } else { 0.0 };
                let point = margin_point_db(f.tones).filter(|_| f.symbol_label != "2FSK").map(|p| p - trellis);
                let c = match point {
                    Some(point) => margin_colour(db - point),
                    None if db >= 20.0 => theme::good(),
                    None if db >= 12.0 => theme::warn(),
                    None => theme::bad(),
                };
                (
                    Some(format!("{db:.1} dB")),
                    c,
                    (db / 60.0).clamp(0.0, 1.0),
                    point.map(|p| (p / 60.0).clamp(0.0, 1.0)),
                    match point {
                        Some(point) => over_the_margin_point(db - point),
                        None => format!("decisions {db:.1} dB clear of the error"),
                    },
                    if point.is_some() { "tick: margin point" } else { "scale 0 - 60 dB" },
                )
            }
            _ => {
                let left = match f.state {
                    telemetry::CallState::Idle => "no call".to_owned(),
                    _ if f.line_phase != "-" => f.line_phase.to_owned(),
                    state => format!("{}…", state.label()),
                };
                (None, grey, 0.0, None, left, "")
            }
        };
        let has_symbols = f.symbol_label != "-";
        // V.34 calls its modulation QAM and no more, since the size is
        // whatever the rate needs: said with the size, as the others are.
        let shape = if f.symbol_label == "QAM" {
            format!("{}QAM", f.tones)
        } else if f.symbol_label == "PCM" {
            // The same for PCM: how many levels the rate in use is sent on.
            format!("{}PCM", f.tones)
        } else {
            f.symbol_label.to_owned()
        };
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if has_symbols { shape.as_str() } else { "–" })
                    .monospace()
                    .size(26.0)
                    .color(if has_symbols { colour } else { grey }),
            );
            // The code rate, for a mode that has a code and changes it: data
            // octets over octets a codeword.
            // As a decimal: 227/243 says nothing at a glance and 0.93 does.
            // The line under "Error control" has the code itself.
            let code = f.code.filter(|c| c.0 > 0).map(|(n, k)| format!("code {:.2}", f64::from(k) / f64::from(n)));
            if merit.is_some() || code.is_some() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(merit) = &merit {
                        ui.label(RichText::new(merit).monospace().size(18.0).color(merit_colour));
                    }
                    if let Some(code) = &code {
                        ui.label(RichText::new(code).monospace().size(18.0).color(colour));
                    }
                });
            }
        })
        .response
        .on_hover_text(
            "Left: what the receiver is slicing. Right: what it has in hand. On a \
             constellation that is the margin: how far it misses by, against the quarter \
             of the gap between points at which this modem gives the rate up, in decibels. \
             Under 0 dB it retrains; within 3 dB a burst of noise will make it. Where the \
             receiver gives a signal to noise instead, the tick is the margin point: the \
             ratio at which the error is that same quarter of the gap, for this many points, \
             less what V.34's trellis code gives (6 dB) on a V.34 data call.",
        );

        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 10.0), egui::Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, 0.0, READOUT);
        if fill > 0.0 {
            let lit = egui::Rect::from_min_max(
                rect.min,
                egui::pos2(rect.left() + rect.width() * fill, rect.bottom()),
            );
            p.rect_filled(lit, 0.0, merit_colour);
        }
        if let Some(t) = tick {
            let x = rect.left() + rect.width() * t;
            p.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(x - 1.0, rect.top() - 3.0),
                    egui::pos2(x + 1.0, rect.bottom() + 3.0),
                ),
                0.0,
                theme::bright(),
            );
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(left).size(12.0).color(theme::dim()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(right).size(12.0).color(theme::dim()));
            });
        });
        // Who is at the other end, as it said itself: in a line, then the
        // octets of its V.8 menu and the maker code of V.8 bis, where there
        // were any (see `Modem::distant`). The panel of the far modem has
        // the same rows among the rest; here they are with the mode they
        // explain.
        for (name, hover) in [
            ("far end", "What the far end said it can be, from its V.8 menu and its V.8 bis list"),
            ("far JM", "The octets of the far end's JM as they were on the line, without the synchronisation (V.8 clause 5)"),
            ("far CM", "The octets of the far end's CM as they were on the line, without the synchronisation (V.8 clause 5)"),
            ("far maker", "The first block of the far end's V.8 bis non-standard field (8.5): the T.35 country code and the provider code"),
            ("far guess", "Who made the far end, deduced from what only one maker's modems do. A guess with its reason: no modem says its name"),
            ("V.8", "The steps of V.8 on this fax call, in the order they happened: the answer tone ANSam, the call menu CM, the joint menu JM, and CJ that ends the call menu"),
            ("V.8 offered", "The calling fax's call menu (CM): what the call is for, and every modulation it has"),
            ("V.8 agreed", "The joint menu (JM): what the two ends have in common. V.34 half-duplex here makes the call Super G3"),
        ] {
            if let Some((_, words)) = f.distant.iter().find(|(label, _)| *label == name) {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new(name).size(12.0).color(theme::dim()));
                    let text = RichText::new(words).size(12.0).color(theme::bright());
                    let prose = name == "far end" || name == "far guess" || name.starts_with("V.8");
                    ui.label(if prose { text } else { text.monospace() });
                })
                .response
                .on_hover_text(hover);
            }
        }

        // And what answered the SIP call, where the line is one: the far
        // end's Server or User-Agent header. A gateway as often as a modem.
        let agent = match &self.source {
            Source::Live(session) => session.state().sip.and_then(|progress| progress.agent),
            _ => None,
        };
        if let Some(agent) = agent {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new("far SIP").size(12.0).color(theme::dim()));
                ui.label(RichText::new(agent).size(12.0).color(theme::bright()));
            })
            .response
            .on_hover_text(
                "What the far end's SIP software calls itself: the Server header of its answer to the INVITE, or the User-Agent header of its own (RFC 3261 20.35, 20.41)",
            );
        }

        // ---- the receive chain
        ui.add_space(6.0);
        let chain = ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.vertical(|ui| {
                // The line: what is arriving, before anything is made of it.
                // Averaged over a second or so, except what is clipped: a
                // figure that moves five times a second is not read, and a
                // clipped sample is news the moment it happens.
                let level = self.calm.level_db;
                let wave = scopes::wave(&f.waveform);
                let clipped = wave.map_or(0, |w| w.clipped);
                let mut text = format!("{level:.1} dBFS");
                if wave.is_some_and(|w| w.rms_db > -100.0) {
                    text.push_str(&format!(
                        " · peaks {:.1} · crest {:.1} dB",
                        self.calm.peak_db,
                        self.calm.peak_db - self.calm.rms_db
                    ));
                }
                let health = if clipped > 0 {
                    text.push_str(&format!(" · {clipped} clipped"));
                    theme::bad()
                } else if level > -3.0 {
                    text.push_str(" · too hot");
                    theme::bad()
                } else if level > -12.0 {
                    text.push_str(" · hot");
                    theme::warn()
                } else if level < -70.0 {
                    text.push_str(if f.symbol_label == "T.38" { " · silent, as T.38 is" } else { " · silent" });
                    grey
                } else {
                    theme::good()
                };
                stage(ui, health, "Line", text).on_hover_text(
                    "The received level, the largest sample and the crest factor, averaged \
                     over about a second. A modem receiving above -10 dBFS is almost \
                     certainly clipping somewhere upstream.",
                );

                // The carrier, and what the spectrum says is there.
                let seen = measured.map(|m| {
                    format!(
                        "strongest at {:.0} Hz, {:.0} dB over the floor\n{:.0} - {:.0} Hz occupied",
                        m.peak_hz,
                        m.peak_db - m.floor_db,
                        m.low_hz,
                        m.high_hz
                    )
                });
                match (f.carrier, seen) {
                    (true, Some(seen)) => stage(ui, theme::good(), "Carrier", format!("detected · {seen}")),
                    (true, None) => stage(ui, theme::good(), "Carrier", "detected\nnothing over the noise to measure".into()),
                    (false, Some(seen)) => stage(ui, grey, "Carrier", format!("none · {seen}")),
                    (false, None) => stage(ui, grey, "Carrier", "none\nnothing over the noise".into()),
                };

                // Where the start-up has got to.
                let phase = if f.line_phase == "-" { "\n–".to_owned() } else { format!("\n{}", f.line_phase) };
                match self.connected_at {
                    Some(since) if connected => {
                        let secs = since.elapsed().as_secs();
                        stage(
                            ui,
                            theme::good(),
                            "Start-up",
                            format!("done · {}:{:02} in data{phase}", secs / 60, secs % 60),
                        )
                    }
                    _ if coming_up => stage(ui, theme::warn(), "Start-up", format!("{}{phase}", f.state.label())),
                    _ => stage(ui, grey, "Start-up", format!("{}{phase}", f.state.label())),
                };

                // The demodulator: what it slices and how well.
                let shown = f.symbols.len() + f.constellation.len();
                if f.symbol_label == "T.38" {
                    stage(ui, theme::good(), "Demodulator", "none: the fax is on T.38
the page comes as packets, with no line signal".into());
                } else if has_symbols {
                    // PCM's are levels and samples: there is no plane for
                    // them to be points on.
                    let pcm = f.symbol_label == "PCM";
                    let mut text = format!(
                        "{shape} · {} {}",
                        f.tones,
                        if pcm { "levels" } else { "points" }
                    );
                    text.push_str(&format!(
                        "\n{shown} {} on the scope",
                        if pcm { "samples" } else { "symbols" }
                    ));
                    let health = match (f.reception, f.symbol_quality()) {
                        (Some(miss), _) => {
                            text.push_str(&format!(" · reading {miss:.2} of the gap"));
                            if miss < 0.25 { theme::good() } else { theme::warn() }
                        }
                        (None, Some(q)) => {
                            text.push_str(&format!(" · quality {q}"));
                            if q >= 50 { theme::good() } else { theme::warn() }
                        }
                        _ if f.snr_db.is_some() => {
                            let db = self.calm.snr_db.or(f.snr_db).unwrap_or(0.0);
                            text.push_str(&format!(" · error {db:.1} dB down"));
                            if db >= 12.0 { theme::good() } else { theme::warn() }
                        }
                        _ if shown > 0 => theme::good(),
                        _ => grey,
                    };
                    stage(ui, health, "Demodulator", text);
                } else {
                    stage(ui, grey, "Demodulator", "no symbols\n–".into());
                }

                // What the echo canceller is doing, which on a two-wire pair
                // decides everything and is otherwise invisible: a
                // constellation full of noise looks the same whether the noise
                // is the line or this modem listening to itself.
                if let Some(db) = f.echo_loss_db {
                    let ms = |samples: f64| samples * 1000.0 / f.sample_rate;
                    let found = match f.echo_at {
                        Some((delay, strength)) if f.echo_moved != 0 => format!(
                            "reflection at {:.0} ms ({:.0} in training), {strength:.2} strong",
                            ms(delay as f64 + f.echo_moved as f64),
                            ms(delay as f64)
                        ),
                        Some((delay, strength)) => {
                            format!("reflection at {:.0} ms, {strength:.2} strong", ms(delay as f64))
                        }
                        None => "reflection not found".into(),
                    };
                    // In data the far end is in what arrives and in what is
                    // left, so a figure in decibels reads near 0 dB there
                    // whatever the canceller does. What training reached
                    // means something, and so does what has happened to the
                    // echo since: whether it moved, and whether it is still
                    // where the taps read it.
                    let (shown, text) = match f.echo_trained_db {
                        Some(trained) if f.bit_rate.is_some() => {
                            let since = match (f.echo_network_gain, f.echo_moves) {
                                (Some(0.0), _) => "echo gone from its place, looking".to_owned(),
                                (_, 0) => "echo held in place".to_owned(),
                                (_, 1) => "echo moved once, followed".to_owned(),
                                (_, n) => format!("echo moved {n} times, followed"),
                            };
                            (trained, format!("took out {trained:.1} dB in training · {since}\n{found}"))
                        }
                        _ => (db, format!("taking out {db:.1} dB\n{found}")),
                    };
                    let lost = f.bit_rate.is_some() && f.echo_network_gain == Some(0.0) && f.echo_at.is_some();
                    stage(
                        ui,
                        if shown >= 6.0 && f.echo_at.is_some() && !lost { theme::good() } else { theme::warn() },
                        "Echo canceller",
                        text,
                    );
                }

                // The rates, both ways: V.34 settles each separately.
                let bps = |r: Option<u32>| r.map_or("–".to_owned(), |r| r.to_string());
                stage(
                    ui,
                    if f.bit_rate.is_some() { theme::good() } else { grey },
                    "Rates",
                    format!("receiving {} · sending {} bit/s", bps(f.bit_rate), bps(f.tx_bit_rate)),
                );

                // PCM's power is the constellation's and not a setting: data
                // can be a long way quieter than the training before it, and
                // this says by how much and why.
                if let Some(levels) = f.pcm {
                    let change = levels.dbm0 - levels.training_dbm0;
                    stage(
                        ui,
                        theme::good(),
                        "PCM level",
                        format!(
                            "{} {:.1} dBm0 · {:+.1} dB on training\n{} levels, Ucode {} to {}",
                            if levels.sending { "sending down at" } else { "downstream at" },
                            levels.dbm0,
                            change,
                            levels.count,
                            levels.lowest,
                            levels.highest
                        ),
                    );
                }

                stage(
                    ui,
                    if f.leds.ec { theme::good() } else { grey },
                    "Error control",
                    if let (true, Some((n, k))) = (f.leds.ec, f.code.filter(|c| c.0 > 0)) {
                        format!(
                            "running: frames checked and resent\nReed-Solomon {k}/{n} · code rate {:.2} · mends {} a word",
                            f64::from(k) / f64::from(n),
                            (n - k) / 2
                        )
                    } else if f.leds.ec {
                        "running: frames checked and resent".into()
                    } else if connected {
                        "none: bytes go as the line delivers them".into()
                    } else {
                        "not up".into()
                    },
                );

                // What the stream is compressed with, each way, and what
                // that has been worth: the octets the terminal wrote
                // against the octets the line was given for them.
                if let Some((out, back, [plain_out, coded_out, plain_in, coded_in])) = f.squeeze
                    && connected
                {
                    let worth = |plain: u64, coded: u64| {
                        if coded == 0 { String::new() } else { format!(" {:.1} to 1", plain as f64 / coded as f64) }
                    };
                    let on = out != "none" || back != "none";
                    stage(
                        ui,
                        if on { theme::good() } else { grey },
                        "Compression",
                        if on {
                            format!(
                                "sending {out}{} · receiving {back}{}\n{plain_out} octets sent as {coded_out} · {plain_in} received as {coded_in}",
                                worth(plain_out, coded_out),
                                worth(plain_in, coded_in)
                            )
                        } else {
                            "none: the far end has not agreed to any".into()
                        },
                    );
                }

                // What the far end hears of this end, where it says. A
                // transmitter cannot hear its own line, so this is the only
                // way to know whether it is too loud or too faint there.
                if let Some(far) = f.far_end {
                    let health = if far.clipped > 0 {
                        theme::bad()
                    } else if far.peak_db > -1.0 || far.trim_db > 0.0 {
                        theme::warn()
                    } else {
                        theme::good()
                    };
                    let snr = if far.snr_db > 0.0 {
                        format!("Es/N0 {:.1} dB", far.snr_db)
                    } else {
                        "Es/N0 not measured yet".to_owned()
                    };
                    let clipped = match far.clipped {
                        0 => "nothing at full scale".to_owned(),
                        n => format!("{n} samples a second at full scale"),
                    };
                    let sending = if far.trim_db > 0.0 {
                        format!("this end turned down {:.1} dB", far.trim_db)
                    } else {
                        "this end at full level".to_owned()
                    };
                    stage(
                        ui,
                        health,
                        "Far end",
                        format!(
                            "hears {:.1} dBFS · peaks {:.1} · {snr}
{clipped} · {sending}",
                            far.level_db, far.peak_db
                        ),
                    );
                }

                // A V.34 call between two of these modems: how each end
                // receives the other, from the link reports on the
                // auxiliary channel. Nothing for a far end that sends none.
                if let Some(link) = f.v34_link
                    && let Some(far) = link.far
                {
                    let ours = link.ours;
                    let health = if far.margin_db < 0.0 || ours.margin_db < 0.0 || far.clipped > 0 {
                        theme::bad()
                    } else if far.margin_db < 2.0 || ours.margin_db < 2.0 {
                        theme::warn()
                    } else {
                        theme::good()
                    };
                    let line = |who: &str, x: &telemetry::LinkFigures| {
                        format!(
                            "{who}: SNR {:.1} dB ({:.0}/{:.0}/{:.0}) · margin {:+.1} dB · {} of {} · {:+.1} dB level · {} frame errors",
                            x.snr_db,
                            x.band_snr_db[0],
                            x.band_snr_db[1],
                            x.band_snr_db[2],
                            x.margin_db,
                            x.receive_rate,
                            x.best_rate,
                            x.level_db,
                            x.frame_errors
                        )
                    };
                    let acted = match link.actions {
                        0 => "no automatic action".to_owned(),
                        n => format!("{n} automatic, last {} · sending {} dB down", link.last_action, link.reduction_db),
                    };
                    stage(
                        ui,
                        health,
                        "Link reports",
                        format!("{}\n{}\n{acted}", line("this end receives", &ours), line("far end receives", &far)),
                    );
                }

                let (rx_rate, tx_rate) = self.byte_rates();
                stage(
                    ui,
                    if connected { theme::good() } else { grey },
                    "Data",
                    // In kbit/s, the unit of the connect rate, so the two
                    // compare at a glance: 8 bits to the byte, 1000 to the k.
                    format!("{:.1} kbit/s in · {:.1} kbit/s out", rx_rate * 8.0 / 1000.0, tx_rate * 8.0 / 1000.0),
                );

                if let Some(phase) = f.fax_phase {
                    let mut text = phase.to_owned();
                    if f.fax_rate > 0 {
                        text.push_str(&format!(" · {} bit/s", f.fax_rate));
                    }
                    if f.fax_sheet > 0 {
                        text.push_str(&format!(" · page {} of {}", f.fax_sheet, f.fax_sheets.max(f.fax_sheet)));
                    }
                    if f.fax_lines > 0 {
                        text.push_str(&format!(" · {} lines", f.fax_lines));
                    }
                    if f.fax_coding != "-" {
                        text.push_str(&format!(" · {}", f.fax_coding));
                    }
                    if f.fax_error_correction {
                        text.push_str(" · ECM");
                    }
                    match &f.fax_trouble {
                        Some(trouble) => stage(ui, theme::bad(), "Fax", format!("{text} · {trouble}")),
                        None => stage(ui, theme::good(), "Fax", text),
                    };
                }

                let dropped = self.rx.dropped_frames();
                let mut text = format!(
                    "{:.0} spectra a second · {:.0} Hz · {dropped} frame{} dropped",
                    1.0 / self.row_secs,
                    f.sample_rate,
                    if dropped == 1 { "" } else { "s" }
                );
                if self.monitor.is_some() {
                    text.push_str(&format!(
                        "\nmonitor {} underruns, {} overruns",
                        self.sink.underruns(),
                        self.sink.overruns()
                    ));
                }
                stage(ui, grey, "Display", text);
            });
        });
        let r = chain.response.rect;
        ui.painter().vline(r.left() + 2.0, r.y_range(), egui::Stroke::new(2.0, BEZEL));

        // V.90's rate by hand: every rate, green where the DIL -- and data
        // mode since -- predict it reads cleanly and red where they predict
        // it will not, and any of them to be had. In data mode a choice is a
        // rate renegotiation (9.6); before it, the rate the next start-ups
        // ask for, which is the only way to try a rate on a far end that
        // never lets a call reach data mode at the one it was given.
        //
        // V.34's rates by hand under it, the same way: the highest data rate
        // either way, which in data mode is a rate renegotiation (11.6), and
        // the one symbol rate, which only phase 2 settles and so is a retrain
        // on a call that is up. And a retrain by hand beside them. V.34's is
        // the full one (11.5), back through phase 2; the button is there only
        // on a V.34 call that is up, since that is the only place a retrain
        // means anything. A V.ARC call has one too: it starts its line again,
        // with the turns that learn each end's echo if it began with them.
        if let Source::Live(session) = &self.source {
            let v90 = f.modulation == "V.90";
            let v92 = f.modulation == "V.92";
            let v34 = f.modulation == "V.34";
            ui.add_space(6.0);
            if v90 || v92 || !connected {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("PCM down").color(theme::dim()));
                    if let Some(drn) = Self::rate_menu(ui, session, v90 && connected) {
                        session.choose_rate(drn);
                    }
                    if v92 || !connected {
                        ui.label(RichText::new("up").color(theme::dim()));
                        if let Some(drn) = Self::upstream_menu(ui, session) {
                            session.choose_upstream(drn);
                        }
                    }
                });
            }
            ui.horizontal(|ui| {
                if v34 || !connected {
                    let now = if v34 && connected { [f.bit_rate, f.tx_bit_rate] } else { [None, None] };
                    ui.label(RichText::new("V.34").color(theme::dim()));
                    if let Some(rate) = Self::v34_rate_menu(ui, session, now) {
                        session.choose_v34_rate(rate);
                    }
                    ui.label(RichText::new("symbols").color(theme::dim()));
                    if let Some(rate) = Self::v34_symbol_menu(ui, session) {
                        session.choose_v34_symbol_rate(rate);
                    }
                }
                let varc = f.modulation.starts_with("V.ARC");
                if ui
                    .add_enabled(connected && (f.modulation == "V.34" || varc), egui::Button::new("Retrain"))
                    .on_hover_text(if varc {
                        "V.ARC: tell the far end, and start the line again on the same \
                         call. On one pair of wires each end learns its echo again with \
                         the line to itself, which takes about 5 s. The call also does \
                         this by itself when its echo moves, as after a sound underrun"
                    } else {
                        "V.34 11.5: send the retrain tone and go back through \
                         phase 2, measuring the line again and training on \
                         what it will carry now -- on the same call"
                    })
                    .clicked()
                {
                    session.retrain();
                }
            });
        }
    }

    /// The V.34 data rate menu: 33 600 down to 2400 bit/s, the fastest first,
    /// and the one pinned selected. `now` is the receive and transmit rates
    /// of a V.34 call in data mode, marked in the list. Nothing is predicted
    /// of any of them: the far end's MP sets a ceiling too, and the line
    /// decides what holds.
    fn v34_rate_menu(ui: &mut egui::Ui, session: &live::Session, now: [Option<u32>; 2]) -> Option<Option<u8>> {
        let pinned = session.v34_rate_pinned();
        let shown = match pinned {
            Some(r) => format!("{} max", u32::from(r) * 2400),
            None => "auto".to_owned(),
        };
        let mut chosen = None;
        egui::ComboBox::from_id_salt("v34_rate")
            .selected_text(RichText::new(shown).monospace())
            .width(110.0)
            .height(420.0)
            .show_ui(ui, |ui| {
                if ui.selectable_label(pinned.is_none(), RichText::new("auto: the line chooses").monospace()).clicked() {
                    chosen = Some(None);
                }
                for r in (1..=14u8).rev() {
                    let bps = u32::from(r) * 2400;
                    let mark = match (now[0] == Some(bps), now[1] == Some(bps)) {
                        (true, true) => " now",
                        (true, false) => " now rx",
                        (false, true) => " now tx",
                        (false, false) => "",
                    };
                    let text = format!("{bps:>5}{mark}");
                    if ui.selectable_label(pinned == Some(r), RichText::new(text).monospace()).clicked() {
                        chosen = Some(Some(r));
                    }
                }
            })
            .response
            .on_hover_text(
                "The highest V.34 data rate in either direction. This end's MP allows no faster,                  and each direction runs at the lower of the two ends' MPs, so the far end can                  still choose a slower rate. On a V.34 call in data mode, choosing renegotiates                  the rate at once (V.34 11.6), which is a second or two. Otherwise the next V.34                  start-ups use it",
            );
        chosen
    }

    /// The V.34 symbol rate menu: the six of 2400 to 3429, the fastest
    /// first, and the one pinned selected.
    fn v34_symbol_menu(ui: &mut egui::Ui, session: &live::Session) -> Option<Option<datapump::v34::info::SymbolRate>> {
        use datapump::v34::info::SymbolRate;
        let pinned = session.v34_symbol_pinned();
        let shown = match pinned {
            Some(r) => format!("{} only", r.nominal()),
            None => "auto".to_owned(),
        };
        let mut chosen = None;
        egui::ComboBox::from_id_salt("v34_symbol_rate")
            .selected_text(RichText::new(shown).monospace())
            .width(90.0)
            .show_ui(ui, |ui| {
                if ui.selectable_label(pinned.is_none(), RichText::new("auto: the line probe chooses").monospace()).clicked() {
                    chosen = Some(None);
                }
                for r in SymbolRate::ALL.iter().rev().copied() {
                    let text = format!("{:>4}", r.nominal());
                    if ui.selectable_label(pinned == Some(r), RichText::new(text).monospace()).clicked() {
                        chosen = Some(Some(r));
                    }
                }
            })
            .response
            .on_hover_text(
                "The one V.34 symbol rate, in symbols a second, for both directions. Phase 2 keeps                  every other rate off: this end leaves them out of INFO1a when it answers, and                  marks them unusable in INFO1c when it calls. If the line probe finds no data                  rate at the chosen symbol rate, phase 2 chooses as usual. Only phase 2 sets the                  symbol rate, so on a V.34 call in data mode choosing retrains the line (V.34                  11.5), which is some seconds",
            );
        chosen
    }

    /// The V.92 upstream menu: 6.1's ladder, the fastest rung first, and the
    /// one pinned selected. Nothing is predicted of any of them -- the server
    /// judges the line's noise only when it is left to choose -- so trying one
    /// is how to find out.
    fn upstream_menu(ui: &mut egui::Ui, session: &live::Session) -> Option<Option<u8>> {
        use datapump::v92::{UP_RATES, up_rate};
        let pinned = session.up_pinned();
        let shown = match pinned {
            Some(drn) => format!("{} pinned", up_rate(drn)),
            None => "auto".to_owned(),
        };
        let mut chosen = None;
        egui::ComboBox::from_id_salt("v92_up_rate")
            .selected_text(RichText::new(shown).monospace())
            .width(120.0)
            .height(420.0)
            .show_ui(ui, |ui| {
                if ui.selectable_label(pinned.is_none(), RichText::new("auto: the server chooses").monospace()).clicked() {
                    chosen = Some(None);
                }
                for drn in (1..=UP_RATES as u8).rev() {
                    let text = format!("{:>5}", up_rate(drn));
                    if ui.selectable_label(pinned == Some(drn), RichText::new(text).monospace()).clicked() {
                        chosen = Some(Some(drn));
                    }
                }
            })
            .response
            .on_hover_text(
                "V.92's PCM upstream rate, 24000 to 48000 bit/s. Either end may choose: the server \
                 asks for exactly that rate, the caller allows no other. Left on auto, the server \
                 picks the fastest the line's noise allows. On a V.92 call that is up, choosing \
                 retrains the line to take it, which is some twenty seconds",
            );
        chosen
    }

    /// The V.90 rate menu: the fastest rate first, each coloured and worded
    /// by what the modem predicts of it -- nothing until a DIL has been read
    /// -- and the one in use, or the one pinned for start-ups, selected.
    /// Rates nothing carries, or the digital modem does not offer, cannot be
    /// chosen; every other can, predicted bad or not.
    fn rate_menu(ui: &mut egui::Ui, session: &live::Session, in_data: bool) -> Option<Option<u8>> {
        use datapump::v90::analogue::Outlook;
        use datapump::v90::sequences::data_rate;
        let good = theme::ink(Color32::from_rgb(90, 220, 130));
        let bad = theme::ink(Color32::from_rgb(235, 105, 95));
        let grey = theme::ink(Color32::from_rgb(110, 115, 130));
        let plain = theme::ink(Color32::from_rgb(220, 225, 235));
        let menu = session.rate_menu();
        let pinned = session.rate_pinned();
        let current = menu.as_ref().and_then(|m| m.current).filter(|_| in_data);
        let shown = match (current, pinned) {
            (Some(drn), _) => format!("{} bit/s", data_rate(drn).unwrap_or(0)),
            (None, Some(drn)) => format!("{} pinned", data_rate(drn).unwrap_or(0)),
            (None, None) => "auto".to_owned(),
        };
        let mut chosen = None;
        egui::ComboBox::from_id_salt("v90_rate")
            .selected_text(RichText::new(shown).monospace())
            .width(150.0)
            .height(420.0)
            .show_ui(ui, |ui| {
                if !in_data
                    && ui
                        .selectable_label(pinned.is_none(), RichText::new("auto: the DIL chooses").monospace())
                        .clicked()
                {
                    chosen = Some(None);
                }
                for drn in (1..=u8::MAX).map_while(|d| data_rate(d).map(|_| d)).collect::<Vec<_>>().into_iter().rev() {
                    let rate = data_rate(drn).unwrap_or(0);
                    let outlook = menu.as_ref().and_then(|m| m.outlook(drn));
                    let (colour, word) = match outlook {
                        Some(Outlook::Good) => (good, "good"),
                        Some(Outlook::Bad) => (bad, "bad"),
                        Some(Outlook::Unreachable) => (grey, "no levels"),
                        Some(Outlook::NotOffered) => (grey, "not offered"),
                        None => (plain, ""),
                    };
                    let now = current == Some(drn);
                    let text = format!("{rate:>5} {word:<11}{}", if now { " now" } else { "" });
                    let selected = if in_data { now } else { pinned == Some(drn) };
                    let can = !matches!(outlook, Some(Outlook::Unreachable | Outlook::NotOffered)) && !(in_data && now);
                    let item = egui::Button::selectable(selected, RichText::new(text).monospace().color(colour));
                    if ui.add_enabled(can, item).clicked() {
                        chosen = Some(Some(drn));
                    }
                }
            })
            .response
            .on_hover_text(if in_data {
                "Renegotiate to another rate now (V.90 9.6). Green: the line probe, and data mode \
                 since, predict it reads cleanly. Red: predicted to make errors -- it can still be \
                 tried, and the rate watch may then fall back from it"
            } else {
                "The rate the next V.90 start-ups ask for, whatever the line probe chooses. Colours \
                 appear once a call has read its DIL: green predicted clean, red predicted to make \
                 errors, and either can be tried"
            });
        chosen
    }

    fn transcript(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("transcript").strong());
            ui.checkbox(&mut self.follow_log, "follow");
            if ui.small_button("clear").clicked() {
                self.log.clear();
                self.frozen_seq = self.rx.log_len() as u64;
            }
        });
        egui::ScrollArea::vertical()
            .stick_to_bottom(self.follow_log)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for entry in &self.log {
                    let (tag, colour) = match entry.direction {
                        Direction::FromLine => ("RX", theme::ink(Color32::from_rgb(120, 210, 255))),
                        Direction::ToLine => ("TX", theme::ink(Color32::from_rgb(250, 200, 120))),
                        Direction::ToDce => ("DTE", theme::ink(Color32::from_rgb(180, 230, 150))),
                        Direction::ToDte => ("DCE", theme::ink(Color32::from_rgb(150, 200, 240))),
                        Direction::Note => ("--", theme::ink(Color32::from_rgb(140, 145, 160))),
                    };
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("{:7.2}", entry.at.as_secs_f32()))
                                .font(FontId::monospace(11.0))
                                .color(theme::ink(Color32::from_rgb(110, 115, 130))),
                        );
                        ui.label(
                            RichText::new(format!("{tag:>3}"))
                                .font(FontId::monospace(11.0))
                                .color(colour),
                        );
                        ui.label(
                            RichText::new(&entry.text)
                                .font(FontId::monospace(12.0))
                                .color(theme::ink(Color32::from_rgb(215, 220, 230))),
                        );
                    });
                }
            });
    }

    /// The theme key at the right of the tab strip: system, dark, light.
    fn theme_button(&mut self, ui: &mut egui::Ui) {
        let next = self.theme.next();
        let about = match self.theme {
            theme::Choice::System => "Theme: as Windows is",
            theme::Choice::Dark => "Theme: dark",
            theme::Choice::Light => "Theme: light",
        };
        if ui
            .small_button(self.theme.icon())
            .on_hover_text(format!("{about}. Click for {}", next.name()))
            .clicked()
        {
            self.theme = next;
        }
    }

    /// Tell egui the theme when it changes, and read which one it draws
    /// with, before anything asks for a colour.
    fn apply_theme(&mut self, ui: &egui::Ui) {
        if self.theme_set != Some(self.theme) {
            self.theme_set = Some(self.theme);
            ui.ctx().set_theme(self.theme.preference());
        }
        theme::follow(ui);
    }

    /// The terminal and the transcript, and the strip that switches them.
    fn lower(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Terminal, "terminal");
            ui.selectable_value(&mut self.tab, Tab::Transcript, "transcript");
            if !self.source.is_telnet() {
                ui.selectable_value(&mut self.tab, Tab::Scopes, "scopes");
            }
            if self.source.is_live() {
                ui.selectable_value(&mut self.tab, Tab::Fax, "fax");
            }
            ui.selectable_value(&mut self.tab, Tab::Review, "review");
            ui.separator();
            // A socket has no command state to be in, so saying which one it
            // was in would be answering a question nobody asked.
            if self.source.is_telnet() {
                let on = self.frame.state == telemetry::CallState::Connected;
                ui.label(
                    RichText::new(if on { "online" } else { "offline" })
                        .monospace()
                        .color(if on {
                            theme::ink(Color32::from_rgb(90, 220, 130))
                        } else {
                            theme::ink(Color32::from_rgb(150, 160, 175))
                        }),
                );
            } else {
                match self.console.mode {
                    Mode::Command => ui.label(
                        RichText::new("command state")
                            .monospace()
                            .color(theme::ink(Color32::from_rgb(150, 160, 175))),
                    ),
                    Mode::Online => ui.label(
                        RichText::new("online")
                            .monospace()
                            .color(theme::ink(Color32::from_rgb(90, 220, 130))),
                    ),
                };
            }
            if self.tab == Tab::Terminal {
                ui.separator();
                // A board draws with ANSI and then stops talking, and what it
                // leaves behind is the terminal it was halfway through setting
                // up: a colour, a scrolling region, the cursor somewhere, the
                // mouse reporting to nobody. All of that is this end's state
                // and none of it survives a reset, so there is no reason to
                // drop the call to get a readable screen back.
                if ui
                    .small_button("reset")
                    .on_hover_text(
                        "Put the screen back to a plain terminal -- colours, \
                         cursor, wrapping and mouse reporting all as they \
                         started. Local, so it can be done mid-call and the \
                         far end will not know",
                    )
                    .clicked()
                {
                    self.console.term.reset();
                }
            }
            // In telnet mode this sits up with the host box instead, where
            // there is room for it.
            if self.tab == Tab::Terminal && !self.source.is_telnet() {
                self.font_controls(ui);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.theme_button(ui);
                if ui.selectable_label(self.about_open, "about").clicked() {
                    self.about_open = !self.about_open;
                }
            });
        });
        ui.separator();
        match self.tab {
            Tab::Terminal => {
                // A socket has no far end that describes itself, so there is
                // nothing to put here and the terminal takes the room.
                if !self.source.is_telnet() {
                    egui::Panel::bottom("timeline")
                        .resizable(false)
                        .exact_size(TIMELINE_H)
                        .show(ui, |ui| self.timeline(ui));
                    egui::Panel::right("distant")
                        .resizable(false)
                        .exact_size(DISTANT_W)
                        .show(ui, |ui| self.distant(ui));
                }
                if self.fit {
                    // A little short of the room, so that a rounding of the
                    // last row does not bring the scroll bars out.
                    let room = ui.available_size() - egui::vec2(4.0, 4.0);
                    self.font_size = console::fit(ui, &self.console.term, room);
                }
                egui::ScrollArea::both()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.terminal_pane(ui));
            }
            Tab::Transcript => self.transcript(ui),
            Tab::Scopes => self.scopes_pane(ui),
            Tab::Fax => self.fax_pane(ui),
            Tab::Review => self.review.ui(ui),
        }
    }

    /// What the far end has said about itself.
    ///
    /// Beside the terminal because it is about the same call and there is room
    /// there. Everything in it was said by the other modem: which modulations
    /// it has, whether it named LAPM in V.8, what it answered in the detection
    /// phase, and what it proposed in XID. None of that reaches the terminal
    /// and all of it is the answer to why a call went the way it did.
    fn distant(&self, ui: &mut egui::Ui) {
        let dim = theme::ink(Color32::from_rgb(140, 150, 165));
        let bright = theme::ink(Color32::from_rgb(220, 225, 235));
        ui.add_space(6.0);
        // Not only V.8's menu: everything the far end has said about itself
        // and everything the two ends settled, from V.8 bis to XID.
        ui.label(RichText::new("distant modem and call").strong());
        ui.add_space(4.0);
        if self.frame.distant.is_empty() {
            ui.label(
                RichText::new(
                    "Nothing said yet. A far end describes itself in V.8 bis and V.8, in phase 2's INFO sequences, in Jd and CP, in the detection phase and in XID -- and a call that gets none of the way through says nothing at all.",
                )
                .small()
                .color(dim),
            );
            return;
        }
        let font = egui::FontId::monospace(egui::TextStyle::Small.resolve(ui.style()).size);
        // A row with graded figures has an edge stripe and a dot in the
        // colour of its worst grade: blue, green, yellow, red.
        // A V.34 call fills more rows than a short window has room for.
        egui::ScrollArea::vertical()
            .id_salt("distant-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| grade::rows(ui, &self.frame.distant[..], &font, dim, bright));
    }

    /// Label for the symbol scope, as the modem itself reports it.
    fn symbol_label(&self) -> String {
        self.frame.symbol_label.to_string()
    }

    /// The symbol scope again, as large as the window it is in.
    ///
    /// The one in the panel is a couple of hundred pixels across, which is
    /// plenty for sixteen points and nowhere near it for V.34's hundreds: at
    /// that size neighbouring points of an 832-point constellation are a few
    /// pixels apart, and whether they are clusters or a smear is exactly what
    /// cannot be seen.
    fn constellation_window(&mut self, ui: &mut egui::Ui) {
        let mut open = self.constellation_open;
        egui::Window::new("constellation")
            .open(&mut open)
            .resizable(true)
            .default_size([620.0, 640.0])
            .show(ui.ctx(), |ui| {
                let label = self.symbol_label();
                let side = ui.available_width().min(ui.available_height()).max(240.0);
                scopes::symbol_scope(
                    ui,
                    &self.frame.symbols,
                    scopes::Constellation {
                        points: &self.frame.constellation,
                        tones: self.frame.tones,
                        peak: self.frame.constellation_peak,
                        pcm: (self.frame.symbol_label == "PCM").then_some(self.pcm_view),
                    },
                    &label,
                    self.frame.symbol_quality(),
                    side,
                );
            });
        self.constellation_open = open;
    }
}

/// Every setting worth carrying from one run to the next, as name and value.
///
/// The modulation is stored by its AT name rather than by its place in the
/// list, so that adding one to the list does not silently change what an older
/// file means.
fn to_remember(
    carrier: usize,
    modulation: Modulation,
    protection: Protection,
) -> crate::remembered::Remembered {
    let mut r = crate::remembered::Remembered::default();
    r.set("carrier", ScopeApp::CARRIERS[carrier].0);
    r.set("automode", modulation.automode);
    r.set("min_rate", modulation.min_rate);
    r.set("max_rate", modulation.max_rate);
    r.set("es_request", protection.request);
    r.set("es_fallback", protection.fallback);
    r.set("report_error_control", protection.report_error_control);
    r.set("v44", protection.v44);
    r.set("v44_required", protection.v44_required);
    r.set("compress", protection.compress);
    r.set("compress_required", protection.compress_required);
    r.set("max_dict", protection.max_dict);
    r.set("max_string", protection.max_string);
    r.set("report_compression", protection.report_compression);
    r
}

/// The same, backwards, starting from the defaults.
///
/// Anything missing or unreadable keeps its default, so a file written by an
/// older version -- or no file at all -- leaves the window exactly where it
/// would have been.
fn from_remembered(
    r: &crate::remembered::Remembered,
) -> (usize, Modulation, Protection) {
    let mut carrier = 1;
    let mut m = Modulation::default();
    let mut p = Protection::default();
    if let Some(name) = r.text("carrier")
        && let Some(i) = ScopeApp::CARRIERS.iter().position(|c| c.0 == name.trim_end_matches("2W"))
    {
        carrier = i;
    }
    if let Some(v) = r.get("automode") {
        m.automode = v;
    }
    if let Some(v) = r.get("min_rate") {
        m.min_rate = v;
    }
    if let Some(v) = r.get("max_rate") {
        m.max_rate = v;
    }
    // The rate boxes offer only the rates the chosen modulation has, so a pair
    // carried over from a different one has to be brought back into range
    // rather than asserted as it stands.
    //
    // Zero is left alone. V.250 6.4.1: unspecified rates "are determined by
    // the modulation means selected", so zero is the absence of a limit rather
    // than a limit that happens to be out of range, and fitting it would turn
    // "whatever this modulation can do" into a ceiling nobody asked for.
    if m.min_rate != 0 || m.max_rate != 0 {
        m.fit(carrier);
    }
    if let Some(v) = r.get("es_request") {
        p.request = v;
    }
    if let Some(v) = r.get("es_fallback") {
        p.fallback = v;
    }
    if let Some(v) = r.get("report_error_control") {
        p.report_error_control = v;
    }
    if let Some(v) = r.get("v44") {
        p.v44 = v;
    }
    if let Some(v) = r.get("v44_required") {
        p.v44_required = v;
    }
    if let Some(v) = r.get("compress") {
        p.compress = v;
    }
    if let Some(v) = r.get("compress_required") {
        p.compress_required = v;
    }
    if let Some(v) = r.get("max_dict") {
        p.max_dict = v;
    }
    if let Some(v) = r.get("max_string") {
        p.max_string = v;
    }
    if let Some(v) = r.get("report_compression") {
        p.report_compression = v;
    }
    (carrier, m, p)
}

/// A modulation's colour on the call card, its symbol rate where it has
/// only the one, and what it is in a sentence.
fn family(modulation: &str) -> (Color32, Option<u32>, &'static str) {
    const FSK: Color32 = Color32::from_rgb(240, 230, 90);
    const QAM: Color32 = Color32::from_rgb(110, 220, 110);
    const V34: Color32 = Color32::from_rgb(100, 170, 255);
    const PCM: Color32 = Color32::from_rgb(200, 150, 255);
    const FAX: Color32 = Color32::from_rgb(245, 180, 70);
    // "V.34 (no receiver)" is V.34 for this.
    let name = modulation.split(" (").next().unwrap_or(modulation);
    match name {
        "Bell 103" | "V.21" => (FSK, Some(300), "Frequency-shift keying: a pair of tones each way, 300 bit/s."),
        "V.22bis" => (QAM, Some(600), "QAM at 600 baud on two carriers, 1200 Hz calling and 2400 Hz answering."),
        "Bell 212A" => (QAM, Some(600), "Four-phase DPSK at 600 baud, 1200 Hz calling and 2400 Hz answering: V.22's modulation."),
        "Bell 202" => (FSK, Some(1200), "Frequency-shift keying, 1200 Hz mark and 2200 Hz space, one direction at a time."),
        "V.23" => (
            FSK,
            None,
            "Frequency-shift keying: 1300 Hz mark and 2100 Hz space at 1200 baud, and 390 and 450 Hz at 75 baud back.",
        ),
        "V.26" | "V.26 bis" | "V.26 ter" => {
            (QAM, Some(1200), "Four-phase DPSK at 1200 baud on 1800 Hz: the phase change carries two bits, or one at 1200 bit/s.")
        }
        "V.32" | "V.32bis" => (
            QAM,
            Some(2400),
            "Trellis-coded QAM at 2400 baud, both ways on the one 1800 Hz carrier, told apart by echo cancelling.",
        ),
        "V.34" => (V34, None, "V.34: the symbol rate and carrier are chosen by probing the line, each way separately."),
        "V.90" => (PCM, Some(8000), "PCM downstream, a codeword a network sample; V.34 upstream."),
        "V.92" => (
            PCM,
            Some(8000),
            "PCM both ways: a codeword a network sample down, and up a level on each of the server's A/D instants.",
        ),
        "V.17" | "V.29" => (FAX, Some(2400), "A fax page modulation at 2400 baud."),
        "V.27ter" => (FAX, None, "A fax page modulation: 1600 baud at 4800 bit/s, 1200 at 2400."),
        _ if name.starts_with("V.8") => (V34, None, "V.8: the two modems saying what they have."),
        _ => (theme::BRIGHT, None, ""),
    }
}

/// One stage of the call card's chain: a health dot, the stage, and what it
/// is doing in words.
///
/// The words come as lines, split at each newline, and a line is cut short
/// rather than wrapped. Wrapping is what made the card jump: the figures
/// change width as they change, a line that just fitted stops fitting, and
/// everything under it moves down a row and back up again several times a
/// second. A stage that always gives the same number of lines stays put.
fn stage(ui: &mut egui::Ui, health: Color32, name: &str, text: String) -> egui::Response {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        for (row, line) in text.split('\n').enumerate() {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (dot, _) = ui.allocate_exact_size(egui::vec2(10.0, 14.0), egui::Sense::hover());
                if row == 0 {
                    ui.painter().circle_filled(dot.center(), 4.0, health);
                    ui.label(RichText::new(name).strong().color(theme::bright()));
                }
                ui.add(egui::Label::new(RichText::new(line).color(theme::dim())).truncate());
            });
        }
        ui.add_space(2.0);
    })
    .response
}

/// One line of a `--type` script.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    /// Typed at once and Enter after it, a second before the next line: an
    /// AT command, as scripts always typed them.
    Now(Vec<u8>),
    /// `@type text` (and Enter) or `@key k` (just that): keys pressed one at
    /// a time at a person's speed.
    Type(Vec<u8>),
    /// `@wait 2.5`: seconds of nothing.
    Wait(f64),
    /// `@until text`: nothing until the line has shown that text.
    Until(String),
    /// `@tab scopes` (or terminal, transcript, fax): show that tab.
    Tab(String),
    /// `@files` and `@files off`: the file transfer window open or shut.
    Files(bool),
    /// `@network` and `@network off`: the network window open or shut.
    Network(bool),
    /// `@receive`: take a file the far end sends by ZMODEM, into the folder
    /// the file window names.
    Receive,
    /// `@login`: what Log in, then PPP does -- answer the far end's login
    /// prompts with the account in the network window and start PPP.
    /// `@login Netstalgia` chooses that PPP login first.
    LogIn(Option<String>),
    /// `@web`: carry web traffic, as the box in the network window does.
    Web,
}

fn script_step(line: &str) -> Step {
    if let Some(text) = line.strip_prefix("@until ") {
        return Step::Until(text.to_owned());
    }
    if line == "@receive" {
        return Step::Receive;
    }
    if line == "@login" {
        return Step::LogIn(None);
    }
    if let Some(name) = line.strip_prefix("@login ") {
        let name = name.trim();
        return Step::LogIn((!name.is_empty()).then(|| name.to_owned()));
    }
    if line == "@web" {
        return Step::Web;
    }
    if line == "@network" || line == "@network off" {
        return Step::Network(line == "@network");
    }
    if line == "@files" || line == "@files off" {
        return Step::Files(line == "@files");
    }
    if let Some(name) = line.strip_prefix("@tab ") {
        return Step::Tab(name.trim().to_owned());
    }
    if let Some(seconds) = line.strip_prefix("@wait ") {
        return Step::Wait(seconds.trim().parse().unwrap_or(1.0));
    }
    if let Some(text) = line.strip_prefix("@type ") {
        return Step::Type(text.bytes().chain(std::iter::once(b'\r')).collect());
    }
    if let Some(key) = line.strip_prefix("@key ") {
        return Step::Type(key.as_bytes().to_vec());
    }
    Step::Now(format!("{line}\r").into_bytes())
}

/// How long after a key the next is pressed, in milliseconds: a person
/// typing, uneven but steady, a little slower after a space.
fn key_gap(key: u8) -> u64 {
    let base = 70 + u64::from(key).wrapping_mul(37) % 80;
    if key == b' ' { base + 60 } else { base }
}

impl eframe::App for ScopeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.apply_theme(ui);
        self.poll();
        self.note_last_call();
        // Anything the last frame changed, kept for the next run. Cheap when
        // nothing moved, which is almost every frame.
        self.remember();
        scopes::request_animation(ui.ctx());
        crate::about::window(ui.ctx(), &mut self.about_open);

        // A recording being read wants the room, and nothing on the
        // faceplate is about it.
        if self.tab != Tab::Review {
            egui::Panel::top("controls").show(ui, |ui| {
                ui.add_space(4.0);
                self.controls(ui);
                ui.add_space(4.0);
            });
        }

        // A socket has no signal path, so there is nothing for the scopes to
        // show and no honest way to fill them. The terminal takes the whole
        // window instead, which is what this mode is for looking at.
        if self.source.is_telnet() {
            egui::CentralPanel::default().show(ui, |ui| self.lower(ui));
            return;
        }

        self.constellation_window(ui);
        self.dil_window(ui);

        egui::CentralPanel::default().show(ui, |ui| self.lower(ui));
    }
}

/// Whether the line the last run had open should be put back.
///
/// `asked` is whether a line was named before the line thread started. That is
/// the whole of the question about audio: a line somebody named with `--in`
/// and `--out` is one they wanted, and the pair of cables the thread opens for
/// itself when nobody has named anything is a guess -- which a line the last
/// run had open beats, since somebody chose that one.
fn should_restore(state: &live::LineState, asked: bool) -> bool {
    if asked {
        return false;
    }
    // A line that would not open is a line to be read about on the row. The
    // answer to a device that is in use is not a different line entirely.
    if state.error.is_some() {
        return false;
    }
    // Already on an account, so there is nothing to put back.
    state.sip.is_none()
}

/// One key of the keypad: an empty button, with the digit and its letters
/// painted into it at places this side chooses.
///
/// Painted rather than handed to the button as its own text, because a button
/// centres what it is given. A key with letters centres the pair, so the 2 of
/// "2 ABC" sat well to the left of the 1 above it, and what the eye followed
/// down the grid was a wandering column rather than a keypad. Here every digit
/// is placed from the left edge of its own key, the same distance on all
/// twelve, whether or not anything stands beside it.
fn key(ui: &mut egui::Ui, digit: char, letters: &str) -> egui::Response {
    // A real button underneath, so a key is lit and pressed the way every
    // other control in the window is, with nothing of that reimplemented here.
    let response = ui.add(
        egui::Button::new("").min_size(egui::vec2(KEY_W, KEY_H)),
    );
    if !ui.is_rect_visible(response.rect) {
        return response;
    }
    // The button's own text colour, so the key still lights under the mouse.
    let colour = ui.style().interact(&response).text_color();
    let rect = response.rect;
    let painter = ui.painter();
    let face = egui::FontId::proportional(DIGIT_PT);
    let at = egui::pos2(rect.left() + KEY_INSET, rect.center().y);
    let drawn = painter.text(at, egui::Align2::LEFT_CENTER, digit, face.clone(), colour);
    if letters.is_empty() {
        return response;
    }
    // Where the letters start: the room a wide digit takes, measured rather
    // than guessed at, so that they begin at one x all the way down the grid
    // instead of following the width of whichever digit is in front of them.
    let room = painter
        .layout_no_wrap("0".to_owned(), face, colour)
        .size()
        .x
        + 5.0;
    // Against the foot of the digit rather than its head. They are half the
    // size, and hung from the top they float above the digit instead of
    // sitting on the line with it.
    painter.text(
        egui::pos2(at.x + room, drawn.bottom()),
        egui::Align2::LEFT_BOTTOM,
        letters,
        egui::FontId::proportional(LETTERS_PT),
        theme::ink(Color32::from_rgb(140, 150, 165)),
    );
    response
}

/// What the number display holds after a keypad key is pressed.
///
/// `C` empties it, which on an empty display is an empty display and not a
/// mistake to be reported. Everything else is a character a telephone keypad
/// has, put where a finger puts it: at the end, whatever the text cursor in
/// the box above happens to be doing.
fn keypad(number: &str, key: char) -> String {
    if key == CLEAR {
        return String::new();
    }
    format!("{number}{key}")
}

/// The line the Call button types.
///
/// `ATD` and the number as it stands, and a carriage return to end the line.
/// Nothing is cleaned up on the way: the punctuation of a written telephone
/// number goes no further than [`sip::Account::dial_uri`], which knows which
/// of it is punctuation and which of it is an extension's name, and this side
/// of the modem is not the place to start guessing at that.
fn dial_command(number: &str) -> String {
    format!("ATD{}\r", number.trim())
}

/// An optional setting as something to type in.
///
/// The account says `None` for "not set", and a box with the word None in it
/// is a box somebody will try to delete a letter at a time. Empty is how a
/// text box says the same thing.
fn optional_shown(value: &Option<String>) -> String {
    value.clone().unwrap_or_default()
}

/// And back again. Blank means not set: an empty string kept here would go out
/// in a header as one.
///
/// What is left is kept exactly as typed rather than trimmed, because this
/// runs on every keystroke -- and a space taken off the end as it is typed is
/// a space that cannot be typed at all.
fn optional_stored(text: &str) -> Option<String> {
    (!text.trim().is_empty()).then(|| text.to_owned())
}

/// A name no account has yet.
///
/// Two sections cannot share a name -- the parser refuses the file, which is
/// how a save would fail -- so Add never makes a second account called the
/// same thing as the first.
fn unused_name(accounts: &[sip::Account]) -> String {
    let taken = |name: &str| accounts.iter().any(|a| a.name == name);
    if !taken("new account") {
        return "new account".to_owned();
    }
    (2u32..)
        .map(|n| format!("new account {n}"))
        .find(|name| !taken(name))
        .unwrap_or_default()
}

/// A small filled circle, for a state that should be seen before it is read.
fn face_key(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).size(15.0)).min_size(FACE_KEY)
}

/// The first clause of a modulation's description: its name and its rates.
///
/// What a row of the AT+MS list has room for. The whole description is the
/// row's hover text.
fn brief(label: &str) -> &str {
    let from = label.find(" - ").map_or(0, |at| at + 3);
    let end = label[from..]
        .match_indices([',', '.', ':'])
        .map(|(at, _)| from + at)
        .find(|&at| {
            // A stop ends a clause when a space follows it, and a full stop
            // only when it is not the one in "U.S. Robotics".
            let spaced = label[at + 1..].starts_with(' ');
            let initial = label[at..].starts_with('.') && label[..at].ends_with(|c: char| c.is_ascii_uppercase());
            spaced && !initial
        })
        .unwrap_or(label.len());
    &label[..end]
}

fn small_key(ui: &mut egui::Ui, lit: bool, text: &str) -> egui::Response {
    ui.add(egui::Button::new(text.to_owned()).selected(lit).min_size(SMALL_KEY))
}

fn dot(ui: &mut egui::Ui, colour: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, colour);
}

/// One labelled box in the credentials form.
fn text_row(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str, hover: &str) {
    ui.label(RichText::new(label).monospace().color(theme::ink(Color32::from_rgb(140, 150, 165))));
    ui.add(
        egui::TextEdit::singleline(value)
            .desired_width(FIELD_W)
            .hint_text(hint),
    )
    .on_hover_text(hover);
    ui.end_row();
}

/// The same for a setting the account keeps as an `Option`.
fn optional_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut Option<String>,
    hint: &str,
    hover: &str,
) {
    let mut text = optional_shown(value);
    ui.label(RichText::new(label).monospace().color(theme::ink(Color32::from_rgb(140, 150, 165))));
    if ui
        .add(
            egui::TextEdit::singleline(&mut text)
                .desired_width(FIELD_W)
                .hint_text(hint),
        )
        .on_hover_text(hover)
        .changed()
    {
        *value = optional_stored(&text);
    }
    ui.end_row();
}

/// The boxes of the credentials form: what the provider gave out first,
/// and everything that has a sensible default folded away under it.
///
/// A function of its own so that the window can go on drawing Save below it
/// whether or not there is an account to edit -- deleting the last account
/// is a change like any other and has to be writable.
fn credentials_form(ui: &mut egui::Ui, account: &mut sip::Account) {
    let dim = theme::ink(Color32::from_rgb(140, 150, 165));
    // The four things a provider actually gives out, and nothing between
    // them and the person who has been handed them.
    egui::Grid::new("sip-credentials")
        .num_columns(2)
        .spacing([10.0, 4.0])
        .show(ui, |ui| {
            text_row(
                ui,
                "name",
                &mut account.name,
                "what to call it here",
                "This end's name for the account: the heading in the \
                 file, and what the line row calls it. It never goes \
                 out on the wire",
            );
            text_row(
                ui,
                "SIP server",
                &mut account.registrar,
                "sip.provider.net",
                "Where REGISTER and INVITE are sent. The provider gives \
                 you this; add :port only for a trunk that does not use \
                 5060",
            );
            text_row(
                ui,
                "username",
                &mut account.username,
                "usually the number",
                "The SIP username from the provider, which on a trunk is \
                 usually the full number",
            );
            ui.label(RichText::new("password").monospace().color(dim));
            ui.add(
                egui::TextEdit::singleline(&mut account.password)
                    .desired_width(FIELD_W)
                    .password(true),
            )
            .on_hover_text(
                "The SIP password from the provider's portal -- not the \
                 one you log in to the portal with. It is kept in the \
                 account file in clear text, and there is no alternative \
                 to that: SIP digest authentication computes its answer \
                 from the password itself, so whatever is stored has to \
                 be usable as the password is. The file is as private as \
                 your profile directory and no more private than that",
            );
            ui.end_row();
            ui.label(RichText::new("transport").monospace().color(dim));
            ui.horizontal(|ui| {
                for (transport, label) in [
                    (sip::Transport::Udp, "UDP"),
                    (sip::Transport::Tcp, "TCP"),
                ] {
                    ui.radio_value(&mut account.transport, transport, label);
                }
            })
            .response
            .on_hover_text(
                "How the SIP messages themselves travel; the audio is RTP \
                 over UDP either way. UDP is what nearly every trunk \
                 expects. TCP is for a trunk that insists on it, or for \
                 one where a long INVITE is being fragmented and dropped \
                 on the way",
            );
            ui.end_row();
        });

    // Everything with a default that is right for an ordinary trunk, which
    // is everything else.
    egui::CollapsingHeader::new("rarely needed")
        .id_salt("sip-rarely-needed")
        .show(ui, |ui| {
            egui::Grid::new("sip-rest")
                .num_columns(2)
                .spacing([10.0, 4.0])
                .show(ui, |ui| {
                    // The domain is the server's host unless somebody says
                    // otherwise, which is what leaving the line out of the file
                    // means. An empty box says the same thing, and the hint says
                    // what will be used -- rather than the host typed out twice,
                    // in two places that then have to be kept in step.
                    let host = sip::uri::split_host_port(&account.registrar).0;
                    if account.domain.is_empty() {
                        account.domain.clone_from(&host);
                    }
                    let mut domain = if account.domain == host {
                        String::new()
                    } else {
                        account.domain.clone()
                    };
                    ui.label(RichText::new("domain").monospace().color(dim));
                    let hint = if host.is_empty() {
                        "the server's host".to_owned()
                    } else {
                        host.clone()
                    };
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut domain)
                                .desired_width(FIELD_W)
                                .hint_text(hint),
                        )
                        .on_hover_text(
                            "The domain in our own address. Empty is the \
                             server's host, which is right unless the \
                             provider has said otherwise -- so clearing \
                             the box puts it back to following the server",
                        )
                        .changed()
                    {
                        account.domain = if domain.trim().is_empty() {
                            host.clone()
                        } else {
                            domain
                        };
                    }
                    ui.end_row();
                    optional_row(
                        ui,
                        "auth username",
                        &mut account.auth_username,
                        "only if it differs",
                        "For a trunk that authenticates you as something \
                         other than the username, which some do. Empty \
                         authenticates as the username",
                    );
                    optional_row(
                        ui,
                        "display name",
                        &mut account.display,
                        "what the far end shows",
                        "The name shown to the far end, where anything \
                         shows it at all. Empty sends none",
                    );
                    optional_row(
                        ui,
                        "outbound proxy",
                        &mut account.outbound_proxy,
                        "only if the provider names one",
                        "Where requests actually go, for a provider that \
                         names a proxy apart from the registrar -- often \
                         one machine out of several a name resolves to. \
                         Empty sends them to the server above",
                    );
                    ui.label(RichText::new("register").monospace().color(dim));
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut account.register, "register with it")
                            .on_hover_text(
                                "A trunk wants a registration before it \
                                 will take a call. A PBX on the local \
                                 network usually does not: it knows this \
                                 machine's address already and will take \
                                 an INVITE from it",
                            );
                        ui.add_enabled(
                            account.register,
                            egui::DragValue::new(&mut account.expires)
                                .range(60..=7200)
                                .suffix(" s"),
                        )
                        .on_hover_text(
                            "How long a registration is asked to last. The \
                             registrar may grant less, and what it grants \
                             is what the next refresh goes by (RFC 3261 \
                             10.2.4)",
                        );
                    });
                    ui.end_row();
                    ui.label(RichText::new("linear").monospace().color(dim));
                    ui.checkbox(&mut account.linear, "offer linear PCM ahead of G.711")
                        .on_hover_text(
                            "L16 at 48, 44.1, 16 and 8 kHz, on one channel or two: what \
                             softphones list as LPCM. Sixteen-bit samples that arrive \
                             exactly as sent, which V.ARC uses as the data itself. A \
                             far end that has none of them answers with G.711 and the \
                             call is as it was; a trunk will never agree to it",
                        );
                    ui.end_row();
                    ui.label(RichText::new("law").monospace().color(dim));
                    ui.horizontal(|ui| {
                        // Both are offered either way; this is the order they
                        // are offered in, and the far end takes the first it has.
                        let mu = account.laws.first() != Some(&sip::Law::A);
                        if ui.radio(mu, "mu-law first").clicked() {
                            account.laws = vec![sip::Law::Mu, sip::Law::A];
                        }
                        if ui.radio(!mu, "A-law first").clicked() {
                            account.laws = vec![sip::Law::A, sip::Law::Mu];
                        }
                    })
                    .response
                    .on_hover_text(
                        "Which G.711 law to offer first. It matters here \
                         more than it would on a telephone call: a V.90 \
                         server's codewords are mu-law, so mu-law is the \
                         law that needs no conversion anywhere on the \
                         path, and every conversion is a codeword that \
                         comes out as a different one",
                    );
                    ui.end_row();
                    ui.label(RichText::new("ptime").monospace().color(dim));
                    ui.add(
                        egui::DragValue::new(&mut account.ptime_ms)
                            .range(10..=40)
                            .suffix(" ms"),
                    )
                    .on_hover_text(
                        "Milliseconds of audio in each packet. 20 is what \
                         everything at the far end expects and what the \
                         jitter buffer is sized around",
                    );
                    ui.end_row();
                    ui.label(RichText::new("ports").monospace().color(dim));
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("SIP").small().color(dim));
                        ui.add(
                            egui::DragValue::new(&mut account.local_port)
                                .range(0..=65535),
                        );
                        ui.label(RichText::new("RTP").small().color(dim));
                        ui.add(
                            egui::DragValue::new(&mut account.rtp_port)
                                .range(0..=65535),
                        );
                    })
                    .response
                    .on_hover_text(
                        "The local ports. Zero lets the system choose, \
                         which is right unless something upstream is \
                         forwarding a fixed one to this machine",
                    );
                    ui.end_row();
                });
        });
}

/// A small folder button, true when clicked.
/// What V.34's trellis code gives over slicing each point for itself, in
/// decibels: its four-dimensional codes keep runs of points at least twice
/// the gap of the two-dimensional grid apart, so four times the distance
/// squared (the 16- and 32-state codes; the 64-state one gives more). It is
/// the asymptotic gain, with no allowance for how many near runs there are.
const V34_TRELLIS_DB: f32 = 6.02;

/// The margin point of a QAM grid: the signal to noise, in decibels, at
/// which the error is a quarter of the gap between neighbouring points.
///
/// At unit mean power a square grid of `points` has a gap of
/// sqrt(6 / (points - 1)), so the error at the margin point is a quarter of
/// that. It is the same line the receivers that know their own gap retrain
/// at. None under four points, where there is no QAM grid.
fn margin_point_db(points: usize) -> Option<f32> {
    (points >= 4).then(|| 20.0 * 4f32.log10() + 10.0 * ((points as f32 - 1.0) / 6.0).log10())
}

/// The line under the bar for a margin in decibels.
fn over_the_margin_point(db: f32) -> String {
    let side = if db < 0.0 { "under" } else { "over" };
    format!("{:.1} dB {side} the margin point", db.abs())
}

/// The colour of a margin in decibels: under 0 dB a retrain, within 3 dB a
/// burst of noise from one.
fn margin_colour(db: f32) -> Color32 {
    if db < 0.0 {
        theme::bad()
    } else if db < 3.0 {
        theme::warn()
    } else {
        theme::good()
    }
}

fn browse_button(ui: &mut egui::Ui, hover: &str) -> bool {
    ui.add(egui::Button::new(RichText::new("\u{1F4C2}").size(15.0))).on_hover_text(hover).clicked()
}

/// One line-rate box, offering only the rates the modulation has.
/// A box offering one of a fixed set of values.
fn combo<T>(ui: &mut egui::Ui, id: &str, value: &mut T, options: &[T])
where
    T: Copy + PartialEq + std::fmt::Display,
{
    egui::ComboBox::from_id_salt(id)
        .width(88.0)
        .selected_text(format!("{value}"))
        .show_ui(ui, |ui| {
            for option in options {
                ui.selectable_value(value, *option, format!("{option}"));
            }
        });
}

fn rate_box(ui: &mut egui::Ui, id: &str, value: &mut u32, rates: &[u32]) {
    egui::ComboBox::from_id_salt(id)
        .width(78.0)
        .selected_text(format!("{value}"))
        .show_ui(ui, |ui| {
            for &rate in rates {
                ui.selectable_value(value, rate, format!("{rate}"));
            }
        });
}

/// Compile-time reminder that the engine and UI agree on the FFT size.
const _: () = assert!(FFT_SIZE / 2 == SPECTRUM_BINS);

#[cfg(test)]
mod margin_tests {
    use super::margin_point_db;

    /// The margin point is where the error is a quarter of the gap: 4QAM's
    /// gap at unit power is sqrt(2), 16QAM's is 2/sqrt(10).
    #[test]
    fn the_margin_point_is_a_quarter_of_the_gap() {
        assert_eq!(margin_point_db(2), None);
        let at = |gap: f32| -20.0 * (0.25 * gap).log10();
        assert!((margin_point_db(4).unwrap() - at(2f32.sqrt())).abs() < 1e-3);
        assert!((margin_point_db(16).unwrap() - at(2.0 / 10f32.sqrt())).abs() < 1e-3);
        // 512 points: about 31.34 dB.
        assert!((margin_point_db(512).unwrap() - 31.34).abs() < 0.01);
        // V.34's code: twice the gap, so four times the distance squared.
        assert!((super::V34_TRELLIS_DB - 20.0 * 2f32.log10()).abs() < 0.01);
    }
}

#[cfg(test)]
mod modulation_tests {
    use super::{Modulation, ScopeApp, follow};

    /// The rate lists are indexed by the same number the carrier box is, so
    /// the two orders have to stay together. Nothing else enforces it.
    #[test]
    fn the_rate_lists_belong_to_the_carriers_they_are_indexed_by() {
        assert_eq!(ScopeApp::CARRIERS[0].0, "B103");
        assert_eq!(Modulation::rates(0), &[300]);
        assert_eq!(ScopeApp::CARRIERS[1].0, "V22B");
        assert_eq!(Modulation::rates(1), &[1200, 2400]);
        assert_eq!(ScopeApp::CARRIERS[2].0, "V32");
        assert_eq!(Modulation::rates(2), &[4800, 9600]);
        assert_eq!(ScopeApp::CARRIERS[3].0, "V32B");
        assert_eq!(Modulation::rates(3), &[4800, 7200, 9600, 12_000, 14_400]);
        assert_eq!(ScopeApp::CARRIERS[4].0, "V34");
        assert_eq!(Modulation::rates(4).len(), 14);
        assert_eq!(Modulation::rates(4).last(), Some(&33_600));
        // V.90's rates here are the upstream's, which are V.34's: the
        // downstream is whatever the route allows, and +MS does not name it.
        assert_eq!(ScopeApp::CARRIERS[5].0, "V90");
        assert_eq!(Modulation::rates(5), Modulation::rates(4));
        assert_eq!(ScopeApp::CARRIERS[13].0, "HST");
        assert_eq!(Modulation::rates(13), &[7200, 9600, 12_000, 14_400]);
        assert_eq!(ScopeApp::CARRIERS[6].0, "V21");
        assert_eq!(Modulation::rates(6), &[300]);
        // V.92's are V.90's: the same V.34 upstream unless PCM upstream is on.
        assert_eq!(ScopeApp::CARRIERS[7].0, "V92");
        assert_eq!(Modulation::rates(7), Modulation::rates(4));
        // V.ARC's three have no rate to ask for.
        for (i, name) in [(8, "VARC"), (9, "VARCQ"), (10, "VARCP")] {
            assert_eq!(ScopeApp::CARRIERS[i].0, name);
            assert_eq!(Modulation::rates(i), &[0]);
            let mut m = Modulation { min_rate: 9600, max_rate: 33_600, ..Modulation::default() };
            m.fit(i);
            assert_eq!(m.command(name), format!("AT+MS={name},1"));
        }
        assert_eq!(ScopeApp::CARRIERS[11].0, "B212");
        assert_eq!(Modulation::rates(11), &[300, 1200]);
        assert_eq!(ScopeApp::CARRIERS[12].0, "B202");
        assert_eq!(Modulation::rates(12), &[1200]);
        assert_eq!(ScopeApp::CARRIERS.len(), 25);
        assert_eq!(ScopeApp::CARRIERS[24].0, "V32T");
        // V.32terbo has every rate of V.32bis.
        assert!(Modulation::rates(3).iter().all(|r| Modulation::rates(24).contains(r)));
        assert_eq!(ScopeApp::CARRIERS[22].0, "X2");
        assert_eq!(ScopeApp::CARRIERS[23].0, "K56");
        assert_eq!(Modulation::rates(23), Modulation::rates(4));
        // x2's upstream is V.34's, and so are its rates.
        assert_eq!(Modulation::rates(22), Modulation::rates(4));
        assert_eq!(ScopeApp::CARRIERS[14].0, "HST96");
        assert_eq!(Modulation::rates(14), &[9600]);
        assert_eq!(ScopeApp::CARRIERS[15].0, "V33");
        assert_eq!(Modulation::rates(15), &[12_000, 14_400]);
    }

    /// The two V.32 carriers are two ceilings on one modulation, and the
    /// faster one has every rate the slower one has.
    #[test]
    fn v32bis_can_do_everything_v32_can() {
        for rate in Modulation::rates(2) {
            assert!(
                Modulation::rates(3).contains(rate),
                "V.32bis cannot do {rate}, which V.32 can"
            );
        }
        // And the mode box lists every carrier there is, once.
        let mut listed: Vec<usize> = ScopeApp::MODES.iter().map(|m| m.0).collect();
        listed.sort_unstable();
        assert_eq!(listed, (0..ScopeApp::CARRIERS.len()).collect::<Vec<_>>());
    }

    #[test]
    fn the_mode_box_follows_a_typed_ms() {
        let ms = |carrier: &str, automode, min_rate, max_rate| at::Modulation {
            carrier: carrier.into(),
            automode,
            min_rate,
            max_rate,
            min_rx_rate: 0,
            max_rx_rate: 0,
        };
        let held = Modulation::default();
        let v22b = ms("V22B", true, 0, 0);
        // AT+MS=V34 typed under a box showing V.22bis: the box moves.
        let typed = ms("V34", true, 0, 0);
        assert_eq!(follow(Some(&v22b), &typed, 1, held), Some((4, held)));
        // A ceiling typed with it comes too.
        let capped = ms("V22B", false, 1200, 1200);
        assert_eq!(
            follow(Some(&v22b), &capped, 1, held),
            Some((1, Modulation { automode: false, min_rate: 1200, max_rate: 1200 }))
        );
        // Nothing changed at the modem, so whatever the window is composing
        // is left alone.
        assert_eq!(follow(Some(&typed), &typed, 1, held), None);
        // The window's own command arriving is not news to it.
        assert_eq!(follow(Some(&v22b), &typed, 4, held), None);
        // A name the box has no entry for moves nothing.
        assert_eq!(follow(Some(&v22b), &ms("V27TC", true, 0, 0), 1, held), None);
    }

    #[test]
    fn it_starts_where_the_recommendation_says() {
        // V.250 6.4.1: automode on, and no range asked for. The same defaults
        // the AT interpreter itself starts with, so an untouched window
        // composes the command that changes nothing.
        let m = Modulation::default();
        assert!(m.automode);
        assert_eq!((m.min_rate, m.max_rate), (0, 0), "a limit nobody asked for");
    }

    #[test]
    fn changing_modulation_moves_the_rates_into_what_it_can_do() {
        // The whole point of the window over typing the command: a rate the
        // chosen modulation has never heard of should not be composable, let
        // alone sendable.
        let mut m = Modulation::default();
        m.fit(1);
        assert_eq!((m.min_rate, m.max_rate), (1200, 2400), "V.22bis");
        m.fit(0);
        assert_eq!((m.min_rate, m.max_rate), (300, 300), "Bell 103 has one rate");
        m.fit(2);
        assert_eq!((m.min_rate, m.max_rate), (4800, 9600), "V.32");
    }

    #[test]
    fn a_ceiling_survives_a_modulation_that_still_has_it() {
        // Someone who held V.22bis to 1200 and looked at another modulation
        // and came back should find their ceiling still there.
        let mut m = Modulation { automode: true, min_rate: 1200, max_rate: 1200 };
        m.fit(1);
        assert_eq!((m.min_rate, m.max_rate), (1200, 1200));
    }

    #[test]
    fn a_minimum_above_the_maximum_is_never_composed() {
        // V.250 5.4.2 makes it an error, so the window should not be able to
        // build one to be refused.
        let mut m = Modulation { automode: false, min_rate: 9600, max_rate: 1200 };
        m.fit(2);
        assert!(m.min_rate <= m.max_rate, "{m:?}");
        let mut m = Modulation { automode: false, min_rate: 2400, max_rate: 1200 };
        m.fit(1);
        assert!(m.min_rate <= m.max_rate, "{m:?}");
    }

    #[test]
    fn the_command_is_the_one_the_interpreter_parses() {
        // Carrier, automode, minimum, maximum -- V.250 6.4.1, in that order.
        let m = Modulation { automode: true, min_rate: 1200, max_rate: 1200 };
        assert_eq!(m.command("V22B"), "AT+MS=V22B,1,1200,1200");
        let m = Modulation { automode: false, min_rate: 4800, max_rate: 9600 };
        assert_eq!(m.command("V32"), "AT+MS=V32,0,4800,9600");
        // With no range chosen, none is sent: an omitted rate is unspecified,
        // and sending the modulation's own range instead would be a ceiling
        // nobody asked for and one a negotiation could not get past.
        let m = Modulation::default();
        assert_eq!(m.command("V22B"), "AT+MS=V22B,1");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_script_line_says_what_to_do() {
        assert_eq!(script_step("ATD123"), Step::Now(b"ATD123\r".to_vec()));
        assert_eq!(script_step("@type rory"), Step::Type(b"rory\r".to_vec()));
        assert_eq!(script_step("@key c"), Step::Type(b"c".to_vec()));
        assert_eq!(script_step("@wait 2.5"), Step::Wait(2.5));
        assert_eq!(script_step("@until login: "), Step::Until("login: ".to_owned()));
        assert_eq!(script_step("@tab scopes"), Step::Tab("scopes".to_owned()));
        assert_eq!(script_step("@receive"), Step::Receive);
        assert_eq!(script_step("@login"), Step::LogIn(None));
        assert_eq!(script_step("@login Home RAS "), Step::LogIn(Some("Home RAS".into())));
        assert_eq!(script_step("@login  "), Step::LogIn(None));
        assert_eq!(script_step("@web"), Step::Web);
        assert_eq!(script_step("@files off"), Step::Files(false));
        assert_eq!(script_step("@network"), Step::Network(true));
        assert_eq!(script_step("@network off"), Step::Network(false));
        assert!((40..=250).contains(&key_gap(b'a')) && key_gap(b' ') > key_gap(b'a').min(149));
    }

    use super::*;

    #[test]
    fn a_row_of_the_modulation_list_is_one_clause() {
        assert_eq!(brief("Bell 103 - 300 bit/s"), "Bell 103 - 300 bit/s");
        assert_eq!(brief("V.34 - up to 33600, the rate settled from what the line measures. A far end"), "V.34 - up to 33600");
        assert_eq!(brief("HST - USRobotics' own: 14400 one way"), "HST - USRobotics' own");
        // A stop in the name itself is not where the row ends.
        assert_eq!(brief("x2 - U.S. Robotics' own 56k of 1997, from before V.90"), "x2 - U.S. Robotics' own 56k of 1997");
        // Every row is short enough for the window, and none is empty.
        for (name, label) in ScopeApp::CARRIERS {
            let row = brief(label);
            assert!(row.len() > 8 && row.len() <= 66, "{name}: {row:?}");
        }
    }

    /// What one machine with both cables installed actually reports.
    ///
    /// Kept verbatim because the trap is in the detail: VB-Audio installs a
    /// sixteen-channel endpoint beside each ordinary one, and it sorts first.
    fn outputs() -> Vec<String> {
        [
            "XG2703-GS (NVIDIA High Definition Audio)",
            "CABLE-A In 16ch (VB-Audio Virtual Cable A)",
            "CABLE-A Input (VB-Audio Virtual Cable A)",
            "CABLE-B Input (VB-Audio Virtual Cable B)",
            "Speakers (Realtek(R) Audio)",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
    }

    /// Run a command line through a real interpreter and report what it made
    /// of it.
    fn interpreted(line: &str) -> (at::Interpreter, String) {
        let mut it = at::Interpreter::new();
        it.config.echo = false;
        for b in line.bytes() {
            it.feed(b);
        }
        it.feed(b'\r');
        let out = String::from_utf8(it.take_output()).unwrap();
        (it, out)
    }

    #[test]
    fn what_the_last_run_was_set_to_comes_back() {
        // The window's controls are asserted onto the modem when a line opens,
        // so a window that starts at its defaults puts the modem back to them.
        // A person who left it on V.32 with V.8 off and no compression came
        // back to V.22bis with V.8 on and compression, having been told
        // nothing.
        let carrier = 2; // V.32
        let modulation = Modulation { automode: false, min_rate: 4800, max_rate: 4800 };
        let protection = Protection {
            request: 2,
            fallback: 2,
            v44: false,
            v44_required: false,
            compress: false,
            compress_required: false,
            max_dict: 1024,
            max_string: 32,
            report_error_control: true,
            report_compression: true,
        };

        let (c, m, p) = from_remembered(&to_remember(carrier, modulation, protection));
        assert_eq!(c, carrier, "the modulation came back as something else");
        assert_eq!(m, modulation);
        assert_eq!(p, protection);
        // And what the modem is told is the same either way round, which is
        // the only comparison that matters.
        assert_eq!(
            ScopeApp::CARRIERS[c].0, "V32",
            "stored by name, so the list may be added to"
        );
    }

    /// Nothing remembered leaves the window exactly where it starts.
    #[test]
    fn a_first_run_keeps_every_default() {
        let (c, m, p) = from_remembered(&crate::remembered::Remembered::default());
        assert_eq!(c, 1, "V.22bis, as it was");
        assert_eq!(m, Modulation::default());
        assert_eq!(p, Protection::default());
    }

    /// A rate that the remembered modulation does not have is brought back
    /// into range rather than asserted.
    #[test]
    fn a_rate_from_another_modulation_is_fitted_to_this_one() {
        let mut r = to_remember(
            2,
            Modulation { automode: false, min_rate: 9600, max_rate: 9600 },
            Protection::default(),
        );
        // The same file, with the modulation changed under it to one that has
        // no 9600 -- which is what editing the box by hand would do.
        r.set("carrier", "V22B");
        let (c, m, _) = from_remembered(&r);
        assert_eq!(ScopeApp::CARRIERS[c].0, "V22B");
        assert!(
            Modulation::rates(c).contains(&m.max_rate),
            "V.22bis was left asking for {}",
            m.max_rate
        );
    }

    #[test]
    fn the_startup_settings_leave_the_modem_where_the_window_says() {
        // What the line gets the moment it opens. The window's controls are
        // the ones a person has looked at, so they are what the modem should
        // be running -- and before this it was whatever the modem happened to
        // default to, which drifted from the window the moment anything was
        // typed at the terminal.
        let app_carrier = 2; // V.32, so it is not the modem's own default
        let modulation = Modulation { automode: false, min_rate: 4800, max_rate: 4800 };
        let protection = Protection {
            request: 2,
            fallback: 2,
            v44: true,
            v44_required: true,
            compress: true,
            compress_required: false,
            max_dict: 1024,
            max_string: 32,
            report_error_control: true,
            report_compression: true,
        };

        let mut commands = vec!["AT&F".to_owned()];
        commands.push(modulation.command(ScopeApp::CARRIERS[app_carrier].0));
        commands.extend(protection.commands());

        let mut it = at::Interpreter::new();
        it.config.echo = false;
        for command in &commands {
            for b in command.bytes() {
                it.feed(b);
            }
            it.feed(b'\r');
            let out = String::from_utf8(it.take_output()).unwrap();
            assert!(!out.contains("ERROR"), "{command:?} was refused");
        }

        assert_eq!(it.modulation.carrier, "V32");
        assert!(!it.modulation.automode);
        assert_eq!(it.modulation.max_rate, 4800);
        assert_eq!(it.error_control.request, 2);
        assert_eq!(it.error_control.fallback, 2);
        assert_eq!(it.compression.max_dict, 1024);
        assert!(it.config.report_error_control && it.config.report_compression);
    }

    #[test]
    fn the_reset_comes_first_or_it_undoes_the_rest() {
        // &F restores the factory configuration, which now includes +MS, +ES
        // and +DS. Sent after them it would put every one of them back.
        let commands = {
            let mut v = vec!["AT&F".to_owned()];
            v.push(Modulation::default().command("V22B"));
            v.extend(Protection::default().commands());
            v
        };
        assert_eq!(commands[0], "AT&F");
        assert!(commands[1..].iter().all(|c| c != "AT&F"));
    }

    #[test]
    fn every_command_the_window_composes_is_one_the_modem_accepts() {
        // The window builds AT lines by hand and the modem parses them by
        // hand, and nothing else makes the two agree. A window offering a
        // setting the interpreter refuses is worse than one without it.
        for p in [
            Protection::default(),
            Protection { request: 2, fallback: 2, ..Protection::default() },
            Protection { request: 0, ..Protection::default() },
            Protection {
                compress: false,
                report_error_control: true,
                report_compression: true,
                ..Protection::default()
            },
            Protection { max_dict: 512, max_string: 6, ..Protection::default() },
            Protection { v44: false, ..Protection::default() },
            Protection { v44_required: true, compress: false, ..Protection::default() },
            Protection { max_dict: 32768, max_string: 250, ..Protection::default() },
        ] {
            for command in p.commands() {
                let (_, out) = interpreted(&command);
                assert!(!out.contains("ERROR"), "{command:?} was refused");
            }
        }
    }

    #[test]
    fn what_the_window_sends_is_what_the_modem_then_has() {
        // And the values survive the round trip, which is the part a typo in
        // the format string would not.
        let p = Protection {
            request: 2,
            fallback: 2,
            v44: false,
            v44_required: false,
            compress: true,
            compress_required: true,
            max_dict: 4096,
            max_string: 32,
            report_error_control: true,
            report_compression: true,
        };
        let mut it = at::Interpreter::new();
        it.config.echo = false;
        for command in p.commands() {
            for b in command.bytes() {
                it.feed(b);
            }
            it.feed(b'\r');
            it.take_output();
        }
        assert_eq!(it.error_control.request, 2);
        assert_eq!(it.error_control.fallback, 2);
        assert_eq!(it.compression.direction, 3);
        assert!(it.compression.required);
        assert_eq!(it.v44.direction, 0, "V.44 was unticked");
        assert_eq!(it.compression.max_dict, 4096);
        assert_eq!(it.compression.max_string, 32);
        assert!(it.config.report_error_control);
        assert!(it.config.report_compression);
    }

    #[test]
    fn turning_error_control_off_turns_compression_off_with_it() {
        // V.42bis rides on LAPM and there is nowhere else for it to be. The
        // window disables the compression controls, and the command it sends
        // has to say the same thing -- so the order matters: +ES first.
        let p = Protection { request: 0, ..Protection::default() };
        let commands = p.commands();
        assert!(commands[0].starts_with("AT+ES=0"), "{:?}", commands[0]);
        let (it, _) = interpreted(&commands[0]);
        assert!(!it.error_control.wanted());
    }

    /// The keypad puts what was pressed on the end of what is there, and C
    /// empties it. An empty display cleared is an empty display.
    #[test]
    fn the_keys_make_the_number_the_finger_typed() {
        let mut number = String::new();
        for key in "0398765432".chars() {
            number = keypad(&number, key);
        }
        assert_eq!(number, "0398765432");
        // The two that are not digits, and the plus of an international
        // number, are keys like any other.
        assert_eq!(keypad("", '*'), "*");
        assert_eq!(keypad("*", '6'), "*6");
        assert_eq!(keypad("61", '#'), "61#");
        assert_eq!(keypad("", '+'), "+");
        // C empties it, from anything and from nothing.
        assert_eq!(keypad("0398765432", CLEAR), "");
        assert_eq!(keypad("", CLEAR), "");
    }

    /// The button types the line a person would have typed, and the far end
    /// gets the number they meant.
    #[test]
    fn a_dialled_number_becomes_the_line_and_then_the_uri() {
        assert_eq!(dial_command("0398765432"), "ATD0398765432\r");
        // Trimmed at the ends, because a box gets a stray space in it, and
        // left alone in the middle, because the dial string is not this
        // side's to tidy up.
        assert_eq!(dial_command("  (03) 9876-5432 "), "ATD(03) 9876-5432\r");
        assert_eq!(
            dial_command("sip:1000@pbx.local"),
            "ATDsip:1000@pbx.local\r"
        );

        // And what the modem makes of that dial string is the number: the AT
        // interpreter hands everything after the D to the account, verbatim.
        let account = sip::Account {
            registrar: "sip.example.net".to_owned(),
            domain: "sip.example.net".to_owned(),
            ..sip::Account::default()
        };
        let command = dial_command("  (03) 9876-5432 ");
        let dialled = command
            .trim_start_matches("ATD")
            .trim_end_matches('\r');
        assert_eq!(
            account.dial_uri(dialled).to_string(),
            "sip:0398765432@sip.example.net"
        );
        // A whole address goes through untouched, which is the only way to
        // reach an extension that is not a number.
        let command = dial_command("sip:1000@pbx.local");
        let dialled = command.trim_start_matches("ATD").trim_end_matches('\r');
        assert_eq!(account.dial_uri(dialled).to_string(), "sip:1000@pbx.local");
    }

    /// An optional setting goes to a box and comes back, and blank is not a
    /// setting.
    #[test]
    fn an_empty_box_is_not_a_setting() {
        assert_eq!(optional_shown(&None), "");
        assert_eq!(optional_shown(&Some("BinModem".to_owned())), "BinModem");
        assert_eq!(optional_stored(""), None);
        assert_eq!(optional_stored("   "), None);
        assert_eq!(
            optional_stored("BinModem"),
            Some("BinModem".to_owned())
        );
        // Mid-typing, with the space that is about to have a word after it.
        // This runs on every keystroke, so a value trimmed here is a space
        // that cannot be typed.
        assert_eq!(optional_stored("Bin "), Some("Bin ".to_owned()));
        // Round trip, both ways round, for every state there is.
        for value in [None, Some("x".to_owned())] {
            assert_eq!(optional_stored(&optional_shown(&value)), value);
        }
    }

    /// What the start-up restore is allowed to act on when nobody named a
    /// line: nothing at all, or the pair of cables the line thread opens for
    /// itself, which is a guess and not a choice.
    #[test]
    fn a_remembered_line_is_put_back_where_nobody_named_one() {
        // No line at all -- a machine without the cables in it, which is the
        // case the whole thing is for.
        let nothing = live::LineState::default();
        assert!(should_restore(&nothing, false));

        // The two cables, open because the line thread went looking for them
        // and found them. Nobody asked for that, and somebody did once ask
        // for the account being put back.
        let cables = live::LineState {
            open: true,
            input: "CABLE-A Output (VB-Audio Virtual Cable A)".to_owned(),
            output: "CABLE-B Input (VB-Audio Virtual Cable B)".to_owned(),
            ..live::LineState::default()
        };
        assert!(should_restore(&cables, false));

        // Already on an account, which is nothing to put back.
        let on_sip = live::LineState {
            open: true,
            sip: Some(sip::Progress::default()),
            ..live::LineState::default()
        };
        assert!(!should_restore(&on_sip, false));

        // A line that would not open is a line to be read about on the row,
        // not one to quietly replace with a different line.
        let failed = live::LineState {
            error: Some("the device is in use".to_owned()),
            ..live::LineState::default()
        };
        assert!(!should_restore(&failed, false));
    }

    /// And nothing at all when a line was named before the window existed.
    ///
    /// `--in "CABLE-A Output" --out "CABLE-B Input"` asks for exactly the pair
    /// the line thread would have chosen by itself, so what is open says
    /// nothing about who chose it. Only the line thread knows, and it is what
    /// is asked.
    #[test]
    fn a_line_asked_for_by_name_is_never_taken_away() {
        let cables = live::LineState {
            open: true,
            input: "CABLE-A Output (VB-Audio Virtual Cable A)".to_owned(),
            output: "CABLE-B Input (VB-Audio Virtual Cable B)".to_owned(),
            ..live::LineState::default()
        };
        assert!(!should_restore(&cables, true));
        // Including one that was named and has not finished opening, which is
        // what a frame early in a start-up sees.
        assert!(!should_restore(&live::LineState::default(), true));
    }

    /// Add never makes two accounts with one name: the parser refuses a file
    /// with two sections called the same thing, so a save would fail with two
    /// of them on the screen.
    #[test]
    fn a_new_account_gets_a_name_nobody_has() {
        let mut accounts: Vec<sip::Account> = Vec::new();
        for expected in ["new account", "new account 2", "new account 3"] {
            let name = unused_name(&accounts);
            assert_eq!(name, expected);
            accounts.push(sip::Account { name, ..sip::Account::default() });
        }
        // And around whatever is already in the file.
        accounts[1].name = "trunk".to_owned();
        assert_eq!(unused_name(&accounts), "new account 2");
    }

    #[test]
    fn the_line_is_found_by_name_and_not_by_position() {
        let outs = outputs();
        let i = live::named(&outs, live::LINE_OUT).expect("the B cable is in that list");
        assert!(outs[i].starts_with("CABLE-B Input"), "found {:?}", outs[i]);
    }

    #[test]
    fn a_sixteen_channel_endpoint_is_not_mistaken_for_the_cable() {
        // VB-Audio installs a sixteen-channel endpoint beside each ordinary
        // one and it sorts first. It is the same cable with sixteen channels
        // on it, and a modem opened there puts its carrier down one of them.
        //
        // On a machine with one cable, where the fallback is what matches, the
        // two names differ by three characters: "CABLE Input" against "CABLE
        // In 16ch". The pattern has to be the whole of "Input" for that to be
        // a difference at all.
        let single: Vec<String> = [
            "CABLE In 16ch (VB-Audio Virtual Cable)",
            "CABLE Input (VB-Audio Virtual Cable)",
            "Speakers (Realtek(R) Audio)",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let i = live::named(&single, live::LINE_OUT).expect("one cable is still a cable");
        assert!(!single[i].contains("16ch"), "matched {:?}", single[i]);
        assert!(single[i].starts_with("CABLE Input"));
    }

    #[test]
    fn two_cables_are_preferred_to_one() {
        // A machine with both has them for this: one carries what the softphone
        // plays and the other what this modem says, so neither modem hears
        // itself. A single cable is a two-wire line with both modems across it,
        // which is a fine model of a telephone pair and useless for reaching
        // anything outside the machine.
        let mut both = outputs();
        both.push("CABLE Input (VB-Audio Virtual Cable)".to_owned());
        let i = live::named(&both, live::LINE_OUT).expect("B is in there");
        assert!(both[i].starts_with("CABLE-B Input"), "matched {:?}", both[i]);
    }

    #[test]
    fn a_machine_without_the_cables_is_not_guessed_at() {
        // The whole reason this returns an Option. Falling back to whichever
        // device is first would open the line on the speakers, and a handshake
        // played through speakers is no use to anyone.
        let plain: Vec<String> = ["Speakers (Realtek(R) Audio)", "Microphone (Logi C615)"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(live::named(&plain, live::LINE_IN), None);
        assert_eq!(live::named(&plain, live::LINE_OUT), None);
    }
}

/// What a call that is up is carried in, for the line at the top of the
/// window: PCMU, PCMA, or which of the linear codings, as `L16/48000`.
/// Nothing while there is no call, since nothing has been agreed.
fn coding_of(progress: &sip::Progress) -> String {
    progress.law.as_ref().map_or_else(String::new, |law| format!(" · {law}"))
}
