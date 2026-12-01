# K56flex

[Back to the README](../../README.md)

K56flex is the 56k scheme that Rockwell and Lucent shipped in 1997, before
V.90. BinModem serves K56flex as an experimental option. It is off unless you
set it.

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

Calling with K56flex is not supported.

## S71

S71 has three bits:

| Value | What it does |
|---|---|
| 1 | Offer K56flex when answering as a V.90 or V.92 server. |
| 2 | Also accept a caller that selects K56flex version 1 alone. Without this bit, such a caller gets NAK(3) and then V.8. |
| 4 | Send the 7-octet CL of SM56 and D-Modem, not the CL of the real server. This CL offers version 1 alone, and accepts it. |

Add the bits: `ATS71=3` offers K56flex and accepts version 1. The window
tick sets S71 to 0 or 1 only. Type the other values after the window has
started.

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

No real K56flex modem has connected yet. D-Modem's client follows SM56, a
soft modem. A Rockwell or a Lucent modem can be different.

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
