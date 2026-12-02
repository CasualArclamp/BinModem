//! A SIP call presented as a line, with the same two methods a sound card has.
//!
//! [`crate::ua::Agent`] knows about dialogs and [`crate::media::Media`] knows
//! about packets; neither knows about the other, and something has to. This is
//! that something: it opens the media port first so the offer can name it,
//! starts the agent, and when a call is answered it points the media at
//! whatever the two ends agreed to.
//!
//! The shape is deliberately `line::Duplex`'s -- `receive` fills a buffer at
//! the modem's rate, `transmit` takes one -- so that the loop driving the
//! modem does not have to know which kind of line it has got. The one
//! difference is that this line has a dialling state: a sound card is either
//! open or not, where a call is idle, ringing, up or over, and nothing arrives
//! from it until it is up. That difference is carried in [`Progress`] rather
//! than in the sample path, which means the loop above sees exactly what it
//! sees with a sound card that has not been spoken to yet: nothing, until
//! there is something.
//!
//! **The modem is clocked by the call.** Before the far end answers there are
//! no packets, so `receive` hands over nothing, so the modem is never stepped
//! and does not start its handshake into a call that has not connected. That
//! falls out of the arrangement rather than being arranged, and it is the
//! right behaviour: a modem that starts transmitting at ringback is a modem
//! whose first second of V.8 was spent talking to a switch.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::account::Account;
use crate::media::{Media, Stats};
use crate::sdp::{Direction, Negotiated, NegotiatedT38};
use crate::ua::{Agent, Event, Status};
use crate::udptl;

/// How long [`Progress::last_error`] goes on saying what went wrong.
pub const ERROR_SHOWN: Duration = Duration::from_secs(3);

/// Where a call has got to, and everything worth showing about it.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub account: String,
    pub registered: bool,
    /// Seconds until the registration has to be renewed.
    pub registration_left: u32,
    /// The address the outside world sees us at, once a registrar has said.
    pub public: Option<String>,
    /// Where the call has got to, in words: idle, dialling, ringing, up.
    pub call: String,
    /// Who is at the other end.
    pub peer: Option<String>,
    /// The same, as a person reads it: a number, and a name if one was given.
    pub caller: Option<String>,
    /// What the far end's SIP software calls itself (see `ua::Status::agent`).
    pub agent: Option<String>,
    /// Whether audio is flowing.
    pub media: bool,
    /// The companding law in force: what the far end is actually sending.
    pub law: Option<String>,
    pub packets_sent: u64,
    pub packets_received: u64,
    /// Packets that never arrived, and octets of silence handed to the modem
    /// in their place. On this rig these are the first numbers to look at when
    /// a call that should have worked did not.
    pub lost: u64,
    pub concealed: u64,
    /// Packets we sent as silence because the modem had nothing ready.
    pub underruns: u64,
    /// And the subset of those that cut into audio the modem was already
    /// producing, which is the only subset that did any harm.
    ///
    /// The difference matters more than it sounds. On the first live call
    /// over this crate the window showed 38 gaps sent, which reads as 760 ms
    /// of silence transmitted into the far end's handshake; most of them were
    /// in the stretch before the far end's first packet had come through the
    /// jitter buffer, when the modem had not been stepped and so had nothing
    /// to say. Silence there is a hole in nothing. Counting the two together
    /// makes a healthy call look like a damaged one, which is the opposite of
    /// what these numbers are for.
    pub underruns_mid_call: u64,
    /// Octets of silence sent into the middle of what the modem was saying
    /// (see `media::Stats::inserted`). Zero unless the modem loop stopped.
    pub inserted: u64,
    /// Packets the far end had not delivered when the modem needed them, with
    /// nothing later in hand: inbound stalls, concealed in what the modem
    /// heard while what it said went on unbroken.
    pub starved: u64,
    /// What last went wrong, for as long as it is news: [`ERROR_SHOWN`] and
    /// then nothing, so that a call that failed a minute ago is not still
    /// written across the window in red.
    pub last_error: Option<String>,
}

