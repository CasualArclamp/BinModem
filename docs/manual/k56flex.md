# K56flex

[Back to the README](../../README.md)

K56flex is the 56k scheme that Rockwell and Lucent shipped in 1997, before
V.90. BinModem serves K56flex and dials with K56flex, as experimental
options. Both are off unless you set them.

## The server

Set `ATS71=1` (or the **K56flex** tick of the window) with `AT+MS=V90` or
`V92`, on a mu-law line. Then each call that BinModem answers does these
steps:

1. V.8 bis first. BinModem sends CRe, and a K56flex caller answers with CRd.
2. BinModem sends its CL with the K56flex block. The caller selects K56flex
   in its MS, and BinModem sends ACK(1).
3. V.8 follows. A caller that offers V.34 and no V.90 gets V.34.
4. V.34 phase 2. The INFO1c of a K56flex caller accepts K56flex, and the
   INFO1a of BinModem says K56flex.
5. The K56flex training, then data: 32000 to 56000 down, V.34 up at 3200
   baud (up to 31200).

A caller without K56flex hears the answer tone about 2 s later, then
connects as it does without K56flex. A V.90 caller that also offers K56flex
gets V.90, because V.8 decides.

## The client

Choose the **K56flex** mode in the window (`AT+MS=K56`), or set `ATS71=8`
with `AT+MS=V34`, `V90` or `V92`, on a mu-law line. Then each call that
BinModem dials does these steps:

1. The server sends CRe. BinModem answers with CRd.
2. The server sends its CL. If the CL offers K56flex, BinModem selects
   K56flex with the MS of a real Rockwell client, which selects version 2.
3. After the server's ACK(1), V.8 offers V.34 and no PCM.
4. V.34 phase 2. INFO1c says that BinModem takes K56flex. If the server's
   INFO1a says K56flex too, V.34 stops after phase 2.
5. The server's training, then data: 32000 to 56000 down, V.34 up at 3200
   baud (up to 31200).

A server that does not offer K56flex gets the call it gets without bit 3.

The client chooses the fastest downstream rate whose expected symbol errors,
on the noise that it measured in the server's training, are below 1 in
100000. It does not measure a digital pad or robbed bits: its J24 says none.
A line with a pad or robbed bits gets data errors.

In data mode the client measures the noise again every half second, for
each mu-law chord:

- Errors above 1 in 1000 at the rate in use for 1.5 s: a renegotiation
  down.
- A faster rate below 1 in 100000 for 4 s: a renegotiation up, but not
  back to a rate that a renegotiation down left.
- Errors above 1 in 100 for 1.5 s: a retrain.

A renegotiation is S, S-bar, TRN and MP up, and the server's R2 and short
phase 4 down. The client also answers an R2 that the server starts. A
retrain is tone B and V.34's phase 2, then the whole training. The client
also joins a retrain that the server starts with tone A. A fourth retrain
in a row ends the call.

Two test switches start these on a live call. Set them in the environment
before you start `modem-sip` or the window:

- `K56_TEST_RENEG=<seconds>:<index>`: a renegotiation to rate index 0
  (32000) to 12 (56000), that many seconds into data mode.
- `K56_TEST_RETRAIN=<seconds>`: a retrain, that many seconds into data
  mode.

## S71

S71 has four bits:

| Value | What it does |
|---|---|
| 1 | Offer K56flex when answering as a V.90 or V.92 server. |
| 2 | Also accept a caller that selects K56flex version 1 alone. Without this bit, such a caller gets NAK(3) and then V.8. |
| 4 | Send the 7-octet CL of SM56 and D-Modem, not the CL of the real server. This CL offers version 1 alone, and accepts it. |
| 8 | Dial as a K56flex client (see "The client"). |

Add the bits: `ATS71=3` offers K56flex and accepts version 1. The window's
**K56flex** tick sets S71 to 0 or 9: the server and the client. Type the
other values after the window has started.

The default CL is the CL that a real K56flex server sent in a recorded call.
A real Rockwell modem accepted it. D-Modem's client does not find the block
in it, so the tests with D-Modem use `ATS71=5`.

## In the call

The transcript shows each step, for example:

