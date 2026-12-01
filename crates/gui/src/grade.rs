//! Grades for the figures in the distant panel.
//!
//! The panel shows rows of text from the modem. This module finds the figures
//! in a row and gives each one a grade: blue for the best, then green, yellow
//! and red. The panel marks a row with the colour of its worst figure.
//!
//! The rows are text, so the grader reads text. Each rule names the row it
//! applies to. A row that no rule knows gets no badge.

use std::ops::Range;

use eframe::egui::{self, Color32, FontId, RichText};

/// How good a figure is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grade {
    // In order, so that the worst of a row is its largest.
    Best,
    Good,
    Fair,
    Poor,
}

impl Grade {
    /// Blue, green, yellow or red.
    pub fn colour(self) -> Color32 {
        match self {
            Self::Best => Color32::from_rgb(90, 170, 240),
            Self::Good => Color32::from_rgb(90, 220, 130),
            Self::Fair => Color32::from_rgb(235, 205, 90),
            Self::Poor => Color32::from_rgb(235, 100, 90),
        }
    }
}

/// What the colours mean, for a hover text.
pub const LEGEND: &str = "blue: best    green: good    yellow: fair    red: poor";

type Span = (Range<usize>, Grade);

/// Each "<number><unit>" in the text: where the number is, where the unit
/// ends, and the number.
fn figures(value: &str, unit: &str) -> Vec<(Range<usize>, usize, f64)> {
    let mut found = Vec::new();
    for (at, _) in value.match_indices(unit) {
        let end = at + unit.len();
        if value[end..].chars().next().is_some_and(char::is_alphanumeric) {
            continue;
        }
        let start = value[..at]
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_digit() || matches!(c, '.' | '+' | '-'))
            .last()
            .map_or(at, |(i, _)| i);
        if let Ok(n) = value[start..at].parse::<f64>() {
            found.push((start..at, end, n));
        }
    }
    found
}

/// Grade each "<number><unit>". The badge holds the unit too.
fn with_unit(spans: &mut Vec<Span>, value: &str, unit: &str, scale: fn(f64) -> Grade) {
    spans.extend(figures(value, unit).into_iter().map(|(number, end, n)| (number.start..end, scale(n))));
}

/// Grade each number that the words follow. The badge holds the number only.
fn before(spans: &mut Vec<Span>, value: &str, words: &str, scale: fn(f64) -> Grade) {
    spans.extend(figures(value, words).into_iter().map(|(number, _, n)| (number, scale(n))));
}

/// Each place the word is in the text as a word of its own.
fn words(value: &str, word: &str) -> Vec<Range<usize>> {
    value
        .match_indices(word)
        .map(|(at, _)| at..at + word.len())
        .filter(|r| {
            let before = value[..r.start].chars().next_back();
            let after = value[r.end..].chars().next();
            !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
        })
        .collect()
}

fn word(spans: &mut Vec<Span>, value: &str, text: &str, grade: Grade) {
    spans.extend(words(value, text).into_iter().map(|r| (r, grade)));
}