/// A line made of packets.
#[derive(Debug)]
pub struct Line {
    agent: Agent,
    media: Media,
    /// Held so that a caller can ask what the last call agreed to without
    /// having watched the events go by.
    negotiated: Mutex<Option<Negotiated>>,
    /// Whether the description in force lets the modem's samples out.
    ///
    /// False while the far end has said it is not listening -- `a=recvonly`
    /// from it, or either form of hold -- and true the rest of the time. It is
    /// here rather than in [`Media`] because it is a fact about what the two
    /// ends agreed to, which is this file's business; the media path knows
    /// about packets and has no idea what was said in the SDP.
    sending: AtomicBool,
    error: Mutex<Option<(String, Instant)>>,
    account: String,
    /// The ports open on the router for this line, which close when it
    /// does, and what came of asking for them.
    upnp: Option<crate::upnp::Mapping>,
    upnp_said: Option<String>,
    /// The UDPTL socket for T.38, open from the start so that its port can
    /// go in an answer at once.
    udptl: Mutex<udptl::Socket>,
    /// The T.38 session in force, when the call has changed to one, and the
    /// clock that steps the modem while it is: see [`Line::receive`].
    fax: Mutex<Option<FaxClock>>,
    /// Whether this call's change to T.38 was refused, so that it is not
    /// asked for again and the fax goes on as audio.
    fax_refused: AtomicBool,
    /// Whether the agent has been asked for T.38 on this call already: the
    /// loop above asks on every turn once the tones are heard.
    fax_asked: AtomicBool,
    modem_rate: f64,
}

/// A T.38 session, and the samples of time handed to the modem since it
/// began.
///
/// Over T.38 no audio arrives, and the modem is clocked by what arrives.
/// The fax engine still keeps T.30's timers by its samples, so this line
/// hands it silence at the modem's rate, by the wall clock, for as long as
/// the session lasts.
#[derive(Debug)]
struct FaxClock {
    negotiated: NegotiatedT38,
    since: Instant,
    given: u64,
}

impl Line {
    /// Open the media port, start the agent, and register if the account says
    /// to. No call is placed; that is [`Line::dial`].
    ///
    /// `modem_rate` is the rate the modem runs at. Everything on the network
    /// side of this is 8000, and the conversion between them is the only
    /// processing in the path.
    pub fn open(account: Account, modem_rate: f64) -> Result<Self, String> {
        let mut account = account;
        let media = Media::open(account.rtp_port, modem_rate)?;
        // Two above the RTP port when that is fixed, as the port after RTCP's
        // would be; any free port otherwise.
        let udptl = udptl::Socket::open(if account.rtp_port == 0 { 0 } else { account.rtp_port.wrapping_add(2) })?;
        let name = account.name.clone();
        // The router is asked before the agent starts, since what it says
        // its outside address is goes into everything the agent sends. A
        // router that will not, or is not there, leaves a line that still
        // works wherever no router is in the way.
        let (mut upnp, mut upnp_said) = (None, None);
        if account.upnp {
            match crate::upnp::Mapping::open(&[account.local_port, media.local_port(), udptl.local_port()]) {
                Ok(mapping) => {
                    upnp_said = Some(format!(
                        "UPnP: the router forwards UDP {} and {} to {}; the far end reaches this one at {}:{}",
                        account.local_port,
                        media.local_port(),
                        mapping.local,
                        mapping.external,
                        account.local_port
                    ));
                    account.advertise = Some(mapping.external);
                    upnp = Some(mapping);
                }
                Err(why) => upnp_said = Some(format!("{why}. Calls on this network still work")),
            }
        }
        let agent = Agent::start_with_fax(account, media.local_port(), udptl.local_port())?;
        Ok(Self {
            agent,
            media,
            negotiated: Mutex::new(None),
            sending: AtomicBool::new(true),
            error: Mutex::new(None),
            account: name,
            upnp,
            upnp_said,
            udptl: Mutex::new(udptl),
            fax: Mutex::new(None),
            fax_refused: AtomicBool::new(false),
            fax_asked: AtomicBool::new(false),
            modem_rate,
        })
    }

    /// What came of asking the router to forward this line's ports, if it
    /// was asked: where the far end reaches this one, or why not.
    pub fn upnp_said(&self) -> Option<&str> {
        self.upnp_said.as_deref()
    }

    /// The router's outside address, when it is forwarding to this line.
    pub fn upnp_address(&self) -> Option<std::net::IpAddr> {
        self.upnp.as_ref().map(|m| m.external)
    }

    /// What was dialled: a number, a number with spaces in it, or a SIP URI.
    pub fn dial(&self, number: &str) {
        self.agent.dial(number);
    }

    /// Take the call that is ringing here.
    pub fn answer(&self) {
        self.agent.answer();
    }

    /// Put it down, at whatever stage it is at.
    pub fn hang_up(&self) {
        self.agent.hang_up();
        self.media.disconnect();
        self.stop_fax();
        // The next call on this line starts able to talk. A hold that was
        // never taken off before the call ended would otherwise leave the
        // transmitter shut for the call after it, which is a silent line with
        // nothing in the transcript to say why.
        self.sending.store(true, Ordering::Relaxed);
    }

    pub fn register(&self, on: bool) {
        self.agent.register(on);
    }

