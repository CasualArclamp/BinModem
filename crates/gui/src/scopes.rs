//! Scope painting: waterfall, spectrum, eye and the LED faceplate.

use eframe::egui::{
    Align2, Color32, ColorImage, Context, FontId, Painter, Pos2, Rect, Sense, Stroke, TextureHandle,
    TextureOptions, Ui, Vec2, pos2, vec2,
};

/// Upper edge of the display in Hz. The voiceband ends well below Nyquist, so
/// showing 0-4000 Hz wastes no space and keeps the tone pairs large.
pub const DISPLAY_HZ: f64 = 4000.0;

/// How far apart to put the frequency ticks on a display `span_hz` wide:
/// every 500 Hz on a telephone channel, as it always was, and the round
/// number that gives about as many on anything wider.
pub fn tick_hz(span_hz: f64) -> f64 {
    [500.0, 1000.0, 2000.0, 5000.0, 10_000.0, 20_000.0]
        .into_iter()
        .find(|step| span_hz / step <= 12.0)
        .unwrap_or(50_000.0)
}

/// A frequency as a tick says it: in hertz on a telephone channel, in
/// kilohertz once the ticks are that far apart.
pub fn tick_label(hz: f64, span_hz: f64) -> String {
    if tick_hz(span_hz) >= 1000.0 { format!("{:.0}k", hz / 1000.0) } else { format!("{hz:.0}") }
}

const BACKDROP: Color32 = Color32::from_rgb(12, 14, 18);
const GRID: Color32 = Color32::from_rgb(40, 46, 56);
const TRACE: Color32 = Color32::from_rgb(120, 220, 160);
const LABEL: Color32 = Color32::from_rgb(150, 160, 175);

/// Blue for whatever the calling modem puts on the line, orange for the
/// answering modem, so the two directions can be told apart at a glance.
const CALLING: Color32 = Color32::from_rgb(90, 150, 240);
const ANSWERING: Color32 = Color32::from_rgb(240, 170, 90);
/// A line both directions share, which V.32 onwards is the whole point of.
const SHARED: Color32 = Color32::from_rgb(160, 140, 230);

const BELL103: &[(f64, &str, Color32)] = &[
    (1070.0, "1070 O-space", CALLING),
    (1270.0, "1270 O-mark", CALLING),
    (2025.0, "2025 A-space", ANSWERING),
    (2225.0, "2225 A-mark", ANSWERING),
];

/// V.21 6: channel 1 from the calling modem and channel 2 from the answering
/// one, each a mark below its space.
const V21: &[(f64, &str, Color32)] = &[
    (980.0, "980 C-mark", CALLING),
    (1180.0, "1180 C-space", CALLING),
    (1650.0, "1650 A-mark", ANSWERING),
    (1850.0, "1850 A-space", ANSWERING),
];

/// Bell 212A's carriers are V.22's; its answer tone is Bell 103's mark.
const BELL212: &[(f64, &str, Color32)] = &[
    (1200.0, "1200 calling", CALLING),
    (2225.0, "2225 answer tone", ANSWERING),
    (2400.0, "2400 answering", ANSWERING),
];

/// One band for both ends, and the soft carrier turn-off below it.
const BELL202: &[(f64, &str, Color32)] = &[
    (900.0, "900 turn-off", SHARED),
    (1200.0, "1200 mark", SHARED),
    (2200.0, "2200 space", SHARED),
];

/// V.23's forward channel in the middle of the band, and its backward
/// channel at the bottom (clauses 2 and 4).
const V23: &[(f64, &str, Color32)] = &[
    (390.0, "390 back mark", SHARED),
    (450.0, "450 back space", SHARED),
    (1300.0, "1300 mark", SHARED),
    (1700.0, "1700 space, mode 1", SHARED),
    (2100.0, "2100 space", SHARED),
];

/// The V.26 family's one carrier.
const V26: &[(f64, &str, Color32)] = &[(1800.0, "1800 carrier", SHARED)];

const V22BIS: &[(f64, &str, Color32)] = &[
    (1200.0, "1200 calling", CALLING),
    (2400.0, "2400 answering", ANSWERING),
];

const V32: &[(f64, &str, Color32)] = &[
    // Both directions on the one carrier, which is why V.32 needs an echo
    // canceller where V.22bis needs only a filter.
    (1800.0, "1800 carrier", SHARED),
    // Where the start-up puts its sidebands when it alternates states: the
    // carrier suppressed and these two left standing (5.4).
    (600.0, "600 sideband", SHARED),
    (3000.0, "3000 sideband", SHARED),
];

/// Where to draw tone markers for the modulation actually in use.
///
/// Drawn from the modulation the modem reports rather than fixed, because a
/// marker in the wrong place is worse than none: it invites the eye to read
/// energy that is somewhere else as being where the label says.
pub fn markers(modulation: &str) -> &'static [(f64, &'static str, Color32)] {
    match modulation {
        "Bell 103" => BELL103,
        "V.21" => V21,
        "V.22bis" => V22BIS,
        "Bell 212A" => BELL212,
        "Bell 202" => BELL202,
        "V.23" => V23,
        "V.26" | "V.26 bis" | "V.26 ter" => V26,
        "V.32" | "V.32bis" => V32,
        _ => &[],
    }
}

/// Map a normalised magnitude to a waterfall colour.
///
/// Black through blue, cyan, green, yellow to red: the palette every ham
/// waterfall uses, chosen because weak signals stay visible against the noise
/// floor while strong ones saturate distinctly.
pub(crate) fn heat(v: f32) -> Color32 {
    let v = v.clamp(0.0, 1.0);
    let (r, g, b) = if v < 0.25 {
        let t = v / 0.25;
        (0.0, 0.0, 0.35 + 0.65 * t)
    } else if v < 0.45 {
        let t = (v - 0.25) / 0.20;
        (0.0, t, 1.0)
    } else if v < 0.65 {
        let t = (v - 0.45) / 0.20;
        (0.0, 1.0, 1.0 - t)
    } else if v < 0.85 {
        let t = (v - 0.65) / 0.20;
        (t, 1.0, 0.0)
    } else {
        let t = (v - 0.85) / 0.15;
        (1.0, 1.0 - t, 0.0)
    };
    Color32::from_rgb((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
}

/// A scrolling spectrogram. Newest row at the top.
pub struct Waterfall {
    width: usize,
    height: usize,
    image: ColorImage,
    texture: Option<TextureHandle>,
    /// dB window mapped across the colour ramp.
    pub floor_db: f32,
    pub ceiling_db: f32,
    /// How many hertz the width stands for.
    span_hz: f64,
}

impl Waterfall {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            image: ColorImage::filled([width, height], BACKDROP),
            texture: None,
            floor_db: -90.0,
            ceiling_db: -20.0,
            span_hz: DISPLAY_HZ,
        }
    }

    /// Empty it: every row back to the backdrop.
    pub fn clear(&mut self) {
        self.image.pixels.fill(BACKDROP);
    }

    /// Push one spectrum row, resampling the bins across the display width,
    /// which stands for `span_hz`.
    pub fn push_row(&mut self, bins: &[f32], hz_per_bin: f64, span_hz: f64) {
        if span_hz != self.span_hz {
            // Rows drawn to one scale mean nothing under another.
            self.span_hz = span_hz;
            self.clear();
        }
        let px = &mut self.image.pixels;
        let w = self.width;
        // Scroll everything down by one row, then write the new row at the top.
        px.copy_within(0..(self.height - 1) * w, w);

        let span = self.ceiling_db - self.floor_db;
        for (x, cell) in px.iter_mut().take(w).enumerate() {
            let hz = span_hz * x as f64 / w as f64;
            let bin = (hz / hz_per_bin).round() as usize;
            let db = bins.get(bin).copied().unwrap_or(-120.0);
            *cell = heat((db - self.floor_db) / span);
        }
    }

    /// Paint it, with what it is a picture of written on it: the frequency
    /// along the top, how long ago each row was down the left, and what the
    /// colours stand for down the right. `row_secs` is how long a row lasts,
    /// which only whoever pushes the rows can know.
    pub fn paint(&mut self, ui: &mut Ui, height: f32, modulation: &str, row_secs: f32) {
        let texture = self.texture.get_or_insert_with(|| {
            ui.ctx()
                .load_texture("waterfall", self.image.clone(), TextureOptions::LINEAR)
        });
        texture.set(self.image.clone(), TextureOptions::LINEAR);

        let (response, painter) = allocate(ui, height);
        let rect = response.rect;
        painter.image(
            texture.id(),
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        let span_hz = self.span_hz;
        paint_tone_markers(&painter, rect, false, modulation, span_hz);

        // Frequency along the top: every 500 Hz on a telephone channel.
        let step = tick_hz(span_hz);
        let mut hz = step;
        while hz < span_hz {
            let x = rect.left() + rect.width() * (hz / span_hz) as f32;
            painter.line_segment(
                [pos2(x, rect.top()), pos2(x, rect.top() + 4.0)],
                Stroke::new(1.0, LABEL),
            );
            tag(&painter, pos2(x, rect.top() + 5.0), Align2::CENTER_TOP, tick_label(hz, span_hz), LABEL);
            hz += step;
        }

        // How long ago, down the left: a round step that gives a handful of
        // labels whatever the depth comes to.
        let depth = self.height as f32 * row_secs;
        if depth > 0.5 {
            let step = [1.0f32, 2.0, 5.0, 10.0, 20.0, 30.0, 60.0]
                .into_iter()
                .find(|s| depth / s <= 6.0)
                .unwrap_or(120.0);
            let mut ago = step;
            while ago < depth {
                let y = rect.top() + rect.height() * ago / depth;
                painter.line_segment(
                    [pos2(rect.left(), y), pos2(rect.left() + 5.0, y)],
                    Stroke::new(1.0, LABEL),
                );
                tag(&painter, pos2(rect.left() + 7.0, y), Align2::LEFT_CENTER, format!("-{ago:.0} s"), LABEL);
                ago += step;
            }
        }

        // The colour ramp and the levels at its two ends.
        let bar = Rect::from_min_max(
            pos2(rect.right() - 12.0, rect.top() + 22.0),
            pos2(rect.right() - 4.0, rect.bottom() - 22.0),
        );
        if bar.height() > 40.0 {
            let steps = bar.height() as usize;
            for k in 0..steps {
                let y = bar.top() + k as f32;
                painter.line_segment(
                    [pos2(bar.left(), y), pos2(bar.right(), y)],
                    Stroke::new(1.0, heat(1.0 - k as f32 / steps as f32)),
                );
            }
            painter.rect_stroke(bar, 0.0, Stroke::new(1.0, GRID), eframe::egui::StrokeKind::Outside);
            tag(&painter, pos2(rect.right() - 3.0, bar.top() - 3.0), Align2::RIGHT_BOTTOM, format!("{:.0} dB", self.ceiling_db), LABEL);
            tag(&painter, pos2(rect.right() - 3.0, bar.bottom() + 3.0), Align2::RIGHT_TOP, format!("{:.0} dB", self.floor_db), LABEL);
        }

        // Under the pointer: which frequency, and how long ago.
        if let Some(at) = response.hover_pos() {
            let hz = span_hz * ((at.x - rect.left()) / rect.width()) as f64;
            let ago = depth * (at.y - rect.top()) / rect.height();
            painter.line_segment(
                [pos2(at.x, rect.top()), pos2(at.x, rect.bottom())],
                Stroke::new(1.0, Color32::from_white_alpha(90)),
            );
            painter.line_segment(
                [pos2(rect.left(), at.y), pos2(rect.right(), at.y)],
                Stroke::new(1.0, Color32::from_white_alpha(90)),
            );
            let side = if at.x > rect.center().x { Align2::RIGHT_BOTTOM } else { Align2::LEFT_BOTTOM };
            let dx = if at.x > rect.center().x { -8.0 } else { 8.0 };
            tag(&painter, pos2(at.x + dx, at.y - 6.0), side, format!("{hz:.0} Hz  {ago:.1} s ago"), Color32::WHITE);
        }
        frame_border(&painter, rect);
    }
}

/// A label with a dark plate behind it, so it reads over a waterfall or a
/// trace whatever colour is underneath.
fn tag(painter: &Painter, at: Pos2, anchor: Align2, text: String, colour: Color32) {
    let galley = painter.layout_no_wrap(text, FontId::monospace(10.0), colour);
    let rect = anchor.anchor_size(at, galley.size());
    painter.rect_filled(rect.expand2(vec2(3.0, 1.0)), 0.0, Color32::from_black_alpha(190));
    painter.galley(rect.min, galley, colour);
}

/// What a spectrum says of itself, measured from its bins.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    /// The strongest bin: where it is and how strong.
    pub peak_hz: f64,
    pub peak_db: f32,
    /// What the quiet tenth of the band sits at.
    pub floor_db: f32,
    /// The lowest and highest frequencies with energy within 20 dB of the
    /// peak: the band the signal occupies.
    pub low_hz: f64,
    pub high_hz: f64,
}

