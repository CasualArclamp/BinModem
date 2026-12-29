//! A real modem on a real line, published to the scope.
//!
//! The sibling of [`crate::engine`], which replays a capture. The loop here has
//! the same shape and does the same publishing; what differs is where the
//! samples come from and that there is somewhere for them to go back to. A
//! capture is a recording of somebody else's call and can only be watched. This
//! is a call of our own, and the terminal on the other side of the window is
//! the DTE: what is typed there goes to `feed_dte` and is answered by the AT
//! interpreter inside the modem, exactly as if it had arrived down a wire.
//!
//! The line is clocked by the input device. A sample arrives, the modem takes
//! one step, and what it hands back goes out. Nothing here paces itself against
//! a wall clock, because the sound card already is one.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use datapump::v34::info::SymbolRate;
use dsp::Spectrum;
use line::AudioSink;
use modem::{Modem, Role, State};
use telemetry::{CallState, Direction, Leds, Publisher};

use crate::engine::{Control, FFT_SIZE, PCM_DEPTH, Ring, SCOPE_LEN, SPECTRUM_BINS, SYMBOL_HISTORY, scope_depth};
use crate::dialin::{Login, Next as LoginNext, Settings as DialIn};
use crate::network::{Networking, Request as NetRequest, View as NetView};

/// The rate the modem runs at, whatever the sound card is doing.
///
/// Enough for a 3400 Hz channel several times over, and the rate every data
/// pump in this workspace has been tested at. The device's own rate is
/// converted to and from this inside [`line::Duplex`].
const FS: f64 = 16_000.0;

/// What the window has asked the line to do.
#[derive(Debug, Clone)]
enum Request {
    Open { input: String, output: String },
    /// Open a line made of packets instead: this account from the SIP file.
    OpenSip { account: String },
    Close,
}

/// Whichever kind of line is open.
///
/// A sound card and a SIP call are the same thing to everything above: a
/// clock that delivers samples, and somewhere to put the answer. Keeping them
/// behind one small enum rather than a trait object is not about speed --
/// these are called once a block, not once a sample -- but about the counters,
/// which are the same three questions asked of two quite different things.
#[derive(Debug)]
enum Wire {
    /// Two audio devices, which between them are a two-wire line.
    Audio(Box<line::Duplex>),
    /// A call over the network, with no sound card anywhere in it.
    Sip(Box<sip::Line>),
    /// The same two audio devices as they are, both channels at their own
    /// rate, for as long as a V.ARC call wants them that way. The names are
    /// kept to put the two-wire line back afterwards.
    Wide { line: Box<line::Wide>, input: String, output: String },
}

impl Wire {
    fn receive(&self, into: &mut Vec<f32>) {
        match self {
            Self::Audio(line) => line.receive(into),
            Self::Sip(line) => line.receive(into),
            // Stepped a frame at a time at its own rate, by its own path.
            Self::Wide { .. } => {}
        }
    }

    fn transmit(&self, samples: &[f32]) {
        match self {
            Self::Audio(line) => line.transmit(samples),
            Self::Sip(line) => line.transmit(samples),
            Self::Wide { .. } => {}
        }
    }

    /// Samples that arrived and were lost before anything read them. On a
    /// sound card that is the modem failing to keep up; over SIP the same
    /// fault shows as the jitter buffer overflowing, which is counted there.
    fn dropped_in(&self) -> u64 {
        match self {
            Self::Audio(line) => line.dropped_in(),
            Self::Sip(line) => line.stats().jitter.overflowed,
            Self::Wide { line, .. } => line.dropped_in(),
        }
    }

    /// Times the line had nothing to send and sent silence. The same fault
    /// and the same consequence either way: the far end hears a hole.
    fn underruns(&self) -> u64 {
        match self {
            Self::Audio(line) => line.underruns(),
            Self::Sip(line) => line.stats().underruns,
            Self::Wide { line, .. } => line.underruns(),
        }
    }

    fn sip(&self) -> Option<&sip::Line> {
        match self {
            Self::Sip(line) => Some(line),
            Self::Audio(_) | Self::Wide { .. } => None,
        }
    }

    fn wide(&self) -> Option<&line::Wide> {
        match self {
            Self::Wide { line, .. } => Some(line),
            Self::Audio(_) | Self::Sip(_) => None,
        }
    }
}

/// Input devices that are one half of a two-wire line, best first.
///
/// One cable is a two-wire line: everything written to it comes back, so a
/// modem on one hears its own transmission at full strength. That is a fine
/// model of a telephone pair with two modems across it and useless for
/// reaching anything outside the machine, where what is wanted is a hybrid and
/// there is none. Two cables are the hybrid: A carries what the softphone
/// plays, B carries what this modem says, and neither modem hears itself.
pub const LINE_IN: &[&str] = &["CABLE-A Output", "CABLE Output"];
/// And the other half.
pub const LINE_OUT: &[&str] = &["CABLE-B Input", "CABLE Input"];

/// Where in `names` the first of `wanted` appears, if any of them does.
/// A call's rates as one phrase: one number when both directions agree,
/// which is every modulation but V.34, and both when they do not.
pub fn line_rates(modem: &Modem) -> String {
    let (receive, send) = (modem.rate().unwrap_or(0), modem.transmit_rate().unwrap_or(0));
    if receive == send {
        format!("{receive} bit/s")
    } else {
        format!("{receive} bit/s receiving / {send} sending")
    }
}

/// What the rate menu has V.90 start-ups asking for, for the transcript.
fn pinned_said(drn: Option<u8>) -> String {
    match drn.and_then(datapump::v90::sequences::data_rate) {
        Some(rate) => format!("V.90 start-ups will ask for {rate} bit/s, whatever the DIL chooses"),
        None => "V.90 start-ups will choose their own rate".to_owned(),
    }
}

/// Which way a retrain moved the rates, both directions considered.
///
/// A V.34 renegotiation asks the far end to change what it sends, so one
/// direction can drop while the other holds -- or, on a line that is worse
/// one way round, one drop and the other climb.
fn retrain_went(before: (u32, u32), after: (u32, u32)) -> &'static str {
    use std::cmp::Ordering::{Equal, Greater, Less};
    match (after.0.cmp(&before.0), after.1.cmp(&before.1)) {
        (Equal, Equal) => "the same",
        (Less | Equal, Less | Equal) => "slower",
        (Greater | Equal, Greater | Equal) => "faster",
        _ => "one way faster, the other slower",
    }
}

pub fn named(names: &[String], wanted: &[&str]) -> Option<usize> {
    wanted
        .iter()
        .find_map(|want| names.iter().position(|n| n.contains(want)))
}

/// The two cables a machine set up for this has, if it has them.
///
/// Named devices only, and nothing is guessed at. Falling back to whatever
/// device happens to be first would open the line on the speakers, and a
/// handshake played through speakers is no use to anyone -- so a machine
/// without the cables gets an empty picker and a person to fill it in, which
/// is the honest answer to not knowing.
///
/// Called from the line's own thread, which is the thread that opens the
/// device. Enumerating audio devices initialises COM, and doing that on the
/// main thread before the window and its graphics context exist is worth not
/// doing on general Windows principle -- but only on principle. It was moved
/// here while chasing a fault that turned out to be a telephone routed
/// somewhere else, and it fixed nothing.
fn preferred_line() -> Option<(String, String)> {
    let inputs = line::input_devices();
    let outputs = line::output_devices();
    let input = inputs.get(named(&inputs, LINE_IN)?)?.clone();
    let output = outputs.get(named(&outputs, LINE_OUT)?)?.clone();
    Some((input, output))
}

/// The SIP accounts there are to choose from, best first.
///
/// A machine with no file yet gets one written for it, commented, rather than
/// an empty list and no hint about where to put an account. That is the same
/// bargain the settings file makes: a first run should leave something behind
/// that can be edited.
pub fn sip_accounts() -> Vec<String> {
    if let Some(path) = sip::Account::default_path() {
        let _ = sip::Account::write_example(&path);
    }
    sip::Account::load_default()
        .unwrap_or_default()
        .into_iter()
        .map(|a| a.name)
        .collect()
}

/// What an EasySip line is called, wherever an account's name goes: the far
/// end's address and this end's port, which are all there is to one.
pub const EASY_SIP: &str = "easysip:";

/// The name of the EasySip line to `peer`, heard on `port`.
pub fn easy_sip_name(peer: &str, port: u16, coding: &str, upnp: bool) -> String {
    let mut name = format!("{EASY_SIP}{}|{port}", peer.trim());
    if !(coding.is_empty() || coding == EASY_CODINGS[0].0) {
        name.push('|');
        name.push_str(coding);
    }
    if upnp {
        name.push_str("|upnp");
    }
    name
}

/// Whether an EasySip line's name asks for the router to be opened.
pub fn easy_sip_upnp(name: &str) -> bool {
    name.strip_prefix(EASY_SIP).is_some_and(|rest| rest.split('|').skip(2).any(|f| f.trim().eq_ignore_ascii_case("upnp")))
}

/// What an EasySip call can be carried in, as it is written in a line's
/// name and as it is said in the window. The first is no choice at all:
/// the fastest linear coding both ends have, and G.711 behind them.
pub const EASY_CODINGS: [(&str, &str); 11] = [
    ("auto", "best both have"),
    ("L16/48000", "LPCM 48 kHz"),
    ("L16/48000/2", "LPCM 48 kHz stereo"),
    ("L16/44100", "LPCM 44 kHz"),
    ("L16/44100/2", "LPCM 44 kHz stereo"),
    ("L16/16000", "LPCM 16 kHz"),
    ("L16/16000/2", "LPCM 16 kHz stereo"),
    ("L16/8000", "LPCM 8 kHz"),
    ("L16/8000/2", "LPCM 8 kHz stereo"),
    ("PCMU", "G.711 mu-law"),
    ("PCMA", "G.711 A-law"),
];

/// The coding an EasySip line's name asks for: one of [`EASY_CODINGS`]'s,
/// and the first of them when the name says nothing or nothing known.
pub fn easy_sip_coding(name: &str) -> &'static str {
    let fields = name.strip_prefix(EASY_SIP).unwrap_or("").split('|').skip(2);
    fields
        .filter_map(|asked| EASY_CODINGS.iter().find(|(token, _)| token.eq_ignore_ascii_case(asked.trim())))
        .map(|c| c.0)
        .next()
        .unwrap_or(EASY_CODINGS[0].0)
}

/// The far end's address and this end's port out of such a name.
pub fn easy_sip_parts(name: &str) -> Option<(String, u16)> {
    let (peer, rest) = name.strip_prefix(EASY_SIP)?.split_once('|')?;
    let port = rest.split('|').next()?;
    Some((peer.to_owned(), port.trim().parse().ok()?))
}

/// EasySip: a call straight to another of these, with nothing between.
///
/// No account, no registrar and no password. The far end is an address, and
/// a call is an INVITE sent to it; this end listens on a port of its own for
/// the same from there. Linear samples are offered first, since the far end
/// is expected to be BinModem and V.ARC wants them, with G.711 behind for
/// anything else that answers.
fn easy_sip_account(name: &str) -> Result<sip::Account, String> {
    let (peer, port) = easy_sip_parts(name).ok_or_else(|| format!("{name:?} is not an EasySip line"))?;
    let coding = easy_sip_coding(name);
    if peer.is_empty() {
        return Err("EasySip: type the far end's address first, as 192.168.1.20 or 192.168.1.20:5060".to_owned());
    }
    let host = peer.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()).map_or(peer.as_str(), |(h, _)| h);
    Ok(sip::Account {
        name: name.to_owned(),
        registrar: peer.clone(),
        domain: host.to_owned(),
        username: "binmodem".to_owned(),
        register: false,
        linear: coding.starts_with("L16") || coding == EASY_CODINGS[0].0,
        linear_only: linear_only(coding),
        // The router is only in the way of a far end that is beyond it. One
        // on this network, or this machine, is reached as it is, and told
        // the router's outside address would send its sound to the router.
        upnp: easy_sip_upnp(name) && host.parse::<std::net::IpAddr>().map_or(true, sip::upnp::is_public),
        // G.711 chosen is that law first and the other behind it, so that
        // two ends that chose differently still have a call.
        laws: if coding == "PCMA" { vec![sip::Law::A, sip::Law::Mu] } else { vec![sip::Law::Mu, sip::Law::A] },
        local_port: port,
        ..sip::Account::default()
    })
}

/// The rate and channels of `L16/48000` or `L16/48000/2`.
fn linear_only(coding: &str) -> Option<(u32, u8)> {
    let mut fields = coding.strip_prefix("L16/")?.split('/');
    let rate = fields.next()?.parse().ok()?;
    Some((rate, fields.next().map_or(Some(1), |c| c.parse().ok())?))
}

/// Open a line on one of them.
fn open_sip(name: &str, tx: &Publisher) -> Result<sip::Line, String> {
    if name.starts_with(EASY_SIP) {
        let account = easy_sip_account(name)?;
        tx.log(
            Direction::Note,
            format!(
                "EasySip: calls go to {}, and are heard on port {}; no account and no registrar; coding: {}",
                account.next_hop(),
                account.local_port,
                EASY_CODINGS.iter().find(|c| c.0 == easy_sip_coding(name)).map_or("", |c| c.1)
            ),
        );
        let asked = easy_sip_upnp(name);
        let beyond = account.upnp;
        let line = sip::Line::open(account, FS)?;
        match line.upnp_said() {
            Some(said) => tx.log(Direction::Note, said.to_owned()),
            None if asked && !beyond => tx.log(
                Direction::Note,
                "UPnP: not used, because the far end is on this network or this machine and no router is in the way",
            ),
            None => {}
        }
        return Ok(line);
    }
    let accounts = sip::Account::load_default()?;
    if accounts.is_empty() {
        let where_it_goes = sip::Account::default_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "the SIP account file".to_owned());
        return Err(format!("there are no SIP accounts; fill in {where_it_goes}"));
    }
    let account = accounts
        .into_iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("there is no SIP account called {name:?}"))?;
    tx.log(
        Direction::Note,
        format!(
            "sip: {} as {} through {}",
            account.name,
            account.uri(),
            account.next_hop()
        ),
    );
    sip::Line::open(account, FS)
}

/// How long a dial is given to become a call before the modem is told it did
/// not.
///
/// A modem on a line made of packets is stepped only by arriving audio, so a
/// call that is never placed leaves it waiting for a carrier with none of its
/// own timers running -- not slowly, but for ever. The agent refuses a dial
/// outright in two cases (a call already in progress, a next hop that will
/// not resolve) and says so, but nothing it says reaches the modem.
///
/// Ten seconds rather than one: the agent's own `place_call` resolves the
/// next hop before it does anything else, and a slow name server can take
/// several. Ten is long enough that a call which was going to happen has, and
/// short enough that a person has not yet decided the program is broken.
const DIAL_GIVES_UP: Duration = Duration::from_secs(10);

/// What the modem and the call between them need doing about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reconcile {
    Nothing,
    /// The call has gone and the modem does not know. It is waiting for a
    /// carrier that cannot arrive.
    CarrierLost,
    /// The modem has finished and the call has not. It is still connected,
    /// and still costing money.
    HangUp,
}

/// Everything the decision depends on, gathered up so that it can be made --
/// and tested -- without a call, a modem or a socket.
///
/// Pulled out into a function because the version of this that lived inline
/// was wrong in a way nobody could see: it fired on the single turn of the
/// loop where the modem went on hook, and any turn on which the call happened
/// to read as inactive lost that edge for ever. What it left was a call that
/// could not be ended by any control in the window. That is a state machine,
/// and a state machine that cannot be run through its cases on demand is one
/// whose cases do not get run through.
#[derive(Debug, Clone, Copy)]
struct Between {
    /// Whether the call was doing anything last time round.
    was_active: bool,
    /// And whether it is now.
    active: bool,
    /// Whether the modem is off hook: handshaking, on a call, or escaped.
    modem_busy: bool,
    /// Whether the modem has taken this call up at any point. Kept for the
    /// life of the call, which is what stops an incoming call that nobody has
    /// answered from being hung up on the modem's behalf.
    had_the_call: bool,
    /// Whether the call has already been asked to end, so that asking is not
    /// repeated once every couple of milliseconds until it does.
    told_to_hang_up: bool,
    /// How long ago a number was handed to the agent, while no call has come
    /// of it yet.
    dialled_ago: Option<Duration>,
}

fn reconcile(state: Between) -> Reconcile {
    if state.modem_busy && !state.active {
        // Either the call ended under the modem, or it was never placed at
        // all. The second is not a hypothetical: the agent refuses a dial
        // while another call is live, and a refusal is silent as far as the
        // modem is concerned.
        let ended = state.was_active;
        let never_started = state.dialled_ago.is_some_and(|ago| ago >= DIAL_GIVES_UP);
        if ended || never_started {
            return Reconcile::CarrierLost;
        }
    }
    if !state.modem_busy && state.active && state.had_the_call && !state.told_to_hang_up {
        return Reconcile::HangUp;
    }
    Reconcile::Nothing
}

/// The modem's state as the window's lamps and call card name it.
fn call_state(state: State, off_hook: bool) -> CallState {
    match state {
        State::Command if off_hook => CallState::OffHook,
        State::Command => CallState::Idle,
        State::Handshaking => CallState::Negotiating,
        State::Data => CallState::Connected,
        // The call is still up; the terminal has stepped back to talking to
        // the modem rather than through it. Off hook is exactly what that
        // is, and keeping it separate from connected is what lets anything
        // watching tell whether an escape has already happened.
        State::OnlineCommand => CallState::OffHook,
    }
}

/// How often the window is told about a SIP line that has no audio on it.
const QUIET_LINE_PUBLISH: Duration = Duration::from_millis(100);

