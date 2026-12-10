use i_slint_backend_testing::ElementHandle;
use slint::{ComponentHandle, Model};
use workspace_slint_ui::highlight::{highlight, language_of, line_models};

slint::slint! {
    #[edition = "1.19"]
    import { HighlightedLine, Theme } from "../ui/code/index.slint";
    export { Theme }
    export component CodeFixture inherits Window {
        in property <[string]> texts;
        in property <[string]> classes;
        in property <[string]> prefixes;
        in property <string> plain;
        width: 400px; height: 50px;
        out property <float> caret-x;
        out property <string> copied: sink.text;
        public function paste-copy() { sink.paste(); }
        line := HighlightedLine {
            x: 7px; y: 3px; height: 24px;
            caret-moved(position) => { root.caret-x = position.x / 1px; }
            texts: root.texts; classes: root.classes; prefixes: root.prefixes;
            plain-text: root.plain;
        }
        sink := TextInput { visible: false; }
    }
}

fn pairs(path: &str, input: &str) -> Vec<(Option<&'static str>, String)> {
    highlight(path, input)
        .into_iter()
        .map(|t| (t.class, t.text))
        .collect()
}
fn expected(items: &[(Option<&'static str>, &str)]) -> Vec<(Option<&'static str>, String)> {
    items.iter().map(|(c, t)| (*c, (*t).to_string())).collect()
}

#[test]
fn language_labels_and_unknown_paths() {
    for (path, name) in [
        ("a.py", "Python"),
        ("a.sql", "SQL"),
        ("a.toml", "TOML"),
        ("a.md", "Markdown"),
        ("a.ts", "TypeScript"),
        ("A.PY", "Plain text"),
        ("a", "Plain text"),
    ] {
        assert_eq!(language_of(path), name);
    }
    assert_eq!(pairs("a.ts", "const x=1"), expected(&[(None, "const x=1")]));
    assert_eq!(pairs("a.py", ""), vec![]);
    assert_eq!(pairs("a.rs", ""), expected(&[(None, "")]));
}
#[test]
fn python_sql_and_toml_token_classes() {
    assert_eq!(
        pairs("a.py", "def f(x): return Foo(12.5) # hi"),
        expected(&[
            (Some("tok-k"), "def"),
            (None, " "),
            (Some("tok-f"), "f"),
            (None, "("),
            (None, "x"),
            (None, "): "),
            (Some("tok-k"), "return"),
            (None, " "),
            (Some("tok-f"), "Foo"),
            (None, "("),
            (Some("tok-n"), "12.5"),
            (None, ") "),
            (Some("tok-c"), "# hi"),
        ])
    );
    assert_eq!(
        pairs("a.sql", "SELECT Name FROM t -- hi"),
        expected(&[
            (Some("tok-k"), "SELECT"),
            (None, " "),
            (Some("tok-t"), "Name"),
            (None, " "),
            (Some("tok-k"), "FROM"),
            (None, " "),
            (None, "t"),
            (None, " "),
            (Some("tok-c"), "-- hi"),
        ])
    );
    assert_eq!(
        pairs("a.toml", "enabled = true # ok"),
        expected(&[
            (None, "enabled"),
            (None, " = "),
            (Some("tok-k"), "true"),
            (None, " "),
            (Some("tok-c"), "# ok"),
        ])
    );
}
#[test]
fn boundaries_comments_and_strings_preserve_every_byte() {
    for (path, input) in [
        ("x.py", "-- skipped def"),
        ("x.sql", "# skipped SELECT"),
        ("x.toml", "\"hello\\\"world\""),
        ("x.py", "\"\"\"multiple\nlines\"\"\""),
        ("x.py", "# first\nreturn 12.34a"),
        ("x.py", "😀café(123)"),
        ("x.py", &"x".repeat(20000)),
    ] {
        let tokens = highlight(path, input);
        assert_eq!(
            tokens.iter().map(|t| t.text.as_str()).collect::<String>(),
            input
        );
    }
    assert_eq!(pairs("x.py", "-- def"), expected(&[(None, "-- def")]));
    assert_eq!(pairs("x.sql", "# SELECT"), expected(&[(None, "# SELECT")]));
    assert_eq!(
        pairs("x.py", "12.34a"),
        expected(&[(Some("tok-n"), "12"), (None, ".34"), (None, "a")])
    );
}
#[test]
fn native_line_exposes_the_full_text() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = CodeFixture::new().unwrap();
    let text = "def hello(): return 42";
    let (texts, classes, prefixes) = line_models("a.py", text);
    assert_eq!(texts.row_count(), classes.row_count());
    ui.set_texts(texts);
    ui.set_classes(classes);
    ui.set_prefixes(prefixes);
    ui.set_plain(text.into());
    ui.show().unwrap();
    assert_eq!(
        ElementHandle::find_by_accessible_label(&ui, text).count(),
        1
    );
}

fn code_fixture(text: &str) -> CodeFixture {
    i_slint_backend_testing::init_no_event_loop();
    let ui = CodeFixture::new().unwrap();
    let (texts, classes, prefixes) = line_models("a.py", text);
    ui.set_texts(texts);
    ui.set_classes(classes);
    ui.set_prefixes(prefixes);
    ui.set_plain(text.into());
    ui.show().unwrap();
    let input = ElementHandle::find_by_accessible_label(&ui, text)
        .next()
        .unwrap();
    input.mock_single_click(slint::platform::PointerEventButton::Left);
    ui
}

fn key(ui: &CodeFixture, key: impl Into<slint::SharedString>) {
    let text = key.into();
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
}

#[test]
fn token_boundaries_follow_native_selection_at_both_scales() {
    use slint::platform::{Key, WindowEvent};

    let text = "def hello(): return 42 + Other(x) # tail";
    let parts = highlight("a.py", text);
    let ui = code_fixture(text);
    let input = ElementHandle::find_by_accessible_label(&ui, text)
        .next()
        .unwrap();
    for scale_factor in [1.0, 2.0] {
        ui.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        let mut runs: Vec<_> =
            ElementHandle::find_by_element_id(&ui, "HighlightedLine::run").collect();
        runs.sort_by(|a, b| a.absolute_position().x.total_cmp(&b.absolute_position().x));
        assert_eq!(runs.len(), parts.len());
        key(&ui, Key::Home);
        for (i, (part, run)) in parts.iter().zip(&runs).enumerate() {
            let run_x = run.absolute_position().x - input.absolute_position().x;
            let caret_x = ui.get_caret_x();
            assert!(
                (run_x - caret_x).abs() * scale_factor <= 1.0,
                "token {i} ({part:?}) at scale {scale_factor}: run x={run_x}, caret x={caret_x}",
            );
            for _ in part.text.bytes() {
                key(&ui, Key::RightArrow);
            }
        }
    }
}

#[test]
fn read_only_line_copies_a_pointer_selection_verbatim() {
    use slint::platform::{Key, PointerEventButton, WindowEvent};

    let text = "def  hello(): return 42  # café";
    let ui = code_fixture(text);
    let input = ElementHandle::find_by_accessible_label(&ui, text)
        .next()
        .unwrap();
    assert_eq!(input.accessible_read_only(), Some(true));
    key(&ui, Key::Home);
    let origin = input.absolute_position();
    let y = origin.y + input.size().height / 2.0;
    for _ in 0..5 {
        key(&ui, Key::RightArrow);
    }
    let from = slint::LogicalPosition::new(origin.x + ui.get_caret_x(), y);
    key(&ui, Key::End);
    let to = slint::LogicalPosition::new(origin.x + ui.get_caret_x(), y);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_secs(1));
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: from,
        button: PointerEventButton::Left,
    });
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: to });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: to,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    key(&ui, "c");
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    ui.invoke_paste_copy();
    assert_eq!(ui.get_copied().as_str(), "hello(): return 42  # café");
    key(&ui, "x");
    assert_eq!(input.accessible_label().unwrap().as_str(), text);
}