/// Measure a spectrum, or None if nothing stands clear of the noise.
///
/// Above 100 Hz only: under that is mains hum and the DC a sound card leaves,
/// and neither is anything a modem sent.
pub fn measure(bins: &[f32], hz_per_bin: f64, span_hz: f64) -> Option<Measured> {
    if hz_per_bin <= 0.0 {
        return None;
    }
    let first = (100.0 / hz_per_bin).ceil() as usize;
    let last = ((span_hz / hz_per_bin) as usize).min(bins.len());
    if last < first + 8 {
        return None;
    }
    let band = &bins[first..last];
    // Rust note: `total_cmp` orders floats including NaN, which `max_by`
    // needs since f32 has no total order of its own.
    let (at, &peak_db) = band.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
    let mut sorted = band.to_vec();
    sorted.sort_by(f32::total_cmp);
    let floor_db = sorted[sorted.len() / 10];
    if peak_db - floor_db < 12.0 {
        return None;
    }
    let edge = (peak_db - 20.0).max(floor_db + 6.0);
    let low = band.iter().position(|&v| v >= edge)?;
    let high = band.iter().rposition(|&v| v >= edge)?;
    let hz = |k: usize| (first + k) as f64 * hz_per_bin;
    Some(Measured { peak_hz: hz(at), peak_db, floor_db, low_hz: hz(low), high_hz: hz(high) })
}

/// The line samples' own figures: the largest, the root mean square, and how
/// many sit at full scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Wave {
    pub peak_db: f32,
    pub rms_db: f32,
    pub clipped: usize,
}

pub fn wave(samples: &[f32]) -> Option<Wave> {
    if samples.is_empty() {
        return None;
    }
    let peak = samples.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    let mean = samples.iter().map(|v| v * v).sum::<f32>() / samples.len() as f32;
    let db = |v: f32| 20.0 * (v + 1e-9).log10();
    Some(Wave {
        peak_db: db(peak),
        rms_db: db(mean.sqrt()),
        clipped: samples.iter().filter(|v| v.abs() >= 0.999).count(),
    })
}

/// The line as an oscilloscope would show it: the last twenty milliseconds,
/// started on a rising zero crossing so a steady tone stands still, and
/// scaled to its own peak -- with the scale written on it, since a trace
/// that fills the box at -40 dBFS and at -3 looks the same.
/// `name` says which signal it is: the line, or the line after the echo
/// canceller.
pub fn oscilloscope(ui: &mut Ui, samples: &[f32], sample_rate: f64, size: Vec2, name: &str) {
    let (response, painter) = ui.allocate_painter(size, Sense::hover());
    let rect = response.rect;
    painter.rect_filled(rect, 0.0, BACKDROP);
    let mid = rect.center().y;
    painter.line_segment([pos2(rect.left(), mid), pos2(rect.right(), mid)], Stroke::new(1.0, GRID));
    for quarter in 1..4 {
        let x = rect.left() + rect.width() * quarter as f32 / 4.0;
        painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], Stroke::new(1.0, GRID));
    }

    let span = ((sample_rate * 0.020) as usize).clamp(2, samples.len().max(2));
    if samples.len() >= span {
        // The latest crossing that still leaves a whole span after it.
        let latest = samples.len() - span;
        let start = (1..=latest)
            .rev()
            .find(|&i| samples[i - 1] < 0.0 && samples[i] >= 0.0)
            .unwrap_or(latest);
        let shown = &samples[start..start + span];
        let peak = shown.iter().fold(1e-4f32, |m, v| m.max(v.abs()));
        let half = rect.height() * 0.5 - 16.0;
        let points: Vec<Pos2> = shown
            .iter()
            .enumerate()
            .map(|(i, v)| {
                pos2(
                    rect.left() + rect.width() * i as f32 / (span - 1) as f32,
                    mid - half * v / peak,
                )
            })
            .collect();
        for pair in points.windows(2) {
            painter.line_segment([pair[0], pair[1]], Stroke::new(1.2, TRACE));
        }
        painter.text(
            pos2(rect.left() + 5.0, rect.bottom() - 3.0),
            Align2::LEFT_BOTTOM,
            format!("full height \u{b1}{peak:.3} of full scale"),
            FontId::monospace(10.0),
            LABEL,
        );
    }
    painter.text(
        pos2(rect.left() + 5.0, rect.top() + 3.0),
        Align2::LEFT_TOP,
        format!("{name}  20 ms  5 ms a division"),
        FontId::monospace(10.0),
        LABEL,
    );
    frame_border(&painter, rect);
}

/// The band a carrier at a time: the bits on each as bars, and the signal
/// to noise they were chosen from as a line over them.
///
/// This is the picture of what a multicarrier mode is for. A line is not one
/// figure; it is good here and poor there, and each carrier is given what
/// its own stretch will bear. The two scales are tied so that the line sits
/// on top of the bars when the loading is what the ratio allows: three
/// decibels a bit, with eight in hand.
pub fn loading(ui: &mut Ui, carriers: &[(f32, f32, f32)], size: Vec2) {
    let (response, painter) = ui.allocate_painter(size, Sense::hover());
    let rect = response.rect;
    painter.rect_filled(rect, 0.0, BACKDROP);
    let plot = Rect::from_min_max(pos2(rect.left() + 2.0, rect.top() + 16.0), pos2(rect.right() - 2.0, rect.bottom() - 16.0));
    // Twenty-four bits is the most a carrier takes: 80 dB on the same axis.
    const MOST_BITS: f32 = 24.0;
    let height_of = |bits: f32| plot.height() * (bits / MOST_BITS).clamp(0.0, 1.0);
    for eighth in 1..3 {
        let y = plot.bottom() - height_of(8.0 * eighth as f32);
        painter.line_segment([pos2(plot.left(), y), pos2(plot.right(), y)], Stroke::new(1.0, GRID));
    }
    let top_hz = carriers.last().map_or(1.0, |c| c.0.max(1.0));
    let most = carriers.iter().fold(0.0f32, |m, c| m.max(c.2));
    let best = carriers.iter().fold(0.0f32, |m, c| m.max(c.1));
    if carriers.len() > 1 {
        let width = (plot.width() / carriers.len() as f32).max(1.0);
        let mut ratio: Vec<Pos2> = Vec::with_capacity(carriers.len());
        for &(hz, snr_db, bits) in carriers {
            let x = plot.left() + plot.width() * hz / top_hz;
            if bits > 0.0 {
                let bar = Rect::from_min_max(pos2(x - width, plot.bottom() - height_of(bits)), pos2(x, plot.bottom()));
                painter.rect_filled(bar, 0.0, TRACE.gamma_multiply(0.55));
            }
            if snr_db > 0.0 {
                // The bits this ratio would bear, on the bars' own scale.
                ratio.push(pos2(x - width * 0.5, plot.bottom() - height_of((snr_db - 8.0) / 3.01)));
            }
        }
        for pair in ratio.windows(2) {
            painter.line_segment([pair[0], pair[1]], Stroke::new(1.2, Color32::from_rgb(240, 200, 90)));
        }
    }
    let khz = top_hz / 1000.0;
    let head = if carriers.len() > 1 {
        format!("bits a carrier  to {khz:.0} kHz")
    } else {
        "bits a carrier".to_owned()
    };
    painter.text(pos2(rect.left() + 5.0, rect.top() + 3.0), Align2::LEFT_TOP, head, FontId::monospace(10.0), LABEL);
    let foot = if carriers.len() > 1 {
        format!("most {most:.0}  line: SNR to {best:.0} dB")
    } else {
        "one carrier: nothing to lay out".to_owned()
    };
    painter.text(pos2(rect.left() + 5.0, rect.bottom() - 3.0), Align2::LEFT_BOTTOM, foot, FontId::monospace(10.0), LABEL);
    frame_border(&painter, rect);
}

/// The echo a canceller has learned: what comes back down the line for one
/// sample sent, over the few milliseconds the canceller covers.
///
/// A clean lead is one spike. A hybrid is a spike with a tail; a room is a
/// mess. What is drawn is the canceller's own picture of the line, so it is
/// also the picture of the canceller finding it: nothing, then a shape out
/// of the noise, then the noise draining out of the shape.
pub fn echo(ui: &mut Ui, response: &[f32], delay_ms: f32, size: Vec2) {
    let (response_area, painter) = ui.allocate_painter(size, Sense::hover());
    let rect = response_area.rect;
    painter.rect_filled(rect, 0.0, BACKDROP);
    let mid = rect.center().y;
    painter.line_segment([pos2(rect.left(), mid), pos2(rect.right(), mid)], Stroke::new(1.0, GRID));
    for quarter in 1..4 {
        let x = rect.left() + rect.width() * quarter as f32 / 4.0;
        painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], Stroke::new(1.0, GRID));
    }
    if response.len() > 1 {
        let peak = response.iter().fold(1e-6f32, |m, v| m.max(v.abs()));
        let half = rect.height() * 0.5 - 16.0;
        let points: Vec<Pos2> = response
            .iter()
            .enumerate()
            .map(|(i, v)| pos2(rect.left() + rect.width() * i as f32 / (response.len() - 1) as f32, mid - half * v / peak))
            .collect();
        for pair in points.windows(2) {
            painter.line_segment([pair[0], pair[1]], Stroke::new(1.2, TRACE));
        }
        painter.text(
            pos2(rect.left() + 5.0, rect.top() + 3.0),
            Align2::LEFT_TOP,
            format!("echo  {delay_ms:.1} ms round"),
            FontId::monospace(10.0),
            LABEL,
        );
        painter.text(
            pos2(rect.left() + 5.0, rect.bottom() - 3.0),
            Align2::LEFT_BOTTOM,
            format!("4 ms shown  peak {peak:.2}"),
            FontId::monospace(10.0),
            LABEL,
        );
    } else {
        painter.text(pos2(rect.left() + 5.0, rect.top() + 3.0), Align2::LEFT_TOP, "echo", FontId::monospace(10.0), LABEL);
        // A delay below nought is a canceller that is there and has found
        // nothing yet, which is not the same as there being none.
        let why = if delay_ms < 0.0 {
            "looking for this end's echo"
        } else {
            "no echo of this end:\na wire each way"
        };
        painter.text(rect.center(), Align2::CENTER_CENTER, why, FontId::monospace(10.0), LABEL);
    }
    frame_border(&painter, rect);
}

