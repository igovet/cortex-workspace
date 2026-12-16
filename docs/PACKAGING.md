# Debian packaging

```
scripts/build-deb.sh [--binary <path>] [--skip-build] [--offline] [--version v] [--maintainer s]
```

Output: `dist/cortex-workspace-next_0.1.0_amd64.deb` (`dist/` is git-ignored). The script only builds inside
the repo; it never installs anything. Requires `dpkg-deb`, `cargo` (unless `--skip-build`/`--binary`);
needs `curl`, `sha256sum`, `tar`, `xz`; uses `dpkg-shlibdeps`, `strip` when present. Compression: zstd if `dpkg-deb` supports it, else xz.

- default: `cargo build --release -p cortex-desktop`, then packages `target/release/cortex-desktop`.
- `--skip-build`: package an already built `target/release/cortex-desktop`.
- `--binary <path>`: package any executable (implies `--skip-build`; useful for packaging tests).
- `--offline`: no downloads; use only `.cache/engines` (see Engines staging).

## Layout

| Path | Content |
|---|---|
| `/usr/bin/cortex-workspace-next` | desktop binary (built as `cortex-desktop`, installed renamed). `cortex-workspace-next mcp` serves the MCP tools channel. |
| `/usr/lib/cortex-workspace-next/resources/` | copy of `./resources` (agents, skills, report-templates, policy, tools.json) |
| `/usr/lib/cortex-workspace-next/engines/node/bin/node` | bundled Node runtime |
| `/usr/lib/cortex-workspace-next/engines/node_modules/@agentclientprotocol/{claude-agent-acp,codex-acp}/dist/index.js` | ACP engines, pinned in `packaging/engines/package.json` (0.107.0 / 2.6.0) |
| `/usr/lib/cortex-workspace-next/engines/opencode/bin/opencode` | OpenCode v2.4.5 standalone binary (~270 MB), launched as `opencode acp` |
| `/usr/lib/cortex-workspace-next/engines/engines.json` | default launch commands (below) |
| `/usr/share/applications/cortex-workspace-next.desktop`, `/usr/share/icons/hicolor/<32..512>/apps/cortex-workspace-next.png` | launcher + icons |

The engine layout mirrors the 1.x package paths (node, node_modules/@agentclientprotocol, under the `-next` prefix).

## engines.json

```json
{"claude-agent-acp": ["/usr/lib/cortex-workspace-next/engines/node/bin/node", ".../node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js"],
 "codex-acp": ["<node>", ".../codex-acp/dist/index.js"],
 "opencode": ["/usr/lib/cortex-workspace-next/engines/opencode/bin/opencode", "acp"]}
```
Each value is `[executable, args...]` (absolute paths). The app uses it as the default launch command when a connection is
missing or its executable no longer exists.

## Engines staging (self-contained, reproducible)

Nothing is taken from the system or from other projects. Everything is pinned in `packaging/engines/` and fetched from
official upstreams into `<repo>/.cache/engines/` (git-ignored, reused across builds, checksum-verified before use):

| Component | Pin | Source | SHA-256 |
|---|---|---|---|
| Node.js | 24.14.1 (`node.json`) | `https://nodejs.org/dist/v24.14.1/node-v24.14.1-linux-x64.tar.xz` (from the official `SHASUMS256.txt`) | `84d38715d449447117d05c3e71acd78daa49d5b1bfa8aacf610303920c3322be` |
| npm packages | `package.json` + committed `package-lock.json` (integrity hashes): `@agentclientprotocol/claude-agent-acp` 0.107.0, `@agentclientprotocol/codex-acp` 2.6.0 | registry.npmjs.org via `npm ci --omit=dev --ignore-scripts=false`, run with the pinned node/npm into the staging dir | lockfile `integrity` |
| OpenCode | 2.4.5 (`opencode.json`) | `https://github.com/anomalyco/opencode/releases/download/v2.4.5/opencode-linux-x64.tar.gz` (GitHub release; matches the release `SHA256SUMS`) | `51a439e5522d4dd05c2ac8e97cf3cfddeffdc3d4116f644acb901741d940fdff` |

`opencode-ai@2.4.5` does not exist on npm (latest there is 1.19.x), so OpenCode comes from the official release tarball and its
standalone binary is installed at `engines/opencode/bin/opencode`. To change a pin, update the json/lock files (new checksum from the
upstream `SHASUMS256.txt` / `SHA256SUMS`). To regenerate the lock: `npm install --package-lock-only --omit=dev` in a scratch dir containing `package.json`.

`--offline` forbids downloads and uses only the cache (including its npm cache in `.cache/engines/npm`).
Build-time verification: `node --check` of claude-agent-acp, `opencode --version` equals `opencode v2.4.5`, and all three engines
(claude-agent-acp, codex-acp, `opencode acp`) must answer an ACP `initialize`. The linux-x64 native packages of
`claude-agent-sdk` and `@openai/codex` are part of the install, hence the size (~1.3 GB installed, ~430 MB deb).

## Side by side with 1.x

Package `cortex-workspace-next` 0.1.0 (version taken from the workspace `Cargo.toml`) installs next to the old `cortex-workspace`:
no Conflicts/Replaces/Provides, and every file lives under a `-next` name (`/usr/bin/cortex-workspace-next`,
`/usr/lib/cortex-workspace-next/`, `cortex-workspace-next.desktop`, `cortex-workspace-next.png` icons). Only shared system
directories overlap (verified: no file path in the deb appears in `dpkg -L cortex-workspace`). The maintainer scripts only refresh the
desktop/icon caches; no systemd units are handled and user data is never touched.

## Requirements for the app

- **Resources lookup order**: `$CORTEX_RESOURCES`, then `$CORTEX_HOME/resources` (user overrides), then
  **`/usr/lib/cortex-workspace-next/resources`** (packaged), then `./resources` (dev checkout). The app must add the
  `/usr/lib/cortex-workspace-next/resources` lookup.
- Engine launch defaults: `/usr/lib/cortex-workspace-next/engines/engines.json` (see above).
- Engines are expected at `/usr/lib/cortex-workspace-next/engines/node/bin/node` and `.../node_modules/@agentclientprotocol/*/dist/index.js`.
- Window app id should be `dev.cortex.workspace.next` (matches `StartupWMClass` in the .desktop file).
- Dependencies: `dpkg-shlibdeps` result merged with a static list (slint/winit dlopen wayland, xkbcommon, X11, GL/EGL, fontconfig, freetype).
