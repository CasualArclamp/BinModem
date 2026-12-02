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

## What's new in 6.2.3

Version 6.2.3 makes a SIP link through a small V.42 window faster, and it keeps the V.92 scope still (PR 149 and PR 150).

### SIP: 100 ms of received audio, not 300 ms

- **Before:** BinModem held 300 ms of received audio before the modem heard it. This delay is part of the round trip, and the round trip sets the pace of a link through a small V.42 window.
- **Now:** BinModem holds 100 ms.
- **Old depth:** set `BINMODEM_SIP_JITTER=15` for 300 ms on a route where packets come late.

Live V.92 calls to Netstalgia Online with V.42, one https download on each call:

| Audio held | Octets/s |
|---|---|
| 60 ms | 2540 |
| 100 ms | 3003 |
| 160 ms | 2744 |
| 300 ms | 2100 to 2333 |

The stop and start of the link stays, because the far end sends 15 frames of 128 octets and then waits. The **no error control** tick in the network window removes it.

### V.92 scope: a steady scale

- **Fault:** the picture of the PCM pairs changed size several times a second. The scope drew the points against a held peak that fell by half in 0.9 s, and a data constellation sends its loudest level only now and then.
- **Correction:** the scale is the loudest level of the constellation on the line. Before there is a constellation, and on a V.92 server, it is the loudest symbol of the last two to four seconds.
- On a live call the scale moved between 2.26 and 2.40 each second before. Now it stays at one value.

### Other changes

- The file that `BINMODEM_TCP_TRACE` names has a line `rx N` for each group of octets from the line.

### Not tested

- The 100 ms depth on routes other than the route to Netstalgia Online.
- The scope of a V.92 server on a live call.

The [6.2.2 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.2.2) lists the earlier changes.
