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

## What's new in 6.2.1

Version 6.2.1 gives the K56flex client rate changes and retrains, and it asks for 56000 bit/s where the line allows it (PR 141).

### K56flex client: renegotiation and retrain

- **Renegotiation:** the client starts a rate change, and it follows a rate change that the server starts.
- **Retrain:** the client starts a retrain, and it follows a retrain that the server starts. After three retrains in a row, the call ends.
- **In data mode** the client measures the noise for each mu-law chord each half second:
  - Symbol errors above 1e-3 at the rate in use: the rate goes down.
  - A faster rate with symbol errors below 1e-5: the rate goes up to that rate.
  - Symbol errors above 1e-2: the client starts a retrain.
- The retrain command of the modem and the retrain count now reach the K56flex client.
- **Test switches:** `K56_TEST_RENEG=<s>:<index>` and `K56_TEST_RETRAIN=<s>`.

### K56flex client: 56000 bit/s where the line allows it

- **Before:** the client asked for 54000 bit/s on a line with 60 dB.
- **Now:** the client asks for the fastest rate with expected symbol errors below 1e-5. On a line with 60 dB, that rate is 56000.

### V.34: no overflow on a sample far off the grid

- **Fault:** a debug build stopped with an integer overflow in the V.34 slicer, when the receiver heard a signal that it was not trained on. A release build continued with a wrong point.
- **Correction:** the slicer limits the value before it becomes an integer.

### Tests

- Full calls against the BinModem server on a simulated line: the renegotiation of the client, the renegotiation of the server, the retrain of the client, and noise that increases. The data is correct in the two directions after each.
- Live to Netstalgia Online over SIP: `CONNECT 56000/K56flex/LAPMV44`, a renegotiation to 44000, then the steps up of the client.

### Known problem

On Netstalgia Online, 4 of 6 retrains came back to data at 56000. One failure was in V.34 phase 2. One failure was in phase 4, with no MP from the server. The cause is not known.

The [6.2.0 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.2.0) lists the earlier changes.