    /// Whether audio is flowing, or a T.38 session in its place: the modem's
    /// idea of carrier, near enough.
    pub fn up(&self) -> bool {
        self.media.connected() || self.t38().is_some()
    }

    /// Everything the far end has sent, at the modem's rate. Silence by the
    /// clock while the call is on T.38 (see [`FaxClock`]).
    pub fn receive(&self, into: &mut Vec<f32>) {
        if self.fax_silence(into) {
            return;
        }
        self.media.receive(into);
    }

    /// The same, and beside it what arrived at the network's own 8000 Hz
    /// (see [`Media::receive_both`]).
    pub fn receive_both(&self, into: &mut Vec<f32>, network: &mut Vec<f32>) {
        if self.fax_silence(into) {
            return;
        }
        self.media.receive_both(into, Some(network));
    }

    /// While a T.38 session is up: the samples of silence the clock owes
    /// the modem since the last call, and true.
    fn fax_silence(&self, into: &mut Vec<f32>) -> bool {
        let Ok(mut fax) = self.fax.lock() else { return false };
        let Some(clock) = fax.as_mut() else { return false };
        let due = (clock.since.elapsed().as_secs_f64() * self.modem_rate) as u64;
        // A loop that stalled for longer than a fifth of a second does not
        // get it back all at once: the fax engine's timers would jump.
        let owed = due.saturating_sub(clock.given).min((self.modem_rate * 0.2) as u64);
        clock.given = due;
        into.extend(std::iter::repeat_n(0.0, owed as usize));
        true
    }

    // ---- T.38 ------------------------------------------------------------

    /// Say whether the modem is on a fax call. A far end's re-INVITE to T.38
    /// is accepted only while it is.
    pub fn set_fax(&self, on: bool) {
        self.agent.set_fax_ready(on);
    }

    /// Ask the far end to change the call to T.38 (T.38 D.2.2.4). Once per
    /// call: after a refusal the fax goes on as audio and this does nothing.
    pub fn want_t38(&self) {
        if !self.fax_refused.load(Ordering::Relaxed)
            && self.t38().is_none()
            && !self.fax_asked.swap(true, Ordering::Relaxed)
        {
            self.agent.want_fax();
        }
    }

    /// The T.38 session in force, if the call has changed to one.
    pub fn t38(&self) -> Option<NegotiatedT38> {
        self.fax.lock().ok().and_then(|f| f.as_ref().map(|c| c.negotiated.clone()))
    }

    /// Whether this call's change to T.38 was refused or went unanswered.
    pub fn t38_refused(&self) -> bool {
        self.fax_refused.load(Ordering::Relaxed)
    }

    /// Send one IFP packet (T.38 clause 7) in a UDPTL datagram.
    pub fn send_ifp(&self, ifp: &[u8]) {
        if let Ok(mut socket) = self.udptl.lock() {
            socket.send(ifp);
        }
    }

    /// The IFP packets that have arrived, in order.
    pub fn receive_ifp(&self) -> Vec<Vec<u8>> {
        self.udptl.lock().map(|mut s| s.receive()).unwrap_or_default()
    }

    /// What the UDPTL receiver has counted.
    pub fn t38_counts(&self) -> udptl::ReceiveCounts {
        self.udptl.lock().map(|s| s.counts()).unwrap_or_default()
    }

    fn start_fax(&self, negotiated: &NegotiatedT38) -> Result<SocketAddr, String> {
        let remote = resolve_media(&negotiated.address, negotiated.port)?;
        let mut fax = self.fax.lock().map_err(|_| "the T.38 state is poisoned".to_owned())?;
        if let Some(clock) = fax.as_mut()
            && clock.negotiated.address == negotiated.address
            && clock.negotiated.port == negotiated.port
        {
            // The same session described again: a refresh, not a new one.
            // Starting the sequence numbers again would lose packets.
            clock.negotiated = negotiated.clone();
            return Ok(remote);
        }
        self.media.disconnect();
        if let Ok(mut socket) = self.udptl.lock() {
            socket.start(remote, negotiated.error_correction, negotiated.far_max_datagram);
        }
        *fax = Some(FaxClock { negotiated: negotiated.clone(), since: Instant::now(), given: 0 });
        Ok(remote)
    }

    fn stop_fax(&self) {
        self.fax_asked.store(false, Ordering::Relaxed);
        if let Ok(mut fax) = self.fax.lock() {
            *fax = None;
        }
        if let Ok(mut socket) = self.udptl.lock() {
            socket.stop();
        }
    }