/// Data rates in bit/s, on one scale for all modulations.
fn data_rate(n: f64) -> Grade {
    match n {
        n if n >= 31200.0 => Grade::Best,
        n if n >= 19200.0 => Grade::Good,
        n if n >= 9600.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

/// Downstream rates of V.90 and V.92.
fn pcm_rate(n: f64) -> Grade {
    match n {
        n if n >= 48000.0 => Grade::Best,
        n if n >= 40000.0 => Grade::Good,
        n if n >= 32000.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

/// V.34's symbol rates.
fn symbol_rate(n: f64) -> Grade {
    match n {
        n if n >= 3429.0 => Grade::Best,
        n if n >= 3200.0 => Grade::Good,
        n if n >= 2743.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

/// Signal to noise in dB. 38 dB is about the most a G.711 line gives, and
/// enough for 33 600 bit/s.
fn snr(n: f64) -> Grade {
    match n {
        n if n >= 38.0 => Grade::Best,
        n if n >= 33.0 => Grade::Good,
        n if n >= 28.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

fn round_trip(ms: f64) -> Grade {
    match ms {
        n if n <= 100.0 => Grade::Best,
        n if n <= 300.0 => Grade::Good,
        n if n <= 800.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

/// How far under its nominal level this end sends. The far end asks for a
/// large reduction when the echo or a non-linear line troubles its receiver.
fn power_down(db: f64) -> Grade {
    match db {
        n if n <= 2.0 => Grade::Best,
        n if n <= 6.0 => Grade::Good,
        n if n <= 10.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

fn offset(hz: f64) -> Grade {
    match hz.abs() {
        n if n <= 0.5 => Grade::Best,
        n if n <= 2.0 => Grade::Good,
        n if n <= 5.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

fn clock(ppm: f64) -> Grade {
    match ppm.abs() {
        n if n <= 10.0 => Grade::Best,
        n if n <= 50.0 => Grade::Good,
        n if n <= 100.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

fn slips(n: f64) -> Grade {
    match n {
        n if n < 1.0 => Grade::Best,
        n if n <= 1.0 => Grade::Good,
        n if n <= 5.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

/// Counts of a thing that is small trouble: a rate renegotiation.
fn few(n: f64) -> Grade {
    match n {
        n if n <= 1.0 => Grade::Good,
        n if n <= 3.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

/// Counts of a thing that is large trouble: a retrain.
fn retrains(n: f64) -> Grade {
    if n <= 1.0 { Grade::Fair } else { Grade::Poor }
}

fn frame_size(n: f64) -> Grade {
    match n {
        n if n >= 256.0 => Grade::Best,
        n if n >= 128.0 => Grade::Good,
        _ => Grade::Fair,
    }
}

fn window(n: f64) -> Grade {
    match n {
        n if n >= 32.0 => Grade::Best,
        n if n >= 15.0 => Grade::Good,
        n if n >= 8.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

/// The share of the line that error control's window lets through.
fn share_carried(percent: f64) -> Grade {
    match percent {
        n if n >= 80.0 => Grade::Good,
        n if n >= 50.0 => Grade::Fair,
        _ => Grade::Poor,
    }
}

fn trellis(n: f64) -> Grade {
    match n {
        n if n >= 64.0 => Grade::Best,
        n if n >= 32.0 => Grade::Good,
        _ => Grade::Fair,
    }
}

fn training_points(n: f64) -> Grade {
    if n >= 16.0 { Grade::Best } else { Grade::Good }
}

/// The control channel of a Super G3 fax: 2400 is its most.
fn control_rate(n: f64) -> Grade {
    if n >= 2400.0 { Grade::Best } else { Grade::Good }
}

/// A modulation in V.8's menu, by the rate it can reach.
fn modulation(name: &str) -> Option<Grade> {
    let has = |w: &str| !words(name, w).is_empty();
    if ["V.92", "V.91", "V.90", "V.34"].into_iter().any(has) {
        Some(Grade::Best)
    } else if has("V.32bis") || has("V.17") {
        Some(Grade::Good)
    } else if has("V.32") || has("V.29") {
        Some(Grade::Fair)
    } else if name.starts_with("V.") || name.starts_with("Bell") {
        Some(Grade::Poor)
    } else {
        None
    }
}

/// The graded parts of a row's text, in order, none over another.
fn spans(key: &str, value: &str) -> Vec<Span> {
    let mut s = Vec::new();
    match key {
        "modulations" => {
            let mut at = 0;
            for item in value.split(", ") {
                if let Some(grade) = modulation(item) {
                    s.push((at..at + item.len(), grade));
                }
                at += item.len() + 2;
            }
        }
        "V.8 protocol" => word(&mut s, value, "LAPM", Grade::Best),
        "answered" => {
            if value.starts_with("E NUL") || value == "nothing" {
                s.push((0..value.len(), Grade::Poor));
            } else if value.starts_with("text") {
                word(&mut s, value, "no V.42", Grade::Poor);
            } else if let Some(end) = value.find(',').filter(|_| !value.contains("reserved")) {
                s.push((0..end, Grade::Best));
            }
        }
        "frame size" => with_unit(&mut s, value, " octets", frame_size),
        "window" => with_unit(&mut s, value, " frames", window),
        "most carried" => with_unit(&mut s, value, " %", share_carried),
        "check sequence" => {
            word(&mut s, value, "32 bit", Grade::Best);
            word(&mut s, value, "16 bit", Grade::Good);
        }
        "selective reject" => word(&mut s, value, "offered", Grade::Best),
        "compression offered" | "compression" => {
            word(&mut s, value, "V.44", Grade::Best);
            word(&mut s, value, "V.42bis", Grade::Good);
            if value.starts_with("none") {
                s.push((0..value.len(), Grade::Poor));
            }
        }
        "XID" => word(&mut s, value, "none received", Grade::Poor),
        "V.34 phase 2" => {
            word(&mut s, value, "done", Grade::Best);
            word(&mut s, value, "stopped", Grade::Poor);
        }
        "V.34 far end" => {
            with_unit(&mut s, value, " symbols/s", symbol_rate);
            word(&mut s, value, "1664 points", Grade::Best);
            word(&mut s, value, "3429 not allowed", Grade::Fair);
        }
        "round trip" => with_unit(&mut s, value, " ms", round_trip),
        "probed line" => {
            // The first dB figure is the median SNR. The others are gains.
            if let Some((number, end, n)) = figures(value, " dB").into_iter().next() {
                let start = if value.starts_with("SNR ") { 0 } else { number.start };
                s.push((start..end, snr(n)));
            }
            with_unit(&mut s, value, " Hz offset", offset);
        }
        "V.34 to this end" | "V.34 from this end" | "INFO1a" => {
            with_unit(&mut s, value, " symbols/s", symbol_rate);
            with_unit(&mut s, value, " bit/s", data_rate);
            word(&mut s, value, "unusable", Grade::Poor);
        }
        "V.34 phases 3 and 4" => {
            if value.starts_with("done") {
                let grade = if value.ends_with("in data mode") {
                    Grade::Best
                } else if value.ends_with("cleardown") {
                    Grade::Good
                } else {
                    Grade::Fair
                };
                s.push((0..4, grade));
            }
            word(&mut s, value, "stopped", Grade::Poor);
        }
        "V.34 renegotiated" | "V.34 frames found" => {
            before(&mut s, value, " times", few);
            before(&mut s, value, " time", few);
        }
        "V.34 retrained" => {
            before(&mut s, value, " times", retrains);
            before(&mut s, value, " time", retrains);
        }
        "V.34 trained" | "page trained to" => {
            with_unit(&mut s, value, " dB", snr);
            word(&mut s, value, "not reached", Grade::Poor);
            with_unit(&mut s, value, " ppm", clock);
            with_unit(&mut s, value, " slips", slips);
            with_unit(&mut s, value, " slip", slips);
            before(&mut s, value, " times", retrains);
            before(&mut s, value, " time", retrains);
        }
        "V.34 J" => with_unit(&mut s, value, " points", training_points),
        "V.34 far MP" | "V.34 our MP" => {
            before(&mut s, value, " call to answer", data_rate);
            before(&mut s, value, " answer to call", data_rate);
            with_unit(&mut s, value, "-state trellis", trellis);
        }
        "V.34 rates" => {
            with_unit(&mut s, value, " bit/s", data_rate);
            before(&mut s, value, " from it", data_rate);
        }
        "V.34 far INFO0" => {
            word(&mut s, value, "cannot reduce its power", Grade::Fair);
            word(&mut s, value, "the same symbol rate", Grade::Good);
        }
        "V.34 far INFO1" | "V.34 our INFO1" => with_unit(&mut s, value, " Hz off", offset),
        "V.34 auxiliary" => {
            word(&mut s, value, "on", Grade::Best);
            word(&mut s, value, "off", Grade::Good);
        }
        "V.34 power" => with_unit(&mut s, value, " dB under", power_down),
        "INFO0d" | "INFO0a" | "PCM" => {
            word(&mut s, value, "V.92", Grade::Best);
            word(&mut s, value, "V.90", Grade::Good);
        }
        "INFO1d" => with_unit(&mut s, value, " Hz offset", offset),
        "Jd" => {
            with_unit(&mut s, value, " bit/s", pcm_rate);
            word(&mut s, value, "no rate", Grade::Poor);
        }
        "primary channel" => {
            with_unit(&mut s, value, " bit/s", data_rate);
            with_unit(&mut s, value, " baud", symbol_rate);
            word(&mut s, value, "no rate yet", Grade::Poor);
        }
        "control channel" => {
            with_unit(&mut s, value, " bit/s", control_rate);
            before(&mut s, value, " retrains", retrains);
            before(&mut s, value, " retrain", retrains);
        }
        _ => {
            // V.ARC says how much it slowed down, on more than one row.
            word(&mut s, value, "at full speed", Grade::Best);
            before(&mut s, value, " times slower", |_| Grade::Fair);
        }
    }
    s.sort_by_key(|(r, _)| r.start);
    let mut end = 0;
    s.retain(|(r, _)| {
        let keep = r.start >= end && r.end > r.start;
        if keep {
            end = r.end;
        }
        keep
    });
    s
}

/// A row's text in parts: each part, and its grade if it has one.
#[cfg(test)]
fn pieces<'a>(key: &str, value: &'a str) -> Vec<(&'a str, Option<Grade>)> {
    let mut parts = Vec::new();
    let mut at = 0;
    for (r, grade) in spans(key, value) {
        if r.start > at {
            parts.push((&value[at..r.start], None));
        }
        parts.push((&value[r.clone()], Some(grade)));
        at = r.end;
    }
    if at < value.len() {
        parts.push((&value[at..], None));
    }
    parts
}

/// A row's own grade: the worst grade of the figures in it.
///
/// The menu of modulations is the exception. It is a list of what the far end
/// can do, so its grade is that of the best one.
pub fn worst(key: &str, value: &str) -> Option<Grade> {
    let grades = spans(key, value).into_iter().map(|(_, grade)| grade);
    if key == "modulations" {
        grades.min_by_key(|grade| *grade as u8)
    } else {
        grades.max_by_key(|grade| *grade as u8)
    }
}

/// Draw the panel's rows: a column of names in `dim`, and beside each name its
/// text in `ink`. A row with graded figures has a stripe down its left edge
/// and a dot before its text, in the colour of its worst grade.
///
/// Not an `egui::Grid`: the stripe is as tall as the row, and a grid does not
/// say how tall a row came out.
pub fn rows(ui: &mut egui::Ui, rows: &[(&'static str, String)], font: &FontId, dim: Color32, ink: Color32) {
    const STRIPE: f32 = 3.0;
    // The names in the small proportional font, as they were in the grid.
    let small = egui::TextStyle::Small.resolve(ui.style());
    let names: Vec<_> =
        rows.iter().map(|(key, _)| ui.painter().layout_no_wrap((*key).to_owned(), small.clone(), dim)).collect();
    let name_width = names.iter().map(|g| g.size().x).fold(0.0, f32::max);
    for ((key, value), name) in rows.iter().zip(names) {
        let grade = worst(key, value);
        let row = ui
            .horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(STRIPE + 6.0);
                let line = name.size().y;
                let (rect, _) = ui.allocate_exact_size(egui::vec2(name_width + 10.0, line), egui::Sense::hover());
                ui.painter().galley(rect.min, name, dim);
                let (dot, response) = ui.allocate_exact_size(egui::vec2(13.0, line), egui::Sense::hover());
                if let Some(grade) = grade {
                    ui.painter().circle_filled(egui::pos2(dot.left() + 4.0, dot.center().y), 3.5, grade.colour());
                    response.on_hover_text(LEGEND);
                }
                let width = ui.available_width();
                ui.allocate_ui(egui::vec2(width, 0.0), |ui| {
                    // Wrapped, because a list of modulations is longer than
                    // the panel and to cut it would hide the interesting end.
                    ui.add(egui::Label::new(RichText::new(value).font(font.clone()).color(ink)).wrap());
                });
            })
            .response
            .rect;
        if let Some(grade) = grade {
            let stripe = egui::Rect::from_min_max(row.left_top(), egui::pos2(row.left() + STRIPE, row.bottom()));
            ui.painter().rect_filled(stripe, 0.0, grade.colour());
        }
        ui.add_space(4.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graded_parts(key: &str, value: &str) -> Vec<(String, Grade)> {
        pieces(key, value).into_iter().filter_map(|(t, g)| g.map(|g| (t.to_owned(), g))).collect()
    }

    #[test]
    fn the_parts_join_to_the_text() {
        for (key, value) in [
            ("V.34 trained", "phase 3 39 dB, phase 4 38 dB, far clock +2 ppm, 0 slips followed"),
            ("modulations", "V.34, V.32bis/V.32, V.22bis/V.22"),
            ("unknown row", "something with 5 dB in it"),
        ] {
            let joined: String = pieces(key, value).into_iter().map(|(t, _)| t).collect();
            assert_eq!(joined, value);
        }
    }

    #[test]
    fn a_v34_call_at_full_rate_is_blue() {
        assert_eq!(
            graded_parts("V.34 far end", "2400 2743 2800 3000 3200 3429 symbols/s, 1664 points"),
            [("3429 symbols/s".to_owned(), Grade::Best), ("1664 points".to_owned(), Grade::Best)]
        );
        assert_eq!(
            graded_parts("V.34 rates", "33600 bit/s to this end, 33600 from it"),
            [("33600 bit/s".to_owned(), Grade::Best), ("33600".to_owned(), Grade::Best)]
        );
        assert_eq!(
            graded_parts("V.34 trained", "phase 3 39 dB, phase 4 38 dB, far clock +2 ppm, 0 slips followed"),
            [
                ("39 dB".to_owned(), Grade::Best),
                ("38 dB".to_owned(), Grade::Best),
                ("+2 ppm".to_owned(), Grade::Best),
                ("0 slips".to_owned(), Grade::Best)
            ]
        );
    }

    #[test]
    fn the_probed_line_grades_snr_and_offset_only() {
        assert_eq!(
            graded_parts(
                "probed line",
                "SNR 31 dB median (28 to 35), -20.0 dB at 1050 Hz and -19.9 at 3300, -3.10 Hz offset"
            ),
            [("SNR 31 dB".to_owned(), Grade::Fair), ("-3.10 Hz offset".to_owned(), Grade::Fair)]
        );
    }

    #[test]
    fn the_new_v34_rows_have_grades() {
        assert_eq!(
            graded_parts("V.34 far INFO1", "no MD, heard the 1050 Hz tone +0.04 Hz off"),
            [("+0.04 Hz off".to_owned(), Grade::Best)]
        );
        assert_eq!(
            graded_parts("V.34 power", "this end sends 10 dB under its nominal level"),
            [("10 dB under".to_owned(), Grade::Fair)]
        );
        assert_eq!(worst("V.34 power", "this end sends 0 dB under its nominal level"), Some(Grade::Best));
        assert_eq!(worst("V.34 auxiliary", "off: neither MP enables it"), Some(Grade::Good));
        assert_eq!(worst("V.34 auxiliary", "on: both MPs enable it"), Some(Grade::Best));
        assert_eq!(
            worst(
                "V.34 far INFO0",
                "can reduce its power, carriers at 3000 low and high and at 3200 low and high, \
                 the same symbol rate in the two directions, receive-timed clock"
            ),
            Some(Grade::Good)
        );
    }

    #[test]
    fn slow_and_troubled_figures_are_red() {
        assert_eq!(graded_parts("round trip", "1200 ms"), [("1200 ms".to_owned(), Grade::Poor)]);
        assert_eq!(graded_parts("V.34 rates", "4800 bit/s to this end, 26400 from it")[0].1, Grade::Poor);
        assert_eq!(graded_parts("V.34 rates", "4800 bit/s to this end, 26400 from it")[1].1, Grade::Good);
        assert_eq!(graded_parts("V.34 retrained", "2 times, back through phase 2"), [("2".to_owned(), Grade::Poor)]);
        assert_eq!(graded_parts("XID", "none received"), [("none received".to_owned(), Grade::Poor)]);
        assert_eq!(
            graded_parts("V.34 trained", "phase 3 not reached, phase 4 not reached, far clock +0 ppm, 1 slip followed")
                .iter()
                .map(|(_, g)| *g)
                .collect::<Vec<_>>(),
            [Grade::Poor, Grade::Poor, Grade::Best, Grade::Good]
        );
    }

    #[test]
    fn modulations_are_graded_one_by_one() {
        assert_eq!(
            graded_parts("modulations", "V.90/V.92 digital, V.34, V.32bis/V.32, V.22bis/V.22, V.21"),
            [
                ("V.90/V.92 digital".to_owned(), Grade::Best),
                ("V.34".to_owned(), Grade::Best),
                ("V.32bis/V.32".to_owned(), Grade::Good),
                ("V.22bis/V.22".to_owned(), Grade::Poor),
                ("V.21".to_owned(), Grade::Poor)
            ]
        );
        assert!(graded_parts("modulations", "none in common").is_empty());
    }

    #[test]
    fn error_control_and_compression() {
        assert_eq!(graded_parts("answered", "EC, V.42 supported"), [("EC".to_owned(), Grade::Best)]);
        assert_eq!(graded_parts("answered", "E NUL, no error control")[0].1, Grade::Poor);
        assert_eq!(graded_parts("compression", "V.44, 2048/2048 codewords, history 6144/6144")[0].1, Grade::Best);
        assert_eq!(graded_parts("compression", "V.42bis, 2048 codewords, strings to 250")[0].1, Grade::Good);
        assert_eq!(graded_parts("compression", "none agreed")[0].1, Grade::Poor);
        assert_eq!(graded_parts("frame size", "256 octets")[0].1, Grade::Best);
        assert_eq!(graded_parts("window", "15 frames")[0].1, Grade::Good);
        assert_eq!(
            graded_parts("most carried", "36 % of the line: 2526 octets/s, 15 frames of 128 octets a 760 ms round trip"),
            [("36 %".to_owned(), Grade::Poor)]
        );
    }

    #[test]
    fn pcm_and_fax_rows() {
        assert_eq!(
            graded_parts("Jd", "downstream up to 56000 bit/s, lookahead 2"),
            [("56000 bit/s".to_owned(), Grade::Best)]
        );
        assert_eq!(graded_parts("PCM", "V.90, V.34 upstream"), [("V.90".to_owned(), Grade::Good)]);
        assert_eq!(
            graded_parts("INFO0d", "V.92 digital modem, mu-law, phase 2 at -12 dBm0, at most -6.0 dBm0"),
            [("V.92".to_owned(), Grade::Best)]
        );
        assert_eq!(
            graded_parts("primary channel", "33600 bit/s on 3429 baud, high carrier"),
            [("33600 bit/s".to_owned(), Grade::Best), ("3429 baud".to_owned(), Grade::Best)]
        );
        assert_eq!(graded_parts("control channel", "1200 bit/s both ways, 1 retrain").len(), 2);
        assert_eq!(graded_parts("page trained to", "29.5 dB")[0].1, Grade::Fair);
    }

    #[test]
    fn a_row_has_the_grade_of_its_worst_figure() {
        assert_eq!(worst("V.34 rates", "4800 bit/s to this end, 33600 from it"), Some(Grade::Poor));
        assert_eq!(worst("V.34 rates", "33600 bit/s to this end, 33600 from it"), Some(Grade::Best));
        assert_eq!(worst("probed line", "SNR 60 dB median (60 to 60), +2.00 Hz offset"), Some(Grade::Good));
        assert_eq!(worst("call function", "data"), None);
        assert_eq!(worst("modulations", "V.34, V.32bis/V.32, V.22bis/V.22"), Some(Grade::Best));
        assert_eq!(worst("modulations", "V.22bis/V.22, V.21"), Some(Grade::Poor));
    }

    #[test]
    fn a_row_no_rule_knows_has_no_grade() {
        assert!(graded_parts("line", "analogue network").is_empty());
        assert!(graded_parts("call function", "data").is_empty());
    }
}