```text
V.8 bis: sent CRe
V.8 bis: heard CRd
V.8 bis: sent CL [K56flex] (V.42)
V.8 bis: heard MS [K56flex]
V.8 bis: sent ACK(1)
K56flex: INFO1a said K56flex; the K56flex training follows
K56flex: the client's J24: 16 points, octet 00 (pad 0, robbed 00)
K56flex: the client's MP: up to 56000 bit/s down and 33600 up; ours: 56000 and 31200
K56flex: data downstream at 56000 bit/s, pad 0, robbed 00
```

The J24 octet gives the digital pad and the robbed-bit pattern that the client
measured. Set the environment variable `K56_TRACE=1` to see these lines with
times on the console.

The client can change the rate in data mode. BinModem answers each
renegotiation and each retrain of the client. BinModem itself starts neither.
A fourth retrain in a row ends the call. Two seconds of data mode clear that
count.

## What is tested

- The unit tests: the data encoder at all 13 rates, 3 pads and 64 robbed-bit
  masks against its own decoder, the lengths of the training against the
  facts, and phase 2 with a client that accepts K56flex.
- Calls over SIP on one machine with D-Modem's K56flex client, `ATS71=5`:
  - CONNECT 56000 down, 31200 up, text in both directions with no errors.
  - A renegotiation of the client down to 44000, then up to 56000 again.
  - A retrain of the client, then data again at 56000.

- The client against BinModem's server, on a simulated line: data in both
  directions with no errors.
- The client on a recording of a call to Netstalgia Online: it trains,
  reads the server's MP and decodes 29806 data frames at 56000 with none
  bad.
- The client over SIP to Netstalgia Online (2026-12-01): CONNECT
  56000/K56flex/LAPMV44, and the BBS screen.
- Against BinModem's server, phase 2 and all, on a simulated line: a
  renegotiation of the client, one of the server, a retrain of the client,
  and noise that rises until the client goes down a rate.
- Against Netstalgia Online: a renegotiation of the client to 44000, then
  the client's own steps back up; and a retrain of the client, then data at
  56000 again in 4 calls of 6. Of the other two, one failed in V.34's phase
  2 and one in phase 4, where the server's MP did not come and Netstalgia
  hung up. The cause is not known yet.

No real K56flex modem has connected to the server yet. D-Modem's client
follows SM56, a soft modem. A Rockwell or a Lucent modem can be different.

## Tests on a real line

These are the calls to make with a real K56flex modem, for example a Zoom
2948. Record each call with the window's **Record** key (or `--record` of
`modem-sip`), and keep the modem's own output as text.

1. Identify the modem in a terminal, before any call. Keep all the output:
   - `ATI0` to `ATI11`. `ATI3` usually gives the firmware string.
   - `AT+MS=?` and `AT+MS?`. A list with `56` is a Rockwell or Conexant
     K56flex controller.
   - No `+MS`, but `ATS38?` answers: a Lucent controller.
2. Baseline, K56flex not offered (`ATS71=0`): two calls. They connect V.34
   or V.90. Keep `AT&V1` (Rockwell) or `ATI11` (Lucent) after each call.
3. K56flex offered (`ATS71=1`), the modem forced to K56flex (Rockwell
   `AT+MS=56,0`; Lucent `ATS38=1`):
   - A few calls. After CONNECT, type `+++` and `AT&V1` (or `ATI11`). Keep the
     whole report: the Flex field, the RBS pattern, the digital pad, the
     line about V.8 bis, the rates and the retrain counts.
   - One call at each fixed rate, `AT+MS=56,0,,,32000,32000` and up to
     56000. Note which rates connect.
   - One call of 10 minutes with data, for renegotiations and retrains.
4. Automode (`AT+MS=56,1`, V.90 on): two calls. They get V.90.
5. Other modems with `ATS71=1`: each must connect as it does without
   K56flex.
6. If step 3 gets no K56flex, do step 3 again with `ATS71=3`, then with
   `ATS71=5`. The transcript says which way V.8 bis went.

Send back the recordings, the modem's output of each step and the
transcript of each call. [docs/design/k56flex.md](../design/k56flex.md) lists
the open questions that each recording answers.
