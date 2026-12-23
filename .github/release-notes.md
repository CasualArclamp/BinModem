Download `binmodem.exe` and run it; `dialsnoop.exe` beside it is the call reader on its own. There is nothing to install, and no Visual C++ redistributable is needed because the C runtime is linked in.

```
binmodem.exe                  a modem on a real line
binmodem.exe --devices        what audio this machine has
binmodem.exe --telnet         a board over a socket
binmodem.exe --capture        replay the golden capture
binmodem.exe --review         read a recording of a call
binmodem.exe --rfc2217        a modem on a network serial port
dialsnoop.exe                 the same reader, as a program of its own
```

[docs/usage.md](https://github.com/CasualArclamp/BinModem/blob/main/docs/usage.md) has the setup.

## What's new in 6.8.0

Version 6.8.0 corrects V.27 ter fax with other fax modems. It also adds an echo canceller setting and a domain block.

### V.27 ter fax at 4800 and 2400 bit/s

- V.27 ter pages failed in both directions with modems that obey the Recommendation. The training passed, and then the page was bad.
- The scrambler had no guard against repeating patterns. The transmitter and the receiver now have it.
- Pages are now correct in both directions against D-Modem, which has its own V.27 ter. The receive test used a recording of the D-Modem signal.
- **Update both ends.** A V.27 ter fax between 6.8.0 and an older BinModem fails at the page. V.17, V.29 and V.34 faxes do not change.

Thank you to George P, who found this fault and its cause ([issue 185](https://github.com/CasualArclamp/BinModem/issues/185)). It is not tested with a hardware fax machine.

### Echo canceller setting

- `AT+ECAN=<mode>[,<floor>]` sets when the echo canceller of V.26 ter, V.32 and V.34 works. Mode 0 is off, and mode 2 is always on.
- In mode 1, the default, the canceller rests after the training when the echo is very small. A retrain starts it again.
- The Advanced window has the same settings in the "echo" row.

### PPP window

- A relayed connection shows the address that the browser asked for.
- "Block" on a row refuses that domain and every name inside it. The list of blocked domains is kept between runs.
- The data line shows the rates in kbit/s, in and out.
