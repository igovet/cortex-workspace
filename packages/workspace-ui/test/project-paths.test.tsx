import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { normalizeRoots, relativePath, relativeText, truncatePath } from "../src/project-paths";
import { STEP_PREFIX } from "../src/tool-names";
import { flush, projection, scriptedPort, withTask } from "./support";

const ROOT = "/home/user/Web Projects/app";
const roots = normalizeRoots([ROOT + "/", "/", "", null, ROOT, "/home/user/Web Projects/app/.worktrees/t1"]);

it("normalizes roots: no trailing slash, no filesystem root, no duplicates, longest first", () => {
  expect(roots).toEqual(["/home/user/Web Projects/app/.worktrees/t1", ROOT]);
});

it("shows paths inside the project from the project root and leaves the rest whole", () => {
  expect(relativePath(`${ROOT}/crates/a.rs`, roots)).toBe("crates/a.rs");
  expect(relativePath(ROOT, roots)).toBe(".");
  expect(relativePath(ROOT + "/", roots)).toBe(".");
  expect(relativePath(`${ROOT}/.worktrees/t1/src/x.ts`, roots)).toBe("src/x.ts");
  expect(relativePath(`${ROOT}-other/x.ts`, roots)).toBe(`${ROOT}-other/x.ts`);
  expect(relativePath("/usr/bin/git", roots)).toBe("/usr/bin/git");
  expect(relativePath("src/a.ts", roots)).toBe("src/a.ts");
  expect(relativePath(`${ROOT}/crates/a.rs`, [])).toBe(`${ROOT}/crates/a.rs`);
});

it("rewrites embedded paths in commands and titles on path boundaries only", () => {
  expect(relativeText(`grep -n x ${ROOT}/src/a.rs`, roots)).toBe("grep -n x src/a.rs");
  expect(relativeText(`cd "${ROOT}" && ls`, roots)).toBe(`cd "." && ls`);
  expect(relativeText(`cat ${ROOT}-other/a ${ROOT}/b`, roots)).toBe(`cat ${ROOT}-other/a b`);
  expect(relativeText(`cp /usr/x ${ROOT}/y`, roots)).toBe("cp /usr/x y");
  expect(relativeText(`x${ROOT}/y`, roots)).toBe(`x${ROOT}/y`);
  expect(relativeText(`read ${ROOT}/y:12`, roots)).toBe("read y:12");
  expect(relativeText(`read ${ROOT}/y`, [])).toBe(`read ${ROOT}/y`);
});

it("shortens a very long path from the middle and keeps the file", () => {
  const long = `crates/${"deep/".repeat(40)}file.rs`;
  const shown = truncatePath(long, 60);
  expect(shown.length).toBeLessThanOrEqual(60);
  expect(shown.endsWith("file.rs")).toBe(true);
  expect(truncatePath("crates/a.rs", 60)).toBe("crates/a.rs");
});

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); document.body.innerHTML = ""; localStorage.clear(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
const step = (d: Record<string, string>) => STEP_PREFIX + JSON.stringify(d);

async function rows(repository: string | null, steps: string[]) {
  const state = withTask(emptyWorkspace(), "Rows");
  state.tasks[0].status = "working"; state.tasks[0].process = "live";
  state.machines[0].connection = "connected";
  if (repository !== null) state.projects[0].repository = repository;
  const session = emptySession("t");
  session.timeline = [{ id: "history:a:1", kind: "fold", text: "Used tools", steps }];
  state.sessions = [session];
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  document.querySelector<HTMLButtonElement>(".timeline button.fold")!.click(); await settle();
  return [...document.querySelectorAll<HTMLElement>(".timeline .step-row")]
    .map(r => [...r.querySelectorAll<HTMLElement>(".step-t")].map(e => e.textContent).join(" "));
}

const CALLS = [
  step({ title: "Read", kind: "read", status: "completed", path: `${ROOT}/crates/a.rs` }),
  step({ title: "Edit", kind: "edit", status: "completed", path: `${ROOT}/docs/b.md` }),
  step({ title: "Shell", kind: "execute", status: "completed", command: `grep -n x ${ROOT}/src/c.rs ${ROOT}-other/d.rs /usr/lib/e` }),
  step({ title: "Read", kind: "read", status: "completed", path: "/etc/hosts" }),
];

it("draws tool rows from the project root in the conversation fold", async () => {
  const shown = await rows(ROOT, CALLS);
  expect(shown.some(t => t.includes("crates/a.rs"))).toBe(true);
  expect(shown.some(t => t.includes("docs/b.md"))).toBe(true);
  expect(shown.some(t => t.includes(`grep -n x src/c.rs ${ROOT}-other/d.rs /usr/lib/e`))).toBe(true);
  expect(shown.some(t => t.includes("/etc/hosts"))).toBe(true);
  expect(shown.join("\n")).not.toContain(`${ROOT}/`);
});

it("leaves paths unchanged when the project root is unknown", async () => {
  const shown = await rows("", CALLS);
  expect(shown.some(t => t.includes(`${ROOT}/crates/a.rs`))).toBe(true);
});
