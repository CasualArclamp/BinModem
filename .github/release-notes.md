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

## What's new in 6.1.0

Version 6.1 fixes three faults that the filming of the 6.0 video found, and adds x2 as a mode of its own (PR 130).

### V.26 ter over a SIP line

- The calling end now finds the zeros of the answering end after the 25 ms gap.
- The calling end trains its echo canceller only after those zeros stop. Over SIP the round trip is about 700 ms.
- V.42 waits one round trip longer before it stops.
- **Tested** with two BinModems over SIP: 3 of 3 calls connect at 2400 with V.42 and compression.

### V.92 quick connect with no error control

- After a quick connect, the server now waits for E1u before it reads the upstream. Before, every upstream frame arrived damaged, and V.42 stopped.
- **Tested** with two BinModems over SIP: 3 of 3 quick-connect calls have V.42 and V.44, with text in both directions.

### T.38 when the window offers V.34

- A fax call that offers V.34 now accepts T.38 when the far end asks for it, until V.34 starts. It still does not ask for T.38 itself.

### x2 as a mode

- `AT+MS=X2` selects x2 only. You do not set S70.
- A calling end dials as an x2 client, and an answering end serves x2. A far end without x2 gets V.34.
- The mode list of the window has **x2** below V.90. S70 works as before.

### Symbol plots

- V.34: when the far end precodes, the plot was a cloud at any signal quality. It now shows each decided point with the error of its symbol.
- x2: the plot of the calling end was empty in data mode. It now shows the PCM samples in pairs, and the correct number of levels.

- T.38: a fax on T.38 has no line signal, so the plot is empty. The call card and the plot now say that the fax is on T.38.

### Also tested

- V.92 with PCM upstream against Netstalgia on its SIP line: 56 000 down, 42 666 up, V.42 and V.44.

The [6.0.0 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.0.0) lists the earlier changes.
