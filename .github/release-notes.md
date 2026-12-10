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

## What's new in 6.4.2

Version 6.4.2 corrects a colour fax page that arrived damaged from a real fax machine in error correction mode (ECM).

### Fax ECM

- A machine can send a block of 256 frames, get a PPR, and then count only the frames that it sent again in the next PPS.
- Before this change, BinModem took that small count as the length of the block and dropped the other frames. The page had a missing band and text in the wrong position.
- The length of a block is now the count in its first PPS. A PPS after a PPR cannot make the block shorter.
- A recording of the live call gave 1792 lines before the change. It gives all 2304 lines now.

### Fax page view

- The page view now shows the lines after a lost ECM frame while the page waits for the frame.
- The view replaces those lines when the frame arrives again. The saved page uses complete data only.
- JPEG and T.4 pages show all the lines after the gap. MMR and JBIG pages can stop near the gap.

### V.8 in the fax panel

- The left panel of a fax call has the rows **V.8**, **V.8 offered** and **V.8 agreed**.
- They show the steps (ANSam, CM, JM, CJ), the menu of the far end and the menu that the two ends share.

These changes have tests and a replay of the recording. They are not tested on a live call.
