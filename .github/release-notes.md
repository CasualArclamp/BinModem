Download `binmodem.exe` and run it; `dialsnoop.exe` beside it is the call reader on its own. There is nothing to install, and no Visual C++ redistributable is needed because the C runtime is linked in.

```
binmodem.exe                  a modem on a real line
binmodem.exe --devices        what audio this machine has
binmodem.exe --telnet         a board over a socket
binmodem.exe --capture        replay the golden capture
binmodem.exe --review         read a recording of a call
dialsnoop.exe                 the same reader, as a program of its own
```

[docs/usage.md](https://github.com/CasualArclamp/BinModem/blob/main/docs/usage.md) has the setup.

## What's new in 6.4.0

Version 6.4.0 adds DTMF to the dialler, for a line on a sound card.

![The dialler with the DTMF strip](https://raw.githubusercontent.com/CasualArclamp/BinModem/main/docs/images/dialler-dtmf.png)

### DTMF

- The dialler has a DTMF strip at the bottom. It applies to a sound card line only. On a SIP line the number goes in the INVITE.
- **on Call** sends the number as DTMF tones before the modem starts the call. A comma in the number is a pause of S8 seconds.
- **live keys** sends one tone for each key that you press on the keypad, while the modem is on hook.
- **heard** shows the DTMF keys that the modem hears on the line while it is on hook. **clear** empties the list.
- The keys are 0 to 9, `*`, `#` and A to D (ITU-T Q.23). Each tone is 95 ms, with a gap of 95 ms.
- `--dialler` opens the dialler at the start. `--dtmf` sets **on Call**.
- The manual has the detail: [DTMF](https://github.com/CasualArclamp/BinModem/blob/main/docs/manual/window-and-sip.md#dtmf).
- This change is tested between two sound cards. It is not tested on a real telephone line.
