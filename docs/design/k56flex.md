# K56flex: the design

[Back to the README](../../README.md)

K56flex is the 56k scheme of Rockwell and Lucent from 1997, before V.90.
BinModem serves it and dials with it, as experimental options (`ATS71=1`
and `ATS71=8`). The manual page is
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

## The client

`crates/datapump/src/k56/client.rs` is the mirror of the server, from the
same facts. The facts describe the server; the client does what SM56 and
D-Modem's client do in reply.

- **V.8 bis.** With S71 bit 3, a CL that carries the K56flex block gets the
  MS of the real Rockwell client in Gough Lui's recording (version 2).
  SM56's MS selects version 1 alone, and a server under Ruling V1 refuses
  it: Netstalgia Online's did. After ACK(1), V.8 starts again with no PCM
  on offer, so that the JM selects V.34.
- **Phase 2.** `phase2::Modem::calling_k56` sends INFO1c with frequency
  offset field 1. An INFO1a whose field has the low bits `01` ends V.34
  after phase 2.
- **The receiver** is V.90's (`v90/pcm.rs`). It finds R1 and its turn to
  R-bar as it finds Sd, and trains on TRN1A by least squares. The client
  runs a copy of the server's training (`train.rs`) to tell the receiver
  each symbol that was sent, up to TRN2B.
- **The two unknown lengths.** Silence 2 ends where R2 begins: R2's first
  four loud symbols and their signs `+ + - -` give its place. The
  receiver learns nothing in silence 2, so that it does not learn to cancel
  R2. TRN2B ends where the server's MP begins: MP is read from the
  magnitudes, two scrambled bits a symbol, and placed on the grid of 24.
  The MP finder has the MP before its fill bits, so the grid decides the
  last symbol.
- **Data** starts 1420 symbols after MP's first. Each symbol is decided
  against the rate's constellation, and the encoder's decoder gives the
  bits. B1's six frames are read and dropped.
- **Upstream** is V.34's call modem with GPC: S, S-bar, PP, TRN (2048), J24
  (`J_SIXTEEN` and octet `00`) until TRN2A, J', TRN at 16 points, MP until
  the server's MP, MP' until the server's MP', E, and V.34 data as the
  server's MP asks.
- **The rate** is the fastest whose expected symbol errors are below 1e-5,
  each signed level as likely as the next, by the signal to noise at the
  end of Js. At 60 dB on TRN1A's level that is 56000.
- **In data mode** the noise is measured for each mu-law chord of the level
  decided. On the recording of a call to Netstalgia the loudest chord had
  five times the quietest one's noise when the modem ran at 8000 Hz; at
  16000 Hz, as a SIP call runs it, the noise was flat at about 1.5e-4, as
  D-Modem measured on the same call. Errors above 1e-3 at the rate in use
  for three half seconds start a renegotiation down; a faster rate below
  1e-5 for eight starts one up, straight to that rate; errors above 1e-2
  for three start a retrain. The gap between 1e-5 and 1e-3 keeps a rate
  chosen at the start from being left at the first look.
- **Renegotiation.** The client sends S, S-bar, TRN at 4 points and MP
  asking for the new rate. The server's R2 comes at a frame boundary, so a
  data frame that is R's level with signs `+ + - - + + - -` is R2. Then
  TRN2A of 2048, MARK, TRN2B, and MP, MP' and E at one bit a symbol (PAD1
  magnitudes); data starts 1432 symbols after MP's first, on the grid of 24,
  with a new decoder. An R2 that the client did not ask for gets S, as
  SM56 answers it.
- **Retrain.** The client keeps V.34's modem from phase 2. Its own retrain,
  or the server's tone A (V.34's `RetrainWatch`), restarts that modem's
  phase 2: tone B, INFO, probing, and a new K56flex run from silence 1.
  Past three retrains in a row the call ends.

What the client does not do: measure a digital pad or robbed bits (TRN1B
has what it needs).

Results on 2026-12-01:

| Test | Result |
| --- | --- |
| The client against BinModem's server, simulated line | connects, data whole both ways |
| A recording of D-Modem's call to Netstalgia, downstream only | trains at 50 dB, reads the MP, 29806 frames at 56000, none bad |
| A call over SIP to Netstalgia Online | CONNECT 54000/K56flex/LAPMV44, and the BBS screen |
| The same, with the rate rule by symbol errors | CONNECT 56000/K56flex/LAPMV44 |
| Full calls against BinModem's server, simulated line | the client's renegotiation, the server's, the client's retrain, and rising noise that moves the client down |
| The client's renegotiation on Netstalgia | 56000, then 44000, then the client's own steps up |
| The client's retrain on Netstalgia | 4 calls of 6 back in data at 56000; one failed in phase 2 (a phase reversal taken 0.2 s into tone A), one in phase 4 (no MP from the server); not explained yet |
| The recording, at 16000 Hz | 56000; 54 V.42 frames pass their CRC, 2 fail (one cut by the start) |

The recording test is `a_real_servers_downstream_decodes`, ignored unless
`K56_RECORDING` and `K56_FROM` name a recording. Recordings stay out of the
repository.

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
