import { render } from "solid-js/web";
import { afterEach, expect, it, vi } from "vitest";
import { emptyWorkspace, type FileDiff, type WorkspacePort } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); document.body.replaceChildren(); document.head.querySelectorAll("style").forEach(e => e.remove()); sessionStorage.clear(); localStorage.clear(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };

it("loads only the selected summaries from a large Changes list, including a deletion in both layouts", async () => {
  const state = withTask(emptyWorkspace(), "Review a large change");
  state.machines[0].connection = "connected";
  state.tasks[0].status = "working";
  const files: FileDiff[] = Array.from({length: 68}, (_, i) => ({
    path: `src/file-${i}.ts`, status: i === 67 ? "D" : "M", add: i === 67 ? 0 : 1, del: 1, hunks: [],
  }));
  state.reviews = [{ taskId: "t", sha: "", source: "checkout", files, scopes: [], comments: [] }];
  const p = scriptedPort();
  let resolveFirst!: (reply: {file: FileDiff}) => void;
  const read = vi.fn<NonNullable<WorkspacePort["readTaskFileDiff"]>>(async (_project, _task, path) => {
    if (path === files[0].path) return new Promise(resolve => { resolveFirst = resolve; });
    if (path === files[66].path) return { reason: "Binary file" };
    const file = files.find(f => f.path === path)!;
    return { file: {...file, hunks: [{header: "@@ -1 +0,0 @@", staged: false,
      lines: [{ kind: "del", old: 1, new: null, text: "export const removed = true;" }]}]} };
  });
  p.port.readTaskFileDiff = read;
  // The page's stylesheet makes the list its own scroller, which is what windows its rows.
  document.head.append(Object.assign(document.createElement("style"), { textContent: ".flist { overflow-y: scroll; }" }));
  history.replaceState(null, "", "/m/local/t/t/changes");
  dispose = render(() => <Workspace port={p.port} />, document.body);
  await settle(); p.emit(projection("1", state)); await settle();
  // The list draws only the rows near its view: scroll to a row, as the owner does, before using it.
  const scrollTo = async (index: number) => {
    const list = document.querySelector<HTMLElement>(".flist")!, box = list.querySelector<HTMLElement>(".vwin")!;
    box.getBoundingClientRect = () => ({ top: -list.scrollTop, bottom: 0, left: 0, right: 0, width: 0, height: 0, x: 0, y: 0, toJSON() {} });
    list.scrollTop = index * 28;
    list.dispatchEvent(new Event("scroll"));
    await new Promise(resolve => setTimeout(resolve, 60));
    await settle();
  };
  const pick = async (index: number) => { await scrollTo(index); [...document.querySelectorAll<HTMLButtonElement>(".flist .fitem")].find(b => b.textContent?.includes(files[index].path))!.click(); };
  expect(document.querySelector(".chg-tools")?.textContent).toContain("Current checkout");
  expect(read.mock.calls).toEqual([["p", "t", files[0].path]]);
  expect(document.getElementById("diff-" + files[0].path)?.textContent).toContain("Loading file diff");
  await pick(67); await settle();
  const last = document.getElementById("diff-" + files[67].path)!;
  expect(last.querySelector(".dl.del .c")?.textContent).toBe("export const removed = true;");
  const split = [...document.querySelectorAll("button")].find(b => b.textContent === "Split")!;
  split.click(); await settle();
  expect(last.querySelector(".sl.del .c")?.textContent).toBe("export const removed = true;");
  resolveFirst({file: files[0]}); await settle();
  expect(last.querySelector(".sl.del")).toBeTruthy();
  await pick(66); await settle();
  expect(document.getElementById("diff-" + files[66].path)?.textContent).toContain("Binary file");
  expect(read.mock.calls.map(args => args[2])).toEqual([files[0].path, files[67].path, files[66].path]);
});