/// How long a SIP line has to have delivered nothing before it is called
/// quiet. Packets are 20 ms apart and the loop goes round every two, so most
/// turns of it during a call find nothing waiting: taking each of those for
/// silence put an empty frame between every two real ones, which striped the
/// waterfall and read the level as nothing in the middle of a call.
const QUIET_LINE_AFTER: Duration = Duration::from_millis(500);

/// White noise added to what the line delivers: Gaussian, at a set RMS.
#[derive(Debug, Clone)]
struct LineNoise {
    rms: f32,
    state: u64,
}

impl LineNoise {
    /// From `BINMODEM_LINE_NOISE`, in dBFS RMS, if it is set and reads.
    fn from_env() -> Option<Self> {
        let dbfs: f32 = std::env::var("BINMODEM_LINE_NOISE").ok()?.trim().parse().ok()?;
        Some(Self::at(dbfs))
    }

    fn at(dbfs: f32) -> Self {
        Self { rms: 10f32.powf(dbfs / 20.0), state: 0x9E37_79B9_7F4A_7C15 }
    }

    /// A uniform number in (0, 1].
    fn uniform(&mut self) -> f32 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        ((self.state >> 40) as f32 + 1.0) / (1u64 << 24) as f32
    }

    fn add(&mut self, samples: &mut [f32]) {
        for s in samples {
            // Box and Muller: one normal deviate from two uniform ones.
            let (u, v) = (self.uniform(), self.uniform());
            *s += self.rms * (-2.0 * u.ln()).sqrt() * (std::f32::consts::TAU * v).cos();
        }
    }
}

/// A robbed bit, for a line that has none: `BINMODEM_LINE_ROBBED` forces the
/// least significant bit of every sixth μ-law codeword heard, the way a T1
/// that carries its signalling in the octets does. It is exact only on a
/// direct μ-law SIP call, whose samples are the network's own codewords: one
/// in six of them at 8000 Hz, and one in twelve of the same line at the
/// modem's 16 000, where every other sample is a codeword as it came. It is
/// there to show the DIL scope a robbed bit, and for nothing else.
struct LineRobbed {
    count: usize,
    every: usize,
}

impl LineRobbed {
    /// One for the line at the modem's rate and one for the network's
    /// codewords.
    fn from_env() -> Option<(Self, Self)> {
        std::env::var_os("BINMODEM_LINE_ROBBED").map(|_| (Self { count: 0, every: 12 }, Self { count: 0, every: 6 }))
    }

    fn rob(&mut self, samples: &mut [f32]) {
        for s in samples {
            if self.count.is_multiple_of(self.every) {
                let code = sip::g711::ulaw_encode((*s * 32768.0).round().clamp(-32768.0, 32767.0) as i16);
                *s = f32::from(sip::g711::ulaw_decode(code | 1)) / 32768.0;
            }
            self.count += 1;
        }
    }
}

/// What the line is doing, for the window to show.
#[derive(Debug, Clone, Default)]
pub struct LineState {
    pub open: bool,
    /// What the modem's `+MS` holds, whoever set it: the window, or a
    /// command typed at the terminal. None until the modem has said.
    pub selected: Option<at::Modulation>,
    pub input: String,
    pub output: String,
    /// Rates the two devices are actually running at, which are rarely the
    /// modem's and are converted on the way through.
    pub input_rate: u32,
    pub output_rate: u32,
    /// Why the last attempt to open failed, if it did.
    pub error: Option<String>,
    /// Samples the modem was not there to take. Any at all is a fault.
    pub dropped: u64,
    /// Times the line had nothing to send and sent silence instead. The one
    /// that decides whether a call works, and quite separate from the monitor
    /// running dry, which only decides whether it sounds nice in the room.
    pub underruns: u64,
    /// Characters that arrived with their stop bit in the wrong place, and how
    /// fast that is happening. A steady trickle is noise on the line; a burst
    /// is a network that dropped something, and they want different answers.
    pub framing_errors: u64,
    pub framing_errors_per_second: f64,
    /// Seconds of call recorded so far, if a recording is running.
    pub recording: Option<f64>,
    /// Where the last recording was written.
    pub recorded_to: Option<String>,
    /// Loudest sample put on the line lately, as a fraction of full scale.
    ///
    /// Worth watching, because the modulations differ enormously in how peaky
    /// they are at the same average power. Frequency shift keying has a
    /// constant envelope and sits at its peak permanently; a shaped
    /// constellation spends most of its time well below one and then goes
    /// nearly three times higher than its own average. A drive setting that
    /// suits one clips the other.
    pub tx_peak: f32,
    /// What the call is doing, when the line is a SIP one rather than a pair
    /// of audio devices. None means there is a sound card on the line, or
    /// nothing at all.
    pub sip: Option<sip::Progress>,
    /// Mean power going out and mean power coming back, both as a fraction of
    /// full scale, over the last little while.
    ///
    /// The pair rather than either alone, because what matters about a
    /// transmit level is how it compares with the far end's. A modem sending
    /// nine decibels louder than the signal arriving is a modem whose own
    /// signal is being distorted somewhere in the path -- and the way that
    /// shows is not silence but a far end that answers the robust parts of a
    /// handshake and none of the delicate ones.
    pub tx_rms: f32,
    pub rx_rms: f32,
    /// The modem has a call on the line, or a number is on its way out. For
    /// the dialler on a sound card, which has no call state of its own.
    pub busy: bool,
}

/// A transfer in progress: one half of a ZMODEM session and its bookkeeping.
///
/// The terminal does not see any of this. While a transfer runs it owns the
/// byte stream in both directions -- what the modem hands up goes to the
/// protocol rather than to the screen, and what the protocol says goes down
/// the line -- because a board sending a file is not saying anything a person
/// wants to read, and a keystroke in the middle of it would be data.
#[derive(Debug)]
enum Job {
    Sending(Box<transfer::zmodem::Sender>),
    /// The receiver, the folder files go into, and where the last one went.
    Receiving(Box<transfer::zmodem::Receiver>, std::path::PathBuf, Option<String>),
}

/// What a file transfer is doing, for the window to show.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TransferView {
    /// Whether this end is sending or receiving.
    pub sending: bool,
    pub name: String,
    pub position: u64,
    pub total: Option<u64>,
    /// Times the protocol had to go back over ground it had covered.
    pub rewinds: u32,
    /// Bytes sent a second time because of those.
    pub resent: u64,
    /// Subpackets that failed their check sequence.
    pub damaged: u32,
    /// Bytes a second over the last few seconds, and over the file so far --
    /// both from when the file started moving, and counting new ground only.
    pub recent: Option<f64>,
    pub average: Option<f64>,
    /// Seconds since the file started moving, and left at the recent rate.
    pub elapsed: f64,
    pub remaining: Option<f64>,
    /// The line's own rate in bit/s, for what share of it the file is getting.
    pub line_bps: Option<u32>,
    /// Empty while it runs; what happened, once it is over.
    pub outcome: String,
    pub finished: bool,
    /// Where a received file was written.
    pub written_to: Option<String>,
}

/// What the window has asked a transfer to do.
#[derive(Debug, Clone)]
enum TransferRequest {
    /// Send this file.
    Send(std::path::PathBuf),
    /// Take whatever the far end offers, into this directory.
    Receive(std::path::PathBuf),
    Cancel,
}

/// The one thing the window and the line thread share.
///
/// Everything crossing between them is here: what has been typed, what the
/// line has been asked to do, and what it is doing. Mutexes rather than
/// channels because every one of these is "the current value" or "take what
/// there is" rather than a stream to be buffered — a keystroke queue that has
/// fallen behind is a bug, not something to grow.
///
/// The audio streams themselves cannot cross: on Windows a cpal stream is not
/// `Send` and has to live on the thread that made it. That is the whole reason
/// the line is opened by request rather than handed over.
#[derive(Debug)]
pub struct Session {
    typed: Mutex<Vec<u8>>,
    /// A break asked for at the terminal, in milliseconds.
    break_ms: Mutex<Option<u32>>,
    request: Mutex<Option<Request>>,
    /// Whether a line was named before the thread started. See
    /// [`Session::was_asked_for_a_line`].
    asked_for_a_line: AtomicBool,
    state: Mutex<LineState>,
    /// How hard to drive the line, as an f32 in its bit pattern.
    drive: AtomicU32,
    /// Whether to keep what goes past, for looking at afterwards.
    recording: AtomicBool,
    /// Show the line after the echo canceller in the waterfall, the spectrum
    /// and the line scope.
    after_echo_canceller: AtomicBool,
    /// Set when the window asks for the call to be put down, however it is on
    /// the line -- a data call, a fax, a handshake. The line thread hangs up
    /// and clears it.
    hang_up: AtomicBool,
    /// Whether a call from a sound card dials its number as DTMF first.
    dtmf_dial: AtomicBool,
    /// DTMF keys the window pressed, until the line thread takes them.
    dtmf_keys: Mutex<Vec<char>>,
    /// DTMF keys heard on the line, for the window to show.
    dtmf_heard: Mutex<String>,
    /// Whether V.92 calls are to have PCM upstream, when the window has said:
    /// 0 for nothing said, 1 for off, 2 for on.
    pcm_upstream: std::sync::atomic::AtomicU8,
    /// Whether V.92 calls may start up the short way, when the window has
    /// said: 0 for nothing said, 1 for never, 2 for recognised connections.
    quick_connect: std::sync::atomic::AtomicU8,
    /// Whether to offer U.S. Robotics x2, as `quick_connect` is kept: 0 not
    /// said, 1 off, 2 on.
    x2: std::sync::atomic::AtomicU8,
    /// Whether to offer K56flex, kept as `x2` is.
    k56: std::sync::atomic::AtomicU8,
    /// Set when the window asks for a retrain: V.34 goes back through phase 2
    /// on the same call. The line thread asks the modem and clears it.
    retrain: AtomicBool,
    /// A choice from the V.90 rate menu not yet handed to the modem: a drn,
    /// or None for the DIL's own choice.
    rate_request: Mutex<Option<Option<u8>>>,
    /// The rate V.90 start-ups ask for, as the modem last said: the window
    /// shows it, and a new modem starts from it.
    rate_pinned: Mutex<Option<u8>>,
    /// What the modem predicts of each V.90 rate, once a DIL has been read.
    rate_menu: Mutex<Option<datapump::v90::analogue::RateMenu>>,
    /// What the last V.90 or V.92 DIL showed of the route, for the scope. It stays
    /// after the call and goes when the next one begins.
    dil_probe: Mutex<Option<Arc<datapump::v90::dil::Probe>>>,
    /// A choice from the V.92 upstream menu not yet handed to the modem, and
    /// the rate V.92 start-ups ask for going up, as the modem last said: a
    /// drn of 6.1's ladder, or None for the server's own choice.
    up_request: Mutex<Option<Option<u8>>>,
    up_pinned: Mutex<Option<u8>>,
    /// A choice from the V.34 rate menu not yet handed to the modem, and the
    /// highest V.34 data rate this end allows, as the modem last said: a
    /// multiple of 2400, or None for the line's own.
    v34_rate_request: Mutex<Option<Option<u8>>>,
    v34_rate_pinned: Mutex<Option<u8>>,
    /// A choice from the V.34 symbol rate menu not yet handed to the modem,
    /// and the one symbol rate V.34 start-ups use: None for phase 2's own.
    v34_symbol_request: Mutex<Option<Option<SymbolRate>>>,
    v34_symbol_pinned: Mutex<Option<SymbolRate>>,
    /// A transfer the window has asked for, until the line thread takes it.
    transfer_request: Mutex<Option<TransferRequest>>,
    /// What the transfer is doing, for the window to read.
    transfer: Mutex<Option<TransferView>>,
    /// Something the window has asked the PPP link to do.
    network_request: Mutex<Option<NetRequest>>,
    /// And what it is doing, once there is one.
    network: Mutex<Option<NetView>>,
    /// The account, and whether calls are answered with a login prompt.
    dialin: Mutex<DialIn>,
    /// Where a login on the call has got to, while one is running.
    login: Mutex<Option<String>>,
    /// Whether web traffic should be carried, kept here rather than only
    /// sent to a link, because a dial-in caller's link starts without anyone
    /// at this end pressing anything.
    carry_web: AtomicBool,
    /// Whether to ask the far end for RFC 1144 header compression. Settled
    /// when the link starts, so changing it applies to the next one.
    compress_headers: AtomicBool,
    /// What this end calls itself in a fax call, sent as a TSI.
    ///
    /// A setting of the machine rather than of the call, which is why it
    /// lives here beside the drive and not in a dial string. T.30 allows it
    /// to be blank and plenty of machines send nothing at all.
    fax_identification: Mutex<String>,
    /// The modulations the window allows a fax call to use.
    fax_offer: Mutex<Vec<fax::t30::Modulation>>,
    /// Whether the window allows error correction mode.
    fax_error_correction: AtomicBool,
    /// Whether the window allows JBIG.
    fax_jbig: AtomicBool,
    /// Whether the window allows JPEG, for greyscale and colour pages.
    fax_colour: AtomicBool,
    /// Whether the window allows V.34 half-duplex: V.8 in front of the call,
    /// and the page on V.34 where the far end has it.
    fax_v34: AtomicBool,
    /// The pages the window has loaded, waiting for the line thread to take
    /// them.
    ///
    /// Taken rather than read, and a page is megabytes of booleans, so they
    /// cross the two threads exactly once.
    fax_pages: Mutex<Option<Vec<fax::page::Page>>>,
    /// The same pages as pictures with tone, and as lightness alone, waiting
    /// with them: see [`Session::set_fax_pictures`].
    fax_pictures: Mutex<Option<Pictures>>,
    /// Pages that arrived, with their numbers in the call, waiting for the
    /// window to take them.
    fax_received: Mutex<std::collections::VecDeque<Received>>,
    /// The T.30 frames either end has sent, for the window's account of how
    /// the call went.
    fax_exchange: Mutex<Vec<fax::call::Exchanged>>,
    /// Pick up the SIP call ringing here without a command: for a modem
    /// already off hook and answering when the call arrives.
    answer_call: AtomicBool,
    /// Lines of a page that is still arriving, waiting for the window.
    fax_arriving: Mutex<Option<Arriving>>,
}

/// Lines of a page on their way from the line to the window.
///
/// Only the new ones cross, a batch at a time. A page is a megabyte or two of
/// booleans by the end, and handing the whole of it over every time another
/// line came off the decoder would copy it hundreds of times over.
#[derive(Debug, Clone, PartialEq)]
pub struct Arriving {
    /// Which page these lines belong to. A different number is a different
    /// page, and whatever the window had drawn of the last one goes.
    pub page: u64,
    /// And which page of its call that is, counting from one.
    pub sheet: usize,
    pub resolution: fax::page::Resolution,
    /// Where in the page the first of `lines` goes.
    pub from: usize,
    pub lines: Vec<Vec<bool>>,
    /// The same lines as a picture, if the page has tone: greyscale or
    /// colour, in the codes it was sent in.
    pub tone: Option<fax::picture::Picture>,
    /// Whether these lines take the place of the ones the window has from
    /// `from` on. Under error correction the lines past a missing frame are
    /// shown as they decode without it, and made again when the frame comes.
    pub revised: bool,
}

/// The pages of a fax to send as pictures with tone, one for each page or
/// none at all, and the same pages as lightness alone.
pub type Pictures = (Vec<Option<fax::picture::Picture>>, Vec<Option<fax::picture::Picture>>);

/// A page that arrived: its number in the call, the page as ink and paper,
/// and the page as a picture if it came with tone.
pub type Received = (usize, fax::page::Page, Option<std::sync::Arc<fax::picture::Picture>>);

impl Default for Session {
    fn default() -> Self {
        Self {
            typed: Mutex::default(),
            break_ms: Mutex::default(),
            request: Mutex::default(),
            state: Mutex::default(),
            drive: AtomicU32::new(DEFAULT_DRIVE.to_bits()),
            transfer_request: Mutex::default(),
            transfer: Mutex::default(),
            network_request: Mutex::default(),
            network: Mutex::default(),
            dialin: Mutex::default(),
            login: Mutex::default(),
            carry_web: AtomicBool::new(false),
            compress_headers: AtomicBool::new(true),
            fax_identification: Mutex::default(),
            fax_offer: Mutex::new(fax::call::OUR_MODULATIONS.to_vec()),
            fax_error_correction: AtomicBool::new(true),
            fax_jbig: AtomicBool::new(true),
            fax_colour: AtomicBool::new(true),
            fax_v34: AtomicBool::new(true),
            fax_pages: Mutex::default(),
            fax_pictures: Mutex::default(),
            fax_received: Mutex::default(),
            fax_exchange: Mutex::default(),
            answer_call: AtomicBool::new(false),
            fax_arriving: Mutex::default(),
            recording: AtomicBool::new(false),
            after_echo_canceller: AtomicBool::new(false),
            asked_for_a_line: AtomicBool::new(false),
            hang_up: AtomicBool::new(false),
            dtmf_dial: AtomicBool::new(false),
            dtmf_keys: Mutex::default(),
            dtmf_heard: Mutex::default(),
            pcm_upstream: std::sync::atomic::AtomicU8::new(0),
            quick_connect: std::sync::atomic::AtomicU8::new(0),
            x2: std::sync::atomic::AtomicU8::new(0),
            k56: std::sync::atomic::AtomicU8::new(0),
            retrain: AtomicBool::new(false),
            rate_request: Mutex::default(),
            rate_pinned: Mutex::default(),
            rate_menu: Mutex::default(),
            dil_probe: Mutex::default(),
            up_request: Mutex::default(),
            up_pinned: Mutex::default(),
            v34_rate_request: Mutex::default(),
            v34_rate_pinned: Mutex::default(),
            v34_symbol_request: Mutex::default(),
            v34_symbol_pinned: Mutex::default(),
        }
    }
}

