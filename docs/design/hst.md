# HST (USRobotics High Speed Technology)

A fork-only addition. HST was never published; everything here comes from
reading the firmware of a Courier V.Everything (flash build 06/09/95). The
working notes with every address live outside this repository.

## What HST is, as the firmware does it

- Two channels on one two-wire line, at once. The **forward channel** carries
  2400 baud on 1800 Hz with V.32-family constellations: 4800 uncoded, 7200 to
  14 400 trellis coded exactly as V.32bis, 16 800 on a 256-point set. The
  **back channel** is differential 8-PSK, three bits a symbol, at 150 baud on
  375 Hz (450 bit/s) or 100 baud on 350 Hz (300 bit/s). The Courier's forward
  pulse is sharp (36 dB down 1400 Hz off the carrier), which leaves the back
  channel's band clear.
- Bits go least significant first. Each DSP word carries one symbol's bits to
  the 80188, which does HDLC framing in software: 0x7E flags, zero insertion,
  CRC-16/X.25, the same framing V.42 uses.
- Error control is MNP inside those frames, with USR additions: a link
  request parameter 0xC0 that agrees HST and the forward rates, optimized
  headers once connected, short data frames, and attention frames that hand
  the forward channel between the ends and change its rate on the fly.
- A call: the answerer sends 2100 Hz and then the forward channel; the caller
  hears 2100 Hz and answers on the back channel. The answering end sends fast
  first.

## Milestone 1: the two channels

`datapump::hst`:

- `ForwardTx` / `ForwardRx`: the forward channel on the existing V.17 engine,
  which is V.32bis's modulation one way with a fixed training. A tenth-order
  560 Hz high-pass guard sits on the transmitter's output and in front of the
  receiver, to keep the two channels apart. Rates 7200 to 16 800 (16 800
  since milestone 4).
- `BackTx` / `BackRx`: the back channel from the firmware's description:
  phase-step table, scrambler 1 + x^-14 + x^-17, both speeds. The pulse
  (root-raised-cosine, 35%) and the 60-symbol preamble are this
  implementation's own.

`crates/datapump/tests/hst_duplex.rs` runs both channels at once over a
simulated two-wire line with loss, hybrid echo and noise, at every rate and
both back-channel speeds, and carries HDLC frames both ways.

## Milestone 2: MNP and the handover

`ec::mnp` is MNP error control as HST carries it: link request, disconnect,
numbered data frames, windowed acknowledgement with go-back-N retransmission,
attention and its acknowledgement. Link setup uses standard headers (the
request is the Courier's template byte for byte, plus USR's parameter 0xC0);
once both ends agree parameter 8 the link moves to the optimized headers the
Courier's receive path reads. Sans I/O, like `ec::lapm`.

`datapump::hst::Session` is one end of a call: both channels, HDLC, MNP, and
the policy on top.

- The answerer holds the forward channel first; the caller is the MNP
  originator and sends its request on the back channel. Everything starts at
  7200 and 450; once 0xC0 is agreed the forward channel retrains at the
  fastest rate both allow, and the back channel drops to 300 if either end
  asked.
- Handover: the back-channel end with more than `turnaround_backlog` octets
  waiting sends attention 0x1R. The holder acknowledges, lets that go, and
  moves to the back channel; the requester drops its back channel, waits
  400 ms and trains the forward one. A minimum hold stops ping-pong.
- A holder with data of its own keeps the forward channel for 4 s after its
  training. A request that comes earlier waits, without an acknowledgement.
  When the data has all been acknowledged, the holder gives the channel up.
- The requester sends no data for up to 3 s after its request, because the back
  channel stops as soon as the acknowledgement comes. On the forward channel it
  first sends an acknowledgement, and then all the frames that the far end has
  not acknowledged.
- A data frame on the back channel has 24 octets at most. A frame of 64 octets
  takes 1.3 s there, and the acknowledgements wait behind it.
- Online fallback and fall-forward: the receiving end watches the forward
  receiver's signal to noise and asks for a new rate with attention 0x3R; the
  holder retrains at it. The Courier changes bits per symbol without
  retraining; the V.17 engine cannot, so this retrains.
- The fallback is off while a handover or retraining is under way. The
  receiver stays in data 150 ms after the far carrier stops, and its signal
  to noise then is of nothing (issue 84).
