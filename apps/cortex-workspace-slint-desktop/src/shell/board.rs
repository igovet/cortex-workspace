//! The machine Board as the shell's page shows it: the shared board
//! (`workspace_client_core::views::board`) of the shell's machine, turned into the
//! screen's columns and cards with the webview's words (board.tsx, selectors.ts).
//!
//! Cards are listed in a stable order (by project and task) so each card keeps its
//! element in the screen's card layer. [`BoardMotion`] decides each card's
//! `motion-key`: it stays the same while the card's column changes (so the card crosses
//! to its new place) and while it moves within a column whose place and width stayed
//! (so the cards a crossing card leaves or joins slide along with it, DESIGN.md list
//! displacement); it changes when the columns around it opened or closed (so it lands
//! there at once). Nothing animates unless a card's place actually changed.
//!
//! A card is as tall as its content (board.tsx `Card`): its title takes one or two
//! lines and its branch line shows only when the task has one. Each card reports its
//! title's line count at its width ([`BoardMotion::measured`]); the cards below it in
//! its column are placed from those counts.
//!
//! Starting, resuming and continuing tasks are not available in the native app yet:
//! those card actions show why instead of acting. The scope menu, the List view, the
//! filter and the task menu are not ported yet: they are shown off, each with why. The
//! webview's route line (`.card-b`, the sprint route of a task) is not shown: the
//! client core does not read sprint routes.

use super::client::ClientIndex;
use std::collections::BTreeMap;
use workspace_client_core::{
    model::ConflictState,
    store::{
        selectors::{awaits_owner, card_fact, ColumnId, Fact},
        TaskView,
    },
    views::board::{card_action, card_age, machine_board, CardActionKind, MachineBoard},
};
use workspace_slint_ui::{
    vertical_text::{vertical_label, VerticalLabel},
    BoardCard, BoardColumn, BoardState, BoardView, StatusKind,
};

/// The board's loading line (`EmptyUntilRead` in board.tsx).
pub const LOADING: &str = "Loading the board…";
/// The empty board's one line (board.tsx `MachineBoard`).
pub const NO_TASKS: &str = "No tasks to show on this machine";
pub const NO_PROJECTS: &str = "No projects on this machine yet";
pub const NO_PROJECT_TASKS: &str = "No tasks in this project yet";
pub const PROJECT_UNAVAILABLE: &str = "Project unavailable on this machine";
/// The empty board's one action.
pub const BACK_HOME: &str = "Back to Home";
/// The scope of the machine Board without a project.
pub const ALL_PROJECTS: &str = "All projects";
/// Why Start, Resume and Continue are off on a card.
pub const RUN_REASON: &str = "Starting or resuming tasks from the native app is not available yet.";
/// Why the toolbar's scope menu, List view and filter, and a card's task menu, are off.
pub const SCOPE_REASON: &str = "Choosing the board scope is not in the native app yet.";
pub const LIST_REASON: &str = "The List view is not in the native app yet.";
pub const FILTER_REASON: &str = "Filtering tasks is not in the native app yet.";
pub const MENU_REASON: &str = "The task menu is not in the native app yet.";
/// The size the strips' vertical names are drawn at (`.col.strip .v`, `--t-cap`).
const STRIP_TEXT: f32 = 12.0;

/// Where a card is drawn: its column (by id and place) and its row, and the column
/// counts that decide the column width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot {
    column: ColumnId,
    index: usize,
    open_before: usize,
    strips_before: usize,
    row: usize,
    open_total: usize,
    strips_total: usize,
    archive: bool,
    lines_before: usize,
    details_before: usize,
}

/// The cards' crossing identities between two draws of the same board (see the module
/// documentation). A new board (opened, or another scope) starts afresh.
#[derive(Default)]
pub struct BoardMotion {
    slots: BTreeMap<String, (Slot, u32)>,
    /// Each card's title line count as the card last measured it (kept across boards:
    /// it depends only on the title and the column width).
    lines: BTreeMap<String, i32>,
    /// A measurement changed a count and the cards are not placed again yet.
    pending: bool,
}

