import { existsSync, readFileSync } from "node:fs";
import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID, type Task } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { MIRROR_MAX_CHARS } from "../src/markdown-field";
import { flush, projection, scriptedPort, withTask } from "./support";

// Every message field shows its Markdown formatted while focused and while typing: focus and blur switch nothing, and the
// formatting layer never changes a glyph's advance, so the native caret and selection stay on the formatted text.
const SRC = existsSync("src/workspace.css") ? "src/" : "packages/workspace-ui/src/";
const css = (name: string) => readFileSync(SRC + name, "utf8");
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; document.head.innerHTML = ""; localStorage.clear(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };

/** How the cascade reports `transparent`. */
const CLEAR = "rgba(0, 0, 0, 0)";
const RICH = "# Plan **now**\n\nSome *emphasis*, ~~gone~~, `code`, **strong** and a [link](https://example.invalid).\n\n> quoted\n\n---\n\n```ts\nconst x = 1;\n```\n\n/skill-management";

async function mountTask(patch: Partial<Task> = { status: "working", process: "live", executionId: "e" }) {
  const s = document.createElement("style");
  s.textContent = css("mockup-styles.css") + css("workspace.css") + css("conversation.css");
  document.head.append(s);
  const state = withTask(emptyWorkspace(), "Format text");
  Object.assign(state.tasks[0], patch);
  state.sessions = [emptySession("t")];
  state.machines[0].connection = "connected";
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  return document.querySelector<HTMLTextAreaElement>('.dock [aria-label="Message"]')!;
}

const PAINT = ["color", "-webkit-text-fill-color", "visibility", "display", "font-style", "font-weight", "font-size", "font-family", "letter-spacing",
  "padding-top", "padding-left", "padding-right", "padding-bottom", "margin-left", "margin-right", "text-decoration"];
/** What the field and every node of its Markdown layer look like, as the cascade computes it. */
function presentation(field: HTMLTextAreaElement) {
  const box = field.parentElement!;
  const nodes = [box, field, ...box.querySelectorAll<HTMLElement>(".mc-mirror, .mc-mirror *")];
  return {
    attributes: [...box.attributes].map(a => `${a.name}=${a.value}`).sort(),
    mirror: box.querySelector(".mc-mirror")!.innerHTML,
    styles: nodes.map(n => PAINT.map(name => `${name}:${getComputedStyle(n).getPropertyValue(name)}`).join(";")),
  };
}

it("keeps the formatted Markdown and every style unchanged when the field gains and loses focus", async () => {
  const field = await mountTask();
  field.value = RICH; field.dispatchEvent(new Event("input", { bubbles: true })); await settle();
  const blurred = presentation(field);
  // The formatted layer is what shows, and the field's own glyphs stay transparent over it.
  expect(blurred.mirror).toContain("md-h1");
  expect(blurred.mirror).toContain("md-code-span");
  expect(getComputedStyle(field.parentElement!.querySelector(".mc-mirror")!).visibility).not.toBe("hidden");
  expect(getComputedStyle(field).color).toBe(CLEAR);

  field.focus(); await settle();
  expect(document.activeElement).toBe(field);
  expect(presentation(field)).toEqual(blurred);

  // Typing while focused keeps it formatted: the layer follows the text, the field stays transparent.
  field.value = RICH + "\n\n**more**"; field.dispatchEvent(new Event("input", { bubbles: true })); await settle();
  expect(field.parentElement!.querySelector(".mc-mirror")!.textContent).toContain("**more**");
  expect([...field.parentElement!.querySelectorAll(".mc-mirror .md-strong:not(.md-mark)")].map(e => e.textContent)).toContain("more");
  expect(getComputedStyle(field).color).toBe(CLEAR);
  expect(getComputedStyle(field.parentElement!.querySelector(".mc-mirror")!).visibility).not.toBe("hidden");
  const typed = presentation(field);

  field.blur(); await settle();
  expect(document.activeElement).not.toBe(field);
  expect(presentation(field)).toEqual(typed);
  // Computing the full CSS cascade for this fixture took over 6 s under CPU contention.
}, 12_000);

it("switches to the field's own glyphs only while an input method composes, never on focus", async () => {
  const field = await mountTask();
  field.value = "**bold**"; field.dispatchEvent(new Event("input", { bubbles: true }));
  field.focus(); await settle();
  const mirror = () => getComputedStyle(field.parentElement!.querySelector(".mc-mirror")!).visibility;
  expect(mirror()).not.toBe("hidden");
  field.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true })); await settle();
  expect(mirror()).toBe("hidden");
  expect(getComputedStyle(field).color).not.toBe(CLEAR);
  field.dispatchEvent(new CompositionEvent("compositionend", { bubbles: true })); await settle();
  expect(mirror()).not.toBe("hidden");
  expect(getComputedStyle(field).color).toBe(CLEAR);
});

