import { expect, it, vi } from "vitest";
import { createRoot } from "solid-js";
import { FEATURES } from "@cortex/workspace-domain";
import { createWorkspaceStore } from "../src/store";
import { createRealPort } from "../src/port/real";
import { capabilitiesWire, scriptedTransport, wireTask } from "./support";

/**
 * The machine offers drafts, starts and attachments only through a ready project runtime: with none ready, its
 * capabilities name no operations. A runtime can come up after the window's last machine read (a refused first
 * activation the service retries, recovery after a restart). Its project_state event must then reread the machine,
 * or New task keeps Save draft, Start and Attach disabled for good.
 */
it.each([false, true])("a project runtime that becomes ready on its own renews the machine's offer (refused first activation: %s)", async refused => {
  let activation: object | null = null, ready = false;
  const s = scriptedTransport({
    "service.capabilities": () => ({ methods: ["native.query", "projects.activate", "projects.status"] }),
    "projects.list": () => [{ projectId: "p", displayName: "Project", canonicalRoot: "/p", activation }],
    "projects.status": () => ({ ready, state: ready ? "ready" : "starting" }),
    "capabilities.get": () => ({ ...capabilitiesWire(ready ? ["capabilities.get", "project.snapshot", "history.page", "tasks.create", "tasks.start"] : []), attachments: ready }),
    "native.query": () => ({ protocol: { major: 2, mapping: 2 }, projectId: "p", generation: "generation", version: "2", highWatermark: "3",
      data: { type: "tasks", value: { items: [wireTask()], nextCursor: null, highWatermark: "3" } } }),
    "projects.activate": () => {
      // The service records the activation and announces it before the runtime opens.
      activation = { actorId: "native" };
      s.send({ type: "project_state", projectId: "p" });
      if (refused) throw new Error("refused:project_store:storage_busy: The store is busy.");
      return { projectId: "p" };
    },
  });
  const store = createRoot(dispose => ({ dispose, store: createWorkspaceStore(createRealPort({ transport: s.transport, actorId: "native", registry: true })) }));
  try {
    await vi.waitFor(() => expect(store.store.ready()).toBe(true));
    expect(store.store.can("tasks.create")).toBe(false);
    await store.store.dispatch({ type: "activate_project", projectId: "p" });
    await vi.waitFor(() => expect(store.store.state().projects[0]?.activated).not.toBe(false));
    // The reply has been handled and the machine reread while the runtime was still starting.
    await new Promise(resolve => setTimeout(resolve, 600));
    expect(store.store.can("tasks.create")).toBe(false);
    ready = true;
    s.send({ type: "project_state", projectId: "p" });
    await vi.waitFor(() => {
      expect(store.store.can("tasks.create")).toBe(true);
      expect(store.store.can(FEATURES.attachments)).toBe(true);
    }, { timeout: 5000 });
  } finally { store.dispose(); }
}, 20000);
