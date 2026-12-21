//! Whole-session behaviour of the AT interpreter, driven a byte at a time as a
//! real DTE would.

use at::result::ResultCode;
use at::{Action, Interpreter};

/// Feed a command line and return everything the DCE sent back.
fn send(it: &mut Interpreter, line: &str) -> (String, Vec<Action>) {
    for b in line.bytes() {
        it.feed(b);
    }
    (String::from_utf8(it.take_output()).unwrap(), it.take_actions())
}

/// An interpreter with echo off, so tests read the responses alone.
fn quiet_dce() -> Interpreter {
    let mut it = Interpreter::new();
    it.config.echo = false;
    it
}

#[test]
fn bare_at_acknowledges() {
    let mut it = quiet_dce();
    let (out, actions) = send(&mut it, "AT\r");
    assert_eq!(out, "\r\nOK\r\n");
    assert!(actions.is_empty());
}

#[test]
fn echo_is_on_by_default_and_e0_turns_it_off() {
    let mut it = Interpreter::new();
    let (out, _) = send(&mut it, "ATE0\r");
    // The command line itself is echoed, then the result code follows.
    assert_eq!(out, "ATE0\r\r\nOK\r\n");
    let (out, _) = send(&mut it, "AT\r");
    assert_eq!(out, "\r\nOK\r\n", "echo should now be off");
}

#[test]
fn unrecognised_commands_report_error() {
    let mut it = quiet_dce();
    for line in ["ATJ\r", "ATE7\r", "AT&Z\r", "AT%%%\r"] {
        let (out, _) = send(&mut it, line);
        assert_eq!(out, "\r\nERROR\r\n", "{line} should be rejected");
    }
}

#[test]
fn s_parameter_read_is_three_digits_with_leading_zeroes() {
    // V.250 5.3.2 requires exactly three characters.
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "ATS7?\r").0, "\r\n050\r\n\r\nOK\r\n");
    assert_eq!(send(&mut it, "ATS0?\r").0, "\r\n000\r\n\r\nOK\r\n");
}

#[test]
fn s_parameters_can_be_set_and_read_back() {
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "ATS7=90\r").0, "\r\nOK\r\n");
    assert_eq!(send(&mut it, "ATS7?\r").0, "\r\n090\r\n\r\nOK\r\n");
}

#[test]
fn out_of_range_s_parameter_values_are_rejected() {
    let mut it = quiet_dce();
    // S6 is defined as 2 to 10 (V.250 6.3.9).
    assert_eq!(send(&mut it, "ATS6=99\r").0, "\r\nERROR\r\n");
    assert_eq!(send(&mut it, "ATS6?\r").0, "\r\n002\r\n\r\nOK\r\n");
}

#[test]
fn a_missing_s_value_means_zero_and_the_range_decides() {
    let mut it = quiet_dce();
    // S0 permits 0, so "ATS0=" is accepted.
    assert_eq!(send(&mut it, "ATS0=\r").0, "\r\nOK\r\n");
    // S7's minimum is 1, so "ATS7=" is out of range.
    assert_eq!(send(&mut it, "ATS7=\r").0, "\r\nERROR\r\n");
    assert_eq!(
        send(&mut it, "ATS7?\r").0,
        "\r\n050\r\n\r\nOK\r\n",
        "the rejected write must leave S7 alone"
    );
}

#[test]
fn unimplemented_s_parameters_are_rejected() {
    // V.250 5.3.2.
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "ATS99?\r").0, "\r\nERROR\r\n");
}

#[test]
fn v0_switches_to_numeric_result_codes() {
    let mut it = quiet_dce();
    // The response to ATV0 itself already uses the new format.
    assert_eq!(send(&mut it, "ATV0\r").0, "0\r");
    assert_eq!(send(&mut it, "AT\r").0, "0\r");
    assert_eq!(send(&mut it, "ATJ\r").0, "4\r");
    assert_eq!(send(&mut it, "ATS7?\r").0, "050\r\n0\r");
}

#[test]
fn q1_suppresses_result_codes_but_not_information_text() {
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "ATQ1\r").0, "", "the OK for ATQ1 is itself suppressed");
    assert_eq!(send(&mut it, "AT\r").0, "");
    assert_eq!(
        send(&mut it, "ATS7?\r").0,
        "\r\n050\r\n",
        "V.250 6.2.5 suppresses result codes only"
    );
}

#[test]
fn s3_and_s4_retarget_the_framing_characters() {
    let mut it = quiet_dce();
    // V.250 6.2.1: the line containing S3= is terminated with the OLD value,
    // but the result code uses the NEW one.
    assert_eq!(send(&mut it, "ATS3=30\r").0, "\x1e\nOK\x1e\n");
    // Subsequent lines must now be terminated with the new character.
    assert_eq!(send(&mut it, "AT\x1e").0, "\x1e\nOK\x1e\n");
}