    /// And what the modem has to say.
    ///
    /// Dropped on the floor while the description in force says the far end is
    /// not listening. The pacer goes on sending its packet every packet time,
    /// which during a hold is silence: that keeps the address binding through
    /// whatever router is in the way open, so that the audio can still arrive
    /// the moment the hold is taken off. Stopping the packets instead would
    /// win nothing and could cost the rest of the call.
    pub fn transmit(&self, samples: &[f32]) {
        // On T.38 there is no audio to send: the fax goes as packets.
        if !self.sending.load(Ordering::Relaxed) || self.t38().is_some() {
            return;
        }
        self.media.transmit(samples);
    }

    /// Levels already at the network's 8000 Hz, one to an octet, with no
    /// rate conversion: a digital modem's codewords (see
    /// [`Media::transmit_exact`]).
    pub fn transmit_exact(&self, levels: &[f32]) {
        if !self.sending.load(Ordering::Relaxed) || self.t38().is_some() {
            return;
        }
        self.media.transmit_exact(levels);
    }

    /// Whether the description in force lets the modem's samples out. False
    /// during a hold, and while a far end has said `a=recvonly`.
    pub fn sending(&self) -> bool {
        self.sending.load(Ordering::Relaxed)
    }

    /// Service the agent and say what happened, in lines fit for a transcript.
    ///
    /// Must be called regularly -- once round the line loop is right -- because
    /// this is where an answered call is connected to its audio. The agent
    /// thread deliberately does not touch the media itself: one thread owns
    /// the socket and its timers, and a call being answered is the one moment
    /// the two sides have to meet.
    pub fn poll(&self) -> Vec<String> {
        let mut said = Vec::new();
        for event in self.agent.events() {
            match event {
                Event::Note(text) => said.push(text),
                Event::Registered { expires } => {
                    said.push(format!("sip: registered for {expires} s"));
                }
                Event::RegistrationFailed { code, reason } => {
                    let text = format!("sip: registration refused: {code} {reason}");
                    self.remember_error(&text);
                    said.push(text);
                }
                Event::Dialling { to } => said.push(format!("sip: calling {to}")),
                Event::Ringing => said.push("sip: ringing".to_owned()),
                Event::EarlyMedia(negotiated) => {
                    // Not connected to. Ringback and announcements are not
                    // what the modem is here for, and a far end that sends
                    // early media then answers with a different description
                    // would leave us sending to the wrong place.
                    said.push(format!(
                        "sip: early media offered ({} from {}:{}), ignored until answer",
                        negotiated.coding(),
                        negotiated.address,
                        negotiated.port
                    ));
                }
                // A re-INVITE inside the call arrives here too, so this arm is
                // "the call changed" as much as it is "the call started".
                Event::Answered(negotiated) if negotiated.direction == Direction::Inactive => {
                    // Hold, by either convention: RFC 4566 6.7's a=inactive,
                    // or RFC 3264 8.4's c=IN IP4 0.0.0.0. The second is the
                    // one that bit: it parses as a perfectly good address, so
                    // it used to be treated as a fresh description -- the
                    // pacer was pointed at 0.0.0.0 and the jitter buffer and
                    // the outgoing queue were both restarted, which costs the
                    // modem its training over a hold it could have sat
                    // through. So nothing in the media path is touched here.
                    // Only the transmitter stops, because the far end has
                    // just said in as many words that it is not listening.
                    self.sending.store(false, Ordering::Relaxed);
                    said.push(
                        "sip: the far end has put the call on hold; the line is held open and nothing is going out"
                            .to_owned(),
                    );
                    if let Ok(mut slot) = self.negotiated.lock() {
                        *slot = Some(*negotiated);
                    }
                }
                Event::Answered(negotiated) => match self.start_media(&negotiated) {
                    Ok(remote) => {
                        said.push(format!(
                            "sip: answered; {} with {remote}, {} ms packets",
                            negotiated.coding(),
                            negotiated.ptime_ms
                        ));
                        if negotiated.direction == Direction::ReceiveOnly {
                            // The far end will send and will not listen. A
                            // telephone call like that is an announcement; a
                            // modem call like that cannot train, because
                            // every handshake there is needs both directions.
                            // Said plainly here so that the forty seconds of
                            // failed training that follow are not a mystery.
                            said.push(
                                "sip: the far end will send and will not listen, so nothing is being transmitted; no modem handshake can complete on a one-way call"
                                    .to_owned(),
                            );
                        }
                        if let Ok(mut slot) = self.negotiated.lock() {
                            *slot = Some(*negotiated);
                        }
                    }
                    Err(e) => {
                        let text = format!("sip: the call came up but the audio could not: {e}");
                        self.remember_error(&text);
                        said.push(text);
                        self.hang_up();
                    }
                },
                Event::Incoming { from } => {
                    said.push(format!("sip: a call from {from}; ATA to answer"));
                }
                Event::Ended { reason } => {
                    self.media.disconnect();
                    self.sending.store(true, Ordering::Relaxed);
                    said.push(format!("sip: the call ended: {reason}"));
                    said.extend(self.closing_report());
                    self.stop_fax();
                    self.fax_refused.store(false, Ordering::Relaxed);
                }
                Event::Fax(negotiated) => match self.start_fax(&negotiated) {
                    Ok(remote) => said.push(format!(
                        "sip: the call is now T.38 fax, UDPTL with {remote}, version {}, {}",
                        negotiated.version,
                        negotiated.error_correction.token()
                    )),
                    Err(e) => {
                        let text = format!("sip: the call changed to T.38 but UDPTL could not start: {e}");
                        self.remember_error(&text);
                        said.push(text);
                        self.hang_up();
                    }
                },
                Event::FaxRefused { reason } => {
                    self.fax_refused.store(true, Ordering::Relaxed);
                    said.push(format!("sip: no T.38 ({reason}); the fax goes on as audio"));
                }
                Event::Failed { code, reason } => {
                    // Only if the failure was about the call the media is
                    // carrying. Not every failure is: a dial the agent
                    // refuses because a call is already up fails the *dial*,
                    // and tearing the audio down for it would cost a working
                    // call its path over something that never touched it.
                    // The agent is the one that knows -- if it still has a
                    // call, this was not about that call.
                    if !crate::ua::state::is_a_call(&self.agent.status().call) {
                        self.media.disconnect();
                        self.sending.store(true, Ordering::Relaxed);
                        self.stop_fax();
                        self.fax_refused.store(false, Ordering::Relaxed);
                    }
                    let text = if code == 0 {
                        // Not a status code: nothing came back to carry one,
                        // because the INVITE never left this machine. A next
                        // hop that would not resolve is the way to get here,
                        // and calling that "the call failed" sends whoever
                        // reads it looking at the trunk for a fault that is
                        // on this side of the network.
                        format!("sip: the call never left this machine: {reason}")
                    } else {
                        // The far end's own answer; `ua::describe` has already
                        // put the code at the front of the reason.
                        format!("sip: the call failed: {reason}")
                    };
                    self.remember_error(&text);
                    said.push(text);
                }
            }
        }
        said
    }

