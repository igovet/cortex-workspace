//! Component gallery for the native Slint kit.
//!
//! Renders one gallery page in a real window, sets the page's demonstration
//! state through public kit properties and real input events, and writes the
//! window's own snapshot as a PNG. Run it on a private display:
//!
//! ```text
//! crates/workspace-slint-ui/scripts/capture-gallery.sh
//! cargo run -p workspace-slint-ui --features spike --example gallery -- \
//!     --page controls --theme dark --out controls-dark.png
//! ```
//!
//! Pages: tokens, type, type-150, controls, surfaces, overlays, copy, copy-edge,
//! dialog, sheet, content, touch, concept-panels (with --concept-width),
//! concept-phone, motion, parity (with --state base|kbd-button|kbd-field|ptr-button)
//! and parity-surfaces, parity-dialog, parity-phone (the webview comparison
//! specimens). --dump FILE writes the Theme colours and type sizes as JSON.
//! Without --out the window stays open for manual inspection.

mod png;

use slint::platform::{PointerEventButton, WindowEvent};
use slint::{Color, ComponentHandle, LogicalPosition, Model, ModelRc, SharedString, VecModel};
use std::time::Duration;
use workspace_slint_ui::highlight::line_models;
use workspace_slint_ui::kit::overlays::find_menu_item;
use workspace_slint_ui::markdown::{hit_test, move_cursor, presentation, selected_text};

slint::slint! {
    #[edition = "1.19"]
    export { GalleryWindow, Theme, Typography, MotionTokens, InputModality, MarkdownBridge,
             MarkdownDocument, MarkdownRow, MarkdownCell, MarkdownHit, MarkdownLink, GallerySwatch,
             GalleryCodeLine, KitMenuEntry } from "../../ui/gallery/gallery.slint";
}

const PAGES: &[&str] = &[
    "tokens",
    "type",
    "type-150",
    "controls",
    "surfaces",
    "overlays",
    "copy",
    "copy-edge",
    "dialog",
    "sheet",
    "content",
    "touch",
    "concept-panels",
    "concept-phone",
    "motion",
    "parity",
    "parity-surfaces",
    "parity-dialog",
    "parity-phone",
];

const PARITY_STATES: &[&str] = &["base", "kbd-button", "kbd-field", "ptr-button"];

const MARKDOWN: &str = "## Release notes\n\nThe **native** renderer keeps *emphasis*, `inline code` and [links](https://slint.dev).\n\n- Selection continues across blocks\n- Copy yields plain text\n\n> Quoted guidance stays readable.\n\n~~~rust\nfn main() {\n    println!(\"plain fence, no highlighter\");\n}\n~~~";

// The Markdown parity specimen; .design-evidence/s03/compare/web/surfaces.html renders
// the same blocks with the webview's ResultText markup.
const PARITY_MARKDOWN: &str = "## Release notes\n\nThe native renderer keeps text readable.\n\n- First item\n- Second item\n\n> Quoted guidance stays readable.\n\n~~~rust\nfn main() {}\n~~~";

const CODE_PATH: &str = "tools/gallery.py";
const CODE: &str = "def capture(theme: str, scale: int = 1) -> list:\n    \"\"\"Render every page once.\"\"\"\n    pages = [\"tokens\", \"controls\"]  # fixed order\n    for page in pages:\n        print(page, theme, scale * 2)\n    return pages";

struct Args {
    page: String,
    dark: bool,
    out: Option<String>,
    concept_width: f32,
    stamp: String,
    state: String,
    dump: Option<String>,
}

fn args() -> Args {
    let mut parsed = Args {
        page: "tokens".into(),
        dark: false,
        out: None,
        concept_width: 1280.,
        stamp: String::new(),
        state: "base".into(),
        dump: None,
    };
    let mut items = std::env::args().skip(1);
    while let Some(flag) = items.next() {
        let value = items
            .next()
            .unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--page" => parsed.page = value,
            "--theme" => parsed.dark = value == "dark",
            "--out" => parsed.out = Some(value),
            "--concept-width" => parsed.concept_width = value.parse().expect("--concept-width"),
            "--stamp" => parsed.stamp = value,
            "--state" => parsed.state = value,
            "--dump" => parsed.dump = Some(value),
            other => panic!("unknown flag {other}"),
        }
    }
    assert!(
        PAGES.contains(&parsed.page.as_str()),
        "unknown page {}",
        parsed.page
    );
    assert!(
        PARITY_STATES.contains(&parsed.state.as_str()),
        "unknown parity state {}",
        parsed.state
    );
    parsed
}

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items.into_iter().collect::<Vec<_>>()))
}

fn hex(color: Color) -> SharedString {
    let rgb = format!(
        "#{:02x}{:02x}{:02x}",
        color.red(),
        color.green(),
        color.blue()
    );
    if color.alpha() == 255 {
        rgb.into()
    } else {
        format!("{rgb}{:02x}", color.alpha()).into()
    }
}

