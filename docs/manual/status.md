# What works

[Back to the README](../../README.md)

This page gives the status of the modem modulations and the full table of
functions. The other pages of the manual are in the
[README](../../README.md#manual).

## Real calls

BinModem places and answers real calls. Every modulation in the
[table of functions](#functions) has connected to real modems and to the
servers of providers over a VoIP trunk. The range is from Bell 103 to V.90.

Full interactive sessions on public dial-up gateways have crossed it with V.42
error control and V.42bis compression. Each byte was correct, the ANSI
included.

Some far ends answer no XID and announce compression in band. BinModem follows
that too. A test vector keeps 1957 octets of the screen of one board.

No far end answered an XID in any of twelve recorded calls. A replay of those
calls through the whole modem showed the cause:

- Our XID broke four rules of the Recommendation at the same time.
- The worst error put a length before the V.44 offer, where 12.2.1.3 says
  there is none.
- Thus no far end could read the offer.
- BinModem also could not read a conformant answer to the offer.

All four errors are fixed.

## V.32bis

V.32bis operates up to 14 400. One trellis code serves 7200, 9600, 12 000 and
14 400. Figure 1/V.32bis shows the code one time, with four parallel lines.
Each line has a label with the rates that it exists for.

Only the number of
bits that go through without a change is different, from one to four. The
redundant bit gives nine decibels at each rate. That is why 14 400 fits in the
same channel as 4800.

## V.32terbo

V.32terbo adds 16 800 and 19 200 to V.32bis. Set `AT+MS=V32T`, or select
V.32terbo in the mode box. It uses the trellis code of V.32bis on 256 and 512
points, with a non-linear encoder. The tables are from D-Modem. A V.32bis far
end gets 14 400. [V.32terbo](../design/v32terbo.md) gives the detail and the
tests against D-Modem.

## V.33

V.33 operates at 14 400 and 12 000 on a four-wire leased circuit. Set
`AT+MS=V33` at both ends, or select V.33 in the mode box. Then `ATD` or `ATA`
puts each end on the line. There is no dialling and no answer tone. An end
with a ceiling under 14 400 runs at 12 000, and the other end comes down to
it.

V.33 uses the symbols, the trellis code and the training of V.17. Only
segment 3 of the training is different: it carries the rate signal. Each end
sends all the time, and each end sends a new synchronizing signal when
clause 9 says so.

V.33 has no echo canceller. Each direction needs its own path: two virtual
cables, two sound cards, or one channel of a stereo jack for each direction
(`BINMODEM_LINE_OUT` and `BINMODEM_LINE_IN`).

Two BinModems on a pair of virtual cables connect at each rate. They carry
data both ways with no incorrect octet at 28 dB of noise at 14 400 and 25 dB
at 12 000. The modem tests run V.42 over the line. The datapump tests carry
the bits with nothing over them. A retrain from either end connects both
ends again. V.33 has not met a real V.33 modem or a real leased circuit. The
multiplexer of clause 10 is not done. See
[docs/design/v33.md](../design/v33.md).

## V.34

V.34 works on real calls. Through a VoIP trunk to real modems it has connected
at 28 800 to 33 600. It carried login banners and PPP without an error.

This table gives the state of each item. The last column says what a call to
a real modem has shown (2026-11-30, a server modem through a SIP trunk).

| Item | State | Shown with a real modem |
|---|---|---|
| Symbol rates 2400 to 3429, data rates 2400 to 33 600 bit/s | Done | 3429 symbols/s, 16 800 to 33 600 bit/s |
| Constellations to 1664 points | Done | Yes |
| Rate renegotiation from each end, retrain, cleardown | Done | Yes |
| Trellis code with 16, 32 and 64 states | Done, in both directions | 64 states, in both directions |
| Non-linear encoding and expanded shaping | Done, in both directions | Yes, in both directions |
| Precoding | Done, in both directions | Only with coefficients of zero |
| Power reduction | Done, in both directions | Our transmitter applied 1 dB and 10 dB |
| Auxiliary channel, 200 bit/s | Done; off unless `ATS75=1` | No |
| Modem control of Annex A | Not done | - |
| Far echo on a SIP trunk, round trip to 1.2 s | Done | 13 to 14 dB removed in training |
| Echo that moves in data mode | Followed in 0.6 s (strong echo), 3 to 5 s (weak echo) | Yes |
| Rate down when reception is poor | Done, on all calls; `ATS76=0` sets it off | Not yet started by a live call |
| Rate up again | Only between two BinModems, with link reports | - |

The recordings of those calls replay through the modem and give the same
banners. In the replays the modem answers the rate renegotiation of the far
end. It also follows the slips of the jitter buffer. It does both in the
start-up and after the connection.

Phase 2 reads the probe of the far end for 300 ms, not the full 500 that V.34
permits. A real modem needed the difference to hear our reply. Without the
difference that modem stalled three times in sequence.

In data mode, the receiver decodes all three trellis codes (16, 32 and 64
states). It also decodes non-linear encoding and expanded shaping. Each MP
asks the far transmitter for these items:

- The 64-state trellis code. It gives approximately 1 dB more coding gain
  than the 16-state code.
- Non-linear encoding, at 28 800 and higher.
- Expanded shaping, when the far end has the 1664-point constellation. If
  the far end does not have it, expanded shaping only where it fits.

To force a different request, set these environment variables before the
call:

- `BINMODEM_V34_TRELLIS`: `16`, `32` or `64`.
- `BINMODEM_V34_NONLINEAR`: `0` or `1`.
- `BINMODEM_V34_EXPANDED`: `0` or `1`.

INFO0 tells the far end that our transmitter can reduce its power. The probe
result sets the reduction that INFO1c and INFO1a ask for. If the far signal
is louder than our own transmit level, we ask for a reduction of the
difference. The request is never more than the signal-to-noise margin above
the projected data rate. Our transmitter applies the reduction that the far
end asks for, from phase 3.

Each MP is a Type 1 MP with precoding coefficients. The receiver measures
the noise that its equaliser leaves during phase 4 TRN. It then calculates
the three coefficients that make this noise white. The far transmitter
precodes with these coefficients. The trellis decoder then gets white noise
of lower power, and no decision goes back into the signal. If the gain is
less than 0.5 dB, the coefficients are zero. The receive rate in the MP
includes the gain.

On a test line that falls away above 2900 Hz, precoding removes 1.6 dB to
2.6 dB of noise at the decoder. Each direction then connects one or two rate
steps higher. To send Type 0 MPs with no coefficients, set
`BINMODEM_V34_PRECODING=0`.

The 200 bit/s auxiliary channel (V.34 8.3) works. Each data frame carries W
auxiliary bits in the place of I1 of the first group, as AMP gives. The
auxiliary bits are not scrambled. Our MP enables the channel only with
`ATS75=1`: the default is off, because one server modem did not answer V.42
with the bit on. The channel is on only when the MPs of both ends enable it. The
modem control of V.34 Annex A is not done.

Two BinModems use the channel for link reports. Each end tells the other end
its SNR, margin, best rate, received level, clipped samples, echo loss, clock
drift and error counts. The call card shows the figures of both ends. Each
end also changes its own receive rate and transmit level from the figures,
before a retrain is necessary. To stop these changes, set `ATS76=0`. The
channel also carries side channel bytes for the modem layer
(`send_v34_auxiliary` and `take_v34_auxiliary`). See
[docs/design/v34-link-reports.md](../design/v34-link-reports.md).

Two of these modems connect with each trellis code, with non-linear encoding
on and off, with expanded shaping, with precoding on and off, and with the
auxiliary channel on and off. The data is correct in both directions.

A real modem has done these items with us (2026-11-30):

- It sent with the 64-state code, non-linear encoding and expanded shaping,
  as our MP asked. Our receiver read the data at 33 dB.
- It asked us for the same three items, and it read our data.
- It asked us for a power reduction of 1 dB on one call and 10 dB on
  another, and our transmitter applied it.

A real modem has not yet done these items with us:

- Precoding with coefficients that are not zero. On the test line our
  receiver found less than 0.5 dB of gain, so our MP sent zero. The far MP
  also sent zero.
- The auxiliary channel. One server modem did not answer V.42 when only our
  MP had the bit on, so the default is now off.

Two BinModems in a loop test exchange link reports. When the noise increases,
the rate goes down before a retrain, and it goes up again later. When the far
end receives too loud, the transmit level goes down. The data stays correct.

V.34 has an echo canceller for one pair of wires. Two of these modems on one
shared virtual cable, with an echo 182 ms away, connect at 33 600. Phase 2
can still fail on that cable. See
[docs/design/v34-echo.md](../design/v34-echo.md).

On a SIP trunk the echo of this end comes back from the far hybrid, a round
trip later. The canceller finds that reflection in the TRN of phase 3. It
searches to 100 ms past the round trip that phase 2 measured, because the
reflection was 40 ms past it on one call.

That echo can move in data mode, in steps of 10 ms to 90 ms. The far signal
does not move with it: a shift of the canceller alone brought a replay back
to 33 dB with no slip. So the delay changes in our send direction, most
probably in a jitter buffer that receives our packets. The canceller
searches for the new position:

- With a strong echo it finds the position in approximately 0.6 s.
- With a weak echo it searches for up to four seconds, and finds the
  position in 3 to 5 s. The echo is weak when the far modem asks for a large
  power reduction.
- It does not search during a rate renegotiation or a retrain.

Known problem: on a path with jitter the echo can step each second. The
canceller cannot follow that. The rate then goes down, or the call retrains.
`BINMODEM_RTP_TRACE=<file>` writes the times of late packets to a file, to
show if a path has this jitter.

## V.90

V.90 works in both directions.

The analogue modem is the half that dials a provider. It reads the start-up of
a real server as the Recommendation writes it: CM and JM, INFO0d and INFO1d,
Ja, TRN1d, Jd and the DIL. It connects in PCM to the real servers of providers
over the VoIP trunk.

The digital modem is the half that a provider operates. It answers too, so two
BinModems connect at full PCM rates over a virtual cable.

The tests use a simulated G.711 network with these impairments:

- A-law and μ-law
- a robbed bit
- a pad
- noise
- a round trip of one second
- a sound card with an error of 120 ppm
- a jitter buffer that slips every few seconds
- the gain control of a softphone

Against that network, BinModem does these things:

- It connects at 52 000 to 56 000.
- It renegotiates and retrains from each end.
- It detects a far end that has hung up.
- It falls back to V.34 on a route that would carry less as PCM.

A codec or a VoIP path can cut the top of the band. Then the analogue modem
asks for spectral shaping, as a real modem does. The server then sends almost
nothing where the cut is.

## V.92 modem-on-hold

Two BinModems can put a V.92 call on hold and bring it back (V.92 8.9 and
9.10). The commands are those of V.250 6.8:

- `AT+PMHT=<n>` sets the answer to a hold request from the far end. 0
  refuses. 1 to 13 grant the hold time of Table 33/V.92, from 10 s to no
  limit. The default is 0.
- `AT+PMH=1` disables hold. A request from the far end then gets a refusal.
- `AT+PMHR` asks the far end for a hold. The modem gives `+PMHR: <n>` with the
  granted code, or `+PMHR: 0` for a refusal.
- `ATO` brings the call back. The modem retrains, and the V.42 link continues
  with no second `CONNECT` at the far end.
- `AT+PMHF` gives `OK` on hold and `ERROR` at other times.

During the hold, the modem that asked sends nothing. The held modem sends
ANSam. When the hold time ends, both modems hang up with `NO CARRIER`.

After a refusal, the call comes back by fast reconnect (MHfrr) and a retrain.
Text that a terminal types during the hold arrives after the return.

Tests with two modems on a virtual cable show all of this. The data is
correct byte for byte before and after the hold, in both directions.

These items are not verified against a real V.92 modem:

- The bit order of the MH sequences. It comes from clause 8 of V.92, and no
  recording has an MH sequence in it.
- The return from hold. BinModem returns with a retrain. V.92 9.10.2.1 tells
  the held modem to wait for QC or CM (Phase 1). Thus a real modem that
  returns with Phase 1 gets no answer.

These items are not done:

- Hold on a V.92 call that runs in V.90 mode or V.34.
- A cleardown on `ATH` during a hold. The held modem waits for its hold time.
- A hook flash. A sound card has no hook.

## V.23 and the V.26 family

These modulations are new in this release. Two BinModem ends connect in each
mode and each direction. The bytes arrive without an error, also with line
noise. No test was made against a real V.23 or V.26 modem, or against a
Minitel.

V.23 operates in two ways:

- `V23C` (constant carrier): one end sends the 1200 bit/s forward channel and
  the other end sends the 75 bit/s backward channel. By default the end that
  calls receives 1200 and sends 75, as a Prestel or Minitel terminal does. The
  receive rates of `AT+MS` turn the direction round, as V.250 6.4.1 tells.
  A ceiling below 1200 gives mode 1, which is 600 bit/s.
- `V23S` (switched carrier): the forward channel in both directions, one end
  at a time. The two ends take turns, as Bell 202 ends do.

The V.26 family uses four-phase DPSK at 1200 baud on 1800 Hz:

- `V26` and `V26ALTB`: V.26 at 2400 bit/s, alternative A or B, in both
  directions at the same time. V.26 is a modem for four wires. It has no echo
  canceller, so it needs a line without echo.
- `V26B`: V.26 bis at 2400 or 1200 bit/s, half duplex. The two ends take
  turns.
- `V26T`: V.26 ter at 2400 or 1200 bit/s, in both directions on two wires.
  Each end cancels its own echo with the canceller of V.32 and V.34. The
  operating sequence of 6.3 selects the rate and trains the cancellers.
  Over a SIP line the round trip is about 700 ms. The calling end trains its
  canceller only after the zeros of the answering end stop, and V.42 waits
  one round trip longer. Two BinModems connect over SIP with V.42.

The receiver of the V.26 family has no training sequence. Its equaliser
starts blind and then follows its decisions. It accepts a carrier 7 Hz off,
as the three Recommendations require.

Automode knows the new modulations:

- A calling modem that hears 1300 Hz after the answer tone becomes a V.23
  terminal.
- An answering modem offers V.23 and then V.26 ter after its other offers.
- A calling modem does not recognise a V.26 ter answer. Set `AT+MS=V26T` to
  call one.

The margins in a simulation of two wires, with the far end 20 dB down and
the echo 12 dB down:

| Mode | 16 kHz | 8 kHz |
|---|---|---|
| V.23, both ways | correct at 12 dB SNR | correct at 20 dB SNR; one or two characters in 300 lost at 15 dB |
| V.26 bis | correct at 12 dB SNR | correct at 12 dB SNR |
| V.26 ter | correct at 12 dB SNR | correct at 15 dB SNR |

These items are not done:

- The 75 bit/s backward channel of V.23 in the half-duplex mode, and the
  backward channels of V.26 and V.26 bis.
- The half-duplex mode of V.26 ter (clause 7) and its test loops (clause 8).
- Error control on the half-duplex modes. A half-duplex call has no V.42, as
  a Bell 202 call has none.
- The V.26 ter canceller adapts only while the far end is silent. 6.3 asks
  for adaptation in data mode too.
- Caller ID. V.23 mode 2 is the modulation of many caller ID systems, but
  BinModem has no caller ID function to attach the receiver to.

V.250 Table 13 has the names `V23C`, `V23S` and `V26B`. It has no names for
V.26 and V.26 ter. `V26`, `V26ALTB` and `V26T` are our own names.

## x2 client

BinModem dials a U.S. Robotics x2 server with `AT+MS=X2` or `ATS70=2`. See
[x2.md](x2.md). The tests connect it to the BinModem x2 server over the
simulated G.711 network. It has not met a real x2 server.

## V.91

V.91 is the ITU-T PCM modem for a digital path at both ends. Both ends send
G.711 codewords, and no codec is between them. Use `AT+MS=V91` at both ends.
Over a sound card, the digital path is a G.711 SIP call.

BinModem does these parts of V.91:

- V.8 with the V.91 bit of the PCM category (Table 5/V.8)
- Ez, INFO and INFO' (Table 6), J, PHIL, Eu and Em
- the default DIL (Table 5) and a DIL that a modem asks for in J
- the choice of constellations from the DIL, robbed bits included
- CP and CP' (Table 4), Es and B1
- data from 28 000 to 62 666 with the encoder of V.90 (S = 6, Sr = 0)
- transparent mode at 64 000 when the DIL shows an unrestricted channel
- the control channel (Table 3), retrain and cleardown

Two BinModems connect over G.711 at 62 666 and carry V.42 text. The SIP line
of BinModem changes mu-law's negative zero to positive zero. Thus the channel
is not unrestricted, and transparent mode is not granted. On a channel that
keeps every octet, the tests connect in transparent mode at 64 000.

These parts are not done:

- The escape to V.34 of 8.3. A V.91 start-up that fails ends the call.
- A test against a real V.91 modem. BinModem has met only itself.

## K56flex

BinModem serves K56flex as an experimental option (`ATS71=1`), off by
default. Calls over SIP with D-Modem's K56flex client connect at 56000 down
and 31200 up, through renegotiations and retrains of the client. No real
Rockwell or Lucent modem has connected yet.

BinModem also dials as a K56flex client (`AT+MS=K56` or `ATS71=8`). It
connects to Netstalgia Online's K56flex server over SIP at 56000 down and
31200 up. It renegotiates and retrains, its own and the server's. It does
not measure a digital pad or robbed bits. See
[docs/manual/k56flex.md](k56flex.md) and
[docs/design/k56flex.md](../design/k56flex.md).

## How the constellations were read

Every constellation was read from the figures by position, not from extracted
text. Extracted text loses the sign of each coordinate and mixes the axis
labels through the rows.

[tools/read_constellation.py](../../tools/read_constellation.py) takes the
scale from the distance between the ticks. It takes the origin from the
quarter-turn symmetry of the constellation. For V.32bis Figure 2-3 it gives
exactly the thirty-two points that were read by hand from Figure 3 of V.32.
Those points had three other checks. The result is two documents, two methods
and one table.

## Functions

| | |
|---|---|
| **Modulations** | Bell 103 (300), Bell 212A (1200, with a fallback to 103), Bell 202 (1200 half duplex), V.21 (300), V.22 (1200), V.22bis (1200/2400), V.23 (1200/75 and 600/75 in both directions, and 1200 or 600 half duplex), V.26 (2400, alternatives A and B), V.26 bis (2400/1200 half duplex), V.26 ter (2400/1200 duplex with an echo canceller), V.32 (4800/9600, both codings), V.32bis (7200/12000/14400), V.32terbo (16800/19200), V.33 (12000/14400, four-wire leased circuit), V.34 (4800 to 33600: shell mapping, 16/32/64-state 4D trellis codes, precoding, non-linear encoding), V.90 analogue and digital modems (28000 to 56000 PCM down, V.34 up: DIL analysis, modulus encoding, spectral shaping, rate renegotiation. The digital modem answers through a softphone), U.S. Robotics x2 as a server (32000 to 56000 PCM down, V.34 up, with the rate changes of the client followed) and as a client (an analogue PCM receiver, V.34 up), V.91 (28000 to 62666 PCM both ways, 64000 in transparent mode) |
| **Negotiation** | V.8 CM/JM/CI/CJ and ANSam. The V.25 answer tone is told apart from ANSam |
| **Error control** | V.42 LAPM: detection, HDLC, XID, REJ/SREJ, mod-128. MNP classes 2 to 4, the alternative procedure of V.42 Annex A (10/96 edition), on V.22, V.22bis, V.32, V.32bis and V.34. See [MNP](#mnp) |
| **Compression** | V.44 (LZJH) and V.42bis (BTLZ), both offered in one XID, and the far end selects one. V.42bis is also followed in band. MNP class 5 on MNP and HST links |
| **Commands** | V.250 AT: `+MS` (with the receive rates, and `X2` for x2), `+ES` (with 4, the alternative protocol), `+DS`, `+DS44`, `+ER` (with `ALT`), `+DR`, `+PMH`, `+PMHT`, `+PMHR`, `+PMHF`, S-registers (S70: x2 beside V.90 as a server and as a client, S75: V.34 auxiliary channel, S76: V.34 automatic link actions, our own), `+++`. From the modems before V.250: `\N0` to `\N4`, `&Q0`, `&Q5`, `&Q6`, `%C0` to `%C3`. Our own: `+MNP` |
| **Terminal** | ANSI/CP437 with mouse reports. Telnet (RFC 854) lets you use the terminal alone |
| **Settings** | kept between runs, so the modem starts again in the state in which you left it |
| **Files** | ZMODEM send and receive |
| **Fax** | T.30 group 3, send and receive. V.17 (7200 to 14 400), V.29 (4800/7200/9600) and V.27 ter (2400/4800). Super G3: V.8, then T.30 Annex F on the half-duplex mode of V.34 at up to 33 600. T.4 Modified Huffman and Modified READ, T.6 MMR, T.85 JBIG. Greyscale and colour pages as JPEG (T.4 Annex E), send and receive. T.30 Annex A error correction mode. Any number of pages in a call, each drawn as it arrives. A PDF is sent one page to a sheet at its printed size. The received pages are saved as a PDF. On a SIP call, T.38 over UDPTL (1998 and 2002 ASN.1, redundancy and FEC), by re-INVITE from audio in either direction |
| **Network** | PPP (RFC 1661/1662) with LCP, PAP and CHAP, and IPCP, Van Jacobson header compression (RFC 1144), and a ping over it. A dial-in login prompt, and a login script for calls that BinModem places |
| **Internet** | our own TCP (RFC 9293) and an HTTP/HTTPS proxy (RFC 9112): pages directly to the internet through a provider, or through a far BinModem that has it |
| **Line** | full-duplex sound card, or a WAV to replay |

## MNP

LAPM stays the default. MNP runs only when the terminal asks for it:

| Command | Error control |
|---|---|
| `\N3` or `&Q5` | V.42 first. If the far end does not answer the detection phase, MNP. Then none |
| `\N2` or `+ES=4,4,6` | MNP only. The call ends without it |
| `\N4` | LAPM only. The call ends without it |
| `\N0` or `&Q6` | none, buffered |
| `\N1` or `&Q0` | none, direct |
| `+MNP=2`, `3` or `4` | the highest MNP class to offer. The default is 4 |
| `+ECAN=0`, `1,<dB>` or `2` | the echo canceller: off, at rest when the echo is `<dB>` below the far signal, or always on. The default is `1,45` |
| `%C0` to `%C3` | none, MNP 5, V.42bis, both. MNP 5 runs when both ends offer it |

How it works:

- A caller that hears no answer detection pattern in T400 sends an MNP link
  request (V.42 7.2.1.2).
- An answerer that hears no ODP looks for a link request in the bits it
  heard. Then it waits 4 s more for one (7.2.1.3).
- An MNP-only answerer does not answer the ODP, and does not offer LAPM in
  V.8.
- Class 2 uses start-stop frames: SYN DLE STX, DLE ETX and a 16-bit FCS
  (A.3). Classes 3 and 4 use HDLC frames (A.4). Class 4 adds the optimized
  data phase (A.6.4.1.8).
- MNP 5 is run-length coding, then adaptive frequency coding.
- `+ER: ALT` reports MNP. `+DR: MNP5` reports MNP 5.

Tests: two BinModem ends call each other on V.22, V.22bis, V.32, V.32bis and
V.34, in classes 2, 3, 4 and 5. The data in each direction is correct byte
for byte.

Not verified against a real MNP modem:

- The start-stop FCS starts at zero and goes low octet first. Annex A does
  not say.
- The details of MNP 5 (code layout, run-length count, frame flush) come from
  published descriptions and from a 1997 Courier firmware.
- The 4 s wait of the answerer and the timers of the link request are our
  own values.

## Portability

BinModem is portable in principle. It uses `cpal` for the audio and `eframe`
for the window, and it has no OS-specific code. It is built and run on Windows
and on Linux.
