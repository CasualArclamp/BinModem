# V.32terbo: why it is not in BinModem

[Back to the roadmap](../manual/roadmap.md)

V.32terbo is an extension of V.32bis by AT&T (1993). It adds 16 800 and
19 200 bit/s. BinModem does not have it, because no reliable published
document gives the signal.

## What an implementation needs

1. The constellations at 16 800 and 19 200: the points and the bit labels.
2. The trellis code and the number of uncoded bits.
3. The bits of the V.32bis rate signals that say 16 800 and 19 200.
4. Any change to the training.

## What we found

We looked for an AT&T or TIA TR30 document, chip data sheets, patents and
open code. The search was in November 2026.

| Source | What it says |
|---|---|
| [Wikipedia, ITU-T V.32](https://en.wikipedia.org/wiki/ITU-T_V.32) | 19 200 from AT&T Paradyne, based on V.32bis. No reference. |
| [Mindprod glossary](https://www.mindprod.com/jgloss/v32terbo.html) | A larger constellation at the same symbol rate. |
| Trade press, a Digi AT manual | Product names and rates only. |
| [D-Modem PR 41](https://github.com/D-Modem/D-Modem/pull/41) and its [write-up](https://github.com/D-Modem/D-Modem/blob/main/docs/dsp/v32terbo-details.md) | Items 1 to 3, read from symbols in a proprietary object file (`agrsm_core.o`). |

The D-Modem write-up says that there is no public specification. It says
these things:

- The trellis code is the eight-state code of V.32bis, with no change. 16 800
  has five uncoded bits, and 19 200 has six.
- The constellations have 256 and 512 points. The coordinates are only in its
  code (`dsp/qam_tables.cpp`).
- The rate signal uses B13 for 16 800 and B14 for 19 200. These bits are
  reserved in V.32bis.
- Both rates have a non-linear encoder.

We found no spec text from AT&T, TIA or a chip maker. We found no V.32terbo
code in spandsp, slmodem, Asterisk or FreeSWITCH.

## Why we do not use the D-Modem tables

- The tables come from a disassembled proprietary binary, not from a
  published document. Whether such tables are free to copy is an open legal
  question.
- D-Modem is AGPL-3.0. BinModem is GPL-3.0-or-later.
- The only test of the tables is against the same Agere modem.
- The task for this project was to skip V.32terbo if no reliable published
  document gives the constellation, the mapping and the training.

## What would change this

- A published AT&T, Paradyne or TIA document that gives the four items.
- A recording of a real V.32terbo call at 16 800 or 19 200, from which the
  constellation can be measured. With a recording, the D-Modem description
  becomes a claim that we can test, not a claim that we must trust.
