//! Right-click a real question link in the installed app and observe each native action.

use super::input::{Input, Node, DEFAULT_ROLES};
use super::util::*;
use crate::json::Res;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};

pub const FILE: &str = "file-menu-evidence.txt";
const LINK: &str = "Menu evidence";
const LINE: usize = 180;
const COLUMN: usize = 7;
const SCENE: &str = "Fixture menu target on line 180";
const FIRST_LINE: &str = "Fixture menu top on line 1";
const CODE: &str = "Open in Code";
const EDITOR: &str = "Open in VS Code";
const REVEAL: &str = "Show in file manager";

pub fn seed(root: &Path) -> Res<()> {
    let mut text = format!("{FIRST_LINE}\n");
    for line in 2..=360 {
        if line == LINE {
            writeln!(text, "{SCENE}").unwrap();
        } else {
            writeln!(text, "Fixture source line {line:03}").unwrap();
        }
    }
    write(&root.join(FILE), &text)
}

pub fn install_editor_fixture(home: &Path) -> Res<()> {
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    let code = bin.join("code");
    require(
        !code.exists(),
        "editor fixture would replace an existing program",
    )?;
    write(
        &code,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$HOME/.local/file-menu-editor-argv\"\n",
    )?;
    chmod(&code, 0o700)
}

struct BusMonitor(Child);

impl Drop for BusMonitor {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn menu_action<'a>(nodes: &'a [Node], label: &str) -> Option<&'a Node> {
    let panel = nodes.iter().find(|node| {
        node.name == "File path" && node.role == "dialog" && node.w > 0 && node.h > 0
    })?;
    let mut matches = nodes.iter().filter(|node| {
        node.name == label
            && DEFAULT_ROLES.contains(&node.role.as_str())
            && node.enabled
            && node.w > 0
            && node.h > 0
            && node.x >= panel.x
            && node.y >= panel.y
            && node.x + node.w <= panel.x + panel.w
            && node.y + node.h <= panel.y + panel.h
    });
    let action = matches.next()?;
    matches.next().is_none().then_some(action)
}

fn click_action(input: &Input, logs: &Path, label: &str) -> Res<()> {
    let bounds = |nodes: &[Node]| menu_action(nodes, label).map(|n| (n.x, n.y, n.w, n.h));
    let mut previous = None;
    let (x, y, w, h) = wait_with(&format!("stable {label} inside File path"), 30, || {
        let current = bounds(&input.nodes()?);
        let stable = if current == previous { current } else { None };
        previous = current;
        Ok(stable)
    })?;
    let (pointer_x, pointer_y) = (x as f64 + w as f64 / 2.0, y as f64 + h as f64 / 2.0);
    input.move_to(pointer_x, pointer_y)?;
    sleep_ms(100);
    let before = input.nodes()?;
    write(
        &logs.join(format!("file-menu-{label}-before.txt")),
        &format!("pointer: {pointer_x},{pointer_y}\n{before:#?}"),
    )?;
    require(
        bounds(&before) == Some((x, y, w, h)),
        "file menu target moved under the pointer",
    )?;
    input.button(true)?;
    sleep_ms(60);
    input.button(false)?;
    write(
        &logs.join(format!("file-menu-{label}-after.txt")),
        &format!("{:#?}", input.nodes()?),
    )
}

fn open(input: &Input) -> Res<()> {
    let link = wait_with("fixture question file link", 30, || {
        input.find(LINK, &["link"], false)
    })?;
    input.right_click_at(
        link.x as f64 + link.w as f64 / 2.0,
        link.y as f64 + link.h as f64 / 2.0,
    )?;
    wait("file link actions exposed together", || {
        let nodes = input.nodes()?;
        Ok([CODE, EDITOR, REVEAL]
            .iter()
            .all(|label| menu_action(&nodes, label).is_some()))
    })
}

