# V.32terbo

[Back to the roadmap](../manual/roadmap.md)

V.32terbo is the extension of V.32bis that AT&T made in 1993. It adds 16 800
and 19 200 bit/s. It keeps the 2400 baud signal on 1800 Hz, the start-up and
the trellis code of V.32bis. It is not a Recommendation, and nobody published
its specification.

## How to use it

    AT+MS=V32T

Or select **V.32terbo** in the mode box. The modem then offers 4800 to 19 200.
Each end measures the line during the start-up, and the two ends agree on the
fastest rate that both can use. A V.32bis far end connects at 14 400 or less.

V.8 has no code for V.32terbo. Thus, a V.32terbo modem offers V.32bis in V.8.
After V.8, the rate signal of V.32bis offers 16 800 and 19 200. The answering
automode of V.32bis Annex A also offers V.32terbo when `+MS` selects it.

## Where it comes from

The tables are from D-Modem (github.com/D-Modem/D-Modem, AGPL-3.0-only):

- The two grids in `dsp/qam_tables.cpp`.
- The non-linear encoder in `dsp/qam_tables.cpp` and
  `docs/dsp/v32terbo-details.md`.

D-Modem read them from the Agere soft modem (`agrsm_core.o`, Agere SoftModem
2.1.40). Agere came from AT&T Microelectronics through Lucent. The object file
has its symbols, and D-Modem's interop tests compare the result with the Agere
modem itself.

The credit is also in `crates/datapump/src/v32/trellis.rs`, at the tables.

Before this, BinModem did not use these tables, because they do not come from
a published document. In December 2026 the owner decided to use them.

## The signal

| Item | Value |
|---|---|
| Rate bits | B13 for 16 800 and B14 for 19 200, in the rate signals of V.32bis. V.32bis reserves these bits, and a V.32bis modem ignores them. |
| E words | `F995` at 16 800 and `F993` at 19 200 (B0 is the top bit). These are the words of the Agere modem. |
| Trellis code | The eight-state code of V.32bis, with no change. |
| Bits a symbol | 7 at 16 800 (Q3 to Q7 uncoded), 8 at 19 200 (Q3 to Q8 uncoded). |
| Constellations | 256 and 512 points, indexed as the V.32bis figures: Y0 Y1 Y2, then the uncoded bits. The grid step is 10/14 and 7/14 of the grid of Figure 2-1/V.32bis. |
| Non-linear encoder | Points far from the centre move out, and points near the centre move in a little. This gives the outer points more room against the companding noise of G.711. |

D-Modem puts Y0 in bit 0 of the index. BinModem puts it at the top, as the
figures of V.32bis do. Thus, the index bits are in the reverse order. The V.32bis
tables of the two projects have the same relation, point for point.

The warp is the fixed-point calculation of the Agere modem, step for step.
The two ends must warp each point identically. In real numbers it is

    Y' = 0.917 Y (1 + z/6 + z^2/120 + z^3/5040),  z = 0.0098 |Y|^2

with Y in the units of Figure 2-1/V.32bis. The transmitter sends the warped
points at the level of 14 400. The trellis decoder measures distances to the
warped points directly.

| Rate | Points | Closest distance, squared (figure units) | Mean power (figure units) |
|---|---|---|---|
| 14 400 | 128 | 2.0 | 41.0 |
| 16 800 | 256 | 0.86 | 41.8 |
| 19 200 | 512 | 0.42 | 41.0 |

## Tests

- `crates/datapump/src/v32/trellis.rs`: the six codings through the encoder
  and the decoder, with noise and with a quarter turn.
- `crates/datapump/tests/v32terbo.rs`: two BinModem ends at 16 800 and
  19 200, with no byte errors in 4000 bytes each way. A V.32bis far end gets
  14 400. The E words are the Agere words.
- `crates/datapump/tests/v32_acceptance.rs`: 16 800 at 31 dB and 19 200 at
  34 dB, with no bit errors. V.32terbo has no working SNR in a Recommendation.
  The closest points are 3.7 dB and 6.8 dB nearer than at 14 400. Thus, these
  values are 27 dB (14 400) plus that difference.
- `crates/modem/tests/call.rs`: two modems with `AT+MS=V32T` give
  `CONNECT 19200` on 512 points. V32T against V32B gives 14 400.

## Against D-Modem

On 1 December 2026, over SIP (PCMU) on one machine, with D-Modem's `dmodemd`
set to `AT+MS=V32T`:

- **BinModem calls D-Modem:** 6 of 8 calls connected at 19 200 with V.42, and
  text went in both directions. D-Modem decoded BinModem's 512 points at a
  mean squared error of 0.0002 (about 37 dB).
- **D-Modem calls BinModem:** 3 of 3 calls connected at 19 200 with V.42.

The two failed calls are the two calls where BinModem's SIP loop sent the
most packets late (41 and 27; the good calls had 2 to 11). D-Modem's jitter
buffer then ran dry and started again, and its receiver did not recover at
19 200. This is a timing problem of the test on one busy machine, not of the
V.32terbo coding. 19 200 is the rate that is least tolerant of such a gap.

## Not done

- No test against a real V.32terbo modem (AT&T, Paradyne, or a modem with an
  AT&T or Lucent chip set).
- No rate selection from the training error. As at the other V.32bis rates,
  the modem tries the fastest rate and comes down if the line cannot hold it.
- The echo canceller limits even 14 400 to 9600 when the near echo is 8 dB
  above the far end (the line of `v32_call.rs`). V.32terbo has the same limit.
