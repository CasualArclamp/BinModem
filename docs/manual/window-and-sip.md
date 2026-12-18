# The window, the SIP caller and the dialler

[Back to the README](../../README.md)

## The window

The window is the faceplate of a modem. It shows the lamps, the level, the
rate of the connection, and the keys that dial and answer.

Below the faceplate are:

- the terminal, with a strip that shows how far the call has got and how long
  each step took
- a transcript of every frame that the two ends sent
- the scopes

The scopes have a card that names the signal that the receiver slices, and its
margin. The card then goes down the receive chain one stage at a time. Adjacent
to the card are the constellation, an oscilloscope, a waterfall and a spectrum.
These label their own peak, noise floor and occupied band.

A recording of a call between other parties replays through the same scopes,
as far as one tap on the line permits. See [review.md](review.md).

The panel also shows what the echo canceller removes, and where on the line it
found the reflection. On a two-wire pair the echo decides everything, and
without the panel you cannot see it. A constellation full of noise looks the
same if the noise is the line or the echo of this modem.

### The DIL scope

A V.90 or V.92 call has one more scope, below the echo scope. It shows what
the DIL (digital impairment learning) found on the route. A click draws it
large.

![The DIL scope](../images/dil-scope.png)

- **Levels by interval**: one ladder for each of the six data frame
  intervals. Each line is a codeword at the level at which it arrived. A long
  green line is a codeword of the constellation. The number after `M` is the
  size of the constellation.
- **Arrived against sent**: one column for each codeword and one row for each
  interval. Blue shows a level below the level that the far end sent, and
  orange shows a level above it. Full colour is five times the spread of
  that codeword. A green mark shows a
  codeword of the constellation.
- **Spread by level**: one dot for each codeword. The line is the fit
  from which the modem calculates the noise in data mode. The caption gives
  the fit as a floor and a share of the level.

Put the mouse on a rung, a cell of the map or a dot. The scope then marks that
codeword in white in all three pictures. A readout gives the Ucode, the sent
level, the spread, and for each interval the arrived level and its distance
from the sent level in spreads.

The line above the boxes tells why the rate is not faster. An example:
`38666: 11.5 σ apart (11.2 wanted) · 40000: 9.8 σ, too close`. The first part
is the smallest distance between two levels of the rate in use, in units of
the error that the modem expects in data mode. The second part is the next
rate and its limit:

- **too close**: levels can carry the rate, but with less distance than the
  modem wants.
- **no levels carry it**: no set of levels gives the rate inside the power
  limit of the server.
- **not offered by the server**: the server does not permit the rate.
- **has room, not asked for**: the route can carry the rate, but the rate menu
  or the far end keeps a slower rate.

The boxes at the bottom give the result. Blue is information. Green is good.
Yellow decreases the rate, but the call operates. Red is bad.

| Box | Green | Yellow | Red |
|---|---|---|---|
| **NOISE**: the floor of the spread, referred to full scale | below -66 dB | -66 to -54 dB | above -54 dB |
| **INTERVALS**: the intervals in which codewords moved | none | one or two (a robbed bit) | three or more |
| **LEVELS**: the codewords that arrived off their level in all intervals (a pad or a law conversion) | none | less than a quarter | a quarter or more |
| **RATE**: the rate that the constellations carry | 44000 bit/s or more | below 44000 bit/s | 33333 bit/s or less, which V.34 also gives |

**LAW** is blue. It gives the law and the number of codewords that the DIL
read.

#### A robbed bit

![The DIL scope with a robbed bit in interval 4](../images/dil-scope-robbed.png)

A robbed bit changes the codewords of one interval. The scope shows that
interval in red:

- The ladder has a red frame and the tag `ROBBED`.
- The row of the map has a red frame and the number of codewords that moved.
- Each codeword that moved has a red line in the ladder and a red mark in the
  map. A codeword counts as moved when its level is more than five times its
  spread from the level in the other intervals. On a line with much noise,
  only the loud codewords pass that limit.

`BINMODEM_LINE_ROBBED=1` simulates a robbed bit on a direct μ-law SIP call. It
forces the last bit of one codeword in six. Use it only for tests.

The scope stays after the call ends. The next call clears it.

On a V.92 call with PCM upstream, the line gives only the distance of the rate
in use. A V.92 quick connect sends no DIL, so the scope stays empty.

### Rates by hand

Below the receive chain on the card are the rate menus. Each menu has an
"auto" item that gives the choice back to the modem.

- **PCM down** and **up**: the V.90 and V.92 rates. In V.90 data mode, a new
  rate starts a rate renegotiation (V.90 9.6).
- **V.34**: the highest V.34 data rate in each direction, 2400 to 33600
  bit/s. Our MP allows no higher rate. The far end can still select a lower
  rate. In data mode, a new rate starts a rate renegotiation (V.34 11.6).
- **symbols**: the one V.34 symbol rate for the two directions, 2400 to 3429.
  Only phase 2 sets the symbol rate. Thus in data mode a new symbol rate
  starts a retrain (V.34 11.5).