#[test]
fn backspace_edits_the_command_line() {
    // V.250 5.2.2: S5 deletes the preceding character.
    let mut it = quiet_dce();
    let (out, _) = send(&mut it, "ATJ\x08\r");
    assert_eq!(out, "\r\nOK\r\n", "the J should have been deleted");
}

#[test]
fn concatenated_commands_all_take_effect() {
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "ATE0V1X4S0=2\r").0, "\r\nOK\r\n");
    assert_eq!(it.config.x, 4);
    assert_eq!(send(&mut it, "ATS0?\r").0, "\r\n002\r\n\r\nOK\r\n");
}

#[test]
fn a_failing_command_stops_the_line_and_reports_error() {
    let mut it = quiet_dce();
    // X9 is invalid, so S0=5 after it must not take effect.
    assert_eq!(send(&mut it, "ATX9S0=5\r").0, "\r\nERROR\r\n");
    assert_eq!(send(&mut it, "ATS0?\r").0, "\r\n000\r\n\r\nOK\r\n");
}

#[test]
fn dial_yields_an_action_and_no_ok() {
    let mut it = quiet_dce();
    let (out, actions) = send(&mut it, "ATDT5551234\r");
    assert_eq!(actions, vec![Action::Dial("T5551234".into())]);
    assert_eq!(out, "", "the result code comes later, when the call resolves");
}

#[test]
fn answer_ignores_the_rest_of_the_line() {
    // V.250 5.3.1 and 6.3.5. Echo starts on, so if the trailing E0 were
    // executed it would turn echo off; that is what makes this observable.
    let mut it = Interpreter::new();
    assert!(it.config.echo);
    let (_, actions) = send(&mut it, "ATAE0\r");
    assert_eq!(actions, vec![Action::Answer]);
    assert!(it.config.echo, "E0 after A must not have been executed");
}

#[test]
fn hook_and_reset_commands_produce_their_actions() {
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "ATH0\r").1, vec![Action::HangUp]);
    assert_eq!(send(&mut it, "ATH1\r").1, vec![Action::OffHook]);
    assert_eq!(send(&mut it, "ATO\r").1, vec![Action::ReturnOnline]);
    assert_eq!(send(&mut it, "ATZ\r").1, vec![Action::ResetProfile(0)]);
    assert_eq!(send(&mut it, "AT&F\r").1, vec![Action::FactoryDefaults(0)]);
}

#[test]
fn hangup_and_reset_still_acknowledge_immediately() {
    // V.250 6.1.1: Z completes all of its work before issuing the result code.
    // Only D, A and O defer, because only they leave command state.
    for line in ["ATH0\r", "ATZ\r", "AT&F\r"] {
        // A fresh DCE each time: Z and &F restore E1, so reusing one would
        // start echoing partway through.
        let mut it = quiet_dce();
        assert_eq!(send(&mut it, line).0, "\r\nOK\r\n", "{line}");
    }
}

#[test]
fn reset_restores_echo_because_e1_is_the_factory_default() {
    // V.250 6.2.4 recommends E1, and 6.1.1 / 6.1.2 restore factory defaults, so
    // a reset turns echo back on. Software that sends ATZ then assumes echo is
    // still off will see its own commands come back.
    for reset in ["ATZ\r", "AT&F\r"] {
        let mut it = quiet_dce();
        assert!(!it.config.echo);
        send(&mut it, reset);
        assert!(it.config.echo, "{reset} should have restored E1");
        assert_eq!(send(&mut it, "AT\r").0, "AT\r\r\nOK\r\n");
    }
}

#[test]
fn ampersand_f_does_not_swallow_the_rest_of_the_line() {
    // "AT&F&C1&D2" is a common initialisation string; the settings after &F
    // have to take effect.
    let mut it = quiet_dce();
    it.config.dcd = 0;
    it.config.dtr = 0;
    let (out, actions) = send(&mut it, "AT&F&C1&D2\r");
    assert_eq!(out, "\r\nOK\r\n");
    assert_eq!(actions, vec![Action::FactoryDefaults(0)]);
    assert_eq!(it.config.dcd, 1);
    assert_eq!(it.config.dtr, 2);
}

#[test]
fn ampersand_f_restores_defaults_before_later_commands_apply() {
    let mut it = quiet_dce();
    send(&mut it, "ATS7=99\r");
    send(&mut it, "AT&FS7=80\r");
    it.config.echo = false; // &F restored E1; silence it again to read the reply
    assert_eq!(send(&mut it, "ATS7?\r").0, "\r\n080\r\n\r\nOK\r\n");
}