it("keeps a very long draft as plain text whether or not the field is focused", async () => {
  const field = await mountTask();
  field.value = "x".repeat(MIRROR_MAX_CHARS + 1); field.dispatchEvent(new Event("input", { bubbles: true })); await settle();
  const before = presentation(field);
  expect(before.attributes).toContain("data-large=");
  expect(getComputedStyle(field).color).not.toBe(CLEAR);
  field.focus(); await settle();
  expect(presentation(field)).toEqual(before);
  field.blur(); await settle();
  expect(presentation(field)).toEqual(before);
});

/** Plain rules of a stylesheet: selector and declarations, comments removed, at-rule wrappers flattened. */
function rules(text: string) {
  const out: { selector: string; body: Map<string, string> }[] = [];
  const clean = text.replace(/\/\*[\s\S]*?\*\//g, "");
  for (const m of clean.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    const body = new Map<string, string>();
    for (const d of m[2].split(";")) { const i = d.indexOf(":"); if (i > 0) body.set(d.slice(0, i).trim(), d.slice(i + 1).trim()); }
    out.push({ selector: m[1].trim().replace(/^@[^{]*$/, ""), body });
  }
  return out;
}

it("has no focus-dependent presentation and no glyph-metric change in the Markdown layer", () => {
  const all = ["workspace.css", "conversation.css", "mockup-styles.css", "phone.css"].filter(n => existsSync(SRC + n)).flatMap(n => rules(css(n)).map(r => ({ ...r, file: n })));
  const fieldRules = all.filter(r => /\.mc-field|\.mc-mirror/.test(r.selector));
  expect(fieldRules.length).toBeGreaterThan(10);
  // Focus is never a condition of the field's text or of its layer (an answer field's focus ring changes only its border colour).
  const presenting = /^(color|-webkit-text-fill-color|visibility|display|font(-[a-z-]+)?|letter-spacing|word-spacing|line-height|padding(-[a-z-]+)?|white-space|border(-(top|right|bottom|left|inline|block))?(-width)?)$/;
  const focusDependent = fieldRules.filter(r => /:focus|data-editing/.test(r.selector) && [...r.body.keys()].some(k => presenting.test(k)));
  expect(focusDependent.map(r => `${r.file}: ${r.selector}`)).toEqual([]);
  // Inside the layer, nothing changes a glyph's advance or a line's box.
  const metric = /^(font(-family|-size|-weight|-style|-stretch|-variant)?|letter-spacing|word-spacing|line-height|text-transform|tab-size|white-space|border(-inline|-left|-right)?(-width)?)$/;
  const inner = fieldRules.filter(r => r.selector.split(",").some(s => /\.mc-mirror\s+[^>]/.test(s) || /\.mc-mirror\s*:is/.test(s)));
  expect(inner.length).toBeGreaterThan(5);
  // Line and box decorations are drawn by absolutely placed ::before/::after boxes, which take no room in the text.
  for (const r of all.filter(r => /\.mc-mirror[^,]*::(before|after)/.test(r.selector))) expect(r.body.get("position") ?? "absolute", r.selector).toBe("absolute");
  const changing = inner.filter(r => !/::(before|after)/.test(r.selector)).flatMap(r => [...r.body.keys()].filter(k => metric.test(k)).map(k => `${r.file}: ${r.selector} { ${k} }`));
  expect(changing).toEqual([]);
  // A box drawn around lines (a quote) may pad its lines only by as much as it pulls them back.
  for (const r of inner) {
    const pad = r.body.get("padding-inline"), margin = r.body.get("margin-inline");
    if (pad || margin) expect(`${r.selector}: ${margin}`).toBe(`${r.selector}: -${pad}`);
    for (const k of ["padding-left", "padding-right", "margin-left", "margin-right", "padding", "margin"]) expect(r.body.has(k), `${r.selector} ${k}`).toBe(false);
  }
});

it("keeps the Edit task description formatted and unchanged on focus, like every other message field", async () => {
  await mountTask({ status: "draft", process: "stopped", executionId: null });
  document.querySelector<HTMLButtonElement>('[aria-label="Task actions"]')!.click(); await settle();
  document.querySelector<HTMLButtonElement>('[data-task-action="edit"]')!.click(); await settle();
  const field = document.querySelector<HTMLTextAreaElement>('dialog[data-dialog="Edit task"] [aria-label="Task description"]')!;
  expect(field).not.toBeNull();
  field.value = RICH; field.dispatchEvent(new Event("input", { bubbles: true })); await settle();
  const blurred = presentation(field);
  expect(blurred.mirror).toContain("md-h1");
  expect(getComputedStyle(field).color).toBe(CLEAR);
  field.focus(); await settle();
  expect(presentation(field)).toEqual(blurred);
  field.blur(); await settle();
  expect(presentation(field)).toEqual(blurred);
}, 20_000);
