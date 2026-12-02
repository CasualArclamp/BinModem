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

## What's new in 6.2.4

Version 6.2.4 shows what the far end said it is, and the symbol rate of a V.34 call, on the mode card of the scopes tab (PR 151).

### The far end on the mode card

A modem sends no name in the handshake. The new lines come from what it does send. They show for each modulation that starts with V.8.

- **far end:** the modulations of its V.8 menu, K56flex from its V.8 bis list, the protocol and the line.
- **far JM** (or **far CM** when BinModem answers): the octets of that menu as they were on the line.
- **far maker:** the T.35 country code and the provider code of its V.8 bis non-standard block, when it sends one.
- **far guess:** who made the far end, with the reason. It is a deduction from what only one maker does: V.ARC is BinModem, x2 and HST are U.S. Robotics, the K56flex block is a Rockwell or Lucent design, and the digital half of V.90 is an access server. No line shows when nothing points at a maker.
- **far SIP:** on a SIP line, the name of the SIP software that answered (the `Server` or `User-Agent` header). This is frequently a gateway, not the modem. The transcript has the same name.

The panel of the far modem has the first four as rows too.

### V.34: the symbol rate on the mode card

The head of the mode card now shows the symbol rate of a V.34 call, for example **3200 Bd**, as it does for the other modulations. Phase 2 selects this rate for each call.

### Tests

- Live V.92 call to Netstalgia Online: far JM `C1 65 13 10 2A 47 8D`, far maker T.35 B5 provider 00 94, far guess "an access server with K56flex", far SIP nsdiald.
- Live V.34 call to a bulletin board on a telephone line: far JM `C1 45 13 10 2A 0D 07`, and the SIP name of the gateway of the carrier.

### Not tested

- The lines on an incoming call.
- The guess rules for V.ARC, HST, x2 and a K56flex caller on a live call.

The [6.2.3 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.2.3) lists the earlier changes.
