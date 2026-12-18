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

## What's new in 6.6.0

Version 6.6.0 adds a DIL scope. It shows what the DIL (digital impairment learning) of a V.90 or V.92 call found on the route.

![The DIL scope with a robbed bit](https://raw.githubusercontent.com/CasualArclamp/BinModem/main/docs/images/dil-scope-robbed.png)

### The DIL scope

- The scope shows on the Scopes tab, below the echo scope. A click draws it large.
- The left part has one ladder of levels for each of the six intervals. Green rungs are the levels in use.
- The map shows the arrived level against the sent level, for each codeword and interval.
- The plot shows the spread of each codeword with the noise fit.
- Five coloured boxes give the result: law, noise, intervals, levels and rate. Green is good, yellow is a caution, red is bad, and blue is information.
- A robbed bit shows with a red frame, the tag `ROBBED` and red lines on the codewords that moved.
- The mouse on a rung, a map cell or a dot marks that codeword and gives its numbers.
- A line above the boxes tells why the rate is not faster.
- [The manual](https://github.com/CasualArclamp/BinModem/blob/main/docs/manual/window-and-sip.md#the-dil-scope) has the detail.

### V.92 start-up that stopped at the DIL

- One V.92 call with PCM upstream stopped at the DIL and ended with `NO CARRIER`.
- The caller side started a retrain there, but the answering side did not listen for the retrain tone in that stage.
- The answering side now listens from the DIL on. The two ends start again and connect about 10 seconds later.

The scope is tested on local calls between two BinModems (V.90 and V.92 with PCM upstream), and with a simulated robbed bit. It is not tested on a line with a real robbed bit, a pad or A-law. A V.92 quick connect sends no DIL, so it shows no scope.
