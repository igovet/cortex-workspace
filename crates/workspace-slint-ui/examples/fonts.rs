//! Spike: the bundled font families embedded through `import "<font>.ttf"`.
//!
//! The window shows every family in regular and bold with a Latin and a Cyrillic line.
//! `SPIKE_EXIT_MS=<n>` quits after n milliseconds so a script can capture the window first.
//!
//! The library crate selects no Slint backend; the `spike` feature turns on the winit backends
//! and renderers for the examples:
//!
//! ```text
//! cargo run --locked --offline -p workspace-slint-ui --features spike --example fonts
//! ```

slint::slint! {
    #[edition = "1.19"]
    import "../assets/fonts/inter/Inter-Regular.ttf";
    import "../assets/fonts/inter/Inter-Bold.ttf";
    import "../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf";
    import "../assets/fonts/jetbrains-mono/JetBrainsMono-Bold.ttf";
    import "../assets/fonts/noto-sans/NotoSans-Regular.ttf";
    import "../assets/fonts/noto-sans/NotoSans-Bold.ttf";
    import "../assets/fonts/noto-serif/NotoSerif-Regular.ttf";
    import "../assets/fonts/noto-serif/NotoSerif-Bold.ttf";
    import "../assets/fonts/charter/charter_regular.ttf";
    import "../assets/fonts/charter/charter_bold.ttf";
    import "../assets/fonts/charter/charter_italic.ttf";
    import "../assets/fonts/charter/charter_bold_italic.ttf";

    component Sample inherits Rectangle {
        in property <string> family;
        height: 98px;
        VerticalLayout {
            padding: 4px;
            spacing: 2px;
            Text {
                text: root.family;
                color: rgb(110, 168, 254);
                font-family: "Inter";
                font-size: 11px;
            }
            Text {
                text: "Hamburgefonstiv 0123456789 {}[]() -> != Съешь же ещё этих мягких булок";
                color: rgb(232, 234, 237);
                font-family: root.family;
                font-size: 17px;
            }
            Text {
                text: "Hamburgefonstiv 0123456789 {}[]() -> != Съешь же ещё этих мягких булок";
                color: rgb(232, 234, 237);
                font-family: root.family;
                font-weight: 700;
                font-size: 17px;
            }
            Text {
                text: "Italic request: Hamburgefonstiv Съешь же ещё";
                color: rgb(232, 234, 237);
                font-family: root.family;
                font-italic: true;
                font-size: 17px;
            }
        }
    }

    export component FontsWindow inherits Window {
        title: "Fonts spike";
        background: rgb(20, 22, 26);
        preferred-width: 820px;
        preferred-height: 540px;
        VerticalLayout {
            padding: 12px;
            spacing: 4px;
            Sample { family: "Inter"; }
            Sample { family: "JetBrains Mono"; }
            Sample { family: "Noto Sans"; }
            Sample { family: "Noto Serif"; }
            Sample { family: "Charter"; }
        }
    }
}

fn main() {
    let window = FontsWindow::new().expect("create the fonts window");
    if std::env::var_os("SPIKE_FALLBACK").is_some() {
        // Charter has no Cyrillic: make the bundled Noto Serif the Cyrillic glyph fallback so the
        // result does not depend on which fonts the system has. The platform exists once a
        // window was created, which `shared_collection` requires.
        use slint::fontique_012::{fontique, shared_collection};
        let mut collection = shared_collection();
        for (script, family) in [(*b"Cyrl", "Noto Serif")] {
            let id = collection
                .family_id(family)
                .expect("the imported family is registered");
            collection.append_fallbacks(
                fontique::FallbackKey::new(fontique::Script::from_bytes(script), None),
                [id].into_iter(),
            );
        }
        println!("EVENT cyrillic fallback registered");
    }
    if let Some(ms) = std::env::var("SPIKE_EXIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        slint::Timer::single_shot(std::time::Duration::from_millis(ms), || {
            slint::quit_event_loop().ok();
        });
    }
    window.run().expect("run the fonts window");
}
