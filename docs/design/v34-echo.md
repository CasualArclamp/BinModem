# V.34 on one pair of wires: the echo canceller

The two directions of a V.34 call use the same band. At 3429 symbols/s the
two carriers are 1829 Hz and 1959 Hz, and each direction fills almost all of
the band between 200 Hz and 3700 Hz. A different carrier in each direction
does not separate them. On a line that brings back the signal of this end,
only an echo canceller can.

V.34 had no canceller. In simulation, with two modems on one line:

| Echo, against the far end | Before | Now |
|---|---|---|
| none | 33 600 bit/s | 33 600 bit/s |
| 30 dB down | 26 400 bit/s | 33 600 bit/s |
| 20 dB down | 14 400 bit/s | 33 600 bit/s |
| 10 dB down | `NO CARRIER` | 33 600 bit/s |
| the same level | `NO CARRIER` | 33 600 bit/s |

On the real VB-Audio cable A, shared by two modems in `modem-loop`, the
echo is 182 ms away. The canceller finds it at both ends and leaves it
89 dB down. The call connects at 33 600 bit/s, with 53 dB of signal to
noise in data mode while both ends send. See
[On the real cable](#on-the-real-cable).

## How it works

The canceller is in `crates/datapump/src/v34/startup.rs`. It is the
canceller of V.32 (`dsp::EchoCanceller`) with three additions.

- **When it learns.** Each end sends its TRN of phase 3 for 1 s, and the far
  end is silent then (V.34 11.3.1). On a network line the TRN is longer.
  See "A network line". The canceller learns only in that time.
- **Where the echo is.** The first run of taps covers 8 ms, for a hybrid. In
  the first half of the TRN, `dsp::EchoFinder` looks for a reflection that
  is farther away, and a second run of taps of 4 ms goes there. The search
  goes to the round trip of phase 2, or to 120 ms if that is longer.
- **The start of the TRN is not used.** The answer modem stops its J when it
  hears the S of the call modem. That silence arrives a round trip later,
  and the J can be in the first part of the TRN of the call modem.

### The fit

The least-mean-squares rule left the echo 33 dB down after 1 s. That is
because the signal does not fill its band equally, and the rule learns the
weak parts of the band slowly. 33 dB is not sufficient for 33 600 bit/s when
the echo is as loud as the far end.

`EchoCanceller::fit` solves the same equations directly from a recording of
the TRN. In simulation it leaves nothing of the echo (more than 100 dB). The
new taps are used only if they leave less of the recording than the old
taps.

### An echo that moves

On a sound card with two clocks, the echo arrives later and later. Taps that
do not move are of no use after some seconds. Taps that follow the echo read
between samples, and that has a cost: 35 dB to 40 dB, not 53 dB.

Thus two cancellers run. One keeps its taps where the fit put them. The
other is a copy that follows drift. Each 0.5 s, the modem compares what each
one leaves of the line. If the copy leaves less in two comparisons in
sequence, the copy becomes the canceller.

In simulation with an echo that moves at 20 parts per million, the call
stays connected, at 9600 bit/s and 24 000 bit/s.

### Phase 4: the call modem hunts for S

The far run of taps is placed in the middle of the TRN. Until then, the
receiver of the call modem hears its own phase 3 at full level, and it
follows that signal. It then did not find the S of the answer modem in
phase 4. The answer modem already hunts for S from nothing after its own
TRN. Now the call modem does the same (`training.rs`).

### A network line

A round trip of 100 ms or more goes through a network (`NETWORK_ECHO` in
`training.rs`). On a SIP trunk the round trip is about 1 s. This end has
no hybrid, and the only echo is the hybrid of the far end, 1 s later.

The echo of TRN comes back one round trip after TRN starts. Before this
change, these faults stopped the canceller:

1. The TRN was 1 s. Its echo started to come back when it ended.
2. The search scored the first half of the TRN. That was the echo of the
   signals before the TRN, or nothing.
3. The canceller removed less than 1 dB, so its taps went back to zero.
   The window showed "taking out -0.0 dB" and "reflection not found".

Now, on a network line:

- The TRN of phase 3 is the round trip plus 1 s, and 2 s at most. The two
  real modems sent up to 1.9 s.
- The search records what goes out from the start of the TRN. It scores
  from one round trip (and the time of the J) after the start, for half of
  the remaining TRN. The other half is for the far taps to learn.
- The canceller keeps a round trip of what went out, so the far taps have
  a history when they are placed (`EchoCanceller::remember`).

On a line of 0.5 s each way with a far echo 16.5 dB down, both ends find
the reflection at 1 s, the fit removes more than 100 dB, and the call
connects at 33 600 bit/s. Before the change, neither end found it.

V.32 had the same faults. PR 106 corrected them for V.32.

#### Double talk

On the SIP trunk to NIST the far echo was 18 dB down while NIST was
silent. When NIST talked, the echo went away: a canceller in the network
took it out. Taps that stay as training made them then put back an echo
that is not on the line.

After training, on a far echo 100 ms or more back, V.34 now does what V.32
does:

- The canceller follows the jumps of the echo, and holds its drift rate at
  zero (`EchoCanceller::hold_drift_rate`). The echo of a network does not
  drift by clocks.
- `NetworkGain` scales the far taps to the echo that is still there. Each
  0.1 s it reads, by correlation, how much of the expected echo is on the
  line.

The first gain rule moved the gain half way to each reading. With the far
end 16 dB louder than the echo, one reading has noise of 0.15 to 0.2. At
33 600 bit/s that noise took signal to noise from 53 dB to between 28 dB
and 48 dB. Now the gain holds still until four readings in a row are more
than 0.5 from it on the same side. It then goes to their mean, or to 0 or
1 if the mean is within 0.25 of them. An echo that goes away is found in
0.4 s. This rule is in `dsp`, so V.32 uses it too.

#### An echo that moves in double talk

On a live V.32bis call to NIST, the far echo was about 950 ms back, 21 dB
under our transmit and 23 dB under the far end. In data it moved in steps:
921 ms, then 931 ms, then 951 ms. On a second call it moved from 958 ms to
1008 ms. The far taps cover 4 ms, so after a step they put back the echo
at the wrong place. The call got worse and retrained two times.

The steps were 159, 317 and 800 samples, which are whole packets of 10 ms.
In the received channel there was no gap, no repeat and no frame error at
the steps. Thus our own jitter buffer did not move, and the counters
`resynced` and `reanchored` of `crates/sip` cannot see these steps. The
step is on the path from us to NIST, which only the echo crosses.

The jump search of the canceller (`search`, 30 ms either way) starts when
what is left rises. With the echo 23 dB under the far end, a step adds
only 1 % to what is left, so the search did not start.

Now the gain readings of `NetworkGain` start a second search
(`search_network`):

1. A reading that puts the echo under the gain starts it. An echo that
   moved is not where the taps read it, so the reading falls by the whole
   gain.
2. From 0.3 s after the start of that reading, and then each 0.1 s up to
   1 s, the search correlates what arrived with the far taps' output at
   each shift, 100 ms either way, by FFT.
3. It takes the best shift of all, or the best shift near whole packets of
   10 ms. Near whole packets there are 20 times fewer shifts for chance to
   select from, so the right shift is clear of the others sooner.

The search moves the taps only when all of these are true:

- The shift explains 20 times the median shift.
- It explains 2 times (1.5 times near whole packets) any other shift
  outside its own peak of 2 ms.
- The echo there is between 0.5 and 1.5 of the echo that the taps expect.
- The old place explains less than 8 times the median, so the echo has
  gone from there. Before the right jumps this was 0 to 5, and before the
  wrong jumps that this rule stops it was 9 to 16.
- The search before found the same shift.

The gain then goes back to 1. A search that finds the echo still at the old
place stops.

Most searches start on chance readings. At 21 dB under the far end, one
reading has noise of about 0.5, so this occurs many times each minute.
These searches find the echo where it was, and stop.

Results:

- **Live recordings.** `far_echo_replay` (ignored, it needs a capture) runs
  the canceller on the sent and received channels. On
  `live-1795862674.wav` it moves by 160 and then by 320 samples, 0.5 s
  after each step. On `live-1795862468.wav` it moves by 800 samples,
  0.65 s after the step. It makes no other jump.
- **V.32bis at 14 400.** The acceptance row `sip_far_echo_steps_in_data`
  has steps of +10 ms and +20 ms, and of +50 ms. Before the change both
  calls stepped down to 4800. Now both hold 14 400 with no retrain.
- **V.34 at 33 600.** `a_far_echo_that_steps_in_double_talk_is_found_again`
  has steps of +10 ms and +20 ms. Before the change the data stopped. Now
  the rates and the data hold.

Limits:

- The search needs about 0.6 s at this level. The data in that time is
  lost.
- At the working SNR of 14 400 (§9.1 of the V.32 acceptance tests),
  reception is 0.03 under the line where a retrain starts. Then 0.6 s of
  an echo at the wrong place always starts a retrain or a renegotiation.
  The acceptance row thus has 3 dB less noise.
- A step of more than 100 ms is not found.

### A line with no echo

A canceller that trained on a line with no echo learned noise. If it
removed less than 1 dB in its training, its taps go back to zero. That is
the rule of V.32.

## V.8: a CJ that did not arrive

CJ is three octets of zeros that the caller sends one time. With a loud
echo, the answer modem read the first two through its own JM and not the
third. It then sent JM until the call ended.

The answer modem now accepts two octets of zeros and then no octet for
67 ms as CJ. No menu has two octets of zeros together.

## On the real cable

`modem-loop --carrier V34 --headroom <gain>` puts two modems on VB-Audio
cable A at 48 kHz. Each hears the sum of the two, 182 ms later.

| Level of each modem | Result |
|---|---|
| 0.45, the earlier default of `modem-loop` | stops in phase 4 at 11 dB of signal to noise |
| 0.25 | 2 of 2 connect at 33 600 bit/s |
| 0.15 | 1 of 2 connect at 33 600 bit/s |
| 0.1, the default of the window | 1 of 3 connect at 33 600 bit/s |

- **0.45 clips.** Each modem sends at 0.707 RMS and peaks near 2. Two of
  them at 0.45 pass full scale. A canceller cannot take out a clipped echo.
  A simulation with the line clipped at 0.5 to 0.7 gives the same 11 dB to
  17 dB. The default of `modem-loop` for V.34 is now 0.25.
- **Every other failure is in phase 2**, before the canceller starts. The
  answer modem does not read the INFO0 of the call modem for more than
  1 s, and the two ends go out of step. In simulation this occurs with a
  cable of 150 ms. It is not in this change.

`V34_ECHO_TRACE=1` prints what the canceller found and fitted, the level
of the line and of what the canceller leaves every 0.1 s, and why a phase 3
or phase 4 stopped.

## What does not work

- Phase 2 on a long cable with a loud echo. See above.
- V.90 and V.92 have no canceller.
- A real telephone line with a hybrid was not tested.

## Tests

`crates/modem/tests/v34_two_wire.rs`: an echo as loud as the far end, an
echo at other distances from the far end, one cable of 62 ms and of 178 ms,
a faint echo, a hybrid, a line with no echo, an echo that moves, and a far
echo on a SIP trunk with a round trip of 1 s, and a far echo that goes away
in double talk, and a far echo that steps in double talk.

`crates/dsp/tests/echo_drift.rs`: a network echo that steps under the far
end, one that stays, and one that goes. The last two must make no jump in
30 s.
