# Native Rust and Slint stack

**Status: decided; foundation built and measured on the development host. Supersedes [ADR 0003](0003-tauri-stack.md). The Tauri 2 / SolidJS desktop and Android clients still ship and stay in place until every screen is ported and verified on the new stack; no screen has been ported yet.**

## Context

[ADR 0003](0003-tauri-stack.md) chose Tauri 2 and SolidJS for the desktop, and the owner later chose the same interface in a Tauri 2 Android app. Both render in a WebView. The owner has decided to replace the web stack with one native toolkit, keeping the current Concept E design ([DESIGN](../DESIGN.md)). This record fixes the stack and records what was measured before porting starts. Everything below was observed on one development host (Intel Core i5-14600K, 20 logical CPUs, NVIDIA GeForce RTX 4060 Ti, Ubuntu 26.04.1, Linux 7.0.0-44, GNOME Shell 50.1, Rust 1.99.1) on 2026-12-04 and 2026-12-05, with private Wayland input and Android launch rechecked on 2026-12-07. The host was shared with other jobs, so wall-clock figures are noisy; the detailed method is in [performance](../performance.md#native-slint-foundation-baseline-2026-12-04-to-2026-12-05).

## Decision

Slint is the only UI toolkit for the Workspace desktop and phone clients. There is no WebView and no JavaScript runtime in the client. The clients are Rust; the machine service and protocol crates are unchanged.

### Owner decisions

- **Licence.** Slint is used under its Royalty-free licence. The product shows a visible "Made with Slint" attribution in the desktop Settings About page, the phone About page and the [README](../../../README.md); the README keeps the owner's wording. The [pinned licence (v1.19.1, section 2)](https://raw.githubusercontent.com/slint-ui/slint/v1.19.1/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md#2-license-conditions---attribution) accepts the `AboutSlint` widget in an appropriate About screen (or a splash screen where there is none), or the official attribution badge on a public web page. A plain sentence is not one of those options and is not the compliance criterion. Before the clients are distributed, the planned desktop Settings About and phone About screens must therefore include the `AboutSlint` widget. Neither About screen exists yet; the reusable block they will include is the kit's `AboutSlint` wrapper ([native design system](../native-design-system.md#about-block)).
- **Parallel stacks.** The Tauri 2 / SolidJS stack (`apps/cortex-workspace-desktop`, `apps/cortex-workspace-android`, `packages/workspace-ui`) stays in parallel until every screen is ported and verified on Slint. It is then removed. Until then the workspace pin checker keeps its Tauri checks.
- **Android Kotlin.** Android keeps thin Kotlin wrappers only where Android requires a Java class: the foreground notification service and the speech recognizer. Everything else is Rust.
- **Out of scope.** The Paseo plugin (`integrations/paseo`) is not part of this change.

### Pinned versions

Pinned exactly in the root `Cargo.toml` (`[workspace.metadata.cortex-pins]` and `[workspace.dependencies]`), checked against `Cargo.lock` by `scripts/cortex-xtask.sh check-pins`:

| Crate | Pin | Why |
|---|---|---|
| `slint`, `slint-build`, `i-slint-backend-testing` | `1.19.1` (newest stable on crates.io on 2026-12-04) | One version for the whole `slint` and `i-slint-*` family; the checker rejects a lock entry that differs. |
| `fontique` | `0.12.0` | Only to enable `fontconfig-dlopen`, so no fontconfig `-dev` package is needed to build. |
| `zbus` | `5.19.0` | Already pulled in by Slint's `accessibility` feature; pinning it avoids a second D-Bus stack. Used for the reduced-motion portal read. |
| `android-activity` | `0.6.1` | Android backend. |
| `jni` | `0.22.4` | Android settings and Kotlin calls. |
| `android_logger`, `log` | `0.15.1`, `0.4.35` | Android logging. |

Features selected by the members: the desktop crate enables `accessibility`, `backend-winit`, `backend-winit-wayland`, `backend-winit-x11`, `renderer-femtovg`, `renderer-software` and `unstable-winit-030` (for `drag_window` and `drag_resize_window`), with an opt-in `skia` feature and a `portal` feature that is on by default (it enables the D-Bus reduced-motion reader of the shared UI crate, where `portal` itself is opt-in). The shared UI crate selects no backend and uses `unstable-fontique-012` only for its windowed examples. The Android crate uses `backend-android-activity-06` under `cfg(target_os = "android")`. Two selected features are explicitly unstable Slint APIs (`unstable-winit-030`, `unstable-fontique-012`); production use stays behind the desktop crate.

### Crates

| Crate | Role |
|---|---|
| `crates/workspace-slint-ui` | Library. The shared Concept E `.slint` UI, the bundled fonts (with licences), and the reduced-motion global and portal reader. It also holds the component kit, Markdown renderer and `AboutSlint` block described in the [native design system](../native-design-system.md). |
| `apps/cortex-workspace-slint-desktop` | Binary. Opens the Concept E window; owns winit and renderer selection and the measurement scenes. |
| `apps/cortex-workspace-slint-android` | `cdylib` plus `rlib` with `android_main`, so `cargo build` and `cargo test` also work on the Linux host. Includes the APK build script and the Kotlin wrappers. |

All three are workspace members and not default members.

### Renderer

**Chosen policy for the port (not implemented in the skeleton): femtovg is the desktop default, with a run-time fallback to the Slint software renderer** when the GL renderer string contains `llvmpipe` or no GL context can be created. The skeleton today honours only an explicit `--renderer software` (or `femtovg`, `skia`) choice. Slint's own fallback applies only when renderer creation fails; a GL context that initialises successfully on llvmpipe is not a failure, so without an explicit choice the skeleton keeps the costly llvmpipe path and the port must add the renderer-string check. Both renderers are in the default build (release binary 28.9 MB). **Skia stays a non-default feature** (binary 41.2 MB).

Measured medians, five runs per cell (ranges in [performance](../performance.md#native-slint-foundation-baseline-2026-12-04-to-2026-12-05)); the scene is a synthetic 5,000-row list, not a Concept E screen:

| Renderer, display | First frame | Idle PSS | List CPU per redraw |
|---|---:|---:|---:|
| femtovg, Wayland on the NVIDIA GPU | 166 ms | 82 MB | 1.18 ms |
| skia, Wayland on the NVIDIA GPU | 258 ms | 138 MB | 1.09 ms |
| software, Wayland | 78 ms | 23 MB | 1.40 ms |
| femtovg, X11 on Mesa llvmpipe (no GPU) | 119 ms | 109 MB | 9.25 ms |
| skia, X11 on Mesa llvmpipe | 307 ms | 151 MB | 9.84 ms |
| software, X11 | 78 ms | 24 MB | 1.32 ms |

These come from the quiet-host matrix (accepted samples only; the earlier loaded-host pass is superseded). Reasons: on a GPU skia shows no frame-time or CPU advantage over femtovg and starts about 1.6 times slower with more memory; without a GPU the software renderer costs about 7 times less CPU per redraw than femtovg, which is why the fallback policy exists. Idle CPU of a static window, read from `/proc` without the harness timer, was 0.00 % for femtovg and software and 0.13 % for skia. Skia also cannot be built offline by default (see below). Android was run with Skia only; femtovg and software on a device are not measured, so the Android renderer is open.

The Wayland numbers come from a private headless GNOME Shell. Three of the fifteen Wayland list runs (one per renderer, including skia) are compositor frame-callback artifacts, so they are three of ten femtovg and software runs; they are kept in the data and ranges.

### Tauri baseline for later budgets

Measured with the extracted Dev archive of 2026-12-04 on a private Xvfb, private session bus and Dev XDG roots, no engine, empty Home screen, five runs:

| Metric | Tauri desktop (WebKitGTK 2.52.6) |
|---|---|
| Window mapped, after exec | 430 ms (429–576) |
| First non-blank frame | 535 ms (531–678), an upper bound polled at about 100 ms |
| Idle CPU, three-process tree | 0.30 % (0.27–0.30) |
| Memory, three-process tree | RSS 615 MB, PSS 401 MB |
| Machine service, separate process | 1.03 % CPU, PSS 24.0 MB |

With a seeded long conversation (three tasks of 1,200 rows) the tree used 7.2 % CPU at rest on a completed task and 48.7 % with the working indicator open, and PSS 435 to 474 MB. WebKitGTK exposes no page frame counters, so scroll behaviour was measured as an in-window screen-capture proxy with real wheel input (60 Hz capture; a frame counts only if the content shifted vertically, with animated pixels masked): all 15 wheel probes scrolled the view and all 5 no-input controls did not, at about 55 moved frames per second with a worst gap of 67 ms. This counts moved capture frames, not per-frame cost, and is not instrumented page frame time. The container scroll gate of 2026-11-10 (300 turns, frame p95 18–20 ms, worst wheel frame 21 ms) is a different workload and no ranking against Slint. The Slint scenes are synthetic and the Tauri window was empty, so these numbers are reference points for later budgets, not a verdict that one stack is faster.

## Capability table

Verdicts: **supported** works as built; **workaround** works through a named change; **blocked** has no working route today and names a redesign inside current Slint and winit APIs. Retained local evidence sits under `.design-evidence/s01/` (git-ignored; reproduction scripts and screenshots are there). The harnesses use project scratch and hold owned process identity through cleanup signals.

| Item | Verdict | Evidence | Note |
|---|---|---|---|
| winit on Wayland | supported | window spike, private headless GNOME Shell; no window opened in the owner's session | `WAYLAND_DISPLAY` set selects Wayland. HiDPI and fractional scale not run. |
| winit on X11 | supported | window spike, private authenticated Xvfb with Openbox | Unset `WAYLAND_DISPLAY` with `DISPLAY` set selects X11. Renderer in code through `BackendSelector`. |
| Renderers femtovg and software | supported | rendered on X11 and Wayland, screenshots | Software has no rendering notifier. |
| Renderer skia | workaround | rendered on X11 and Wayland | Opt-in `skia` feature; needs a one-time network download of prebuilt libraries and private freetype and fontconfig `-dev` symlinks. GPU backend picked on Wayland not identified. |
| Frameless title band: drag | supported | X11 and Wayland, real pointer input | |
| Double-click maximize and restore | workaround | X11 and Wayland | The first shared band (press-triggered `drag_window`) loses the second click. Redesign in current Slint: `WindowMoveArea` with a nested double-click `TouchArea`. With it, maximize and restore passed on both backends. The shared UI crate still has the old band and must be changed when the screens are ported. |
| Edge and corner resize | workaround | X11 and Wayland | Same redesign: `resize-border-width: 6px` on the window. The winit event-filter workaround in the desktop binary resized, but is to be dropped. |
| Minimize, maximize, close buttons | supported | X11 all three; Wayland maximize and close by real input | Wayland restore-button and minimize clicks were not verified by real input (a harness limit); restore was verified by double-click and minimize through the window API. |
| Bundled fonts and licences | supported | five families render with no system fonts | Inter, JetBrains Mono and Noto are SIL OFL 1.1. Charter carries the Bitstream notice; its trademark line must be repeated in About. Licence files sit beside the fonts. Charter has no Cyrillic: bundled Noto Serif is registered as the `Cyrl` fallback. The bundle is about 3.7 MB. |
| IME composition, X11 (ibus) | supported | private ibus daemon | Preedit and Commit events reach text inputs. |
| Keyboard and selection, Wayland | supported | Private Mutter RemoteDesktop key events typed `abc`; Ctrl+Home and Shift+Right selected it, cursor 3 and anchor 0. | One line of a multi-line field; other compositors not tested. |
| IME, Wayland | supported | Private IBus dead acute + A produced preedit `´` and commit `á` through text-input-v3 into the Slint field. | Candidate windows and positioning not tested. |
| Multi-line selection | supported | keyboard, mouse, accessibility offsets | |
| Clipboard both ways, X11 | supported | checked with `xclip`, including non-ASCII | |
| Clipboard, Wayland | supported | Private Mutter read Slint copy `abc`; Slint pasted `FROM-MUTTER ÄÖ ж` from the private clipboard. | The test driver needed a focus round trip before paste; this is not established as a product requirement. PRIMARY selection and other compositors not tested. |
| File drop, X11 | workaround | real XDND drop | Slint has no external-drop API; winit `DroppedFile` is reached through `on_winit_window_event`. |
| File drop, Wayland | blocked | winit 0.30.13 implements file drops on X11 only | Redesign in current APIs: a file chooser through `org.freedesktop.portal.FileChooser` over the pinned `zbus`, plus accepting a pasted path. Not built. |
| AccessKit through AT-SPI | supported | `pyatspi` on a private bus | Frame, entry, button and label found by role and name; click, `setTextContents` and selection work. `insertText` is not supported. The direct `TextInput` with `accessible-label` is the proven pattern. |
| Reduced motion, desktop | workaround | read against fake portals; real portal read read-only | Slint's motion preference is set only by its Windows and Android backends. `reduced_motion.rs` reads `org.freedesktop.appearance` `reduced-motion` and GNOME `enable-animations` and sets the `Theme.reduced-motion` global; the desktop app applies it before showing the window and follows `SettingChanged`. A real toggle of the owner's setting was not observed. |
| Reduced motion, Android | supported | Pixel 9 Pro XL, Android 17 | `ANIMATOR_DURATION_SCALE` read over JNI: 1.0 gave false, 0 gave true (value restored). |
| Testing backend | supported | `cargo test` | `ElementHandle` queries, key and pointer events, mock time. Needs debug info in generated code: on in non-release profiles; a release-profile test run needs `SLINT_EMIT_DEBUG_INFO=1`. |
| Screenshot on a private Xvfb | supported | PNG files | `Window::take_snapshot()` for all three renderers and an X11 root capture. |
| Android cross-build and APK | supported | `aarch64-linux-android` and `x86_64-linux-android`, NDK r28c | Packaging is a script over SDK build-tools (no Gradle, no new pinned tool); debug-signed, `zipalign` 16 KB checked. Release cdylib 18.1 MB (arm64). |
| Android window launch | workaround | Pixel 9 Pro XL, Android 17 (API 37), arm64-v8a; `device/launch-recheck.txt` | The retained debug APK (SHA-256 `1e8cbb66b82e2e1bd811da9fd0b0325e602f80879f3fe00bfe86bbb1709adc51`) was installed and cold-launched; filtered logs showed `android_main start`, `java wrapper probe` and `window built; entering the Slint event loop`. The retained screenshot establishes first render; the app was uninstalled. The earlier `launch-evidence.txt` run remains unqualified; keyboard, safe area and the `__hash_memory` crash are observations of earlier unretained builds. Skia's prebuilt libraries need `std::__ndk1::__hash_memory`, absent from NDK r28c; the crate exports it (re-check on pin or NDK changes). Emulator and x86_64 execution, release signing and a 16 KB page-size device were not tested. |
| Android keyboard and safe area | workaround | device screenshots of earlier, unretained builds; not part of the launch evidence of the retained APK | The title band drew under the status bar and the soft keyboard covered the composer. Redesign in current Slint: use `Window` `safe-area-insets` and `virtual-keyboard-size`, and drop the desktop band on the phone. Typing, composition and selection handles on Android are not verified. |
| Kotlin class from Rust | supported | device log | Foreground service declared, never started. |

## Offline cargo

The first fetch of the new crates needs network (`cargo fetch --locked`); it added 338 packages to `Cargo.lock` and changed none. After that the registry cache in `~/.cargo/registry` serves the workspace and every command uses `cargo --locked --offline`; no vendor directory was created. Features that cannot build offline:

- **Skia** (`--features skia`, and the Android backend, which uses Skia): `skia-bindings` downloads prebuilt binaries during its build script, which `--offline` does not cover, and the desktop link needs private `-dev` symlinks. The default desktop build is unaffected.
- **fontconfig** builds without a `-dev` package only because of the `fontique` `fontconfig-dlopen` pin; the runtime needs `libfontconfig.so.1`.

Build and test commands are in [verification](../../project/verification.md).

## Rejected alternatives

- **Keep Tauri and the WebView.** Superseded by the owner's decision. Measured on an empty board, the WebView desktop used a three-process tree of 391 MB PSS against 73 MB (femtovg) or 21 MB (software) for a static Slint window; those scenes differ, so this shows the scale of the difference, not a like-for-like ratio.
- **Other toolkits (egui, iced, GTK, Qt).** Not prototyped and not measured; no evidence supports a ranking and none is claimed. Slint was chosen by the owner and the spikes found no blocked item without a redesign inside its current APIs.
- **Skia as the default renderer.** Rejected for the desktop by the measurements above and by its non-offline build.
- **A packaging tool for Android (cargo-apk, xbuild, cargo-ndk, Gradle).** None is installed and none was needed; the script over SDK build-tools builds the APK offline and supports adding Kotlin classes.

## Consequences

- The shared Concept E band must be changed to `WindowMoveArea` plus `resize-border-width` before screens are ported, and the Wayland file-drop and phone inset redesigns are follow-up work.
- Not measured and still open: HiDPI and fractional scale, a real GPU under X11, a window in the owner's live Wayland session, Android renderer frame times for femtovg and software, Wayland IME candidate windows and positioning, PRIMARY selection and other compositors, and instrumented (not capture-proxy) Tauri page frame times.
- Re-measure on Concept E screens once they exist; the synthetic scenes here are only a foundation.
- Android builds need the `__hash_memory` shim re-checked on any Slint or NDK change, and a release build needs library stripping and Kotlin shrinking.
