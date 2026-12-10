import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, it } from "vitest";

const src = (name: string) => readFileSync(join(__dirname, "..", "src", name), "utf8");

it("lays the new task form out in its own classes: kind switch and pickers stack on a narrow page, the footer has Save draft and Start now", () => {
  const tsx = src("newtask.tsx"), css = src("forms.css");
  expect(tsx).toContain('class="nt-top"');
  expect(tsx).toContain('class="nt-scopes"');
  expect(tsx).toContain('class="nt-foot"');
  expect(tsx).toMatch(/Save draft<\/button>/);
  expect(tsx).toMatch(/Start now<\/button>/);
  expect(css).toMatch(/@container page \(max-width: 560px\) \{ \.nt-top \{ flex-direction: column/);
  expect(css).toMatch(/\.nt-foot-actions \{ display: grid; grid-template-columns: 1fr 1fr; \}/);
  expect(css).toMatch(/\.ws-request-status:empty \{ min-height: 0; height: 0;/);
});

it("takes control heights from one scale: 32 px on a desktop, 44 px in the phone shell", () => {
  const css = src("forms.css");
  expect(css).toMatch(/:root \{ --form-h: 32px;/);
  expect(css).toMatch(/html\[data-shell="phone"\] \{ --form-h: 44px;/);
});

it("never lets a device locale put another language into the English interface", () => {
  expect(src("newtask.tsx")).toContain("workingBranchCopy(UI_LOCALE)");
  expect(src("newtask.tsx")).not.toContain("navigator.language");
  expect(src("composer.tsx")).not.toContain("navigator.language");
});

it("draws no ghost box between the capsule and the card, and keeps the counters' separator when a phone sheet sits between", () => {
  const css = src("composer-status.css");
  // A closed objective sheet inside the capsule must not be displayed by its own display rule.
  expect(css).toMatch(/\.mc-status-pop:not\(:popover-open\) \{ display: none; \}/);
  expect(css).toMatch(/\.mc-status-lead ~ \.mc-status-counters::before/);
});

it("lets the New task footer scroll when the keyboard shortens the window, and stacks Merge into on a narrow page", () => {
  const css = src("forms.css");
  expect(css).toMatch(/@media \(max-height: 640px\) \{ \.nt-foot \{ position: static; \} \}/);
  expect(css).toMatch(/\.create-in \.fld\.ws-inline \{ grid-template-columns: minmax\(0, 1fr\)/);
});
