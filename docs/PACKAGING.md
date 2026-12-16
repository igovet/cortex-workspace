# Debian packaging

```
scripts/build-deb.sh [--binary <path>] [--skip-build] [--engines-from <dir>] [--version v] [--maintainer s]
```

Output: `dist/cortex-workspace_2.0.0_amd64.deb` (`dist/` is git-ignored). The script only builds inside
the repo; it never installs anything. Requires `dpkg-deb`, `cargo` (unless `--skip-build`/`--binary`);
uses `dpkg-shlibdeps`, `strip` when present. Compression: zstd if `dpkg-deb` supports it, else xz.

- default: `cargo build --release -p cortex-desktop`, then packages `target/release/cortex-desktop`.
- `--skip-build`: package an already built `target/release/cortex-desktop`.
- `--binary <path>`: package any executable (implies `--skip-build`; useful for packaging tests).
- `--opencode-from <path>`: standalone OpenCode binary (default `~/.opencode/bin/opencode`). `--version` must print exactly
  `opencode v2.4.5` or the build fails. The staged copy is re-checked and must answer ACP `initialize` via `opencode acp`.
  (No `--opencode-npm` mode: not implemented, copy mode only.)
- `--engines-from <dir>`: source of the node runtime and npm packages
  (default `/usr/lib/cortex-workspace/engines`; needs `node/bin/node`, `node_modules/`, `package-lock.json`).

## Layout

| Path | Content |
|---|---|
| `/usr/bin/cortex-workspace` | desktop binary (built as `cortex-desktop`, installed renamed). `cortex-workspace mcp` serves the MCP tools channel. |
| `/usr/lib/cortex-workspace/resources/` | copy of `./resources` (agents, skills, report-templates, policy, tools.json) |
| `/usr/lib/cortex-workspace/engines/node/bin/node` | bundled Node runtime |
| `/usr/lib/cortex-workspace/engines/node_modules/@agentclientprotocol/{claude-agent-acp,codex-acp}/dist/index.js` | ACP engines, pinned in `packaging/engines/package.json` (0.107.0 / 2.6.0) |
| `/usr/lib/cortex-workspace/engines/opencode/bin/opencode` | OpenCode v2.4.5 standalone binary (~270 MB), launched as `opencode acp` |
| `/usr/lib/cortex-workspace/engines/engines.json` | default launch commands (below) |
| `/usr/share/applications/cortex-workspace.desktop`, `/usr/share/icons/hicolor/<32..512>/apps/cortex-workspace.png` | launcher + icons |

The engine paths are identical to the 1.x package, so existing `connections.json` files keep working.

## engines.json

```json
{"claude-agent-acp": ["/usr/lib/cortex-workspace/engines/node/bin/node", ".../node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js"],
 "codex-acp": ["<node>", ".../codex-acp/dist/index.js"],
 "opencode": ["/usr/lib/cortex-workspace/engines/opencode/bin/opencode", "acp"]}
```
Each value is `[executable, args...]` (absolute paths). The app uses it as the default launch command when a connection is
missing or its executable no longer exists.

## Engines staging

The script resolves the dependency closure of the two pinned packages from the source tree's
`package-lock.json` (fails if installed versions differ from the pins), and copies only those
`node_modules` entries (plus nested `node_modules` of each). Optional native packages that are not installed in the source
(other platforms) are skipped; the linux-x64 builds of `@anthropic-ai/claude-agent-sdk` and `@openai/codex` are part of the
closure, which is why the package is large (~1.3 GB installed, ~430 MB deb). Offline by design: no npm network access.
Sanity checks: both entry files exist and `node --check` passes. Verified manually: both adapters answer ACP `initialize`.
To refresh pins, update `packaging/engines/package.json` and provide a source tree (e.g. via `npm ci` elsewhere) with `--engines-from`.

## Upgrade from 1.0.6

Same package name, version `2.0.0` > `1.0.6+z...`, so `dpkg -i` / `apt install ./...deb` upgrades in place.
The old prerm/preinst run first: they runtime-mask and stop the `cortex-workspace.service` systemd user unit and leave
markers in `/run/cortex-workspace/upgrade-active` (the old postinst, which would unmask, does not run). dpkg then removes the old
files (`/usr/bin/cortex-workspace-service`, unit files in `/usr/lib/systemd/user`, `runtime/`, `voice/`, engines `lsp/` `mcp/`).
The new postinst, for each active user manager: stops and un-masks (`--runtime`) `cortex-workspace.service` /
`cortex-workspace-dev.service` (only when the unit file no longer exists), `daemon-reload`, removes the marker dir, then updates the desktop/icon
caches. User data (`~/.cortex-workspace`, `~/.config/cortex`) is never touched, also not by postrm.

## Requirements for the app

- **Resources lookup order**: `$CORTEX_RESOURCES`, then `$CORTEX_HOME/resources` (user overrides), then
  **`/usr/lib/cortex-workspace/resources`** (packaged), then `./resources` (dev checkout). The app must add the
  `/usr/lib/cortex-workspace/resources` lookup.
- Engines are expected at `/usr/lib/cortex-workspace/engines/node/bin/node` and `.../node_modules/@agentclientprotocol/*/dist/index.js`.
- Window app id should be `dev.cortex.workspace` (matches `StartupWMClass` in the .desktop file).
- Dependencies: `dpkg-shlibdeps` result merged with a static list (slint/winit dlopen wayland, xkbcommon, X11, GL/EGL, fontconfig, freetype).
