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

## What's new in 6.3.0

Version 6.3.0 makes V.ARC/QAM faster on a wide line, and keeps the single-carrier modes steady.

### V.ARC/QAM: the round grid on wide lines

- The trellis code and the shell mapper (a round grid, as in V.34) now work to 24.5 bits for each symbol. They stopped at 12.5 bits, thus a sound card lead used a square grid with no code.
- On a lead at 192 kHz the rate goes from 1 166 000 bit/s to 1 264 000 bit/s each way.
- The two ends must be 6.3.0 or later for V.ARC/QAM on a wide line.

### V.ARC/QAM and V.ARC/PCM: a steady receiver

- The receiver left its sample clock 0.14 parts in a million incorrect after the start. The figure then decreased by 3 dB in one minute and 1.5% of the words failed. The receiver now measures this error and removes it.
- A receiver asks for a lower table only when one word or more in 25 fails.

### V.ARC: a probe of the whole line

- The handshake is in the voice band, and a wide line had no line probe. Each end now measures the whole band for 1 s after the handshake.
- The transcript shows the result: the band that the line passes, the signal to noise, the noise, and the most that the line can carry.
- The probe runs between two sound cards when each direction is faster than 16 kHz.
- On the Realtek lead: 0 Hz to 88 kHz within 3 dB, 76 dB at its best, and a limit of 2 080 000 bit/s each way.

### V.ARC/QAM: a low-density code on a good line

- On a line good for 13 bits or more in each symbol, V.ARC/QAM now uses a low-density parity-check code of 7936 bits at rate 27/32. It replaces the trellis code and the Reed-Solomon code there.
- The code protects 4 bits of each symbol, as in 10GBASE-T. The shell mapper shapes the other bits.
- The code works 2.2 dB from the limit of the line. The trellis code works 4.5 dB from it.
- On the lead at 192 kHz the rate goes from 1 264 000 bit/s to 1 309 750 bit/s each way.

### V.ARC/QAM: the baud comes from the probe

- Each end now selects the baud that it hears best from the result of the probe, and tells the far end with its comb.
- At 192 kHz the selection is 76 800, 72 000 or 64 000 baud. The baud was always 64 000.
- On the lead at 192 kHz the selection is 76 800 baud, and the rate goes from 1 309 750 bit/s to 1 510 000 bit/s each way.

### The window: "after EC" for V.ARC

- The "after EC" switch of the waterfall, the spectrum and the line scope now works on a V.ARC call on one pair of wires. It shows the line with the echo of this end removed.

### The window: a steady signal to noise figure

- The signal to noise figure of the call card is now an average over 5 s. A change of more than 6 dB shows immediately.

### Tests

Two ends on the Realtek lead at 192 kHz for 60 s, 0 octets incorrect in each run:

- V.ARC/QAM: 1 510 000 bit/s each way at 76 800 baud, 65.9 dB steady, 7.9 million octets each way.
- V.ARC/PCM: 976 000 bit/s. V.ARC/DMT: 1 180 000 bit/s. No word failed.
- A retrain on request and 5 ms of lost sound output with QAM: full rate again each time.

### Not tested

- The scopes of the window with the wide coded grid and with the low-density code.
- A lead between two machines.
- The selection of the baud on a different sound card.

[docs/design/v-arc.md](https://github.com/CasualArclamp/BinModem/blob/main/docs/design/v-arc.md) has the detail.

The [6.2.5 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.2.5) lists the earlier changes.
