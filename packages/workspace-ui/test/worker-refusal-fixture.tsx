// Isolated browser fixture with the production conversation projection and UI.
import { render } from "solid-js/web";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { conversationOf } from "../src/port/history";
import { projection, scriptedPort, withTask } from "./support";
import "../src/fonts.css";
import "../src/mockup-styles.css";
import "../src/workspace.css";
import "../src/layout.css";

const state = withTask(emptyWorkspace(), "Worker refusal fixture");
state.machines[0].connection = "connected";
state.tasks[0].status = "working";
state.tasks[0].process = "live";
state.tasks[0].executionId = "e";

const notice = "Codex displayed a safety warning. Cortex stopped automatic attempts for this step; the provider's reason was not confirmed.";
const session = emptySession("t");
session.timeline = conversationOf([
  { historyId: "before", sequence: "1", revision: "1", kind: "assistant", text: "Checking already recorded evidence." },
  { historyId: "notice", sequence: "2", revision: "1", kind: "system", reason: "worker_refusal", text: notice },
  { historyId: "after", sequence: "3", revision: "1", kind: "assistant", text: "Independent work can continue." },
], { description: state.tasks[0].description, answers: [] }).map(row => row.entry);
state.sessions = [session];

const port = scriptedPort({ capabilities: { everything: true, operations: [] } });
history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
render(() => <Workspace port={port.port} />, document.getElementById("root")!);
setTimeout(() => port.emit(projection("1", state)), 0);
