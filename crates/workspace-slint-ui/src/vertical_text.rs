//! A short label set as one vertical word, the way the webview's
//! `writing-mode: vertical-rl` sets a board strip's name (mockup-styles.css
//! `.col.strip .v`): the glyphs follow each other from top to bottom, each turned a
//! quarter turn clockwise.
//!
//! Slint's software renderer draws no rotated text, so the label is drawn as a `Path`:
//! the glyph outlines of the UI face (Inter, else Noto Sans, else the sans-serif
//! default) at the requested size, laid out along one line and turned. The outlines
//! come from the same font collection type Slint reads its fonts through.

use i_slint_common::sharedfontique::{self, fontique, skrifa};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::prelude::{FontRef, LocationRef, MetadataProvider, Size};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write;

/// A label turned into a vertical word: SVG path commands in a `width` by `height`
/// view box (logical pixels at the requested size). `width` is the line's ascent
/// plus descent, `height` the run of all glyph advances.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VerticalLabel {
    pub commands: String,
    pub width: f32,
    pub height: f32,
}

thread_local! {
    static COLLECTION: RefCell<Option<sharedfontique::Collection>> = const { RefCell::new(None) };
    static LABELS: RefCell<HashMap<(String, u32), Option<VerticalLabel>>> = RefCell::new(HashMap::new());
}

/// Collects the turned outline: a point (x along the line, y up from the baseline,
/// in pixels) lands at (y - descent, x) in the vertical box (a quarter turn clockwise
/// on screen), so the line reads from top to bottom with the tops of the glyphs facing
/// the right edge.
struct TurnedPen<'a> {
    out: &'a mut String,
    origin: f32,
    descent: f32,
}

impl TurnedPen<'_> {
    fn point(&mut self, x: f32, y: f32) {
        let _ = write!(self.out, " {:.2} {:.2}", y - self.descent, self.origin + x);
    }
}

impl OutlinePen for TurnedPen<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.out.push_str(" M");
        self.point(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.out.push_str(" L");
        self.point(x, y);
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.out.push_str(" Q");
        self.point(cx0, cy0);
        self.point(x, y);
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.out.push_str(" C");
        self.point(cx0, cy0);
        self.point(cx1, cy1);
        self.point(x, y);
    }
    fn close(&mut self) {
        self.out.push_str(" Z");
    }
}

fn ui_face() -> Option<fontique::QueryFont> {
    COLLECTION.with(|cell| {
        let mut cell = cell.borrow_mut();
        let collection = cell.get_or_insert_with(|| sharedfontique::create_collection(false));
        let mut query = collection.query();
        query.set_families([
            fontique::QueryFamily::Named("Inter"),
            fontique::QueryFamily::Named("Noto Sans"),
            fontique::QueryFamily::Generic(fontique::GenericFamily::SansSerif),
        ]);
        query.set_attributes(fontique::Attributes::default());
        let mut found = None;
        query.matches_with(|font| {
            found = Some(font.clone());
            fontique::QueryStatus::Stop
        });
        found
    })
}

fn turn(text: &str, size: f32) -> Option<VerticalLabel> {
    let face = ui_face()?;
    let font = FontRef::from_index(face.blob.as_ref(), face.index).ok()?;
    let location = LocationRef::default();
    let metrics = font.metrics(Size::new(size), location);
    let advances = font.glyph_metrics(Size::new(size), location);
    let charmap = font.charmap();
    let outlines = font.outline_glyphs();
    let mut commands = String::new();
    let mut origin = 0.0;
    for ch in text.chars() {
        let glyph = charmap.map(ch).unwrap_or_default();
        if let Some(outline) = outlines.get(glyph) {
            let mut pen = TurnedPen {
                out: &mut commands,
                origin,
                descent: metrics.descent,
            };
            outline
                .draw(DrawSettings::unhinted(Size::new(size), location), &mut pen)
                .ok()?;
        }
        origin += advances.advance_width(glyph).unwrap_or(0.0);
    }
    if commands.is_empty() {
        return None;
    }
    Some(VerticalLabel {
        commands: commands.trim_start().to_owned(),
        width: metrics.ascent - metrics.descent,
        height: origin,
    })
}

/// `text` as one vertical word at `size` logical pixels in the UI face, or `None`
/// when no face with outlines is available (the caller then shows the label another
/// way). Results are kept per text and size.
pub fn vertical_label(text: &str, size: f32) -> Option<VerticalLabel> {
    let key = (text.to_owned(), size.to_bits());
    if let Some(found) = LABELS.with(|labels| labels.borrow().get(&key).cloned()) {
        return found;
    }
    let label = turn(text, size);
    LABELS.with(|labels| labels.borrow_mut().insert(key, label.clone()));
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_runs_down_the_strip_with_its_glyph_tops_to_the_right() {
        let Some(label) = vertical_label("Not started", 12.0) else {
            // A host without any sans-serif face has nothing to draw with.
            return;
        };
        // Taller than wide: one line of 12 px text turned on its side.
        assert!(label.height > label.width * 3.0, "{label:?}");
        assert!(label.width > 10.0 && label.width < 20.0, "{label:?}");
        assert!(label.commands.starts_with('M'));
        // The first glyph (a capital N) starts at the top: its points lie in the upper
        // part of the run, and its cap height reaches toward the right edge.
        let first: Vec<f32> = label
            .commands
            .split(" M")
            .next()
            .unwrap()
            .split_whitespace()
            .filter_map(|word| word.parse().ok())
            .collect();
        let ys: Vec<f32> = first.chunks(2).map(|pair| pair[1]).collect();
        assert!(ys.iter().all(|y| *y < label.height / 4.), "{ys:?}");
        let xs: Vec<f32> = first.chunks(2).map(|pair| pair[0]).collect();
        assert!(
            xs.iter().copied().fold(0., f32::max) > label.width / 2.,
            "{xs:?}"
        );
        // Every point stays inside the box.
        let numbers: Vec<f32> = label
            .commands
            .split_whitespace()
            .filter_map(|word| word.parse().ok())
            .collect();
        for pair in numbers.chunks(2) {
            assert!(
                pair[0] >= -1.0 && pair[0] <= label.width + 1.0,
                "x {pair:?}"
            );
            assert!(
                pair[1] >= -1.0 && pair[1] <= label.height + 1.0,
                "y {pair:?}"
            );
        }
        // The same request is answered from the cache.
        assert_eq!(vertical_label("Not started", 12.0), Some(label));
    }
}