/// A level on the ladders' scale: the companding curve, on which the
/// codewords of either law stand about evenly.
fn companded(level: f64) -> f32 {
    ((1.0 + 255.0 * level.clamp(0.0, 1.0)).ln() / 256f64.ln()) as f32
}

/// How far a codeword arrived from where it was sent, as a colour: the
/// backdrop for where it was sent, towards blue for below it and towards
/// orange for above, full at five of its own spreads. Not decibels: the
/// quietest codewords are a few spreads from nought, and noise alone moves
/// them by more decibels than a robbed bit moves the loud ones.
fn deviation_colour(spreads: f32) -> Color32 {
    let t = (spreads / 5.0).clamp(-1.0, 1.0);
    let to = if t < 0.0 { CALLING } else { ANSWERING };
    let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t.abs()) as u8;
    Color32::from_rgb(mix(BACKDROP.r(), to.r()), mix(BACKDROP.g(), to.g()), mix(BACKDROP.b(), to.b()))
}

/// How one of the DIL's answers is to be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grade {
    /// Nothing to judge: what the route is.
    Told,
    Good,
    /// It costs rate, and the call works.
    Poor,
    Bad,
}

impl Grade {
    /// The theme's blue, good, warn and bad. Written out: this file is also
    /// built alone, as an example's module, where there is no theme to ask.
    fn colour(self) -> Color32 {
        match self {
            Self::Told => CALLING,
            Self::Good => Color32::from_rgb(90, 220, 130),
            Self::Poor => Color32::from_rgb(240, 180, 90),
            Self::Bad => Color32::from_rgb(235, 100, 90),
        }
    }
}

/// One box at the foot of the DIL scope.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub name: &'static str,
    pub said: String,
    pub grade: Grade,
}

/// What the DIL comes to, a box a question.
///
/// - law: which, and how many codewords were read. Told, not judged.
/// - noise: the floor of the spread against full scale. Good under -66 dB,
///   which is where the levels of the fast rates still stand apart; bad over
///   -54 dB, where few levels do.
/// - intervals: whether the six read alike. One or two that did not is a
///   robbed bit, which costs rate; more is a route that is not steady.
/// - levels: the codewords that arrived, in every interval, somewhere other
///   than where they were sent: a pad, a conversion between the laws, or
///   something holding the loud ones down.
/// - rate: what the constellations carry. Bad at 33 333 and under, which
///   V.34 does as well without any of this.
pub fn dil_verdicts(probe: &datapump::v90::dil::Probe) -> Vec<Verdict> {
    use datapump::v90::ucode::{self, UCODES};
    const INTERVALS: usize = datapump::v90::INTERVALS;
    let route = &probe.route;
    let read: Vec<usize> = (0..UCODES).filter(|&u| (0..INTERVALS).any(|i| route.readings[i][u] > 0)).collect();
    let law = match probe.law {
        ucode::Law::Mu => "μ-law",
        ucode::Law::A => "A-law",
    };
    let mut verdicts = vec![Verdict { name: "LAW", said: format!("{law} {}", read.len()), grade: Grade::Told }];

    let floor = route.noise_fit(probe.law).map_or_else(|| route.noise(), |(floor, _)| floor.sqrt());
    let db = 20.0 * floor.max(1e-9).log10();
    let grade = if !floor.is_finite() || db > -54.0 {
        Grade::Bad
    } else if db > -66.0 {
        Grade::Poor
    } else {
        Grade::Good
    };
    verdicts.push(Verdict { name: "NOISE", said: if floor.is_finite() { format!("{db:.0} dB") } else { "not read".to_owned() }, grade });

    let odd: Vec<usize> = (0..INTERVALS).filter(|&i| route.moved(i) > 0).collect();
    let (said, grade) = match odd.as_slice() {
        [] => ("alike".to_owned(), Grade::Good),
        [one] => (format!("robbed: {one}"), Grade::Poor),
        [one, two] => (format!("robbed: {one} {two}"), Grade::Poor),
        more => (format!("{} differ", more.len()), Grade::Bad),
    };
    verdicts.push(Verdict { name: "INTERVALS", said, grade });

    let off = read
        .iter()
        .filter(|&&u| {
            let mut levels: Vec<f64> = (0..INTERVALS).filter(|&i| route.readings[i][u] > 0).map(|i| route.levels[i][u]).collect();
            levels.sort_by(f64::total_cmp);
            let spread = route.spread[u];
            spread.is_finite() && (levels[levels.len() / 2] - ucode::level(probe.law, u as u8)).abs() > 5.0 * spread
        })
        .count();
    let (said, grade) = match off {
        0 => ("as sent".to_owned(), Grade::Good),
        n if n * 4 < read.len() => (format!("{n} off"), Grade::Poor),
        n => (format!("{n} off"), Grade::Bad),
    };
    verdicts.push(Verdict { name: "LEVELS", said, grade });

    let (said, grade) = match probe.rate {
        None => ("none".to_owned(), Grade::Bad),
        Some(rate) => (
            format!("{rate}{}", if probe.in_use { "" } else { " asked" }),
            if rate <= 33_333 {
                Grade::Bad
            } else if rate < 44_000 {
                Grade::Poor
            } else {
                Grade::Good
            },
        ),
    };
    verdicts.push(Verdict { name: "RATE", said, grade });
    verdicts
}

