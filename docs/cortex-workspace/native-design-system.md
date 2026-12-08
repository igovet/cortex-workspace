# Native design system (Slint)

**Status: built and checked by no-paid automated tests and rendered gallery captures on a private Xvfb with the software renderer. It is not shown in a real desktop session, on Wayland or on an Android device, and the native screens that use it are not built yet.**

The native Rust and Slint clients ([ADR 0015](adr/0015-native-rust-slint-stack.md)) share one design system, the Concept E presentation of [DESIGN](DESIGN.md), in the crate `crates/workspace-slint-ui`. The webview (`packages/workspace-ui`) is the reference for colours, sizes and spacing. The native app is not a literal copy of it: it follows the webview wherever the webview is right, and differs only where the owner approved a native-first deviation (see [Owner-approved native-only deviations](#owner-approved-native-only-deviations)).

## Module layout

| Path | Contents |
| --- | --- |
| `crates/workspace-slint-ui/ui/tokens.slint` | `Theme` (palette), `Metrics` (sizes and spacing), `Typography` (families, sizes, weights, `text-scale`) |
| `ui/motion.slint` | `MotionTokens`, `MotionClock`, `MotionTransition`, `MotionKind`, `MotionMode` |
| `ui/status.slint`, `ui/focus.slint`, `ui/loaders.slint` | status styles and `StatusLabel`; `InputModality`, `InputScope`, `PointerTracker`, `FocusLine`; `PressedControlBar`, `ReplyLoader`, `WorkingLoader` |
| `ui/kit/controls/` | buttons, fields, choices, rows, cards, settings layout, skeletons, empty state, hit areas (`index.slint` is the public list) |
| `ui/kit/overlays/` | menu, tooltip, tab strip, panel grip, scroller, dialog and sheet, copy-ID, window-size base (`KitWindow`), content transition (`index.slint`) |
| `ui/kit/motion/` | panel dock, list item and board crossing compositions (`index.slint`) |
| `ui/kit/panels/` | native-only narrow-window panels: `KitPanelRules`, `KitPanelHost`, `KitEdgeSheet`, `KitStackPage` (`index.slint`) |
| `ui/kit/about/index.slint` | the `AboutSlint` block |
| `ui/markdown/index.slint`, `ui/code/index.slint` | Markdown renderer; highlighted code line |
| `ui/design_system.slint` | the shared globals and primitives, as one import |
| `ui/gallery/` | the gallery pages, including the comparison specimens and the two concepts |
| `src/` | Rust glue: `kit/controls.rs`, `kit/overlays.rs` (menu search helper), `markdown/` (parser, presentation, selection and clipboard), `highlight.rs`, `kit/motion.rs` (`MotionListModel`), `copy.rs` (result-bearing clipboard adapter), `reduced_motion.rs`, `text_scale.rs`, `lib.rs` |
| `assets/fonts/` | bundled fonts with their licences and checksums (`README.md`) |
| `examples/gallery/` | the component gallery and PNG writer; `scripts/capture-gallery.sh` runs it |
| `tests/` | `foundation.rs`, `kit_controls.rs`, `kit_overlays.rs`, `kit_motion.rs`, `kit_panels.rs`, `kit_touch_sizes.rs`, `reduced_motion.rs`, `markdown.rs`, `highlight.rs`, `fonts.rs`, `input.rs`, `concept_e.rs` |

The library selects no Slint backend or renderer; the desktop and Android apps do. Controls and overlays are imported from their own `index.slint`, not from a barrel.

## Tokens and their webview sources

`Theme` is one global with a `dark` switch; the palette values are those of the webview's `mockup-styles.css` light and dark themes. `Metrics` takes control sizes, gaps, radii, scroller gutters, the 38 px tab strip, settings-form spacing and the phone-shell sizes from `mockup-styles.css`, `layout.css` and `phone.css`. `Typography` takes families, sizes, line heights and weights from `fonts.css` and `mockup-styles.css`.

| Group | Native token | Webview source |
| --- | --- | --- |
| Surfaces and lines | `canvas`, `sidebar`, `raised`, `tab-strip`, `input-surface`, `hover-surface`, `selected-surface`, `code-surface`, `limit-track`, `line`, `strong-line`, `control-line` | `--bg-canvas`, `--bg-sidebar`, `--bg-raised`, `--bg-tab-strip`, `--bg-input`, `--bg-hover`, `--bg-selected`, `--bg-code`, `--limit-track`, `--line`, `--line-strong`, `--line-ctl` |
| Text and accents | `text`, `secondary`, `muted`, `primary`, `primary-text`, `accent`, `focus-line` | `--fg`, `--fg-2`, `--fg-3`, `--primary`, `--primary-fg`, `--accent` |
| Diff, scroll, scrim | `diff-add`, `diff-delete` and their surfaces, `scroll-thumb`, `scrim` | `--add`, `--del`, `--add-bg`, `--del-bg`, `--scroll`, `--scrim` |
| Syntax | `syntax-keyword`, `-string`, `-function`, `-comment`, `-number`, `-type` | `--syn-k`, `--syn-s`, `--syn-f`, `--syn-c`, `--syn-n`, `--syn-t` |
| Status | `StatusStyles.for-kind` (`idle`, `running`, `warning`, `danger`, `okay`, `merged`) | the status colours of the same stylesheet |
| Control heights | 24 (compact), 28 (standard), 32 (dialog) px; phone shell 32, 36, 40, 44, 48 px | `.btn-sm`, `.btn`, `.btn-lg`, `.ib`, `phone.css` |
| Gaps and gutters | 12 px inset, 8 px group gap, 6 px control gap; 11 px scroller track (8 px narrow, 0 on the phone) | design rules in [DESIGN](DESIGN.md#control-sizing-and-spacing) |
| Type | 11, 12, 13, 14, 15, 16, 19, 21 px roles with their line heights; 12.5 px code | `fonts.css`, `mockup-styles.css` |

Type sizes and line heights scale from the chosen layout's baseline: webview values for pointer layout and the approved overrides in item 10 for touch layout. `Typography.fit` keeps a text-fitting control's base height at 100% or less and rounds it up with larger text. The families are Inter (UI), Charter (prose, with Noto Serif for Cyrillic), JetBrains Mono (code) and Noto Sans as the UI fallback. Inter is embedded as a variable font (weights 100 to 900), so the 500 and 550 weights the webview uses for titles and controls render as medium. The other families bundle Regular and Bold, and Charter its italics. State colours are always paired with a word through `StatusLabel`.

The 42 compared token colours per theme (palette, syntax and status) equal the webview's computed values exactly. See [Comparison with the webview](#comparison-with-the-webview).

## Kit components

State names below are the component's real properties. Every control reports an activation or a change request to its owner instead of changing its own value, as the webview's `Chk` and `Sw` do.

### Controls (`ui/kit/controls/`)

| Component | What it is | States |
| --- | --- | --- |
| `KitButton`, `KitIconButton` | `.btn` and `.ib`; sizes small, standard, large (`ControlSize`); variants plain, line, primary, danger (`ButtonVariant`) | enabled, disabled, disabled with a reason (stays focusable and described), selected, pending (fill, border and size unchanged; the bar below), hovered, keyboard-focused, touch layout |
| `KitField` | `.inp` and `textarea.inp`; single line or multiline that grows with its text up to a limit | placeholder, value, error, description, at limit, disabled; the caret is the only focus mark |
| `KitPick` | the closed select trigger naming its current value (the menu is an overlay) | expanded, disabled with a reason |
| `KitCheckbox`, `KitSwitch`, `KitRadioCard` | 14 px box, 30 × 18 switch, radio card | checked, unchecked, disabled with a reason, danger tint (radio card) |
| `KitSegmented`, `KitOption` | `.seg`: one choice among a few, each its own Tab stop | selected, disabled option with its reason |
| `KitStepper` | fewer, value, more | at either limit (buttons stay focusable) |
| `KitToggleChip`, `KitReason` | the tier toggle with its state in words; the short reason beside a control that cannot be used | pressed, unpressed |
| `KitBadge` | named inert chip or tag; colour never replaces the words | per `StatusKind` |
| `KitRow` | lead, one-line title, up to two detail lines, end slot | with and without detail, with an end control |
| `KitCard` | board card surface with a footer slot for real actions | with and without footer |
| `KitSettingsForm`, `KitSettingsSection`, `KitSettingsRow`, `KitLabeledField` | settings page, section, row and labelled field | rows with a reason; the reason never resizes the control |
| `KitHelp`, `KitError`, `KitAnnouncement` | help text; an error with an assertive live region; an invisible live region for one discrete change | message set and cleared |
| `KitEmpty` | compact empty state (native-only) | message only; message with one action |
| `KitSkeleton`, `KitLoading`, `KitLoadingBar` | loading shapes (list, conversation, activity, panel, strip), the named wait wrapper, the bar | animated, static under reduced motion |
| `PressedControlBar`, `ReplyLoader`, `WorkingLoader` | the 150 ms pressed-control bar, the brisk reply loader, the slow working loader | pending delay, sweep, reduced-motion pulse |
| `StatusLabel` | word and icon for a `StatusKind` | six kinds |
| `KitHitArea` | the press region of a painted control; reports every press to `InputModality` | desktop (painted box), touch layout (always at least 44 × 44 px, never trimmed; `crowded` reports a row that did not reserve the room) |
| `KitTouch`, `KitTouchSlot`, `KitTouchRow` | the room a touch layout reserves for press areas: `KitTouch.gap` widens a gap, `KitTouchSlot` wraps one control, `KitTouchRow` spaces slots | desktop (webview gaps, no padding), touch layout (widened gaps; see [touch targets](#owner-approved-native-only-deviations)) |
| `FocusLine`, `InputModality`, `InputScope`, `PointerTracker` | the quiet keyboard focus line and the modality that decides when it shows | keyboard (shown), pointer (hidden), dialog open (placed focus) |
| `AboutSlint` | the About block | light, dark |

### Overlays and navigation (`ui/kit/overlays/`)

| Component | What it is | States |
| --- | --- | --- |
| `KitMenu`, `KitMenuEntry` | popover menu with the `.mi` rows; flips above the anchor when it does not fit | open, current item, disabled-reason entry (focusable, does nothing), hidden and inert entries (skipped), typeahead prefix, touch layout |
| `KitTooltip` | one window-level tooltip layer | delayed show, flipped, keyboard anchor, dismissed |
| `KitTabStrip`, `KitTab` | the 38 px tab strip: roving selection, close on the active tab and on hover or focus, new-tab button, drag to reorder by id; the active background and label cross-fade when the active id changes (`switching`, `switch-progress`, `outgoing-id`; `in-view` pauses it) | selected, hovered, dragging, switching; touch layout (painted size unchanged; tab, Close and New tab get 44 px targets that reach 6 px past the strip's top and bottom, tab gaps widen by the Close overhang); only the active close button is a tab stop |
| `KitPanelGrip` | the panel-width grip | keyboard, pointer drag (only a guide moves; the host stores the width on release), Escape cancels |
| `KitScroller` | scroller with the track always reserved | with and without overflow |
| `KitDialog`, `KitSheet`, `KitDialogText` | modal dialog (Charter title, outline close icon) and edge sheet in a popup that isolates keyboard traversal; the 13 px dialog body text | opening, open, closing (stays mounted until the motion ends) |
| `KitCopyId` | copy-ID button with a check mark and a manual-copy fallback | idle, copied, fallback popover with the selected field and a Close button; the popover is a window-level `PopupWindow` anchored to the button (native-only, see below), so a parent container never clips it; hosts bind `viewport-width` and `viewport-height` to the window size (`KitWindow` and `KitViewport` carry it); in a window shorter than the popover its content scrolls and opens scrolled down, so the ID field and Close stay reachable |
| `KitContentTransition` | the host of page, tab, status, menu, dialog and sheet transitions | per `MotionKind` |
| `KitPanelDock` (`ui/kit/motion/`) | a docked panel whose layout width animates so neighbours give way; content slides from its own edge and stays mounted until a close ends | `docked`, `panel-width` (changes follow at once), `end-side`, `in-view` |
| `KitListItemMotion` and `MotionListModel` (`src/kit/motion.rs`) | list insert, remove and reorder by identity; a removed row stays mounted until `exited` fires and the host calls `finish_exit` | `entering`, `leaving`, `moved-from` |
| `KitBoardCrossing` | a card crossing between board slots in 280 ms, redirected from its drawn position | `card-key`, `in-view` |
| `KitPanelRules`, `KitPanelHost` (`ui/kit/panels/`) | native-only: the pure docking rules (also callable from Rust through the window's `KitPanelRules` global) and one window's panel state, which draws nothing; the shell binds `KitPanelDock`, `KitEdgeSheet` and `KitStackPage` to it | per pane `presentation` (`hidden`, `docked`, `sheet`, `page`), `*-open` (the docking request, kept while a panel gives way), `sheet-pane` (open request), `displayed-sheet-pane` (bind sheet width and content to this; it stays set during exit), `sheet-end-side`, phone stack and `top-page`, `dock-kind` (panel-dock for the user's open and close, panel-give-way for a resize), `restore-focus(pane)` |
| `KitEdgeSheet` | native-only slide-over sheet from the start or end edge over a scrim, at most the covered width minus 48 px, in a popup that keeps keyboard traversal inside | opening, open, closing (mounted until the motion ends, then `closed`), `close-requested` on Escape or a scrim press; re-shown at the new place when the covered area moves or resizes |
| `KitStackPage` | native-only phone page: 56 px bar with Back and the title inside the top and bottom safe areas; an opaque page in a stack | `shown`, `can-go-back` (false for the sidebar root), `back` on the Back control or Escape |
| `MotionTokens`, `MotionClock`, `MotionTransition` | duration and easing tokens, the pausing clock, the change-only transition | running, idle |

The design rules behind the tokens and motion are in [DESIGN](DESIGN.md), including [Native app motion (Slint)](DESIGN.md#native-app-motion-slint).

## Markdown and highlighting

The Markdown renderer (`src/markdown.rs`, `ui/markdown/index.slint`, component `MarkdownRenderer`) reads the same constrained dialect as the webview: headings, paragraphs, lists, quotes, fenced code, rules and tables, with inline emphasis, code and links. HTML stays text. Fenced code is kept literal and is not highlighted. A link is activated by click or keyboard, but not after a drag, and not at all in inert mode. The renderer draws native styled text, builds one reflowed plain text of the document for hit-testing, and exposes each fence with literal accessible content and its own copy button.

Highlighting is separate (`src/highlight.rs`, `ui/code/index.slint`). It works from a file path, not from a fence label, and covers Python, SQL and TOML; `.md` and `.ts` are labelled and other paths are plain text. It never drops or reorders a byte of the source, and its token colours are the `syntax-*` tokens.

## About block

`AboutSlint` in `ui/kit/about/index.slint` wraps Slint's own `AboutSlint` widget from `std-widgets.slint`, with the accessible name "Made with Slint" (a group). The product uses Slint under its Royalty-free licence, which requires that About widget (or an equivalent attribution) in an About screen; a sentence alone does not satisfy it, so the wrapper keeps the real widget and its attribution unchanged ([ADR 0015](adr/0015-native-rust-slint-stack.md#owner-decisions)). Include it in the desktop Settings About page and the phone About screen. The wrapper sets the std-widgets `Palette.color-scheme` from `Theme.dark`, so the logo and version text follow the kit theme.

## Gallery and screenshots

The gallery (`crates/workspace-slint-ui/examples/gallery/main.rs`, pages in `ui/gallery/`) renders every component and state in light and dark at 1x and 2x and writes the window's own snapshot (`Window::take_snapshot()`) as PNG. It needs a real window, so it builds only with the `spike` feature (windowed backends and both renderers). The `portal` feature adds the D-Bus reduced-motion reader. It is off in the library by default; the Linux desktop enables it by default, waits at most 200 ms for the first preference before showing its window (full motion if none arrives) and keeps a watcher that applies a late reply and later changes on the event loop; the `reduced_motion` example also uses it.

Capture everything on a private, authenticated Xvfb (never the owner's display) with the winit backend and the software renderer:

```bash
crates/workspace-slint-ui/scripts/capture-gallery.sh [OUT_DIR]
GALLERY_PAGES="controls overlays" GALLERY_SCALES=1 GALLERY_CONCEPTS=0 \
    crates/workspace-slint-ui/scripts/capture-gallery.sh
```

The script runs under `umask 022`, builds `cargo build --locked --offline -p workspace-slint-ui --features spike --example gallery`, starts `Xvfb -displayfd` with a fresh MIT cookie and `-nolisten tcp`, keeps scratch under the project's `.tmp` and removes it on exit. It needs `Xvfb`, `xauth`, `mcookie`, `xdpyinfo` and `timeout`. `OUT_DIR` defaults to `.design-evidence/s03` in the checkout (a git-ignored local evidence folder). Variables: `GALLERY_PAGES` (default `tokens type type-150 controls surfaces overlays copy copy-edge dialog sheet content touch motion`), `GALLERY_SCALES` (default `1 2`), `GALLERY_CONCEPTS` (`0` skips the concepts, `panels` or `phone` captures one of them) and `CARGO`. `GALLERY_PAGES=none` skips the component pages.

One page by hand, inside a private display:

```bash
SLINT_BACKEND=winit-software SLINT_SCALE_FACTOR=2 target/debug/examples/gallery \
    --page controls --theme dark --stamp "label" --out controls-dark@2x.png
```

Flags: `--page` (`tokens`, `type`, `type-150`, `controls`, `surfaces`, `overlays`, `copy`, `copy-edge`, `dialog`, `sheet`, `content`, `touch`, `motion`, `concept-panels`, `concept-phone`, `parity`, `parity-surfaces`, `parity-dialog`, `parity-phone`), `--theme light|dark`, `--out FILE`, `--concept-width` (for `concept-panels`), `--state base|kbd-button|kbd-field|ptr-button` (for `parity`), `--stamp TEXT`, `--dump FILE` (writes the resolved `Theme` and `Typography` values as JSON). Without `--out` the window stays open for manual inspection. The gallery sets states through public kit properties and real input events and freezes loaders with `MotionTokens.preview-time`. Text scale is 100% except on `type-150`; reduced motion is off.

## Comparison with the webview

The comparison measures the gallery's `parity` page against the webview's own stylesheets in headless Chrome, both on a private Xvfb, at light and dark, 1x and 2x, 100% text scale. The webview sources are read in place and never written. Heights, insets and centring offsets come from painted edges and text ink in device pixels divided by the scale; colours are sampled pixels. Tolerance is 1 px for geometry and exact for colours (1 unit for the translucent scroll thumb). Two webview font passes run: `host` (the real font stack on the machine) and `intended` (the bundled webfonts first).

```bash
.design-evidence/s03/compare/run-compare.sh
COMPARE_SKIP_BUILD=1 COMPARE_SKIP_WEB=1 .design-evidence/s03/compare/run-compare.sh
```

A second measured set covers the surfaces: badges and status, the board card, a settings group, list rows, the three loaders, Markdown blocks, the default dialog, the phone shell (`html[data-shell="phone"]`) controls and settings row, and the touch-spacing rows. Its native side is the gallery pages `parity-surfaces`, `parity-dialog` and `parity-phone`; its webview side is a fixture built from the current webview CSS and class structure. Both sides are rendered and measured from pixels at 1 px tolerance (colours exact; glyph-ink colours within 1 unit and translucent blends within 2 units per channel); every result set is bound to its capture files by SHA-256. Painted widths are criteria. Only the string ink width, the busy-bar sweep phase and the loader ring colour stay diagnostics, each with a stated reason; a missing measurement on either side fails.

**Gate.** Both analyzers exit nonzero on any mismatch that is not an approved deviation, and the run scripts fail with them. Approved deviations are an explicit list in `analyze-surfaces.mjs`, each with its owner decision and a rule the native value must satisfy (touch-row and tab gaps, rule-checked; the 2x glyph placement, at most 2 px and 2x only). Deviations the set does not measure are listed separately. The gate runs on the `intended` font pass. It also requires complete evidence: a fixed inventory of 258 required measurements (with required list lengths, the six Markdown blocks and no extra blocks) must be present on both sides of every set, exactly one `intended` set exists for each of light/dark × 1x/2x, and the controls set needs every theme/scale/state capture and exactly one gated pair per check, theme and scale. An absent item, even one missing from both sides, fails. The rules are in `gates.mjs` and tested by `gates.test.mjs` (`node --test .design-evidence/s03/compare/gates.test.mjs`). The touch tab gap is bounded on both sides: native gap = webview gap + 8 px (the Close overhang) within 1 px, with the painted Close glyph centred 14 px from the tab end.

```bash
.design-evidence/s03/compare/run-surfaces.sh
COMPARE_SKIP_BUILD=1 COMPARE_SKIP_WEB=1 .design-evidence/s03/compare/run-surfaces.sh
```

**Measured result (last run, `intended` font pass, light and dark, 100% text scale).** Controls set: gate pass, 420 of 420 gated pairs (including painted widths) and all token colours exact (42 of 42 per theme). Surfaces set: gate pass, 1036 of 1036 gated rows (including the inventory rows; inventory 258 of 258 on both sides of every set); at 1x geometry 179/179, colour 38/38, structure 9/9 and approved deviations 32/32; at 2x geometry 177/177, colour 38/38, structure 9/9 and 34/34 approved deviations. The `host` font pass is recorded but not gated: Chrome falls back to Noto Sans there, so strings differ by 2 to 4 px. The details and the per-finding fix table are in `.design-evidence/s03/compare/README.md`.

Two limits qualify this result. The webview clips the descenders of its Charter settings heading, so the native heading clips them too; drawing whole letters is an open proposal, not adopted. Lines inside a wrapped Markdown paragraph keep the face's natural spacing because pinned Slint's styled text has no line-height property, so only single-line Markdown blocks are measured.

**Visual only (not measured).** The status icon glyph, the list-row lead glyph, the loaders' sweep position and ring arc (animation phase), the typeahead and selection highlights (native-only), cards with status tints, skeletons, the empty state, the About block and the copy-ID popover are checked by eye in the gallery images, not by pixel measurement. The expected touch-gap differences below are native-only and are excluded from the pass count.

## Owner-approved native-only deviations

Each item is native-only: the webview does not behave this way, and the native app does so because the owner approved it. They are excluded from the parity comparison only in the property named.

1. **Touch hit areas and phone-only widened gaps (native-only).** On a touch layout every interactive control gets a press area of at least 44 × 44 logical px around its drawn box (`max(44, drawn size)`, centred), and that area is never trimmed. The press area is sized separately from the painted control; item 10 defines the painted touch sizes. Where neighbours would overlap, the row reserves room by widening the gap: the drawn gap is `max(webview gap, ext(A) + ext(B))`, where `ext(x) = max(0, (44 − x) / 2)` (`KitTouch.gap`, `KitTouchSlot`, `KitTouchRow` in `ui/kit/controls/hit.slint`). With a pointer the gaps and press areas are the webview's. Tested values (with the item 10 touch sizes): buttons forced to 32 px wide 12 px apart (webview 8), 44 px icon buttons 6 px (unchanged), bare 22 px checkboxes 22 px apart (8), a checkbox beside a 48 × 28 switch 15 px when the slots name no neighbour extents (at least 11 px), a 44 px icon button beside a 22 px checkbox 11 px, and 44 px segments 2 px apart (the webview gap, since no reach is left). A press in a widened gap goes to the nearer control. Future dense touch rows must be built from these row and slot components, or their press areas overlap; `crowded` (and `hit-crowded`) makes that visible. A stepper's 28 px buttons reach 8 px past its outer edge, so callers wrap it in a `KitTouchSlot`. The reservation between rows (the block axis) cannot see the neighbouring row, so it is at least half the block gap instead of the exact reach. The tab strip (`ui/kit/overlays/tabs.slint`) has its own touch layout: painted size and tab widths are the webview's; each tab, Close and New tab target is 44 px, centred on its control and reaching 6 px past the strip's top and bottom edges, so a screen must keep the 6 px band below the strip free of other press targets, and the gaps between tabs widen by exactly the Close overhang (8 px; the comparison gate bounds the gap on both sides, webview gap + 8 px within 1 px). Growing the painted strip on touch would need a new owner decision. In a mixed row the reservation uses each neighbour's real width when the row supplies it (`previous-extent`, `next-extent`), so an 8 px gap between a 32 px and a 44 px control stays 8 px. Checked by `touch_rows_reserve_full_non_overlapping_targets`, `pointer_rows_keep_webview_gaps_and_targets` and `touch_hits_extend_without_painting` `mixed_touch_row_reserves_from_both_reaches` (`tests/kit_controls.rs`), `menu_touch_target_extends_beyond_its_paint` and the tab touch tests that press at the edges of the tab, Close and New tab targets (`tests/kit_overlays.rs`).
2. **Menu typeahead and focus return (native-only).** Typing letters moves to the next item whose label starts with them; a multi-letter prefix continues from the current item, a repeated letter cycles, and the prefix resets after 600 ms. Printable keys are matched through `find_menu_item` in `src/kit/overlays.rs`. Escape, choosing an item and a click outside close the menu and call `restore-focus`, which the host binds to the actual opener, which shows its keyboard focus line again. The webview menu has arrows with wrap, Home, End, Enter and Space, but no search and no guaranteed focus return. Checked by `menu_skips_hidden_and_inert_entries_and_wraps` and the sibling menu tests.
3. **Native accessibility semantics (native-only).** Controls set an accessible role, name, value and state: button, checkbox, switch, combobox with expanded state and value, text input with value, placeholder and error description, tab, group box. A disabled control with a reason is described by the reason and a busy button by "Working". An error, an empty-state message and a confirmation such as "Copied" are announced once through a polite or assertive live region (`KitAnnouncement`, `KitError`, `KitEmpty`, `KitSkeleton`), and streamed text is never bound to a live region. Limits: the checks are code and testing-backend tests (`controls_expose_accessible_state_and_actions`, `empty_state_only_exposes_available_action_and_discrete_messages`); no screen reader was run, and what a screen reader says depends on the AccessKit and AT-SPI mapping of the pinned Slint 1.19.1 (the earlier AT-SPI check found AccessKit `insertText` unsupported; see ADR 0015).
4. **Compact empty state (native-only).** `KitEmpty`: one sentence and at most one real action, a small line button shown only when the action is available; no image and no animation. The webview has no shared empty-state component. The whole block is excluded from parity.
5. **OS text scale (native-only).** Type and line heights follow the OS text scale from the chosen layout's baseline. At 100%, pointer layout matches the webview and touch layout uses the approved sizes in item 10. On Linux, when `XDG_CURRENT_DESKTOP` names GNOME, a background watcher uses GIO's GSettings API to follow `org.gnome.desktop.interface` → `text-scaling-factor`. It subscribes before the first read and rereads the value if a queued change invalidates that read. Valid values are applied on the window's event loop. Other Linux desktops, or a GNOME watcher with no usable initial setting, start at 100%; an invalid update leaves the last valid scale in place. On Android the window's default font follows `Configuration.fontScale`. `type-150-*.png` shows 150%; parity is measured at 100% only.
6. **Continuous Markdown selection (native-only).** A drag or a keyboard selection continues across headings, paragraphs, lists, quotes and code fences, follows the reflowed text at narrow widths, and copy writes the whole selection as plain text. A failed clipboard write is reported and an empty or updated document cannot copy a stale range. Checked in `tests/markdown.rs` (`actual_drag_crosses_heading_prose_list_quote_and_fence`, `selection_uses_the_reflowed_text_at_narrow_width`, `keyboard_extends_selection_across_blocks_and_reports_failed_clipboard`, `empty_and_updated_documents_cannot_copy_stale_ranges`).

7. **Copy-ID manual-copy popover (native-only).** When the clipboard write fails, `KitCopyId` opens its fallback as a window-level `PopupWindow` anchored to the copy button, instead of the webview's panel fixed 54 px below the top of the window, centred. It opens below the button (6 px gap), flips above when it does not fit below and there is more room above, and shifts sideways to keep an 8 px margin inside the window; it is never clipped by a parent container. Its width is `min(340 px, window width − 16 px)`, independent of the trigger. The host binds `viewport-width` and `viewport-height` to the window size (Slint 1.19.1 gives a component no way to read it); without them the popover keeps its natural width and opens below. Focus moves into the popover with the ID selected; Escape, the Close button or a click outside closes it, and Escape and Close return focus to the copy button. The success check mark is unchanged. Failure and success are each announced once. Checked by `copy_fallback_flips_above_near_the_bottom_edge`, `copy_fallback_shifts_inside_the_right_edge`, `copy_fallback_is_not_clipped_by_its_container`, `copy_fallback_closes_on_outside_press` and `copy_id_confirms_result_or_provides_a_real_selection` (`tests/kit_overlays.rs`).

8. **Text placement at 2x (accepted rendering difference).** At a display scale of 2x the Charter dialog title and the JetBrains Mono code-block language label sit 1.5 to 1.75 px lower than in Chrome; at 1x both match within 1 px. The owner accepted this as a text-renderer difference rather than a manual offset that would be wrong at 1x. The comparison checks it against a 2 px bound at 2x only.

9. **Narrow-window panels as sheets and a stack (native-only, concept 1).** *Webview:* the sidebar docks at 820 px and wider and is a drawer below that; an opened inspector is a 340 px grid column at every width and narrows the conversation (668 px at 1280, 348 px at 960, 380 px at 720); the 560 px detail column docks at 1800 px and wider. *Native:* a panel docks only while the conversation keeps `Metrics.reading-min-width` (560 px): the sidebar from 832 px, the inspector from 1172 px beside the sidebar (900 px without it), the detail column from 1732 px. Panels give way in the webview order, detail first, then inspector, then sidebar, and a panel that gives way keeps its open request and docks again when the window is wide enough. Opening a panel that does not fit shows it as a slide-over sheet from its own edge (`KitEdgeSheet`), at most the window width minus 48 px, over the scrim; the conversation keeps its width; Escape or a press on the scrim closes the sheet. It keeps its content and geometry through the exit, then returns focus to the opener if the close completes without a reopen. When the window grows enough, the sheet's panel docks. Below 600 px (`Metrics.phone-breakpoint`) panes are stacked pages (`KitStackPage`) with a Back control in a 56 px bar inside the 24 px top and 16 px bottom safe areas; the sidebar is the stack's first page and has no Back, and Escape goes Back too. Docking uses the panel dock and give-way motion, the sheet the sheet motion (180 ms travel; reduced motion fades it in place) and pages the page-switch fade; nothing moves unless a presentation changed. At 1280 px the result equals the webview: sidebar and inspector docked and a 668 px conversation. *Reason:* in the webview the conversation drops below a readable width at 960 and 720 px and collapses on a phone width. *Approval:* the owner reviewed the rendered concept and chose "Принять нативный вариант" (adopt the native variant). The rules are in `ui/kit/panels/` and tested in `tests/kit_panels.rs`; the gallery `concept-panels` page draws the real kit beside the webview reference (`.design-evidence/s03/concepts/panels-{1280,960,720,390}-{light,dark}.png`).

10. **Enlarged phone controls (native-only, concept 2).** *Webview:* the phone shell (`phone.css`) paints 32 px small buttons, 40 px buttons, 44 px large and icon buttons, 36 px segments, a 44 px field, 40 px rows, the 14 px check box and the 30 × 18 switch, with 13–14 px labels; the 44 px press areas of item 1 surround the smaller paint. *Native:* at 100% text scale in touch layout (`touch-layout: true`), the painted sizes are: small, standard, large and icon buttons 44 px tall and at least 44 px wide, segments 44 × 44 px at least (the track 48 px with its 2 px inset), the field and the select trigger 48 px, rows 52 px, the check box 22 × 22 px (12 px from its caption), the switch 48 × 28 px with a 22 px knob, and labels 15 px (buttons, segments) or 16 px (field, select, rows, check box and switch captions). The sizes are the `Metrics.touch-*` tokens in `ui/tokens.slint`, consumed by `KitSizing`, `KitButton`, `KitField`, `KitPick`, `KitSegmented`, `KitRow`, `KitCheckbox` and `KitSwitch`. Labels stay centred on their control. These are the layout's base sizes. Text-fitting heights use `Typography.fit` to grow above 100% text scale; the checkbox and switch indicators use fixed metric tokens. A pointer layout keeps the webview sizes (24/28/32 px buttons, 32 px field, 28 px rows, 14 px check box, 30 × 18 switch). Item 1 still applies: each press target is at least 44 × 44 logical px, independently of the paint, and gaps prevent overlap. The phone shell values stay in `Metrics.phone-*` as the webview reference. Not enlarged: the stepper buttons, toggle chips, radio cards and the tab strip keep their sizes and the item 1 press areas. *Reason:* larger paint makes phone controls easier to see, while the separate press area provides a consistent minimum target. *Approval:* the owner reviewed the rendered concept and chose "Принять крупные кнопки на телефоне" (adopt the large phone buttons). Tested in `tests/kit_touch_sizes.rs` and the touch tests of `tests/kit_controls.rs`; the gallery `concept-phone` page draws the real kit beside the webview reference (`.design-evidence/s03/concepts/phone-controls-{light,dark}.png`).

Together, the ten items above are the approved native-only deviations: touch hit areas with phone-only widened gaps, menu typeahead with focus return, native accessibility semantics, the compact empty state, OS text scale, continuous Markdown selection, the copy-ID popover, the 2x text placement, the narrow-window panel sheets and stack, and the enlarged phone controls. Any other difference from the webview is a finding, not a deviation.

### Rendered concepts

Two rendered concepts are kept in `.design-evidence/s03/concepts/` (local, git-ignored; `concepts/README.md` describes them). The owner reviewed both and adopted both as native-only: the narrow-window panels (item 9 above, `panels-*.png`) and the enlarged phone controls (item 10 above, `phone-controls-{light,dark}.png`). Each page now draws the real kit beside a painted reference of the webview.

## Known limits

- **Renderer.** The captures use Slint's software renderer on X11. The femtovg and GL renderers, Wayland and Android rendering were not measured.
- **Open native proposals.** Drawing whole letters in the settings heading and growing the painted tab strip on touch are not adopted; the webview behaviour applies until the owner decides.
- **Popover viewport.** The copy-ID popover flips and shifts only when the host binds `viewport-width` and `viewport-height`. The component gallery binds them; a screen that does not gets natural width and below-the-button placement.
- **Touch layout coverage.** Touch rows must be built from the row and slot components, and the touch tab strip needs the 6 px band below it free of other press targets.
- **Enlarged phone controls versus the comparison.** The surfaces comparison checks measured `parity-phone` touch sizes against deviation 10, rather than webview equality. Other item 10 sizes are checked by `tests/kit_touch_sizes.rs`; panel presentation is checked separately.
- **AboutSlint palette side effect.** The wrapper writes the std-widgets `Palette.color-scheme` so that the logo follows the kit theme. The setting is shared by every std-widgets element in the same window.
- **Variable Inter font.** The UI face is embedded as a variable font so that medium weights render as in the webview. The webview uses an installed Inter when the system has one; on a host without it, Chrome's fallback widths differ from the native ones by 2 to 4 px per string. The other bundled families have no intermediate weights.
- **Coverage of the comparison.** Stills do not show transitions, hover or live timing; those are covered by the testing-backend tests, not by pixel comparison. The motion compositions are exercised by `kit_motion` with mock time and drawn in the gallery `motion` page at a frozen clock; no production screen uses them yet.
- **Reduced-motion portal.** The Linux startup wait and watcher are tested with an injected source on the testing backend, not against a live D-Bus portal.
- **Text scale source.** Only GNOME on Linux and Android supply a scale; other desktops stay at 100%. The GNOME setting arrives asynchronously, so the first frame may use the default. The Linux tests use a private GSettings keyfile, not a live GNOME session.
- **Accessibility.** See item 3 above: no screen reader was run.
- **Panel sheet before the first frame.** A Slint popup takes its place when it is shown. `KitEdgeSheet` shows itself again when its covered area moves or resizes, but a sheet opened before the window is mapped can be drawn at the window origin by the winit backend until then; the gallery therefore opens its scenario after the window is shown. No production screen uses the panels yet.

## Tests

The kit tests run on Slint's testing backend with no display. Run them with the pinned toolchain under GNU `timeout`, sequentially:

```bash
umask 022
timeout --kill-after=5 1140 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui --test kit_controls
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui --test kit_touch_sizes
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui --test kit_overlays
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui --test kit_motion
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui --test reduced_motion
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui --test markdown --test highlight
timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked --offline -p workspace-slint-ui --test foundation
```

`kit_touch_sizes.rs` covers the native-only enlarged phone controls: on a touch layout the painted heights of small, standard, large and icon buttons (44 px), segments (44 px, track 48 px), the field and select trigger (48 px), rows (52 px), the 22 px check box and the 48 × 28 switch; on a pointer layout the unchanged webview sizes; every touch press area at least 44 px and none overlapping; labels centred on their control within 1 px in both layouts; and the sizes following a 150% OS text scale and returning to the approved values at 100%.

`kit_panels.rs` covers the native-only narrow-window panels: the docking boundaries (831/832, 1171/1172, 1731/1732 and 599/600 px, through both `KitPanelHost` and the `KitPanelRules` global from Rust), the give-way order and the return of a panel that gave way, the 668 px conversation at 1280 px, a sheet's width capped at the window minus 48 px and its start or end edge, a sheet docking when the window grows and becoming a page on a phone, Escape and a scrim press closing the sheet while it keeps its width and edge, reversal without premature focus return, focus restoration after the final close, and keyboard traversal staying inside the sheet, the sheet following its area when it is offset or moves, the phone stack's Back control popping to the sidebar root, the accessible roles and names of the sheet, scrim, page and Back, reduced motion removing sheet and dock travel, and no motion when no presentation changed.

`reduced_motion.rs` drives the startup-and-watch entry point with an injected preference source: an absent or silent source starts within the 200 ms budget with full motion, one key replying with a reduced-motion request while the other stays silent still applies reduced motion, a stale initial reply never overwrites a newer signal, a reply withheld until after the window is shown is applied late, and later updates switch reduced motion on and off on the event loop. `concept_e.rs` (`reduced_motion_zeroes_the_shared_motion_duration`) checks that a reduced preference reaches `Theme.reduced-motion`, the board crossing becomes immediate and the dialog a fade. Neither exercises a live D-Bus portal. `kit_motion.rs` covers the tab cross-fade, panel dock and give-way, list insert, remove and reorder with a departing row kept mounted, the 280 ms board crossing, the hidden-window pause and reduced motion. `foundation.rs` covers theme switching, the 280 ms board crossing that starts only after its value changes, reduced motion removing board travel while keeping the dialog fade, a hidden window freezing a transition without a catch-up, the keyboard-only focus line and the pending-bar timing. The `text_scale.rs` unit tests cover a change during the initial read, ordinary initial and later reads, and invalid values. The separate Linux `concept_e.rs` test `gnome_text_scale_reads_initial_value_and_follows_changes` uses the GSettings keyfile backend with a private configuration directory and checks that the Slint window applies an existing preference and a later update. It is ignored in the default suite and requires system GIO and the GNOME settings schema.

The Slint pins are checked by `scripts/cortex-xtask.sh check-pins`. See [test matrix](../project/test-matrix.md) and [verification](../project/verification.md).