impl BoardMotion {
    /// A newly opened board places its cards afresh (the measured lines stay).
    pub fn restart(&mut self) {
        self.slots.clear();
    }

    /// Records a card's measured title lines; true when the cards must be placed again
    /// and no new placing is scheduled yet.
    pub fn measured(&mut self, card: &str, lines: i32) -> bool {
        let lines = lines.clamp(1, 2);
        if self.lines.get(card) == Some(&lines) {
            return false;
        }
        self.lines.insert(card.to_owned(), lines);
        !std::mem::replace(&mut self.pending, true)
    }

    /// The scheduled placing ran.
    pub fn placed(&mut self) {
        self.pending = false;
    }

    fn title_lines(&self, card: &str) -> i32 {
        self.lines.get(card).copied().unwrap_or(1)
    }

    /// The card's motion key for `slot`, and the slot remembered for the next draw.
    fn key(&self, card: &str, slot: Slot) -> (String, u32) {
        let generation = match self.slots.get(card) {
            Some((was, generation))
                if was.column != slot.column || was == &slot || same_lanes(was, &slot) =>
            {
                *generation
            }
            Some((_, generation)) => generation + 1,
            None => 0,
        };
        (format!("{card}#{generation}"), generation)
    }
}

/// The card stayed in a column laid out as before (same place, same open columns and
/// strips) and a card joined or left above it, so it slides to its new row. A card
/// placed again only because a title above it was measured lands at once.
fn same_lanes(was: &Slot, now: &Slot) -> bool {
    was.row != now.row
        && was.column == now.column
        && was.index == now.index
        && was.open_before == now.open_before
        && was.strips_before == now.strips_before
        && was.open_total == now.open_total
        && was.strips_total == now.strips_total
        && was.archive == now.archive
}

/// The page's view, columns and cards, and for keyboard moves each card's column and
/// row (`places`, in card order).
#[derive(Clone, Debug, PartialEq)]
pub struct BoardModel {
    pub view: BoardView,
    pub columns: Vec<BoardColumn>,
    pub cards: Vec<BoardCard>,
    pub places: Vec<(String, usize, usize)>,
}

fn tone_kind(tone: &str) -> StatusKind {
    match tone {
        "st-run" => StatusKind::Running,
        "st-warn" => StatusKind::Warning,
        "st-bad" => StatusKind::Danger,
        "st-ok" => StatusKind::Okay,
        _ => StatusKind::Idle,
    }
}

/// The ShellIcons mark for a webview icon name (`loader` is the working mark); a name
/// the shell has no mark for draws none.
pub fn mark(icon: &str) -> &'static str {
    match icon {
        "loader" | "working" => "working",
        "question" => "question",
        "circle" => "circle",
        "eye" => "eye",
        "merge" => "merge",
        "check-circle" => "check-circle",
        // A done card's state (`I n="check"`): the plain tick.
        "check" => "check",
        "alert" => "alert",
        "archive" => "archive",
        "layers" => "layers",
        "pin" => "pin",
        "hourglass" => "hourglass",
        "pause" => "pause",
        "shield" => "shield",
        "x-circle" => "x-circle",
        _ => "",
    }
}

