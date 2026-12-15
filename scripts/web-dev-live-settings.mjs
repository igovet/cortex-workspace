// Live web-loop settings copy: reads the release channel's machine settings read-only and writes a
// sanitized copy into the run's private Dev config root, then applies the selected web policy in that copy only.
// Usage: node web-dev-live-settings.mjs SOURCE_DIR TARGET_DIR [--luna-only]   (TARGET_DIR must not be under SOURCE_DIR).
import { lstatSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { join, resolve, sep } from "node:path";

import { selectLuna } from "./web-dev-luna.mjs";

const luna = process.argv[4] === "--luna-only";
if (process.argv.length !== (luna ? 5 : 4)) throw Error("unexpected arguments");
const [source, target] = process.argv.slice(2, 4).map(p => resolve(p));
if (!source || !target) throw new Error("usage: SOURCE_DIR TARGET_DIR");
const realSource = realpathSync(source);
if (resolve(target) === realSource || (resolve(target) + sep).startsWith(realSource + sep)) throw new Error("target overlaps the release config");
// Exact allowlist: settings documents only. Never secrets/, command-credentials/, mcp-servers*, locks,
// backups, first-run markers, project stores or any other file.
const FILES = ["connections.json", "routing.json", "routing-profiles.json", "defaults.json", "model-availability.json", "auxiliary-models.json"];
const SENSITIVE = /secret|token|password|passwd|api.?key|authorization|cookie|headers?|bearer|private.?key/i;
function scan(value, path, bad) {
  if (Array.isArray(value)) value.forEach((v, i) => scan(v, `${path}[${i}]`, bad));
  else if (value && typeof value === "object") for (const [k, v] of Object.entries(value)) {
    if (SENSITIVE.test(k)) bad.push(`${path}.${k}`);
    scan(v, `${path}.${k}`, bad);
  }
}
mkdirSync(target, { recursive: true, mode: 0o700 });
const files = {}, absent = [];
for (const name of FILES) {
  const path = join(source, name);
  let st;
  try { st = lstatSync(path); } catch { absent.push(name); continue; }
  if (!st.isFile() || st.nlink !== 1 || st.size > 4 * 1024 * 1024) throw new Error(`unsafe settings file: ${name}`);
  const doc = JSON.parse(readFileSync(path, "utf8"));
  if (!doc || typeof doc !== "object" || Array.isArray(doc)) throw new Error(`settings must be an object: ${name}`);
  const bad = [];
  scan(doc, name, bad);
  if (bad.length) throw new Error(`secret-like keys refused in ${name}: ${bad.slice(0, 5).join(", ")}`);
  if (!luna && name === "routing.json") {
    // Dev-only OpenCode enablement; the release file is never written.
    if (Array.isArray(doc.providers) && !doc.providers.includes("opencode")) doc.providers.push("opencode");
    if (Array.isArray(doc.deny)) doc.deny = doc.deny.filter(rule => rule !== "opencode/*" && rule !== "opencode");
  }
  if (!luna && name === "connections.json" && Array.isArray(doc.auto_connect_disabled))
    doc.auto_connect_disabled = doc.auto_connect_disabled.filter(engine => engine !== "opencode");
  files[name] = doc;
}
if (luna) {
  if (realpathSync(target) !== target || !/\/wd\.[A-Za-z0-9]{8}\/config\/cortex-workspace-dev\/cortex$/.test(target))
    throw Error("Luna-only requires the private web-dev config root");
  selectLuna(files);
}
const copied = Object.keys(files);
for (const [name, doc] of Object.entries(files)) {
  writeFileSync(join(target, name), JSON.stringify(doc, null, 2) + "\n", { mode: 0o600, flag: "wx" });
}
console.log("copied: " + (copied.join(", ") || "none"));
if (absent.length) console.log("absent in release config: " + absent.join(", "));
if (!copied.includes("routing.json") || !copied.includes("connections.json")) { console.error("release routing/connections missing"); process.exit(1); }
const connections = JSON.parse(readFileSync(join(target, "connections.json"), "utf8")).connections ?? {};
const engines = Object.values(connections).map(c => c.engine).sort();
console.log("connection engines: " + engines.join(", "));
if (!luna && !engines.includes("opencode")) console.log("note: no opencode connection in the release settings; none was invented");
