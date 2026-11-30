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

## What's new in 6.1.2

Version 6.1.2 corrects the V.34 echo canceller on a SIP trunk where the echo of this end moves (PR 133).

### V.34: the echo is found in training when it is past the round trip

- **Fault:** on four calls of five, the status showed "reflection not found". No far echo was cancelled, and phase 4 trained to 28 dB where a cancelled call gets 33 dB.
- **Cause:** the reflection was up to 40 ms further back than the round trip that phase 2 measured. The finder searched only to 4 ms past the round trip. With a round trip of more than 1 s, the finder also started before the echo of our TRN was back.
- **Correction:** on a network line the finder searches to 100 ms past the round trip, and it starts when the echo is back. Our TRN of phase 3 can now be 3 s long, where the limit was 2 s.
- **Tested** with replays of four failed calls: the reflection is found in three, and the fourth stopped in phase 3. Two live calls after the correction found the reflection, with 13.7 and 14.0 dB removed.

### V.34: a weak echo that moved is found again in data mode

- **Fault:** when the far modem asks for a lower transmit level, our echo is weaker. After the echo moved, a search over one second did not find it, and the far signal stayed at 28 dB.
- **Correction:** with a weak echo the search continues to four seconds, and it compares the new position with the old position. It takes a shift near whole packets as whole packets. It stops during a rate renegotiation and a retrain, where the repeated MP sequences gave wrong shifts.
- **Tested** with three new tests on a line model and with replays: the 10 ms moves of two live calls are found after 3 to 5 s. Calls with a strong echo give the same jumps as before, in 0.6 s.

### Other changes

- `BINMODEM_RTP_TRACE=<file>` writes the RTP trace to a file. New lines show each packet of ours that leaves early or late, each far packet that comes late, and each step in the far timestamps.
- The build number in the title bar now follows each commit. It showed an old commit when only another crate changed.

### Known problem

On a path with jitter, the delay of our send direction changes in steps of 10 ms to 90 ms during a call. The echo moves with each step. The canceller needs 0.6 s or more to follow a step, so the rate can go down, or the call can retrain. On the test line, far packets came up to 85 ms late.

The [6.1.1 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.1.1) lists the earlier changes.
