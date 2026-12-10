//! Spike: text input, IME, multi-line selection, clipboard, file drop and AT-SPI exposure.
//!
//! The window uses absolute coordinates so scripted input (xdotool) can aim at fixed spots:
//! the multi-line field is at (10,40) 700x150, the one-line field at (10,210) 700x36, the
//! buttons at y=260 and the drop zone at (10,310) 700x70, all in window pixels.
//!
//! Every interesting event is printed as one `EVENT ...` line on stdout:
//! the Slint `edited` callback, each winit `Ime`/`DroppedFile`/`HoveredFile` event reaching the
//! window (through `WinitWindowAccessor::on_winit_window_event`), and the dropped file list.
//! `SPIKE_EXIT_MS=<n>` quits after n milliseconds. Run it with
//! `cargo run --locked --offline -p workspace-slint-ui --features spike --example text_input`.

use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, SharedString};

slint::slint! {
    #[edition = "1.19"]

    component Btn inherits Rectangle {
        in property <string> label;
        callback activated();
        background: touch.has-hover ? rgb(60, 70, 90) : rgb(43, 47, 55);
        border-radius: 4px;
        accessible-role: button;
        accessible-label: root.label;
        accessible-action-default => {
            root.activated();
        }
        Text {
            accessible-role: none;
            text: root.label;
            color: rgb(232, 234, 237);
            horizontal-alignment: center;
            vertical-alignment: center;
        }
        touch := TouchArea {
            clicked => {
                root.activated();
            }
        }
    }

    export component TextWindow inherits Window {
        title: "Text input spike";
        background: rgb(20, 22, 26);
        width: 720px;
        height: 420px;
        in-out property <string> body: "line one: the quick brown fox\nline two: jumps over\nline three: the lazy dog";
        in-out property <string> message;
        in-out property <string> dropped: "nothing dropped yet";
        out property <int> body-cursor: body-input.cursor-position-byte-offset;
        out property <int> body-anchor: body-input.anchor-position-byte-offset;
        out property <string> message-preedit: message-input.preedit-text;
        callback body-edited(string);
        callback message-edited(string);
        callback message-accepted(string);

        public function select-body-range(anchor: int, focus: int) {
            body-input.focus();
            body-input.set-selection-offsets(anchor, focus);
        }
        public function body-select-all() {
            body-input.focus();
            body-input.select-all();
        }
        public function body-copy() {
            body-input.copy();
        }
        public function body-paste() {
            body-input.focus();
            body-input.paste();
        }
        public function body-cut() {
            body-input.cut();
        }

        Text {
            x: 10px;
            y: 10px;
            text: "Body (multi-line) and message (one line)";
            color: rgb(154, 160, 170);
        }
        Rectangle {
            x: 10px;
            y: 40px;
            width: 700px;
            height: 150px;
            background: rgb(27, 30, 36);
            border-color: body-input.has-focus ? rgb(110, 168, 254) : rgb(43, 47, 55);
            border-width: 1px;
            body-input := TextInput {
                x: 8px;
                y: 6px;
                width: parent.width - 16px;
                height: parent.height - 12px;
                single-line: false;
                wrap: word-wrap;
                color: rgb(232, 234, 237);
                accessible-label: "Body";
                text <=> root.body;
                edited => {
                    root.body-edited(self.text);
                }
            }
        }
        Rectangle {
            x: 10px;
            y: 210px;
            width: 700px;
            height: 36px;
            background: rgb(27, 30, 36);
            border-color: message-input.has-focus ? rgb(110, 168, 254) : rgb(43, 47, 55);
            border-width: 1px;
            message-input := TextInput {
                x: 8px;
                width: parent.width - 16px;
                height: parent.height;
                vertical-alignment: center;
                color: rgb(232, 234, 237);
                accessible-label: "Message";
                text <=> root.message;
                edited => {
                    root.message-edited(self.text);
                }
                accepted => {
                    root.message-accepted(self.text);
                }
            }
        }
        Btn {
            x: 10px;
            y: 260px;
            width: 100px;
            height: 34px;
            label: "Select all";
            activated => {
                root.body-select-all();
            }
        }
        Btn {
            x: 120px;
            y: 260px;
            width: 100px;
            height: 34px;
            label: "Copy";
            activated => {
                root.body-copy();
            }
        }
        Btn {
            x: 230px;
            y: 260px;
            width: 100px;
            height: 34px;
            label: "Paste";
            activated => {
                root.body-paste();
            }
        }
        Btn {
            x: 340px;
            y: 260px;
            width: 100px;
            height: 34px;
            label: "Cut";
            activated => {
                root.body-cut();
            }
        }
        Rectangle {
            x: 10px;
            y: 310px;
            width: 700px;
            height: 70px;
            background: rgb(27, 30, 36);
            accessible-role: text;
            accessible-label: "Drop zone";
            accessible-description: root.dropped;
            Text {
                accessible-role: none;
                x: 8px;
                width: parent.width - 16px;
                height: parent.height;
                wrap: word-wrap;
                vertical-alignment: center;
                text: root.dropped;
                color: rgb(232, 234, 237);
            }
        }
        Text {
            x: 10px;
            y: 392px;
            text: "cursor " + root.body-cursor + " anchor " + root.body-anchor + " preedit '" + root.message-preedit + "'";
            color: rgb(154, 160, 170);
        }
    }
}