#[test]
fn z_ignores_commands_after_it() {
    // V.250 6.1.1: "commands ... after the Z command ... may be ignored".
    let mut it = quiet_dce();
    send(&mut it, "ATS0=5\r");
    let (_, actions) = send(&mut it, "ATZS0=9\r");
    assert_eq!(actions, vec![Action::ResetProfile(0)]);
    it.config.echo = false; // Z restored E1
    assert_eq!(
        send(&mut it, "ATS0?\r").0,
        "\r\n000\r\n\r\nOK\r\n",
        "Z should have reset S0, and the trailing S0=9 been ignored"
    );
}

#[test]
fn one_line_can_produce_two_actions() {
    // Neither &F nor H terminates the line, so both actions are reported.
    let mut it = quiet_dce();
    let (out, actions) = send(&mut it, "AT&FH0\r");
    assert_eq!(out, "\r\nOK\r\n");
    assert_eq!(actions, vec![Action::FactoryDefaults(0), Action::HangUp]);
}

#[test]
fn a_failed_command_discards_actions_queued_earlier_on_the_line() {
    let mut it = quiet_dce();
    let (out, actions) = send(&mut it, "AT&FX9\r");
    assert_eq!(out, "\r\nERROR\r\n");
    assert!(actions.is_empty(), "the line failed, so nothing should be acted on");
}

#[test]
fn a_slash_repeats_the_previous_line() {
    // V.250 5.2.4. No termination character is needed.
    let mut it = quiet_dce();
    send(&mut it, "ATS7=77\r");
    assert_eq!(send(&mut it, "ATS7?\r").0, "\r\n077\r\n\r\nOK\r\n");
    assert_eq!(
        send(&mut it, "A/").0,
        "\r\n077\r\n\r\nOK\r\n",
        "A/ should rerun the S7 query"
    );
}

#[test]
fn a_slash_before_any_command_line_acts_as_an_empty_line() {
    // V.250 5.2.4: "the preceding command line is assumed to have been empty
    // (that results in an OK result code)".
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "A/").0, "\r\nOK\r\n");
}

#[test]
fn junk_before_the_prefix_is_ignored() {
    // V.250 5.5.
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "\r\n\0xyzAT\r").0, "\r\nOK\r\n");
}

#[test]
fn identification_commands_answer() {
    let mut it = quiet_dce();
    assert!(send(&mut it, "ATI0\r").0.contains("SOFTMODEM"));
    assert!(send(&mut it, "AT+GMI\r").0.contains("BinModem"));
    assert!(send(&mut it, "AT+GCAP\r").0.contains("+GCAP:"));
    assert_eq!(send(&mut it, "AT+NOSUCH\r").0, "\r\nERROR\r\n");
}

#[test]
fn windows_dial_up_networking_init_string_is_accepted() {
    // The sequence Windows DUN and most terminal software actually send.
    let mut it = Interpreter::new();
    for line in ["AT&F\r", "ATE0\r", "ATV1\r", "AT&C1\r", "AT&D2\r", "ATS0=0\r", "ATS7=60\r"] {
        let (out, _) = send(&mut it, line);
        assert!(out.ends_with("OK\r\n"), "{line} produced {out:?}");
    }
    assert_eq!(it.config.dcd, 1);
    assert_eq!(it.config.dtr, 2);
    assert!(!it.config.echo);
}

#[test]
fn an_over_long_line_errors_once_terminated() {
    // V.250 5.5.
    let mut it = quiet_dce();
    let line = format!("AT{}\r", "E0".repeat(300));
    assert_eq!(send(&mut it, &line).0, "\r\nERROR\r\n");
}

#[test]
fn deferred_result_codes_can_be_emitted_later() {
    // The modem reports CONNECT or NO CARRIER once the call resolves.
    let mut it = quiet_dce();
    let (_, actions) = send(&mut it, "ATDT5551234\r");
    assert_eq!(actions.len(), 1);
    it.emit(ResultCode::ConnectText("33600/V42BIS".into()));
    assert_eq!(
        String::from_utf8(it.take_output()).unwrap(),
        "\r\nCONNECT 33600/V42BIS\r\n"
    );
}

// -- the capabilities +GCAP advertises --------------------------------------

/// Terminate a command line, as a DTE does.
const CR: &str = "\r";