/// What a V.90 DIL showed of the route, in three pictures and a line.
///
/// The ladders are the answer: for each of the six data frame intervals,
/// every codeword read as a line at the level it arrived at, long and green
/// if the constellation asked for uses it. A robbed bit is one ladder with
/// half the rungs of the others. The map is why: each codeword in each
/// interval, coloured by how far it arrived from where it was sent, with a
/// mark on the ones the constellation uses. And the dots are what spaced
/// the rungs: each codeword's spread against its level, with the fit the
/// modem took data mode's noise from.
///
/// The mouse over a rung, a cell of the map or a dot picks that codeword out
/// in all three and says what was read of it; anywhere else it says `hint`.
pub fn dil(ui: &mut Ui, probe: &datapump::v90::dil::Probe, size: Vec2, hint: &str) -> eframe::egui::Response {
    use datapump::v90::ucode::{self, UCODES};
    const INTERVALS: usize = datapump::v90::INTERVALS;
    let (response, painter) = ui.allocate_painter(size, Sense::click());
    let rect = response.rect;
    painter.rect_filled(rect, 0.0, BACKDROP);
    let route = &probe.route;
    let font = FontId::monospace(10.0);
    // Whole physical pixels, so that a column a codeword is as wide as its
    // neighbour and a rung is one row of them.
    let ppp = ui.ctx().pixels_per_point();
    let snap = |v: f32| (v * ppp).round() / ppp;
    let px = 1.0 / ppp;
    let read: Vec<usize> = (0..UCODES).filter(|&u| (0..INTERVALS).any(|i| route.readings[i][u] > 0)).collect();
    let used = |i: usize, u: usize| probe.points[i].contains(&(u as u8));
    let moved: Vec<usize> = (0..INTERVALS).map(|i| route.moved(i)).collect();
    // The theme's bad, written out as in `Grade::colour`: red on the
    // interval a robbed bit is in, and on every codeword it moved.
    let warn = Color32::from_rgb(235, 100, 90);

    let body = Rect::from_min_max(pos2(rect.left() + 4.0, rect.top() + 16.0), pos2(rect.right() - 4.0, rect.bottom() - 60.0));
    let split = snap(body.left() + body.width() * 0.40);

    // The ladders.
    let ladders = Rect::from_min_max(body.min, pos2(split - 6.0, body.bottom()));
    painter.text(pos2(rect.left() + 5.0, rect.top() + 3.0), Align2::LEFT_TOP, "DIL  levels, interval 0 to 5", font.clone(), LABEL);
    let top = read.iter().map(|&u| (0..INTERVALS).fold(0.0f64, |m, i| m.max(route.levels[i][u]))).fold(0.0f64, f64::max);
    let full = companded(top).max(0.05) * 1.04;
    let column = ladders.width() / INTERVALS as f32;
    // The codeword under the mouse, and the interval if it is over one.
    let pointer = response.hover_pos();
    let mut picked: Option<(Option<usize>, usize)> = None;
    let mut lanes: Vec<Rect> = Vec::with_capacity(INTERVALS);
    let rung_y = |lane: Rect, i: usize, u: usize| lane.bottom() - 2.0 - (lane.height() - 4.0) * companded(route.levels[i][u]) / full;
    let lit = Color32::from_rgb(240, 244, 250);
    for i in 0..INTERVALS {
        let lane = Rect::from_min_max(
            pos2(snap(ladders.left() + column * i as f32 + 2.0), ladders.top()),
            pos2(snap(ladders.left() + column * (i + 1) as f32 - 2.0), ladders.bottom()),
        );
        frame_border(&painter, lane);
        lanes.push(lane);
        if let Some(at) = pointer.filter(|at| lane.contains(*at)) {
            // The rung nearest the mouse, if one is near.
            picked = read
                .iter()
                .filter(|&&u| route.readings[i][u] > 0)
                .map(|&u| (u, (rung_y(lane, i, u) - at.y).abs()))
                .filter(|r| r.1 <= 5.0)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|r| (Some(i), r.0));
        }
        if moved[i] > 0 {
            // The interval that read apart from the others: a robbed bit.
            painter.rect_stroke(lane, 0.0, Stroke::new(1.0, warn), eframe::egui::StrokeKind::Inside);
        }
        let inset = snap(lane.width() * 0.3);
        // The constellation's rungs last, over any neighbour on the same row.
        for chosen in [false, true] {
            for &u in &read {
                if route.readings[i][u] == 0 || used(i, u) != chosen {
                    continue;
                }
                let y = snap(rung_y(lane, i, u));
                // A codeword this interval read apart from the others is a
                // red rung where it arrived; one of the constellation's that
                // did keeps its green and has red ends.
                let was_moved = route.is_moved(i, u);
                let (colour, inset) = match (chosen, was_moved) {
                    (true, _) => (TRACE, 3.0),
                    (false, true) => (warn, snap(lane.width() * 0.15)),
                    (false, false) => (Color32::from_rgb(70, 80, 96), inset),
                };
                painter.rect_filled(Rect::from_min_max(pos2(lane.left() + inset, y), pos2(lane.right() - inset, y + px)), 0.0, colour);
                if chosen && was_moved {
                    let stub = snap(lane.width() * 0.15);
                    painter.rect_filled(Rect::from_min_max(pos2(lane.left() + 3.0, y), pos2(lane.left() + 3.0 + stub, y + px)), 0.0, warn);
                    painter.rect_filled(Rect::from_min_max(pos2(lane.right() - 3.0 - stub, y), pos2(lane.right() - 3.0, y + px)), 0.0, warn);
                }
            }
        }
        painter.text(
            pos2(lane.center().x, lane.bottom() + 3.0),
            Align2::CENTER_TOP,
            format!("M{}", probe.points[i].len()),
            font.clone(),
            if moved[i] > 0 { warn } else { LABEL },
        );
        if moved[i] > 0 {
            let tag = if lane.width() >= 44.0 { "ROBBED" } else { "RB" };
            let at = pos2(lane.center().x, lane.top() + 2.0);
            let text = painter.layout_no_wrap(tag.to_owned(), font.clone(), BACKDROP);
            let plate = Rect::from_center_size(pos2(at.x, at.y + text.size().y * 0.5), text.size() + vec2(4.0, 0.0));
            painter.rect_filled(plate, 0.0, warn);
            painter.galley(pos2(plate.left() + 2.0, plate.top()), text, BACKDROP);
        }
    }

    // The map: a column a codeword read, a row an interval.
    let right = Rect::from_min_max(pos2(split + 34.0, body.top()), body.max);
    if !read.is_empty() {
        let cell = ((right.width() * ppp / read.len() as f32).floor().max(1.0)) / ppp;
        let map_h = snap((body.height() * 0.36).max(INTERVALS as f32 * 6.0));
        let row = snap(map_h / INTERVALS as f32);
        let map = Rect::from_min_size(right.min, vec2(cell * read.len() as f32, row * INTERVALS as f32));
        painter.text(pos2(map.left(), rect.top() + 3.0), Align2::LEFT_TOP, "arrived against sent  ±5 σ", font.clone(), LABEL);
        let clipped = painter.with_clip_rect(Rect::from_min_max(map.min, pos2(right.right(), map.bottom())));
        for i in 0..INTERVALS {
            let y = map.top() + row * i as f32;
            for (n, &u) in read.iter().enumerate() {
                if route.readings[i][u] == 0 {
                    continue;
                }
                let sent = ucode::level(probe.law, u as u8);
                let arrived = route.levels[i][u];
                let spread = route.spread[u];
                let by = if spread.is_finite() && spread > 0.0 { ((arrived - sent) / spread) as f32 } else { 0.0 };
                let x = map.left() + cell * n as f32;
                clipped.rect_filled(Rect::from_min_max(pos2(x, y), pos2(x + cell, y + row - px)), 0.0, deviation_colour(by));
                if used(i, u) {
                    clipped.rect_filled(Rect::from_min_max(pos2(x, y), pos2(x + cell, y + 2.0 * px)), 0.0, TRACE);
                }
                if route.is_moved(i, u) {
                    // A red line under each codeword the robbed bit moved.
                    clipped.rect_filled(Rect::from_min_max(pos2(x, y + row - 3.0 * px), pos2(x + cell, y + row - px)), 0.0, warn);
                }
            }
            painter.text(
                pos2(map.left() - 4.0, y + row * 0.5),
                Align2::RIGHT_CENTER,
                format!("{i}"),
                font.clone(),
                if moved[i] > 0 { warn } else { LABEL },
            );
        }
        painter.rect_stroke(map.expand(px), 0.0, Stroke::new(px, GRID), eframe::egui::StrokeKind::Outside);
        if let Some(at) = pointer.filter(|at| map.contains(*at)) {
            let n = (((at.x - map.left()) / cell) as usize).min(read.len() - 1);
            let i = (((at.y - map.top()) / row) as usize).min(INTERVALS - 1);
            picked = Some((Some(i), read[n]));
        }
        for (i, _) in moved.iter().enumerate().filter(|m| *m.1 > 0) {
            let y = map.top() + row * i as f32;
            let band = Rect::from_min_max(pos2(map.left(), y), pos2(map.right(), y + row - px));
            painter.rect_stroke(band, 0.0, Stroke::new(1.0, warn), eframe::egui::StrokeKind::Outside);
            if map.right() + 46.0 <= right.right() {
                painter.text(pos2(map.right() + 5.0, y + row * 0.5), Align2::LEFT_CENTER, format!("robbed {}", moved[i]), font.clone(), warn);
            }
        }

        // The spread of each codeword against its level, and the fit.
        let plot = Rect::from_min_max(pos2(right.left(), map.bottom() + 18.0), right.max);
        let caption = route.noise_fit(probe.law).map_or_else(
            || "spread by level".to_owned(),
            |(floor, slope)| format!("spread by level  {:.1e} + {:.2} %", floor.sqrt(), slope.sqrt() * 100.0),
        );
        painter.text(pos2(plot.left(), plot.top() - 14.0), Align2::LEFT_TOP, caption, font.clone(), LABEL);
        painter.rect_filled(plot, 0.0, BACKDROP);
        let spreads: Vec<(f64, f64)> = read
            .iter()
            .filter(|&&u| route.spread[u].is_finite() && route.spread[u] > 0.0)
            .map(|&u| (ucode::level(probe.law, u as u8), route.spread[u]))
            .collect();
        if plot.height() > 20.0 && !spreads.is_empty() {
            let low = spreads.iter().fold(f64::INFINITY, |m, s| m.min(s.1)).log10().floor();
            let high = spreads.iter().fold(0.0f64, |m, s| m.max(s.1)).log10().ceil().max(low + 1.0);
            let y_of = |s: f64| plot.bottom() - plot.height() * (((s.max(1e-12).log10() - low) / (high - low)) as f32).clamp(0.0, 1.0);
            let x_of = |level: f64| plot.left() + plot.width() * (companded(level) / full).clamp(0.0, 1.0);
            for decade in (low as i32)..=(high as i32) {
                let y = snap(y_of(10f64.powi(decade)));
                painter.line_segment([pos2(plot.left(), y), pos2(plot.right(), y)], Stroke::new(px, GRID));
                painter.text(pos2(plot.left() - 4.0, y), Align2::RIGHT_CENTER, format!("1e{decade}"), font.clone(), LABEL);
            }
            if let Some((floor, slope)) = route.noise_fit(probe.law) {
                let steps = 64;
                let curve: Vec<Pos2> = (0..=steps)
                    .map(|k| {
                        // Back from the companded axis to a level.
                        let level = (256f64.powf(f64::from(full) * k as f64 / steps as f64) - 1.0) / 255.0;
                        pos2(plot.left() + plot.width() * k as f32 / steps as f32, y_of((floor + slope * level * level).sqrt()))
                    })
                    .collect();
                painter.line(curve, Stroke::new(1.2, Color32::from_rgb(240, 200, 90)));
            }
            for &(level, spread) in &spreads {
                let at = pos2(snap(x_of(level)), snap(y_of(spread)));
                painter.rect_filled(Rect::from_min_size(at, vec2(2.0 * px, 2.0 * px)), 0.0, TRACE);
            }
            let dot = |u: usize| pos2(x_of(ucode::level(probe.law, u as u8)), y_of(route.spread[u]));
            let has_dot = |u: usize| route.spread[u].is_finite() && route.spread[u] > 0.0;
            if let Some(at) = pointer.filter(|at| plot.contains(*at)) {
                picked = read
                    .iter()
                    .filter(|&&u| has_dot(u))
                    .map(|&u| (u, dot(u).distance(at)))
                    .filter(|d| d.1 <= 10.0)
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|d| (None, d.0));
            }
            if let Some((_, u)) = picked.filter(|p| has_dot(p.1)) {
                painter.circle_stroke(dot(u) + vec2(px, px), 4.0, Stroke::new(1.0, lit));
            }
        }
        frame_border(&painter, plot);
        // The codeword picked, in the map: its column, and its cell.
        if let Some((interval, u)) = picked
            && let Some(n) = read.iter().position(|&r| r == u)
        {
            let x = map.left() + cell * n as f32;
            let column = Rect::from_min_max(pos2(x, map.top()), pos2(x + cell, map.bottom()));
            painter.rect_stroke(column, 0.0, Stroke::new(1.0, lit), eframe::egui::StrokeKind::Outside);
            if let Some(i) = interval {
                let y = map.top() + row * i as f32;
                painter.rect_filled(Rect::from_min_max(pos2(map.left() - 3.0, y), pos2(map.left() - 1.0, y + row - px)), 0.0, lit);
            }
        }
    }
    // And on the ladders: where each interval read it.
    if let Some((_, u)) = picked {
        for (i, lane) in lanes.iter().enumerate().filter(|l| route.readings[l.0][u] > 0) {
            let y = snap(rung_y(*lane, i, u));
            painter.rect_filled(Rect::from_min_max(pos2(lane.left() + 1.0, y - px), pos2(lane.right() - 1.0, y + 2.0 * px)), 0.0, lit);
        }
    }

    // Why this rate and not the next: how far apart the levels stand, in the
    // errors data mode is expected to make, and what is in the next one's way.
    if let Some(why) = probe.why {
        use datapump::v90::dil::Limit;
        let rate = probe.rate.map_or_else(|| "levels".to_owned(), |r| format!("{r}:"));
        let mut said = format!("{rate} {:.1} σ apart ({:.1} wanted)", why.gap, why.wanted);
        let mut colour = LABEL;
        if let Some((next, limit)) = why.next {
            said += &match limit {
                Limit::NotOffered => format!(" · {next}: not offered by the server"),
                Limit::NoLevels => format!(" · {next}: no levels carry it"),
                Limit::TooClose(gap) => format!(" · {next}: {gap:.1} σ, too close"),
                Limit::Open => {
                    colour = Color32::from_rgb(240, 180, 90);
                    format!(" · {next}: has room, not asked for")
                }
            };
        }
        painter
            .with_clip_rect(rect.shrink(4.0))
            .text(pos2(rect.left() + 5.0, rect.bottom() - 33.0), Align2::LEFT_BOTTOM, said, font.clone(), colour);
    }

    // What it comes to: a box a question, coloured by the answer.
    let verdicts = dil_verdicts(probe);
    let gap = 3.0;
    let width = (rect.width() - 8.0 - gap * (verdicts.len() as f32 - 1.0)) / verdicts.len() as f32;
    for (n, verdict) in verdicts.iter().enumerate() {
        let left = snap(rect.left() + 4.0 + (width + gap) * n as f32);
        let lamp = Rect::from_min_max(pos2(left, snap(rect.bottom() - 30.0)), pos2(snap(left + width), snap(rect.bottom() - 4.0)));
        let colour = verdict.grade.colour();
        painter.rect_filled(lamp, 1.0, colour.gamma_multiply(0.22));
        painter.rect_stroke(lamp, 1.0, Stroke::new(1.0, colour), eframe::egui::StrokeKind::Inside);
        let inside = painter.with_clip_rect(lamp.shrink(2.0));
        inside.text(pos2(lamp.left() + 4.0, lamp.top() + 2.0), Align2::LEFT_TOP, verdict.name, font.clone(), colour);
        inside.text(pos2(lamp.left() + 4.0, lamp.bottom() - 2.0), Align2::LEFT_BOTTOM, &verdict.said, font.clone(), Color32::from_rgb(230, 234, 240));
    }
    frame_border(&painter, rect);
    match picked {
        Some((interval, u)) => {
            let sent = ucode::level(probe.law, u as u8);
            let spread = route.spread[u];
            let mut lines = vec![format!("Ucode {u}   sent {sent:.5}   spread {spread:.1e}")];
            for i in (0..INTERVALS).filter(|&i| route.readings[i][u] > 0) {
                let arrived = route.levels[i][u];
                let by = if spread.is_finite() && spread > 0.0 { (arrived - sent) / spread } else { 0.0 };
                lines.push(format!(
                    "{} interval {i}  {arrived:.5}  {by:+5.1} σ{}{}",
                    if interval == Some(i) { ">" } else { " " },
                    if used(i, u) { "  in the constellation" } else { "" },
                    if route.is_moved(i, u) { "  moved" } else { "" },
                ));
            }
            response.on_hover_ui_at_pointer(|ui| {
                ui.label(eframe::egui::RichText::new(lines.join("\n")).monospace().size(11.0));
            })
        }
        None if !hint.is_empty() => response.on_hover_text_at_pointer(hint),
        None => response,
    }
}

