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

## What's new in 6.2.0

Version 6.2.0 adds K56flex, V.32terbo and V.34 rate menus, and shows more V.34 fields in the distant panel.

### K56flex as a server and as a client, experimental (PR 138)

![BinModem as a K56flex client at 54000 bit/s](https://raw.githubusercontent.com/CasualArclamp/BinModem/main/docs/images/releases/v6.2.0/k56flex.png)

- **Server:** set `ATS71=1` with `AT+MS=V90` or `V92` on a mu-law line, or tick **K56flex** beside **x2** in the window. It is off by default. The server sends 32000 to 56000 bit/s down and V.34 up.
- **Client:** select the **K56flex** mode in the window (`AT+MS=K56`), or set `ATS71=8` with `AT+MS=V34`, `V90` or `V92`.
- **Tested:** live over SIP to Netstalgia Online, `CONNECT 54000/K56flex/LAPMV44`. A recording of a call to Netstalgia decodes 29806 frames at 56000 bit/s with no bad frames.
- **Not done in the client:** pad and robbed-bit measurement, renegotiation and retrain.
- With K56flex alone on offer, the server answer tone comes about 2 s later for a caller without V.8 bis.

### V.32terbo: 16 800 and 19 200 bit/s (PR 139)

![BinModem on a V.32terbo call at 19 200 bit/s on 512 points](https://raw.githubusercontent.com/CasualArclamp/BinModem/main/docs/images/releases/v6.2.0/v32terbo.png)

- Select it with `AT+MS=V32T`, or select **V.32terbo** in the mode box of the window.
- A V.32bis far end connects at 14 400.
- **Tested** against D-Modem over SIP: 9 of 11 calls connected at 19 200 with V.42. The 2 failures came from late packets in D-Modem's jitter buffer.
- **Not tested** against a real V.32terbo modem.
- The call card now names the 256-point and 512-point signals "256TCM" and "512TCM". It showed "4PSK".
- The trellis tables come from D-Modem (AGPL-3.0-only). The credit is in the README and in `docs/design/v32terbo.md`.

### V.34 rate menus in the window (PR 140)

![BinModem on a V.34 call at 33 600: the V.34 row is below the call card](https://raw.githubusercontent.com/CasualArclamp/BinModem/main/docs/images/releases/v6.2.0/v34.png)

The call card has a new **V.34** row:

- **V.34**: the highest data rate, 2400 to 33600 bit/s. In data mode, a choice starts a rate renegotiation.
- **symbols**: the symbol rate for the two directions, 2400 to 3429. In data mode, a choice starts a retrain.
- **Retrain** moves to this row.

These menus are not tested on a live call.

### Distant panel: more V.34 fields (PRs 136 and 137)

- New rows: **V.34 far INFO0**, **V.34 far INFO1**, **V.34 our INFO1**, **V.34 auxiliary** and **V.34 power**. Each row has a grade dot.
- The direction rows give the power reduction that each INFO1 asked for.
- The MP rows give the auxiliary bit and the precoding coefficients that are not zero.
- The distant panel scrolls when its rows are taller than the window.

The [6.1.2 release](https://github.com/CasualArclamp/BinModem/releases/tag/v6.1.2) lists the earlier changes.