#[test]
fn every_command_gcap_names_is_answered() {
    // V.250 6.1.9. A DCE that lists a command it does not implement is worse
    // than one that lists nothing at all, because a DTE will believe it and
    // configure itself around a capability that is not there.
    let mut it = quiet_dce();
    let (out, _) = send(&mut it, &format!("AT+GCAP{CR}"));
    let listed: Vec<String> = out
        .lines()
        .find(|l| l.contains("+GCAP:"))
        .expect("no +GCAP response")
        .split(':')
        .nth(1)
        .unwrap()
        .split(',')
        .map(|s| s.trim().to_owned())
        .collect();
    assert!(!listed.is_empty());
    for name in listed {
        let (out, _) = send(&mut it, &format!("AT{name}=?{CR}"));
        assert!(
            !out.contains("ERROR"),
            "+GCAP names {name} but {name}=? answers {out:?}"
        );
    }
}

#[test]
fn modulation_selection_accepts_what_it_advertises() {
    let mut it = quiet_dce();
    let (out, _) = send(&mut it, &format!("AT+MS=?{CR}"));
    let offered = out
        .lines()
        .find(|l| l.contains("+MS:"))
        .expect("no +MS test response")
        .to_owned();
    for carrier in ["V22B", "V32"] {
        assert!(offered.contains(carrier), "+MS=? does not offer {carrier}");
        let (out, actions) = send(&mut it, &format!("AT+MS={carrier}{CR}"));
        assert!(out.contains("OK"), "+MS={carrier} answered {out:?}");
        assert!(
            matches!(&actions[..], [Action::SelectModulation(m)] if m.carrier == carrier),
            "+MS={carrier} produced {actions:?}"
        );
    }
}

#[test]
fn a_modulation_that_is_not_offered_is_refused() {
    // Accepting one and then using something else is how a terminal ends up
    // believing a connection is something it is not. V23 is no name of V.250
    // Table 13's -- it has V23C and V23S -- and V27TC is not implemented.
    let mut it = quiet_dce();
    for refused in ["V23", "V27TC"] {
        let (out, actions) = send(&mut it, &format!("AT+MS={refused}{CR}"));
        assert!(out.contains("ERROR"), "+MS={refused} answered {out:?}");
        assert!(actions.is_empty());
    }
    // And the ones that are. V34 among them: its phase 2 runs, and a far end
    // without V.34 gets V.32bis through V.8 instead. And V90, the analogue
    // half, which a far end that is no V.90 server turns into V.34. V92 is
    // V.90 with V.92's phase 2, which is built, and PCM upstream, which Data
    // mode does not reach yet: it is offered because the exchange it names is
    // real.
    for offered in ["B103", "B212", "B202", "V21", "V22B", "V23C", "V23S", "V26", "V26ALTB", "V26B", "V26T", "V32", "V34", "V90", "V92"] {
        let (out, _) = send(&mut it, &format!("AT+MS={offered}{CR}"));
        assert!(out.contains("OK"), "+MS={offered} answered {out:?}");
    }
}

#[test]
fn the_receive_rates_select_a_direction_of_v23() {
    // V.250 6.4.1: <min_rx_rate> and <max_rx_rate> "can be used to select
    // either direction for asymmetric modulations like ITU-T Rec. V.23 with
    // constant carrier".
    let mut it = quiet_dce();
    let (_, actions) = send(&mut it, &format!("AT+MS=V23C,0,0,1200,0,75{CR}"));
    let Some(Action::SelectModulation(m)) = actions.first() else {
        panic!("no action from +MS: {actions:?}");
    };
    assert_eq!((m.max_rate, m.max_rx_rate), (1200, 75));
    let (out, _) = send(&mut it, &format!("AT+MS?{CR}"));
    assert!(out.contains("+MS: V23C,0,0,1200,0,75"), "read back {out:?}");
    let (out, _) = send(&mut it, &format!("AT+MS=V23C,0,0,0,1200,75{CR}"));
    assert!(out.contains("ERROR"), "a receive range upside down: {out:?}");
}

#[test]
fn reading_back_a_modulation_gives_what_was_set() {
    let mut it = quiet_dce();
    send(&mut it, &format!("AT+MS=V32,0,1200,4800{CR}"));
    let (out, _) = send(&mut it, &format!("AT+MS?{CR}"));
    assert!(out.contains("+MS: V32,0,1200,4800"), "read back {out:?}");
}

