# V.34 auxiliary channel: hand-over

This document tells a new maintainer how the V.34 auxiliary channel operates
in BinModem. It shows the state of `main` on 2026-12-03 (version 6.2.5).

For the message format and the automatic actions, see
[v34-link-reports.md](v34-link-reports.md).

## Summary

- V.34 clause 8.3 gives a 200 bit/s auxiliary channel next to the primary
  channel.
- BinModem sends and receives the channel at all six symbol rates.
- The channel is off by default. Set `ATS75=1` on the two ends to use it.
- BinModem puts its own protocol on the channel: link reports and side
  channel data.
- The modem control of V.34 Annex A is not done.
- No real modem has used the channel with us. Only two BinModems use it.

## Layers

| Layer | File | Function |
|---|---|---|
| Negotiation | `crates/datapump/src/v34/mp.rs` | The auxiliary bit of the MP. |
| Frame sizes | `crates/datapump/src/v34/frame.rs` | `Framing`: W, AMP and the larger data frame. |
| Bits | `crates/datapump/src/v34/data.rs` | `Encoder` and `Decoder` put and take one bit in a mapping frame. |
| Queues | `crates/datapump/src/v34/training.rs` | `auxiliary_out` and `auxiliary_in`, through a rate renegotiation. |
| Messages | `crates/datapump/src/v34/link.rs` | HDLC frames, `LinkReport`, `Message`. |
| Reports and actions | `crates/datapump/src/v34/training.rs` | `link_step`, `make_report`, `decide`, `act`. |
| Interface | `crates/datapump/src/v34/startup.rs`, `crates/modem/src/lib.rs` | The functions that the application calls. |
| Display | `crates/telemetry`, `crates/gui`, `crates/review` | The call card rows and the passive reader. |

## Switches

| Switch | Default | Effect |
|---|---|---|
| `ATS75` | 0 | 1 sets the auxiliary bit in our MP from the next call. |
| `ATS76` | 1 | 0 stops the automatic actions. The reports continue. |

The modem layer always gives the value of S75 to the data pump
(`Asks::auxiliary`). `Modem::set_v34_auxiliary` writes S75 from code.

The data pump alone has a different default. If `Asks::auxiliary` is `None`,
`make_mp` sets the bit. `Asks::from_env` reads `BINMODEM_V34_AUXILIARY`
(0 or 1). The modem layer replaces that value with S75. Thus the variable
has an effect only on code that uses the data pump directly.

The call card shows a **V.34 auxiliary** row. The row tells you which MP
set the bit.

## Negotiation

1. Each end sends an MP in phase 4. Bit 28 of the MP is the auxiliary bit.
2. The channel is on only if the two MPs set the bit
   (`training::Modem::auxiliary`).
3. The result applies to the two directions.

`has_auxiliary` tells you if data mode has the channel. A rate
renegotiation sends the MPs again, with the same S75 value.

These modes always send the bit as 0:

- V.90, as the digital modem and in the MP of Table 16.
- K56flex, as the client and as the server.
- Half-duplex V.34 for fax. MPh has no auxiliary bit.

## Bits on the line

`Framing::new` calculates the frame sizes.

- The total rate is the primary rate plus 200 bit/s.
- N, the number of bits in a data frame, comes from the total rate. Thus
  the primary rate does not change.
- A larger N can give a larger b, and then a larger constellation.
- W is the number of auxiliary bits in a data frame. W is 8, but 7 at
  2743 and 3429 symbols/s.
- A data frame is 40 ms (J = 7) or 35 ms (J = 8). Thus W bits in a data
  frame are 200 bit/s.

AMP selects the mapping frames that have an auxiliary bit. `pattern(W, P)`
makes AMP with a counter. The counter adds W at each of the P mapping frames
and marks a frame when it gets to P. `Framing::auxiliary_in` reads AMP.

In a marked mapping frame:

1. The encoder takes one less primary bit from the DTE.
2. The encoder scrambles the primary bits.
3. The encoder puts the auxiliary bit in the position of I1 of the first
   group (`first_i1`).
4. The auxiliary bit is not scrambled (V.34 clause 7).

The position of I1 is after the shell mapper bits. A low frame has one less
shell mapper bit. If b is 12 or less, there are no shell mapper bits and I1
is the first bit.

If the encoder has no auxiliary bit to send, it sends a 1
(`AUXILIARY_IDLE`).

The decoder does the opposite. It removes the bit before the descrambler
and keeps it for `Decoder::take_auxiliary`.

## Queues

- `training::Modem::send_auxiliary` accepts bits before data mode starts.
  The bits stay in `auxiliary_out`.
- When the modem makes the encoder (before it sends E), it moves the bits
  to the encoder.
- If the channel is off, the encoder discards the bits.
- At a rate renegotiation, the modem removes the encoder. The bits that
  the encoder did not send go back to the front of `auxiliary_out`.