fn main() {
    let window = TextWindow::new().expect("create the text window");

    window.on_body_edited(|text| {
        println!(
            "EVENT edited field=body bytes={} text={:?}",
            text.len(),
            text
        )
    });
    window.on_message_edited(|text| println!("EVENT edited field=message text={text:?}"));
    window.on_message_accepted(|text| println!("EVENT accepted field=message text={text:?}"));

    window.show().expect("show the text window");

    // The winit window exists once the window is shown; the hook sees every winit event
    // before Slint does, which is the only place external file drops are visible.
    let weak = window.as_weak();
    let hooked = window.window().has_winit_window();
    println!("EVENT winit-window-present={hooked}");
    window.window().on_winit_window_event(move |_, event| {
        use winit::event::{Ime, WindowEvent};
        match event {
            WindowEvent::Ime(Ime::Enabled) => println!("EVENT winit-ime Enabled"),
            WindowEvent::Ime(Ime::Disabled) => println!("EVENT winit-ime Disabled"),
            WindowEvent::Ime(Ime::Preedit(text, cursor)) => {
                println!("EVENT winit-ime Preedit text={text:?} cursor={cursor:?}")
            }
            WindowEvent::Ime(Ime::Commit(text)) => println!("EVENT winit-ime Commit text={text:?}"),
            WindowEvent::HoveredFile(path) => {
                println!("EVENT winit-drop HoveredFile {}", path.display())
            }
            WindowEvent::HoveredFileCancelled => println!("EVENT winit-drop HoveredFileCancelled"),
            WindowEvent::DroppedFile(path) => {
                println!("EVENT winit-drop DroppedFile {}", path.display());
                if let Some(window) = weak.upgrade() {
                    window.set_dropped(SharedString::from(format!("Dropped: {}", path.display())));
                }
            }
            _ => {}
        }
        EventResult::Propagate
    });

    if let Some(ms) = std::env::var("SPIKE_EXIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        slint::Timer::single_shot(std::time::Duration::from_millis(ms), || {
            slint::quit_event_loop().ok();
        });
    }
    // Print the observable state on request so scripts can assert on it.
    let weak = window.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(500),
        move || {
            if let Some(window) = weak.upgrade() {
                println!(
                    "STATE body={:?} message={:?} cursor={} anchor={} preedit={:?}",
                    window.get_body(),
                    window.get_message(),
                    window.get_body_cursor(),
                    window.get_body_anchor(),
                    window.get_message_preedit()
                );
            }
        },
    );
    slint::run_event_loop().expect("run the event loop");
}
