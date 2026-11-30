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

## What's new in 6.1.1

Version 6.1.1 corrects three V.34 faults of versions 6.0.0 and 6.1.0, and adds colour grades to the **distant modem and call** panel (PR 132).

### V.34: the modem stays in step with the line

- **Fault:** some seconds after a V.34 call connected, the window became very slow and then the call ended. The total processor load stayed low, because one thread only was at its limit.
- **Cause:** when the signal was lost, the receiver tried a resync 107 times each second. One try takes 15 ms with a far end that uses precoding. The search for the data frames near their last position also started again without end, and with the 64-state trellis code it used a third of a processor.
- **Correction:** the receiver tries a resync less frequently after the signal has been lost for 0.15 s, and one try now uses up to eight threads. The search near the last position stops after two superframes, and the full search continues alone. The trellis step of the two searches is also faster.
- **Tested** with a replay of the call that showed the fault. In data mode the modem needed up to 1.58 s for 0.5 s of audio. It now needs 0.07 to 0.30 s. A live call had no lag.

### V.34: the auxiliary channel is off unless you set `ATS75=1`

- **Fault:** a server modem did not answer our V.42 frames in three calls. It sent idle ones and then cleared the call down. Version 5.10.0 connected to the same number.
- **Cause, probable:** from 6.0.0 our MP set the auxiliary channel bit by default, for the link reports between two BinModems. The far MP had the bit off. With our bit off, the same modem answered the XID in 1.3 s in two calls, and the second call held for 2 minutes with LAPM.
- **Correction:** the default of S75 is now 0. Set `ATS75=1` on the two ends for link reports between two BinModems.

### V.34: the rate goes down when the far signal cannot be read

- **Fault:** a network echo moved and the canceller did not find it. The far signal came in at 28 dB, where 31 200 bit/s needs 33 dB, and nothing was read for 12 s.
- **Correction:** this end now examines its own reception each 2 s on all V.34 calls. When the margin stays short, it starts a rate renegotiation to a rate that the line can carry. Before, it did this only with a BinModem at the far end. `ATS76=0` sets it off.
- **Tested** with a two-end test on a line where the noise goes up by 16 dB. No live call has started this action yet.
- **Known problem:** the echo search is not changed. When a network echo moves and the canceller does not find it, the call continues at a lower rate. On the test line the rate went from 28 800 to 24 000 bit/s.

### Colour grades in the distant panel

- Each row with graded figures has an edge stripe and a dot in one colour.
- Blue is the best grade. Green, yellow and red follow.
- A row takes the colour of its worst figure. The modulations row takes the colour of its best item.
- The grades apply to V.8, V.42, V.34, V.90, V.92, Super G3 fax and V.ARC rows. A row without graded figures stays plain.
- Put the pointer on a dot to see the legend.

| Figure | Blue | Green | Yellow | Red |
|---|---|---|---|---|
| Data rate, bit/s | 31200 or more | 19200 or more | 9600 or more | less |
| V.90 and V.92 downstream, bit/s | 48000 or more | 40000 or more | 32000 or more | less |
| Symbol rate | 3429 | 3200 | 2743 to 3000 | 2400 |
| SNR, dB | 38 or more | 33 or more | 28 or more | less |
| Round trip, ms | 100 or less | 300 or less | 800 or less | more |
| Frequency offset, Hz | 0.5 or less | 2 or less | 5 or less | more |
| Far clock, ppm | 10 or less | 50 or less | 100 or less | more |
| Slips | 0 | 1 | 2 to 5 | more |

- **Tested** with unit tests for the grader and with sample rows in the window.

The [6.1.0 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.1.0) lists the earlier changes.
