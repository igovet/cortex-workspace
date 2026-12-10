import { render } from "solid-js/web";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, expect, it } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); document.body.innerHTML = ""; });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
async function open(path: string) {
  const state = withTask(emptyWorkspace(), "Work");
  state.machines[0].connection = "connected";
  const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", path);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={s.port} />, root);
  await settle(); s.emit(projection("1", state)); await settle();
}
const css = (file: string) => readFileSync(join("src", file), "utf8");

it("keeps the Archive's right panel like Inbox and Home, so switching between them does not move the page", async () => {
  await open(`/m/${LOCAL_MACHINE_ID}/inbox`);
  const onInbox = document.querySelector(".ws-app")?.getAttribute("data-inspector");
  expect(document.querySelector("#workspace-inspector")).not.toBeNull();
  dispose?.(); document.body.innerHTML = "";
  await open(`/m/${LOCAL_MACHINE_ID}/archive`);
  expect(document.querySelector(".ws-app")?.getAttribute("data-inspector")).toBe(onInbox);
  expect(document.querySelector("#workspace-inspector")).not.toBeNull();
});

it("gives the machine name the room and lets the connection label shrink to its dot first", async () => {
  await open(`/m/${LOCAL_MACHINE_ID}/inbox`);
  const chip = document.querySelector(".titlebar .machine")!;
  expect(chip.querySelector(".machine-connection .machine-connection-text")?.textContent).toBe("Connected");
  const sheet = css("workspace.css");
  expect(sheet).toMatch(/\.titlebar \.tb-side \{ container-type: inline-size; \}/);
  expect(sheet).toMatch(/\.titlebar \.machine > \.trunc \{ flex: 0 1 auto; \}/);
  expect(sheet).toMatch(/@container \(max-width: \d+px\) \{ \.titlebar \.machine \.machine-connection-text \{ position: absolute;/);
});
