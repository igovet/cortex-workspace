import { render } from "solid-js/web";
import { createRoot } from "solid-js";
import { afterEach, expect, it, vi } from "vitest";
import { Workspace } from "../src";
import { createRealPort } from "../src/port/real";
import { createWorkspaceStore } from "../src/store";
import { bigService } from "./big-feed-data";

import { appendFileSync } from "node:fs";
const note = (...a: unknown[]) => appendFileSync(process.env.BIG_FEED_LOG ?? "/dev/null", a.map(x => typeof x === "string" ? x : JSON.stringify(x)).join(" ") + "\n");
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });

it("opens the big task through the real port", async () => {
  const svc = bigService({ turns: 40 });
  const store = createRoot(d => { dispose = d; return createWorkspaceStore(createRealPort({ transport: svc.s.transport, actorId: "owner", registry: true })); });
  await vi.waitFor(() => expect(store.state().sessions.find(x => x.taskId === "task-1")?.timeline.length).toBeGreaterThan(2), { timeout: 3000 });
}, 20000);

// Measurement, not a gate: JS cost of the big task in jsdom (no layout), printed.
it.skipIf(!process.env.BIG_FEED_PROFILE)("profile: open and live updates", async () => {
  const svc = bigService({ turns: Number(process.env.BIG_FEED_TURNS ?? 130) });
  history.replaceState(null, "", svc.route);
  const root = document.createElement("div"); document.body.append(root);
  const t0 = performance.now();
  dispose = render(() => <Workspace port={createRealPort({ transport: svc.s.transport, actorId: "owner", registry: true, streamFactsMs: 40, firstWindow: process.env.BIG_FEED_HELD ? () => Number(process.env.BIG_FEED_HELD) : undefined })} />, root);
  await vi.waitFor(() => expect(root.querySelector(".timeline .ai")).toBeTruthy(), { timeout: 20000 });
  note("open ms", Math.round(performance.now() - t0), "nodes", root.querySelectorAll("*").length, "rows read", svc.bytes);
  await new Promise(r => setTimeout(r, 1500));
  const times: number[] = [];
  for (let i = 0; i < 30; i++) {
    const t = performance.now();
    svc.live();
    // The update is done when the page has read and drawn the new row: wait for the macrotask queue to drain.
    await new Promise(r => setTimeout(r, 0));
    await vi.waitFor(() => expect(root.querySelectorAll(".timeline *").length).toBeGreaterThan(0));
    await new Promise(r => setTimeout(r, 120));
    times.push(performance.now() - t - 120);
  }
  times.sort((a, b) => a - b);
  note("live update ms p50", Math.round(times[15]), "max", Math.round(times[29]), "reads", svc.bytes);
}, 120000);