fn allocate(ui: &mut Ui, height: f32) -> (eframe::egui::Response, Painter) {
    let size = vec2(ui.available_width(), height);
    ui.allocate_painter(size, Sense::hover())
}

fn frame_border(painter: &Painter, rect: Rect) {
    painter.rect_stroke(
        rect,
        0.0,
        Stroke::new(1.0, GRID),
        eframe::egui::StrokeKind::Inside,
    );
}

/// Vertical lines at the tones the modulation in use lives on, so the eye can
/// find them instantly.
///
/// Bell 103's tones sit 200 Hz apart, which is only a few pixels wide, so the
/// labels are staggered vertically. Drawn on one line they overlap into an
/// unreadable smear.
fn paint_tone_markers(painter: &Painter, rect: Rect, with_text: bool, modulation: &str, span_hz: f64) {
    for (i, (hz, name, colour)) in markers(modulation).iter().enumerate() {
        let x = rect.left() + rect.width() * (*hz / span_hz) as f32;
        painter.line_segment(
            [pos2(x, rect.top()), pos2(x, rect.bottom())],
            Stroke::new(1.0, colour.gamma_multiply(0.55)),
        );
        if with_text {
            let row = (i % 2) as f32;
            painter.text(
                pos2(x + 3.0, rect.top() + 2.0 + row * 11.0),
                Align2::LEFT_TOP,
                name,
                FontId::monospace(9.0),
                *colour,
            );
        }
    }
}

/// What the spectrum scope draws.
pub struct Trace<'a> {
    pub bins: &'a [f32],
    /// The highest each bin has been lately, falling slowly: what a tone
    /// that came and went looked like while it was there.
    pub hold: &'a [f32],
    pub hz_per_bin: f64,
    /// How many hertz the width stands for.
    pub span_hz: f64,
    pub floor: f32,
    pub ceiling: f32,
    pub modulation: &'a str,
    pub measured: Option<Measured>,
}

/// Instantaneous spectrum, with what can be read off it written on it: the
/// peak, the noise floor, the band the signal occupies, and the frequency
/// and level under the pointer.
pub fn spectrum(ui: &mut Ui, height: f32, trace: Trace<'_>) {
    let Trace { bins, hold, hz_per_bin, span_hz, floor, ceiling, modulation, measured } = trace;
    let (response, painter) = allocate(ui, height);
    let whole = response.rect;
    painter.rect_filled(whole, 0.0, BACKDROP);
    // The frequency scale has a strip of its own under the plot, so the
    // numbers are not drawn through the noise floor.
    let rect = Rect::from_min_max(whole.min, pos2(whole.right(), whole.bottom() - 14.0));

    let span = ceiling - floor;
    let y_of = |db: f32| rect.bottom() - rect.height() * ((db - floor) / span).clamp(0.0, 1.0);
    let x_of = |hz: f64| rect.left() + rect.width() * (hz / span_hz) as f32;

    // Horizontal grid every 20 dB, labelled.
    let mut db = (ceiling / 20.0).floor() * 20.0;
    while db >= floor {
        let y = y_of(db);
        painter.line_segment([pos2(rect.left(), y), pos2(rect.right(), y)], Stroke::new(1.0, GRID));
        painter.text(
            pos2(rect.left() + 3.0, y - 1.0),
            Align2::LEFT_BOTTOM,
            format!("{db:.0}"),
            FontId::monospace(9.0),
            LABEL,
        );
        db -= 20.0;
    }
    painter.text(
        pos2(rect.left() + 3.0, rect.bottom() - 2.0),
        Align2::LEFT_BOTTOM,
        "dBFS",
        FontId::monospace(9.0),
        LABEL,
    );
    // Frequency grid and ticks: every 500 Hz on a telephone channel.
    let step = tick_hz(span_hz);
    let mut hz = 0.0;
    while hz <= span_hz {
        let x = x_of(hz);
        painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], Stroke::new(1.0, GRID));
        let (anchor, text) = if hz == 0.0 {
            (Align2::LEFT_BOTTOM, "0 Hz".to_owned())
        } else if hz >= span_hz {
            (Align2::RIGHT_BOTTOM, tick_label(hz, span_hz))
        } else {
            (Align2::CENTER_BOTTOM, tick_label(hz, span_hz))
        };
        painter.text(pos2(x, whole.bottom() - 1.0), anchor, text, FontId::monospace(9.0), LABEL);
        hz += step;
    }
    paint_tone_markers(&painter, rect, true, modulation, span_hz);

    let w = rect.width() as usize;
    let line = |source: &[f32], stroke: Stroke| {
        let points: Vec<Pos2> = (0..w)
            .map(|x| {
                let hz = span_hz * x as f64 / w as f64;
                let bin = (hz / hz_per_bin).round() as usize;
                pos2(rect.left() + x as f32, y_of(source.get(bin).copied().unwrap_or(-120.0)))
            })
            .collect();
        for pair in points.windows(2) {
            painter.line_segment([pair[0], pair[1]], stroke);
        }
    };
    line(hold, Stroke::new(1.0, TRACE.gamma_multiply(0.35)));
    line(bins, Stroke::new(1.2, TRACE));

    if let Some(m) = measured {
        // The noise floor, as a line with its level on it.
        let y = y_of(m.floor_db);
        let faint = Color32::from_rgb(200, 150, 90);
        painter.line_segment(
            [pos2(rect.left(), y), pos2(rect.right(), y)],
            Stroke::new(1.0, faint.gamma_multiply(0.5)),
        );
        tag(&painter, pos2(rect.right() - 4.0, y - 2.0), Align2::RIGHT_BOTTOM, format!("floor {:.0} dB", m.floor_db), faint);

        // The band the signal occupies, bracketed.
        let (a, b) = (x_of(m.low_hz), x_of(m.high_hz));
        let top = rect.top() + 34.0;
        if b - a > 24.0 {
            let stroke = Stroke::new(1.0, Color32::from_rgb(130, 190, 240));
            painter.line_segment([pos2(a, top), pos2(b, top)], stroke);
            painter.line_segment([pos2(a, top - 4.0), pos2(a, top + 4.0)], stroke);
            painter.line_segment([pos2(b, top - 4.0), pos2(b, top + 4.0)], stroke);
            tag(
                &painter,
                pos2((a + b) * 0.5, top + 3.0),
                Align2::CENTER_TOP,
                format!("{:.0} - {:.0} Hz, {:.0} wide", m.low_hz, m.high_hz, m.high_hz - m.low_hz),
                Color32::from_rgb(130, 190, 240),
            );
        }

        // The peak, named where it stands.
        let at = pos2(x_of(m.peak_hz), y_of(m.peak_db));
        painter.circle_stroke(at, 3.5, Stroke::new(1.2, Color32::WHITE));
        let (anchor, dx) = if at.x > rect.center().x { (Align2::RIGHT_CENTER, -8.0) } else { (Align2::LEFT_CENTER, 8.0) };
        tag(
            &painter,
            pos2(at.x + dx, (at.y + 12.0).max(rect.top() + 62.0)),
            anchor,
            format!("peak {:.0} Hz  {:.1} dB  {:.0} over the floor", m.peak_hz, m.peak_db, m.peak_db - m.floor_db),
            Color32::WHITE,
        );
    }

    // Under the pointer: the frequency, and the level of the bin there.
    if let Some(at) = response.hover_pos().filter(|p| rect.contains(*p)) {
        let hz = span_hz * ((at.x - rect.left()) / rect.width()) as f64;
        let level = bins.get((hz / hz_per_bin).round() as usize).copied().unwrap_or(-120.0);
        painter.line_segment(
            [pos2(at.x, rect.top()), pos2(at.x, rect.bottom())],
            Stroke::new(1.0, Color32::from_white_alpha(90)),
        );
        let (anchor, dx) = if at.x > rect.center().x { (Align2::RIGHT_BOTTOM, -8.0) } else { (Align2::LEFT_BOTTOM, 8.0) };
        tag(&painter, pos2(at.x + dx, at.y - 6.0), anchor, format!("{hz:.0} Hz  {level:.1} dBFS"), Color32::WHITE);
    }
    frame_border(&painter, whole);
}

/// Symbol scope, in the style ARDOP uses for its FSK modes.
///
/// A cross of axes with the decision threshold at the centre. Each recovered
/// symbol is drawn as a vertical line on the horizontal axis at its slicer
/// margin: out at the arm tips it was an unambiguous tone, in toward the centre
/// it was a marginal decision. Colour follows the same scale, green at the tips
/// through yellow to red at the middle, so a degrading link is visible as the
/// marks collapsing inward and reddening before any bit errors appear.
///
/// Binary FSK populates only the horizontal axis. The vertical axis is drawn
/// for the four-tone modes to use, where symbols occupy all four arms.
///
/// The same widget serves the phase and quadrature-amplitude modulations: when
/// `constellation` is non-empty it plots those points as a dot scatter against
/// the same cross, which is what every mode above 300 bps will need.
/// The scatter half of the symbol scope: the points, how many the modulation
/// has, and how far they reach.
pub struct Constellation<'a> {
    pub points: &'a [(f32, f32)],
    /// Sets how many arms are drawn: 2 for Bell 103, 16 for V.22bis.
    pub tones: usize,
    /// How far the points reach. One fits the box exactly.
    pub peak: f32,
    /// The points are PCM samples, each with the one before it, rather than
    /// I and Q -- which a reader will take them for unless told -- and this
    /// is how they are to be drawn.
    pub pcm: Option<PcmView>,
}

