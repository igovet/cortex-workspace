use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time, ElementQuery};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use workspace_slint_ui::markdown::{
    hit_test, move_cursor, parse, presentation, selected_text, Align, Block,
};

slint::slint! {
    #[edition = "1.19"]
    import { MarkdownRenderer, MarkdownBridge, MarkdownDocument, MarkdownRow,
             MarkdownCell, MarkdownHit, MarkdownLink } from "../ui/markdown/index.slint";
    export { MarkdownBridge, MarkdownDocument, MarkdownRow, MarkdownCell, MarkdownHit, MarkdownLink }
    export component MarkdownFixture inherits Window {
        width: 360px; height: 340px;
        in property <string> source;
        in property <bool> inert;
        in property <bool> touch;
        in property <length> reading-width: root.width - 16px;
        out property <string> displayed: markdown.plain-text;
        out property <string> selection: markdown.selected-text;
        out property <string> status: markdown.copy-status;
        in-out property <string> href;
        callback select-range(int, int);
        callback copy-selection() -> bool;
        select-range(start, end) => { markdown.select-range(start, end); }
        copy-selection => { return markdown.copy-selection(); }
        markdown := MarkdownRenderer {
            x: 8px; y: 8px; width: root.reading-width;
            height: self.preferred-height;
            source: root.source; breaks: true; inert-links: root.inert; touch-layout: root.touch;
            link-activated(href) => { root.href = href; }
        }
    }
}

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items.into_iter().collect::<Vec<_>>()))
}

