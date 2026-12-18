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

## What's new in 6.7.0

Version 6.7.0 makes the V.92 start-up with PCM upstream safer at the DIL.

### A wrong sample before the DIL

- The caller side reads a short marker (Jp') that tells where the DIL starts.
- Before this change, one wrong sample near the marker lost the DIL. The start-up then stopped, and the call started again or ended.
- The modem now keeps the frame position from an earlier Jp. It accepts the marker when some of its bits are wrong.
- A dead line is not read as the marker.

The change has a test with one wrong sample at four positions before the marker. Three local V.92 calls connect with it. It is not tested on a line of a provider.