/// Ways of drawing PCM, which has levels and no plane to put them on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PcmView {
    /// Each sample against the next: a square grid of every pair of levels.
    /// Shows at a glance how many levels there are and whether they are
    /// apart, and nothing about which of them are in trouble.
    #[default]
    Pairs,
    /// The levels up the side and time across: the ladder itself, as an
    /// oscilloscope with a very long memory would have it.
    Ladder,
    /// How far each sample fell from the level it was taken for, against
    /// that level: the whole height is from one decision line to the next.
    /// A clean line is a thin stripe along the middle; noise thickens it,
    /// and a line that treats its large levels worse than its small ones
    /// shows it as a stripe that flares at the ends.
    Error,
}

impl PcmView {
    pub const ALL: [Self; 3] = [Self::Pairs, Self::Ladder, Self::Error];

    pub fn name(self) -> &'static str {
        match self {
            Self::Pairs => "pairs",
            Self::Ladder => "ladder",
            Self::Error => "error by level",
        }
    }
}

pub fn symbol_scope(
    ui: &mut Ui,
    symbols: &[f32],
    dots: Constellation<'_>,
    label: &str,
    quality: Option<u32>,
    height: f32,
) -> eframe::egui::Response {
    let Constellation { points: constellation, tones, peak, pcm } = dots;
    let pairs = pcm.is_some();
    let size = vec2(ui.available_width(), height);
    let (response, painter) = ui.allocate_painter(size, Sense::click());
    let rect = response.rect;
    painter.rect_filled(rect, 0.0, Color32::BLACK);

    let centre = rect.center();
    // Keep the plot square so the two axes share a scale.
    let radius = (rect.width().min(rect.height()) * 0.5) - 12.0;
    let axis = Color32::from_rgb(70, 130, 200);

    let quadrature = tones > 2 || !constellation.is_empty();
    painter.line_segment(
        [pos2(centre.x - radius, centre.y), pos2(centre.x + radius, centre.y)],
        Stroke::new(1.5, axis),
    );
    if quadrature {
        painter.line_segment(
            [pos2(centre.x, centre.y - radius), pos2(centre.x, centre.y + radius)],
            Stroke::new(1.5, axis),
        );
    }
    // Tick at each arm tip: where an ideal symbol should land.
    for dx in [-1.0f32, 1.0] {
        let x = centre.x + dx * radius;
        painter.line_segment(
            [pos2(x, centre.y - 5.0), pos2(x, centre.y + 5.0)],
            Stroke::new(1.0, axis.gamma_multiply(0.8)),
        );
    }

    // Newer symbols are drawn more strongly, so the display shows the present
    // rather than a smear of everything ever received.
    let n = symbols.len().max(1);
    for (i, &v) in symbols.iter().enumerate() {
        let margin = v.abs().min(1.0);
        let x = centre.x + v.clamp(-1.2, 1.2) * radius;
        let fade = 0.30 + 0.70 * (i as f32 / n as f32);
        let half = 7.0 + 5.0 * margin;
        painter.line_segment(
            [pos2(x, centre.y - half), pos2(x, centre.y + half)],
            Stroke::new(3.0, margin_colour(margin).gamma_multiply(fade)),
        );
    }

    // Phase and QAM modulations plot as a dot scatter instead. Points are
    // scaled so a unit-magnitude symbol sits at the arm tip, matching the FSK
    // convention that the tips are where an ideal symbol belongs -- and then
    // shrunk to fit if the constellation reaches further than that, which
    // V.32's thirty-two points do. Eight of them have a coordinate a quarter
    // beyond the box and were being drawn off the edge of it, so a
    // thirty-two-point constellation showed twenty-four dots.
    // PCM's pairs come as the receiver read them and the peak is theirs, so
    // the whole picture is drawn against it, up or down; a constellation is
    // only ever shrunk to fit.
    let fit = if pairs { 1.0 / peak.max(1e-9) } else { 1.0 / peak.max(1.0) };
    let m = constellation.len().max(1);
    let at = |re: f32, im: f32| {
        pos2(
            centre.x + (re * fit).clamp(-1.4, 1.4) * radius,
            centre.y - (im * fit).clamp(-1.4, 1.4) * radius,
        )
    };
    // Every constellation is drawn the same way, whatever the modulation:
    // one colour, faint enough that the symbols landing on a point build up
    // into it, as one mesh rather than thousands of shapes.
    //
    // Colouring each symbol by its distance from the centre, which the
    // smaller constellations used to do, paints the outer ring green and the
    // inner one red on any modulation whose points are not all the same
    // distance out -- which says something about the constellation and
    // nothing about the line. What a reader wants from this scope is the
    // shape of the clusters, and that is what building up shows.
    //
    // The smaller constellations keep 512 symbols against V.34's thousands,
    // so their squares are larger and less faint; otherwise sixteen clusters
    // of thirty-two symbols would be almost invisible beside a V.34 cloud.
    let mut mesh = eframe::egui::Mesh::default();
    let crowded = m > 200;
    // Two or four points -- phase 2's DPSK, a training signal's four -- are a
    // handful of places, and on a clean line every symbol lands on exactly
    // the same pixel of each: a square a pixel or two across, on an axis
    // line, is a scope that looks empty. Those are drawn large and solid.
    // Few points get a larger dot, so that four of them can be found; but
    // not so large that they are blobs, and not when there are thousands of
    // samples behind them: sixteen thousand nine-pixel squares on two levels
    // was a box painted solid.
    let few = tones <= 4;
    let many = constellation.len() > 600;
    let side = if few && !many {
        (radius / 40.0).clamp(2.0, 3.5)
    } else if few {
        (radius / 90.0).clamp(1.0, 1.8)
    } else {
        (radius / 180.0).clamp(1.0, 2.5) * if crowded { 1.0 } else { 1.7 }
    };
    // A dot is a whole number of the screen's own pixels, on the screen's
    // own grid. A square a pixel and a half across, wherever its symbol
    // happened to fall, is spread over two or three pixels at whatever
    // brightness the overlap comes to: thousands of them were a field of
    // blobs of every size, and no two levels a pixel apart could be told
    // from one. And where there are thousands, one pixel each is the most
    // that leaves the shape they make to be seen.
    let pixels = ui.ctx().pixels_per_point();
    let across = if many || crowded { 1.0 } else { (side * pixels).round().max(1.0) };
    let dot = |centre: Pos2| {
        let corner = pos2(
            (centre.x * pixels - across / 2.0).round() / pixels,
            (centre.y * pixels - across / 2.0).round() / pixels,
        );
        Rect::from_min_size(corner, vec2(across / pixels, across / pixels))
    };
    let colour = Color32::from_rgba_unmultiplied(120, 220, 160, if few { 255 } else if crowded { 110 } else { 150 });
    match pcm {
        Some(PcmView::Ladder) => {
            // Oldest on the left; the level is the second of each pair.
            let span = (constellation.len().max(2) - 1) as f32;
            for (i, &(_, level)) in constellation.iter().enumerate() {
                mesh.add_colored_rect(dot(at(2.0 * i as f32 / span - 1.0, level)), colour);
            }
        }
        Some(PcmView::Error) => {
            // The levels sit evenly from minus one to one, so the nearest is
            // a rounding, and half the gap between two is the decision line.
            let steps = tones.max(2) as f32 - 1.0;
            for &(_, level) in constellation {
                let level = level * fit;
                let nearest = ((level * steps + steps) / 2.0).round().clamp(0.0, steps);
                let ideal = (2.0 * nearest - steps) / steps;
                let miss = (level - ideal) * steps;
                mesh.add_colored_rect(
                    dot(pos2(centre.x + ideal * radius, centre.y - miss.clamp(-1.0, 1.0) * radius)),
                    colour,
                );
            }
        }
        _ => {
            for &(re, im) in constellation {
                mesh.add_colored_rect(dot(at(re, im)), colour);
            }
        }
    }
    painter.add(eframe::egui::Shape::mesh(mesh));

    // Always say something. A silent, empty scope gives no way to tell a modem
    // that is not decoding from a display that is not being fed.
    if let Some(view) = pcm {
        // Said on the axes themselves, always: this is not I against Q.
        let faint = Color32::from_rgb(110, 125, 145);
        let (across, up) = match view {
            PcmView::Pairs => ("sample n", "sample n+1"),
            PcmView::Ladder => ("time", "level"),
            // Top and bottom of the box are the decision lines.
            PcmView::Error => ("level", "miss"),
        };
        painter.text(pos2(centre.x + radius - 2.0, centre.y + 4.0), Align2::RIGHT_TOP, across, FontId::monospace(10.0), faint);
        painter.text(pos2(centre.x + 4.0, centre.y - radius + 2.0), Align2::LEFT_TOP, up, FontId::monospace(10.0), faint);
    }
    let (text, colour) = match quality {
        _ if pairs && !constellation.is_empty() => (
            format!("{label} {tones} points, last {} samples", constellation.len()),
            Color32::from_rgb(150, 160, 175),
        ),
        Some(q) => (format!("{label} Quality: {q}"), margin_colour(q as f32 / 100.0)),
        None if tones > 128 && !constellation.is_empty() => (
            format!("{label}  {tones} points, last {} symbols", constellation.len()),
            Color32::from_rgb(150, 160, 175),
        ),
        None if !constellation.is_empty() => (
            format!("{label}  {} points", constellation.len()),
            Color32::from_rgb(150, 160, 175),
        ),
        // T.38 is packets: an empty scope is correct, and it says why.
        None if label == "T.38" => ("T.38  packets, no signal".to_owned(), Color32::from_rgb(150, 160, 175)),
        None => (format!("{label}  no symbols"), Color32::from_rgb(120, 100, 100)),
    };
    painter.text(
        pos2(rect.left() + 6.0, rect.bottom() - 4.0),
        Align2::LEFT_BOTTOM,
        text,
        FontId::monospace(11.0),
        colour,
    );
    frame_border(&painter, rect);
    response
}

/// Green at a full decision margin, through yellow, to red at the threshold.
fn margin_colour(margin: f32) -> Color32 {
    let m = margin.clamp(0.0, 1.0);
    if m > 0.5 {
        let t = (m - 0.5) / 0.5;
        Color32::from_rgb(
            (255.0 * (1.0 - t) + 60.0 * t) as u8,
            (215.0 * (1.0 - t) + 230.0 * t) as u8,
            (60.0 * (1.0 - t) + 90.0 * t) as u8,
        )
    } else {
        let t = m / 0.5;
        Color32::from_rgb(
            (235.0 * (1.0 - t) + 255.0 * t) as u8,
            (60.0 * (1.0 - t) + 215.0 * t) as u8,
            (55.0 * (1.0 - t) + 60.0 * t) as u8,
        )
    }
}