fn swatches(ui: &GalleryWindow) -> ModelRc<GallerySwatch> {
    let t = ui.global::<Theme>();
    let roles = [
        ("canvas", t.get_canvas()),
        ("sidebar", t.get_sidebar()),
        ("raised", t.get_raised()),
        ("tab-strip", t.get_tab_strip()),
        ("input-surface", t.get_input_surface()),
        ("field-surface", t.get_field_surface()),
        ("hover-surface", t.get_hover_surface()),
        ("selected-surface", t.get_selected_surface()),
        ("code-surface", t.get_code_surface()),
        ("limit-track", t.get_limit_track()),
        ("line", t.get_line()),
        ("strong-line", t.get_strong_line()),
        ("control-line", t.get_control_line()),
        ("focus-line", t.get_focus_line()),
        ("text", t.get_text()),
        ("secondary", t.get_secondary()),
        ("muted", t.get_muted()),
        ("primary", t.get_primary()),
        ("primary-text", t.get_primary_text()),
        ("accent", t.get_accent()),
        ("check-stroke", t.get_check_stroke()),
        ("scroll-thumb", t.get_scroll_thumb()),
        ("scrim", t.get_scrim()),
        ("diff-add", t.get_diff_add()),
        ("diff-delete", t.get_diff_delete()),
        ("diff-add-surface", t.get_diff_add_surface()),
        ("diff-delete-surface", t.get_diff_delete_surface()),
        ("syntax-keyword", t.get_syntax_keyword()),
        ("syntax-string", t.get_syntax_string()),
        ("syntax-function", t.get_syntax_function()),
        ("syntax-comment", t.get_syntax_comment()),
        ("syntax-number", t.get_syntax_number()),
        ("syntax-type", t.get_syntax_type()),
    ];
    model(roles.into_iter().map(|(name, value)| GallerySwatch {
        name: name.into(),
        hex: hex(value),
        value: value.into(),
    }))
}

/// Theme colours (as captured by the token page) and type sizes, as JSON.
fn dump(ui: &GalleryWindow, out: &str) {
    let colours = swatches(ui);
    let mut fields: Vec<String> = (0..colours.row_count())
        .filter_map(|i| colours.row_data(i))
        .map(|s| format!("\"theme.{}\": \"{}\"", s.name, s.hex))
        .collect();
    let t = ui.global::<Typography>();
    let sizes = [
        ("cap-size", t.get_cap_size()),
        ("section-size", t.get_section_size()),
        ("ui-size", t.get_ui_size()),
        ("content-size", t.get_content_size()),
        ("reading-size", t.get_reading_size()),
        ("row-title-size", t.get_row_title_size()),
        ("detail-size", t.get_detail_size()),
        ("subheading-size", t.get_subheading_size()),
        ("page-title-size", t.get_page_title_size()),
        ("code-size", t.get_code_size()),
        ("body-line-height", t.get_body_line_height()),
        ("cap-line-height", t.get_cap_line_height()),
    ];
    fields.extend(
        sizes
            .iter()
            .map(|(name, value)| format!("\"type.{name}\": {value}")),
    );
    fields.push(format!("\"type.ui-family\": \"{}\"", t.get_ui_family()));
    fields.push(format!("\"type.mono-family\": \"{}\"", t.get_mono_family()));
    let json = format!("{{\n  {}\n}}\n", fields.join(",\n  "));
    std::fs::write(out, json).unwrap_or_else(|e| panic!("write {out}: {e}"));
}

fn code_lines() -> ModelRc<GalleryCodeLine> {
    model(CODE.lines().map(|line| {
        let (texts, classes, prefixes) = line_models(CODE_PATH, line);
        GalleryCodeLine {
            texts,
            classes,
            prefixes,
            plain: line.into(),
        }
    }))
}

// The gallery is a separately compiled window: project the production Markdown
// document into its own generated (nominal) Slint types, as the tests do.
fn render(source: SharedString, breaks: bool, inert: bool) -> MarkdownDocument {
    let doc = presentation(&source, breaks, inert).into_slint();
    MarkdownDocument {
        starts: doc.starts,
        plain: doc.plain,
        length: doc.length,
        links: model(doc.links.iter().map(|l| MarkdownLink {
            start: l.start,
            end: l.end,
            href: l.href,
        })),
        rows: model(doc.rows.iter().map(|r| MarkdownRow {
            heading: r.heading,
            fence: r.fence,
            rule: r.rule,
            table: r.table,
            header: r.header,
            language: r.language,
            quote_depth: r.quote_depth,
            list_depth: r.list_depth,
            gap: r.gap,
            marker: r.marker,
            cells: model(r.cells.iter().map(|c| MarkdownCell {
                styled: c.styled,
                plain: c.plain,
                start: c.start,
                align: c.align,
            })),
        })),
    }
}

fn install_markdown(ui: &GalleryWindow) {
    let bridge = ui.global::<MarkdownBridge>();
    bridge.on_render_source(render);
    let weak = ui.as_weak();
    bridge.on_hit_test(move |x, y, starts| {
        let Some(ui) = weak.upgrade() else {
            return MarkdownHit::default();
        };
        let (offset, href) = hit_test(ui.window(), x, y, &starts);
        MarkdownHit { offset, href }
    });
    bridge.on_move_cursor(|s, at, motion| move_cursor(&s, at, motion));
    bridge.on_selected_text(|s, a, b| selected_text(&s, a, b).into());
    // No system clipboard is bound in the gallery: copying reports failure.
    bridge.on_copy_text(|_| false);
}

