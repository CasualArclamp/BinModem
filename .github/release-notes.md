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

## What's new in 6.2.5

Version 6.2.5 makes a V.ARC call on one pair of wires connect on a real sound card lead, and lets a V.ARC call train its line again.

### V.ARC: the echo canceller

Two BinModem windows on one lead (Speakers to Line In, 192 kHz) did not connect. They stayed at "exchanging tables".

- Each end now solves an exact fit of its echo at the end of its turn. The echo goes 62 dB down. It was 28 dB down.
- A receiver does not measure the far end while the far end has the line to itself.
- An end on one pair of wires stays 6 dB below its full level. Two signals at full level hit the limit of the Windows mixer.
- A receiver that cannot read the table in use goes back to the starting table after 2.5 s.

### V.ARC: retrain

- The **Retrain** button works on a V.ARC call. The call starts its line again in approximately 6 s and loses no data.
- The call does the same by itself when its echo moves (a sound underrun does this), or when no table is agreed for 25 s.
- The far end must be 6.2.5 or later to follow a retrain.

### Tests

Two ends on the Realtek lead at 192 kHz, 0 octets incorrect in each run:

- V.ARC/QAM: 1 166 000 bit/s each way, connection at 14 s. V.ARC/PCM: 976 000 bit/s. V.ARC/DMT: 1 180 000 bit/s.
- A retrain on request: full rate again after 6 s.
- 5 ms of sound output lost: the call finds the moved echo in 2.4 s, and has full rate again after 9 s (19 s for DMT).

### Not tested

- The Retrain button in the window on a live V.ARC call. The same function is tested from `varc-link`.
- A lead between two machines.

[docs/design/v-arc.md](https://github.com/CasualArclamp/BinModem/blob/main/docs/design/v-arc.md) has the detail.

The [6.2.4 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.2.4) lists the earlier changes.
