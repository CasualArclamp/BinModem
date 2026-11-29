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

## What's new in 6.0.0

Version 6 adds nine modes and features. Many of them have not met real equipment yet. Each section below says what was tested.

### V.34: all the data mode options (PR 119, PR 120)

- MP now asks the far end for the 64-state trellis code, non-linear encoding and expanded shaping.
- INFO0 now says that BinModem can reduce its power. INFO1 asks the far end for a reduction when the line probe shows that the far signal is too loud.
- Each MP is now a Type 1 MP with precoding coefficients. The receiver calculates them from its own decision errors. On a line that falls away above 2900 Hz, the decoder sees 1.6 dB to 2.6 dB less noise.
- The 200 bit/s auxiliary channel works.
- **Tested** in loops of two BinModem ends, with each option on and off. Two real-call captures replay with the same result as before. No real modem has received these requests yet.

### V.34: link reports between two BinModems (PR 126)

- Two BinModems send each other a link report every 2 s on the auxiliary channel. The report has the SNR in three bands, the margin, the level, clipping, echo loss, clock drift and error counts.
- The call card shows a **Link reports** row with the figures of both ends.
- Each end changes the rate and its transmit level from the far report, with no retrain. `ATS76=0` turns the automatic actions off.
- With a far end that is not BinModem, nothing changes.

### V.34: a moving echo (PR 118, PR 128)

- The network echo search no longer jumps to a whole packet when a better shift is elsewhere.
- The canceller learns the drift rate of a moving echo from the TRN of this end, so a start-up through a moving echo now completes.

### V.92: modem-on-hold (PR 121)

- The RT tone, the MH sequences and the hold transaction of V.92 9.10.
- The `+PMH`, `+PMHT`, `+PMHR` and `+PMHF` commands. `ATO` brings back a held call.
- **Tested** between two BinModems only.

### New modulations (PR 122, PR 125, PR 124)

- **V.33**: 14 400 and 12 000 on a four-wire leased circuit. `BINMODEM_LINE_IN` and `BINMODEM_LINE_OUT` put each direction on one channel of a stereo jack.
- **V.23**: 1200/75 and 600/75 in both directions, and 1200 half duplex.
- **V.26**, **V.26 bis** and **V.26 ter** (2400 and 1200, with the echo canceller of V.32).
- **V.91**: PCM in both directions on a digital path.
- **x2 client**: BinModem now dials an x2 server. Set bit 1 of S70.
- V.32terbo and K56flex are not there. No reliable public document gives their signals. See `docs/design/`.

### MNP and HST (PR 123)

- MNP classes 2 to 4, as the alternative procedure of V.42, on V.22, V.22bis, V.32, V.32bis and V.34. MNP class 5 compression on top. LAPM stays the default.
- New commands: `\N`, `&Q`, `%C` and `+MNP`.
- HST now has 16 800, MNP 5 and the USR short frames.

### T.38 fax on a SIP line (PR 127)

- A fax call changes from audio to T.38 with a re-INVITE when it hears fax tones. If the far end refuses, the fax continues as audio.
- UDPTL with redundancy or FEC. `t38` and `t38_ec` in `sip.txt` set it.
- **Tested** between two BinModem ends only. It has not met a real T.38 gateway or ATA.
