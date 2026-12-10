import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { expect, it } from "vitest";

const at = (path: string) => fileURLToPath(new URL(path, import.meta.url));
const html = readFileSync(at("../index.html"), "utf8");
const boot = readFileSync(at("../public/boot.css"), "utf8");
const tokens = readFileSync(at("../../../packages/workspace-ui/src/mockup-styles.css"), "utf8");
const native = readFileSync(at("../src-tauri/src/desktop.rs"), "utf8");
const sha = (path: string) => createHash("sha256").update(readFileSync(at(path))).digest("hex");

it.each(["desktop", "android"])("paints the real logo and the selected theme before %s loads", platform => {
  const entry = readFileSync(at(`../../cortex-workspace-${platform}/index.html`), "utf8");
  expect(entry).toMatch(/<div id="boot"><img src="\/cortex-256\.png" alt="" width="72" height="72"[^>]*><span>Cortex Workspace<\/span>/);
  expect(entry.indexOf('id="boot"')).toBeLessThan(entry.indexOf('id="root"'));
  const theme = entry.indexOf('<script src="/theme-boot.js"></script>');
  const stylesheet = entry.indexOf('<link rel="stylesheet" href="/boot.css">');
  expect(theme).toBeGreaterThan(-1);
  expect(stylesheet).toBeGreaterThan(theme);
  expect(stylesheet).toBeLessThan(entry.indexOf("</head>"));
  expect(sha("../public/cortex-256.png")).toBe(sha("../../../packaging/icons/cortex-256.png"));
  for (const [mode, selector] of [
    ["dark", "html,body"],
    ["light", 'html[data-theme="light"],html[data-theme="light"] body'],
  ]) {
    const palette = tokens.split(`[data-theme="${mode}"] {`)[1].split("}")[0];
    const paint = boot.split(`${selector}{`)[1].split("}")[0];
    for (const [property, token] of [["background", "bg-canvas"], ["color", "fg"]]) {
      const value = new RegExp(`--${token}:\\s*(#[0-9a-f]{6});`, "i").exec(palette)?.[1];
      expect(value).toBeDefined();
      expect(paint.split(";")).toContain(`${property}:${value}`);
    }
  }
});

it("uses the same canvas for the native window and the embedded startup page", () => {
  for (const mode of ["dark", "light"]) {
    const palette = tokens.split(`[data-theme="${mode}"] {`)[1].split("}")[0];
    const canvas = /--bg-canvas:\s*#([0-9a-f]{6});/i.exec(palette)?.[1];
    expect(canvas).toBeDefined();
    const setup = new RegExp(`SURFACE_${mode.toUpperCase()}: Color = Color\\(([^)]+)\\);`).exec(native)?.[1];
    expect(setup?.split(", ").map(Number)).toEqual([
      ...canvas!.match(/../g)!.map(channel => parseInt(channel, 16)), 255,
    ]);
  }
});

it("has no inline style element, so the code editor and terminal keep their styles", () => {
  // Tauri adds a CSP nonce and hash for every inline <style>. A nonce in style-src makes WebKit ignore 'unsafe-inline',
  // and then the <style> elements CodeMirror and xterm insert at run time are blocked: the Code view drew line numbers with no text.
  expect(html).not.toMatch(/<style[\s>]/i);
  expect(html).not.toMatch(/\sstyle=/i);
});

it.each(["desktop", "android"])("resolves the %s native entry from nested conversation URLs", async platform => {
  const { resolveConfig } = await import("vite");
  const root = at(`../../cortex-workspace-${platform}/`);
  const config = await resolveConfig({ root, configFile: root + "vite.config.ts", logLevel: "silent" }, "build");
  for (const route of ["/m/local/t/task", "/m/local/t/task/workers/worker"]) {
    const document = new URL(route, "https://tauri.localhost");
    const asset = new URL(config.base + "assets/index.js", document);
    expect(asset.pathname).toBe("/assets/index.js");
  }
});
