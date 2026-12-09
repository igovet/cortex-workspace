//! Spike: runtime font registration and a variable font's weight axis.
//!
//! `SPIKE_VARIABLE_FONT=<path to a variable .ttf>` and `SPIKE_VARIABLE_FAMILY=<its family name>`
//! name the font; it is registered with the shared fontique collection (Slint's
//! `unstable-fontique-012` collection, the runtime route, as opposed to the compile-time
//! `import "x.ttf"` of the fonts example). The window then shows the
//! family at weights 100..900 so a screenshot shows whether the weight axis is honoured or the
//! nearest static instance is picked. `SPIKE_EXIT_MS=<n>` quits after n milliseconds.
//!
//! ```text
//! cargo run --locked --offline -p workspace-slint-ui --features spike --example fontvar
//! ```

use slint::ComponentHandle;

slint::slint! {
    #[edition = "1.19"]

    export component WeightWindow inherits Window {
        in property <string> family;
        title: "Variable font spike";
        background: rgb(20, 22, 26);
        preferred-width: 760px;
        preferred-height: 420px;
        VerticalLayout {
            padding: 12px;
            spacing: 2px;
            for weight in [100, 200, 300, 400, 500, 600, 700, 800, 900]: Text {
                text: "Weight " + weight + "  Hamburgefonstiv 0123456789 Съешь же ещё";
                color: rgb(232, 234, 237);
                font-family: root.family;
                font-weight: weight;
                font-size: 18px;
            }
        }
    }
}

fn main() {
    let path =
        std::env::var("SPIKE_VARIABLE_FONT").expect("SPIKE_VARIABLE_FONT names the font file");
    let family =
        std::env::var("SPIKE_VARIABLE_FAMILY").expect("SPIKE_VARIABLE_FAMILY names the family");
    // The window creation initialises the platform, which the shared collection needs.
    let window = WeightWindow::new().expect("create the weight window");
    let data = std::fs::read(&path).expect("read the font file");
    let mut collection = slint::fontique_012::shared_collection();
    let fonts = collection.register_fonts(
        slint::fontique_012::fontique::Blob::new(std::sync::Arc::new(data)),
        None,
    );
    println!(
        "registered {path}: {} family(ies), {} face(s)",
        fonts.len(),
        fonts.iter().map(|(_, f)| f.len()).sum::<usize>()
    );
    window.set_family(family.into());
    if let Some(ms) = std::env::var("SPIKE_EXIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        slint::Timer::single_shot(std::time::Duration::from_millis(ms), || {
            slint::quit_event_loop().ok();
        });
    }
    window.run().expect("run the weight window");
}