- `take_decoded` moves the received bits from the decoder to
  `auxiliary_in`.

## Messages

The channel is a sequence of bits with no structure. `link.rs` adds the
structure:

- Each message is an HDLC frame: flag, message, FCS-16, flag. The sender
  adds a 0 after five 1 bits.
- Byte 0 is the version (1). Byte 1 is the type.
- Type 1 is a link report: 22 bytes, approximately 210 bits on the line.
- Type 2 is side channel data: 1 to 32 bytes.
- The receiver ignores a type that it does not know.

`link_step` sends one report each 2 s in data mode. `read_auxiliary` gives
the received bits to the `Deframer` and keeps the result:

- A report goes to `linking.far` with its time.
- Side channel bytes go to `linking.side_in`.

The channel has no acknowledgement and no second transmission. The
receiver discards a frame with a wrong FCS. The bytes of that frame are
lost.

## Interface

All functions are on `modem::Modem`.

| Function | Result |
|---|---|
| `set_v34_auxiliary(on)` | Writes S75. |
| `v34_auxiliary_enabled()` | Reads S75. |
| `v34_auxiliary()` | True if data mode of this call has the channel. |
| `send_v34_auxiliary(bytes)` | Sends side channel bytes, in type 2 messages. |
| `take_v34_auxiliary()` | Gives the side channel bytes that came. |
| `v34_link_reports()` | The last report of this end and of the far end. |
| `v34_automatic_actions()` | The number of actions and the last action. |
| `v34_transmit_reduction()` | The power reduction of our transmitter, in dB. |

The far report is `None` if it is older than 6 s.

Obey these limits when you use the side channel:

- The side channel shares 200 bit/s with the reports. A report uses
  approximately 1.1 s of each 2 s.
- `send_v34_auxiliary` has no limit on the queue.
- `link_step` does not send a report while more than 64 bits wait in the
  encoder. A long queue of side data thus stops the reports.
- Without new reports, the far end stops its rate-up and level actions.
- The call must be V.34 and in phase 3 or later. If not, the modem
  discards the bytes.

## Tests

| Test | File | Shows |
|---|---|---|
| `the_auxiliary_channel_rides_along_at_every_symbol_rate` | `v34/data.rs` | The bits and the primary data are correct at each symbol rate. |
| The Table 8 and Table 10 tests | `v34/frame.rs` | b, SWP, K, M and L with the channel on and off. |
| `the_auxiliary_channel_carries_bytes_both_ways_when_both_ends_enable_it` | `v34/training.rs` | The channel is on only when the two MPs set the bit. |
| `each_end_has_the_far_ends_link_report_and_the_data_is_whole` | `v34/training.rs` | Each end has the report of the other end. |
| `the_rate_follows_noise_down_and_up_again` | `v34/training.rs` | The automatic rate actions. |
| `the_rate_follows_noise_down_without_the_auxiliary_channel` | `v34/training.rs` | The rate goes down with the channel off. |
| The tests in `v34/link.rs` | `v34/link.rs` | Frames, the FCS and the message versions. |
| `s75_at_both_ends_gives_a_v34_call_a_side_channel` | `crates/modem/tests/call.rs` | S75, the side channel and the reports through the modem layer. |

To do the tests of the data pump:

```powershell
cargo test -p datapump --release auxiliary
```

```powershell
cargo test -p datapump --release v34::link
```

To do the test of the modem layer:

```powershell
cargo test -p modem --release --test call s75
```

## History

| Change | Content |
|---|---|
| PR 120 | The channel: MP bit, `Framing`, `Encoder`, `Decoder`. |
| PR 126 | Link reports, side channel data and the automatic actions. |
| Version 6.1.1 | The default of S75 became 0. |

The reason for the default: on 2026-11-30 one server modem did not answer
our V.42 frames in three calls (`live-1796033906`). Our MP had the bit on
and its MP had the bit off. With our bit off, it answered the XID in 1.3 s.

## Open items

- The cause of the server modem problem is not known. With the bit off in
  one MP, the channel is off. Then only one bit of our MP is different.
- No real modem has set the bit in a call with us. The channel is proven
  only between two BinModems.
- The application does not use the side channel. Only the tests call
  `send_v34_auxiliary` and `take_v34_auxiliary`.
- A rate renegotiation can divide a frame into two parts. No test examines
  this condition directly.
- Two comments give the auxiliary bit as "Table 20 bit 50"
  (`training.rs`, `crates/review/src/v34.rs`). The code uses bit 28.
  Compare the comments with the Recommendation and correct them.
- `docs/design/slow-modes/v34-reference.md` still says that our MP declines
  the channel. That text is older than PR 120.
- The modem control of V.34 Annex A is not done.