/// How hard to drive the line by default, as a multiple of what the modem
/// hands over: twenty decibels down.
///
/// Headroom first. Pulse shaping puts the peak of a modem well above its own
/// average, so a modem written out at unity clips on the peaks, and a clipped
/// constellation is one whose outer points have all moved inwards together --
/// which is to say a receiver that will train happily on a constellation that
/// is not the one being sent.
///
/// Every transmitter here leaves at a root mean square of 0.707, and the
/// shaped constellations peak close to 2 -- tests/levels.rs in the data pump
/// measures both. At the old default of half, V.32's peaks reached the very
/// top of the scale. Twenty down leaves them fourteen decibels under it, and is
/// the level the calls through a softphone have been placed at.
const DEFAULT_DRIVE: f32 = 0.1;

impl Session {
    /// What this end calls itself in a fax call.
    pub fn fax_identification(&self) -> String {
        self.fax_identification.lock().map(|v| v.clone()).unwrap_or_default()
    }

    pub fn set_fax_identification(&self, who: &str) {
        if let Ok(mut v) = self.fax_identification.lock() {
            who.clone_into(&mut v);
        }
    }

    /// The modulations a fax call may use.
    pub fn fax_offer(&self) -> Vec<fax::t30::Modulation> {
        self.fax_offer.lock().map(|v| v.clone()).unwrap_or_default()
    }

    pub fn set_fax_offer(&self, offer: &[fax::t30::Modulation]) {
        if let Ok(mut v) = self.fax_offer.lock() {
            *v = offer.to_vec();
        }
    }

    /// Whether a fax call may use error correction mode.
    pub fn fax_error_correction(&self) -> bool {
        self.fax_error_correction.load(Ordering::Relaxed)
    }

    pub fn set_fax_error_correction(&self, on: bool) {
        self.fax_error_correction.store(on, Ordering::Relaxed);
    }

    /// Whether a fax call may use JBIG.
    pub fn fax_jbig(&self) -> bool {
        self.fax_jbig.load(Ordering::Relaxed)
    }

    pub fn set_fax_jbig(&self, on: bool) {
        self.fax_jbig.store(on, Ordering::Relaxed);
    }

    pub fn fax_colour(&self) -> bool {
        self.fax_colour.load(Ordering::Relaxed)
    }

    /// Whether a fax call may use JPEG: answering, bits 68 and 69 of the DIS.
    pub fn set_fax_colour(&self, on: bool) {
        self.fax_colour.store(on, Ordering::Relaxed);
    }

    /// Whether a fax call may offer V.34 half-duplex.
    pub fn fax_v34(&self) -> bool {
        self.fax_v34.load(Ordering::Relaxed)
    }

    pub fn set_fax_v34(&self, on: bool) {
        self.fax_v34.store(on, Ordering::Relaxed);
    }

    /// Leave pages for the next fax call that dials, in the order they go.
    pub fn set_fax_pages(&self, pages: Vec<fax::page::Page>) {
        if let Ok(mut v) = self.fax_pages.lock() {
            *v = Some(pages);
        }
    }

    fn take_fax_pages(&self) -> Option<Vec<fax::page::Page>> {
        self.fax_pages.lock().ok().and_then(|mut v| v.take())
    }

    /// Leave the same pages as pictures with tone, greyscale or colour, for
    /// a far end that reads JPEG, and as lightness alone for one that reads
    /// greyscale and not colour. Empty for a fax of ink and paper.
    pub fn set_fax_pictures(&self, pictures: Pictures) {
        if let Ok(mut v) = self.fax_pictures.lock() {
            *v = Some(pictures);
        }
    }

    fn take_fax_pictures(&self) -> Option<Pictures> {
        self.fax_pictures.lock().ok().and_then(|mut v| v.take())
    }

    fn set_fax_received(&self, received: Received) {
        if let Ok(mut v) = self.fax_received.lock() {
            v.push_back(received);
        }
    }

    /// A page that arrived, with its number in the call, once and only once.
    pub fn take_fax_received(&self) -> Option<Received> {
        self.fax_received.lock().ok().and_then(|mut v| v.pop_front())
    }

    /// The T.30 frames since the window last asked, in order.
    pub fn take_fax_exchange(&self) -> Vec<fax::call::Exchanged> {
        self.fax_exchange.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
    }

    /// Answer the SIP call ringing here, leaving the modem as it is.
    pub fn answer_call(&self) {
        self.answer_call.store(true, Ordering::Relaxed);
    }

    fn take_answer_call(&self) -> bool {
        self.answer_call.swap(false, Ordering::Relaxed)
    }

    /// More lines of the page arriving.
    ///
    /// Added to whatever the window has not taken yet if they carry straight on
    /// from it, and in place of it if they are a new page: a window that fell
    /// behind wants the page that is arriving, not the one before.
    fn push_fax_lines(&self, arriving: Arriving) {
        let Ok(mut waiting) = self.fax_arriving.lock() else { return };
        if arriving.revised
            && let Some(w) = waiting.as_mut()
            && w.page == arriving.page
            && (w.from..w.from + w.lines.len()).contains(&arriving.from)
        {
            // Lines made again from part way down what is waiting: the
            // window has none of those yet, so they are put right here.
            let keep = arriving.from - w.from;
            w.lines.truncate(keep);
            if let Some(tone) = w.tone.as_mut() {
                tone.samples.truncate(keep * tone.width * tone.components);
                tone.height = tone.height.min(keep);
            }
        }
        match waiting.as_mut() {
            Some(w) if w.page == arriving.page && w.from + w.lines.len() == arriving.from => {
                w.resolution = arriving.resolution;
                w.lines.extend(arriving.lines);
                // The picture carries on as the lines do, or not at all.
                w.tone = match (w.tone.take(), arriving.tone) {
                    (Some(mut have), Some(more))
                        if have.width == more.width && have.components == more.components =>
                    {
                        have.samples.extend(more.samples);
                        have.height += more.height;
                        Some(have)
                    }
                    _ => None,
                };
            }
            _ => *waiting = Some(arriving),
        }
    }

    /// The lines that have arrived since the window last asked.
    pub fn take_fax_lines(&self) -> Option<Arriving> {
        self.fax_arriving.lock().ok().and_then(|mut v| v.take())
    }

    /// How hard the line is being driven.
    pub fn drive(&self) -> f32 {
        f32::from_bits(self.drive.load(Ordering::Relaxed))
    }

    /// Whether the call is being kept.
    pub fn recording(&self) -> bool {
        self.recording.load(Ordering::Relaxed)
    }

    /// Put the call down, whatever it is: a data call, a fax, a handshake that
    /// has not finished. The window's own hang-up, for when there is no
    /// terminal to type `ATH` at -- a fax call in particular.
    pub fn hang_up(&self) {
        self.hang_up.store(true, Ordering::Relaxed);
    }

    /// Whether V.92 calls from here on are to have PCM upstream (see
    /// `Modem::set_pcm_upstream`). Until this is called the modem keeps
    /// whatever `BINMODEM_V92_PCM_UP` gave it.
    pub fn set_pcm_upstream(&self, on: bool) {
        self.pcm_upstream.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    }

    /// Whether V.92 calls from here on may use the short start-up on a
    /// connection that has been made before (see `Modem::set_quick_connect`).
    /// Until this is called the modem keeps what `BINMODEM_V92_QC` gave it.
    pub fn set_quick_connect(&self, on: bool) {
        self.quick_connect.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    }

    /// Whether a V.90 or V.92 server offers U.S. Robotics x2 from the next
    /// call on (see `Modem::set_x2`, S70).
    pub fn set_x2(&self, on: bool) {
        self.x2.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    }

    fn take_x2(&self) -> Option<bool> {
        match self.x2.swap(0, Ordering::Relaxed) {
            0 => None,
            said => Some(said == 2),
        }
    }

    /// Whether a V.90 or V.92 server offers K56flex from the next call on
    /// (see `Modem::set_k56`, S71).
    pub fn set_k56(&self, on: bool) {
        self.k56.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    }

    fn take_k56(&self) -> Option<bool> {
        match self.k56.swap(0, Ordering::Relaxed) {
            0 => None,
            said => Some(said == 2),
        }
    }

    fn take_quick_connect(&self) -> Option<bool> {
        match self.quick_connect.swap(0, Ordering::Relaxed) {
            0 => None,
            said => Some(said == 2),
        }
    }

    fn take_pcm_upstream(&self) -> Option<bool> {
        match self.pcm_upstream.swap(0, Ordering::Relaxed) {
            0 => None,
            said => Some(said == 2),
        }
    }

    fn take_hang_up(&self) -> bool {
        self.hang_up.swap(false, Ordering::Relaxed)
    }

    /// Make a call from a sound card dial its number as DTMF first. A SIP
    /// line ignores this: its number goes in the call request.
    pub fn set_dtmf_dial(&self, on: bool) {
        self.dtmf_dial.store(on, Ordering::Relaxed);
    }

    /// Send one DTMF key on a sound card line that has no call on it.
    pub fn press_dtmf(&self, key: char) {
        if let Ok(mut keys) = self.dtmf_keys.lock() {
            keys.push(key);
        }
    }

    /// The DTMF keys heard on the line, oldest first.
    pub fn dtmf_heard(&self) -> String {
        self.dtmf_heard.lock().map(|h| h.clone()).unwrap_or_default()
    }

    pub fn clear_dtmf_heard(&self) {
        if let Ok(mut heard) = self.dtmf_heard.lock() {
            heard.clear();
        }
    }

    /// Ask the modem to retrain the line: V.34 back through phase 2, on the
    /// same call.
    pub fn retrain(&self) {
        self.retrain.store(true, Ordering::Relaxed);
    }

    fn take_retrain(&self) -> bool {
        self.retrain.swap(false, Ordering::Relaxed)
    }

    /// A choice from the V.90 rate menu, a drn or None for the DIL's own: in
    /// data mode a rate renegotiation to it, and otherwise the rate V.90
    /// start-ups ask for.
    pub fn choose_rate(&self, drn: Option<u8>) {
        if let Ok(mut request) = self.rate_request.lock() {
            *request = Some(drn);
        }
    }

    fn take_rate_request(&self) -> Option<Option<u8>> {
        self.rate_request.lock().ok().and_then(|mut r| r.take())
    }

    /// A choice from the V.92 upstream menu: a drn of 6.1's ladder (1 is
    /// 24 000 bit/s, 19 is 48 000), or None for the server's own choice. A
    /// V.92 call that is up retrains to take it.
    pub fn choose_upstream(&self, drn: Option<u8>) {
        if let Ok(mut request) = self.up_request.lock() {
            *request = Some(drn);
        }
    }

    fn take_up_request(&self) -> Option<Option<u8>> {
        self.up_request.lock().ok().and_then(|mut r| r.take())
    }

    /// The upstream rate V.92 start-ups ask for, as its drn; None for the
    /// server's own choice.
    pub fn up_pinned(&self) -> Option<u8> {
        self.up_pinned.lock().ok().and_then(|p| *p)
    }

    /// A choice from the V.34 rate menu: the highest data rate either way as
    /// a multiple of 2400, or None for the line's own. A V.34 call in data
    /// mode renegotiates to it.
    pub fn choose_v34_rate(&self, rate: Option<u8>) {
        if let Ok(mut request) = self.v34_rate_request.lock() {
            *request = Some(rate);
        }
    }

    fn take_v34_rate_request(&self) -> Option<Option<u8>> {
        self.v34_rate_request.lock().ok().and_then(|mut r| r.take())
    }

    /// The highest V.34 data rate this end allows, as a multiple of 2400;
    /// None for the line's own.
    pub fn v34_rate_pinned(&self) -> Option<u8> {
        self.v34_rate_pinned.lock().ok().and_then(|p| *p)
    }

    /// A choice from the V.34 symbol rate menu, or None for phase 2's own. A
    /// V.34 call in data mode retrains to take it.
    pub fn choose_v34_symbol_rate(&self, rate: Option<SymbolRate>) {
        if let Ok(mut request) = self.v34_symbol_request.lock() {
            *request = Some(rate);
        }
    }

    fn take_v34_symbol_request(&self) -> Option<Option<SymbolRate>> {
        self.v34_symbol_request.lock().ok().and_then(|mut r| r.take())
    }

    /// The one symbol rate V.34 start-ups use; None for phase 2's own.
    pub fn v34_symbol_pinned(&self) -> Option<SymbolRate> {
        self.v34_symbol_pinned.lock().ok().and_then(|p| *p)
    }

    /// The rate V.90 start-ups ask for, as its drn; None for the DIL's own.
    pub fn rate_pinned(&self) -> Option<u8> {
        self.rate_pinned.lock().ok().and_then(|p| *p)
    }

    /// What the modem predicts of each V.90 rate, once a DIL has been read.
    pub fn rate_menu(&self) -> Option<datapump::v90::analogue::RateMenu> {
        self.rate_menu.lock().ok().and_then(|m| m.clone())
    }

    /// What the last V.90 DIL showed of the route, for the scope.
    pub fn dil_probe(&self) -> Option<Arc<datapump::v90::dil::Probe>> {
        self.dil_probe.lock().ok().and_then(|p| p.clone())
    }

    /// Start or stop keeping it. Stopping writes the file.
    pub fn set_recording(&self, on: bool) {
        self.recording.store(on, Ordering::Relaxed);
    }

    /// Whether the waterfall, the spectrum and the line scope show the line
    /// after the echo canceller.
    pub fn after_echo_canceller(&self) -> bool {
        self.after_echo_canceller.load(Ordering::Relaxed)
    }

    pub fn set_after_echo_canceller(&self, on: bool) {
        self.after_echo_canceller.store(on, Ordering::Relaxed);
    }