// The fixture is a separately compiled window. Project the production
// document fields into its identical generated (nominal) Slint types.
fn render(source: SharedString, breaks: bool, inert: bool) -> MarkdownDocument {
    let source = presentation(&source, breaks, inert).into_slint();
    MarkdownDocument {
        starts: source.starts,
        plain: source.plain,
        length: source.length,
        links: model(source.links.iter().map(|l| MarkdownLink {
            start: l.start,
            end: l.end,
            href: l.href,
        })),
        rows: model(source.rows.iter().map(|r| MarkdownRow {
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

type Writes = Rc<RefCell<Vec<String>>>;
fn fixture(source: &str, succeeds: bool) -> (MarkdownFixture, Writes) {
    init_no_event_loop();
    let ui = MarkdownFixture::new().unwrap();
    let bridge = ui.global::<MarkdownBridge>();
    bridge.on_render_source(render);
    let weak = ui.as_weak();
    bridge.on_hit_test(move |x, y, starts| {
        let (offset, href) = hit_test(weak.upgrade().unwrap().window(), x, y, &starts);
        MarkdownHit { offset, href }
    });
    bridge.on_move_cursor(|s, at, motion| move_cursor(&s, at, motion));
    bridge.on_selected_text(|s, a, b| selected_text(&s, a, b).into());
    let writes = Writes::default();
    let observed = writes.clone();
    bridge.on_copy_text(move |s| {
        observed.borrow_mut().push(s.to_string());
        succeeds
    });
    ui.set_source(source.into());
    ui.show().unwrap();
    tick();
    (ui, writes)
}

fn tick() {
    mock_elapsed_time(Duration::ZERO);
}

fn pointer(ui: &MarkdownFixture, pos: LogicalPosition, down: bool) {
    let button = PointerEventButton::Left;
    ui.window().dispatch_event(if down {
        WindowEvent::PointerPressed {
            button,
            position: pos,
        }
    } else {
        WindowEvent::PointerReleased {
            button,
            position: pos,
        }
    });
    tick();
}

fn click(ui: &MarkdownFixture, pos: LogicalPosition) {
    pointer(ui, pos, true);
    pointer(ui, pos, false);
}

fn key(ui: &MarkdownFixture, text: &str, down: bool) {
    ui.window().dispatch_event(if down {
        WindowEvent::KeyPressed { text: text.into() }
    } else {
        WindowEvent::KeyReleased { text: text.into() }
    });
    tick();
}

fn press(ui: &MarkdownFixture, text: &str) {
    key(ui, text, true);
    key(ui, text, false);
}

fn point(ui: &MarkdownFixture, label: &str, x: Option<f32>) -> LogicalPosition {
    let item = ElementQuery::from_root(ui)
        .match_descendants()
        .match_accessible_label(label)
        .find_first()
        .unwrap_or_else(|| panic!("missing accessible node {label:?}"));
    let pos = item.absolute_position();
    let size = item.size();
    LogicalPosition::new(
        pos.x + x.unwrap_or(size.width / 2.),
        pos.y + size.height.min(16.) / 2.,
    )
}

#[test]
fn actual_drag_crosses_heading_prose_list_quote_and_fence() {
    let (ui, writes) = fixture(
        "# Title\n\nFirst *paragraph*\n\n- item\n\n> quoted\n\n~~~txt\ncode *literal*\n~~~",
        true,
    );
    let expected = "Title\n\nFirst paragraph\n\n• item\n\nquoted\n\ncode *literal*";
    for backwards in [false, true] {
        let head = point(&ui, "Title", Some(0.5));
        let code = point(&ui, "code *literal*", Some(170.));
        let (from, to) = if backwards {
            (code, head)
        } else {
            (head, code)
        };
        pointer(&ui, from, true);
        ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position: to });
        tick();
        assert_eq!(ui.get_selection(), expected);
        pointer(&ui, to, false);
        assert!(ui.invoke_copy_selection());
        assert_eq!(writes.borrow().last().unwrap(), expected);
    }
}

#[test]
fn selection_uses_the_reflowed_text_at_narrow_width() {
    let line = "A paragraph with **long emphasized words** that must wrap on a narrow panel.";
    let displayed = "A paragraph with long emphasized words that must wrap on a narrow panel.";
    let (ui, writes) = fixture(&format!("{line}\n\nLast"), true);
    let initial = point(&ui, "Last", Some(40.));
    ui.set_reading_width(115.);
    tick();
    let end = point(&ui, "Last", Some(40.));
    assert!(
        end.y > initial.y + 20.,
        "the next block must move when the prose wraps"
    );
    pointer(&ui, point(&ui, displayed, Some(0.5)), true);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: end });
    pointer(&ui, end, false);
    assert_eq!(ui.get_selection(), format!("{displayed}\n\nLast"));
    assert!(ui.invoke_copy_selection());
    assert_eq!(
        writes.borrow().last().unwrap(),
        &format!("{displayed}\n\nLast")
    );
}

#[test]
fn keyboard_extends_selection_across_blocks_and_reports_failed_clipboard() {
    let (ui, writes) = fixture("# é\n\n👩‍🔬\n\n~~~sh\nls\n~~~", false);
    ui.invoke_select_range(0, 0);
    let shift = i_slint_core::input::key_codes::Shift.to_string();
    let control = i_slint_core::input::key_codes::Control.to_string();
    let right = i_slint_core::input::key_codes::RightArrow.to_string();
    key(&ui, &shift, true);
    for _ in 0..4 {
        press(&ui, &right);
    }
    key(&ui, &shift, false);
    assert_eq!(ui.get_selection(), "é\n\n👩‍🔬");
    key(&ui, &control, true);
    press(&ui, "c");
    assert_eq!(ui.get_status(), "Could not copy");
    assert_eq!(&*writes.borrow(), &["é\n\n👩‍🔬"]);
    press(&ui, "a");
    assert_eq!(ui.get_selection(), ui.get_displayed());
    key(&ui, &control, false);
}

#[test]
fn links_activate_on_click_or_keyboard_but_not_after_a_drag_or_when_inert() {
    let (ui, _) = fixture("[Read **docs**](https://example.invalid/docs) and [unsafe](javascript:42)\n\nNext paragraph", true);
    let label = point(&ui, "Read docs and unsafe", Some(8.));
    let end = point(&ui, "Next paragraph", Some(100.));
    pointer(&ui, label, true);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: end });
    pointer(&ui, end, false);
    assert!(ui.get_href().is_empty());
    assert!(ui.get_selection().contains("Next paragraph"));

    click(&ui, label);
    assert_eq!(ui.get_href(), "https://example.invalid/docs");

    ui.set_href("".into());
    ui.set_source("[Read docs](https://example.invalid/docs)".into());
    tick();
    ui.invoke_select_range(0, 0);
    press(&ui, "\t");
    press(&ui, "\n");
    assert_eq!(ui.get_href(), "https://example.invalid/docs");

    ui.set_href("".into());
    ui.set_inert(true);
    tick();
    click(&ui, point(&ui, "Read docs", Some(8.)));
    assert!(ui.get_href().is_empty());
}