pub fn check(input: &Input, logs: &Path, root: &Path, store: &Path) -> Res<()> {
    let task = super::native::query(store, "SELECT task_id FROM workspace_tasks")?;
    require(
        !task.is_empty() && !task.contains('\n'),
        "expected one exact fixture task",
    )?;
    let file = root.join(FILE);
    let root = root
        .to_str()
        .ok_or("fixture checkout requires a UTF-8 path")?;
    let file = file.to_str().ok_or("fixture file requires a UTF-8 path")?;
    let home = std::env::var("HOME").map_err(|_| "HOME unset")?;
    let captured = Path::new(&home).join(".local/file-menu-editor-argv");
    require(
        !captured.exists(),
        "editor invocation evidence already exists",
    )?;

    open(input)?;
    click_action(input, logs, EDITOR)?;
    wait("editor action closed the file menu", || {
        Ok(!input.has("File path", &["dialog"])?)
    })?;
    let expected = format!("--reuse-window\n{root}\n--goto\n{file}:{LINE}:{COLUMN}\n");
    // The launcher starts the editor asynchronously. Closing the menu can precede
    // the editor process writing the receipt.
    let observed = wait_with(
        "complete editor invocation receipt",
        15,
        || match fs::read_to_string(&captured) {
            Ok(argv)
                if argv.lines().count() >= expected.lines().count() && argv.ends_with('\n') =>
            {
                Ok(Some(argv))
            }
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("read editor invocation: {error}")),
        },
    );
    if observed.is_err() {
        if let Ok(partial) = fs::read_to_string(&captured) {
            write(&logs.join("file-menu-editor-argv.txt"), &partial)?;
        }
    }
    let argv = observed?;
    write(&logs.join("file-menu-editor-argv.txt"), &argv)?;
    require(
        argv == expected,
        "editor invocation did not match the exact checkout, file, line and column",
    )?;

    let bus = logs.join("file-menu-show-items.log");
    let bus_out = fs::File::create(&bus).map_err(|e| e.to_string())?;
    let monitor = BusMonitor(
        Command::new("stdbuf")
            .args([
                "-oL",
                "dbus-monitor",
                "--session",
                "type='method_call',destination='org.freedesktop.FileManager1',path='/org/freedesktop/FileManager1',interface='org.freedesktop.FileManager1',member='ShowItems'",
            ])
            .stdin(Stdio::null())
            .stdout(bus_out)
            .spawn()
            .map_err(|e| format!("start private bus monitor: {e}"))?,
    );
    wait("private bus monitor ready", || {
        Ok(fs::read_to_string(&bus).is_ok_and(|s| s.contains("member=NameAcquired")))
    })?;
    open(input)?;
    click_action(input, logs, REVEAL)?;
    wait("FileManager1.ShowItems observed", || {
        let text = fs::read_to_string(&bus).map_err(|e| e.to_string())?;
        Ok(text
            .split_once("member=ShowItems\n")
            .is_some_and(|(_, body)| body.contains("\n   string \"\"\n")))
    })?;
    wait("reveal action settled", || Ok(!input.has("Opening…", &[])?))?;
    drop(monitor);
    let calls = fs::read_to_string(&bus).map_err(|e| e.to_string())?;
    let (_, body) = calls
        .split_once("member=ShowItems\n")
        .ok_or("missing ShowItems call")?;
    require(
        body == format!("   array [\n      string \"file://{file}\"\n   ]\n   string \"\"\n"),
        "expected one ShowItems call containing only the fixture file URI",
    )?;
    if input.has("File path", &["dialog"])? {
        input.key("Escape")?;
        wait("file menu closed", || {
            Ok(!input.has("File path", &["dialog"])?)
        })?;
    }

    open(input)?;
    click_action(input, logs, CODE)?;
    let code = wait_with(
        "Code opened the file and jumped to its target region",
        30,
        || {
            let nodes = input.nodes()?;
            let editor = nodes.iter().any(|node| {
                node.name == format!("Read {FILE}") || node.name == format!("Edit {FILE}")
            });
            Ok((editor
                && nodes.iter().any(|node| node.both().contains(SCENE))
                && !nodes.iter().any(|node| node.both().contains(FIRST_LINE)))
            .then_some(nodes))
        },
    )?;
    let scene = code
        .into_iter()
        .find(|node| node.both().contains(SCENE))
        .unwrap();
    emit(
        "installed_file_menu_actions",
        vec![
            ("backend", s(&input.backend)),
            ("task", s(task)),
            ("checkout", s(root)),
            ("file", s(file)),
            ("requested_line", n(LINE as i64)),
            ("code_viewport_observation", scene.json()),
            ("editor_argv", s(argv)),
            ("file_manager_show_items_body", s(body)),
        ],
    );
    input.click("Back", &[], false)?;
    wait("question restored after opening Code", || {
        input.has(LINK, &["link"])
    })
}
