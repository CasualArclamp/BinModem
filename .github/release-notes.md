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

## What's new in 5.10.0

### V.32: the caller waits for AC before AA (PR 114)

- A plain V.32 caller started AA over the answer tone of NIST's time service. NIST does not reverse to that AA, and it hung up after 30 s.
- Each calling V.32 modem now waits for AC before it sends AA. If the tone stops and nothing follows, it sends AA after 2 s of quiet.
- **Tested** live to NIST: V.32 trained at 9600 with V.42bis, and V.32bis trained at 14 400.

### Echo canceller on a SIP trunk (PR 114, PR 115)

- The search for a network echo now goes 100 ms past the measured round trip. Before, a round trip a few ms short could put the echo outside the search.
- On a live call to NIST, the far echo moved in steps of whole 10 ms packets during data. The canceller then put back the echo at the wrong place, and the call retrained.
- A second search now finds an echo that moves, in 0.5 s to 0.7 s. V.32 and V.34 both use it.
- In data, the call card shows "took out X dB in training · now Y dB".
- **Tested** on two live recordings from NIST and on new simulated tests. The new search is not yet tried on a live call.