#[test]
fn fence_has_literal_accessible_content_and_an_independent_copy_button() {
    let body = "const x = \x60path/file.rs\x60;\n\n  indented();   ";
    let (ui, writes) = fixture(&format!("Before\n\n~~~unknown extra\n{body}\n~~~"), true);
    let language = point(&ui, "unknown", None);
    let code = point(&ui, body, Some(4.));
    assert!(language.y < code.y);
    click(&ui, point(&ui, "Copy", None));
    assert_eq!(&*writes.borrow(), &[body]);
    assert_eq!(ui.get_status(), "Copied");
    assert_eq!(ui.get_displayed(), format!("Before\n\n{body}"));
}

#[test]
fn touch_copy_retains_its_paint_height_and_uses_the_reserved_hit_slot() {
    let (ui, writes) = fixture("~~~txt\nfirst line\n~~~", true);
    ui.set_touch(true);
    tick();
    let action = ElementQuery::from_root(&ui)
        .match_descendants()
        .match_accessible_label("Copy")
        .find_first()
        .unwrap();
    assert_eq!(action.size().height, 22.);
    let pos = action.absolute_position();
    let x = pos.x + action.size().width / 2.;
    // Positive and negative controls at the same x; this point is 9 px
    // above the painted button and still inside the 44 px native hit slot.
    click(&ui, LogicalPosition::new(x, pos.y - 12.));
    assert!(writes.borrow().is_empty());
    click(&ui, LogicalPosition::new(x, pos.y - 9.));
    assert_eq!(&*writes.borrow(), &["first line"]);
}

#[test]
fn empty_and_updated_documents_cannot_copy_stale_ranges() {
    let (ui, writes) = fixture("First\n\nsecond", true);
    ui.invoke_select_range(0, 24);
    assert_eq!(ui.get_selection(), "First\n\nsecond");
    ui.set_source("".into());
    tick();
    assert_eq!(ui.get_selection(), "");
    assert!(!ui.invoke_copy_selection());
    assert!(writes.borrow().is_empty());
}

#[test]
fn parser_matches_current_webview_fences_and_table_boundaries() {
    assert_eq!(
        parse("~~~~txt\n~~~\n  indented   \n~~~~~\n  # outside", true),
        vec![
            Block::Code {
                text: "~~~\n  indented   ".into(),
                lang: Some("txt".into())
            },
            Block::Text("  # outside".into()),
        ]
    );
    assert_eq!(
        parse("a | b\n- | :-:\nlast\n  # heading", false),
        vec![
            Block::Table {
                header: vec!["a".into(), "b".into()],
                align: vec![Align::Default, Align::Center],
                rows: vec![vec!["last".into(), "".into()]],
            },
            Block::Text("  # heading".into()),
        ]
    );
}

#[test]
fn fences_remain_plain_and_keep_unknown_labels_and_whitespace() {
    assert_eq!(
        parse(
            "```unknown extra\nconst x = 1;\n\n  indented();   \n```",
            true
        ),
        vec![Block::Code {
            lang: Some("unknown".into()),
            text: "const x = 1;\n\n  indented();   ".into()
        }]
    );
    assert_eq!(
        parse("```\nunclosed fence\n# not a heading", true),
        vec![Block::Code {
            lang: None,
            text: "unclosed fence\n# not a heading".into()
        }]
    );
}

#[test]
fn tables_preserve_escaped_and_code_pipes_and_pad_rows() {
    assert_eq!(
        parse(
            "| a | b |\n|---|:-:|\n| `x|y` | esc \\| pipe | extra |\nlast",
            true
        ),
        vec![Block::Table {
            header: vec!["a".into(), "b".into()],
            align: vec![Align::Default, Align::Center],
            rows: vec![
                vec!["`x|y`".into(), "esc \\| pipe".into()],
                vec!["last".into(), "".into()]
            ]
        }]
    );
}

#[test]
fn paragraph_breaks_quotes_lists_and_html_are_text() {
    let source = "# Title\r\n\r\nline one\rline two\n\n> quoted\n> words\n\n2. first\n3. second\n\n<script>alert(1)</script>";
    assert_eq!(
        parse(source, true),
        vec![
            Block::Heading {
                level: 1,
                text: "Title".into()
            },
            Block::Text("line one\nline two".into()),
            Block::Quote(vec![Block::Text("quoted\nwords".into())]),
            Block::List {
                ordered: true,
                start: 2,
                items: vec![
                    vec![Block::Text("first".into())],
                    vec![Block::Text("second".into())]
                ]
            },
            Block::Text("<script>alert(1)</script>".into())
        ]
    );
}