#[test]
fn error_control_selection_follows_table_20() {
    let mut it = quiet_dce();
    // 3 is V.42 with the detection phase, which is the default.
    let (_, actions) = send(&mut it, &format!("AT+ES=3,0{CR}"));
    let Some(Action::SelectErrorControl(e)) = actions.first() else {
        panic!("no action from +ES: {actions:?}");
    };
    assert!(e.wanted() && e.detect() && !e.required());

    // 2 asks for V.42 but without the detection phase.
    let (_, actions) = send(&mut it, &format!("AT+ES=2,0{CR}"));
    let Some(Action::SelectErrorControl(e)) = actions.first() else {
        panic!("no action");
    };
    assert!(e.wanted() && !e.detect());

    // 0 is direct mode: no error control at all.
    let (_, actions) = send(&mut it, &format!("AT+ES=0{CR}"));
    let Some(Action::SelectErrorControl(e)) = actions.first() else {
        panic!("no action");
    };
    assert!(!e.wanted());

    // A fallback of 2 or more requires it, and hangs up without it.
    let (_, actions) = send(&mut it, &format!("AT+ES=3,2{CR}"));
    let Some(Action::SelectErrorControl(e)) = actions.first() else {
        panic!("no action");
    };
    assert!(e.required());
}

#[test]
fn the_alternative_protocol_is_mnp_and_is_accepted() {
    // Table 20 value 4 is the alternative protocol: MNP, V.42 Annex A of the
    // 10/96 edition.
    let mut it = quiet_dce();
    let (out, actions) = send(&mut it, &format!("AT+ES=4,4,6{CR}"));
    assert!(out.contains("OK"), "+ES=4 answered {out:?}");
    assert_eq!(actions.len(), 1);
    assert_eq!(it.error_control.alternative(false), at::Alternative::Only);
    assert_eq!(it.error_control.alternative(true), at::Alternative::Only);
    let (out, _) = send(&mut it, &format!("AT+ES?{CR}"));
    assert!(out.contains("+ES: 4,4,6"), "{out:?}");
    let (out, _) = send(&mut it, &format!("AT+ES=5{CR}"));
    assert!(out.contains("ERROR"), "{out:?}");
}

#[test]
fn the_default_is_lapm_or_nothing_and_backslash_n3_adds_mnp() {
    let mut it = quiet_dce();
    assert_eq!(it.error_control.alternative(false), at::Alternative::Never);
    assert_eq!(it.error_control.alternative(true), at::Alternative::Never);
    let (out, _) = send(&mut it, &format!("AT\\N3{CR}"));
    assert!(out.contains("OK"), "{out:?}");
    assert_eq!(it.error_control.alternative(false), at::Alternative::Fallback);
    assert_eq!(it.error_control.alternative(true), at::Alternative::Fallback);
    send(&mut it, &format!("AT\\N4{CR}"));
    assert_eq!(it.error_control.alternative(false), at::Alternative::Never);
    assert!(it.error_control.required());
    send(&mut it, &format!("AT&Q5{CR}"));
    assert_eq!(it.error_control.alternative(true), at::Alternative::Fallback);
    send(&mut it, &format!("AT&Q0{CR}"));
    assert!(!it.error_control.wanted());
    let (out, _) = send(&mut it, &format!("AT&Q2{CR}"));
    assert!(out.contains("ERROR"), "{out:?}");
    let (out, _) = send(&mut it, &format!("AT\\N9{CR}"));
    assert!(out.contains("ERROR"), "{out:?}");
}

#[test]
fn percent_c_picks_mnp5_and_v42bis() {
    let mut it = quiet_dce();
    assert!(it.mnp5 && it.compression.wanted());
    send(&mut it, &format!("AT%C0{CR}"));
    assert!(!it.mnp5 && !it.compression.wanted());
    send(&mut it, &format!("AT%C1{CR}"));
    assert!(it.mnp5 && !it.compression.wanted());
    send(&mut it, &format!("AT%C2{CR}"));
    assert!(!it.mnp5 && it.compression.wanted());
    send(&mut it, &format!("AT%C3{CR}"));
    assert!(it.mnp5 && it.compression.wanted());
    let (out, _) = send(&mut it, &format!("AT%C4{CR}"));
    assert!(out.contains("ERROR"), "{out:?}");
    send(&mut it, &format!("AT%C0\\N3&F{CR}"));
    assert!(it.mnp5 && !it.error_control.alternative);
}

#[test]
fn compression_can_be_turned_off_and_on() {
    let mut it = quiet_dce();
    let (out, actions) = send(&mut it, &format!("AT+DS=0{CR}"));
    assert!(out.contains("OK"), "{out:?}");
    assert_eq!(actions.len(), 1);
    assert!(!it.compression.wanted());
    send(&mut it, &format!("AT+DS=3{CR}"));
    assert!(it.compression.wanted());

    let (out, _) = send(&mut it, &format!("AT+DS?{CR}"));
    assert!(out.contains("+DS: 3"), "read back {out:?}");
}

#[test]
fn fclass_offers_data_and_facsimile() {
    // Class 2 stays out: it puts the modem in charge of T.30, and this one
    // is not. Claiming it would be a lie a fax program acts on.
    let mut it = quiet_dce();
    let (out, _) = send(&mut it, &format!("AT+FCLASS=?{CR}"));
    assert!(out.contains("+FCLASS: (0,1)"), "{out:?}");
    let (out, _) = send(&mut it, &format!("AT+FCLASS=2{CR}"));
    assert!(out.contains("ERROR"), "claimed class 2: {out:?}");
}

