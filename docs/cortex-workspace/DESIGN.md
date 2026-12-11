# Design direction

The desktop and Android clients share the Concept E presentation. The conversation remains visible while an owner inspects workers, changes, code or side chat. The available actions come from the connected machine and the client’s capabilities.

Quiet, task-first tooling that feels finished: neutral surfaces, short purposeful motion, readable state labels alongside color, a visible response to every press, and one quiet focus line for keyboard movement, which a dialog or panel also draws on the control it focuses as it opens, until the next pointer press. Keep at most two primary work areas visible. Never switch a user's active view automatically. Emphasize blocking decisions and concrete evidence rather than false progress percentages. Preserve observed, reported, estimated and unknown distinctions. The owner approved this direction on 2026-12-10 and replaced the earlier principles of restrained motion and no press highlight for the webview; the [web motion, elevation and press feedback](#web-motion-elevation-and-press-feedback) section below is its contract, and the native app keeps its own rules until the owner approves a change there.

**Projects** and **Active work** share the same project tree, sort order, disclosure controls, sprint nesting and row actions. The toggle remembers the selected view. Active work filters the tree to ongoing tasks and outstanding actions. The sidebar gives the list the height: a head holds a full-width New task (32 px) with Search and Settings beside it, one row of four tabs (Inbox, Home, Board, Archive, with small count badges) follows, the Projects or Active work toggle shares a line with Sort and Add project, project heads stay in view while their tasks scroll, and one slim foot line carries the engine limits as micro-bars and Help. Task and project rows are 32 px on desktop and 48 px on the phone. The sidebar uses only plain opacity and transform transitions, no view transitions. See [Sidebar views](SCREENS.md#sidebar-views).

The desktop tab strip is 38 px high. The selected tab meets the conversation canvas in the same colour. The other tabs sit on a deeper neutral surface. The close button appears on the active tab and on hover or keyboard focus. A background tab keeps its layout and pauses its work.

Gaps are equal on the left and the right of everything, and nothing sticks to the edge of what holds it. WebKitGTK reserves no scrollbar gutter for a scroller with nothing to scroll, so scrollers keep a transparent track at all times and their right padding is the gap minus that track. Tier lists read from Light to Flagship.

Nothing redraws unless what it shows changed. A read of the machine keeps every unchanged record and row as it was, so a row under a resting pointer never blinks. A loader sits inside its control and leaves the control's box alone. Something pending always moves, so the window never looks frozen: after 150 ms a pressed control's lower-edge bar sweeps back and forth, a wait for a reply or a page shows a briskly turning loader beside its words, and a long-running working status turns its loader slowly. Each moves only while its work is pending and pauses in a hidden window or a tab out of view; under reduced motion it pulses slowly instead of travelling. Rows that say nothing, such as a freshness stamp on live data, are left out. A card crossing the board lasts 280 ms. A sprint's dependency graph pans and zooms only under the owner's hand and never animates on its own. The rest of the webview's motion (entrances, exits, press feedback, disclosures, arrivals, screen changes) is the next section.

## Web motion, elevation and press feedback

This section is the contract of the webview (`packages/workspace-ui`: desktop window, browser and Android shell). The native Slint app does not adopt it (see [Native app motion](#native-app-motion-slint)). The tokens are custom properties in `packages/workspace-ui/src/mockup-styles.css`, so a phone sheet and any later surface read the same names; the rules that use them are in `packages/workspace-ui/src/polish.css`.

| Token | Value | Used for |
| --- | --- | --- |
| `--motion-fast` | 120 ms | colour, border and press changes, exits, chevrons |
| `--motion-base` | 200 ms | menu, dialog and disclosure entrances, toggles, a feed fading in |
| `--motion-slow` | 280 ms | a message arriving at the end of a feed |
| `--ease-out` | `cubic-bezier(.16, 1, .3, 1)` | every entrance and every colour change |
| `--ease-in-out` | `cubic-bezier(.65, 0, .35, 1)` | exits |
| `--ease-spring` | `cubic-bezier(.34, 1.36, .64, 1)` | the switch thumb only |
| `--elev-1`, `--elev-2`, `--elev-3` | a hairline ring and a soft drop, per theme | a control lifted off its surface (selected segment, composer); a menu, popover or tooltip; a dialog or a phone sheet |
| `--focus-ring-soft` | 3 px accent ring at 20-22 % | the composer and a text field while they hold focus |
| `--press-fill` | a 6 % wash | a pressed row or control |

Rules:

- **Only transform and opacity move.** Colour and border changes on a small control are allowed; the height of a feed's rows, the width of a panel and a shadow across a large area are never animated. A view with more than a screenful of rows (conversation, worker stream, lists) is never laid out by an animation.
- **Reduced motion is instant.** Under `prefers-reduced-motion: reduce` every animation and transition ends at its final state at once; the pending loaders keep their slow pulse (above).
- **Feature-detected.** Entrances use `@starting-style`; exits that must outlive `display: none` use `transition-behavior: allow-discrete` and `overlay`, and a screen change uses `document.startViewTransition`. An engine without one of them skips that layer and shows the final state at once; nothing depends on it.
- **Menus, popovers and dialogs** fade in and settle 4 px (a dialog 8 px and slightly smaller) in `--motion-base`, and leave in `--motion-fast`. A phone sheet is not styled by this section; it uses the same tokens in `phone.css`.
- **Press.** A pressed button, icon button, chip, segment or row sinks by `scale(.975)` and takes `--press-fill`; a primary or danger button dims. On a touch screen (`hover: none`, and always in the phone shell) a row also takes the fill on `:active`, because a finger has no hover. A press changes paint only, never a box. In the phone shell a control drawn shorter than 48 px keeps its drawn size and reaches 48 px up and down through a transparent pseudo-element, and sidebar task rows are 48 px tall.
- **Disclosures.** A native disclosure, a fold, a tool step and a worker attempt body fade in over `--motion-base` with a 4 px settle when they open, and their chevron turns over `--motion-fast`. Outside a scrolling feed, a native `details` also opens by height where the engine can interpolate to `auto`. Inside a feed it does not, so the follow controller's reading anchor (`follow.ts`) is not disturbed.
- **Arrival.** A row appended at the end of a live conversation rises 8 px while fading in over `--motion-slow`, only when the reader is at the end, the feed has settled (first fills, earlier or later pages and re-mounts never animate) and the window is visible. The latest reply's new blocks fade in as it streams. A conversation that replaces its skeleton fades in once.
- **Screen changes.** A link that changes screen runs inside `document.startViewTransition`: a cross-fade on a desktop, a 28 px push (deeper) or pop (shallower) with a fade in the phone shell. It is skipped when the engine lacks the API, when motion is reduced, when the window is hidden or when another transition is running. It is used only for a link's click, whose update the engine runs on the next frame, so no code depends on the new screen at once.
- **Elevation.** A menu, popover and tooltip use `--elev-2` or `--elev-1`, a dialog `--elev-3`, and the composer carries `--elev-1`. Cards, rows and the page stay flat; a shadow never marks selection.
- **A fill never touches a rule.** The hover, selected and pressed fill of a row in a divided list or card (team card workers, Needs-you and task rows, board list rows, worker lists, settings and review lists, the sidebar usage row) stays off the divider and the card edge: it is inset 6 px from each side and 3 px from the rule, and a fill that is its own rounded item (a menu item, a sidebar row) already stands inside its container with the menu radius. The row's box and divider never move. `test/interface-rules.test.ts` fails when a row that has a `border-top` divider and a hover fill is not in the inset rule of `polish.css`.
- **Message actions.** A copy action on a message, result or code block is an icon (its text is the accessible name and the tooltip). On a desktop it shows when the pointer or the keyboard reaches the message; on a touch screen it is always visible. Consecutive messages by one author read as one: the second keeps the author's name for assistive technology and omits it on screen.

### Type and elements

- **Faces.** Inter for everything except code, which is JetBrains Mono with ligatures off. The bundled Inter is the latin subset of the Fontsource variable face; it carries `calt`, `kern` and `tnum` but not the `cv11`, `ss01` or `ss03` alternates, so the system relies on size, weight, tracking and tabular figures. Numbers that line up (counts, times, usage, keys) use tabular figures.
- **Scale.** 11 px (keys), 12 px caption (`--t-cap`), 13 px secondary and control text (`--t-sec`), 14 px interface (`--t-ui`), 15 px content and conversation (`--t-content`), 16 px reading, 19 px subheading, 21 px page title. Prose and message text use line height 1.6 (`--lh-prose`), interface text 1.45 (`--lh-ui`), headings 1.3 (`--lh-tight`). Weights are 400, 500 and 600 (`--w-regular`, `--w-medium`, `--w-strong`); headings use `--track-tight` (-0.012 em) and a selected label never changes weight.
- **Radii.** Control 6 px, menu 8 px, card 10 px, dialog 14 px, composer 16 px, pill 999 px (chips only): `--r-ctl`, `--r-menu`, `--r-card`, `--r-dialog`, `--r-composer`, `--r-pill`.
- **Controls.** A button, field, chip, switch, segmented choice, tab, menu item, card and tooltip change colour and border over `--motion-fast` on hover and press. A text field takes a firmer edge and the soft ring on focus. The switch thumb travels over `--motion-base` on `--ease-spring`. Scrollbar thumbs deepen while their scroller is under the pointer. An empty state is one sentence, set at interface size.

## Native app motion (Slint)

This section applies to the native Rust and Slint app only. The webview's motion system above does not apply to the native app: it keeps these tokens, and a change to them is a proposal to the owner like any other native deviation. The values live in `crates/workspace-slint-ui/ui/motion.slint` (`MotionTokens`) and `crates/workspace-slint-ui/ui/tokens.slint` (`Theme.reduced-motion`); [the native design system](native-design-system.md) lists the components that use them.

**Duration tokens.**

| Token | Value | Used for |
| --- | --- | --- |
| `quick` | 120 ms | menu open and close; every fade under reduced motion |
| `standard` | 150 ms | page and tab switch, dialog, list insert and remove, status cross-fade; the delay before a pressed control's bar appears (`pending-delay`) |
| `panel` | 180 ms | panel dock and give-way, sheet open and close, list reorder |
| `board` | 280 ms | a card crossing the board |
| `pending-sweep` | 900 ms | one leg of a pressed control's bar |
| `reply-turn` | 900 ms | one turn of the reply loader |
| `working-turn` | 2400 ms | one turn of the slow working loader (12 steps, `turn-steps`) |
| `pulse` | 2000 ms | the slow pulse that replaces travel under reduced motion |
| `shimmer` | 1200 ms | skeleton shimmer |
| `frame` | 10 ms | the clock tick that advances a running transition |

**Easing.** One curve for every transition: CSS `ease-in-out`, `cubic-bezier(0.42, 0, 0.58, 1)`, evaluated in `MotionTokens.ease-in-out`.

**Transitions.** The motion kinds are panel dock, panel give-way, page switch, tab switch, dialog, menu, sheet, list insert, list remove, list reorder, status and board crossing. Page switch, tab switch, status and menu cross-fade in place; the others travel along their axis (panel edge, sheet edge with a 24 px offset, dialog with an 8 px offset, list displacement, the board card's path). A status change cross-fades its word and icon; the word is always present, so colour never carries the state alone.

The kit implements and tests these as follows (`ui/kit/overlays/tabs.slint`, `ui/kit/motion/`, `src/kit/motion.rs`): the tab strip cross-fades the active background and label when the active tab changes (reversing a running switch continues from the painted share); `KitPanelDock` animates a panel's layout width so neighbours give way and slides its content from its own edge (a width change from a grip drag follows at once); `KitListItemMotion` with `MotionListModel` reveals an inserted row, fades and collapses a removed row that stays mounted until its exit has completed, and draws a moved row from its old place; `KitBoardCrossing` moves a card between slots over 280 ms and continues from the drawn position if redirected. Dialog, menu and sheet open and close and the status cross-fade use `KitContentTransition`. Each starts from a change of identity or value, never from a timer.

**Rules.**

- Nothing animates unless what it shows changed. A transition starts only when its target or its content identity changes, never for an incidental model refresh that leaves the shown value as it was.
- A closing or removed element stays mounted until its transition has ended, then leaves.
- Animations pause in a hidden window. A hidden or minimized window, a host that suspends the surface and an element out of view all stop the clock; on return the transition continues from where it stopped and does not jump ahead to catch up.
- Reduced motion switches travel to fades or to none. Panel dock, panel give-way, list reorder and the 280 ms board crossing become immediate (0 ms); page and tab switch, dialog, menu, sheet, list insert and remove and status become a 120 ms fade; loaders pulse instead of travelling.
- Reduced motion is detected from the OS. On the Linux desktop, `src/reduced_motion.rs` reads the settings portal over D-Bus. The desktop crate enables its `portal` feature by default, so a plain `cargo build -p cortex-workspace-slint-desktop` includes the reader. When the window is built, `apply_and_watch_from` waits up to the budget below for the first value, and a background thread follows the portal's `SettingChanged` signal (subscribing before it reads, so no change is missed). Two keys are combined and motion is reduced when either asks for it. The two initial reads and the signal stream advance independently: a key that asks for reduced motion is applied at once even if the other key never replies, a negative answer alone does not cut short the wait for the other key's possible request, and a newer `SettingChanged` signal is never overwritten by a stale initial reply. The keys: `org.freedesktop.appearance` / `reduced-motion` (1 means reduce) and, for portals without that key, GNOME's `org.gnome.desktop.interface` / `enable-animations` (false means reduce). The startup read has a 200 ms budget (`STARTUP_BUDGET`), covering the connection, the subscription and the first reads, so a portal that is present but silent cannot stop the window from opening. If a preference is ready within the budget it is applied before the first frame; otherwise, and when there is no portal or the read fails, the window opens with full motion and no error is shown. The background watcher keeps running in both cases: a late initial reply and every later `SettingChanged` update is applied to `Theme.reduced-motion` on the Slint event loop thread, switching reduced motion on or off while the app runs. On Android the app reads the system animator duration scale (0 means reduced). The result is the single `Theme.reduced-motion` property, which every transition reads.

### Native refinements inside Concept E

These refinements are native-only. The owner approved each one. The webview keeps its existing rules.

- **Rhythm.** Spacing keeps the equal-gap rule above. The approved native touch target is at least 44 × 44 logical px. On a touch layout every control's press area is at least 44 × 44 logical px and is never trimmed; for the controls that are not enlarged (the stepper, toggle chips, radio cards and the tab strip) the press area does not change the painted size, while the painted sizes of the controls named in the Enlarged phone controls bullet below (deviation 10) are those of that bullet; a dense row widens its gaps just enough that neighbouring press areas do not overlap (the drawn gap becomes the larger of the webview gap and the sum of both neighbours' reach past their drawn edges). The tab strip has a touch layout too: the strip and tabs keep the webview's painted size, and each tab, Close and New tab target is centred on its control, reaching 6 px past the strip's top and bottom edges, so a screen must keep the 6 px band below the strip free of other press targets. Across rows (vertically) a slot cannot see its neighbours, so it reserves at least half the block gap instead of the exact reach. With a pointer, gaps and press areas are the webview's. The widened phone gaps are native-only.
- **Density.** Type and line heights follow the OS text scale. At 100%, pointer typography matches the webview and touch typography uses the native baseline below. A control that sizes to its text keeps its own layout's base height at or below 100% and can grow above 100% to avoid clipping.
- **Hierarchy.** The keyboard focus line stays the single focus mark and appears only after keyboard use. A discrete change (an error, an empty result, "Copied") is announced once through a live region, never once per streamed update, and the word that names a state always stays visible next to its icon or colour.
- **Empty states.** An empty area may show one compact block: one sentence and at most one real action, shown only when that action is available. It has no image and no animation.
- **Narrow-window panels (native app only, owner approved).** A panel docks only while the conversation keeps 560 px of reading width (sidebar from 832 px, inspector from 1172 px, detail from 1732 px), and panels give way in the same order as in the webview, keeping the remembered choice. A panel opened when it does not fit slides over the conversation as a sheet from its own edge, at most the window width minus 48 px, over a scrim, and Escape or the scrim closes it; the conversation keeps its width. Below 600 px panes are stacked pages with Back, and the sidebar is the first page. At 1280 px the layout equals the webview's. This is the one native exception to "panels never float over the work" below; the webview keeps that rule. Details: [native design system](native-design-system.md#owner-approved-native-only-deviations).
- **Enlarged phone controls (native app only, owner approved).** At 100% text scale in touch layout, buttons and segments are 44 px tall, fields and select triggers 48 px tall, and rows 52 px tall. The checkbox is 22 × 22 px and the switch is 48 × 28 px. Centred labels are 15 px on buttons and segments and 16 px on fields, selects, rows, checkboxes and switches. The stepper, toggle chips, radio cards and tab strip keep their painted sizes. All of these controls have separate press targets of at least 44 × 44 logical px, with gaps that prevent overlap. With a mouse the native app keeps the webview's 24/28/32 px controls, and the webview phone shell keeps its own sizes. Details: [native design system](native-design-system.md#owner-approved-native-only-deviations).

The paragraphs after this section (panels, the window frame, the layout primitives and the rest of the direction) are the shared design direction and apply to both clients, except where a native-only item above says otherwise for the native app.

Panels never float over the work. When a window runs out of room, its panels give way in a fixed order and come back when room returns, and giving way never changes a remembered choice; the panel the owner opened last stays. The sprint planning screen is the first built this way ([SCREENS.md](SCREENS.md#sprint-plan-list-graph-and-full-view-desktop)).

The native window has no OS title bar: the title band is the frame. Its minimize, maximize or restore and close buttons are real, the free part of the band moves the window, a double click on it maximizes, and the window edges resize. The demo prototype keeps the mockups' inert button group. The page, `body` and `#root` are the theme surface from edge to edge, and the window background is set to the same value before the first paint.

The layout is built from nine primitives in `packages/workspace-ui/src/layout.tsx`, styled only by `packages/workspace-ui/src/layout.css` in the `layout` cascade layer: Page (head, status lane, body and foot, where only the body scrolls), Toolbar (one fixed-height line in three zones), ActionBar (start group, reason slot and actions, used in a card, at a page's foot and in a dialog's footer), Action (a button with one box in every state), ReasonSlot (the one place a bar says why a control cannot be used), SectionHead (the only heading inside a panel), Strip (at most two lines with one action), Row (lead, a one-line title, up to two detail lines and an end) and Region (the inner scroller for content that must stay in view beside something pinned). Expanded tool steps follow the feed’s vertical scroll. Recorded text wraps inside the pane, and edit diffs can scroll horizontally to preserve line boundaries. Colour, type and radii stay in the design tokens, and a surface adjusts a primitive through its variables rather than by overriding it. A reason never changes a control's box and never sits inside it: it goes to the bar's reason slot, or, for a control with no slot, to a box that a press or keyboard focus opens beside the control (`ReasonTip`). Cut text keeps its full-text press box where provided. On desktop, a separate [shared tooltip](SCREENS.md#desktop-tooltip-inventory) can also show the whole name after hover or keyboard focus; it does not replace the press box. Collapse follows the width of the pane or the title band, not the window: below 800 px the title band's branch chip and leading crumb shorten, and in the narrowest band, at the smallest window with the sidebar dragged wide, its state item and empty control places are dropped and the title keeps less room.

The active light and dark palettes and shared control tokens live in `packages/workspace-ui/src/mockup-styles.css`. The workspace frame, conversation and work panel styles use those tokens.

Home, Inbox, Archive and settings group related rows on the page background with a thin divider. Page and dialog titles use Inter at 21 px. Section names, controls and descriptions use Inter as well. A board entry keeps its title, status and actions together. The edge beside an entry marks an owner decision or a conflict, and the status text identifies which one. The search palette uses the raised surface with a filled row for the active keyboard selection.

Workspace uses bundled faces first, so every client renders the same type whatever the host has installed. All text — navigation, controls, headings, task titles and authored prose — uses Inter (prose at the content size with 1.6 line height, headings at weight 600); commands, code and recorded output use JetBrains Mono. Installed system faces are only fallbacks. Browser, desktop and Android share the same CSS. Font notices ship in `/usr/share/doc/<package>/fonts.html`.

`packages/workspace-ui/test/label-fit.js` checks that controls, tabs, chips, badges, status words and table heads fit on one line and that capitals sit within 1 px of the centre of their boxes. Monospace labels inside a control have a small optical offset. The rendered layout gate checks font metrics and the page captures also check the pixels.

Concept E retains the earlier desktop navigation and task actions. The [desktop approval](design/desktop-approval.md) and [mobile approval](design/mobile-approval.md) describe their origins.

## Conversation model

Conversation is the default view of a task on both clients. The [screen inventory](SCREENS.md#task-conversation) describes what each participant can see and do.

The owner can describe work, start it, read progress, answer an inline question and inspect the result. Result acceptance and Git integration have separate controls.

### Task anatomy

A task opens on its conversation, which has four parts:

1. A stable title band: project and task identity, one plain state, one next-action link for actionable content that is off screen, the Open and Git split buttons, and the task menu. A split button's words give way to its icon before the band runs out of room, and its Git counts go before that; neither moves when it turns on or off.
2. One conversation column: the owner's brief, assistant messages, compact factual activity, settled answers, current decisions inline, and the current result only when it is eligible (see [result invariant](#result-invariant)). Entries keep their recorded order.
3. A composer at the foot of the column, with a compact team summary and access to Work details. The transcript scrolls independently of the composer.
4. A resizable right panel contains Work details, Changes, Code and Side chat. Work details gives priority to the current decision or state and the workers involved. The plan, worker directory, check evidence, checkout and run details each have a separate entry. On a phone the panel opens from the right edge as a full-screen sheet with a Back arrow before its tabs; only its content scrolls and the conversation behind it never shows or scrolls. The panel button in the top bar opens and closes it. The task panel and project inspector share one open or closed choice across navigation and reloads. An explicit link to panel content opens at that destination. The desktop terminal opens at the bottom of the workspace.

The permanent plan strip and the five-tab bar leave the default view. Work details, Changes, Code and Terminal stay as secondary entries with their routes and deep links. Progress is stated as actual sentences; no percentage is invented. Context occupancy measures resource use, not completion, so it moves out of the composer into Details.

### Attention state

One presentation selector feeds the title, sidebar, Home, Inbox, board, list, Inspector and content. It reads current service facts, dispatches nothing and never replaces a service guard. Priority, highest first:

1. Disconnected, state unconfirmed or required data incomplete: Re-check state or the existing Retry. No message, Accept or integration is offered against unknown preconditions.
2. Stopping: re-check the stop; workers are not called stopped early.
3. Paused with a pending decision: Resume task first. The question stays readable, but submission is off until the task resumes.
4. Actionable permission, access, question or conflict: View question, Review permission or Resolve conflict, naming the real recipient and type.
5. Confirmed draft: Start task.
6. Fresh reviewable result with no pending decision: Review result, then Accept vN where eligible. When blocked, the primary action is the real recovery, never an Accept that looks enabled.
7. Accepted work awaiting integration: Review changes, then a separate Commit…, Merge… or Close task… confirmation. None of them is called Accept.
8. Working without a decision: a working status and the message input; Stop task is secondary.
9. Closed, archived, failed or cancelled: the recorded outcome and only the supported actions. Archive offers Restore.

When a question and a conflict coexist, the service's actual actionable dependency comes first. Confirmations and safety gates outrank convenience.

### Result invariant

While any question, permission or access decision is pending, including a held batch that is not yet complete, or while work or verification is active, no expanded completed-result card and no Accept control appears beside it. An earlier result stays available as "Previous result vN", marked historical and read-only. When service facts contradict completion, the view shows "State needs confirmation" with Refresh and never manufactures success. The rule applies to Home, board and list, Changes, Inspector and deep links alike.

## Unified message composer

One composer draws every message draft: task, answer, worker, planner, new task, new sprint, request changes, saved comment, guidance and stop reason. Where the mode applies, its anatomy is the same, from top to bottom:

1. An optional recipient or effect line, such as "Replying to QA Engineer" or "Sending reopens this task".
2. Attachment chips, attachment status or errors and the dictation transcript, only when they have content.
3. One labelled writing area that grows to a bounded height.
4. The task toolbar groups Attach and Voice on the left. One selector displays the active model and effort and opens the available model, effort, access and language choices. Queue and the action button sit on the right.

The writing area shows its Markdown as it is typed, read by the same parser as the conversation (`packages/workspace-ui/src/markdown.ts`): the marks (`#`, `>`, `-`, fences, backticks, `**`, `~~`, pipes) stay in the text, dimmed, and what they mark takes the conversation's tokens, so a code block sits in the same tinted, bordered panel, a quote in the same bordered box, inline code on the same chip, and bold, strikethrough and links read alike. The field itself is the only place the text lives, so the caret, selection, input methods, undo, paste, suggestions, dictation and the send keys work as in any field, and what is sent is exactly what was typed. The formatting is a layer under the field's transparent glyphs that must keep every character where the field puts it, so it never changes a glyph's width: headings and bold are drawn heavier with a stroke rather than a larger size or another weight, emphasis gets a dotted underline rather than an italic face (whose glyphs are narrower or wider), and code keeps the field's face. The formatting stays on screen whether or not the field has focus and while typing: focus and blur switch nothing and nothing reflows, so the caret and selection sit on the formatted text. A draft longer than 20,000 characters is shown as plain text, focused or not. A fenced draft reserves a gutter around its code and both fence markers. The highlight extends into that gutter while wrapped lines keep the native text field’s width and each line keeps its baseline. While an input method composes, the field draws its own text. In the conversation, headings take their sizes and code its monospace face.

Attach and Voice keep their positions in every mode. A control that cannot be used stays visible and disabled; no words sit beside the plane, and each control says why in its own box, opened by a press or keyboard focus. Model and effort appear wherever an engine route applies. They are omitted only where no engine call exists, such as a saved comment or a stop reason, and are never shown as a fake choice. A worker's recorded model and effort are read-only.

The send control is an arrow-up icon named for its real consequence: "Send message", "Send answer", "Send to <role>", "Send and reopen", "Save comment", "Save draft" or "Start planning". No generic "Send" may hide starting work or clearing an acceptance. The plane is the standard control in the row, not a round exception.

Start, Resume and Stop are the task composer's one action button while its field is empty, and entries of the task menu; with text or files the button is the plane. They are not in the title band, which shows no state chip. Enter never presses them. A running worker's composer follows the same rule: with its field empty its action button is Stop (named "Stop worker…"), which opens the worker's stop dialog; the worker's header has no Stop of its own.

Where delivery is a choice (task messages), it sits beside the plane as one Queue toggle: off, the message is sent now; on, it waits in the queue. With a pointer resting on it, or keyboard focus, a small label reads what it does. Each queued item appears on one line at the top of the composer. Its **…** menu offers Edit, Send now and Remove. Two or more queued items can be reordered. Its files do not appear in the queue row; they return in Edit and in the sent conversation. Worker messages show their own delivery state and offer no interruption.

### Composer redesign (web)

Owner-approved on 2026-12-10 for the webview; the native app is unchanged. One component draws every chat input (`MessageComposer` in `composer.tsx`, styles in `composer.css`, the capsule in `composer-status.tsx` and `composer-status.css`): the task conversation, the worker side chat, the side chat, Auto configuration and New task.

- **Status capsule above the card.** A detached pill, one line, shrink-wrapped and left-aligned with a 12 px inset (`.mc-status` measures the width, `.mc-status-pill` is the pill: raised surface, hairline border, full radius, 13 px text, 4 px by 12 px padding). Inside: the 7 px pulse dot in the state colour, then "Who · state words · elapsed" (sentence case, the worker or coordinator first), a muted middle dot, and the counters as icon plus number: a list-check icon with "0/3" for the plan, a users icon with "1 of 165" for the team, each a button with no box of its own and no label. A paused task shows a pause icon and "Paused · last step: <who>"; a worker chat reads "Only <worker> · the task keeps running". The dot pulses only while something works. When the pill is narrow the elapsed time goes first, then the who; the words stay readable in full on hover. The pill is the only box above the card: nothing else stands between them.
- **One card.** 16 px radius, a 1 px strong hairline, `--elev-1`, the soft focus ring, padding 12 px 14 px 10 px, a 15 px field with a muted placeholder that grows to a bounded height and then scrolls. Attachment, queue and effect rows take no room while empty. Dropping a file on the card shows a dashed overlay where attachments are supported.
- **The bar.** 10 px under the field, 10 px gaps, 13 px secondary text. At the start: a paperclip (attach) and a microphone (voice), both 18 px line icons in 32 px round buttons, then the model and effort as one quiet pill chip (hairline border, full radius, 2 px by 10 px padding, 12 px text, for example "Opus 5.5 · Medium", and in a worker chat a second chip "Next step"). A flexible space, then at the end one primary button, 32 px and round: Stop (square) while it runs and the field is empty, Send (arrow up) with text, and a compact "Resume" pill (32 px high, 12 px of side padding, 13 px text) while paused with an empty field. The Queue toggle and the draft trash, where they apply, are quiet 32 px round buttons before it.
- **Touch targets.** On a phone the visuals stay the same size; every control gets a 44 to 48 px target through an invisible padding on the control, so neighbouring targets meet and never grow the bar.
- **Hints are placeholders.** The line above the field is gone: paused reads "Write what changed - the task continues", a worker chat "Message Frontend dev...". What a button does stays in its description (tooltip and accessible description); consequences that need to be read before sending (reopening a task, clearing an acceptance) keep their line.

### New task and forms (web)

New task is one responsive form (`.nt-top`, `.nt-scopes`, `.nt-foot` in `forms.css`). The kind switch (Task, Sprint) comes first, then the project, sprint and profile pickers, then the optional title, the composer and the workspace card. When the page is narrower than 560 px the switch fills the row in two equal halves and every picker is full width, one under another; on a wider page they share one row. The footer holds the hint and the actions: Save draft (secondary) and Start now (primary), side by side with the hint on a wide page and stacked under it, equal halves, on a narrow one. The area under the composer has no empty band: an empty request-status row takes no height. The workspace facts (folder, branch) read as label over value in a narrow card. Branch pickers and branch names use the interface font; only paths, ids, code and diffs use the mono font.

### Language

The interface is English on every device. No screen reads `navigator.language`, and the helpers that once switched copy by locale (`workingBranchCopy`, `answerInputCopy`) return English for every locale. What people and models wrote is shown as written.

## Control scale (2026-12-10)

One scale of sizes applies to every control; the tokens are in `forms.css` and the mockup stylesheet.

| | Desktop | Phone shell |
| --- | --- | --- |
| Control height | `--ctl-dense` 28 px (dense row, toolbar), `--ctl-form` 32 px (form, dialog, settings page, composer) | `--ctl-dense` 40 px, `--ctl-form` 44 px; a primary footer button 44 px |
| Radius | control 6, menu 8, card 10, dialog 14, composer 16, pill 999 | control 10, menu 12, card 14, dialog 14, composer 20, pill 999 |
| Type | 12 caption, 13 control, 14 body, 15 content | page title 24/700, section 20/600, row title 16/600, body 16, secondary 14, caption 12 (never 11) |
| Icons | 14 inline, 16 in a button, 18 in a toolbar or the composer, 20 in a header | same, 20 in buttons, 24 in the header |
| Touch target | - | 44 px minimum for anything pressable, by height or an invisible pad |

- A settings page has one control height. Buttons, pickers, inputs, selects, segmented choices and icon buttons are 32 px on a desktop; the profile bar above them uses the same size and, in a sheet-sized window, scrolls with the page instead of being pinned (the pinned head is one row).
- Settings pages share one column of at most 920 px.
- Segmented choices have equal-width segments and fill their row on a narrow page. A switch always stands at the end of its row with its name and description at the start, at every width.
- A disabled secondary button is dimmer and loses its strong border; a disabled primary keeps its shape.
- A question's answer field has no resize grip. Its attach and voice buttons are the composer's round buttons.
- Menus and dialogs on a desktop open with a short keyframe fade and rise (120 to 200 ms, decelerating) and close at once. They use no `@starting-style`, no discrete `display` or `overlay` transitions and no view transitions: WebKitGTK implements them unevenly, and the desktop shell does not rely on them.
- On a narrow window (sheet UI) Auto configuration is a bottom sheet, and a task's "..." button opens the task's own menu; the tabs and workspace commands have their own button beside it.

## Editing text

No text field saves by itself. A name, title or setting typed into a field changes only a local draft; nothing is written when the field loses focus or after a pause in typing. Save, or Enter in a one-line field, writes the draft, and Cancel or Escape puts the saved text back. Save and Cancel sit beside the field at its height, and no words sit beside them. Save is off while nothing changed or the text is not valid (an empty name, for example), and, like every control that is off, says why in its own box, opened by a press or keyboard focus. While a save is under way the field is read-only and Save shows its loader. A refused or lost save keeps the typed text and states the reason in words on the line below the field, or, in the title band, in a box under the field, until the next Save or Cancel. A read of the machine never replaces text that is still being edited. After a save the field keeps the saved text until the machine reads it back, for at most 5 seconds; then it shows what the machine reports. Focus returns to the field, or to the name that opened it. The one implementation is `FieldEdit` in `packages/workspace-ui/src/field-edit.tsx`.

Settings surfaces that already keep a per-surface draft with a save bar (routing, defaults, limits, MCP servers, worktrees, storage) keep that bar. Switches and choices that are meant to apply at once stay immediate. Autosave for files in Code is a separate, explicit choice that is off by default.

## Control sizing and spacing

One row-level size applies to every control in a row. Buttons, icon buttons, selects, segmented choices and adjacent single-line inputs share one border-box height, and the controls in a row match in top and bottom edges, radius, text and icon size.

| Context | Height | Text | Padding / icon |
| --- | --- | --- | --- |
| Compact (isolated dense rows only) | 24 px | 12/16 px, weight 500 | 8 px / 14 px |
| Standard toolbar or input row | 28 px | 13/18 px, weight 500 | 10 px / 16 px |
| Composer, dialog and form-action row | 32 px | 13/18 px, weight 500 | 10 px / 16 px |

These sizes hold at every window width and with every pointer: a phone-width pane gets the same compact controls as the desktop, never enlarged touch-size ones (owner decision, 2026-11-10). The phone shell (the Android app) is the exception: it takes the phone column of the control scale above, with touch-size controls. A narrow pane may move controls to another row; it never makes them bigger.

- No compact button beside a regular one, and no round control beside rectangular neighbours.
- Icon-only controls are square. A help button (`?`) has a fill and an edge like its neighbours; in a bar it is a square control of the bar's height beside them. The gap between text and icon is 6 px. Primary, line, plain and danger differ only in colour and border. The border is always 1 px, and hover, focus, selected and busy states never change geometry.
- Gaps: 8 px between inline controls, 12 px between groups, 16 px between sections and 12 px of composer padding. Base spacing is 4, 8, 12, 16, 24 and 32 px.
- Equal height does not force equal width; labels vary in width. A reason never sits inside a control box; it goes to the row's reason slot.
- Radii: control 6 px, menu 8 px, card 10 px, composer 16 px. These are the `--r-ctl`, `--r-menu`, `--r-card` and `--r-composer` tokens of the accepted mockup stylesheet.
- A menu or popover opens whole inside the window: one placed against a trigger near an edge, or opened from another menu, moves back in by its overflow, and one taller than the window scrolls inside it.
- The shared stylesheet enforces the row size: in any row that holds an actionable control and at least one more control, every button, icon button, select, segmented choice, chip and single-line field takes the row's `--ctl-h`. That is 28 px by default and 32 px in a dialog bar or composer, at every width; the controls in a section head are 24 px. A row of status chips alone keeps its own size.

## Settings forms

**Status: built in the Workspace orchestration settings (`packages/workspace-ui`, unreleased 1.0.6). The rules below are the built behaviour; the screen structure is in [SCREENS.md](SCREENS.md#orchestration-settings-desktop).**

Settings follow the Paseo settings panel's way of configuring. Every field shows its label and one plain sentence of what it does, and a field with a recommendation also shows a "Recommended: …" line. All of this is visible without a press. The longer help sits behind a `?` control after the label.

- A settings row keeps its label and description visible; the recommendation sits under the description in caption size. Where a control cannot be used, its reason goes to the row's reason slot.
- A group is a titled section inside a page, and its title is a real heading under the page title.
- A disclosure row (for example a model's details) has a summary line with a button that exposes its open state. It opens by itself when it holds an error, and its open state is remembered per item.
- A tier picker offers four toggle buttons in full words, Light, Standard, Deep and Flagship, in that order. Single letters are not used.
- The profile bar sits on one line under the context bar on every settings section. Its state is a word with an icon, never colour alone.
- Each draft's save bar names what it covers, for example "Save routing rules on <machine>". A section whose controls act at once has no save bar.
- Built-in values are read-only, marked with a lock and the words "Built in".

These components use the row, section-head and save-bar sizes above (28, 24 and 32 px). They add no tokens, colours, radii or sizes.

## Brand-free interface copy

No interface text names the product. The product name remains only in the exceptions listed under [open choices](#open-choices). The prototype's labels are replaced in production:

| Prototype label | Production label |
| --- | --- |
| Message Cortex | Message |
| Message Cortex instead | Send a separate message |
| Tell Cortex something… | Write a message… |
| Latest from Cortex | Latest update |
| Cortex author | Assistant (see [open choices](#open-choices)) |

Configuration files and variables are shown by friendly names: "Project routing file", "User routing file", "Environment routing file", "No environment override", "Engine updates", "Engine version following" and "OpenCode executable". Exact paths and variable names stay internal and appear only behind an explicit "Copy file location" or "Copy variable name" action on the expert page. Wire identifiers, internal keys, imports, MIME types and code comments are not visible copy and are not renamed. User-entered names, source code, terminal output and historical text are never search-replaced.

## Responsive principle

Layout is fitted to the measured width of the pane, not the window. The same conversation, decision and result logic runs from the 960 × 540 desktop minimum down to phone width; the viewport rules are in [SCREENS.md](SCREENS.md#conversation-adoption). Below 820 px of window width every page holds the sidebar away without changing the owner's choice, and asking for the sidebar brings it back. This describes the shared UI only. It is not Android availability, a remote-access claim or a Gate M result.

## Phone sheets

In the phone shell and in a narrow browser window (`html[data-shell="phone"]` or `html[data-sheet-ui]`) every menu, picker, dialog and panel that would not fit is one kind of bottom sheet (`packages/workspace-ui/src/phone.css`, `sheet-gesture.ts`, `sheet-motion.ts`).

- **Shape.** Edge to edge along the bottom, 20 px top radius, a 32 × 4 px handle (8 px above, 22 px grab zone) that stays in view while the content scrolls, an upward shadow, and the system bar insets. The sheet carries a copy of its own fill below it (`--sheet-fill-shadow`), so its bottom edge never leaves the screen's, whatever the drag or the spring does. A sheet is as tall as its content up to 70 % of the visible height.
- **Motion.** The sheet slides in over `--motion-slow` and out over `--motion-base`; the scrim fades with it. Only `transform` and `opacity` move. With reduced motion nothing transitions: the sheet appears and goes at once.
- **Drag.** The sheet follows the finger (`--sheet-dy`, transform only) after 12 px of slop, and the scrim fades with the drag. Pulling above the top stop is a rubber band (`pull * .55 / (1 + pull / 400)`), never a detached sheet. On release a flick (0.6 px/ms) or 30 % of the distance below the lowest stop dismisses; otherwise the sheet returns. A scroller inside the sheet keeps its own scroll until it is at the top. A tap on the scrim and Escape slide the sheet out the same way.
- **Stops.** A tall sheet that asks for it (the worker list, the side chat) also rests half open: a flick down from open stops there, a flick down from half dismisses, a drag up grows it again.
- **Back.** The phone's Back closes the newest open sheet, menu or dialog first (Tauri's `back-button` event, then the page's own Back). A narrow browser window gets one history entry per open layer, so its Back closes the layer instead of leaving the page.
- **Keyboard and focus.** A sheet with a field rises above the on-screen keyboard (`--sheet-kb` from the visual viewport). The machines sheet is modal: it traps Tab, closes on Escape and gives focus back to where it came from; dialogs are native modals and a menu returns focus to its opener.
- **Haptics.** A light vibration on a snap, a dismissal, a switch, a long press and a send, through the phone shell's own port when it has one and `navigator.vibrate` otherwise. It is on by default in the phone shell only, off on a desktop, and the owner can change it in Settings, Appearance (Haptic feedback), which appears only where the device can vibrate.

## Phone drawers, screens and system bars

Android only (`html[data-shell="phone"]`), plus the drawer rules in a narrow browser window.

- **Edge to edge.** The page is drawn behind the status and navigation bars. The activity reports their sizes as `--sys-top`, `--sys-bottom`, `--sys-left` and `--sys-right` (CSS px; the keyboard shrinks the view instead), `mockup-styles.css` folds them with `env(safe-area-inset-*)` into `--inset-*`, and every padding that cleared a bar reads those. `system-bars.ts` tells the activity (`window.CortexBars`) the page's canvas colour and whether it is light, so the bars and their icons match the theme.
- **Type.** The phone's own scale (`--t-*` in `phone.css`) is smaller than the desktop's; the WebView text zoom follows the system font size at half strength (100 % at the default, 107 % at 1.15).
- **Drawers.** The menu (left) and the work panel (right) share one gesture (`drawer-gesture.ts`). Progress `--dp` runs from 0 (shut) to 1 (open); the panel's translation and the scrim's opacity are derived from it, so only `transform` and `opacity` move, 1:1 under the finger with no transition. A swipe starts in a strip 24 px inside each screen edge (24 to 72 px), clear of Android's Back gesture, or on an open drawer or its scrim; past 10 px, and only when mostly horizontal, it takes the touch. A release settles by speed (0.4 px/ms decides by direction) or by where 120 ms of that speed would leave it relative to halfway, with a light haptic when the state changes. A tap, the hamburger and Back animate the same way: 280 ms with the emphasized-decelerate curve to open, 200 ms with emphasized-accelerate to shut. The menu drawer is 85 % wide up to 360 px, with a rounded trailing edge and `--elev-3`; the work panel covers the full width without radius or shadow. The menu layer stays in the document while it slides out. The right panel is shown while dragged open as an empty panel (its content mounts on release); an inspector without a dock opens on release only. Back closes a drawer through the back stack.
- **Screens.** Back (the title band, Android Back) and links change screen inside a view transition (`view-transition.ts`): a 36 px slide with a fade, 280 ms in and 200 ms out. Only the phone shell uses view transitions. A screen below the top shows Back in place of the menu; the menu is one edge swipe away.
- **Press.** A pressed row or button takes `--press-fill` at once (60 ms) and lets go over the control's transition; the tap highlight is off. There is no expanding ripple: a radial fill needs the touch point as a background layer, which the rows that already paint their fill as a background image cannot share.

## Visual rules kept

No one-sided accent stripes on cards, messages or callouts: use a whole border, a restrained semantic tint and spacing. No decorative dots, bullets or metadata pills, no gradients, glass, sparkle or floating blobs, and no second colour language. Shadows come only from the elevation tokens and mark layers that float (menus, dialogs, sheets, the composer), never decoration. A required status uses text plus an icon, never a dot alone.

The one functional dot is the sidebar's unseen-change mark: a small `--accent-bright` circle after a row's status word (`CanvasText` in forced colours, a little larger in the phone shell), always paired with a semibold title and a spoken "new update" in the row's name. It never stands alone and never carries the status itself; the status word does.

## Open choices

These are unresolved. Each stays open until the owner or a later review decides it; the text above does not decide it silently.

1. Queue shortcut. The shared UI follows the Conversation rule: the visible delivery choice alone changes the mode, and Ctrl/Cmd+Enter no longer queues ([SCREENS.md](SCREENS.md#task-send-modes)). The owner can still reverse this.
2. Coordinator message author. The copy rule above uses "Assistant" for coordinator messages, while SCREENS.md's "Interface words" rule uses "Coordinator" where a name is needed. Owner decision needed.
3. Product name in technical identifiers. The Diagnostics page's build and connection identifiers, real file paths such as the default worktree folder, and environment variable names keep the product name, because they are real identifiers. Whether the owner's "no Cortex in the interface" rule covers these exceptions needs confirmation.
4. Push-to-talk, and whether Esc cancels a recording, remain open as recorded in [SCREENS.md](SCREENS.md#voice-input).
5. Key bindings in general are proposals until the owner decides them.
6. Help language in Workspace settings. The settings help is English only today, while [CW-U07](backlog/CW-U07.md) lists English, Russian or both (default both). The orchestration settings keep English until the owner decides ([SCREENS.md](SCREENS.md#orchestration-settings-desktop)).

## Verification status

Rendered WebKitGTK captures from fake data support the built statements: the task conversation in three states at 960 × 540, 1280 × 800, 1920 × 1080 and 390 × 844, plus dark at 1280 × 800 (`packages/workspace-ui/test/conversation-shots.mjs`), and every other page at 1280 × 800, 960 × 540 and 390 × 844 in the light theme (`packages/workspace-ui/test/pages-shots.mjs`, which fails when a page scrolls sideways, a row mixes control heights or the product name is shown). No contrast measurement, keyboard or assistive-technology pass, native window, installed package or voice run supports them yet, and the 820 px width and the other pages' dark theme were not captured.
