# K56flex: the design

[Back to the README](../../README.md)

K56flex is the 56k scheme of Rockwell and Lucent from 1997, before V.90.
BinModem serves it as an experimental option (`ATS71=1`). The manual page is
[docs/manual/k56flex.md](../manual/k56flex.md). This page tells you where each
part comes from, and what is not known.

## The rule for this work

Implement K56flex only from a reliable public description of its signals. Do
not guess a signal. Cite each value next to the code that uses it.

## Sources

No standard describes K56flex. One public description gives the signals:
[`docs/history/k56-facts.md`](https://github.com/georgica/libv90modem/blob/main/docs/history/k56-facts.md)
of libv90modem, with its hand-over note
[`docs/history/k56-handover.md`](https://github.com/georgica/libv90modem/blob/main/docs/history/k56-handover.md).
The facts tag each value with its source:

| Source | What it gives |
| --- | --- |
| ITU-T V.8 bis and V.34 | the signals, the messages, phase 2, MP and the upstream |
| D-Modem, `docs/dsp/k56flex-details.md` | its study of Motorola's SM56 client: the training, J24, MP, the data mapper, pads, robbed bits, renegotiation and retrain |
| Gough Lui, "Project: Record a K56flex Dial-Up Modem Connection" (2018) | a recording of a real call: the CRe, the CL and the MS of real modems |
| The Telenetics 56 manual | the meaning of the octets of the K56flex block |

No code of D-Modem (AGPL-3.0) or of libv90modem is in BinModem. The ring
orders and the levels of the data mapper are D-Modem's numbers, carried as
data in `crates/datapump/src/k56/tables.rs`, as the x2 level banks are. No rule
that makes them is known. `tools/k56/gen_tables.py` writes the file and
checks each table.

## The parts

All of it is in `crates/datapump/src/k56/`:

| File | What it does | Facts section |
| --- | --- | --- |
| `ns.rs` | the CL that offers K56flex, and the test of the MS | "V.8bis messages", "NS block", "MS test", "Versions" |
| `train.rs` | the training down: R1, TRN1A, TRN1B, TRN1C, Js, R2, TRN2A, MARK, TRN2B, MP, MP', E | "Training down", "Rate renegotiation" |
| `encoder.rs` | the data mapper: scrambler, shell mapper, signs, shaping, robbed bits | "Data", "Robbed bits", "Tables" |
| `server.rs` | the server from phase 3 on: the upstream receiver, J24, MP, data, renegotiation, retrain | "Upstream and J24", "Phase 4" |

Other changes:

- `v8bis.rs`: an MS with the K56flex block gets ACK(1). An MS that selects
  version 1 alone gets NAK(3), unless S71 bit 1 is set. With K56flex on
  offer, CRe goes out at the level of the messages (see below).
- `v34/phase2.rs`: `answering_k56`. A client INFO1c with offset 1 gets an
  INFO1a with offset 1 and the upstream at 3200 baud. Any other INFO1a has
  its offset moved off a value whose low two bits are `01`.
- `v90/startup.rs`: the digital server builds the K56flex server when phase 2
  flagged K56flex. A retrain of the client goes back to phase 2.
- `modem`: S71, the CL, and the pump `K56S` after V.8 agreed V.34.

## Decisions

- **CRe, not MRe**, as the real server sent (the facts' Ruling C1), after
  400 ms of silence.
- **The CL of the real server** by default: `12 c9 80 80 81 c2 09 b5 02 00
  94 81 83 43 46 e0`. The version octet is `0x43` (versions 1 and 2), the
  facts' Ruling V1. S71 bit 2 sends the 7-octet form of SM56 and D-Modem.
- **The MS is parsed by the trees of V.8 bis 8.2.3**, not by a fixed count
  of blocks (Ruling C3). The client's version octet decides only between
  ACK(1) and NAK(3).
- **The CRe level.** V.8 bis 7.1.4 puts MRe and CRe 12 to 15 dB below the
  nominal power. On a SIP line BinModem drives its waveforms at a tenth.
  The quiet CRe then arrives at about -45 dBm0 a tone, below the -43 dBm0
  that D-Modem's call progress needs. With K56flex on offer, CRe goes at the
  level of the messages, about -29 dBm0 in all. D-Modem's server sends its
  MRe at -22 dBm0.
- **The training lengths of SM56** (the facts' decision 8). They give the
  oracle's TRN2B lengths in the unit tests.
- **A new encoder at each data start** (Ruling C4).
- **The server starts no renegotiation and no retrain** (decision 13).
  A cleardown from the DTE ends the call at once, with nothing sent: no
  K56flex cleardown is known.
- **Mu-law only** (Ruling C5).

## The test with D-Modem's client

D-Modem (`..\D-Modem`) has a K56flex client that follows SM56. Over SIP it
needs two local test patches in `dsp/dp_v34.cpp`, marked "LOCAL TEST PATCH":

- `DSP_K56A=1` lets the client run on an 8000 Hz line (with
  `DMODEM_TEST_ANALOG_PUMP=1`).
- On an 8000 Hz line its K56flex receiver takes the line's own samples, as
  its V.90 receiver does.

Then `dmodemd` dials `sip:modem@127.0.0.1:5062` with `AT+MS=56`, and
`modem-sip --answer` answers with `AT+MS=V90` and `ATS71=5`. D-Modem's test
switches `DSP_K56_RENEG=4c:7` and `DSP_V34_RETRAIN=5c` start a renegotiation
and a retrain of the client.

Results on 2026-12-01, all with no code errors at D-Modem:

| Call | Result |
| --- | --- |
| plain | CONNECT 56000 down, 31200 up; text both ways |
| renegotiation | 56000, then 44000, then the client's own rate-up to 56000; 13 lines up, all whole |
| retrain | tone B, phase 2 again, the whole training, then 56000 again; 16 lines up, all whole |

The upstream tops at 31200 because 33600 needs 3429 baud, and the client
sends at 3200.

## Not known

From the facts' open list, with the recording on a real line that answers
each (the steps are in [the manual](../manual/k56flex.md)):

| Question | Where it stands | Answered by |
| --- | --- | --- |
| Whether a hardware client takes our CL with the 9-octet block | a real Rockwell took the real server's; ours differs only in the version octet | step 3; step 6 if not |
| Whether a hardware client selects version 1 or 2 | the real Rockwell sent `02`; SM56 echoes | step 3: the MS in the transcript |
| The meaning of INFO1a's x bit, and of NS octets 3, 4, 8 and 9 | unknown; we send x = 0 and the real server's octets | step 3 |
| Whether a hardware client takes SM56's training lengths, the 3-bit TRN1B and the 16-level Js | assumed; SM56 and D-Modem take them | step 3: a client that refuses fails after INFO1a |
| Lucent tables | assumed the same as SM56's | step 3 on a Lucent modem |
| A K56flex cleardown | none known | step 3: what the client sends when it hangs up |
| How a real client renegotiates and retrains | D-Modem's client only | step 3's long call |
| Whether the CRe level suits a hardware client on a real line | about -29 dBm0 on SIP | step 3: a client that ignores CRe goes V.34 or V.90 |
| Whether callers without K56flex mind the later answer tone | not tried | step 5 |
| A-law | not offered | none on a mu-law line |
