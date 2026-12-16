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

## What's new in 6.5.0

Version 6.5.0 keeps a call and a ZMODEM transfer through a short line dropout, makes the Advanced windows fit the screen, and adds serial port modes.

### A line that drops out (issue 165)

- Before this change, a short loss of the carrier ended the call at once. A burst of lost packets on a SIP route did this.
- The modem now holds the call for the time in register S10 when the carrier drops. The default is 1.4 seconds.
- All modes from V.22bis to V.90 stay connected through a dropout of 1 second in the tests.
- A line that stays silent ends the call after 1.4 to 3.6 seconds.
- ZMODEM asks again for lost data and has longer timers. A transfer ends with a clear message when the call ends.

### Advanced windows (issue 164)

- The **AT+MS** window now fits the screen. The modulations are a short list that scrolls.
- Each row shows a short name. The full text shows below the list and when the pointer is on a row.
- The flag `--advanced` opens the two Advanced windows at start.

### Serial port modes (issue 146)

- `binmodem.exe --rfc2217 <port>` gives a network serial port with control lines (RFC 2217). The default port is 2217.
- `binmodem.exe --serial <name>` connects the modem to a serial port of the machine, for example one end of a com0com pair.
- `binmodem --pty [link]` makes a pseudo-terminal on Linux and macOS.
- [docs/usage.md](https://github.com/CasualArclamp/BinModem/blob/main/docs/usage.md) has the commands and the control line map.

The dropout changes have tests on a simulated line. They are not tested on a live SIP call. The RFC 2217 mode is tested with pyserial. The `--serial` and `--pty` modes are not tested on real ports.