/// A strip's name, one letter per line (a space becomes an empty line between words).
pub fn stacked(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c == ' ' {
                String::new()
            } else {
                c.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn conflicted(view: &TaskView) -> bool {
    matches!(
        view.presentation().conflict,
        Some(ConflictState::Conflict | ConflictState::Failed)
    )
}

/// The task's branch (task-branch.tsx `taskBranch`): none in a project without Git.
fn branch(view: &TaskView) -> String {
    if view.has_git == Some(false) {
        return String::new();
    }
    view.presentation()
        .checkout_branch
        .clone()
        .unwrap_or_default()
}

fn card(view: &TaskView, motion_key: String, title_lines: i32, slot: &Slot, now: i64) -> BoardCard {
    const DRAFT_SAVED: &str = "Draft saved. Creating task…";
    let pending = view.task.presentation.draft_pending == Some(true);
    let fact = if pending {
        Fact {
            text: DRAFT_SAVED.into(),
            tone: "st-run",
            icon: "loader",
            spin: true,
        }
    } else {
        card_fact(view)
    };
    let action = card_action(view);
    let bad = conflicted(view);
    BoardCard {
        key: view.key.task_id.as_str().into(),
        motion_key: motion_key.into(),
        title: view.title().into(),
        project: view.project.name.as_str().into(),
        branch: branch(view).into(),
        title_lines,
        lines_before: slot.lines_before as i32,
        details_before: slot.details_before as i32,
        fact: fact.text.as_str().into(),
        fact_icon: mark(fact.icon).into(),
        fact_tone: tone_kind(fact.tone),
        fact_toned: !fact.tone.is_empty(),
        fact_working: fact.spin,
        age: card_age(view.at, now).into(),
        action: action
            .as_ref()
            .map(|a| a.label.as_str())
            .unwrap_or_default()
            .into(),
        action_enabled: !pending
            && action.as_ref().is_some_and(|a| a.kind == CardActionKind::Go),
        action_line: action.as_ref().is_some_and(|a| a.line),
        action_reason: match action.as_ref().map(|a| a.kind) {
            Some(_) if pending => DRAFT_SAVED.into(),
            Some(CardActionKind::Go) | None => Default::default(),
            Some(_) => RUN_REASON.into(),
        },
        need_you: !bad && awaits_owner(view),
        bad,
        row: slot.row as i32,
        open_before: slot.open_before as i32,
        strips_before: slot.strips_before as i32,
    }
}

fn empty_message(
    client: &ClientIndex,
    project: Option<&str>,
    board: &MachineBoard,
) -> &'static str {
    match project {
        Some(_) if board.missing_project => PROJECT_UNAVAILABLE,
        Some(_) => NO_PROJECT_TASKS,
        None if client.project_count() == 0 => NO_PROJECTS,
        None => NO_TASKS,
    }
}

/// The Board page of the shell's machine (`project` narrows it to one project), at
/// `now` (milliseconds) for the cards' ages. `motion` carries the cards' crossing
/// identities from the previous draw and is updated for the next one.
pub fn board(
    client: &ClientIndex,
    project: Option<&str>,
    now: i64,
    motion: &mut BoardMotion,
) -> BoardModel {
    let board = machine_board(client.index(), client.machine_id(), project);
    let open_total = board.columns.iter().filter(|column| column.open()).count();
    let strips_total = board.columns.len() - open_total;
    let archive = board.archived > 0;

    let mut columns = Vec::new();
    let mut placed: Vec<(String, String, BoardCard, Slot)> = Vec::new();
    let (mut open_before, mut strips_before) = (0, 0);
    // The tallest column, by its nominal height at 100% text (22 px title lines, 21 px
    // detail lines, 123 px per card): its card count and its extra lines.
    let mut tallest = (0usize, 0usize, 0usize);
    for (index, column) in board.columns.iter().enumerate() {
        let open = column.open();
        let strip = vertical_label(&column.label, STRIP_TEXT).unwrap_or_default();
        columns.push(BoardColumn {
            id: column.id.id().into(),
            label: column.label.as_str().into(),
            icon: mark(column.icon).into(),
            tone: tone_kind(column.tone),
            toned: !column.tone.is_empty(),
            count: column.cards.len() as i32,
            open,
            open_before: open_before as i32,
            strips_before: strips_before as i32,
            strip_path: strip.commands.into(),
            strip_path_width: strip.width,
            strip_path_height: strip.height,
            strip_label: stacked(&column.label).into(),
        });
        let (mut lines_before, mut details_before) = (0, 0);
        for (row, view) in column.cards.iter().enumerate() {
            let key = view.key.task_id.to_string();
            let title_lines = motion.title_lines(&key);
            let slot = Slot {
                column: column.id,
                index,
                open_before,
                strips_before,
                row,
                open_total,
                strips_total,
                archive,
                lines_before,
                details_before,
            };
            let (motion_key, _) = motion.key(&key, slot);
            let order = format!("{}\u{0}{}", view.key.project.project_id, view.key.task_id);
            let card = card(view, motion_key, title_lines, &slot, now);
            lines_before += (title_lines - 1) as usize;
            details_before += usize::from(!card.branch.is_empty());
            placed.push((order, key, card, slot));
        }
        let height =
            |(rows, lines, details): (usize, usize, usize)| rows * 123 + lines * 22 + details * 21;
        let this = (column.cards.len(), lines_before, details_before);
        if height(this) > height(tallest) {
            tallest = this;
        }
        if open {
            open_before += 1;
        } else {
            strips_before += 1;
        }
    }
    placed.sort_by(|a, b| a.0.cmp(&b.0));

    let mut slots = BTreeMap::new();
    let mut places = Vec::new();
    let mut cards = Vec::new();
    for (_, key, card, slot) in placed {
        let generation = card
            .motion_key
            .rsplit_once('#')
            .and_then(|(_, generation)| generation.parse().ok())
            .unwrap_or(0);
        slots.insert(key.clone(), (slot, generation));
        places.push((key, slot.index, slot.row));
        cards.push(card);
    }
    motion.slots = slots;

    let state = if board.task_count() > 0 {
        BoardState::Ready
    } else if client.settled() {
        BoardState::Empty
    } else {
        BoardState::Loading
    };
    let scope = match project {
        None => ALL_PROJECTS.to_owned(),
        Some(id) => client
            .projects()
            .iter()
            .find(|summary| summary.project.id.as_str() == id)
            .map(|summary| summary.project.name.clone())
            .unwrap_or_else(|| "Project unavailable".into()),
    };
    let archive_label = if archive {
        format!("Archive {}", board.archived)
    } else {
        String::new()
    };
    let archive_path = if archive {
        vertical_label(&archive_label, STRIP_TEXT).unwrap_or_default()
    } else {
        VerticalLabel::default()
    };
    let view = BoardView {
        state,
        scope: scope.into(),
        empty_message: match state {
            BoardState::Empty => empty_message(client, project, &board).into(),
            _ => Default::default(),
        },
        empty_action: match state {
            BoardState::Empty => BACK_HOME.into(),
            _ => Default::default(),
        },
        archive_strip_label: stacked(&archive_label).into(),
        archive_label: archive_label.into(),
        archive_path: archive_path.commands.into(),
        archive_path_width: archive_path.width,
        archive_path_height: archive_path.height,
        open_count: open_total as i32,
        strip_count: strips_total as i32,
        rows: tallest.0 as i32,
        tallest_lines: tallest.1 as i32,
        tallest_details: tallest.2 as i32,
        scope_reason: SCOPE_REASON.into(),
        list_reason: LIST_REASON.into(),
        filter_reason: FILTER_REASON.into(),
        menu_reason: MENU_REASON.into(),
    };
    BoardModel {
        view,
        columns,
        cards,
        places,
    }
}

/// The card keyboard focus moves to from `key` by `dx` columns or `dy` rows (board.tsx
/// `moveOnBoard`): up and down within the column; left and right to the first card of
/// the nearest open column that way. None at an edge.
pub fn neighbour(places: &[(String, usize, usize)], key: &str, dx: i32, dy: i32) -> Option<String> {
    let &(_, column, row) = places.iter().find(|(card, ..)| card == key)?;
    if dy != 0 {
        let target = row.checked_add_signed(dy as isize)?;
        return places
            .iter()
            .find(|(_, c, r)| *c == column && *r == target)
            .map(|(card, ..)| card.clone());
    }
    if dx == 0 {
        return None;
    }
    let mut columns: Vec<usize> = places.iter().map(|(_, c, _)| *c).collect();
    columns.sort_unstable();
    columns.dedup();
    let next = if dx > 0 {
        columns.into_iter().find(|c| *c > column)
    } else {
        columns.into_iter().rev().find(|c| *c < column)
    }?;
    places
        .iter()
        .find(|(_, c, r)| *c == next && *r == 0)
        .map(|(card, ..)| card.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::seed;
    use workspace_client_core::views::board::crossings;

    fn client(seed: &seed::Seed) -> ClientIndex {
        let mut client = ClientIndex::new("local", None);
        for event in seed.events() {
            client.accept(&event);
        }
        client
    }

    fn column_keys(model: &BoardModel) -> Vec<(String, Vec<String>)> {
        model
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let mut keys: Vec<_> = model
                    .places
                    .iter()
                    .filter(|(_, c, _)| *c == index)
                    .map(|(key, _, row)| (*row, key.clone()))
                    .collect();
                keys.sort();
                (
                    column.label.to_string(),
                    keys.into_iter().map(|(_, key)| key).collect(),
                )
            })
            .collect()
    }

    fn crossed(seed: &seed::Seed) -> seed::Seed {
        let mut changed = seed::demo();
        changed.boards = seed.boards.clone();
        changed.boards[0].1[0] = seed::task("t1", "alpha", "Fix the login form", "review", None);
        changed
    }

    #[test]
    fn columns_follow_the_webview_order_with_cards_in_their_columns() {
        let model = board(&client(&seed::demo()), None, 0, &mut BoardMotion::default());
        assert_eq!(model.view.state, BoardState::Ready);
        assert_eq!(model.view.scope, ALL_PROJECTS);
        assert_eq!(
            column_keys(&model),
            [
                ("Needs you".to_owned(), vec!["t3".to_owned()]),
                ("Not started".into(), vec![]),
                ("Working".into(), vec!["t1".into(), "t2".into()]),
                ("Review".into(), vec!["t5".into()]),
                ("Ready to merge".into(), vec![]),
                ("Done".into(), vec!["t4".into()]),
            ]
        );
        // Closed, not verified appears only with cards; empty columns are strips.
        let open: Vec<_> = model
            .columns
            .iter()
            .map(|c| (c.open, c.open_before, c.strips_before))
            .collect();
        assert_eq!(
            open,
            [
                (true, 0, 0),
                (false, 1, 0),
                (true, 1, 1),
                (true, 2, 1),
                (false, 3, 1),
                (true, 3, 2)
            ]
        );
        assert_eq!(
            (
                model.view.open_count,
                model.view.strip_count,
                model.view.rows
            ),
            (4, 2, 2)
        );
        // Cards are listed in a stable order, by project and task.
        let keys: Vec<_> = model
            .cards
            .iter()
            .map(|card| card.key.to_string())
            .collect();
        assert_eq!(keys, ["t1", "t2", "t3", "t4", "t5"]);
        assert!(model.view.archive_label.is_empty());
    }

    #[test]
    fn a_card_shows_its_project_state_and_one_action() {
        let model = board(&client(&seed::demo()), None, 0, &mut BoardMotion::default());
        let card = |key: &str| {
            model
                .cards
                .iter()
                .find(|card| card.key == key)
                .unwrap()
                .clone()
        };
        let needs = card("t3");
        assert_eq!(
            (needs.title.as_str(), needs.project.as_str()),
            ("Answer the schema question", "Alpha")
        );
        assert!(needs.need_you && !needs.bad);
        assert_eq!(
            (needs.action.as_str(), needs.action_enabled),
            ("Answer", true)
        );
        let working = card("t1");
        assert!(!working.need_you);
        assert_eq!(working.fact.as_str(), "Working");
        assert_eq!(
            (working.action.as_str(), working.action_line),
            ("Open", true)
        );
        assert_eq!(card("t5").action.as_str(), "Review");
        assert!(card("t5").need_you, "a result to review waits on the owner");
        assert_eq!(card("t4").action.as_str(), "");
        // A done card's state draws its mark: the merged one here, and the webview's
        // tick (`I n="check"`) for a closed task's "Done".
        assert_eq!(card("t4").fact_icon.as_str(), "merge");
        assert_eq!(mark("check"), "check");
    }

    #[test]
    fn a_saved_draft_card_returns_to_its_normal_state_when_created() {
        let mut demo = seed::demo();
        let mut draft = seed::task("draft", "alpha", "Write release notes", "draft", None);
        draft.execution_id = None;
        draft.presentation.draft_pending = Some(true);
        demo.boards[0].1.push(draft);

        let mut motion = BoardMotion::default();
        let saved = board(&client(&demo), None, 0, &mut motion)
            .cards
            .into_iter()
            .find(|card| card.key == "draft")
            .unwrap();
        assert_eq!(saved.fact.as_str(), "Draft saved. Creating task…");
        assert!(saved.fact_working);
        assert_eq!(saved.fact_tone, StatusKind::Running);
        assert_eq!(saved.action.as_str(), "Start");
        assert!(!saved.action_enabled);
        assert_eq!(saved.action_reason, saved.fact);

        demo.boards[0]
            .1
            .last_mut()
            .unwrap()
            .presentation
            .draft_pending = None;
        let created = board(&client(&demo), None, 0, &mut motion)
            .cards
            .into_iter()
            .find(|card| card.key == "draft")
            .unwrap();
        assert_eq!(created.motion_key, saved.motion_key);
        assert_eq!(created.fact.as_str(), "Draft, ready to start");
        assert!(!created.fact_working);
        assert_eq!(created.action.as_str(), "Start");
        assert!(!created.action_enabled);
        assert_eq!(created.action_reason.as_str(), RUN_REASON);
    }

    #[test]
    fn a_column_change_keeps_the_crossing_identity_and_nothing_else_moves() {
        let demo = seed::demo();
        let mut motion = BoardMotion::default();
        let before = board(&client(&demo), None, 0, &mut motion);
        let keys = |model: &BoardModel| -> BTreeMap<String, String> {
            model
                .cards
                .iter()
                .map(|card| (card.key.to_string(), card.motion_key.to_string()))
                .collect()
        };
        let first = keys(&before);

        // The same board again: every identity is kept.
        let again = board(&client(&demo), None, 0, &mut motion);
        assert_eq!(keys(&again), first);

        // t1 moves from Working to the top of Review: its identity is kept so it
        // crosses; t2 moves up within Working and t5 down within Review, and both keep
        // theirs too, so they slide along with it (list displacement); the others stay.
        let after = board(&client(&crossed(&demo)), None, 0, &mut motion);
        let second = keys(&after);
        assert_eq!(second["t1"], first["t1"]);
        assert_eq!(second["t2"], first["t2"]);
        assert_eq!(second["t5"], first["t5"]);
        for key in ["t3", "t4"] {
            assert_eq!(second[key], first[key], "{key} did not move");
        }
        let place = |key: &str| {
            let (_, column, row) = after.places.iter().find(|(card, ..)| card == key).unwrap();
            (*column, *row)
        };
        assert_eq!(place("t1"), (3, 0), "t1 leads Review (Alpha before Beta)");
        assert_eq!(place("t5"), (3, 1));
        assert_eq!(place("t2"), (2, 0));

        // The shared crossing rule sees only t1.
        let old = machine_board(client(&demo).index(), &"local".into(), None).placement();
        let new_client = client(&crossed(&demo));
        let new = machine_board(new_client.index(), &"local".into(), None);
        let moved: Vec<_> = crossings(&old, &new)
            .into_iter()
            .map(|key| key.task_id.to_string())
            .collect();
        assert_eq!(moved, ["t1"]);
    }

    #[test]
    fn a_column_opening_moves_its_neighbours_at_once() {
        let demo = seed::demo();
        let mut motion = BoardMotion::default();
        let before = board(&client(&demo), None, 0, &mut motion);
        // t2 (Working) becomes ready to merge: the Ready to merge strip opens, so every
        // column narrows and Done moves right. Only t2 crosses; the rest land at once.
        let mut changed = seed::demo();
        changed.boards[0].1[1] = seed::task(
            "t2",
            "alpha",
            "Port the board",
            "ready_to_merge",
            Some("s1"),
        );
        let after = board(&client(&changed), None, 0, &mut motion);
        assert_eq!((after.view.open_count, after.view.strip_count), (5, 1));
        let key = |model: &BoardModel, task: &str| {
            model
                .cards
                .iter()
                .find(|card| card.key == task)
                .unwrap()
                .motion_key
                .to_string()
        };
        assert_eq!(key(&after, "t2"), key(&before, "t2"), "t2 crosses");
        for task in ["t1", "t3", "t4", "t5"] {
            assert_ne!(
                key(&after, task),
                key(&before, task),
                "{task} is not crossing"
            );
        }
    }

    #[test]
    fn arrows_move_within_a_column_and_to_the_next_open_column() {
        let model = board(&client(&seed::demo()), None, 0, &mut BoardMotion::default());
        let places = &model.places;
        assert_eq!(neighbour(places, "t1", 0, 1).as_deref(), Some("t2"));
        assert_eq!(neighbour(places, "t2", 0, -1).as_deref(), Some("t1"));
        assert_eq!(neighbour(places, "t1", 0, -1), None);
        // Right from Needs you skips the Not started strip to Working's first card.
        assert_eq!(neighbour(places, "t3", 1, 0).as_deref(), Some("t1"));
        assert_eq!(neighbour(places, "t2", 1, 0).as_deref(), Some("t5"));
        assert_eq!(neighbour(places, "t1", -1, 0).as_deref(), Some("t3"));
        assert_eq!(neighbour(places, "t3", -1, 0), None);
        assert_eq!(neighbour(places, "t4", 1, 0), None);
    }

    #[test]
    fn an_empty_or_unread_board_says_so() {
        // Connected with no projects: settled and empty.
        let mut seed = seed::Seed::new("local");
        seed.projects.clear();
        let model = board(&client(&seed), None, 0, &mut BoardMotion::default());
        assert_eq!(model.view.state, BoardState::Empty);
        assert_eq!(model.view.empty_message, NO_PROJECTS);
        assert_eq!(model.view.empty_action, BACK_HOME);
        // A project scope the machine does not have.
        let model = board(
            &client(&seed::demo()),
            Some("gamma"),
            0,
            &mut BoardMotion::default(),
        );
        assert_eq!(model.view.state, BoardState::Empty);
        assert_eq!(model.view.empty_message, PROJECT_UNAVAILABLE);
        // Nothing read yet.
        let model = board(
            &ClientIndex::new("local", None),
            None,
            0,
            &mut BoardMotion::default(),
        );
        assert_eq!(model.view.state, BoardState::Loading);
        // One project.
        let model = board(
            &client(&seed::demo()),
            Some("beta"),
            0,
            &mut BoardMotion::default(),
        );
        assert_eq!(model.view.scope, "Beta");
        assert_eq!(model.cards.len(), 1);
    }

    #[test]
    fn a_strip_name_stands_one_letter_per_line() {
        assert_eq!(stacked("Not started"), "N\no\nt\n\ns\nt\na\nr\nt\ne\nd");
        assert_eq!(stacked(""), "");
        let model = board(&client(&seed::demo()), None, 0, &mut BoardMotion::default());
        let strip = model.columns.iter().find(|c| !c.open).unwrap();
        assert_eq!(strip.strip_label, stacked(strip.label.as_str()));
    }

    #[test]
    fn ages_read_like_the_webview() {
        assert_eq!(card_age(None, 10_000), "");
        assert_eq!(card_age(Some(0), 59_000), "now");
        assert_eq!(card_age(Some(0), 5 * 60_000), "5m");
        assert_eq!(card_age(Some(0), 3 * 3_600_000), "3h");
        assert_eq!(card_age(Some(0), 2 * 86_400_000), "2d");
        assert_eq!(
            card_age(Some(10_000), 0),
            "now",
            "a clock behind the record is not negative"
        );
    }
}
