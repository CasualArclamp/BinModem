# K56flex: what the public sources give

[Back to the README](../../README.md)

K56flex is the 56k scheme of Rockwell and Lucent from 1997, before V.90.
BinModem does not have K56flex. This page tells you what we found, and why
K56flex is not in this release.

## The rule for this work

Implement K56flex only from a reliable public description of its signals. Do
not guess a signal.

## What we found

No standard describes K56flex. Rockwell and Lucent did not publish the
signals. Two Rockwell and Lucent implementations were not always compatible.

One public description gives the signals. It is
[`docs/history/k56-facts.md`](https://github.com/georgica/libv90modem/blob/main/docs/history/k56-facts.md)
of libv90modem (GPL-2.0). Its hand-over note is
[`docs/history/k56-handover.md`](https://github.com/georgica/libv90modem/blob/main/docs/history/k56-handover.md).
The facts tag each value with its source:

- The V.8 bis exchange that selects K56flex: CRe, CRd, CL, MS and ACK, with
  a non-standard block. These values come from ITU-T V.8 bis, and from a
  recording of a real K56flex call that Gough Lui published
  ([goughlui.com, 2018](https://goughlui.com/2018/06/10/project-record-a-k56flex-dial-up-modem-connection/)).
- Phase 2, the downstream training (TRN1A, TRN1B, TRN1C, Js, TRN2A), phase
  4, the data mapper, the level tables, robbed bits, pads, rate
  renegotiation and retrain. Most of these values come from D-Modem's study
  of the Motorola SM56 soft modem: a K56flex client.

## Why K56flex is not in this release

- The signal facts come from one client, SM56. libv90modem tested its server
  only against SM56 in an emulator. Nobody has tested it against a Rockwell
  modem, a Lucent modem or a real K56flex server.
- The facts list open questions. Examples: the meaning of some INFO1a and NS
  bits, the training lengths of a real server (they are different from the
  lengths of SM56), the tables of a Lucent client, and a K56flex cleardown.
- With SM56, TRN2A fails on some line models and delays. The cause is not
  known.
- K56flex is a large modulation of its own: V.8 bis signalling, a different
  phase 2 and training, and its own mapper. It is not a change to x2 or V.90.

Thus the description is not reliable enough to build K56flex from it in this
work. We did not write a K56flex signal from guesses.

## What a later work can do

- Build the K56flex server from the facts of libv90modem, with each value
  cited to its tag. Use no code of D-Modem (AGPL-3.0) or of libv90modem.
- Test it against the simulated client that the facts allow, and then
  against a real K56flex modem on a real line. The hand-over note of
  libv90modem lists the calls to make and what to record.
- Until a real modem connects, keep K56flex off by default.

## Sources

| Source | What it gives |
| --- | --- |
| libv90modem, `docs/history/k56-facts.md` and `k56-handover.md` | the signal facts, tagged by source, and the open questions |
| D-Modem, `docs/dsp/k56flex-details.md` | its study of SM56, as libv90modem cites it |
| Gough Lui, "Project: Record a K56flex Dial-Up Modem Connection" | a recording of a real K56flex call, and the `AT&V` report of the modem |
| ITU-T V.8 bis | the signalling that selects K56flex |
