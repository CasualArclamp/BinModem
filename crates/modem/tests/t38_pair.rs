//! Two BinModem ends on one machine, a fax between them over T.38.
//!
//! The whole path of a fax over IP, in one process and over the loopback
//! interface: two SIP lines that name each other's port, two modems with
//! `AT+FCLASS=1`, and nothing else between them. The call starts as G.711
//! audio. The answering end hears the calling tone, CNG, or the calling end
//! hears the flags of the DIS, and that end asks for T.38 by re-INVITE (T.38
//! D.2.2.4); the other accepts. From then on the T.30 call goes as IFP
//! packets in UDPTL datagrams, with no modulation at all, and the pages go
//! across under error correction mode.
//!
//! This is in real time, because the SIP lines are: about twenty seconds.

use std::net::UdpSocket;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use fax::call::Phase;
use fax::page::{Page, Resolution, WIDTH};
use fax::t30::Modulation;
use modem::{Modem, State};

/// The modem's rate on a SIP line, as `modem-sip` runs it.
const FS: f64 = 16_000.0;

/// The longest the call may take, start to end.
const LIMIT: Duration = Duration::from_secs(90);

/// A UDP port nothing is using, as far as anybody can tell before using it.
fn free_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0").and_then(|s| s.local_addr()).expect("no UDP port on 127.0.0.1").port()
}

/// A page that is not like the one after it.
fn a_page(lines: usize, seed: usize) -> Page {
    Page {
        lines: (0..lines)
            .map(|y| {
                (0..WIDTH)
                    .map(|x| {
                        let frame = !(8..WIDTH - 8).contains(&x) || !(8..lines - 8).contains(&y);
                        let bars = (x / (16 + 8 * seed) + y / 12).is_multiple_of(2) && x % 24 < 18;
                        frame || bars
                    })
                    .collect()
            })
            .collect(),
        resolution: Resolution::Standard,
    }
}

fn account(name: &str, local: u16, far: u16) -> sip::Account {
    sip::Account {
        name: name.to_owned(),
        registrar: format!("127.0.0.1:{far}"),
        domain: "127.0.0.1".to_owned(),
        username: name.to_owned(),
        password: "unused".to_owned(),
        register: false,
        local_port: local,
        ..sip::Account::default()
    }
}

/// What one end came to.
struct End {
    transcript: Vec<String>,
    phase: Option<Phase>,
    error_correction: bool,
    rate: u32,
    pages: Vec<Page>,
    on_t38: bool,
}

/// Run one end: type at its modem as `modem-sip` does, and drive the line.
fn run(line: sip::Line, mut modem: Modem, typed: Vec<&'static str>, answer: bool) -> End {
    let started = Instant::now();
    let mut transcript = Vec::new();
    let mut note = |text: String| transcript.push(format!("[{:6.2}] {text}", started.elapsed().as_secs_f64()));
    let mut typed = typed.into_iter();
    let mut next_line = Instant::now() + Duration::from_millis(300);
    let mut from_line = Vec::new();
    let mut from_network = Vec::new();
    let mut to_line = Vec::new();
    let mut had_the_call = false;
    let mut asked_to_hang_up = false;
    let mut over_at: Option<Instant> = None;
    let mut pages = Vec::new();
    let mut said_phase = String::new();
    let mut on_t38 = false;
    while started.elapsed() < LIMIT {
        if Instant::now() >= next_line
            && let Some(text) = typed.next()
        {
            note(format!("typed: {text}"));
            for byte in text.bytes().chain(std::iter::once(b'\r')) {
                modem.feed_dte(byte);
            }
            next_line = Instant::now() + Duration::from_secs(1);
        }
        for said in line.poll() {
            if answer && said.contains("ATA to answer") {
                for byte in *b"ATA\r" {
                    modem.feed_dte(byte);
                }
            }
            note(said);
        }
        if let Some(number) = modem.take_dial_request() {
            line.dial(&number);
        }
        if modem.take_answer_request() {
            line.answer();
        }
        modem.serve_t38(&line);
        on_t38 |= modem.fax_call().is_some_and(|f| f.on_t38());

        let call_active = line.up() || sip::ua::state::is_a_call(&line.status().call);
        let busy = modem.state() != State::Command;
        had_the_call |= busy && call_active;
        if call_active && !busy && had_the_call && !asked_to_hang_up {
            note("the modem has hung up; ending the call".to_owned());
            line.hang_up();
            asked_to_hang_up = true;
        }
        if had_the_call && !call_active && busy {
            modem.carrier_lost();
        }
        if had_the_call && !call_active && over_at.is_none() {
            over_at = Some(Instant::now());
        }

        from_line.clear();
        from_network.clear();
        line.receive_both(&mut from_line, &mut from_network);
        if from_line.is_empty() {
            thread::sleep(Duration::from_millis(2));
        } else {
            to_line.clear();
            for &s in &from_line {
                // The window's drive, a tenth: G.711 has nothing above one.
                to_line.push(modem.step(f64::from(s)) as f32 * 0.1);
            }
            line.transmit(&to_line);
        }
        while let Some((_, page)) = modem.take_received_page() {
            note(format!("a page arrived, {} lines", page.lines.len()));
            pages.push(page);
        }
        if let Some(fax) = modem.fax_call() {
            let now = format!("fax: {} at {} bit/s{}", fax.phase_name(), fax.rate(), if fax.on_t38() { " on T.38" } else { "" });
            if now != said_phase {
                note(now.clone());
                said_phase = now;
            }
        }
        if over_at.is_some_and(|at| at.elapsed() > Duration::from_millis(500)) {
            break;
        }
    }
    let fax = modem.fax_call();
    End {
        transcript,
        phase: fax.map(modem::FaxCall::phase),
        error_correction: fax.is_some_and(modem::FaxCall::error_correction),
        rate: fax.map_or(0, modem::FaxCall::rate),
        pages,
        on_t38,
    }
}

