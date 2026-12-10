import { render } from "solid-js/web";
import { emptyWorkspace, LOCAL_MACHINE_ID, type Task } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { draftTask, projection, scriptedPort, withTask } from "./support";
import "../src/fonts.css";
import "../src/mockup-styles.css";
import "../src/workspace.css";
import "../src/layout.css";

/** Scripted sidebar for the rendered status-mark and pointer check: no service, engine or worker runs. */
const state = withTask(emptyWorkspace(), "unused");
state.machines[0].connection = "connected";
const task = (id: string, title: string, patch: Partial<Task>): Task =>
  ({ ...draftTask(), id, title, status: "working", process: "live", executionId: "e-" + id, ...patch });
state.tasks = [
  task("exec", "Executing task", { observedPhase: "execution" }),
  task("verify", "Verifying task", { observedPhase: "verification" }),
  // A genuine wait of a working task: its next step waits for another task's files.
  task("wait", "Waiting task", { observedPhase: "execution", warnings: ["waiting_for_files"], issue: "Waiting for another task to release files" }),
  task("ask", "Asking task", { status: "needs_you", issue: "question: Which colour?" }),
  task("fail", "Failed task", { status: "failed", process: "stopped" }),
];
const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/exec`);
render(() => <Workspace port={s.port} />, document.getElementById("root")!);
// Like the rendered tests, publish the projection after the workspace has started reading its port.
const settle = async () => { for (let i = 0; i < 8; i++) await new Promise(ok => setTimeout(ok, 0)); };
void settle().then(() => { s.emit(projection("1", state)); return settle(); }).then(() => { (window as unknown as { sidebarFixture: boolean }).sidebarFixture = true; });
