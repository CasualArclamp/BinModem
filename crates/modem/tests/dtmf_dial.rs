//! DTMF: the number of a D command as tones, live keys, and the detector.
//!
//! Two modems on one line. The caller sends DTMF and the far end, which is
//! in command state, hears the keys.

use modem::{Modem, State};

const FS: f64 = 16_000.0;

fn type_at(modem: &mut Modem, line: &str) {
    for b in line.bytes() {
        modem.feed_dte(b);
    }
    modem.feed_dte(b'\r');
}

/// Run the two modems on one line for `seconds`.
fn run(caller: &mut Modem, host: &mut Modem, seconds: f64) {
    let (mut from_caller, mut from_host) = (0.0, 0.0);
    for _ in 0..(seconds * FS) as usize {
        let (a, b) = (from_caller, from_host);
        from_caller = caller.step(b);
        from_host = host.step(a);
    }
}

fn heard(modem: &mut Modem) -> String {
    modem.take_dtmf_heard().into_iter().collect()
}

#[test]
fn a_dialled_number_goes_out_as_dtmf_and_then_the_call_connects() {
    let (mut caller, mut host) = (Modem::new(FS), Modem::new(FS));
    caller.set_tone_dial(true);
    type_at(&mut caller, "ATDT 555-1234#");
    assert!(caller.dialling_tones());
    assert_eq!(caller.state(), State::Handshaking);
    // Eight keys of 95 ms with 95 ms between them: 1.52 s.
    run(&mut caller, &mut host, 1.6);
    assert_eq!(heard(&mut host), "5551234#");
    assert!(!caller.dialling_tones());

    // The far end answers, and the call is an ordinary call.
    type_at(&mut host, "ATA");
    run(&mut caller, &mut host, 12.0);
    let told = String::from_utf8_lossy(&caller.take_dte()).into_owned();
    assert!(told.contains("CONNECT"), "the caller was told {told:?}");
    assert_eq!(caller.state(), State::Data);
    // The detector does not run during a call.
    assert_eq!(heard(&mut caller), "");
}

#[test]
fn without_the_setting_no_tones_go_out() {
    let (mut caller, mut host) = (Modem::new(FS), Modem::new(FS));
    type_at(&mut caller, "ATDT5551234");
    assert!(!caller.dialling_tones());
    run(&mut caller, &mut host, 1.6);
    assert_eq!(heard(&mut host), "");
}

#[test]
fn a_comma_is_the_pause_of_s8() {
    let (mut caller, mut host) = (Modem::new(FS), Modem::new(FS));
    caller.set_tone_dial(true);
    type_at(&mut caller, "ATS8=3");
    type_at(&mut caller, "ATD9,1");
    run(&mut caller, &mut host, 3.0);
    assert_eq!(heard(&mut host), "9");
    assert!(caller.dialling_tones());
    run(&mut caller, &mut host, 0.5);
    assert_eq!(heard(&mut host), "1");
    assert!(!caller.dialling_tones());
}

#[test]
fn a_character_from_the_terminal_stops_the_dialling() {
    let (mut caller, mut host) = (Modem::new(FS), Modem::new(FS));
    caller.set_tone_dial(true);
    type_at(&mut caller, "ATD0123456789");
    run(&mut caller, &mut host, 0.5);
    caller.feed_dte(b'x');
    assert!(!caller.dialling_tones());
    assert_eq!(caller.state(), State::Command);
    let told = String::from_utf8_lossy(&caller.take_dte()).into_owned();
    assert!(told.contains("NO CARRIER"), "the caller was told {told:?}");
    host.take_dtmf_heard();
    run(&mut caller, &mut host, 1.0);
    assert_eq!(heard(&mut host), "", "the tones stopped");
}

#[test]
fn a_number_with_no_keys_in_it_is_a_call_at_once() {
    let mut caller = Modem::new(FS);
    caller.set_tone_dial(true);
    type_at(&mut caller, "ATD");
    assert!(!caller.dialling_tones());
    assert_eq!(caller.state(), State::Handshaking);
}

#[test]
fn keys_pressed_by_hand_go_out_in_command_state_only() {
    let (mut caller, mut host) = (Modem::new(FS), Modem::new(FS));
    for key in "42#".chars() {
        assert!(caller.send_dtmf(key));
    }
    assert!(!caller.send_dtmf('x'));
    run(&mut caller, &mut host, 0.7);
    assert_eq!(heard(&mut host), "42#");

    type_at(&mut caller, "ATD");
    assert!(!caller.send_dtmf('1'), "not during a call");
}