#[test]
fn fclass_switches_the_dce_between_a_modem_and_a_fax() {
    let mut it = quiet_dce();
    let (out, _) = send(&mut it, &format!("AT+FCLASS?{CR}"));
    assert!(out.contains("+FCLASS: 0"), "did not start as a modem: {out:?}");

    let (out, actions) = send(&mut it, &format!("AT+FCLASS=1{CR}"));
    assert!(out.contains("OK"), "{out:?}");
    assert_eq!(
        actions,
        vec![at::Action::SelectServiceClass(at::ServiceClass::Fax)],
        "the change has to reach the modem, not just the interpreter"
    );
    let (out, _) = send(&mut it, &format!("AT+FCLASS?{CR}"));
    assert!(out.contains("+FCLASS: 1"), "{out:?}");

    let (_, actions) = send(&mut it, &format!("AT+FCLASS=0{CR}"));
    assert_eq!(
        actions,
        vec![at::Action::SelectServiceClass(at::ServiceClass::Data)]
    );
}

// ---------------------------------------------------------------------------
// +ER and +DR: whether the DCE says what it negotiated.

#[test]
fn error_control_reporting_is_off_until_it_is_asked_for() {
    // V.250 6.5.5 recommends a default of 0, and 6.6.3 the same for +DR. A
    // terminal that wants to be told asks to be told.
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "AT+ER?\r").0, "\r\n+ER: 0\r\n\r\nOK\r\n");
    assert_eq!(send(&mut it, "AT+DR?\r").0, "\r\n+DR: 0\r\n\r\nOK\r\n");

    send(&mut it, "AT+ER=1\r");
    send(&mut it, "AT+DR=1\r");
    assert!(it.config.report_error_control);
    assert!(it.config.report_compression);
    assert_eq!(send(&mut it, "AT+ER?\r").0, "\r\n+ER: 1\r\n\r\nOK\r\n");
}

#[test]
fn the_reporting_parameters_say_what_they_support() {
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "AT+ER=?\r").0, "\r\n+ER: (0,1)\r\n\r\nOK\r\n");
    assert_eq!(send(&mut it, "AT+DR=?\r").0, "\r\n+DR: (0,1)\r\n\r\nOK\r\n");
}

#[test]
fn a_reporting_value_that_does_not_exist_is_refused() {
    let mut it = quiet_dce();
    send(&mut it, "AT+ER=1\r");
    assert_eq!(send(&mut it, "AT+ER=2\r").0, "\r\nERROR\r\n");
    assert!(it.config.report_error_control, "a refused set changes nothing");
}

#[test]
fn factory_defaults_turn_the_reporting_back_off() {
    // V.250 Table 4 lists +ER and +DR among the parameters &F restores.
    let mut it = quiet_dce();
    // V.250 5.4.3: extended commands on one line are separated by ";".
    send(&mut it, "AT+ER=1;+DR=1\r");
    assert!(it.config.report_error_control);
    send(&mut it, "AT&F\r");
    assert!(!it.config.report_error_control);
    assert!(!it.config.report_compression);
}

#[test]
fn the_capability_list_names_what_is_answered() {
    // V.250 6.1.9. A DCE that lists a command it does not implement is worse
    // than one that lists nothing, because a DTE will believe it.
    let mut it = quiet_dce();
    let (out, _) = send(&mut it, "AT+GCAP\r");
    for name in ["+FCLASS", "+MS", "+ES", "+ER", "+DS", "+DS44", "+DR"] {
        assert!(out.contains(name), "{name} is missing from +GCAP");
        let (answer, _) = send(&mut it, &format!("AT{name}=?\r"));
        assert!(!answer.contains("ERROR"), "{name} is listed but not answered");
    }
}

#[test]
fn the_compression_parameters_are_all_four_of_them() {
    // V.250 6.6.1: +DS=[<direction>[,<compression_negotiation>[,<max_dict>
    // [,<max_string>]]]]. Three of the four used to be read and thrown away,
    // and the read-back reported values the modem had stopped using.
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "AT+DS?\r").0, "\r\n+DS: 3,0,2048,250\r\n\r\nOK\r\n");

    send(&mut it, "AT+DS=3,1,1024,32\r");
    assert_eq!(send(&mut it, "AT+DS?\r").0, "\r\n+DS: 3,1,1024,32\r\n\r\nOK\r\n");

    // V.250 5.4.2.1: an omitted subparameter keeps what it had.
    send(&mut it, "AT+DS=,,4096\r");
    assert_eq!(send(&mut it, "AT+DS?\r").0, "\r\n+DS: 3,1,4096,32\r\n\r\nOK\r\n");
}