    /// What the call cost in packets, said once at the end.
    ///
    /// The numbers that matter are not the totals but the losses: a call that
    /// failed with nothing lost and nothing concealed failed in the modem, and
    /// one with a hundred concealed octets failed in the network. Saying so at
    /// the end of every call saves working it out afterwards from a capture.
    fn closing_report(&self) -> Vec<String> {
        let mut said = Vec::new();
        if self.t38().is_some() {
            let c = self.t38_counts();
            said.push(format!(
                "sip: T.38: {} datagrams in, {} packets rebuilt from redundancy or parity, {} lost, {} duplicates",
                c.datagrams, c.recovered, c.lost, c.duplicates
            ));
        }
        let stats = self.media.stats();
        if stats.packets_received == 0 && stats.packets_sent == 0 {
            return said;
        }
        said.push(format!(
            "sip: {} packets in, {} out",
            stats.packets_received, stats.packets_sent
        ));
        if stats.jitter.lost > 0 || stats.jitter.concealed > 0 {
            said.push(format!(
                "sip: {} packets lost, {} samples of silence handed to the modem",
                stats.jitter.lost, stats.jitter.concealed
            ));
        }
        if stats.jitter.reordered > 0 || stats.jitter.late > 0 {
            said.push(format!(
                "sip: {} packets put back in order, {} too late to use",
                stats.jitter.reordered, stats.jitter.late
            ));
        }
        if stats.underruns > 0 {
            // The harmful ones first and by name. The rest are the stretch
            // before the far end's audio had arrived, when the modem had not
            // been stepped and had nothing to say: silence into a gap that
            // was already silent.
            if stats.underruns_mid_call > 0 {
                said.push(format!(
                    "sip: {} packets of silence were sent into audio the modem was                      producing, out of {} sent in all",
                    stats.underruns_mid_call, stats.underruns
                ));
            } else {
                said.push(format!(
                    "sip: {} packets sent as silence before the modem had anything to                      say, which costs nothing",
                    stats.underruns
                ));
            }
        }
        if stats.inserted > 0 {
            said.push(format!(
                "sip: {} samples of silence were spliced into what the modem was sending, because it had said nothing for a second",
                stats.inserted
            ));
        }
        if stats.jitter.starved > 0 {
            said.push(format!(
                "sip: {} packets had not arrived when the modem needed them (inbound stalls); it heard silence in their place and its own audio went on unbroken, {} of them turned up late",
                stats.jitter.starved, stats.jitter.late
            ));
        }
        if stats.sent_behind > 0 {
            said.push(format!(
                "sip: {} packets went out behind time because the modem loop ran late (nothing lost or added)",
                stats.sent_behind
            ));
        }
        if stats.fell_behind > 0 {
            said.push(format!(
                "sip: the modem loop fell more than a second behind its clock, and {} samples of play-out were skipped",
                stats.fell_behind
            ));
        }
        if stats.jitter.reanchored > 0 {
            said.push(format!(
                "sip: the far end's stream paused and was found again {} times",
                stats.jitter.reanchored
            ));
        }
        if stats.clock_ppm.abs() >= 1.0 {
            said.push(format!("sip: the far end's clock ran {:+.0} ppm from ours", stats.clock_ppm));
        }
        if stats.jitter.overflowed > 0 {
            said.push(format!(
                "sip: {} packets ({} samples) shed because the buffer was full, which means the far end's clock runs faster than ours",
                stats.jitter.overflowed, stats.jitter.overflowed_octets
            ));
        }
        // Everything below is audio that went missing for a reason that is
        // not the network's. Said separately and only when it happened,
        // because the whole use of the numbers above is that they are the
        // network's: a call blamed on a lost packet that was really thrown
        // away in here would be debugged in the wrong place for a week.
        if stats.off_codec > 0 {
            said.push(format!(
                "sip: {} packets were not the codec we agreed and were dropped rather than decoded -- dialled digits sent as events, comfort noise, or a transcoder in the path",
                stats.off_codec
            ));
        }
        if stats.flushed_out > 0 {
            said.push(format!(
                "sip: {} samples the modem produced never left this machine, thrown away when the media path was started or stopped",
                stats.flushed_out
            ));
        }
        if stats.jitter.abandoned > 0 {
            said.push(format!(
                "sip: {} samples were still waiting to be read when the call ended",
                stats.jitter.abandoned
            ));
        }
        if stats.jitter.resynced > 0 {
            said.push(format!(
                "sip: the far end restarted its stream {} time(s); the timeline stepped rather than filling the jump with silence",
                stats.jitter.resynced
            ));
        }
        if stats.latched > 0 {
            said.push(format!(
                "sip: the far end's audio came from somewhere other than the address it gave, {} time(s), and was followed there",
                stats.latched
            ));
        }
        if stats.strangers > 0 {
            said.push(format!(
                "sip: {} packet(s) arrived from somewhere other than the call's stream and were dropped rather than followed",
                stats.strangers
            ));
        }
        said
    }