/// One faceplate lamp.
fn lamp(painter: &Painter, centre: Pos2, on: bool, label: &str, hue: Color32) {
    let colour = if on { hue } else { hue.gamma_multiply(0.16) };
    painter.circle_filled(centre, 8.0, colour);
    if on {
        // A soft halo, so a lit lamp reads at a glance.
        painter.circle_filled(centre, 12.0, colour.gamma_multiply(0.25));
    }
    painter.circle_stroke(centre, 8.0, Stroke::new(1.0, GRID));
    painter.text(
        pos2(centre.x, centre.y + 13.0),
        Align2::CENTER_TOP,
        label,
        FontId::monospace(11.0),
        if on { LABEL } else { LABEL.gamma_multiply(0.5) },
    );
}

/// The LED faceplate, in the order a real modem carried the lamps.
pub fn faceplate(ui: &mut Ui, leds: &telemetry::Leds) {
    let size = vec2(ui.available_width(), 52.0);
    let (response, painter) = ui.allocate_painter(size, Sense::hover());
    let rect = response.rect;
    painter.rect_filled(rect, 0.0, BACKDROP);

    let green = Color32::from_rgb(80, 230, 120);
    let amber = Color32::from_rgb(245, 180, 70);
    let red = Color32::from_rgb(235, 100, 90);

    let lamps: [(&str, bool, Color32); 9] = [
        ("MR", leds.mr, green),
        ("TR", leds.tr, green),
        ("SD", leds.sd, amber),
        ("RD", leds.rd, amber),
        ("CD", leds.cd, green),
        ("OH", leds.oh, red),
        ("AA", leds.aa, amber),
        ("HS", leds.hs, green),
        ("EC", leds.ec, green),
    ];

    let step = rect.width() / lamps.len() as f32;
    for (i, (label, on, hue)) in lamps.iter().enumerate() {
        let x = rect.left() + step * (i as f32 + 0.5);
        lamp(&painter, pos2(x, rect.top() + 16.0), *on, label, *hue);
    }
    frame_border(&painter, rect);
}

/// A red lamp of the kind the HST-era modems carried: a small lit oblong
/// rather than a round dome, with its legend underneath.
fn hst_lamp(painter: &Painter, centre: Pos2, on: bool, label: &str) {
    let body = Rect::from_center_size(centre, vec2(15.0, 7.0));
    if on {
        painter.rect_filled(body.expand(4.0), 4.0, HST_RED.gamma_multiply(0.18));
        painter.rect_filled(body, 1.5, HST_RED);
        // The bright core a lit LED has through its lens.
        painter.rect_filled(Rect::from_center_size(centre, vec2(7.0, 2.0)), 1.0, Color32::from_rgb(255, 170, 150));
    } else {
        painter.rect_filled(body, 1.5, Color32::from_rgb(58, 16, 14));
    }
    painter.rect_stroke(body, 1.5, Stroke::new(1.0, Color32::from_rgb(8, 8, 9)), eframe::egui::StrokeKind::Outside);
    painter.text(
        pos2(centre.x, centre.y + 8.0),
        Align2::CENTER_TOP,
        label,
        FontId::proportional(10.0),
        HST_LEGEND,
    );
}

/// A round domed bulb, as the first Courier HST of 1986 carried: a lens
/// that catches the light even when it is out, and a hot centre when lit.
fn hst_bulb(painter: &Painter, centre: Pos2, on: bool, label: &str) {
    let r = 6.5;
    // The bezel ring the lens sits in.
    painter.circle_filled(centre, r + 2.0, Color32::from_rgb(6, 6, 7));
    if on {
        painter.circle_filled(centre, r + 7.0, HST_RED.gamma_multiply(0.10));
        painter.circle_filled(centre, r + 3.5, HST_RED.gamma_multiply(0.22));
        painter.circle_filled(centre, r, HST_RED);
        painter.circle_filled(centre, r * 0.55, Color32::from_rgb(255, 120, 95));
        painter.circle_filled(centre, r * 0.25, Color32::from_rgb(255, 215, 200));
    } else {
        painter.circle_filled(centre, r, Color32::from_rgb(70, 18, 16));
        painter.circle_filled(centre, r * 0.6, Color32::from_rgb(84, 24, 21));
    }
    // The dome's reflection, up and to the left, lit or not.
    painter.circle_filled(
        pos2(centre.x - r * 0.35, centre.y - r * 0.38),
        r * 0.26,
        Color32::from_rgba_unmultiplied(255, 255, 255, if on { 150 } else { 60 }),
    );
    painter.text(
        pos2(centre.x, centre.y + r + 4.0),
        Align2::CENTER_TOP,
        label,
        FontId::proportional(10.0),
        HST_LEGEND,
    );
}

const HST_RED: Color32 = Color32::from_rgb(255, 44, 32);
const HST_LEGEND: Color32 = Color32::from_rgb(196, 198, 202);
const HST_PLATE: Color32 = Color32::from_rgb(20, 20, 23);

/// One lane of the channel strip: a bar from the end that sends on it to the
/// end that hears it, an arrowhead at the hearing end, and while data is
/// moving, marks travelling along it at a speed that goes with its rate.
#[allow(clippy::too_many_arguments)]
fn hst_lane(
    painter: &Painter,
    y: f32,
    left: f32,
    right: f32,
    thick: f32,
    rightward: bool,
    colour: Color32,
    moving: Option<f64>,
    label: &str,
) {
    let head = thick + 5.0;
    let (from, to) = if rightward { (left, right) } else { (right, left) };
    let dir = if rightward { 1.0 } else { -1.0 };
    let shaft_end = to - dir * head;
    painter.line_segment([pos2(from, y), pos2(shaft_end, y)], Stroke::new(thick, colour));
    painter.add(eframe::egui::Shape::convex_polygon(
        vec![pos2(to, y), pos2(shaft_end, y - head * 0.7), pos2(shaft_end, y + head * 0.7)],
        colour,
        Stroke::NONE,
    ));
    if let Some(phase) = moving {
        let span = (shaft_end - from).abs();
        let gap = 22.0;
        let offset = (phase as f32 * gap).rem_euclid(gap);
        let mut d = offset;
        while d < span - 4.0 {
            let x = from + dir * d;
            painter.line_segment(
                [pos2(x, y), pos2(x + dir * 5.0, y)],
                Stroke::new((thick - 2.0).max(1.0), Color32::from_rgb(255, 235, 225)),
            );
            d += gap;
        }
    }
    // The rate, on a tag sitting on the lane itself.
    let galley = painter.layout_no_wrap(label.to_owned(), FontId::monospace(10.0), Color32::from_rgb(240, 240, 244));
    let tag = Rect::from_center_size(pos2((left + right) / 2.0, y), galley.size() + vec2(10.0, 3.0));
    painter.rect_filled(tag, 3.0, Color32::from_rgb(11, 11, 13));
    painter.rect_stroke(tag, 3.0, Stroke::new(1.0, colour), eframe::egui::StrokeKind::Inside);
    painter.galley(tag.center() - galley.size() / 2.0, galley, Color32::PLACEHOLDER);
}

/// The HST front panel: the twelve lamps a Courier-class HST modem carried,
/// in their order, and under them the two channels and which way each is
/// going just now.
///
/// The lamps mean what the Courier manuals say they mean. HS is out while
/// the link is still being set up at the slow speed and lit once the call is
/// up above 2400; AA, at the answering end, goes out when the channels have
/// been reversed and that end is sending on the 450 bit/s back channel; MR
/// blinks through a training, a handover and a rate change; ARQ is lit for an
/// error-controlled call and blinks when a frame goes again.
///
/// `classic` draws the first model's panel, the 1986 9600 instead: round
/// bulbs, TD for SD, and EC and AL where the later ones put SYN and ARQ.
pub fn hst_faceplate(
    ui: &mut Ui,
    leds: &telemetry::Leds,
    hst: Option<&telemetry::HstFace>,
    height: f32,
    classic: bool,
) {
    let size = vec2(ui.available_width(), height);
    let (response, painter) = ui.allocate_painter(size, Sense::hover());
    let rect = response.rect;
    let time = ui.input(|i| i.time);
    let blink = (time * 3.0) as i64 % 2 == 0;
    if hst.is_some() {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(40));
    }

    painter.rect_filled(rect, 5.0, HST_PLATE);
    // A brushed lip along the top edge, and a shadow along the bottom.
    painter.line_segment(
        [pos2(rect.left() + 5.0, rect.top() + 0.5), pos2(rect.right() - 5.0, rect.top() + 0.5)],
        Stroke::new(1.0, Color32::from_rgb(78, 80, 86)),
    );
    painter.line_segment(
        [pos2(rect.left() + 5.0, rect.bottom() - 0.5), pos2(rect.right() - 5.0, rect.bottom() - 0.5)],
        Stroke::new(1.0, Color32::from_rgb(4, 4, 5)),
    );

    // The badge: the name, the two speeds, and where the call has got.
    let badge_w = 112.0_f32.min(rect.width() * 0.28);
    let bx = rect.left() + 12.0;
    painter.text(
        pos2(bx, rect.top() + 8.0),
        Align2::LEFT_TOP,
        "HST",
        FontId::proportional(30.0),
        Color32::from_rgb(236, 236, 240),
    );
    painter.line_segment(
        [pos2(bx, rect.top() + 43.0), pos2(bx + badge_w - 16.0, rect.top() + 43.0)],
        Stroke::new(2.0, HST_RED),
    );
    painter.text(
        pos2(bx, rect.top() + 48.0),
        Align2::LEFT_TOP,
        match hst.filter(|h| h.started) {
            Some(h) => format!("{} / {}", h.forward, h.back),
            None if classic => "9600 / 300".to_owned(),
            None => "14400 / 450".to_owned(),
        },
        FontId::monospace(11.0),
        HST_LEGEND,
    );
    let phase = hst.map_or("ready", |h| h.phase);
    painter.galley(
        pos2(bx, rect.top() + 63.0),
        painter.layout(
            phase.to_owned(),
            FontId::proportional(10.0),
            Color32::from_rgb(140, 142, 150),
            badge_w - 14.0,
        ),
        Color32::PLACEHOLDER,
    );

    // The lamps.
    let lamps_left = rect.left() + badge_w + 6.0;
    let lamps_right = rect.right() - 10.0;
    let linked = hst.is_some_and(|h| h.linked);
    let training = hst.is_some_and(|h| h.started && h.training);
    // The 9600's HS meant 9600; the later ones' meant above 2400.
    let hs = hst.map_or(leds.hs, |h| h.linked && h.forward > if classic { 4800 } else { 2400 });
    let aa = match hst {
        Some(h) if h.linked => h.answering && h.sending_fast,
        Some(h) => h.answering,
        None => leds.aa,
    };
    let arq = match hst {
        Some(h) if h.linked => !(h.retransmitting && blink),
        _ => leds.ec,
    };
    let mr = leds.mr && !(training && blink);
    let lamps: [(&str, bool); 12] = if classic {
        [
            ("HS", hs),
            ("AA", aa),
            ("CD", leds.cd),
            ("OH", leds.oh),
            ("RD", leds.rd),
            ("TD", leds.sd),
            ("TR", leds.tr),
            ("MR", mr),
            ("RS", leds.tr),
            ("CS", leds.mr),
            ("EC", arq),
            // Analog loopback, the self-test: never, here.
            ("AL", false),
        ]
    } else {
        [
        ("HS", hs),
        ("AA", aa),
        ("CD", leds.cd),
        ("OH", leds.oh),
        ("RD", leds.rd),
        ("SD", leds.sd),
        ("TR", leds.tr),
        ("MR", mr),
        ("RS", leds.tr),
        ("CS", leds.mr),
        ("SYN", false),
        ("ARQ", arq),
        ]
    };
    let step = (lamps_right - lamps_left) / lamps.len() as f32;
    for (i, (label, on)) in lamps.iter().enumerate() {
        let x = lamps_left + step * (i as f32 + 0.5);
        if classic {
            hst_bulb(&painter, pos2(x, rect.top() + 15.0), *on, label);
        } else {
            hst_lamp(&painter, pos2(x, rect.top() + 16.0), *on, label);
        }
    }

    // The two channels, between this end and the far one.
    let strip = Rect::from_min_max(pos2(lamps_left, rect.top() + 42.0), pos2(lamps_right, rect.bottom() - 6.0));
    painter.rect_filled(strip, 3.0, Color32::from_rgb(11, 11, 13));
    let end_w = 44.0;
    for (x, text, align) in [
        (strip.left() + 6.0, "HERE", Align2::LEFT_CENTER),
        (strip.right() - 6.0, "FAR", Align2::RIGHT_CENTER),
    ] {
        painter.text(pos2(x, strip.center().y), align, text, FontId::monospace(10.0), HST_LEGEND);
    }
    let (l, r) = (strip.left() + end_w, strip.right() - end_w);
    match hst.filter(|h| h.started) {
        Some(h) => {
            let fast_colour = if training {
                if blink { Color32::from_rgb(245, 170, 60) } else { Color32::from_rgb(150, 100, 40) }
            } else {
                HST_RED
            };
            let back_colour = Color32::from_rgb(200, 70, 60);
            let fast_label = if training { format!("{} training", h.forward) } else { h.forward.to_string() };
            hst_lane(
                &painter,
                strip.top() + 13.0,
                l,
                r,
                6.0,
                h.sending_fast,
                fast_colour,
                (linked && !training).then_some(time * f64::from(h.forward) / 4800.0),
                &fast_label,
            );
            hst_lane(
                &painter,
                strip.bottom() - 11.0,
                l,
                r,
                2.0,
                !h.sending_fast,
                back_colour,
                linked.then_some(time * f64::from(h.back) / 300.0),
                &h.back.to_string(),
            );
        }
        None => {
            let dim = Color32::from_rgb(52, 52, 58);
            let mid = strip.center().y;
            painter.line_segment([pos2(l, mid - 7.0), pos2(r, mid - 7.0)], Stroke::new(6.0, dim));
            painter.line_segment([pos2(l, mid + 9.0), pos2(r, mid + 9.0)], Stroke::new(2.0, dim));
            let words = if hst.is_some() { "answer tone" } else { "no call" };
            painter.text(strip.center(), Align2::CENTER_CENTER, words, FontId::monospace(10.0), HST_LEGEND);
        }
    }
}

