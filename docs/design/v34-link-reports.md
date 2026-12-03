# V.34 link reports

Two BinModems in a V.34 call send each other link reports. A link report
tells the far end how well this end receives it. Each end shows the far
figures next to its own figures. Each end also uses the figures to change its
own receive rate and transmit level.

The reports use the 200 bit/s auxiliary channel of V.34 (clause 8.3). Our MP
sets the auxiliary bit only with `ATS75=1`. Set it on the two BinModems. The
channel is on only when the MPs of both ends set the bit. A real modem that
is not a BinModem does not set it, or does not send reports. Then nothing in
this document applies, and the call operates as before.

The default is `ATS75=0` from version 6.1.1. With the bit on, one server
modem did not answer our V.42 frames in three calls (2026-11-30,
`live-1796033906`). Its own MP had the bit off. With our bit off, it answered
the XID in 1.3 s.

The code is in `crates/datapump/src/v34/link.rs` and
`crates/datapump/src/v34/training.rs`.

For the channel below the messages, see
[v34-auxiliary-channel.md](v34-auxiliary-channel.md).

## Framing

The auxiliary channel has no framing. Each message is an HDLC frame on the
auxiliary bits:

1. A flag: `01111110`.
2. The message bytes. Each byte goes with the least significant bit first.
3. The FCS-16 of the message, as V.42 calculates it. The least significant
   byte goes first.
4. A flag.

After five 1 bits in a row in the message or the FCS, the sender adds a 0
bit. The receiver removes it. Between frames, the channel sends 1 bits.
Seven or more 1 bits end a frame without a result.

The receiver discards a frame if the FCS is wrong, if the frame is not whole
bytes, or if the frame is shorter than four bytes.

## Message

Each message starts with two bytes:

| Byte | Field | Value |
|---|---|---|
| 0 | Version | 1 |
| 1 | Type | 1: link report. 2: side channel data. |

A later version can add fields at the end of a message. A version 1 reader
reads the fields that it knows and ignores the rest. A reader ignores a type
that it does not know.

Type 2 carries 1 to 32 bytes of side channel data after the two bytes. The
modem layer sends and receives these bytes with `send_v34_auxiliary` and
`take_v34_auxiliary`.

## Link report

A link report (type 1) has 20 bytes after the version and the type. The
whole frame is approximately 210 bits. Each end sends one report every 2 s.
A report thus uses approximately 1.1 s of each 2 s. The rest of the time is
available for side channel data. If the last report is still in the send
queue, the next report waits for the next 2 s.

| Byte | Field | Encoding |
|---|---|---|
| 2 | Sequence | 0 to 255, then 0 again. Shows a lost report. |
| 3 | SNR | Unsigned, 0.25 dB steps. The SNR of the receiver decisions. |
| 4 to 6 | Band SNR | Unsigned, 0.25 dB steps. The SNR in the lower, middle and upper third of the band. |
| 7 | Margin | Signed, 0.25 dB steps. The SNR at the trellis decoder, minus the SNR that the receive rate needs. Less than 0 is not sufficient. |
| 8 | Receive rate | Multiples of 2400 bit/s. |
| 9 | Best rate | Multiples of 2400 bit/s. The highest rate that the receiver can receive now. |
| 10 | Level | Signed, 0.5 dB steps. The received level, against the transmit level of this end. |
| 11 | Clipped | The number of clipped samples since the last report, to 255. |
| 12 | Echo loss | Unsigned, 0.5 dB steps. 255: no value. The return loss of the echo canceller. |
| 13 to 14 | Drift | Signed, 0.1 ppm steps. The far clock against the clock of this end. |
| 15 | Precoding gain | Unsigned, 0.25 dB steps. The gain that precoding gives this receiver. |
| 16 to 17 | Strays | Since the call started: the number of times that the decoder lost its position and found it again. |
| 18 to 19 | Frame errors | Since the call started: error control frames with a wrong FCS, modulo 65 536. |
| 20 | Renegotiations | Since the call started. |
| 21 | Retrains | Since the call started. |

Two-byte fields have the least significant byte first.

Notes on the figures:

- The SNR in the three bands comes from the spectrum of the noise that the
  equaliser leaves. The receiver calculates it from the autocorrelation of
  its decision errors.
- The margin uses the same SNR allowance that the MP uses to select the
  receive rate.
- A clipped sample is a sample at 0.99 of full scale or more that has the
  same value as the sample before it. The peaks of a normal V.34 signal do
  not do this.

## Automatic actions

The automatic actions operate only when these conditions are true:

- The call is in data mode with the auxiliary channel.
- The far end sent at least one link report in this call. This shows that
  the far end is a BinModem.
- The switch is on: `ATS76=1` (the default) or `BINMODEM_V34_AUTOMATIC=1`.
  To stop all actions, set `ATS76=0`. The reports continue.

One action has no need of the first two conditions: the rate goes down on
all V.34 calls, with or without the auxiliary channel. Each end examines its
own reception every 2 s and uses the same limits as below. A rate
renegotiation is part of V.34, so each far modem answers it. Without the
reports, no action takes the rate up again and no action changes the level.

Each end looks at the figures each time that it sends a report. Each end
changes only its own receive rate and its own transmit level. The answer end
looks 1 s after the call end. This prevents the two ends from starting a
renegotiation at the same time.

### Rate down

An end starts a rate renegotiation down when one of these conditions is
true:

- Its margin was less than -3 dB at three looks in sequence (6 s). The MP
  selects the rate at the limit of the same SNR allowance, so a margin of
  -1 dB or -2 dB in data mode is usually not a problem.
- At two looks in sequence, its decoder lost its position or error control
  received 3 or more damaged frames, and its margin is less than 1 dB. An
  echo canceller that must find a moved echo again causes errors for one or
  two looks and then none.

With a margin of 1 dB or more, a lost position or damaged frames come from an
impulse or from an echo that moved. A lower rate does not prevent these.

The new receive rate is the best rate, but at least one step lower. This
action needs 4 s after the start of data mode or after the last
renegotiation. It does not need a new report from the far end, because a bad
line can also damage the reports.

### Rate up

An end starts a rate renegotiation up when these conditions are true for
10 s:

- The best rate is higher than the receive rate.
- The SNR at the decoder is at least 1 dB more than the next rate needs.

### Transmit level

An end changes its own transmit level when the last report from the far end
is new (less than 6 s old):

- If the far end receives more than 1 dB above its own transmit level, or
  reports clipped samples, this end increases its power reduction. The step
  is the difference in dB, or 3 dB for clipping. The maximum reduction is
  7 dB.
- If the far end receives less than -30 dB, and this end has a reduction,
  this end decreases its reduction.

The change uses a rate renegotiation at the same receive rate. The new level
starts with the TRN of this end. At that time, the far end has received S
and S-bar at the old level, and it trains on the TRN.

### Hysteresis

- No rate-up or level action within 20 s of the start of data mode or of
  the last renegotiation of either end.
- No rate-down action within 4 s.
- The margin for rate down (-3 dB) and the margin for rate up (+1 dB above
  the next rate) are far apart. Thus the rate does not move up and down
  again.
- The level limits (+1 dB and -30 dB) are far apart.

In a renegotiation, the MP of each end asks for the rate that its own
receiver can take. Thus one renegotiation changes the rates in both
directions.

## Where the figures show

- `Modem::v34_link_reports()` in the modem layer gives the last report of
  this end and of the far end. `v34_automatic_actions()` gives the number of
  actions and the last action.
- `telemetry::Frame::v34_link` carries the same figures to the GUI.
- The call card shows a **Link reports** row with the figures of each end.
  If the far end sends no reports, the row does not show.

## Tests

The tests are in `crates/datapump/src/v34/link.rs`,
`crates/datapump/src/v34/training.rs` and `crates/modem/tests/call.rs`:

- Frames come through idle bits, and a damaged frame is discarded.
- A report comes back from its message, also from a later version.
- Two ends each have the report of the other end, and the data is correct.
- Noise that increases by 16 dB causes a rate renegotiation down before a
  retrain. When the noise decreases, a rate renegotiation up follows.
- A line with 6 dB of gain causes each end to decrease its power by 6 dB.
- With the switch off, the reports continue and no action occurs.