#[test]
fn the_v44_parameters_are_all_nine_of_them() {
    // V.250 6.6.2: direction, what to do without it, the method, and each of
    // codewords, string and history in both directions.
    let mut it = quiet_dce();
    assert_eq!(
        send(&mut it, "AT+DS44?\r").0,
        "\r\n+DS44: 3,0,0,2048,2048,255,255,6144,6144\r\n\r\nOK\r\n"
    );
    let (out, actions) = send(&mut it, "AT+DS44=3,1,0,1024,512,64,32,3072,1536\r");
    assert!(out.contains("OK"), "{out:?}");
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert_eq!(
        send(&mut it, "AT+DS44?\r").0,
        "\r\n+DS44: 3,1,0,1024,512,64,32,3072,1536\r\n\r\nOK\r\n"
    );
    // An omitted subparameter keeps what it had (5.4.2.1).
    send(&mut it, "AT+DS44=0\r");
    assert_eq!(
        send(&mut it, "AT+DS44?\r").0,
        "\r\n+DS44: 0,1,0,1024,512,64,32,3072,1536\r\n\r\nOK\r\n"
    );
    // And &F puts it back, as it does +DS.
    send(&mut it, "AT&F\r");
    assert_eq!(it.v44, at::V44::default());
    let (test, _) = send(&mut it, "AT+DS44=?\r");
    assert!(test.contains("+DS44: (0,3),(0,1),(0),(256-65535)"), "{test:?}");
}

#[test]
fn v44_values_outside_table_28_are_refused() {
    let mut it = quiet_dce();
    for bad in [
        "AT+DS44=1",
        "AT+DS44=2",
        "AT+DS44=3,2",
        "AT+DS44=3,0,1",
        "AT+DS44=3,0,0,255",
        "AT+DS44=3,0,0,65536",
        "AT+DS44=3,0,0,,,31",
        "AT+DS44=3,0,0,,,,256",
        "AT+DS44=3,0,0,,,,,511",
        "AT+DS44=3,0,0,2048,2048,255,255,6144,6144,1",
    ] {
        let (out, _) = send(&mut it, &format!("{bad}\r"));
        assert!(out.contains("ERROR"), "{bad} was accepted: {out:?}");
    }
    assert_eq!(it.v44, at::V44::default(), "a refused line changed something");
}

#[test]
fn a_dictionary_outside_the_permitted_range_is_refused() {
    // V.42bis 6.4 on P1: "any attempt to specify less than the minimum value
    // shall be considered a procedural error"; and on P2: "the permitted range
    // is from 6 to 250. The values outside this range are invalid".
    let mut it = quiet_dce();
    for bad in ["AT+DS=3,0,256\r", "AT+DS=3,0,2048,5\r", "AT+DS=3,0,2048,251\r"] {
        assert_eq!(send(&mut it, bad).0, "\r\nERROR\r\n", "accepted {bad:?}");
    }
    // And a direction this DCE cannot honour, since V.42bis is negotiated as a
    // pair and offering half of it would be a promise it cannot keep.
    assert_eq!(send(&mut it, "AT+DS=1\r").0, "\r\nERROR\r\n");
    assert_eq!(send(&mut it, "AT+DS?\r").0, "\r\n+DS: 3,0,2048,250\r\n\r\nOK\r\n");
}

#[test]
fn the_compression_test_syntax_says_what_is_supported() {
    let mut it = quiet_dce();
    assert_eq!(
        send(&mut it, "AT+DS=?\r").0,
        "\r\n+DS: (0,3),(0,1),(512-65535),(6-250)\r\n\r\nOK\r\n"
    );
}

#[test]
fn factory_defaults_reset_everything_the_table_says_they_do() {
    // V.250 Table 4's "factory-defined configuration" column covers +MS, +ES,
    // +DS, +ER and +DR as well as the S-parameters. Leaving those alone made
    // &F a reset that reset some of the modem, and a session picked up
    // settings from the one before it with no way back to a known state.
    let mut it = quiet_dce();
    send(&mut it, "AT+MS=V32,0,4800,9600\r");
    send(&mut it, "AT+ES=0,2\r");
    send(&mut it, "AT+DS=0,1,1024,32\r");
    send(&mut it, "AT+ER=1;+DR=1\r");
    send(&mut it, "ATE0X0\r");

    send(&mut it, "AT&F\r");

    assert_eq!(it.modulation.carrier, "V22B");
    assert!(it.modulation.automode, "automode is on by default (6.4.1)");
    assert_eq!((it.modulation.min_rate, it.modulation.max_rate), (0, 0));
    assert_eq!(it.error_control, at::ErrorControl::default());
    assert_eq!(it.compression, at::Compression::default());
    assert!(!it.config.report_error_control);
    assert!(!it.config.report_compression);
    assert_eq!(it.config.x, 4);
}

