import { render } from "solid-js/web";
import { afterEach, beforeEach, expect, it } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { answerInputCopy, workingBranchCopy } from "../src/copy";
import { flush, projection, scriptedPort, withTask } from "./support";

// The interface is English on every device. A Russian system locale changes nothing in the chrome; only what people and models
// wrote is shown as written.
const CYRILLIC = /[Ѐ-ӿ]/;
let dispose: (() => void) | undefined;
let language: PropertyDescriptor | undefined;
beforeEach(() => {
  language = Object.getOwnPropertyDescriptor(window.navigator, "language");
  Object.defineProperty(window.navigator, "language", { configurable: true, value: "ru-RU" });
});
afterEach(() => {
  dispose?.(); dispose = undefined; document.body.innerHTML = "";
  if (language) Object.defineProperty(window.navigator, "language", language); else delete (window.navigator as { language?: string }).language;
});
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
async function open(path: string) {
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", path);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle();
  const state = withTask(emptyWorkspace(), "Task");
  state.machines[0].connection = "connected";
  p.emit(projection("1", state)); await settle();
  return root;
}
const chrome = (root: HTMLElement) => [root.textContent ?? "", ...[...root.querySelectorAll("[aria-label],[placeholder],[data-tooltip]")].flatMap(e => [e.getAttribute("aria-label"), e.getAttribute("placeholder"), e.getAttribute("data-tooltip")])].filter(Boolean).join("\n");

it("copy tables hold no Russian, whatever the device locale", () => {
  for (const locale of ["en-US", "ru-RU", "ru"]) {
    expect(JSON.stringify(workingBranchCopy(locale))).not.toMatch(CYRILLIC);
    expect(JSON.stringify(answerInputCopy(locale))).not.toMatch(CYRILLIC);
  }
  expect(workingBranchCopy("ru-RU").label).toBe("Working branch");
});

it("renders New task and a task page in English under a Russian system locale", async () => {
  expect(navigator.language).toBe("ru-RU");
  const newTask = await open(`/m/${LOCAL_MACHINE_ID}/new`);
  expect(chrome(newTask)).not.toMatch(CYRILLIC);
  expect(newTask.querySelector(".nt-foot")?.textContent).toContain("Save draft");
  dispose?.(); document.body.innerHTML = "";
  const task = await open(`/m/${LOCAL_MACHINE_ID}/t/t`);
  expect(chrome(task)).not.toMatch(CYRILLIC);
});