/// Two ends calling each other: the answering end with T.38 on or off, the
/// calling end sending `sent`. What each came to, the calling end first,
/// and both transcripts as one text.
fn a_call(host_t38: bool, sent: &[Page]) -> (End, End, String) {
    a_call_offering(host_t38, false, sent)
}

/// The same, with the answering end offering V.34 (Super G3) or not.
fn a_call_offering(host_t38: bool, host_v34: bool, sent: &[Page]) -> (End, End, String) {
    let host_port = free_port();
    let caller_port = free_port();

    // Each modem is made in the thread that runs it: a modem is not `Send`.
    let fax_modem = move |pages: Vec<Page>, v34: bool| {
        let mut modem = Modem::new(FS);
        modem.fax_identification = "BINMODEM".to_owned();
        modem.fax_offer = vec![Modulation::V27ter, Modulation::V29, Modulation::V17];
        modem.fax_error_correction = true;
        modem.fax_v34 = v34;
        modem.fax_pages = pages;
        modem
    };
    let (tx, rx) = mpsc::channel();
    let host = {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut account = account("host", host_port, caller_port);
            account.t38 = host_t38;
            let line = sip::Line::open(account, FS).expect("the answering line");
            tx.send(("host", run(line, fax_modem(Vec::new(), host_v34), vec!["AT+FCLASS=1"], true)))
        })
    };
    let pages = sent.to_vec();
    let caller = thread::spawn(move || {
        let line = sip::Line::open(account("caller", caller_port, host_port), FS).expect("the calling line");
        // The answering end is listening before the INVITE goes.
        thread::sleep(Duration::from_millis(500));
        tx.send(("caller", run(line, fax_modem(pages, false), vec!["AT+FCLASS=1", "ATD100"], false)))
    });
    let _ = host.join();
    let _ = caller.join();
    let mut ends: Vec<(&str, End)> = rx.try_iter().collect();
    ends.sort_by_key(|(name, _)| *name);
    let (_, host) = ends.pop().expect("the answering end");
    let (_, caller) = ends.pop().expect("the calling end");
    let both = format!(
        "the calling end:\n{}\n\nthe answering end:\n{}",
        caller.transcript.join("\n"),
        host.transcript.join("\n")
    );
    (caller, host, both)
}

#[test]
fn a_fax_changes_from_audio_to_t38_and_its_pages_arrive_whole() {
    let sent = vec![a_page(400, 0), a_page(300, 1), a_page(250, 2)];
    let (caller, host, both) = a_call(true, &sent);
    let (caller, host) = (&caller, &host);

    assert!(caller.on_t38 && host.on_t38, "the call never changed to T.38\n{both}");
    // One end asks and the other accepts. Which one asks depends on which
    // tone it hears first: the answering end on CNG, the calling end on the
    // flags of the DIS.
    let asked = |end: &End| end.transcript.iter().any(|l| l.contains("asking the far end for T.38"));
    let accepted = |end: &End| end.transcript.iter().any(|l| l.contains("the far end changed the call to fax"));
    assert!(
        (asked(host) && accepted(caller)) || (asked(caller) && accepted(host)),
        "one end did not ask while the other accepted\n{both}"
    );
    assert_eq!(caller.phase, Some(Phase::Done), "the calling end did not finish\n{both}");
    assert!(caller.error_correction, "the call did not use ECM\n{both}");
    assert_eq!(caller.rate, 14_400, "\n{both}");
    assert_eq!(host.pages.len(), sent.len(), "pages received\n{both}");
    for (n, (got, want)) in host.pages.iter().zip(&sent).enumerate() {
        assert!(got.lines == want.lines, "page {} is not the page that was sent\n{both}", n + 1);
    }
}

/// T.38 D.2.2.5's fallback: the answering end has T.38 off and refuses the
/// re-INVITE, and the fax goes on as audio, on V.17.
#[test]
fn a_far_end_that_refuses_t38_gets_the_fax_as_audio() {
    let sent = vec![a_page(200, 3)];
    let (caller, host, both) = a_call(false, &sent);
    assert!(!caller.on_t38 && !host.on_t38, "the call changed to T.38\n{both}");
    assert!(
        caller.transcript.iter().any(|l| l.contains("no T.38") && l.contains("goes on as audio")),
        "the calling end was not told no\n{both}"
    );
    assert_eq!(caller.phase, Some(Phase::Done), "the calling end did not finish\n{both}");
    assert_eq!(host.pages.len(), 1, "pages received\n{both}");
    assert!(host.pages[0].lines == sent[0].lines, "the page is not the page that was sent\n{both}");
}

/// The window offers V.34 when it answers a fax, so its answer is ANSam and a
/// call menu that a plain group 3 caller does not answer. A far end that asks
/// for T.38 then is still a call that T.38 can carry: V.34 has not started,
/// and it never will on T.38. The answering end used to refuse with 488, and
/// the fax could only go as audio.
#[test]
fn an_end_that_offers_v34_still_takes_t38_when_the_far_end_asks() {
    let sent = vec![a_page(200, 4)];
    let (caller, host, both) = a_call_offering(true, true, &sent);
    assert!(caller.on_t38 && host.on_t38, "the call never changed to T.38\n{both}");
    assert_eq!(caller.phase, Some(Phase::Done), "the calling end did not finish\n{both}");
    assert_eq!(host.pages.len(), 1, "pages received\n{both}");
    assert!(host.pages[0].lines == sent[0].lines, "the page is not the page that was sent\n{both}");
}
