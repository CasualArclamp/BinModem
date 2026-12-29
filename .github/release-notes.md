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

## What's new in 6.8.1

Version 6.8.1 corrects the HST caller with servers that use libv90modem.

### Connection

- The caller stopped at the link request with `NO CARRIER`. It could read only the long V.17 training at 7200.
- The caller now also reads the training of the far end, at an opening rate of 7200 or 9600.
- George P made 8 calls to a libv90modem server on one computer with this correction. All 8 calls connected at 14400.

### Uploads

- Most of the data from the caller was lost when the two ends exchanged the fast channel.
- The caller no longer cuts a data frame at an exchange, and it keeps the fast channel longer while it has data.
- It reads a training at a rate that is different from the rate that it asked for.
- It sends short data frames on the slow channel, so that acknowledgements are not late.
- In a test with a simulated server, 4096 octets go up and 2514 octets come down in about 14 s, with no loss.

The upload correction is not tested in a live call to libv90modem or to a real Courier. The upload direction still sends the V.17 training.

Thank you to George P for the report, the logs and the recordings ([issue 189](https://github.com/CasualArclamp/BinModem/issues/189)).
