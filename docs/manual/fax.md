# Fax

[Back to the README](../../README.md)

BinModem is also a fax machine. [Sending a fax](../usage.md#sending-a-fax)
gives the procedure.

## Pages

A picture that you load in the Fax window becomes a group 3 page. A PDF
becomes one page for each of its pages, at their printed size. The pages go
out under T.30.

A public fax service over the same VoIP trunk accepts the training check and
confirms the page. A page that the service sends back arrives, and you can
save it as a PDF or a PNG.

## V.29 and V.27 ter

V.29 carries the page at 9600 and 7200. It falls back to V.27 ter at 4800 and
2400. Every point and training sequence of both was read from the figures. The
extracted text changes the square root of two into "2".

One change let the page of a real machine in. The transmitter of that machine
puts twenty milliseconds of silence before every training sequence on purpose.
BinModem had read that silence as the end of the burst.

## V.17

V.17 carries the page at 14 400 down to 7200. It works between two BinModems
and with real fax machines.

## Super G3

Super G3 puts V.8 before the call. It sends the page over the half-duplex mode
of V.34 at up to 33 600. The frames of T.30 go on its 1200 bit/s control
channel.

Super G3 also works between two BinModems, over the delay and the slips of the
VoIP line. A real Super G3 fax has sent a page to a BinModem at 33 600 on 3429
baud, in JBIG. A transmission to a real Super G3 fax was also successful.

## Error correction mode

Between two BinModems the page goes under the error correction mode of T.30.
That mode uses numbered frames. It sends a partial page request for each frame
that the far end could not read.

A tenth of a second of loud noise on a page costs a few frames that are sent
again. The page arrives exactly as it left. Without error correction the same
noise prints as streaks.

Error correction also lets the page go in MMR, the code of T.6. MMR has no
end-of-line codes with which to find its place again. Its size is less than
half of the Modified Huffman that every machine reads.

BinModem draws a page one row at a time as it arrives, as slow-scan television
does.

## Colour and greyscale

BinModem sends and receives greyscale and colour pages. A page goes as T.4
Annex E gives it: a baseline JPEG data stream with CIELAB components, in error
correction mode, at 200 pels to 25.4 mm.

To receive:

- When BinModem answers, its DIS has bit 68 (JPEG coding) and bit 69 (full
  colour mode) of T.30 Table 2. The **Colour** tick box in the Fax window sets
  this offer. It needs **ECM**.
- The page shows in colour as it arrives, with a **JPEG colour** or
  **JPEG grey** badge.
- **Save** writes a PNG in sRGB, or a PDF that contains the JPEG stream as it
  arrived.

To send:

- Load a picture or a PDF. In the **tone** row, select **greyscale** or
  **colour**. The page view then shows the page as it goes.
- The **quality** row sets the size of the JPEG: **small**, **normal** or
  **best**. The size and the time at the fastest rate show beside it.
- The pages go in JPEG only if the DIS of the far end has bit 68. Colour also
  needs bit 69. A far end with bit 68 only gets the pages in greyscale.
- A far end without bit 68 gets the pages of ink, as the **ink** row sets them.
- The **Colour** and **ECM** tick boxes must have a tick.

Colour is tested between two BinModem ends in loopback, not with a real colour
fax machine.
[The colour fax specification](../design/colour-fax/spec.md) lists the clauses.

## T.38

On a SIP call, a fax can change from G.711 audio to T.38. T.38 sends the T.30
frames and the page data as packets, with no modulation. Thus loss and jitter
in the network cannot damage a modem signal.

The change occurs as T.38 Annex D gives it:

1. The call starts as G.711 audio, as every SIP call does.
2. The answering end hears the calling tone (CNG, 1100 Hz) of the far end.
   The calling end hears the V.21 flags of the DIS.
3. The end that hears its tone first sends a re-INVITE. The re-INVITE has one
   `m=image` line with UDPTL and `t38`.
4. The far end accepts. Then both ends send IFP packets in UDPTL datagrams.
   The T.30 call continues from the point where it was.

BinModem also accepts a re-INVITE to T.38 from the far end, but only during a
fax call. If the far end refuses T.38, the call stays on audio. The fax then
goes on V.17, V.29 or V.27 ter, as before.

The T.30 engine connects directly to the IFP indicators and data:

- A V.21 frame or an ECM frame goes as `hdlc-data` and `hdlc-fcs-OK`.
- A page without ECM, and the training check, go as `t4-non-ecm-data`.
- The tones go as the `cng` and `ced` indicators. Each burst starts with the
  indicator of its signal, for example `v21-preamble` or
  `v17-14400-long-training`.
- The packets leave at the bit rate of the modulation that they replace. Thus
  a gateway at the far end gets the data at the rate that it expects.

What BinModem supports:

- The IFP packet in both ASN.1 forms of T.38 Annex A: the 1998 form (version
  0) and the 2002 form (version 1 and higher). BinModem offers version 2. If
  the far end answers with a lower version, BinModem uses that version.
- UDPTL with redundancy, or with the parity FEC of T.38 Annex C. The receiver
  rebuilds a lost packet from either. It puts packets back in order, and it
  waits 100 ms for a gap to fill.
- The rate management `transferredTCF` (T.38 clause 8.2): the training check
  goes across. BinModem refuses `localTCF`.
- The SDP attributes `T38FaxVersion`, `T38MaxBitRate`, `T38FaxRateManagement`,
  `T38FaxMaxBuffer`, `T38FaxMaxDatagram` and `T38FaxUdpEC`. No datagram from
  BinModem is larger than the `T38FaxMaxDatagram` of the far end.

Two settings in `sip.txt` control T.38 for an account:

- `t38 = no` turns T.38 off. Then a fax always goes as audio.
- `t38_ec = none`, `redundancy` or `fec` sets the error correction that
  BinModem offers. The default is `redundancy`.

These items are not supported:

- A call that starts as T.38. BinModem refuses an INVITE that has T.38 and no
  audio.
- Super G3 over T.38 (the V.34 procedures of T.38 clause 10). A fax call that
  offers V.34 does not ask for T.38. If the far end asks for T.38 before
  V.34 starts, BinModem accepts, and the fax goes on V.17 or slower.
- T.38 over RTP or over TCP. Only UDPTL is supported.

### What is tested

- Unit tests check the PER codec against the ASN.1 of T.38 Annex A and the
  examples of clause 7.4. The expected octets come from a calculation by hand
  with the rules of X.691.
- Unit tests check UDPTL against Figure 8, Figure C.1 and clause C.2.2 of
  T.38, and with lost, repeated and reordered datagrams.
- Unit tests check the SDP against Example 1 of T.38 Annex D (Table D.3).
- A loop test runs two BinModem ends over the SIP stack. The call starts as
  audio and changes to T.38. Then three pages go across with ECM at 14 400,
  and each page arrives exactly as it left.
- A loop test lets the answering end offer V.34, as the window does. The
  calling end asks for T.38, and the answering end accepts.
- A third loop test turns T.38 off at the answering end. That end refuses
  the re-INVITE, and the page goes across as audio on V.17.

BinModem has not yet met a real T.38 gateway or ATA. The encodings come from
the Recommendation and not from a capture of another implementation.