/// A horizontal level meter in dBFS.
pub fn level_meter(ui: &mut Ui, db: f32) {
    let size = vec2(ui.available_width(), 14.0);
    let (response, painter) = ui.allocate_painter(size, Sense::hover());
    let rect = response.rect;
    painter.rect_filled(rect, 0.0, BACKDROP);

    let (floor, ceiling) = (-60.0f32, 0.0f32);
    let t = ((db - floor) / (ceiling - floor)).clamp(0.0, 1.0);
    let filled = Rect::from_min_size(rect.min, vec2(rect.width() * t, rect.height()));
    // Green up to -12 dBFS, amber to -3, red above: a modem receiving above
    // -10 dBFS is almost certainly clipping somewhere upstream.
    let colour = if db > -3.0 {
        Color32::from_rgb(235, 90, 80)
    } else if db > -12.0 {
        Color32::from_rgb(240, 180, 70)
    } else {
        Color32::from_rgb(80, 210, 120)
    };
    painter.rect_filled(filled, 0.0, colour);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        format!("{db:.1} dBFS"),
        FontId::monospace(10.0),
        Color32::from_rgb(230, 235, 240),
    );
    frame_border(&painter, rect);
}

/// Repaint continuously while a call is running, so the waterfall scrolls.
pub fn request_animation(ctx: &Context) {
    ctx.request_repaint_after(std::time::Duration::from_millis(16));
}


#[cfg(test)]
mod tests {
    use super::*;

    /// The mouse over a rung of the DIL's ladders gets that codeword's
    /// readout, and off every rung, map and dot gets the hint.
    #[test]
    fn the_mouse_on_a_rung_of_the_dil_scope_reads_the_codeword_out() {
        use datapump::v90::dil::{Probe, Route};
        use datapump::v90::ucode::Law;
        use eframe::egui;
        let probe = Probe {
            law: Law::Mu,
            route: Route::clean(Law::Mu, 2e-4),
            points: std::array::from_fn(|_| vec![40, 60, 80]),
            rate: Some(40_000),
            in_use: true,
            why: None,
        };
        fn texts(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                _ => {}
            }
        }
        // What the window says with the mouse held still at `at`.
        let said_at = |at: egui::Vec2| {
            let ctx = egui::Context::default();
            let mut said = Vec::new();
            for frame in 0..4 {
                let mut input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 600.0))),
                    time: Some(f64::from(frame)),
                    ..Default::default()
                };
                if frame == 0 {
                    input.events.push(egui::Event::PointerMoved(pos2(0.0, 0.0) + at));
                }
                let mut origin = pos2(0.0, 0.0);
let mut output = ctx.run_ui(input, |ui| {
                    origin = dil(ui, &probe, vec2(800.0, 500.0), "the hint").rect.min;
                });
                output.textures_delta.clear();
                if frame == 0 {
                    // Now that it is known where the scope is: onto it.
                    let mut input = egui::RawInput { time: Some(0.5), ..Default::default() };
                    input.events.push(egui::Event::PointerMoved(origin + at));
                    let mut moved = ctx.run_ui(input, |ui| {
                        dil(ui, &probe, vec2(800.0, 500.0), "the hint");
                    });
                    moved.textures_delta.clear();
                }
                said.clear();
                output.shapes.iter().for_each(|s| texts(&s.shape, &mut said));
            }
            said.join("\n")
        };
        // The first ladder, part of the way up, where the rungs are close.
        let on_a_rung = said_at(vec2(30.0, 250.0));
        assert!(on_a_rung.contains("Ucode") && on_a_rung.contains("> interval 0"), "{on_a_rung}");
        // The title line, above everything.
        let off = said_at(vec2(300.0, 6.0));
        assert!(off.contains("the hint") && !off.contains("Ucode"), "{off}");
    }

    /// A clean quiet route is green all along, and a noisy one that carries
    /// only V.34's rates is not.
    #[test]
    fn the_dil_s_boxes_tell_a_good_route_from_a_bad_one() {
        use datapump::v90::dil::{Probe, Route};
        use datapump::v90::ucode::Law;
        let probe = |noise: f64, rate: u32| Probe {
            law: Law::Mu,
            route: Route::clean(Law::Mu, noise),
            points: Default::default(),
            rate: Some(rate),
            in_use: true,
            why: None,
        };
        let grades = |p: &Probe| dil_verdicts(p).iter().map(|v| v.grade).collect::<Vec<_>>();
        assert_eq!(grades(&probe(2e-4, 53_333)), [Grade::Told, Grade::Good, Grade::Good, Grade::Good, Grade::Good]);
        assert_eq!(grades(&probe(1e-3, 38_666)), [Grade::Told, Grade::Poor, Grade::Good, Grade::Good, Grade::Poor]);
        assert_eq!(grades(&probe(4e-3, 28_000)), [Grade::Told, Grade::Bad, Grade::Good, Grade::Good, Grade::Bad]);
        // A pad: every loud codeword a tenth low, in every interval alike.
        let mut padded = probe(2e-4, 46_666);
        for row in &mut padded.route.levels {
            for level in row.iter_mut() {
                *level *= 0.9;
            }
        }
        let boxes = dil_verdicts(&padded);
        assert_eq!(boxes[2].grade, Grade::Good, "{boxes:?}");
        assert_ne!(boxes[3].grade, Grade::Good, "{boxes:?}");
    }

    #[test]
    fn a_tone_is_measured_where_it_stands() {
        // 512 bins of 7.8125 Hz: noise at -90, one tone at 2225 Hz and -30.
        let hz_per_bin: f64 = 4000.0 / 512.0;
        let mut bins = vec![-90.0f32; 512];
        let tone = (2225.0f64 / hz_per_bin).round() as usize;
        bins[tone] = -30.0;
        bins[tone - 1] = -42.0;
        bins[tone + 1] = -42.0;
        let m = measure(&bins, hz_per_bin, DISPLAY_HZ).expect("a tone 60 dB over the noise");
        assert!((m.peak_hz - 2225.0).abs() < hz_per_bin, "peak at {}", m.peak_hz);
        assert_eq!(m.peak_db, -30.0);
        assert_eq!(m.floor_db, -90.0);
        assert!(m.low_hz < m.peak_hz && m.peak_hz < m.high_hz);
        assert!(m.high_hz - m.low_hz < 4.0 * hz_per_bin, "{} wide", m.high_hz - m.low_hz);
    }

    #[test]
    fn silence_measures_as_nothing() {
        assert_eq!(measure(&[-120.0; 512], 4000.0 / 512.0, DISPLAY_HZ), None);
    }

    #[test]
    fn a_wider_display_gets_ticks_to_suit_and_a_telephone_keeps_its_own() {
        assert_eq!(tick_hz(DISPLAY_HZ), 500.0);
        assert_eq!(tick_label(1500.0, DISPLAY_HZ), "1500");
        assert_eq!(tick_hz(24_000.0), 2000.0);
        assert_eq!(tick_label(20_000.0, 24_000.0), "20k");
        assert_eq!(tick_hz(96_000.0), 10_000.0);
        assert_eq!(tick_label(80_000.0, 96_000.0), "80k");
        assert_eq!(measure(&[], 7.8, DISPLAY_HZ), None);
    }

    #[test]
    fn a_full_scale_sine_has_three_decibels_of_crest() {
        let samples: Vec<f32> = (0..800).map(|i| (i as f32 * 0.25).sin()).collect();
        let w = wave(&samples).unwrap();
        assert!(w.peak_db.abs() < 0.1, "peak {}", w.peak_db);
        assert!((w.peak_db - w.rms_db - 3.01).abs() < 0.1, "crest {}", w.peak_db - w.rms_db);
        assert_eq!(wave(&[]), None);
    }
}
