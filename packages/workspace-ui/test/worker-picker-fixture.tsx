import "./fixture-storage";
import { render } from "solid-js/web";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID, type Worker } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import type { PhoneFrame } from "../src/ctx";
import "../src/mockup-styles.css";
import "../src/workspace.css";
import { projection, scriptedPort, withTask } from "./support";

const q = new URLSearchParams(location.search);
const phone: PhoneFrame = { kind: "phone", machine: () => ({ name: "Local", state: "connected", path: "direct", lastConnectedAt: null }),
  openMachines() {}, openSettings() {}, retry() {}, attach() {} };
const count = q.get("count") === "35" ? 35 : 36;
const report = "r_123456789abc";
const reportTitle = "Eligibility quiz implementation and verification";
const state = withTask(emptyWorkspace(), "Update the eligibility quiz");
state.machines[0].connection = "connected";
Object.assign(state.tasks[0], { status: "working", process: "live", executionId: "e", description: "Update the employee-size choices and check the new Other-country path." });
const session = emptySession("t");
session.timeline = [{ id: "request", kind: "cortex", text: "The employee-size options have been updated. I’m checking what remains in the quiz and whether the site test can run." }];
state.sessions = [session];
const base: Worker = { id: "", taskId: "t", executionId: "e", role: "implementer", roleLabel: "Backend + Frontend developer", status: "completed", lane: "execution",
  goal: "Complete the eligibility questionnaire.", now: null, waitsFor: null, scope: [], route: { model: "gpt-6.1-terra", effort: "high" },
  attempt: null, elapsedMs: 115000, runningSince: null, context: null, usage: null, result: null, activity: [] };
const check = { name: "Site tests", outcome: "not_run" as const, source: "worker" as const, detail: "The npm process could not start." };
const subjects = ["Employee-size choices", "Country selection", "Question four", "Legacy responses", "Form validation", "Client documentation"];
const stages = ["Review", "Implement", "Test", "Document", "Check", "Verify"];
state.workers = Array.from({ length: count }, (_, n): Worker => {
  const subject = subjects[n % subjects.length], stage = stages[Math.floor(n / subjects.length)];
  return { ...base, id: "w" + n, roleLabel: n % 3 === 0 ? "Code reviewer" : n % 3 === 1 ? "Frontend developer" : "Test engineer",
    goal: stage + " " + subject.toLowerCase(), result: { summary: subject + " checked for " + stage.toLowerCase() + ".", checks: [] } };
});
state.workers.splice(0, 4,
  { ...base, id: "w0", status: "failed", blockerKind: "tool_unavailable", result: { objectiveStatus: "partial", outcome: "failed", reportId: report,
    summary: "Updated the employee-size choices. The remaining quiz changes could not be verified.", remaining: ["Complete the Other-country path and test question four."],
    blockerDetail: "The site test could not start. npm returned a spawn error on both attempts.", checks: [check, { name: "Docker containers", outcome: "passed", source: "worker", detail: "No unexpected containers." }],
    edits: [{ path: "site/src/lib/check-form.ts", add: 1, del: 1 }] } },
  { ...base, id: "w1", status: "failed", blockerKind: "tool_unavailable", result: { outcome: "failed", summary: "Could not run the site checks.", blockerDetail: "The site test needs a browser executable.", checks: [check] } },
  { ...base, id: "w2", status: "cancelled", endedReason: "stopped_by_coordinator", stopReason: "The revised plan moved the mobile checks to a separate assignment." },
  { ...base, id: "w3", roleLabel: "Code reviewer", result: { summary: "Verified the employee-size labels, including the saved answers from earlier releases.", checks: [{ name: "Saved-answer compatibility", outcome: "passed", source: "worker", detail: "Existing answers matched all four stored values." }] } });
const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
p.port.readReport = async () => ({ reportId: report, title: reportTitle, markdown: "## Site test\nThe site test could not start.", sha256: "", totalCharacters: 42, nextCursor: null, partial: false });
localStorage.setItem("cw.theme", q.get("theme") === "dark" ? "dark" : "light");
history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t/workers`);
render(() => <Workspace port={p.port} shell={q.has("phone") ? phone : undefined} />, document.getElementById("root")!);
p.emit(projection("1", state));