    fn start_media(&self, negotiated: &Negotiated) -> Result<SocketAddr, String> {
        // A description of audio after T.38 is the call going back to audio:
        // the UDPTL session ends here.
        self.stop_fax();
        let remote = resolve_media(&negotiated.address, negotiated.port)?;
        if negotiated.linear {
            self.media.connect_linear(
                remote,
                negotiated.payload_type,
                negotiated.ptime_ms,
                negotiated.rate,
                negotiated.channels,
            );
        } else {
            self.media.connect(remote, negotiated.law, negotiated.payload_type, negotiated.ptime_ms);
        }
        // `Negotiated::direction` is ours, not theirs -- `sdp` has already
        // flipped it -- so receive-only here means the far end will not
        // listen, and inactive means neither end will. Either way our
        // transmitter has no business being on.
        self.sending.store(may_send(negotiated.direction), Ordering::Relaxed);
        Ok(remote)
    }

    fn remember_error(&self, text: &str) {
        if let Ok(mut slot) = self.error.lock() {
            *slot = Some((text.to_owned(), Instant::now()));
        }
    }

    /// What the last answered call agreed to.
    /// Whether the call that is up carries linear samples exactly as sent,
    /// L16, rather than G.711. Then [`Self::receive_both`]'s network
    /// samples and [`Self::transmit_exact`] are at [`Self::linear_rate`]
    /// and every one is sixteen bits that arrive as they left.
    pub fn linear(&self) -> bool {
        self.media.connected() && self.media.linear()
    }

    /// Whether the call's samples are the telephone network's: 8000 a
    /// second, which is every G.711 call and a linear one at that rate.
    ///
    /// A V.90 or V.92 digital modem's signal is one level to a network
    /// sample, and on such a call its levels go out and come in as they
    /// are. On a linear call at any other rate one level to a sample is
    /// the wrong rate altogether: the packets come up short, the far end
    /// hears the signal in pieces, and the modem has to be treated as it
    /// is on a sound card, as a waveform to be converted.
    pub fn carries_network_levels(&self) -> bool {
        !self.media.linear() || (self.media.linear_rate() - 8000.0).abs() < 0.5
    }