#[test]
fn the_hold_parameters_read_back_their_defaults() {
    // V.250 6.8.2: +PMH defaults to 0, which enables hold. 6.8.3 gives +PMHT
    // no default; this DCE refuses until told otherwise.
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "AT+PMH?\r").0, "\r\n+PMH: 0\r\n\r\nOK\r\n");
    assert_eq!(send(&mut it, "AT+PMHT?\r").0, "\r\n+PMHT: 0\r\n\r\nOK\r\n");
}

#[test]
fn the_hold_test_replies_list_what_is_accepted() {
    let mut it = quiet_dce();
    assert_eq!(send(&mut it, "AT+PMH=?\r").0, "\r\n+PMH: (0,1)\r\n\r\nOK\r\n");
    assert_eq!(send(&mut it, "AT+PMHT=?\r").0, "\r\n+PMHT: (0-13)\r\n\r\nOK\r\n");
    for n in 0..=13 {
        assert_eq!(send(&mut it, &format!("AT+PMHT={n}\r")).0, "\r\nOK\r\n", "{n}");
        assert_eq!(it.config.moh_timeout, n);
    }
    assert_eq!(send(&mut it, "AT+PMHT=14\r").0, "\r\nERROR\r\n");
    assert_eq!(it.config.moh_timeout, 13, "a refused value changes nothing");
    assert_eq!(send(&mut it, "AT+PMH=2\r").0, "\r\nERROR\r\n");
    assert_eq!(send(&mut it, "AT+PMH=1\r").0, "\r\nOK\r\n");
    assert!(it.config.moh_disabled);
}

#[test]
fn pmhr_and_pmhf_parse_as_actions_whose_result_comes_later() {
    let mut it = quiet_dce();
    let (out, actions) = send(&mut it, "AT+PMHR\r");
    assert_eq!(out, "", "the modem answers +PMHR once the far end has");
    assert_eq!(actions, vec![Action::RequestHold]);
    let (out, actions) = send(&mut it, "AT+PMHF\r");
    assert_eq!(out, "");
    assert_eq!(actions, vec![Action::HookFlash]);
}

#[test]
fn pmhr_is_an_error_while_hold_is_disabled() {
    // 6.8.4: ERROR "if MOH is disabled".
    let mut it = quiet_dce();
    send(&mut it, "AT+PMH=1\r");
    let (out, actions) = send(&mut it, "AT+PMHR\r");
    assert_eq!(out, "\r\nERROR\r\n");
    assert!(actions.is_empty());
}

#[test]
fn and_f_restores_the_hold_defaults() {
    let mut it = quiet_dce();
    send(&mut it, "AT+PMH=1;+PMHT=5\r");
    send(&mut it, "AT&F\r");
    assert!(!it.config.moh_disabled);
    assert_eq!(it.config.moh_timeout, 0);
}

#[test]
fn plus_ecan_sets_when_the_echo_canceller_works() {
    let mut it = quiet_dce();
    assert_eq!(it.config.echo_canceller, (1, 45));
    let (out, _) = send(&mut it, &format!("AT+ECAN?{CR}"));
    assert!(out.contains("+ECAN: 1,45"), "{out:?}");
    let (out, _) = send(&mut it, &format!("AT+ECAN=0{CR}"));
    assert!(out.contains("OK"), "{out:?}");
    assert_eq!(it.config.echo_canceller, (0, 45));
    let (out, _) = send(&mut it, &format!("AT+ECAN=1,30{CR}"));
    assert!(out.contains("OK"), "{out:?}");
    assert_eq!(it.config.echo_canceller, (1, 30));
    let (out, _) = send(&mut it, &format!("AT+ECAN=,60{CR}"));
    assert!(out.contains("OK"), "{out:?}");
    assert_eq!(it.config.echo_canceller, (1, 60));
    let (out, _) = send(&mut it, &format!("AT+ECAN=?{CR}"));
    assert!(out.contains("+ECAN: (0-2),(10-90)"), "{out:?}");
    for wrong in ["AT+ECAN=3", "AT+ECAN=1,5", "AT+ECAN=1,x"] {
        let (out, _) = send(&mut it, &format!("{wrong}{CR}"));
        assert!(out.contains("ERROR"), "{wrong}: {out:?}");
    }
    assert_eq!(it.config.echo_canceller, (1, 60));
}
