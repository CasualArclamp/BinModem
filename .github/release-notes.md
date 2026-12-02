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

## What's new in 6.2.2

Version 6.2.2 shows when error control holds a PPP link below the line rate, and it gives a tick to call with no error control (PR 144 and PR 145).

### A link that is slower than the line

- **Cause:** V.42 lets the far end send a set number of frames, then the far end waits one round trip for the acknowledgement. The default is 15 frames of 128 octets. On a call that goes as packets, the round trip can be 0.8 s. Then 1920 octets cross in each 0.8 s, at any modem rate.
- **Two BinModems** agree 63 frames of 256 octets, and the link between them fills the line. A far end that answers with the defaults keeps the defaults.
- **Report:** the panel of the far modem has a new row, **most carried**, for example *36 % of the line: 2526 octets/s*. The transcript says the limit when a PPP link starts. The network window shows the share in red.

### No error control for a PPP call

- The network window has a new tick, **no error control**. It applies to the next call and to each call after it.
- The tick is the same setting as **V.42** in the mode box and as `AT+ES`. BinModem keeps it between runs.
- Without error control, the modem does not correct line errors and does not compress. PPP and TCP repair the data. Remove the tick before you call a bulletin board.

### Tests

Live calls to Netstalgia Online over SIP at 56000 bit/s, one https download on each call:

| Call | Octets/s |
|---|---|
| V.42, 15 frames of 128 octets | 1939 to 2333 |
| No error control | 3964 to 5100 |

### Other changes

- `BINMODEM_TCP_TRACE=<file>` writes each TCP segment that crosses the link to a file.
- A new script step, `@network`, opens the network window.

The [6.2.1 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.2.1) lists the earlier changes.