    /// Whether the call that is up is in A-law: G.711 as most of the world
    /// outside North America and Japan has it. A V.90 or V.92 digital modem
    /// has to know, because its signal is the law's own levels.
    pub fn a_law(&self) -> bool {
        self.media.connected() && !self.media.linear() && self.media.law() == crate::g711::Law::A
    }

    /// Samples a second of the linear call that is up: 8, 16, 44.1 or 48
    /// thousand, whichever the two ends agreed on.
    pub fn linear_rate(&self) -> f64 {
        self.media.linear_rate()
    }

    pub fn negotiated(&self) -> Option<Negotiated> {
        self.negotiated.lock().ok().and_then(|n| n.clone())
    }

    pub fn stats(&self) -> Stats {
        self.media.stats()
    }

    pub fn status(&self) -> Status {
        self.agent.status()
    }

    /// Everything the window shows about this line, in one read.
    pub fn progress(&self) -> Progress {
        let status = self.agent.status();
        let stats = self.media.stats();
        Progress {
            account: self.account.clone(),
            registered: status.registered,
            registration_left: status.registration_left,
            public: status.public,
            call: status.call,
            peer: status.peer,
            caller: status.caller,
            agent: status.agent,
            media: stats.connected,
            law: stats.connected.then(|| {
                let law = stats.law.unwrap_or(crate::g711::Law::Mu.encoding_name());
                // A linear call is one of eight codings, and which one is
                // the rate everything on it runs at: said as SDP says it.
                match (law, self.media.linear_channels()) {
                    ("L16", 2) => format!("L16/{:.0}/2", self.media.linear_rate()),
                    ("L16", _) => format!("L16/{:.0}", self.media.linear_rate()),
                    _ => law.to_owned(),
                }
            }),
            packets_sent: stats.packets_sent,
            packets_received: stats.packets_received,
            lost: stats.jitter.lost,
            concealed: stats.jitter.concealed,
            underruns: stats.underruns,
            underruns_mid_call: stats.underruns_mid_call,
            inserted: stats.inserted,
            starved: stats.jitter.starved,
            last_error: self
                .error
                .lock()
                .ok()
                .and_then(|e| e.as_ref().filter(|(_, at)| at.elapsed() < ERROR_SHOWN).map(|(text, _)| text.clone())),
        }
    }
}

/// Whether a description in this direction lets us put anything on the line.
///
/// The direction is ours, [`crate::sdp::Direction::flipped`] having already
/// been applied, so this is a question about our own transmitter and not about
/// the far end's. Send-receive and send-only both send; receive-only and
/// inactive both do not, and a rig that transmits anyway is transmitting into
/// an ear that is not there -- on a hold, into whatever the far end switched
/// the path to, which after a transfer is somebody else's call.
fn may_send(direction: Direction) -> bool {
    match direction {
        Direction::SendReceive | Direction::SendOnly => true,
        Direction::ReceiveOnly | Direction::Inactive => false,
    }
}

/// Where to send RTP, out of what the far end wrote in its `c=` line.
///
/// Two ways to end up with a call that comes up and carries nothing, and this
/// is where both are caught.
///
/// The first is a name. `c=IN IP4 sbc.example.net` is legal SDP -- 4566 5.7
/// allows a host name -- and some Asterisk configurations emit one. This used
/// to be `format!("{address}:{port}").parse::<SocketAddr>()`, which fails on
/// anything that is not a literal, and the call was then hung up with "the
/// call came up but the audio could not", which reads as a far-end fault and
/// is not one. So a name is looked up. It is a blocking lookup on the thread
/// that polls the line, which is worth saying out loud, but it happens once
/// when a call is answered rather than per packet, and a call that cannot be
/// placed without it is worth waiting on.
///
/// The second is the address family. [`Media`] binds `0.0.0.0`, which is an
/// IPv4 socket, and a datagram sent from one of those to an IPv6 address fails
/// inside the pacer where nothing reads the error -- so the call would run for
/// its whole length with `packets_sent` stuck at zero and no reason given.
/// An IPv4 address is therefore preferred when a name resolves to both, and an
/// answer that leaves only IPv6 is refused here, in a sentence.
fn resolve_media(address: &str, port: u16) -> Result<SocketAddr, String> {
    // A literal is parsed as an address rather than as "host:port": an IPv6
    // literal in a c= line has no brackets round it, and `SocketAddr`'s parser
    // requires them, so the obvious spelling refuses every IPv6 far end before
    // it gets as far as deciding whether it could talk to one.
    if let Ok(ip) = address.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(_) => Ok(SocketAddr::new(ip, port)),
            IpAddr::V6(_) => Err(ipv4_only(address, None)),
        };
    }

    let resolved: Vec<SocketAddr> = (address, port)
        .to_socket_addrs()
        .map_err(|e| {
            format!("the far end's media address {address:?} is neither an address nor a name that resolves: {e}")
        })?
        .collect();
    if let Some(found) = resolved.iter().find(|a| a.is_ipv4()) {
        return Ok(*found);
    }
    match resolved.first() {
        Some(only) => Err(ipv4_only(address, Some(*only))),
        None => Err(format!("the far end's media address {address:?} resolved to nothing")),
    }
}