- Retrain at a rate: attention 0x2R, from either end. The forward holder
  retrains at R when it receives the attention, or when its own attention is
  acknowledged; the other end listens for a training at R. The receiving end
  asks for it when it is at the slowest rate and has lost the line.
  `Session::request_retrain` asks for one at the current rate.
- An attention for a rate that is acknowledged while this end holds the
  forward channel is carried out, so a far end that follows it gets its
  training (issue 84).
- The forward-holding end listens for both back-channel speeds at once, so a
  change of speed needs no coordination.
- A watchdog puts the roles back (answerer forward, caller back) if a handover
  is half lost and an end hears nothing for 5 s.

`crates/datapump/tests/hst_session.rs` calls end to end over the simulated
two-wire line: connection and rate agreement, a download with typing coming
back on the back channel, an upload that takes the forward channel and a
download that takes it back, the 300 bit/s back channel, a noisy line that
falls back and recovers its lost frames (and, with fallback off, nearly
stalls), and a line that clears and climbs back to 14 400.

## Milestone 3: the modem and AT layers

`AT+MS=HST` selects it, and `+MS`'s minimum and maximum rates limit which
forward rates the link request offers (`AT+MS=HST,0,0,9600`). `ATA` and `ATD`
then run `datapump::hst::call::Call`:

- The answerer is quiet for V.25's billing delay (2 s), sends 2100 Hz for
  3.3 s, waits 75 ms, and starts the session holding the forward channel.
- The caller waits for the tone to have been there 400 ms and then gone
  30 ms, and starts the session holding the back channel; as MNP originator
  it sends the link request.
- `CONNECT 14400/ARQ/HST` (or the agreed rate) goes to both terminals once MNP
  is up, after `+ER: ALT` if `+ER=1`. Data mode, `+++` and `ATO` are the
  modem's own; typed octets go into MNP up to a 4 KB backlog.
- `ATH` sends MNP's LD and holds the line a second for it, and the far end
  hangs up on hearing it. A far end that goes silent instead is given up after
  12 s without its carrier, past the 5 s watchdog that puts the roles back.
- Nothing up 60 s after going off hook: `NO ANSWER` if no tone was heard,
  `NO CARRIER` if one was.

The tone lengths are V.25's, not measured from a Courier.

## Milestone 4: 16 800, MNP 5 and USR's frames

These facts come from two sources outside this repository. The first is the
Courier's DSP mask ROM. The second is a later Courier firmware: supervisor
7.1.4, dated 02/25/97. The 06/09/95 image of the earlier milestones was not
found again. The 1997 addresses are in the source.

- **16 800.** The forward channel runs at 16 800 on HST's own 256 points. The
  ROM has them at program word 0x0340. The ROM index is the label of this
  repository's trellis tables with its bits in the opposite order. The ROM's
  12 000 and 14 400 tables agree with that, point for point. At 16 800 the
  closest two points in one trellis subset are eight times as far apart as
  the closest two of all, as at 14 400. `v17::Rate::R16800` is the rate. Only
  HST asks for it. The link request offers rate code 7, and the online
  fallback climbs to it at 30 dB.
- **MNP 5.** LR parameter 9, bit 0, offers it (`09 01 01`). The responder
  keeps the bits that both ends set. The coder is `ec::mnp5`. Its counts
  halve at 0xFE, as the firmware's do.
- **USR's frames.** Once HST is agreed, the link sends and reads these:
  - `08 seq nr credit` and data: data with a piggybacked acknowledgement.
  - `03 nr credit`: an acknowledgement that asks for all frames after `nr`
    again. It goes when data arrives out of order, at most once in 600 ms.
  - A short data frame of 1 to 3 octets: one header octet,
    `(seq mod 16) << 4 | (8 + length)`, and the data. The receiver puts back
    the high bits of `seq` from its own count.
  - The firmware sends short frames from one end only. This implementation
    sends them from the end on the back channel. That is an inference.

`crates/datapump/tests/hst_session.rs` carries a file at each forward rate,
7200 to 16 800, with MNP 5 and without, byte for byte.
`crates/datapump/tests/hst_duplex.rs` runs both channels at 16 800.