    /// Set it. A real modem has a transmit level and it is not decoration:
    /// too low and the far end cannot hear it over the noise the network adds,
    /// too high and everything between here and there clips or turns its
    /// automatic gain control down on the whole call.
    pub fn set_drive(&self, drive: f32) {
        self.drive.store(drive.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn type_bytes(&self, bytes: &[u8]) {
        if let Ok(mut q) = self.typed.lock() {
            q.extend_from_slice(bytes);
        }
    }

    /// Ask for the line to be opened on these two devices.
    ///
    /// Replaces any line already open, which is what changing a device in the
    /// window means.
    pub fn open(&self, input: &str, output: &str) {
        self.ask(Request::Open {
            input: input.to_owned(),
            output: output.to_owned(),
        });
    }

    /// Open a line made of packets: this account, out of the SIP file.
    ///
    /// The modem does not know the difference and is not told. What changes
    /// is that a dialled number now has somewhere to go -- `ATD` places a
    /// call rather than being a noise a switch would have heard -- and that
    /// nothing arrives until the far end answers.
    pub fn open_sip(&self, account: &str) {
        self.ask(Request::OpenSip {
            account: account.to_owned(),
        });
    }

    /// Put the line down. The modem stays: `AT` still answers `OK`.
    pub fn close(&self) {
        self.ask(Request::Close);
    }

    /// Send a file over the connection.
    pub fn send_file(&self, path: std::path::PathBuf) {
        self.ask_transfer(TransferRequest::Send(path));
    }

    /// Take whatever the far end offers, into this directory.
    pub fn receive_into(&self, directory: std::path::PathBuf) {
        self.ask_transfer(TransferRequest::Receive(directory));
    }

    /// Stop, with 8.4's cancel sequence.
    pub fn cancel_transfer(&self) {
        self.ask_transfer(TransferRequest::Cancel);
    }

    fn ask_transfer(&self, request: TransferRequest) {
        if let Ok(mut slot) = self.transfer_request.lock() {
            *slot = Some(request);
        }
    }

    fn take_transfer_request(&self) -> Option<TransferRequest> {
        self.transfer_request.lock().ok().and_then(|mut s| s.take())
    }

    /// Bring PPP up over the call, so the two ends can carry IP.
    pub fn start_network(&self) {
        self.ask_network(NetRequest::Start);
    }

    /// Put it down and give the terminal its bytes back.
    pub fn stop_network(&self) {
        self.ask_network(NetRequest::Stop);
    }

    /// One echo to the far end.
    pub fn ping_once(&self) {
        self.ask_network(NetRequest::PingOnce);
    }

    /// Or a stream of them, until told otherwise.
    pub fn ping_repeatedly(&self, on: bool) {
        self.ask_network(NetRequest::PingRepeatedly(on));
    }

    /// Carry web traffic over the link, or stop.
    /// Ask for header compression on the next link.
    pub fn compress_headers(&self, on: bool) {
        self.compress_headers.store(on, Ordering::Relaxed);
    }

    pub fn carry_web(&self, on: bool) {
        self.carry_web.store(on, Ordering::Relaxed);
        self.ask_network(NetRequest::Proxy(on));
    }

    /// Log in to the far end at its prompts, then bring PPP up.
    pub fn log_in(&self) {
        self.ask_network(NetRequest::LogIn);
    }

    /// What to log in with, and whether to answer with a login prompt.
    pub fn set_dialin(&self, settings: DialIn) {
        if let Ok(mut slot) = self.dialin.lock() {
            *slot = settings;
        }
    }

    fn dialin(&self) -> DialIn {
        self.dialin.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Where a login on the call has got to, if one is running.
    pub fn login(&self) -> Option<String> {
        self.login.lock().ok().and_then(|s| s.clone())
    }

    fn set_login(&self, stage: Option<String>) {
        if let Ok(mut slot) = self.login.lock()
            && *slot != stage
        {
            *slot = stage;
        }
    }

    /// What the link is doing, if there is one.
    pub fn network(&self) -> Option<NetView> {
        self.network.lock().ok().and_then(|s| s.clone())
    }

    fn ask_network(&self, request: NetRequest) {
        if let Ok(mut slot) = self.network_request.lock() {
            *slot = Some(request);
        }
    }

    fn take_network_request(&self) -> Option<NetRequest> {
        self.network_request.lock().ok().and_then(|mut s| s.take())
    }

    fn set_network(&self, view: Option<NetView>) {
        if let Ok(mut slot) = self.network.lock() {
            *slot = view;
        }
    }

    /// What the transfer is doing, if one is.
    pub fn transfer(&self) -> Option<TransferView> {
        self.transfer.lock().ok().and_then(|s| s.clone())
    }

    fn set_transfer(&self, view: Option<TransferView>) {
        if let Ok(mut slot) = self.transfer.lock() {
            *slot = view;
        }
    }

    pub fn state(&self) -> LineState {
        self.state.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Whether a request is already waiting, so that one made before the
    /// thread started is not quietly replaced by the one it would have chosen.
    fn has_request(&self) -> bool {
        self.request.lock().map(|s| s.is_some()).unwrap_or(false)
    }

    /// Whether a line was named before this thread started -- on the command
    /// line, or by anything else that got in first.
    ///
    /// Recorded rather than asked, because by the time the window is drawing
    /// frames the request has been taken and acted on and the slot is empty
    /// again: "was one waiting?" and "is one waiting?" are different
    /// questions and only the first has an answer worth having. What it is
    /// for: the window restores whichever line was open when it last closed,
    /// and must not do that over a line somebody asked for by name.
    pub fn was_asked_for_a_line(&self) -> bool {
        self.asked_for_a_line.load(Ordering::Relaxed)
    }

    fn ask(&self, request: Request) {
        if let Ok(mut slot) = self.request.lock() {
            *slot = Some(request);
        }
    }

    fn take_request(&self) -> Option<Request> {
        self.request.lock().ok().and_then(|mut r| r.take())
    }

    /// Ask the modem to send a break, `ms` long. See `Modem::send_break`.
    pub fn send_break(&self, ms: u32) {
        if let Ok(mut slot) = self.break_ms.lock() {
            *slot = Some(ms);
        }
    }

    fn take_break(&self) -> Option<u32> {
        self.break_ms.lock().ok().and_then(|mut slot| slot.take())
    }

    fn take_typed(&self) -> Vec<u8> {
        self.typed.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
    }

    fn set_state(&self, state: LineState) {
        if let Ok(mut slot) = self.state.lock() {
            *slot = state;
        }
    }
}

/// Start the modem. It has no line until the window gives it one.
///
/// There is no device here and no default, deliberately. The default output on
/// a desktop machine is whatever the speakers are plugged into, and a modem
/// handshake played through speakers is both useless and unpleasant.
pub fn spawn(
    tx: Publisher,
    control: Arc<Control>,
    session: Arc<Session>,
    sink: Arc<AudioSink>,
) -> JoinHandle<()> {
    thread::spawn(move || run(tx, control, session, sink))
}

fn run(tx: Publisher, control: Arc<Control>, session: Arc<Session>, sink: Arc<AudioSink>) {
    // The line to open when nobody named one. Decided here rather than in
    // `main` because this is the thread that opens the device, so it is the
    // one that should go looking for it.
    let asked = session.has_request();
    session.asked_for_a_line.store(asked, Ordering::Relaxed);
    if !asked {
        if let Some((input, output)) = preferred_line() {
            session.open(&input, &output);
        } else {
            tx.log(
                Direction::Note,
                "no VB-Audio cables found; choose a line in the window",
            );
        }
    }
    tx.log(Direction::Note, "modem ready");
    tx.log(Direction::Note, "type AT commands; ATD to dial, ATA to answer, +++ to escape");

    // Opened and closed on request, and never handed across a thread: on
    // Windows a cpal stream is not Send and has to stay where it was made.
    let mut audio: Option<Wire> = None;
    let mut modem = Modem::new(FS);
    // V.92 connections that have connected before, by the string dialled:
    // the next call to one opens with the short start-up (V.92 9.2, 9.4).
    modem.remember_connections(crate::remembered::recognised_connections().map(modem::memos::Memos::open));
    modem.set_pinned_rate(session.rate_pinned());
    modem.choose_upstream(session.up_pinned());
    modem.choose_v34_rate(session.v34_rate_pinned());
    modem.choose_v34_symbol_rate(session.v34_symbol_pinned());
    // The rate menu, looked at a few times a second: working it out after a
    // DIL or a fall-back is a choice at every rate.
    let mut menu_looked = Instant::now();
    let mut dil_off_hook = false;
    let mut spectrum = Spectrum::new(FFT_SIZE, FS);
    let mut waveform = Ring::new(SCOPE_LEN);
    // The line as it came, for its level, whatever the scope shows.
    let mut line_ring = Ring::new(SCOPE_LEN);
    let mut bins = vec![0.0f64; SPECTRUM_BINS];
    let mut symbols: std::collections::VecDeque<f32> =
        std::collections::VecDeque::with_capacity(SYMBOL_HISTORY);
    let mut points: std::collections::VecDeque<(f32, f32)> =
        std::collections::VecDeque::with_capacity(SYMBOL_HISTORY);
    // What the scope was last drawing. A data call is one modulation from
    // start to finish, so this never changed and nothing had to notice. A fax
    // call changes eight or ten times: 300 bit/s frames, then a page carrier,
    // then frames again, and the two want different pictures. Carrying the
    // points of one into the other draws a constellation over an eye.
    let mut drawing = modem.shape();
    // How much of the page arriving the window has been handed, and which
    // page that was. A page that starts again -- a new call, or the next page
    // of this one -- has a different number in its call, or fewer lines than
    // were handed over, and gets a new number.
    let (mut fax_page_number, mut fax_lines_handed, mut fax_sheet) = (0u64, 0usize, 0usize);
    // How many of the lines handed over were the page for good, and the
    // call's count of the times the rest were made again.
    let (mut fax_lines_firm, mut fax_revision) = (0usize, 0u64);

    // Whether the SIP call was doing anything last time round, and whether
    // the modem ever took this call up, so that either one ending can be
    // noticed and told to the other. Unused on a sound-card line, which has
    // no call to speak of.
    //
    // The second is per call and not per turn of the loop. It is what keeps
    // an incoming call ringing -- the modem has not answered it, so nothing
    // here will put it down on the modem's behalf -- while still ending a
    // call the modem has finished with, however many turns later that is
    // noticed.
    let mut sip_call_active = false;
    let mut modem_had_the_call = false;
    // Whether the call has already been told to end, and when a number was
    // last handed to the agent without a call yet coming of it.
    let mut asked_to_hang_up = false;
    let mut dialled_at: Option<Instant> = None;

    let mut from_line: Vec<f32> = Vec::with_capacity(4096);
    // Noise added to everything heard, for a line that is too clean to be
    // believed: BINMODEM_LINE_NOISE=-50 is white noise at -50 dBFS RMS.
    let mut line_noise = LineNoise::from_env();
    let mut line_robbed = LineRobbed::from_env();
    let mut from_network: Vec<f32> = Vec::with_capacity(2048);
    let mut to_line: Vec<f32> = Vec::with_capacity(4096);
    // A V.ARC call's frames, at the sound card's own rate, and what of them
    // the scopes are shown at the modem's.
    let mut wide_heard: Vec<f32> = Vec::with_capacity(16_384);
    // What the scopes are shown of a wide line, a sample for each of
    // `from_line`, and whether it is the line after the echo canceller.
    let mut wide_shown: Vec<f32> = Vec::with_capacity(16_384);
    let mut wide_cancelled = false;
    let mut wide_send: Vec<f32> = Vec::with_capacity(16_384);
    let mut wide_sent: Vec<f32> = Vec::with_capacity(4096);
    let mut wide_owed = 0.0f64;
    // The last sample sent, for the scope, when sending is paced apart from
    // hearing and there is not one sent for each heard.
    let mut wide_last = 0.0f32;
    // Why a call could not be run on this line at all, until it is shown.
    let mut refused: Option<String> = None;
    // The spectrum of a V.ARC call, taken at the card's rate so that the
    // waterfall can show the whole of the band the call is using.
    let mut wide_spectrum: Option<(u32, Spectrum)> = None;
    let mut rx_bytes = 0u64;
    let mut tx_bytes = 0u64;
    // What arrived and what was sent, interleaved, so the two stay lined up
    // sample for sample. That pairing is the whole value of the thing: a
    // capture of somebody else's two-wire call has both directions already
    // summed and no filter can pull them apart again, whereas this can be run
    // through a receiver as many times as it takes with the other half of the
    // conversation there to check the answer against.
    let mut recording: Vec<f32> = Vec::new();
    // What crossed inside the error control, written beside the audio. The
    // recording says what was on the line and the terminal says what came out
    // of it, and neither says what the far end sent -- which on a link that
    // establishes and then carries nothing is the only question there is.
    let mut frames: Vec<String> = Vec::new();
    // What the line's start-up did in this block, with where in the block it
    // did it and how far into the call that was: the phase 4 exchange of a
    // V.90 call, told a line at a time as it happens.
    let mut noted: Vec<(usize, f64, String)> = Vec::new();
    let mut was_recording = false;
    let mut trace = std::env::var_os("BINMODEM_VARC_TRACE").and_then(|path| std::fs::File::create(path).ok());
    let (trace_from, mut trace_at) = (Instant::now(), Instant::now());
    let mut tx_peak = 0.0f32;
    let (mut tx_rms, mut rx_rms) = (0.0f32, 0.0f32);
    let (mut errors_before, mut errors_at) = (0u64, Instant::now());
    let mut typed_recently = Instant::now() - Duration::from_secs(1);
    let mut heard_recently = typed_recently;
    // An HST call's retransmissions so far, and when the count last moved:
    // the ARQ lamp flickers for a moment after each.
    let mut hst_resent = (0u64, typed_recently);
    let mut last_state = State::Command;
    // Where inside a start-up the call has got to, logged as it changes. A
    // call that will not come up is always stuck somewhere particular, and a
    // timestamped list of where it went is the difference between debugging it
    // and describing it.
    let mut last_phase = "";
    // The same, for the error control that runs on top of whatever the line
    // settled on.
    let mut last_ec = "";
    // Compressed streams that would not decode. The one fault on this call
    // that says nothing about itself: the link simply goes, and everything
    // still on the panel -- rate, level, carrier -- looks perfect, so it reads
    // as a line fault rather than as the two ends disagreeing about what a
    // codeword means.
    let mut last_undecodable = 0;
    // Whether the line was retraining last time round, and what it was
    // carrying before it started.
    let mut was_retraining = false;
    let mut rates_before = (0, 0);
    // The transfer, while there is one, when it started, and how fast it is
    // going.
    let mut job: Option<Job> = None;
    let mut job_started = Instant::now();
    let mut meter = crate::speed::Speedometer::new();
    // The PPP link, while one is up. Like a transfer it owns the byte stream
    // while it runs, and for the same reason.
    let mut networking: Option<Networking> = None;
    // A login in front of it: the terminal server for a caller, or the script
    // logging in to a far end. It owns the stream too.
    let mut login: Option<Login> = None;
    // Whether there was a call last time round, for noticing a new one.
    let mut was_online = false;
    // When typing was last turned away, so saying so does not fill the
    // transcript.
    let mut refused_typing: Option<Instant> = None;
    // Line time the link has not been told about yet, in milliseconds.
    //
    // The loop turns over on audio arriving, so a round is a block and not a
    // millisecond, and the blocks are not all the same size. Everywhere else
    // that is near enough; here it is not. A Restart timer that runs at a
    // tenth of real time will resend a Configure-Request half a minute after
    // it should, and a round trip measured in rounds of this loop is not a
    // round trip. So the link is given the line's own clock, which is the
    // same one the modem keeps: samples divided by the rate.
    let mut owed_ms = 0.0f64;

    let publish_every = Duration::from_millis(16);
    let mut next_publish = Instant::now();
    let mut last_audio = Instant::now();
    // The same cadence for what the call is doing, which is published from
    // above the early exits rather than with the audio. Its own instant so
    // that neither can starve the other.
    let mut next_call_publish = Instant::now();

    while !control.quit.load(Ordering::Relaxed) {
        if let Some(request) = session.take_request() {
            // A line that was carrying a call takes the call with it. Over SIP
            // the BYE does go out -- `sip::Line` drops its agent before its
            // media, on purpose -- but the modem was never told, so it stayed
            // in State::Data with nothing left to clock it: `audio` is None
            // from here on, the loop takes the "no line" path every time
            // round, and the terminal sits in data state with a call that no
            // longer exists until somebody types +++. It cannot be noticed
            // afterwards either, because the reconciliation further down is
            // reset in the same breath. So the modem is told now, while there
            // is still something to tell it about -- and told it the way the
            // terminal needs to hear it, which is NO CARRIER: nobody at the
            // terminal asked for this, so OK would be an answer to a question
            // it never put.
            let carried_a_call = audio.is_some() && modem.state() != State::Command;
            // Dropping the old one stops its streams, which has to happen
            // before the new ones open on the same device.
            audio = None;
            if carried_a_call {
                tx.log(Direction::Note, "the line went out from under the call");
                modem.carrier_lost();
            }
            let mut state = LineState::default();
            match request {
                Request::OpenSip { account } => match open_sip(&account, &tx) {
                    Ok(line) => {
                        state = LineState {
                            open: true,
                            input: format!("sip: {account}"),
                            output: format!("sip: {account}"),
                            sip: Some(line.progress()),
                            ..LineState::default()
                        };
                        audio = Some(Wire::Sip(Box::new(line)));
                    }
                    Err(e) => {
                        tx.log(Direction::Note, format!("could not open the SIP line: {e}"));
                        state.error = Some(e);
                    }
                },
                Request::Open { input, output } => {
                    match line::Duplex::open(Some(&input), Some(&output), FS) {
                        Ok(open) => {
                            tx.log(
                                Direction::Note,
                                format!(
                                    "line open: out {} at {} Hz, in {} at {} Hz",
                                    open.output_device,
                                    open.output_rate,
                                    open.input_device,
                                    open.input_rate
                                ),
                            );
                            state = LineState {
                                open: true,
                                input: open.input_device.clone(),
                                output: open.output_device.clone(),
                                input_rate: open.input_rate,
                                output_rate: open.output_rate,
                                ..LineState::default()
                            };
                            audio = Some(Wire::Audio(Box::new(open)));
                        }
                        Err(e) => {
                            tx.log(Direction::Note, format!("could not open the line: {e}"));
                            state.error = Some(e);
                        }
                    }
                }
                Request::Close => tx.log(Direction::Note, "line closed"),
            }
            // A dial string the old line never used does not carry over to
            // the new one. It matters in one direction only: a number typed
            // at a sound-card line is a noise a switch would have heard and
            // nothing took it, and handing it to a SIP line minutes later
            // would place a real call nobody asked for.
            modem.take_dial_request();
            modem.take_answer_request();
            sip_call_active = false;
            modem_had_the_call = false;
            asked_to_hang_up = false;
            dialled_at = None;
            session.set_state(state);
        }

        // What the window has asked the PPP link to do.
        if let Some(request) = session.take_network_request() {
            match request {
                NetRequest::Start | NetRequest::LogIn if networking.is_some() => {}
                NetRequest::Start | NetRequest::LogIn if !modem.is_online() => {
                    tx.log(Direction::Note, "ppp: there is no call to run it over");
                }
                NetRequest::Start | NetRequest::LogIn if job.is_some() => {
                    // Both want the whole byte stream, and neither would
                    // survive the other having half of it.
                    tx.log(Direction::Note, "ppp: not while a transfer is running");
                }
                NetRequest::Start => {
                    login = None;
                    let link = start_link(&modem, &session, Vec::new(), None, &tx);
                    networking = Some(link);
                }
                NetRequest::LogIn => {
                    login = Some(Login::call(&session.dialin(), &tx));
                }
                NetRequest::Stop => {
                    if login.take().is_some() {
                        tx.log(Direction::Note, "login: stopped; the terminal is yours again");
                    }
                    if let Some(mut link) = networking.take() {
                        for b in link.stop(&tx) {
                            modem.feed_dte(b);
                        }
                    }
                    session.set_network(None);
                }
                NetRequest::PingOnce => match networking.as_mut() {
                    Some(link) => link.ping_once(&tx),
                    None => tx.log(Direction::Note, "ppp: there is no link to ping over"),
                },
                NetRequest::PingRepeatedly(on) => {
                    if let Some(link) = networking.as_mut() {
                        link.ping_repeatedly(on);
                    }
                }
                NetRequest::Proxy(on) => match networking.as_mut() {
                    Some(link) => link.carry_web(on, &tx),
                    None => tx.log(Direction::Note, "proxy: there is no link to carry it"),
                },
            }
        }

        // A call that has ended takes the link with it: RFC 1661 3.7 calls
        // that the layer below going down, and there is nothing to negotiate
        // with once the carrier has gone.
        if networking.is_some() && !modem.is_online() {
            networking = None;
            session.set_network(None);
            tx.log(Direction::Note, "ppp: the call ended");
        }
        if !modem.is_online() {
            login = None;
        }

        // A call has just come up. If this end answered it and the window
        // says to, the caller meets a login prompt rather than a terminal.
        let online = modem.is_online();
        if online && !was_online {
            let settings = session.dialin();
            if settings.serve && modem.role() == Role::Answering && networking.is_none() && job.is_none() {
                login = Some(Login::serve(&settings, &tx));
            }
        }
        was_online = online;

        // The line's own time since last round, handed to whatever is running
        // above the modem. Taken every round whether or not anything is, so
        // that a link started a minute into a call is not handed that minute
        // all at once -- which fired its restart timer the moment it opened,
        // and sent a second Configure-Request before the first was answered.
        let ms = owed_ms as u32;
        owed_ms -= f64::from(ms);

        if let Some(running) = login.as_mut() {
            let (out, next) = running.step(ms, &tx);
            for b in out {
                modem.feed_dte(b);
            }
            session.set_login(Some(running.stage()));
            match next {
                None => {}
                Some(LoginNext::Ppp { user, early }) => {
                    let serving = running.serving();
                    login = None;
                    let mut link = start_link(&modem, &session, early, serving.then_some(user), &tx);
                    link.hang_up_after = serving;
                    networking = Some(link);
                }
                Some(LoginNext::HangUp(why)) => {
                    login = None;
                    tx.log(Direction::Note, format!("dial-in: hanging up: {why}"));
                    modem.hang_up();
                }
                Some(LoginNext::GiveBack(why)) => {
                    login = None;
                    tx.log(Direction::Note, format!("login: {why}; the terminal is yours again"));
                }
            }
        }
        if login.is_none() {
            session.set_login(None);
        }

        // Drive the link. Its frames go down the line the same way a keystroke
        // does, because to the modem that is what they are.
        if let Some(link) = networking.as_mut() {
            // A quarter of a second of line in the modem and no more. The
            // rest waits in the link, where a page can overtake a download
            // (see `ppp::fair`); in the modem's queue it could not, and
            // handed everything at once that queue grew to seconds. 256
            // octets at least, so a slow line still takes a whole packet.
            let sends = modem.transmit_rate().unwrap_or(2400);
            let ahead = (sends as usize / 32).max(256);
            let room = ahead.saturating_sub(modem.queued());
            // And the link holds a tenth of a second more, which the proxy's
            // connections keep topped up: the line does not wait a round
            // trip for an acknowledgement to bring the next segment.
            link.set_rates(sends, modem.rate().unwrap_or(sends));
            link.set_held(modem.error_control_ceiling().map(|c| c.percent()).filter(|p| *p < 80));
            for b in link.step(ms, room, &tx) {
                modem.feed_dte(b);
            }
            session.set_network(Some(link.view()));
            // A dial-in caller's link that has ended is the end of the call,
            // the way a provider's modem hung up when PPP did.
            if link.hang_up_after && link.ended() {
                tx.log(Direction::Note, "dial-in: the link is down, hanging up");
                modem.hang_up();
                networking = None;
                session.set_network(None);
            }
        }

        // A transfer the window has asked for.
        if let Some(request) = session.take_transfer_request() {
            match request {
                _ if networking.is_some() => {
                    tx.log(Direction::Note, "not while the PPP link is up");
                }
                TransferRequest::Send(path) => match read_to_send(&path) {
                    Ok((info, data)) => {
                        tx.log(
                            Direction::Note,
                            format!("sending {} ({} bytes)", info.name, data.len()),
                        );
                        // What the file goes out at is this end's sending
                        // rate, which on V.34 need not be the one arriving.
                        let rate = modem.transmit_rate().unwrap_or(2400);
                        job = Some(Job::Sending(Box::new(
                            transfer::zmodem::Sender::new(info, data, rate),
                        )));
                        job_started = Instant::now();
                        meter = crate::speed::Speedometer::new();
                    }
                    Err(e) => tx.log(Direction::Note, format!("cannot send it: {e}")),
                },
                TransferRequest::Receive(into) => {
                    tx.log(Direction::Note, "waiting for the far end to send");
                    job = Some(Job::Receiving(Box::default(), into, None));
                    job_started = Instant::now();
                    meter = crate::speed::Speedometer::new();
                }
                TransferRequest::Cancel => {
                    match job.as_mut() {
                        Some(Job::Sending(s)) => s.cancel(),
                        Some(Job::Receiving(r, ..)) => r.cancel(),
                        None => {}
                    }
                    tx.log(Direction::Note, "transfer cancelled");
                }
            }
        }

        // Drive whatever is running. Its output goes down the line the same
        // way a keystroke does, because to the modem it is the same thing.
        if let Some(active) = job.as_mut() {
            // How much more the line will take. Two seconds of it: enough to
            // keep the modem busy through any scheduling hiccup, and short
            // enough that when the far end asks the sender to go back, what
            // has to drain first is two seconds and not the rest of the file.
            // The queue drains at the sending rate, so that is the one to size
            // it by.
            let ahead = (modem.transmit_rate().unwrap_or(2400) as usize / 4).max(1024);
            let room = ahead.saturating_sub(modem.queued());
            // A call that has ended takes the transfer with it, and says so.
            // Left running, the transfer waited out its own patience with
            // the modem in command state, where every header it repeated
            // was typed at the modem as a command.
            let on_line = modem.state() == State::Data;
            if !on_line {
                match active {
                    Job::Sending(s) => s.line_lost(),
                    Job::Receiving(r, ..) => r.line_lost(),
                }
                tx.log(Direction::Note, "the call ended; the transfer ended with it");
            }
            let (out, mut done) = step_job(active, &tx, room);
            if on_line {
                for b in out {
                    modem.feed_dte(b);
                }
            }
            meter.update(job_started.elapsed().as_secs_f64(), done.0.position);
            done.0.recent = meter.recent();
            done.0.average = meter.average();
            done.0.elapsed = meter.elapsed();
            done.0.remaining = done.0.total.and_then(|total| meter.remaining(total));
            // The share of the line a file gets is a share of the direction
            // it is moving in.
            done.0.line_bps =
                if done.0.sending { modem.transmit_rate() } else { modem.rate() };
            session.set_transfer(Some(done.0));
            if done.1 {
                // The last of it stays on the window: what it came to, and how
                // fast, is what anyone who watched it will want to read.
                job = None;
            }
        }

        // Everything the terminal has typed since last time. This goes in
        // whether or not there is a line at all: a modem answers `AT` with
        // `OK` sitting on a desk with nothing plugged into it, and a terminal
        // that had to wait for audio before its own modem would talk to it
        // would feel broken.
        // Before anything typed is acted on, because one of the things that
        // can be typed is the dial that starts a fax call, and the call takes
        // a copy of this as it is built. Set after, it is a block too late
        // and the first call of a session goes out anonymous -- which is what
        // it did, twice, against a real machine.
        //
        // Every block rather than at the dial: the window is a different
        // thread, and a call can be placed by typing at the terminal instead
        // of by pressing the button.
        modem.fax_identification = session.fax_identification();
        modem.fax_offer = session.fax_offer();
        modem.fax_error_correction = session.fax_error_correction();
        modem.fax_jbig = session.fax_jbig();
        modem.fax_colour = session.fax_colour();
        modem.fax_v34 = session.fax_v34();
        if let Some(pages) = session.take_fax_pages() {
            modem.fax_pages = pages;
        }
        if let Some((pictures, lightness)) = session.take_fax_pictures() {
            modem.fax_pictures = pictures;
            modem.fax_lightness = lightness;
        }
        if let Some(call) = modem
            .fax_call()
            .filter(|c| c.role() == fax::call::Role::Answerer)
        {
            let lines = call.lines();
            // Lines shown past a missing frame have been made again: hand
            // over again everything that was not the page for good.
            let mut revised = false;
            if call.lines_revision() != fax_revision {
                fax_revision = call.lines_revision();
                if fax_lines_firm < fax_lines_handed {
                    fax_lines_handed = fax_lines_firm;
                    revised = true;
                }
            }
            if lines.len() < fax_lines_handed || call.sheet() != fax_sheet {
                fax_page_number += 1;
                fax_lines_handed = 0;
                fax_sheet = call.sheet();
                revised = false;
            }
            if lines.len() > fax_lines_handed || revised {
                session.push_fax_lines(Arriving {
                    page: fax_page_number,
                    sheet: fax_sheet,
                    resolution: call.resolution(),
                    from: fax_lines_handed,
                    lines: lines[fax_lines_handed..].to_vec(),
                    tone: call.arriving_picture(fax_lines_handed, lines.len()),
                    revised,
                });
                fax_lines_handed = lines.len();
            }
            fax_lines_firm = call.lines_firm().min(fax_lines_handed);
        }
        while let Some((sheet, page)) = modem.take_received_page() {
            // A page with tone leaves its picture at the same moment, under
            // the same number.
            let picture = modem
                .take_received_picture()
                .filter(|(of, _)| *of == sheet)
                .map(|(_, picture)| std::sync::Arc::new(picture));
            session.set_fax_received((sheet, page, picture));
        }
        let exchanged = modem.take_fax_exchange();
        if !exchanged.is_empty()
            && let Ok(mut v) = session.fax_exchange.lock()
        {
            v.extend(exchanged);
        }

        if session.take_hang_up() {
            tx.log(Direction::Note, "putting the call down");
            modem.hang_up();
            // And the call underneath it, where the line is one made of
            // packets. The two are separate things and this is the one
            // button that has to end both: a modem on hook with a call still
            // up is a trunk still billing, and -- worse -- a state nothing
            // else can get out of, because ATH does nothing once the modem
            // is already on hook and the agent refuses a second call while
            // the first is live.
            if let Some(sip) = audio.as_ref().and_then(Wire::sip) {
                sip.hang_up();
            }
        }
        if let Some(on) = session.take_pcm_upstream() {
            modem.set_pcm_upstream(on);
        }
        if let Some(on) = session.take_x2() {
            modem.set_x2(on);
        }
        // DTMF is for the sound card only. A SIP call has its number in the
        // call request, and tones before the far end answers go nowhere.
        let on_a_sound_card = matches!(audio.as_ref(), Some(Wire::Audio(_)));
        modem.set_tone_dial(on_a_sound_card && session.dtmf_dial.load(Ordering::Relaxed));
        let pressed = session.dtmf_keys.lock().map(|mut k| std::mem::take(&mut *k)).unwrap_or_default();
        if on_a_sound_card {
            for key in pressed {
                modem.send_dtmf(key);
            }
        }
        let heard = modem.take_dtmf_heard();
        if !heard.is_empty() {
            let keys: String = heard.iter().collect();
            tx.log(Direction::Note, format!("DTMF heard: {keys}"));
            if let Ok(mut all) = session.dtmf_heard.lock() {
                all.push_str(&keys);
                // The last 64 keys are enough for a display.
                let extra = all.chars().count().saturating_sub(64);
                if extra > 0 {
                    *all = all.chars().skip(extra).collect();
                }
            }
        }
        if let Some(on) = session.take_k56() {
            modem.set_k56(on);
            modem.set_k56_client(on);
        }
        if let Some(on) = session.take_quick_connect() {
            modem.set_quick_connect(if on {
                modem::QuickConnect::Recognized
            } else {
                modem::QuickConnect::Off
            });
        }
        if session.take_retrain() {
            tx.log(Direction::Note, "retraining the line");
            modem.retrain();
        }
        if let Some(drn) = session.take_rate_request() {
            match modem.choose_rate(drn) {
                modem::RateChosen::Pinned(pinned) => {
                    if let Ok(mut p) = session.rate_pinned.lock() {
                        *p = pinned;
                    }
                    tx.log(Direction::Note, pinned_said(pinned));
                }
                modem::RateChosen::NotNow => tx.log(
                    Direction::Note,
                    "V.90 rate menu: not now -- a renegotiation is under way, or that rate is in use or not offered",
                ),
                modem::RateChosen::Renegotiating => {}
                modem::RateChosen::Retraining(pinned) => {
                    if let Ok(mut p) = session.rate_pinned.lock() {
                        *p = pinned;
                    }
                    tx.log(Direction::Note, format!("{}; retraining to take it", pinned_said(pinned)));
                }
            }
        }
        if let Some(rate) = session.take_v34_rate_request() {
            let chosen = modem.choose_v34_rate(rate);
            if let Ok(mut p) = session.v34_rate_pinned.lock() {
                *p = modem.v34_rate();
            }
            let said = match modem.v34_rate() {
                Some(r) => format!("V.34 rate: at most {} bit/s each way", u32::from(r) * 2400),
                None => "V.34 rate: what the line allows".to_owned(),
            };
            tx.log(
                Direction::Note,
                match chosen {
                    modem::RateChosen::Renegotiating => format!("{said}; renegotiating to take it"),
                    modem::RateChosen::NotNow => format!("{said}; not now -- a renegotiation is under way, from the next one"),
                    _ => format!("{said}, from the next V.34 start-up"),
                },
            );
        }
        if let Some(rate) = session.take_v34_symbol_request() {
            let retraining = modem.choose_v34_symbol_rate(rate);
            if let Ok(mut p) = session.v34_symbol_pinned.lock() {
                *p = modem.v34_symbol_rate();
            }
            let said = match modem.v34_symbol_rate() {
                Some(r) => format!("V.34 symbol rate: {} only", r.nominal()),
                None => "V.34 symbol rate: phase 2 chooses".to_owned(),
            };
            tx.log(
                Direction::Note,
                if retraining { format!("{said}; retraining to take it") } else { format!("{said}, from the next V.34 start-up") },
            );
        }
        if let Some(drn) = session.take_up_request() {
            let (pinned, retraining) = match modem.choose_upstream(drn) {
                modem::RateChosen::Retraining(pinned) => (pinned, true),
                modem::RateChosen::Pinned(pinned) => (pinned, false),
                _ => (drn, false),
            };
            if let Ok(mut p) = session.up_pinned.lock() {
                *p = pinned;
            }
            let said = match pinned {
                Some(drn) => format!("V.92 start-ups will ask for {} bit/s going up", datapump::v92::up_rate(drn)),
                None => "V.92 start-ups will leave the upstream rate to the server".to_owned(),
            };
            tx.log(Direction::Note, if retraining { format!("{said}; retraining to take it") } else { said });
        }
        if menu_looked.elapsed() >= Duration::from_millis(250) {
            menu_looked = Instant::now();
            let menu = modem.rate_menu();
            if let Ok(mut shown) = session.rate_menu.lock()
                && *shown != menu
            {
                *shown = menu;
            }
            // The DIL scope keeps the last call's picture until a new call
            // begins, and then follows the modem: the CP changes with a rate
            // renegotiation, and a retrain reads the DIL again.
            let off_hook = modem.off_hook();
            let probe = modem.dil_probe();
            if let Ok(mut shown) = session.dil_probe.lock() {
                if let Some(probe) = probe {
                    *shown = Some(Arc::new(probe));
                } else if off_hook && !dil_off_hook {
                    *shown = None;
                }
            }
            dil_off_hook = off_hook;
        }

        let typed = session.take_typed();
        if !typed.is_empty() {
            // A keystroke in the middle of a frame is a frame that fails its
            // check, and one typed at a caller's login prompt is typed into
            // somebody else's session. So while anything above the modem has
            // the stream, typing goes nowhere -- except the escape, which is
            // how the call is put down by hand.
            let taken = modem.state() == State::Data
                && (networking.is_some() || login.is_some() || job.is_some());
            if taken && typed != b"+++" {
                // Once every few seconds, not once a keystroke.
                if refused_typing.is_none_or(|at| at.elapsed() > Duration::from_secs(5)) {
                    refused_typing = Some(Instant::now());
                    tx.log(Direction::Note, "not typed: the call is carrying PPP or a login, not the terminal");
                }
            } else {
                typed_recently = Instant::now();
                tx_bytes += typed.len() as u64;
                for b in &typed {
                    modem.feed_dte(*b);
                }
            }
        }
        // After the typing, so that a break follows what was typed before it.
        if let Some(ms) = session.take_break() {
            let note = match modem.send_break(ms) {
                Ok(how) => format!("break of {ms} ms sent {how}"),
                Err(why) => format!("break not sent: {why}"),
            };
            tx.log(Direction::Note, note);
        }

        // V.ARC wants the sound card as it is: both channels, at its own
        // rate, with no conversion in the way. So for as long as the modem
        // has a V.ARC call the two-wire line is put away and the same two
        // devices are opened wide, and when the call is over they go back.
        // The call is the modem's to end; the line only follows.
        //
        // A SIP line is left as it is. What a V.ARC call wants of one is
        // settled when the call is answered, and is dealt with where the
        // samples are; see below.
        match (audio.as_ref(), modem.varc_wanted()) {
            (Some(Wire::Audio(two_wire)), Some(mode)) => {
                let (input, output) = (two_wire.input_device.clone(), two_wire.output_device.clone());
                // The old streams have to stop before new ones open on the
                // same devices.
                drop(audio.take());
                match line::Wide::open(Some(&input), Some(&output)) {
                    Ok(wide) => {
                        tx.log(
                            Direction::Note,
                            format!(
                                "{}: the sound card as it is, {} channels in at {} Hz and {} out at {} Hz",
                                mode.name(),
                                wide.input_channels,
                                wide.rate,
                                wide.output_channels,
                                wide.output_rate
                            ),
                        );
                        audio = Some(Wire::Wide { line: Box::new(wide), input, output });
                        // A new call: whatever the last one was refused for
                        // has been read by now.
                        let mut state = session.state();
                        if state.error.take().is_some() {
                            session.set_state(state);
                        }
                    }
                    Err(e) => {
                        let why = format!("{}: could not open the sound card for it: {e}", mode.name());
                        tx.log(Direction::Note, why.clone());
                        // Where it is seen: the transcript is a tab nobody
                        // has open when a call will not start.
                        refused = Some(why);
                        modem.carrier_lost();
                        audio = line::Duplex::open(Some(&input), Some(&output), FS).ok().map(|l| Wire::Audio(Box::new(l)));
                    }
                }
            }
            (Some(Wire::Wide { input, output, .. }), None) => {
                let (input, output) = (input.clone(), output.clone());
                drop(audio.take());
                match line::Duplex::open(Some(&input), Some(&output), FS) {
                    Ok(two_wire) => audio = Some(Wire::Audio(Box::new(two_wire))),
                    Err(e) => tx.log(Direction::Note, format!("could not reopen the line: {e}")),
                }
            }
            _ => {}
        }
        // A call the modem would not run on this line. The terminal has
        // been told NO CARRIER and the transcript why; neither is where a
        // person looks when a call will not start, so it goes on the line's
        // own row as well, where a line that would not open is reported.
        if let Some(why) = modem.take_call_refused().or_else(|| refused.take()) {
            let mut state = session.state();
            state.error = Some(why);
            session.set_state(state);
        }

        let Some(audio) = audio.as_ref() else {
            drain_dte(
            &mut modem,
            &tx,
            &mut rx_bytes,
            &mut heard_recently,
            job.as_mut(),
            networking.as_mut(),
            login.as_mut(),
        );
            thread::sleep(Duration::from_millis(8));
            continue;
        };

        // A line made of packets has a call to place before it is a line at
        // all, and the dial string is the only thing the modem knows that it
        // needs. This has to happen before the check for samples below and
        // not after it: until the far end answers there are no samples, which
        // is exactly the stretch where the call is being set up.
        if let Some(sip) = audio.sip() {
            let was_active = sip_call_active;
            for said in sip.poll() {
                tx.log(Direction::Note, said);
            }
            if let Some(number) = modem.take_dial_request() {
                sip.dial(&number);
                dialled_at = Some(Instant::now());
            }
            if modem.take_answer_request() || session.take_answer_call() {
                sip.answer();
            }
            // A fax call that hears fax tones asks for T.38 (T.38 Annex D),
            // and once the call is on T.38 its packets go this way.
            modem.serve_t38(sip);
            // A call on its way out is not a call the modem should still be
            // waiting on, which is what `is_a_call` decides: cancelling and
            // hanging up are both states a call leaves by and never comes
            // back from, and a cancel can sit unanswered for as long as the
            // far end likes. Counting those as over costs nothing if the
            // state does move on promptly, and saves the wait if it does
            // not. Asking the agent rather than comparing text here is
            // deliberate: the two crates would otherwise agree about these
            // words only by coincidence, and stop agreeing in silence.
            sip_call_active = sip.up() || sip::ua::state::is_a_call(&sip.status().call);
            let modem_busy = modem.state() != State::Command;
            if modem_busy {
                // This call is one the modem took up. Remembered for as long
                // as the call lasts rather than for one turn of the loop.
                modem_had_the_call = true;
            }
            match reconcile(Between {
                was_active,
                active: sip_call_active,
                modem_busy,
                had_the_call: modem_had_the_call,
                told_to_hang_up: asked_to_hang_up,
                dialled_ago: dialled_at.map(|at| at.elapsed()),
            }) {
                // The call is over -- refused, cancelled, hung up at the far
                // end, or never placed -- and the modem is still waiting for
                // a carrier that cannot arrive. Telling it now is what gets
                // NO CARRIER back to the terminal instead of a silence that
                // lasts until somebody types +++.
                Reconcile::CarrierLost => {
                    modem.carrier_lost();
                    dialled_at = None;
                }
                // The other way round: ATH, or a handshake that gave up,
                // with the call still connected and costing money. Said once
                // and not once every couple of milliseconds -- the agent
                // takes a moment to act on it, and a hang-up asked for ten
                // times is ten BYEs and nine rejections in the trunk's log.
                Reconcile::HangUp => {
                    sip.hang_up();
                    asked_to_hang_up = true;
                }
                Reconcile::Nothing => {}
            }
            if sip_call_active {
                // A number that became a call needs no rescuing.
                dialled_at = None;
            } else {
                modem_had_the_call = false;
                asked_to_hang_up = false;
            }

            // What the window shows about the call, published here and
            // nowhere else.
            //
            // Here because this is above both of the early exits below, and
            // so is reached on every turn of the loop. It used to be
            // published with the audio measurements further down, which is
            // past the point where a block with no samples in it gives up and
            // goes round again -- so it was refreshed only while audio was
            // arriving, and no audio arrives before a call is answered or
            // after one ends. The window's picture of a call that had just
            // ended froze at "up" and stayed there, which is a display that
            // stops being refreshed at exactly the moment the thing it shows
            // stops moving, and is indistinguishable from a display that is
            // right.
            if Instant::now() >= next_call_publish {
                next_call_publish = Instant::now() + publish_every;
                let progress = sip.progress();
                if let Ok(mut state) = session.state.lock() {
                    state.sip = Some(progress);
                }
            }
        }

        from_line.clear();
        from_network.clear();
        // A SIP line also says what arrived at the network's own rate, which
        // is what a digital modem's receiver reads (it ignores it otherwise).
        let on_wide = audio.wide().is_some();
        if let Some(wide) = audio.wide() {
            // A V.ARC call: every frame the card heard goes to the modem as
            // it is and what comes back goes out as it is. The spectrum and
            // the waterfall are taken from the left channel at the card's
            // own rate and drawn out to half of it. The oscilloscope and the
            // level meter were built for the modem's rate and are shown the
            // left channel cut down to it -- every third sample of a 48 kHz
            // card -- which says something is there and measures nothing.
            if wide_spectrum.as_ref().map(|(rate, _)| *rate) != Some(wide.rate) {
                wide_spectrum = Some((wide.rate, Spectrum::new(FFT_SIZE, f64::from(wide.rate))));
            }
            wide_heard.clear();
            wide_shown.clear();
            wide_cancelled = false;
            let after = session.after_echo_canceller();
            wide_send.clear();
            wide_sent.clear();
            wide.receive(&mut wide_heard);
            let rate = f64::from(wide.rate);
            // Two devices at two rates are two lines, one each way: what is
            // heard is stepped as it arrives, and what is sent is made
            // afterwards, as much as the sending device has room for.
            let apart = wide.output_rate != wide.rate;
            for frame in wide_heard.as_chunks::<2>().0 {
                let mut out = [0.0f64; 2];
                if apart {
                    modem.varc_hear(rate, f64::from(wide.output_rate), &[f64::from(frame[0]), f64::from(frame[1])]);
                    out[0] = f64::from(wide_last);
                } else {
                    modem.varc_step(rate, &[f64::from(frame[0]), f64::from(frame[1])], &mut out);
                    wide_send.push(out[0] as f32);
                    wide_send.push(out[1] as f32);
                }
                // The line as it came, or with this end's echo taken out
                // of it: what the receiver of a call on one pair of wires
                // is given.
                let shown = match (after, modem.echo_cancelled()) {
                    (true, Some(cleaned)) => {
                        wide_cancelled = true;
                        cleaned
                    }
                    _ => f64::from(frame[0]),
                };
                if let Some((_, spectrum)) = wide_spectrum.as_mut() {
                    spectrum.push(shown);
                }
                wide_owed += FS;
                if wide_owed >= rate {
                    wide_owed -= rate;
                    from_line.push(frame[0]);
                    wide_shown.push(shown as f32);
                    wide_sent.push(out[0] as f32);
                }
            }
            if apart {
                for _ in 0..wide.wanted() {
                    let mut out = [0.0f64; 2];
                    modem.varc_say(&mut out);
                    wide_send.push(out[0] as f32);
                    wide_send.push(out[1] as f32);
                }
                wide_last = wide_send.as_chunks::<2>().0.last().map_or(wide_last, |f| f[0]);
            }
            wide.transmit(&wide_send);
            for text in modem.take_line_notes() {
                noted.push((0, modem.call_seconds(), text));
            }
        } else {
            match audio.sip() {
                Some(sip) => sip.receive_both(&mut from_line, &mut from_network),
                None => audio.receive(&mut from_line),
            }
        }
        // The network's robbed bit first, and then the noise of the wire
        // after it.
        if let Some((line, network)) = line_robbed.as_mut() {
            line.rob(&mut from_line);
            network.rob(&mut from_network);
        }
        if let Some(noise) = line_noise.as_mut() {
            noise.add(&mut from_line);
        }
        if from_line.is_empty() {
            // Nothing has arrived, so nothing can be stepped: the line is the
            // clock. Still hand the terminal whatever the modem said in the
            // meantime, which is how `OK` gets back before a call exists.
            //
            // And still tell the window what the line is doing, which is the
            // part that was missing. Everything the window shows about a SIP
            // line was published below, past this point -- so it was only
            // ever refreshed while audio was arriving. That is not a quiet
            // corner: no audio arrives before a call is answered, and none
            // arrives after one ends. The moment a call went down the
            // window's picture of it froze at whatever it last was, so the
            // dialler went on saying the call was up and went on offering
            // Hang up, for ever, while every press of it worked perfectly.
            // A display that stops being refreshed exactly when the thing it
            // displays stops moving is indistinguishable from a display that
            // is right.
            drain_dte(
            &mut modem,
            &tx,
            &mut rx_bytes,
            &mut heard_recently,
            job.as_mut(),
            networking.as_mut(),
            login.as_mut(),
        );
            // And the modem's own state, on a line made of packets. The
            // frame the window draws its lamps, its call card and its
            // timeline from is published past this point, where the samples
            // are -- so a call the trunk refused left the window on
            // "negotiating" with the hook lamp lit and the clock running,
            // minutes after the modem had said NO CARRIER and gone back to
            // its command state. With no audio there is nothing on the line
            // either, and the scopes are told that as well.
            if audio.sip().is_some() && last_audio.elapsed() >= QUIET_LINE_AFTER && Instant::now() >= next_publish {
                next_publish = Instant::now() + QUIET_LINE_PUBLISH;
                tx.publish(|f| {
                    f.state = call_state(modem.state(), modem.off_hook());
                    f.carrier = modem.carrier();
                    f.modulation = modem.standard();
                    f.line_phase = modem.line_phase();
                    f.bit_rate = modem.rate();
                    f.tx_bit_rate = modem.transmit_rate();
                    f.leds = Leds {
                        mr: true,
                        tr: true,
                        sd: false,
                        rd: false,
                        cd: modem.carrier(),
                        oh: modem.off_hook(),
                        aa: modem.role() == Role::Answering,
                        hs: modem.rate().is_some_and(|r| r >= 9600),
                        ec: modem.error_controlled(),
                    };
                    f.rx_level_db = -120.0;
                    f.hst = None;
                    f.spectrum_db.fill(-120.0);
                    f.waveform.fill(0.0);
                    f.constellation.clear();
                    f.symbols.clear();
                });
            }
            // And a recording stopped while nothing arrives is stopped now.
            // It was only ever kept past this point, with the samples, so a
            // far end that hung up -- a BYE, and no audio after it -- left
            // Stop pressed and nothing happening, and the recording running
            // on until the next call brought samples to step it with.
            let recording_now = session.recording();
            if was_recording && !recording_now {
                keep(&recording, &frames, &tx, &session);
                recording = Vec::new();
                frames = Vec::new();
                was_recording = false;
            }
            if let Ok(mut state) = session.state.lock() {
                state.recording = recording_now.then_some(recording.len() as f64 / 2.0 / FS);
                // A SIP line with no call on it brings no samples, and that
                // is when most commands are typed.
                if state.selected.as_ref() != Some(modem.selected()) {
                    state.selected = Some(modem.selected().clone());
                }
            }
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        last_audio = Instant::now();
        to_line.clear();
        if on_wide {
            to_line.extend_from_slice(&wide_sent);
        }
        // Only on a call at the network's own rate: see
        // `sip::Line::carries_network_levels`.
        let network_levels = audio.sip().is_some_and(sip::Line::carries_network_levels);
        modem.set_network_a_law(audio.sip().is_some_and(sip::Line::a_law));
        if !from_network.is_empty() && network_levels {
            let levels: Vec<f64> = from_network.iter().map(|l| f64::from(*l)).collect();
            modem.give_network_levels(&levels);
        }
        // A V.ARC call on a SIP line, once V.8 has found V.ARC at both
        // ends. If the call agreed on linear samples the network's own
        // samples are the modem's line, one for one, and what it says goes
        // back as it is. If it is in G.711 the same is true of its
        // codewords. The modem finds out whether they arrive as they were
        // sent, and runs a modulation at the rate of the call if not.
        let mut exact_sent: Option<Vec<f32>> = None;
        // Nothing of a V.ARC call can arrive before the call is up, and what
        // does is the last call's tail, still in the media path. Handed to
        // the modem it chose V.ARC's form from a call with no description
        // yet -- not linear, so G.711 -- and a linear call placed straight
        // after another one came up as "does not carry G.711 codewords" and
        // fell back to V.8 bis.
        if let Some(sip) = audio.sip()
            && modem.varc_wanted().is_some()
            && !sip.up()
        {
            from_line.clear();
            from_network.clear();
        }
        if let Some(sip) = audio.sip()
            && modem.varc_wanted().is_some()
            && sip.up()
        {
            let rate = if sip.linear() {
                modem.varc_exact_line(true);
                sip.linear_rate()
            } else {
                modem.varc_codeword_line(Some(sip.a_law()));
                8000.0
            };
            let mut exact = Vec::with_capacity(from_network.len());
            for &level in &from_network {
                let mut out = [0.0f64];
                modem.varc_step(rate, &[f64::from(level)], &mut out);
                exact.push(out[0] as f32);
            }
            for text in modem.take_line_notes() {
                noted.push((0, modem.call_seconds(), text));
            }
            // A call that gave V.ARC up in there is an ordinary one from
            // the next block on, and has said nothing in this one.
            if modem.varc_wanted().is_some() {
                exact_sent = Some(exact);
            }
        }
        let drive = session.drive();
        // The PCM scope is every sample against the next, and a dense grid
        // of levels wants the full depth whatever the count of them.
        let depth = if modem.shape() == "PCM" { PCM_DEPTH } else { scope_depth(modem.states()) };
        let after_echo_canceller = session.after_echo_canceller();
        let mut cancelled_shown = false;
        for (n, &s) in from_line.iter().enumerate() {
            let heard = f64::from(s);
            // A V.90 server's samples are codewords, and the far encoder
            // only turns them back into the same ones at the level they left:
            // no drive of any other size will do.
            let drive = if modem.exact_levels() { 1.0 } else { drive };
            if !on_wide {
                to_line.push(modem.step(heard) as f32 * drive);
            }
            for text in modem.take_line_notes() {
                noted.push((n, modem.call_seconds(), text));
            }

            if modem.shape() != drawing {
                drawing = modem.shape();
                symbols.clear();
                points.clear();
            }
            if let Some(sym) = modem.take_symbol() {
                if symbols.len() == SYMBOL_HISTORY {
                    symbols.pop_front();
                }
                symbols.push_back(sym as f32);
            }
            if let Some(p) = modem.constellation_point() {
                let p = (p.0 as f32, p.1 as f32);
                // Only when it moves, so a motionless constellation is not
                // filled with copies of one point.
                if points.back() != Some(&p) {
                    // Down to the depth, which falls when data mode ends.
                    while points.len() >= depth {
                        points.pop_front();
                    }
                    points.push_back(p);
                }
            }
            // The line as it came, or as the receiver hears it with this
            // end's echo taken out, which is the signal the demodulator gets.
            let shown = match (after_echo_canceller, modem.echo_cancelled()) {
                // A wide line was stepped above, at its own rate.
                _ if on_wide => {
                    cancelled_shown = wide_cancelled;
                    wide_shown.get(n).map_or(heard, |&s| f64::from(s))
                }
                (true, Some(cleaned)) => {
                    cancelled_shown = true;
                    cleaned
                }
                _ => heard,
            };
            spectrum.push(shown);
            waveform.push(shown as f32);
            line_ring.push(s);
        }
        // A V.ARC call's symbols do not come a sample at a time: they are
        // taken as they have gathered, a grid at a time.
        // And its handshake is tones, which the scope draws as it does any
        // FSK: which tone, along a line.
        let tones = modem.varc_symbols();
        if !tones.is_empty() {
            if modem.shape() != drawing {
                drawing = modem.shape();
                symbols.clear();
                points.clear();
            }
            for tone in tones {
                if symbols.len() == SYMBOL_HISTORY {
                    symbols.pop_front();
                }
                symbols.push_back(tone as f32);
            }
        }
        let gathered = modem.varc_points();
        if !gathered.is_empty() {
            if modem.shape() != drawing {
                drawing = modem.shape();
                symbols.clear();
                points.clear();
            }
            let depth = if modem.shape() == "PCM" { PCM_DEPTH } else { scope_depth(modem.states()) };
            for (i, q) in gathered {
                while points.len() >= depth {
                    points.pop_front();
                }
                points.push_back((i as f32, q as f32));
            }
        }
        // On a SIP line a digital modem's codewords go as they are, with no
        // rate conversion to blur them; see `Modem::take_network_levels`.
        if let (Some(sip), Some(exact)) = (audio.sip(), exact_sent.as_ref()) {
            // V.ARC's samples are the data: nothing may touch them.
            to_line.clear();
            to_line.extend_from_slice(exact);
            sip.transmit_exact(exact);
        } else {
            match (audio.sip(), modem.take_network_levels()) {
                (Some(sip), Some(levels)) if network_levels => {
                    let levels: Vec<f32> = levels.iter().map(|l| *l as f32).collect();
                    sip.transmit_exact(&levels);
                }
                _ => audio.transmit(&to_line),
            }
        }
        owed_ms += from_line.len() as f64 / FS * 1000.0;

        // A trace of what the V.ARC receiver measures, sixty times a
        // second, for looking at how steady it is: BINMODEM_VARC_TRACE names
        // the file.
        if let Some(trace) = trace.as_mut()
            && trace_at.elapsed() >= Duration::from_micros(16_667)
        {
            use std::io::Write as _;
            trace_at = Instant::now();
            let _ = writeln!(
                trace,
                "{:.4},{:.3},{},{},{:?}",
                trace_from.elapsed().as_secs_f64(),
                modem.varc_snr_db().unwrap_or(f64::NAN),
                modem.states(),
                modem.shape(),
                modem.varc_bauds(),
            );
        }

        let recording_now = session.recording();
        // Where this block starts in the recording, if it is going into one.
        let block_at = if was_recording { recording.len() / 2 } else { 0 };
        if recording_now {
            if !was_recording {
                recording.clear();
                tx.log(Direction::Note, "recording");
            }
            // Half an hour at sixteen thousand samples a second in two
            // channels is a hundred and fifteen megabytes, which is where
            // this stops rather than filling the machine. A modem call worth
            // looking at is over in minutes.
            const LIMIT: usize = 16_000 * 2 * 60 * 30;
            if recording.len() < LIMIT {
                for (heard, sent) in from_line.iter().zip(to_line.iter()) {
                    recording.push(*heard);
                    recording.push(*sent);
                }
            }
            let at = recording.len() as f64 / 2.0 / FS;
            for f in modem.take_frame_log() {
                frames.push(frame_line(at, &f));
            }
        } else if was_recording {
            keep(&recording, &frames, &tx, &session);
            recording = Vec::new();
            frames = Vec::new();
        }
        was_recording = recording_now;
        // Timed by the recording where there is one, so that each line can be
        // found in the capture, and written beside its frames; by the call
        // otherwise.
        for (n, into_call, text) in noted.drain(..) {
            let line = format!("{}: {text}", modem.standard());
            if recording_now {
                let at = (block_at + n) as f64 / FS;
                frames.push(format!("{at:9.3}  --  {line}"));
                tx.log(Direction::Note, format!("{line} ({at:.3} s into the recording)"));
            } else {
                tx.log(Direction::Note, format!("{line} ({into_call:.3} s into the call)"));
            }
        }

        // Decays rather than resets, so a peak stays up long enough to read
        // instead of flickering past between repaints.
        let block_peak = to_line.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        tx_peak = (tx_peak * 0.90).max(block_peak);
        // Averaged slowly, and only over blocks that carry something: a mean
        // that includes the gaps is a mean of how much of the time the modem
        // was talking, which is not the question.
        let mean = |b: &[f32]| {
            (b.iter().map(|s| s * s).sum::<f32>() / b.len().max(1) as f32).sqrt()
        };
        let (tx_now, rx_now) = (mean(&to_line), mean(&from_line));
        if let Some((tx, rx)) = both_carrying(tx_now, rx_now) {
            tx_rms = tx_rms * 0.95 + tx * 0.05;
            rx_rms = rx_rms * 0.95 + rx * 0.05;
        }
        // What the monitor plays is what the modem heard, so the ear and the
        // scopes are looking at the same thing.
        sink.push(&from_line);

        drain_dte(
            &mut modem,
            &tx,
            &mut rx_bytes,
            &mut heard_recently,
            job.as_mut(),
            networking.as_mut(),
            login.as_mut(),
        );

        // A retrain is not a new call and the terminal is told nothing about
        // it, so the transcript is the only place it shows. Which rate it
        // comes back at is the interesting part: a line that has got worse
        // gives back a slower one, and that is the whole point of the
        // procedure.
        let retraining = modem.retraining();
        if retraining != was_retraining {
            let rates =
                (modem.rate().unwrap_or(0), modem.transmit_rate().unwrap_or(0));
            if retraining {
                rates_before = rates;
                tx.log(
                    Direction::Note,
                    format!("retraining, was {}", line_rates(&modem)),
                );
            } else {
                let note = retrain_went(rates_before, rates);
                tx.log(
                    Direction::Note,
                    format!(
                        "retrained: {}, {note} ({} so far)",
                        line_rates(&modem),
                        modem.retrains()
                    ),
                );
            }
            was_retraining = retraining;
        }

        let phase = modem.line_phase();
        if phase != last_phase {
            if phase != "on hook" {
                tx.log(Direction::Note, format!("{}: {phase}", modem.standard()));
            }
            last_phase = phase;
        }

        // The layer above the line, traced the same way. A call that connects
        // without error control has failed at one of these steps, and which
        // one is the whole of the diagnosis.
        let ec = modem.error_control_phase();
        if ec != last_ec {
            if !ec.is_empty() {
                let detail = if let Some(name) = modem.compression_name() {
                    format!(", {name}")
                } else if ec == "connected" {
                    ", no compression".to_owned()
                } else {
                    String::new()
                };
                tx.log(Direction::Note, format!("V.42: {ec}{detail}"));
            }
            last_ec = ec;
        }

        let undecodable = modem.undecodable_streams();
        if undecodable > last_undecodable {
            last_undecodable = undecodable;
            let name = modem.compression_name().unwrap_or("compression");
            let action = if undecodable > ec::stack::UNDECODABLE_RESETS {
                "so the link is being put down".to_owned()
            } else {
                format!(
                    "so the link is being re-established to start both dictionaries again \
                     ({undecodable} of {})",
                    ec::stack::UNDECODABLE_RESETS
                )
            };
            tx.log(Direction::Note, format!("{name}: what arrived would not decode, {action}"));
        }

        let state = modem.state();
        if state != last_state {
            let note = match state {
                State::Command => "on hook".to_owned(),
                State::Handshaking => "handshaking".to_owned(),
                // The one moment worth reporting in full. Everything here is
                // settled by then and none of it is visible from the terminal
                // side, which sees a CONNECT and a rate and nothing else.
                State::Data => {
                    let mut s = format!(
                        "connected: {} at {}, error control {}, compression {}",
                        modem.standard(),
                        line_rates(&modem),
                        modem.error_control_detail(),
                        modem.compression_name().unwrap_or("off")
                    );
                    // A count that climbs while the terminal still reads
                    // correctly is LAPM doing its job, and is the only view of
                    // how hard it is having to work.
                    let damaged = modem.damaged_frames();
                    if damaged > 0 {
                        s.push_str(&format!(", {damaged} frames damaged"));
                    }
                    if let Some(r) = modem.reflection() {
                        s.push_str(&format!(
                            ", echo found {:.0} ms away at {:.2} of the line",
                            r.delay as f64 / FS * 1000.0,
                            r.strength
                        ));
                    }
                    s
                }
                State::OnlineCommand => "escaped to command state".to_owned(),
            };
            tx.log(Direction::Note, note);
            last_state = state;
        }

        if Instant::now() >= next_publish {
            next_publish = Instant::now() + publish_every;
            // On a V.ARC call the spectrum is the card's, out to half its
            // rate; otherwise a telephone channel's, out to 4 kHz.
            let wide_rate = audio.wide().map(|w| f64::from(w.rate));
            match (wide_rate, wide_spectrum.as_mut()) {
                (Some(_), Some((_, wide))) => {
                    if wide.ready() {
                        wide.magnitudes_db(&mut bins);
                    }
                }
                _ => {
                    if spectrum.ready() {
                        spectrum.magnitudes_db(&mut bins);
                    }
                }
            }
            let level = {
                let n = line_ring.data.len().max(1);
                (line_ring.data.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>()
                    / n as f64)
                    .sqrt()
            };
            let rate = modem.rate();
            let transmit_rate = modem.transmit_rate();
            let recent = |at: Instant| at.elapsed() < Duration::from_millis(250);

            tx.publish(|f| {
                f.sample_rate = FS;
                waveform.copy_into(&mut f.waveform);
                for (slot, &v) in f.spectrum_db.iter_mut().zip(bins.iter()) {
                    *slot = v as f32;
                }
                f.hz_per_bin = wide_rate.unwrap_or(FS) / FFT_SIZE as f64;
                // A V.ARC call on a SIP line fills the call's whole 8 kHz.
                let narrow = if modem.varc_wanted().is_some() { FS / 2.0 } else { crate::scopes::DISPLAY_HZ };
                f.display_hz = wide_rate.map_or(narrow, |rate| rate / 2.0);
                f.rx_level_db = (20.0 * (level + 1e-9).log10()) as f32;
                f.carrier = modem.carrier();
                f.state = call_state(state, modem.off_hook());
                f.modulation = modem.standard();
                f.line_phase = modem.line_phase();
                f.distant.clear();
                f.distant.extend(modem.distant());
                f.bit_rate = rate;
                f.tx_bit_rate = transmit_rate;
                f.rx_bytes = rx_bytes;
                f.tx_bytes = tx_bytes;
                f.echo_loss_db = modem.echo_return_loss_now();
                f.echo_trained_db = modem.echo_return_loss();
                f.reception = modem.reception();
                f.pcm = modem.pcm_levels().map(|(levels, sending, (slowest, fastest))| telemetry::PcmLevels {
                    count: levels.count,
                    lowest: levels.lowest,
                    highest: levels.highest,
                    dbm0: levels.dbm0,
                    training_dbm0: levels.training_dbm0,
                    sending,
                    slowest,
                    fastest,
                });
                f.fax_class = modem.is_fax_class();
                if let Some(call) = modem.fax_call() {
                    f.fax_phase = Some(call.phase_name());
                    f.fax_identity = call.identity().to_owned();
                    f.fax_non_standard = call.non_standard().map(<[u8]>::to_vec);
                    f.fax_capabilities = call.capability_field().map(<[u8]>::to_vec);
                    f.fax_progress = call.progress();
                    f.fax_rate = call.rate();
                    f.fax_symbol_rate = call.symbol_rate().unwrap_or(0);
                    f.fax_lines = call.lines_received();
                    f.fax_sheet = call.sheet();
                    f.fax_sheets = call.sheets();
                    f.fax_error_correction = call.error_correction();
                    f.fax_coding = call.coding().name();
                    f.fax_sending = call.role() == fax::call::Role::Caller;
                    f.fax_trouble = call.trouble().map(str::to_owned);
                }
                f.echo_at = modem.reflection().map(|r| (r.delay, r.strength));
                f.after_echo_canceller = cancelled_shown;
                let echo = modem.echo_state().unwrap_or_default();
                (f.echo_moves, f.echo_moved, f.echo_network_gain) = (echo.jumps, echo.moved, echo.network_gain);
                f.code = modem.varc_code().map(|(n, k)| (n as u16, k as u16));
                f.squeeze = modem.varc_compression();
                // The band a carrier at a time, thinned to what a small
                // scope can draw: each entry the mean of its neighbours.
                let carriers = modem.varc_carriers();
                let every = carriers.len().div_ceil(220).max(1);
                f.carriers.clear();
                f.carriers.extend(carriers.chunks(every).map(|group| {
                    let n = group.len() as f64;
                    (
                        (group.iter().map(|c| c.0).sum::<f64>() / n) as f32,
                        (group.iter().map(|c| c.1).sum::<f64>() / n) as f32,
                        (group.iter().map(|c| f64::from(c.2)).sum::<f64>() / n) as f32,
                    )
                }));
                f.echo.clear();
                f.echo.extend(modem.varc_echo_response().iter().map(|t| *t as f32));
                // Below nought for a canceller that has found nothing yet.
                f.echo_delay_ms = match modem.varc_echo().first() {
                    None => 0.0,
                    Some((_, None)) => -1.0,
                    Some((_, Some(delay))) => wide_rate.map_or(0.0, |rate| 1000.0 * *delay as f64 / rate) as f32,
                };
                f.far_end = modem.varc_far_end().map(|(report, trim)| telemetry::FarEnd {
                    level_db: report.level_db as f32,
                    peak_db: report.peak_db as f32,
                    clipped: report.clipped,
                    snr_db: report.snr_db as f32,
                    trim_db: trim as f32,
                });
                f.v34_link = modem.v34_link_reports().map(|(ours, far)| {
                    let figures = |r: datapump::v34::link::LinkReport| telemetry::LinkFigures {
                        snr_db: r.snr_db as f32,
                        band_snr_db: r.band_snr_db.map(|b| b as f32),
                        margin_db: r.margin_db as f32,
                        receive_rate: u32::from(r.receive_rate) * 2400,
                        best_rate: u32::from(r.best_rate) * 2400,
                        level_db: r.level_db as f32,
                        clipped: u32::from(r.clipped),
                        echo_loss_db: r.echo_loss_db.map(|db| db as f32),
                        drift_ppm: r.drift_ppm as f32,
                        precoding_gain_db: r.precoding_gain_db as f32,
                        strays: u32::from(r.strays),
                        frame_errors: u32::from(r.frame_errors),
                        renegotiations: u32::from(r.renegotiations),
                        retrains: u32::from(r.retrains),
                    };
                    let (actions, last) = modem.v34_automatic_actions();
                    telemetry::V34Link {
                        ours: figures(ours),
                        far: far.map(figures),
                        actions,
                        last_action: match last {
                            Some(datapump::v34::training::Action::Up) => "up",
                            Some(datapump::v34::training::Action::Down) => "down",
                            Some(datapump::v34::training::Action::Level(_)) => "level",
                            None => "",
                        },
                        reduction_db: modem.v34_transmit_reduction(),
                    }
                });
                f.tones = modem.states();
                f.constellation_peak = modem.constellation_peak();
                f.symbol_label = modem.shape();
                f.snr_db = modem
                    .residual_error()
                    .map(|e| {
                        // The decision margin as decibels, so a tighter
                        // constellation reads as a larger number.
                        (-20.0 * e.max(1e-3).log10()) as f32
                    })
                    // A V.ARC receiver measures the ratio itself.
                    .or_else(|| modem.varc_snr_db().map(|db| db as f32));
                f.symbols.clear();
                f.symbols.extend(symbols.iter().copied());
                f.constellation.clear();
                f.constellation.extend(points.iter().copied());
                f.hst = modem.hst_status().map(|h| {
                    if h.retransmitted > hst_resent.0 {
                        hst_resent.1 = Instant::now();
                    }
                    hst_resent.0 = h.retransmitted;
                    telemetry::HstFace {
                        forward: h.forward,
                        back: h.back,
                        sending_fast: h.sending_fast,
                        started: h.started,
                        linked: h.linked,
                        training: h.training,
                        retransmitting: hst_resent.1.elapsed() < Duration::from_millis(400),
                        answering: modem.role() == Role::Answering,
                        phase: h.phase,
                    }
                });
                f.leds = Leds {
                    mr: true,
                    tr: true,
                    sd: recent(typed_recently),
                    rd: recent(heard_recently),
                    cd: modem.carrier(),
                    oh: modem.off_hook(),
                    aa: modem.role() == Role::Answering,
                    hs: rate.is_some_and(|r| r >= 9600),
                    ec: modem.error_controlled(),
                };
            });

            // A line that loses samples is one the modem is not keeping up
            // with, and timing recovery has no way to know a sample went
            // missing: it reads the gap as the clock having moved. Worth
            // showing while it is happening rather than in a summary nobody
            // reads.
            let dropped = audio.dropped_in();
            let underruns = audio.underruns();
            if let Ok(mut state) = session.state.lock() {
                state.dropped = dropped;
                state.underruns = underruns;
                if state.selected.as_ref() != Some(modem.selected()) {
                    state.selected = Some(modem.selected().clone());
                }
                state.tx_peak = tx_peak;
                state.tx_rms = tx_rms;
                state.rx_rms = rx_rms;
                state.busy = modem.off_hook() || modem.state() != State::Command;
                state.recording = recording_now
                    .then_some(recording.len() as f64 / 2.0 / FS);
                let errors = modem.framing_errors();
                let since = errors_at.elapsed().as_secs_f64();
                if since >= 1.0 {
                    state.framing_errors_per_second =
                        (errors - errors_before) as f64 / since;
                    errors_before = errors;
                    errors_at = Instant::now();
                }
                state.framing_errors = errors;
            }
        }
    }

    // The line is closing with a recording still running, which is what
    // happens when somebody shuts the window on a call rather than pressing
    // stop first. Writing it out here is the difference between having the
    // call and not: it is over, it is the one that was worth keeping, and the
    // obvious thing to do next is close the window.
    if was_recording {
        keep(&recording, &frames, &tx, &session);
    }
}

/// The two levels, when comparing them means anything.
///
/// Both or neither, and that is the whole of it. These two numbers exist to be
/// divided by each other, and averaging them over different stretches of time
/// makes the quotient a comparison of two different moments.
///
/// Gated separately, which is how this was written, the reading drifts on its
/// own after a call ends: a far end that has hung up leaves line noise at
/// sixty decibels down, which still clears any threshold worth having, so its
/// average walks toward the floor -- while this end stops transmitting exactly
/// and freezes at its last real value. The gap grows with nothing behind it.
/// A recorded call where the two ends were within half a decibel of each other
/// was being shown as +11.6 dB, and the drive was being set by it.
fn both_carrying(tx: f32, rx: f32) -> Option<(f32, f32)> {
    const CARRYING: f32 = 1.0e-4;
    (tx > CARRYING && rx > CARRYING).then_some((tx, rx))
}

/// One frame, as a line of a log: when, which way, and every octet of it.
///
/// The address and control are left in. Naming them here would mean decoding
/// them twice, and the frames worth reading in this file are the ones that did
/// not decode -- so what it holds is what arrived, and the reading is done by
/// whoever opens it.
fn frame_line(at: f64, f: &ec::stack::Crossed) -> String {
    let way = match (f.outbound, f.intact) {
        (true, _) => "tx",
        (false, true) => "rx",
        (false, false) => "!!",
    };
    let hex: String =
        f.body.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ");
    let text: String = f
        .body
        .iter()
        .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
        .collect();
    format!("{at:9.3}  {way}  {:3}  {hex}  |{text}|", f.body.len())
}

/// Write a recording out and say so, wherever the decision to keep it was made.
fn keep(
    recording: &[f32],
    frames: &[String],
    tx: &Publisher,
    session: &Arc<Session>,
) {
    if recording.is_empty() {
        return;
    }
    let seconds = recording.len() as f64 / 2.0 / FS;
    match save(recording) {
        Ok(path) => {
            tx.log(Direction::Note, format!("kept {seconds:.1} s as {path}"));
            if !frames.is_empty() {
                let beside = format!("{path}.frames.txt");
                let head = "        s  way  len  frame
";
                let body: String = frames.join("
");
                match std::fs::write(&beside, format!("{head}{body}
")) {
                    Ok(()) => tx.log(
                        Direction::Note,
                        format!("{} frames as {beside}", frames.len()),
                    ),
                    Err(e) => tx.log(
                        Direction::Note,
                        format!("could not write the frames: {e}"),
                    ),
                }
            }
            if let Ok(mut state) = session.state.lock() {
                state.recorded_to = Some(path);
            }
        }
        Err(e) => tx.log(Direction::Note, format!("could not write it: {e}")),
    }
}

/// Write a recording out, and say where it went.
///
/// Named by the clock rather than by anything about the call, because what
/// makes one of these worth keeping is usually not known until afterwards.
fn save(samples: &[f32]) -> Result<String, String> {
    let dir = std::path::Path::new("captures");
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("live-{stamp}.wav"));
    // Two channels: what arrived, and what was sent at the same instant.
    line::wav::write_channels(&path, samples, 2, FS as u32).map_err(|e| e.to_string())?;
    // Absolute, because "captures" is relative to wherever the program was
    // started from -- which since it became one file to hand somebody is the
    // directory that file sits in, and not the one the source is in. A
    // recording nobody can find is a recording that was not kept.
    Ok(std::fs::canonicalize(&path)
        .unwrap_or(path)
        .display()
        .to_string()
        .trim_start_matches(r"\?\")
        .to_owned())
}

/// Hand the terminal everything the modem has to say.
/// Read a file and describe it, for a ZFILE frame.
fn read_to_send(path: &std::path::Path) -> Result<(transfer::zmodem::FileInfo, Vec<u8>), String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    // Clause 13's modification date: seconds since 1970 UTC, and 0 where it is
    // not known -- which the far end is told to read as "the date it arrived".
    let modified = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let length = Some(data.len() as u64);
    Ok((transfer::zmodem::FileInfo { name, length, modified, mode: 0 }, data))
}

/// One round of a transfer: what it wants to say, and where it has got to.
///
/// Returns the view for the window and whether the job is over.
fn step_job(job: &mut Job, tx: &Publisher, room: usize) -> (Vec<u8>, (TransferView, bool)) {
    use transfer::zmodem::State;
    let (out, mut view, over) = match job {
        Job::Sending(s) => {
            s.tick(TICK_MS);
            s.set_room(room);
            let p = s.progress();
            let state = s.state();
            (
                s.take_out(),
                TransferView {
                    sending: true,
                    name: p.name,
                    position: p.position,
                    total: p.total,
                    rewinds: p.rewinds,
                    resent: p.resent,
                    damaged: 0,
                    outcome: describe(state),
                    finished: matches!(state, State::Done | State::Failed(_)),
                    written_to: None,
                    ..TransferView::default()
                },
                matches!(state, State::Done | State::Failed(_)),
            )
        }
        Job::Receiving(r, into, written) => {
            r.tick(TICK_MS);
            let p = r.progress();
            let state = r.state();
            // Each file as it lands rather than the last one once the session
            // is over: of a batch, that kept only the last, and a session that
            // failed partway kept none of the files already here.
            for got in r.take_arrived() {
                // 8.2 leaves the name to the receiver's judgement, and a board
                // is not a trusted party: `safe_name` is what keeps a
                // directory traversal out of the file system. Checked again
                // here as the path it becomes, since what counts as leaving a
                // folder is this machine's business.
                let name = got.file.safe_name();
                let one_part = {
                    let mut parts = std::path::Path::new(&name).components();
                    matches!(
                        (parts.next(), parts.next()),
                        (Some(std::path::Component::Normal(_)), None)
                    )
                };
                let name = if one_part { name } else { "received".to_owned() };
                let path = into.join(name);
                let _ = std::fs::create_dir_all(&*into);
                match std::fs::write(&path, &got.data) {
                    Ok(()) => {
                        let shown = std::fs::canonicalize(&path)
                            .unwrap_or(path)
                            .display()
                            .to_string()
                            .trim_start_matches(LONG_PATH)
                            .to_owned();
                        tx.log(
                            Direction::Note,
                            format!("kept {} bytes as {shown}", got.data.len()),
                        );
                        *written = Some(shown);
                    }
                    Err(e) => tx.log(Direction::Note, format!("could not write it: {e}")),
                }
            }
            (
                r.take_out(),
                TransferView {
                    sending: false,
                    name: p.name,
                    position: p.position,
                    total: p.total,
                    rewinds: p.rewinds,
                    resent: 0,
                    damaged: r.damaged(),
                    outcome: describe(state),
                    finished: matches!(state, State::Done | State::Failed(_)),
                    written_to: written.clone(),
                    ..TransferView::default()
                },
                matches!(state, State::Done | State::Failed(_)),
            )
        }
    };
    if over && view.outcome.is_empty() {
        view.outcome = "over".to_owned();
    }
    (out, (view, over))
}

/// What to show for a state, in words rather than in its own terms.
fn describe(state: transfer::zmodem::State) -> String {
    use transfer::zmodem::send::Failure;
    use transfer::zmodem::State;
    match state {
        State::Greeting => "starting".to_owned(),
        State::Offering => "offering the file".to_owned(),
        State::Sending => String::new(),
        State::Finishing => "finishing".to_owned(),
        State::Done => "done".to_owned(),
        State::Failed(Failure::NoAnswer) => "the far end never answered".to_owned(),
        State::Failed(Failure::Cancelled) => "cancelled".to_owned(),
        State::Failed(Failure::Skipped) => "the far end did not want it".to_owned(),
        State::Failed(Failure::FarEndError) => "the far end could not write it".to_owned(),
        State::Failed(Failure::LineLost) => "the call ended".to_owned(),
    }
}

/// Windows' own prefix on a canonical path, which nobody wants to read.
const LONG_PATH: &str = r"\\?\";

/// How long a round of the loop is worth calling, for the protocol's timers.
///
/// The loop turns over on audio arriving rather than on a clock, and a
/// millisecond a round is near enough at the block sizes involved.
const TICK_MS: u32 = 1;

/// Everything the modem has to say, and who it is for.
///
/// A transfer or a PPP link takes the stream while it runs; otherwise it goes
/// to the screen. The two cannot both be running, so the order they are tried
/// in here decides nothing.
fn drain_dte(
    modem: &mut Modem,
    tx: &Publisher,
    rx_bytes: &mut u64,
    heard: &mut Instant,
    job: Option<&mut Job>,
    network: Option<&mut Networking>,
    login: Option<&mut Login>,
) {
    let out = modem.take_dte();
    if out.is_empty() {
        return;
    }
    *rx_bytes += out.len() as u64;
    *heard = Instant::now();
    match (job, network, login) {
        (Some(Job::Sending(s)), _, _) => s.feed(&out),
        (Some(Job::Receiving(r, ..)), _, _) => r.feed(&out),
        (None, Some(link), _) => link.feed(&out),
        (None, None, Some(running)) => running.feed(&out, tx),
        (None, None, None) => tx.line_data(&out),
    }
}

/// Bring PPP up over the call, with whatever authentication the window's
/// settings and the way the call started call for.
///
/// `served` is Some for a caller who came in through the login prompt: with a
/// name in it if they logged in there, which is enough, and None inside if
/// they went straight to PPP, which then has to ask. Otherwise an answering
/// end asks only if the window says calls are answered with a login, and a
/// calling end offers the account to a far end that asks.
fn start_link(
    modem: &Modem,
    session: &Session,
    early: Vec<u8>,
    served: Option<Option<String>>,
    tx: &Publisher,
) -> Networking {
    let settings = session.dialin();
    let role = modem.role();
    let asks = match &served {
        Some(user) => user.is_none(),
        None => role == Role::Answering && settings.serve,
    };
    let authentication = ppp::link::Authentication {
        account: (!settings.account.name.is_empty()).then(|| settings.account.clone()),
        callers: asks.then(|| settings.callers()),
        name: "binmodem".to_owned(),
        seed: crate::dialin::challenge_seed(),
    };
    let mut link = Networking::start(
        role,
        authentication,
        session.compress_headers.load(Ordering::Relaxed),
        settings.link,
        tx,
    );
    // A link is where it shows that error control's window is smaller than
    // the line: a download runs at the window's pace and not the modem's.
    // Said once, with the way round it, when less than four fifths gets
    // through.
    if let Some(c) = modem.error_control_ceiling().filter(|c| c.percent() < 80) {
        tx.log(
            Direction::Note,
            format!(
                "ppp: error control holds this link to about {} octets/s, {} % of the line: the far end \
                 allows {} frames of {} octets unacknowledged and the round trip is {} ms. A call with \
                 no error control (the tick in the network window, or AT\\N0 before dialling) has no such \
                 limit, and no correction either",
                c.octets_per_second,
                c.percent(),
                c.window,
                c.frame,
                c.round_trip_ms
            ),
        );
    }
    if session.carry_web.load(Ordering::Relaxed) {
        link.carry_web(true, tx);
    }
    if !early.is_empty() {
        link.feed(&early);
    }
    link
}


#[cfg(test)]
mod reconciliation_tests {
    use super::{Between, DIAL_GIVES_UP, Reconcile, reconcile};
    use std::time::Duration;

    /// A call, from the number being handed over to the modem hanging up on
    /// it, one turn of the line thread's loop at a time.
    ///
    /// Written as the sequence rather than as separate cases because the
    /// fault this replaces was not in any one case: every branch was right,
    /// and the order they came in was what went wrong. The version before
    /// this fired on the single turn where the modem went on hook, so a turn
    /// on which the call read as inactive -- the twenty milliseconds before
    /// the agent thread sets "dialling", or the window while a CANCEL is
    /// outstanding -- lost that edge for good, and left a call no control in
    /// the window could end.
    #[test]
    fn a_call_from_dialling_to_hanging_up() {
        let mut had = false;
        let mut told = false;
        let mut was = false;
        // (active, busy, dialled ago) -> what should happen
        let turns: &[(bool, bool, Option<Duration>, Reconcile)] = &[
            // ATD: the modem goes off hook at once, and for a turn or two the
            // agent has not caught up. Nothing is wrong yet.
            (false, true, Some(Duration::ZERO), Reconcile::Nothing),
            (false, true, Some(Duration::from_millis(20)), Reconcile::Nothing),
            // The agent reports the call, and the far end answers it.
            (true, true, None, Reconcile::Nothing),
            (true, true, None, Reconcile::Nothing),
            // ATH. The modem is on hook and the call is not, so it is ended --
            // once.
            (true, false, None, Reconcile::HangUp),
            (true, false, None, Reconcile::Nothing),
            (true, false, None, Reconcile::Nothing),
            // And it goes.
            (false, false, None, Reconcile::Nothing),
        ];
        for (n, (active, busy, ago, want)) in turns.iter().enumerate() {
            if *busy {
                had = true;
            }
            let got = reconcile(Between {
                was_active: was,
                active: *active,
                modem_busy: *busy,
                had_the_call: had,
                told_to_hang_up: told,
                dialled_ago: *ago,
            });
            assert_eq!(got, *want, "turn {n}");
            if got == Reconcile::HangUp {
                told = true;
            }
            if !*active {
                had = false;
                told = false;
            }
            was = *active;
        }
    }

    /// The far end hangs up while the modem is still handshaking. The modem
    /// has no way to know -- over packets there is no carrier to lose -- so it
    /// has to be told, or it waits for one for ever.
    #[test]
    fn a_call_that_goes_away_under_the_modem_is_told_to_the_modem() {
        let ended = reconcile(Between {
            was_active: true,
            active: false,
            modem_busy: true,
            had_the_call: true,
            told_to_hang_up: false,
            dialled_ago: None,
        });
        assert_eq!(ended, Reconcile::CarrierLost);
    }

    /// A dial the agent refused -- because a call was already up, or because
    /// the next hop would not resolve -- never becomes a call at all, so
    /// there is no "it ended" edge to notice. Without the clock the modem
    /// waits for a carrier on a call that was never placed, silently, with
    /// none of its own timers running because nothing is stepping it.
    #[test]
    fn a_dial_that_never_became_a_call_still_reaches_the_modem() {
        let just_now = Between {
            was_active: false,
            active: false,
            modem_busy: true,
            had_the_call: false,
            told_to_hang_up: false,
            dialled_ago: Some(Duration::from_secs(1)),
        };
        assert_eq!(reconcile(just_now), Reconcile::Nothing, "too soon to give up");

        let waited = Between {
            dialled_ago: Some(DIAL_GIVES_UP),
            ..just_now
        };
        assert_eq!(reconcile(waited), Reconcile::CarrierLost);
    }

    /// An incoming call is left alone. The modem has not answered it, so
    /// nothing here may put it down on the modem's behalf -- that is the
    /// whole reason the "did the modem ever take this call up" question is
    /// asked rather than "is the modem busy".
    #[test]
    fn a_call_ringing_here_is_not_hung_up_for_the_modem() {
        let ringing = Between {
            was_active: true,
            active: true,
            modem_busy: false,
            had_the_call: false,
            told_to_hang_up: false,
            dialled_ago: None,
        };
        assert_eq!(reconcile(ringing), Reconcile::Nothing);
    }

    /// Nothing at all is happening, which is most of the time.
    #[test]
    fn an_idle_line_is_left_alone() {
        let idle = Between {
            was_active: false,
            active: false,
            modem_busy: false,
            had_the_call: false,
            told_to_hang_up: false,
            dialled_ago: None,
        };
        assert_eq!(reconcile(idle), Reconcile::Nothing);
    }
}

#[cfg(test)]
mod level_tests {
    use super::both_carrying;

    /// A comparison of two averages taken over different moments is not a
    /// comparison, and the one place it shows is after a call.
    #[test]
    fn the_levels_are_compared_only_where_both_are_there() {
        // Both talking: the ordinary case, and the only one worth averaging.
        assert_eq!(both_carrying(0.05, 0.04), Some((0.05, 0.04)));
        // The far end has hung up and left the line hissing. Sixty decibels
        // down is still above any threshold, and following it alone is what
        // made the reading drift.
        assert_eq!(both_carrying(0.05, 0.0), None);
        assert_eq!(both_carrying(0.0, 0.04), None);
        assert_eq!(both_carrying(0.0, 0.0), None);
    }
}

#[cfg(test)]
mod arriving_tests {
    use super::{Arriving, Session};
    use fax::page::Resolution;

    fn batch(page: u64, from: usize, count: usize) -> Arriving {
        Arriving {
            page,
            sheet: 1,
            resolution: Resolution::Standard,
            from,
            lines: (from..from + count).map(|y| vec![y % 2 == 0; 4]).collect(),
            tone: None,
            revised: false,
        }
    }

    #[test]
    fn lines_the_window_has_not_taken_yet_are_kept_together() {
        let session = Session::default();
        session.push_fax_lines(batch(0, 0, 3));
        session.push_fax_lines(batch(0, 3, 2));
        assert_eq!(session.take_fax_lines(), Some(batch(0, 0, 5)));
        assert_eq!(session.take_fax_lines(), None, "taken twice");
    }

    #[test]
    fn lines_made_again_take_the_place_of_the_ones_waiting() {
        // Lines 3 and 4 were shown past a missing frame, and are made again
        // before the window took them: only the new ones are handed over.
        let session = Session::default();
        session.push_fax_lines(batch(0, 0, 5));
        let mut again = batch(0, 3, 4);
        again.lines[0] = vec![true; 4];
        again.revised = true;
        session.push_fax_lines(again.clone());
        let got = session.take_fax_lines().expect("nothing waiting");
        assert_eq!((got.from, got.lines.len()), (0, 7));
        assert_eq!(got.lines[3..], again.lines[..]);
        // Made again from before what is waiting: the window has some of
        // them, and is told to take them back.
        session.push_fax_lines(batch(0, 7, 2));
        let mut again = batch(0, 5, 3);
        again.revised = true;
        session.push_fax_lines(again.clone());
        assert_eq!(session.take_fax_lines(), Some(again));
    }

    #[test]
    fn a_new_page_replaces_what_was_waiting_of_the_last_one() {
        // A window that fell behind wants the page arriving, not the last.
        let session = Session::default();
        session.push_fax_lines(batch(0, 40, 3));
        session.push_fax_lines(batch(1, 0, 2));
        assert_eq!(session.take_fax_lines(), Some(batch(1, 0, 2)));
    }
}

#[cfg(test)]
mod noise_tests {
    use super::{LineNoise, LineRobbed};

    /// One sample in six comes back as the codeword with its last bit set,
    /// and the other five as they went.
    #[test]
    fn a_robbed_line_forces_one_codeword_in_six() {
        let sent: Vec<f32> = (0..120u8).map(|c| f32::from(sip::g711::ulaw_decode(c)) / 32768.0).collect();
        let mut heard = sent.clone();
        LineRobbed { count: 0, every: 6 }.rob(&mut heard);
        for (n, (&was, &is)) in sent.iter().zip(&heard).enumerate() {
            let code = n as u8;
            let want = if n % 6 == 0 { f32::from(sip::g711::ulaw_decode(code | 1)) / 32768.0 } else { was };
            assert_eq!(is, want, "sample {n}");
        }
    }

    #[test]
    fn line_noise_is_at_the_level_asked_for_and_centred() {
        let mut noise = LineNoise::at(-40.0);
        let mut samples = vec![0.0f32; 200_000];
        noise.add(&mut samples);
        let mean = samples.iter().sum::<f32>() / samples.len() as f32;
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        let db = 20.0 * rms.log10();
        assert!((db + 40.0).abs() < 0.2, "{db} dBFS");
        assert!(mean.abs() < 0.001, "mean {mean}");
    }
}