- **Retrain**: a full V.34 retrain on a call in data mode.

Before a call, a choice applies to each subsequent call. If the line probe
gives no data rate at the selected symbol rate, phase 2 selects the symbol
rate as usual.

### The terminal: send menu and character format

Hold Ctrl and right-click the terminal to open the send menu. A right click
without Ctrl goes to the far end, as before. The menu has these items:

- **Break (250 ms)** and **Hard break (3.5 s)**. On a V.42 call, the modem
  sends a V.42 BRK message (8.13) with the length. On a call without error
  control, the modem holds the line at space for the length. On Telnet, both
  send `IAC BRK`. The transcript records how the modem sent the break.
- **Control characters**: NUL to US, and DEL, with their names.
- **Telnet commands** (Telnet only): IP, AO, AYT, EC, EL and NOP.

The button after the font slider shows the character format, for example
`8N1`. Click it to open a panel with four settings:

- **Data bits**: 7 or 8. With 7, the terminal removes the eighth bit from
  received characters.
- **Stop bits**: 1 or 2.
- **Parity**: None, Even, Odd, Mark or Space. With 7 data bits, the parity
  bit goes in the eighth bit of sent characters.
- **Flow control**: None or XON/XOFF. With XON/XOFF, an XOFF (^S) from the far
  end stops what you type until an XON (^Q). The terminal does not show XON
  or XOFF.

The line carries 8 bits for each character. Thus the panel greys out the
formats that need 11 bits, for example 8E1, 8N2 and 7E2. The window keeps the
settings in `settings.txt` as `char_format` and `flow_control`.

### Dark and light

The key at the right end of the tab strip sets the theme:

- ◑ follows the Windows theme. This is the default.
- 🌙 is always dark.
- ☀ is always light.

Click the key to go to the next theme. The window keeps the choice in
`settings.txt` as `theme system`, `theme dark` or `theme light`. In the light
theme, the faceplate, the readout, the scopes and the terminal stay dark.
DialSnoop is always dark.

## The SIP caller

BinModem now has a SIP caller. It is written as all other parts are: against
RFC 3261, 3550 and 4566, with no third-party stack. Thus you can place a call
without a virtual cable and a softphone in the path.

That middle part of the path did three things that are bad for a modem:

- It resampled 48 kHz to 8 and back.
- It ran an adaptive jitter buffer that inserts approximately 20 ms of audio
  every few seconds.
- It applied gain control.

The first damages the codewords of a V.90 server, which are the actual symbols
of the far end. The second was measured: it put a V.34 receiver out of lock
for 1.3 seconds.

Without the softphone the codewords arrive as they were sent. BinModem counts
the losses that stay and does not conceal them. Thus a failed call now tells
you if it failed in the modem or in the network.

## The dialler

BinModem has its own dialler: a keypad, a number box, a Call button, and a
form for the account. The form has the SIP server, the username, the password,
and UDP or TCP. Thus you can set up a trunk without an edit to a file.

Call types `ATD` at the terminal and does not go around the terminal. Thus
only one path places a call, and you can watch it.

### DTMF

The dialler also works on a sound card line. The foot of the dialler shows
**Sound card**, and **Call** starts the modem on that line.

![The dialler with the DTMF strip](../images/dialler-dtmf.png)

The **DTMF** strip at the bottom of the dialler has three items:

- **on Call**: `ATD` sends the number as DTMF tones first, then starts the
  modem. Use it when the sound card connects to a telephone line.
- **live keys**: each keypad key sends its tones at once. This works when the
  line has no call.
- **heard**: the DTMF keys that the modem hears on the line when it has no
  call. The terminal log shows the same keys.

The tones are those of ITU-T Q.23: the keys `0` to `9`, `*`, `#` and `A` to
`D`. Each tone is 95 ms, with 95 ms of silence after it. A comma in the number
is a pause of `S8` seconds. A character from the terminal stops the tones, as
it stops a call.

A SIP line does not use **on Call**, because its number goes in the call
request. `--dialler` opens the dialler at start, and `--dtmf` sets **on
Call**.

The detector is a simple one and is not a full ITU-T Q.24 receiver. BinModem
has DTMF only: it does not make coin tones or the signal tones between
exchanges.

The SIP caller also does T.38 fax over UDPTL. During a fax call, BinModem
sends a re-INVITE to T.38 when it hears the fax tones of the far end. It also
accepts the same re-INVITE from the far end. If the far end refuses, the call
stays on G.711, where the fax modulations also work. The transcript shows
each step. [Fax](fax.md#t38) gives the detail and the limits.

The SIP caller was compiled and tested against a fake trunk. That trunk
challenges, refuses, retransmits and renegotiates. Since 2026-09-23 it also
works over a real trunk: it registers, places a call and carries the call in
mu-law. The modem works over that call. TCP was used only against the fake
trunk until now.

[Calling over SIP, with no softphone](../usage.md#calling-over-sip-with-no-softphone)
gives the procedure.