## Other makes of modem at the far end (issue 189)

The forward receiver takes V.17's long train and the trainings of other
modems. The known ones, in symbols, are:

| Far end | A/B | C/D | Then | TRN | Scrambler at TRN |
|---|---|---|---|---|---|
| Courier, recorded | 72 | 8 | A C C B | about 189 | carries on |
| Courier firmware, libv90modem | 180 | 72 | - | 200 or 3096 | from zero in libv90modem |

TRN is scrambled ones on the four states, by V.32's Table 4. The recorded
values are from libv90modem's `docs/history/hst-facts.md`.

- **The training is not known in advance.** The receiver reads the first 112
  symbols after the reversal roughly (`dsp::qam::rough`). 24 correct symbols
  of TRN give the scrambler's state, and thus all of TRN (`v17::ones`). Then
  the equaliser is solved on 144 symbols of it. The data starts where the
  symbols are not TRN's.
- **The opening rate is not known in advance.** This implementation opens at
  7200. A Courier and libv90modem open at 9600. The receiver holds the first
  32 symbols of data, and selects the rate whose points are nearest.
- **After the link request.** Such a far end trains again when the rates are
  agreed, also when the rate stays at 9600. The caller listens for that.
- **Rate changes.** Such a far end answers attention 0x3R with a change of
  the bits in a symbol, without a training. The receiver cannot follow that,
  so it asks with 0x2R, which causes a training at the rate. If the training
  comes before the acknowledgement, the receiver listens when the data stops.

`crates/datapump/tests/hst_training.rs` has a transmitter for each of these
trainings, and a call to such a far end. `crates/datapump/tests/hst_replay.rs`
runs the receiver on a recording of a Courier that answers. It trains at
37 dB, and all 116 frames before the Courier's first rate change are correct.

### Uploads to libv90modem

A user of libv90modem made calls to it with this modem, and recorded them. The
calls connected, but an upload of 4096 octets brought 320 or 1024 octets across
in 25 s. The recordings showed these faults, all in this implementation:

| Fault | Result | Correction |
|---|---|---|
| The back channel stopped in the middle of a data frame at a handover. | The far end refused all later frames until the time limit. | Send all unacknowledged frames again after the handover. |
| The holder gave the forward channel up 0.4 s after its training. | Each turn carried 7 frames, for a handover of 2 s. | Keep the channel for 4 s while there is data. |
| The receiver listened only at the rate it had asked for. | libv90modem trains at its own limit, 9600, when asked for 12 000. Nothing was read for some seconds. | Find the rate from the data after each training. |
| Data frames of 64 octets on the back channel. | Acknowledgements came late, and the far end sent its frames again. | Send 24 octets at most. |

- **The rate of a training.** The receiver compares the first 32 symbols of data
  with the points of each rate, 7200 to 16 800. The measure is the distance to
  the nearest point against the space between the points. The rate that was
  asked for has a small advantage.
- **The far end's limit.** A far end that trains below the rate it was asked for
  is not asked for a faster one for 60 s.

`an_upload_and_a_download_share_the_forward_channel` in `hst_training.rs` has a
far end with libv90modem's rules. It carries both files. The code before this
correction does not.

## Not yet

- A call to a real Courier. A Courier on a dual-standard line starts HST from
  V.22bis and a V.42 XID, and that start-up is not here. The forward
  transmitter still sends V.17's 1.4 s train with V.17's pulse. The back
  channel's pulse and preamble are guesses. The handover and fallback timings
  are this implementation's.
- A rate change without a training, in the receiver.
- An answer that opens as a Courier does. The answerer opens at 7200 with
  V.17's train, which earlier versions need.
- 4800. It is uncoded and differential, on four points. The V.17 engine has
  only trellis-coded rates, so 4800 needs a path of its own in the
  transmitter and in the receiver.
- The repeat frames, `seq << 4 | C` and `| D`. Their check sequence covers an
  0xFF that does not go on the line, so `ec::hdlc` cannot read them.
- Automode on a dual-standard answer: falling back to V.32bis or V.22bis
  behind the tone when the caller is not HST. How a Courier selects HST on an
  answer is not read from its firmware. This implementation does not guess
  that start-up.
- USR's own S-registers and `&N` link-rate commands.