/// Byte range from the start of `from` to the end of `to` in the plain text.
fn markdown_range(from: &str, to: &str) -> (i32, i32) {
    let plain = presentation(MARKDOWN, false, false).into_slint().plain;
    let start = plain.find(from).expect("selection start in plain text");
    let end = plain.find(to).expect("selection end in plain text") + to.len();
    (start as i32, end as i32)
}

fn click(ui: &GalleryWindow, at: (f32, f32)) {
    let position = LogicalPosition::new(at.0, at.1);
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}

fn key(ui: &GalleryWindow, text: &str) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
}

fn stage(ui: &GalleryWindow, page: &str) {
    ui.invoke_prepare();
    match page {
        // Typeahead through the menu's own key handling.
        "overlays" => ["r", "e", "o"].into_iter().for_each(|k| key(ui, k)),
        "copy" => {
            let copied = ui.get_copied_at();
            click(ui, (copied.x, copied.y));
            let manual = ui.get_manual_at();
            click(ui, (manual.x, manual.y));
        }
        // The fallback popover of a button near the bottom-right corner.
        "copy-edge" => {
            let edge = ui.get_edge_at();
            click(ui, (edge.x, edge.y));
        }
        "content" => {
            let (from, to) = markdown_range("renderer keeps", "plain fence");
            ui.invoke_select_markdown(from, to);
        }
        // Change what every composition shows; the frozen clock holds each transition
        // part-way through for the capture.
        "motion" => ui.invoke_play_motion(),
        "parity" if ui.get_parity_state() == "ptr-button" => {
            let at = ui.get_parity_pointer_at();
            click(ui, (at.x, at.y));
            // Park the pointer away from every specimen so no hover paints.
            ui.window().dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(880., 620.),
            });
        }
        _ => {}
    }
}

fn snapshot(ui: &GalleryWindow, out: &str) {
    let buffer = ui
        .window()
        .take_snapshot()
        .expect("take a snapshot of the gallery window");
    let png = png::encode(buffer.width(), buffer.height(), buffer.as_bytes());
    std::fs::write(out, png).unwrap_or_else(|e| panic!("write {out}: {e}"));
    println!(
        "wrote {out} ({}x{} physical px, scale {})",
        buffer.width(),
        buffer.height(),
        ui.window().scale_factor()
    );
}

fn main() {
    let args = args();
    let ui = GalleryWindow::new().expect("create the gallery window");
    ui.global::<Theme>().set_dark(args.dark);
    ui.global::<Theme>().set_reduced_motion(false);
    // Freeze every pending loader at one instant after the 150 ms delay.
    // Slint durations are whole milliseconds in Rust.
    ui.global::<MotionTokens>().set_preview_time(225);
    // The motion page shows its transitions 90 ms in: tab switch and list insert/remove
    // at 60% (150 ms), panel dock at half (180 ms), board crossing at a third (280 ms).
    if args.page == "motion" {
        ui.global::<MotionTokens>().set_preview_time(90);
    }
    ui.global::<MotionTokens>().on_window_hidden(|| false);
    if args.page == "type-150" {
        ui.global::<Typography>().set_text_scale(1.5);
    }
    install_markdown(&ui);
    ui.on_find_entry(|entries, start, step, prefix| {
        find_menu_item(entries.row_count(), start, step, &prefix, |i| {
            let item = entries.row_data(i)?;
            (!item.hidden && !item.inert).then_some(item.label)
        })
    });
    ui.set_swatches(swatches(&ui));
    ui.set_code_lines(code_lines());
    ui.set_code_path(CODE_PATH.into());
    ui.set_markdown_source(MARKDOWN.into());
    ui.set_parity_markdown(PARITY_MARKDOWN.into());
    ui.set_concept_width(args.concept_width);
    ui.set_stamp(args.stamp.clone().into());
    ui.set_parity_state(args.state.clone().into());
    ui.set_page(args.page.clone().into());
    if let Some(file) = &args.dump {
        dump(&ui, file);
    }
    ui.show().expect("show the gallery window");

    let weak = ui.as_weak();
    let page = args.page.clone();
    let out = args.out.clone();
    // Let the window map and lay out, set the demonstrated state, then snapshot
    // after the tooltip's 500 ms delay (restarted by the typeahead keys) but
    // within the menu's 600 ms typeahead window and the 1600 ms copied feedback.
    slint::Timer::single_shot(Duration::from_millis(1200), move || {
        let Some(ui) = weak.upgrade() else { return };
        stage(&ui, &page);
        let Some(out) = out else { return };
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(550), move || {
            if let Some(ui) = weak.upgrade() {
                snapshot(&ui, &out);
            }
            let _ = slint::quit_event_loop();
        });
    });
    slint::run_event_loop().expect("run the gallery event loop");
}