/// Said the same way whether the far end wrote an IPv6 literal or a name that
/// only has IPv6 behind it, because it is the same fault and the same cure.
fn ipv4_only(address: &str, resolved: Option<SocketAddr>) -> String {
    let what = match resolved {
        Some(found) => format!("the far end's media address {address} resolved only to {found}"),
        None => format!("the far end wants RTP at {address}"),
    };
    format!("{what}, which is IPv6, and the RTP socket here is bound to 0.0.0.0 -- IPv4 only")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ordinary case, and the one the old spelling got right: a literal
    /// off a trunk's c= line.
    #[test]
    fn an_address_literal_is_taken_as_it_stands() {
        assert_eq!(
            resolve_media("203.0.113.11", 14884).unwrap(),
            SocketAddr::from(([203, 0, 113, 11], 14884))
        );
    }

    /// And the case that cost a call: a name where an address was expected.
    /// `localhost` rather than anything on the network, so the test asks the
    /// resolver a question it can answer without one.
    #[test]
    fn a_host_name_is_looked_up_rather_than_refused() {
        let found = resolve_media("localhost", 40000).expect("localhost did not resolve");
        assert!(found.is_ipv4(), "the IPv4 answer was not preferred: {found}");
        assert!(found.ip().is_loopback(), "that is not localhost: {found}");
        assert_eq!(found.port(), 40000);
    }

    /// A name that cannot resolve is a sentence, not a panic and not a
    /// silently dead audio path. `.invalid` is reserved by RFC 2606 exactly so
    /// that this can be relied on.
    #[test]
    fn a_name_that_will_not_resolve_says_so_and_names_itself() {
        let refused = resolve_media("no-such-trunk.invalid", 5004).unwrap_err();
        assert!(refused.contains("no-such-trunk.invalid"), "{refused}");
    }

    /// An IPv6 far end is refused in words rather than accepted and then sent
    /// to from a socket that cannot reach it. Note the spelling: a c= line
    /// carries a bare IPv6 address with no brackets round it, which
    /// "{address}:{port}" could not have parsed either -- but it would have
    /// blamed the far end for writing it instead of naming the end that
    /// cannot do it.
    #[test]
    fn an_ipv6_far_end_is_refused_for_the_reason_it_is_refused() {
        let refused = resolve_media("2001:db8::1", 9000).unwrap_err();
        assert!(refused.contains("IPv6"), "{refused}");
        assert!(refused.contains("0.0.0.0"), "{refused}");
    }

    /// Hold does not become an address. This is the whole of the second fault:
    /// 0.0.0.0 parses, so without the direction being looked at first the
    /// pacer would be pointed at it and the media restarted.
    #[test]
    fn the_hold_address_would_otherwise_parse_perfectly_well() {
        assert!(resolve_media("0.0.0.0", 19010).is_ok());
        let held = concat!(
            "v=0\r\n",
            "o=- 17 18 IN IP4 0.0.0.0\r\n",
            "s=-\r\n",
            "c=IN IP4 0.0.0.0\r\n",
            "t=0 0\r\n",
            "m=audio 19010 RTP/AVP 0\r\n",
            "a=sendrecv\r\n",
        );
        let sdp = crate::sdp::Sdp::parse(held).unwrap();
        let agreed = crate::sdp::read_answer(&sdp, &[crate::g711::Law::Mu]).unwrap();
        // Which is why the direction is what decides, and not the address.
        assert_eq!(agreed.direction, Direction::Inactive);
        assert!(!may_send(agreed.direction));
    }

    /// Ours, not theirs. A far end's `a=sendonly` has already been flipped by
    /// the time it reaches here, so the two that stop the transmitter are the
    /// two where nobody at the other end is listening.
    #[test]
    fn only_the_directions_with_an_ear_at_the_far_end_transmit() {
        assert!(may_send(Direction::SendReceive));
        assert!(may_send(Direction::SendOnly));
        assert!(!may_send(Direction::ReceiveOnly));
        assert!(!may_send(Direction::Inactive));
    }
}
