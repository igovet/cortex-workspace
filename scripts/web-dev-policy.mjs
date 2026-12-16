// Operation policy of the private web-dev bridge. Kept free of side effects so a test can import it.
export const direct = new Set(["service.status","service.capabilities","projects.list","projects.register","projects.activate","projects.status","projects.rename","projects.remove","native.query","native.board","native.board.snapshot","machine.call","sidebar.read","sidebar.markSeen","directories.search","directories.cancel"]);
const machineReads = new Set(["overview","workflow.describe","config.read","project.config.read","repo.snapshot","task.diff","repo.file","repo.list","repo.skills","workers","product.read","product.board","product.facts"]);
const workspaceReads = new Set(["project.snapshot","tasks.list","tasks.get","executions.get","decisions.list","decisions.get","results.get","reports.read","history.page","events.page","requests.get","tasks.create"]);
// Paid live mode only. Workspace operations the real UI sends to run and steer a task, answer its cards and read it.
const liveWorkspace = new Set(["tasks.create","tasks.edit","tasks.start","decisions.answer","executions.pause","executions.resume","executions.stop","workers.guide","workers.stop","questions.list","questions.resolve","permissions.list","permissions.resolve","results.review","reports.page","history.earlier","history.tail","history.tailCompact","history.pageCompact","history.step","tasks.page","tasks.board","tasks.description","tasks.state","tasks.options","project.status"]);
// Paid live mode only. Direct socket methods (not wrapped in `workspace`) the UI sends to message, pause or stop a worker.
const liveDirect = new Set(["executions.prompt","executions.control","executions.cancel"]);
const liveMachineActions = new Set(["product.task","product.sprint","settings.assistant","product.message","product.comment"]);

// Paid live mode only. `config.action` kinds the Settings UI sends to switch, save and apply profiles and presets. Connection edits,
// engine installs, OpenCode onboarding and anything that handles a token or an allow-list stay refused.
const liveConfigActions = new Set(["profile","project_profile","apply_default_preset","apply_preset_differences","dismiss_preset_review","reset_default_preset","refresh"]);

export function createPolicy(live, lunaOnly = false) {
  function allowed(op, message) {
    if (lunaOnly && op === "machine.call" && ["config.action", "settings.assistant"].includes(message?.op)) return false;
    if (live && op === "machine.call" && liveMachineActions.has(message?.op)) return true;
    if (live && op === "machine.call" && message?.op === "config.action" && liveConfigActions.has(message?.params?.action)) return true;
    if (live && liveDirect.has(op)) return true;
    if (live && op === message?.operation && liveWorkspace.has(op)) return true;
    if (op === "machine.call") return machineReads.has(message?.op) || (message?.op === "product.task" && ["edit","result_text"].includes(message?.params?.action)) || (message?.op === "product.attachment" && ["upload","read"].includes(message?.params?.action)) || (message?.op === "project.paste_file" && ["stage","save","cancel"].includes(message?.params?.action));
    if (direct.has(op)) return true;
    if (op === "tasks.create" && !(typeof message?.payload?.draftTitle === "string" && message.payload.draftTitle.trim())) return false;
    return workspaceReads.has(message?.operation) && op === message.operation;
  }
  // The service socket method an allowed operation is sent as.
  function method(op) { return direct.has(op) || (live && liveDirect.has(op)) ? op : "workspace"; }
  async function dispatch(op, message, rpc) {
    if (!allowed(op, message)) {
      // Only a refusal before dispatch can promise that nothing was sent.
      // The machine client understands its normal structured refusal.
      if (op === "machine.call") return {
        ok: false, code: "unsupported",
        message: "This action is unavailable in Web Dev. Nothing was sent.",
      };
      throw Error("web_dev_operation_refused");
    }
    return rpc(method(op), message);
  }
  return { allowed, method, dispatch };
}
