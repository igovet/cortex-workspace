import { createEffect, createMemo, createSignal, createUniqueId, For, on, onCleanup, Show, useContext } from "solid-js";
import { Portal } from "solid-js/web";
import { capabilityOf, effectiveCeiling, effectiveProfile, FEATURES, machineDefaults, machineEffort, profileForNewWork, resolveEffort, routingFor, type CommandReceipt, type Machine, type SprintRunMode, type TaskSettings } from "@cortex/workspace-domain";
import { UI_LOCALE, workingBranchCopy } from "./copy";
import { createAttachments, createDictation, MessageComposer, RouteBar } from "./composer";
import { useWs } from "./ctx";
import { createRequestFeedback, RequestStatus } from "./request-feedback";
import { ProfileMenu } from "./profile-pick";
import { FieldEdit } from "./field-edit";
import { createUnsent, ScreenActive } from "./freshness";
import { Tile } from "./frame";
import { A, I, MenuItem, Pop } from "./kit";
import { sessionOptions } from "./port/real";
import { readStored, writeStored } from "./theme";
import type { Route } from "./router";
import { describeSprintMode, projectsOn, readyStep, sprintTitle } from "./selectors";
import { InitialTaskTitle } from "./task-edit";
import { TaskWorkspaceDock, TaskWorkspacePanel } from "./task-workspace";

/** The route the owner last chose for new work, kept per machine in this browser or app; only an explicit choice is kept. */
type LastRoute = { model: string; effort: string; auto?: NonNullable<TaskSettings["coordinator"]> };
const lastRouteKey = (machine: string) => `cw.new.route.${machine}`;
const isLastRoute = (v: unknown) => typeof v === "object" && v !== null && typeof (v as LastRoute).model === "string" && !!(v as LastRoute).model && typeof (v as LastRoute).effort === "string";
export const lastRoute = (machine: string): LastRoute | undefined => readStored<LastRoute | null>(lastRouteKey(machine), null, isLastRoute) ?? undefined;
export const rememberRoute = (machine: string, settings: TaskSettings) => {
  if (!settings.model) return;
  writeStored(lastRouteKey(machine), { model: settings.model, effort: settings.effort, ...(settings.coordinator ? { auto: settings.coordinator } : {}) });
};
const withoutAuto = (settings: TaskSettings, auto: LastRoute["auto"]): TaskSettings => {
  const { coordinator: _drop, ...rest } = settings;
  return auto ? { ...rest, coordinator: auto } : rest;
};
/** The route id of the first model in the profile's Coordinator models, when the profile lists any. */
function profileCoordinator(machine: Machine, project?: string): string | undefined {
  const first = routingFor(machine, project ?? "").coordinatorModels?.[0];
  return first ? machine.config.catalogue[first.engine].models.find(m => m.id === first.model)?.routeId ?? first.model : undefined;
}

/** A branch-safe name, cut at a word so a long title never ends mid-word. */
function slug(text: string) {
  const full = text.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
  if (full.length <= 32) return full || "task";
  const cut = full.slice(0, 33), end = cut.lastIndexOf("-");
  return end > 0 ? cut.slice(0, end) : full.slice(0, 32);
}
const NAMING_DELAY = 500;
type TitleState = "empty" | "naming" | "named" | "failed";

/** New task or sprint. The description is required; new tasks can also be named before saving. */
export function NewPage(props: { route: Extract<Route, { name: "new" }> }) {
  const ws = useWs();
  const request = createRequestFeedback();
  const [text, setText] = createSignal("");
  const [tried, setTried] = createSignal(false);
  const [saving, setSaving] = createSignal(false);
  const defaults = machineDefaults(ws.machine());
  const [chosen, setCheckout] = createSignal<"worktree" | "main">(defaults.checkout);
  let checkoutPicked = false;
  createEffect(() => { const value = machineDefaults(ws.machine()).checkout; if (!checkoutPicked) setCheckout(value); });
  const chooseCheckout = (value: "worktree" | "main") => { checkoutPicked = true; setCheckout(value); };
  // A folder without Git has no branches: the task works in the folder itself, and nothing offers a branch choice.
  const noGit = () => summary()?.project.hasGit === false;
  const noWorktree = () => noGit() ? ws.t("worktreeNeedsGit") : !ws.can(FEATURES.taskWorktrees) ? ws.t("noTaskWorktrees") : undefined;
  const separate = () => !noWorktree();
  const checkout = () => pickedSprint()?.checkout?.kind
    ?? (branchPickerAvailable()
      ? (existingBranch() || newBranchSelected() ? "worktree" : "main")
      : (separate() ? chosen() : "main"));
  const [runMode, setRunMode] = createSignal<SprintRunMode>("manual");
  // A worktree sprint shares one worktree by default; separate task worktrees support
  // Manual and Automatic. Automatic leaves each completed branch for owner integration.
  const [scope, setScope] = createSignal<"sprint" | "task">("sprint");
  const perTask = () => kind() === "sprint" && checkout() === "worktree" && scope() === "task";
  createEffect(() => { if (perTask() && runMode() === "hybrid") setRunMode("manual"); });
  const [chosenRoute, setSettings] = createSignal<TaskSettings>(defaults.settings);
  let routePicked = false;
  // With no choice per task, this is the machine's own, which may arrive after the page opens.
  const settings = () => ws.can(FEATURES.taskRoute) ? chosenRoute() : machineDefaults(ws.machine()).settings;
  const [sprintId, setSprintId] = createSignal<string | null>(props.route.sprint ?? null);
  // The settings profile: null keeps what is inherited (the sprint's, the project's, else the global default).
  const [profilePick, setProfilePick] = createSignal<string | null>(null);
  const inheritedProfile = () => effectiveProfile(ws.machine().config, { project: summary()?.project, sprint: kind() === "task" ? pickedSprint() : null });
  const withProfile = (): TaskSettings => {
    const profile = profileForNewWork(ws.machine().config, summary()?.project, kind() === "task" ? pickedSprint() : null, profilePick());
    return profile ? { ...settings(), profile } : settings();
  };
  const formId = createUniqueId();
  const targetMenu = `new-target-${formId}`;
  const checkoutGroup = `checkout-${formId}`;
  const [target, setTarget] = createSignal<string | null>(null);
  // Empty selects a generated branch. None follows the project checkout.
  const [chosenBranch, setChosenBranch] = createSignal<string | null>(null);
  const branchPickerAvailable = () => ws.store.mode === "real" && kind() === "task" && !pickedSprint() && ws.can(FEATURES.existingTaskBranch);
  const newBranchSelected = () => branchPickerAvailable() && !noGit() && chosenBranch() === "";
  const existingBranch = () => branchPickerAvailable() && !noGit() && chosenBranch() !== openBranch() ? chosenBranch() ?? "" : "";
  const branchCopy = workingBranchCopy(UI_LOCALE);
  const [otherBranch, setOtherBranch] = createSignal<string | null>(null);
  const [titleState, setTitleState] = createSignal<TitleState>("empty");
  const [renamed, setRenamed] = createSignal<string | null>(null);
  const [manualTitle, setManualTitle] = createSignal("");
  const projects = createMemo(() => projectsOn(ws.store.index(), ws.machine().id).filter(s => s.project.activated !== false));
  const [picked, setPicked] = createSignal<string | null>(props.route.project);
  const summary = () => projects().find(p => p.project.id === picked()) ?? projects().find(p => !p.offline) ?? projects()[0];
  const options = createMemo(() => {
    const project = summary()?.project.id, machine = ws.machine();
    return project && ws.store.mode === "real"
      ? sessionOptions(machine.config, routingFor(machine, project), effectiveCeiling(machine, project).allowedRoutes)
      : ws.store.state().options;
  });
  createEffect(() => {
    const models = options().models.filter(m => !m.unavailable), values = machineDefaults(ws.machine()).settings;
    const remembered = routePicked ? undefined : lastRoute(ws.machine().id);
    const rememberedModel = remembered && models.find(m => m.id === remembered.model);
    setSettings(current => {
      // Start from the last route this machine's owner used, else the profile's configured coordinator. An explicit choice
      // is kept only while the selected project still offers it.
      const preferred: TaskSettings = routePicked ? current : rememberedModel
        ? withoutAuto({ ...values, model: remembered!.model, effort: remembered!.effort }, remembered!.auto) : values;
      // A model nobody configured is not the first one in the list (which may be the heaviest): the profile's first coordinator model comes before it.
      const model = models.find(m => m.id === preferred.model) ?? models.find(m => m.id === profileCoordinator(ws.machine(), summary()?.project.id)) ?? models[0];
      const explicit = routePicked || !!rememberedModel;
      return { ...preferred, model: model?.id ?? "", effort: resolveEffort(explicit ? preferred.effort : "", machineEffort(ws.machine()), model?.efforts) };
    });
  });
  const blocked = () => !summary() ? "Add a project to this machine first" : summary()!.offline ? `${summary()!.machine.name} is offline`
    : pickedSprint()?.checkout?.kind === "worktree" && noWorktree() ? noWorktree()
    : existingBranch() && !localBranches().includes(existingBranch()) ? branchCopy.branchUnavailable
    : existingBranch() && occupiedBranches().has(existingBranch()) ? branchCopy.branchOccupied
    : null;
  const empty = () => !text().trim();
  const draftTitle = () => ws.demo?.title.draft(text()) ?? "";
  const title = () => ws.demo ? renamed() ?? draftTitle() : manualTitle().trim();
  const branch = () => `cw/${slug(title())}`;
  const kind = () => props.route.kind;
  const defaultBranch = () => summary()?.project.defaultBranch ?? "";
  const openBranch = () => {
    const read = repositoryRead();
    return read?.status === "loaded" ? read.openBranch : summary()?.project.openBranch ?? "";
  };
  const repositoryRead = () => projectId() ? ws.store.repositoryRead(projectId()!) : undefined;
  const repo = () => {
    const read = repositoryRead();
    return read?.status === "loaded" ? read.repo : ws.store.state().repos.find(repo => repo.projectId === projectId());
  };
  const localBranches = () => repo()?.branches.map(branch => branch.name) ?? [];
  const occupiedBranches = () => new Set(repo()?.checkouts.filter(checkout => checkout.kind === "worktree").map(checkout => checkout.branch) ?? []);
  const otherWorkingBranches = () => [...new Set([...(existingBranch() ? [existingBranch()] : []), ...localBranches()])]
    .filter(name => name !== openBranch())
    .sort();
  const branches = () => [...new Set([defaultBranch(), openBranch(), pickedSprint()?.targetBranch ?? "", ...localBranches()])].filter(Boolean);
  const inheritedTarget = () => pickedSprint()?.targetBranch ?? defaultBranch();
  const mergeInto = () => target() ?? inheritedTarget();
  // The step the task header will name: a project-folder task on the branch it would merge into is finished in place.
  const step = () => readyStep({ checkout: checkout() === "main" ? { kind: "main", branch: openBranch() } : { kind: "worktree", branch: existingBranch() || branch(), path: "" } }, mergeInto(), summary()?.project.hasGit);
  const sprints = () => summary()?.sprints.filter(s => s.planning === "created") ?? [];
  const pickedSprint = () => sprints().find(s => s.id === sprintId()) ?? null;
  const swap = (next: "task" | "sprint") => ws.go({ ...props.route, kind: next }, { replace: true });
  const mic = createDictation();
  const files = createAttachments();
  createUnsent(() => !empty() || !!manualTitle().trim() || files.files().length > 0);
  let naming: ReturnType<typeof setTimeout> | undefined;
  const generate = () => {
    clearTimeout(naming);
    // The real service names saved descriptions asynchronously; previews are demo-only.
    if (empty() || !ws.demo) { setTitleState("empty"); return; }
    setTitleState("naming");
    naming = setTimeout(() => setTitleState(ws.demo?.title.fails() ? "failed" : "named"), NAMING_DELAY);
  };
  const write = (value: string) => { setText(value); if (renamed() === null) generate(); };
  onCleanup(() => clearTimeout(naming));
  // A memo of the id: every command publishes fresh snapshot objects, and that must not clear what the owner picked.
  const projectId = createMemo(() => summary()?.project.id);
  const shown = useContext(ScreenActive);
  const dock = useContext(TaskWorkspaceDock);
  const hasTaskPanel = () => kind() === "task" && ws.shell.kind === "desktop" && ws.store.mode === "real" && !ws.demo;
  const gitInterest = createMemo(() => ws.store.mode === "real" && shown() && !noGit() ? projectId() : undefined);
  createEffect(on(gitInterest, id => {
    if (id) onCleanup(ws.store.interest(id, "git"));
  }));
  // Only a real switch of project clears them, not the first projection arriving under a deep link.
  createEffect(on(projectId, (_id, previous) => { if (previous === undefined) return; setSprintId(null); setTarget(null); setChosenBranch(null); }, { defer: true }));
  /** The title is kept here until the draft is saved, so Save on it writes nothing to the machine yet. */
  const saveTitle = (title: string): Promise<CommandReceipt> => { clearTimeout(naming); setRenamed(title); setTitleState("named"); return Promise.resolve({ requestId: "new-task-title", ok: true, outcome: "local", message: "" }); };

  const create = async (start: boolean) => {
    setTried(true);
    if (saving() || files.busy()) return;
    const s = summary();
    if (empty() || blocked() || !s) return;
    const prepared = files.prepare(text());
    if (!prepared) return;
    if (routePicked && ws.can(FEATURES.taskRoute)) rememberRoute(ws.machine().id, settings());
    setSaving(true);
    try {
    if (kind() === "sprint") {
      const receipt = await request.run({ type: "create_sprint", projectId: s.project.id, description: prepared.text, attachments: prepared.attachments, runMode: runMode(), checkout: checkout() === "worktree" ? { kind: "worktree", shared: scope() === "sprint" } : { kind: "main" }, settings: withProfile(), targetBranch: target(), taskRoute: "automatic" });
      if (!receipt.ok || !receipt.entityId) return;
      // Route and target are recorded before the planning start.
      ws.go({ name: "sprint", machine: s.machine.id, project: s.project.id, sprint: receipt.entityId, tab: "planning" });
      return;
    }
    const initialTitle = manualTitle().trim();
    const selectedBranch = existingBranch();
    const selectedProjectBranch = branchPickerAvailable() && !noGit() && checkout() === "main" ? openBranch() : "";
    const receipt = await request.run({
      ...(initialTitle ? { draftTitle: initialTitle } : {}),
      type: "create_task", projectId: s.project.id, description: prepared.text, attachments: prepared.attachments, settings: withProfile(), sprintId: pickedSprint()?.id,
      checkout: checkout() === "main"
        ? { kind: "main", ...(selectedProjectBranch ? { existingBranch: selectedProjectBranch } : {}) }
        : { kind: "worktree", branch: selectedBranch || branch(), path: `worktrees/${slug(title())}-${ws.unique()}`, ...(selectedBranch ? { existingBranch: selectedBranch } : {}) },
    });
    if (!receipt.ok || !receipt.entityId) {
      if (receipt.entityId && receipt.outcome === "partial_effect") ws.go({ name: "task", machine: s.machine.id, task: receipt.entityId });
      return;
    }
    const taskId = receipt.entityId;
    // The task exists now: a refused target must not keep the owner on this form, where saving again would make a second task.
    if (target() && ws.can(capabilityOf("set_target"))) { const saved = await ws.run({ type: "set_target", taskId, branch: target() }); if (!saved.ok) { ws.go({ name: "task", machine: s.machine.id, task: taskId }); return; } }
    if (renamed() !== null) { if (ws.can(capabilityOf("rename_task"))) void ws.run({ type: "rename_task", taskId, title: renamed()! }); }
    else if (!initialTitle && ws.can(capabilityOf("generate_title"))) void ws.run({ type: "generate_title", taskId, fail: titleState() === "failed" });
    if (start) {
      const started = await request.run({ type: "start_task", taskId, now: ws.store.clock() });
      if (started.ok || selectedBranch || selectedProjectBranch) { ws.go({ name: "task", machine: s.machine.id, task: taskId }); return; }
    }
    ws.go({ name: "project", machine: s.machine.id, project: s.project.id, view: "board", scope: { kind: "all" } });
    } finally { setSaving(false); }
  };

  let form: HTMLDivElement | undefined;
  /** The whole save, from the first command to the page change, keeps the pressed button loading. */
  const submit = (start: boolean, control?: HTMLElement | null) => { void ws.busy(create(start), control); };
  const plane = () => form?.querySelector<HTMLElement>(".mc-send") ?? null;

  const Target = (p: { hint: string }) => <Show when={mergeInto() && !noGit()}><div class="fld ws-inline">
    <span class="lab">{ws.t("taskWorkspaceMergeInto")}</span>
    <span class="row"><button class="pick" popovertarget={targetMenu} aria-label={`${ws.t("taskWorkspaceMergeInto")} ${mergeInto()}`}><I n="branch" s={14} class="faint" /><span class="trunc">{mergeInto()}</span><I n="chevron-down" s={12} /></button>
      <span class="hint">{p.hint}</span></span>
    <Pop id={targetMenu} class="pop-anchor" align="left" label={ws.t("taskWorkspaceMergeInto")} style={{ width: "280px" }}>
      <div class="mi-h">{ws.t("taskWorkspaceMergeInto")}</div>
      <For each={branches()}>{b => <MenuItem label={b} sub={b === defaultBranch() ? ws.t("taskWorkspaceGitDefault") : undefined} check={b === mergeInto()} onSelect={() => setTarget(b === inheritedTarget() ? null : b)} />}</For>
      <div class="mi-sep"></div>
      <MenuItem label={ws.t("taskWorkspaceOtherBranch")} onSelect={() => setOtherBranch(target() ?? "")} />
    </Pop>
    <Show when={otherBranch() !== null}><span class="row ws-other">
      <input class="inp mono" aria-label={ws.t("taskWorkspaceOtherBranch")} placeholder={ws.t("taskWorkspaceBranchName")} value={otherBranch()!} onInput={e => setOtherBranch(e.currentTarget.value)} ref={el => queueMicrotask(() => el.focus())}
        onKeyDown={e => { if (e.key === "Enter") { e.preventDefault(); if (otherBranch()!.trim()) { setTarget(otherBranch()!.trim()); setOtherBranch(null); } } else if (e.key === "Escape") { e.stopPropagation(); setOtherBranch(null); } }} />
    </span></Show>
  </div></Show>;

  // A colon is not valid in a Git ref, so it can name the detached checkout.
  const projectCheckoutValue = () => openBranch() || ":";
  /** The first choice never reads blank: the open branch once known, a quiet placeholder while the branches are read. */
  const projectFolderLabel = () => {
    if (openBranch()) return `${openBranch()} (${branchCopy.projectFolder})`;
    if (repositoryRead()?.status === "loaded") return branchCopy.detached;
    if (summary()?.project.hasGit === true) return repositoryRead()?.status === "error" ? branchCopy.detached : branchCopy.loadingBranches;
    return ws.t("taskWorkspaceProjectFolder");
  };
  const WorkingBranch = (p: { panel?: boolean }) => <Show when={!noGit()} fallback={<div class="cap muted">{ws.t("worktreeNeedsGit")}</div>}>
    <div class="fld">
      <label class="fld"><span class="lab">{branchCopy.label}</span>
        <select class="inp" aria-label={branchCopy.label} disabled={saving()}
          onChange={event => {
            const value = event.currentTarget.value;
            setChosenBranch(value === projectCheckoutValue() ? null : value);
          }}>
          <option value={projectCheckoutValue()} selected={chosenBranch() === null}>
            {projectFolderLabel()}
          </option>
          <For each={otherWorkingBranches()}>{name => <option value={name} selected={chosenBranch() === name} disabled={occupiedBranches().has(name) || !localBranches().includes(name)}>
            {name}{occupiedBranches().has(name) ? ` (${branchCopy.checkedOut})` : !localBranches().includes(name) ? ` (${branchCopy.unavailable})` : ""}
          </option>}</For>
          <option value="" selected={chosenBranch() === ""}>{branchCopy.newBranch}</option>
        </select>
      </label>
      <Show when={repositoryRead()?.status === "loading"}><span class="hint" role="status">{branchCopy.loading}</span></Show>
      <Show when={repositoryRead()?.status === "error"}><span class="hint">{branchCopy.readFailed} <button class="btn btn-sm" onClick={() => ws.store.retryRepository(projectId()!)}>{branchCopy.retry}</button></span></Show>
      <Show when={existingBranch()}><span class="hint">{branchCopy.separate}</span></Show>
      <Show when={checkout() === "main" && !p.panel}><span class="hint">{ws.t("taskWorkspaceSharedEffect")}</span></Show>
    </div>
  </Show>;
  const Checkout = (p: { panel?: boolean }) => <div class="fld">
    <Show when={!p.panel}><span class="lab">Where it works</span></Show>
    <div class="two" role="radiogroup" aria-label={ws.t("taskWorkspaceFolder")}>
      <label class={`rc${separate() ? "" : " ws-rc-off"}`}><input type="radio" name={checkoutGroup} disabled={!separate()} checked={checkout() === "worktree"} onChange={() => chooseCheckout("worktree")} /><span><span class="t">{kind() === "sprint" ? "Worktree" : ws.t("taskWorkspaceWorktree")}</span><span class="d"><Show when={separate()} fallback={noWorktree()}><Show when={!p.panel} fallback={ws.t("taskWorkspaceCreatedAtStart")}><Show when={existingBranch()} fallback={<>{kind() === "sprint" ? "One branch named after the sprint" : "New task branch"}<Show when={kind() === "task"}> <span class="mono">{ws.demo ? branch() : "cw/…"}</span></Show> from the currently open branch <span class="mono">{openBranch()}</span>. Your open checkout is not touched.</>}><span class="mono">{existingBranch()}</span> in a separate folder.</Show></Show></Show></span></span></label>
      <label class="rc"><input type="radio" name={checkoutGroup} checked={checkout() === "main"} onChange={() => chooseCheckout("main")} /><span><span class="t">{ws.t("taskWorkspaceProjectFolder")}</span><Show when={!p.panel}><span class="d">{kind() === "sprint" ? "All tasks work" : "Works"} in <span class="mono">{summary()?.project.repository ?? "the project"}</span><Show when={openBranch() && !noGit()}> on the open branch <span class="mono">{openBranch()}</span></Show>.</span></Show></span></label>
    </div>
    <Show when={kind() === "sprint" && checkout() === "worktree" && !pickedSprint()}><div class="two" role="radiogroup" aria-label="Worktree scope">
      <label class="rc"><input type="radio" name="worktree-scope" checked={scope() === "sprint"} onChange={() => setScope("sprint")} /><span><span class="t">One worktree for the whole sprint</span><span class="d">Every task works in the same worktree and branch. Finishing a task commits its own files there.</span></span></label>
      <label class="rc"><input type="radio" name="worktree-scope" checked={scope() === "task"} onChange={() => setScope("task")} /><span><span class="t">Separate worktree per task</span><span class="d">Each task gets its own branch and worktree. Manual and Automatic are available; Automatic leaves each finished branch for you to review and merge.</span></span></label>
    </div></Show>
    <Show when={checkout() === "main" && !p.panel}><div class="note-box"><I n="alert" s={14} class="st-warn" /><span>{kind() === "sprint" ? "All tasks edit" : "The task edits"} the same files you have open, and your uncommitted changes count as part of the work. Rules for two tasks writing here at once are not settled yet.</span></div></Show>
  </div>;
  const TaskCheckout = (p: { panel?: boolean }) => <Show when={!pickedSprint()?.checkout}
    fallback={<div class="cap muted">{ws.t("taskWorkspaceFollowsSprint")} {ws.t(checkout() === "worktree" ? "taskWorkspaceWorktree" : "taskWorkspaceProjectFolder")}.<Show when={checkout() === "worktree" && noWorktree()}> {noWorktree()}</Show></div>}>
    <Show when={branchPickerAvailable()} fallback={<Checkout panel={p.panel} />}>
      <WorkingBranch panel={p.panel} />
    </Show>
  </Show>;
  const taskTargetHint = () => {
    if (pickedSprint() || !(existingBranch() || openBranch()) || !mergeInto()) return ws.t("taskWorkspaceTargetHint");
    const gate = ws.t(step() === "Ready to merge" ? "taskWorkspaceGateMerge" : "taskWorkspaceGateFinish");
    return target() ? gate : `${ws.t("taskWorkspaceGitDefault")}. ${gate}`;
  };
  const TaskWorkspace = () => <TaskWorkspacePanel summary={summary()} checkout={checkout()} sharedSprintCheckout={pickedSprint()?.checkout?.shared === true}
    target={mergeInto()} existingBranch={existingBranch()} checkoutControls={<Show when={!noGit()}><TaskCheckout panel /></Show>} targetControls={<Target hint={taskTargetHint()} />} />;
  const docked = () => shown() ? dock() : undefined;

  return <div class="create" data-kind={kind()}><div class="create-in">
    <div class="nt-top" role="group" aria-label="What to create and where">
      <div class="seg tall nt-kind" role="group" aria-label="What to create">
        <button aria-current={kind() === "task" ? "true" : "false"} onClick={() => swap("task")}>Task</button>
        <button aria-current={kind() === "sprint" ? "true" : "false"} {...ws.needs("create_sprint")} onClick={() => { if (!ws.gate("create_sprint")) swap("sprint"); }}>Sprint</button>
      </div>
      <div class="nt-scopes">
        <button class="pick" popovertarget="m-new-project" aria-disabled={summary() ? undefined : "true"} data-why={summary() ? undefined : "No project is open"}>
          <Show when={summary()} fallback="No project"><Tile name={summary()!.project.name} n={Math.max(0, projects().indexOf(summary()!))} /><span class="trunc">{summary()!.project.name}</span></Show><I n="chevron-down" s={12} />
        </button>
        <Show when={kind() === "task" && sprints().length > 0}>
          <button class="pick" popovertarget="m-new-sprint"><I n="layers" s={14} class="faint" /><span class="trunc">{pickedSprint() ? sprintTitle(pickedSprint()!) : "No sprint"}</span><I n="chevron-down" s={12} /></button>
        </Show>
        <Show when={summary()}><ProfileMenu id="m-new-profile" label="Settings profile" config={ws.machine().config} inherited={inheritedProfile()} value={profilePick()} onPick={setProfilePick}
          disabled={ws.gate(kind() === "sprint" ? "create_sprint" : "create_task")} /></Show>
      </div>
      <Show when={ws.store.mode === "demo"}><span class="cap faint">Defaults come from {ws.machine().name}</span></Show>
    </div>
    <Show when={kind() === "task" && sprints().length > 0}>
      <Pop id="m-new-sprint" class="pop-anchor" align="left" label="Sprint" style={{ width: "260px" }}>
        <MenuItem label="No sprint" check={!pickedSprint()} onSelect={() => setSprintId(null)} />
        <For each={sprints()}>{s => <MenuItem icon="layers" label={sprintTitle(s)} check={s.id === sprintId()} onSelect={() => setSprintId(s.id)} />}</For>
      </Pop>
    </Show>
    <Pop id="m-new-project" class="pop-anchor" align="left" label="Project" style={{ width: "260px" }}>
      <div class="mi-h">Project on {ws.machine().name}</div>
      <For each={projects()}>{s => <MenuItem label={s.project.name} sub={s.offline ? "Offline" : undefined} check={s === summary()} onSelect={() => { setPicked(s.project.id); setProfilePick(null); }} />}</For>
    </Pop>

    <Show when={kind() === "task" && !ws.demo && ws.can(FEATURES.initialTaskTitle)}>
      <InitialTaskTitle value={manualTitle()} onInput={setManualTitle} disabled={saving()} />
    </Show>
    {/* The plane saves a draft, or for a sprint starts planning. Saving never starts the task: Start now below is its own explicit choice. */}
    <div ref={form}><MessageComposer label={kind() === "sprint" ? "Describe the sprint" : "Describe the task"} placeholder={kind() === "sprint" ? "Describe the sprint. Tag @files, use /skills, paste images and logs, or attach files." : "Describe the task. Tag @files, use /skills, paste images and logs, or attach files."}
      suggest={projectId() ? { projectId: projectId()!, skills: true } : undefined}
      text={text()} onText={write} files={files} mic={mic} autofocus sendKey="mod-enter" attachOff={saving() ? "Saving…" : undefined}
      route={<RouteBar combined id="new" auto sprint={kind() === "sprint"} options={options()} disabled={ws.can(FEATURES.taskRoute) ? undefined : ws.t("machineRoute")} settings={settings()} onChange={patch => { routePicked = true; setSettings({ ...settings(), ...patch }); }} />}
      send={kind() === "sprint" ? { label: "Start planning", needs: "create_sprint", go: () => submit(false, plane()) } : { label: "Save draft", needs: "create_task", go: () => submit(false, plane()) }} /></div>
    <RequestStatus text={request.text()} />
    <div class="ws-slot"><Show when={tried() && (empty() || blocked())}><div class="err">{blocked() ?? "Describe what needs doing."}</div></Show></div>

    <Show when={kind() === "task"} fallback={<div style={{ display: "grid", gap: "14px" }}>
      <div class="note-box plain"><I n="layers" s={14} /><span>Start planning opens a planning conversation that uses the model you choose here: it reads the description, asks questions and proposes linked tasks. No task runs until you create the tasks and start them.</span></div>
      <div class="fld">
        <span class="lab">How tasks run after planning <span class="faint">You can switch this later</span></span>
        <div class="two">
          <label class="rc"><input type="radio" name="sprint-run" checked={runMode() === "manual"} onChange={() => setRunMode("manual")} /><span><span class="t">Manual</span><span class="d">{describeSprintMode("manual", summary()?.project.hasGit)}</span></span></label>
          <label class={`rc${perTask() ? " ws-rc-off" : ""}`} data-why={perTask() ? ws.t("separateWorktreesManualOnly") : undefined}><input type="radio" name="sprint-run" disabled={perTask()} checked={runMode() === "hybrid"} onChange={() => setRunMode("hybrid")} /><span><span class="t">Hybrid</span><span class="d">{describeSprintMode("hybrid", summary()?.project.hasGit)}</span></span></label>
          <label class="rc"><input type="radio" name="sprint-run" checked={runMode() === "automatic"} onChange={() => setRunMode("automatic")} /><span><span class="t">Automatic</span><span class="d">{describeSprintMode("automatic", summary()?.project.hasGit)}{perTask() ? " Finished task branches wait for your review and merge." : ""}</span></span></label>
        </div>
      </div>
      <Show when={!noGit()}><Checkout /></Show>
      <Target hint="Git default branch for this sprint. Each task can override it." />
    </div>}>
      <div style={{ display: "grid", gap: "14px" }}>
        <Show when={!ws.demo && !ws.can(FEATURES.initialTaskTitle)}><div class="note-box plain">The task gets its title after saving. Until then, its description is shown. Click the title to change it.</div></Show>
        <Show when={ws.demo}><dl class="title-prev">
          <dt>Title</dt>
          <Show when={titleState() === "empty"}><dd><span class="muted">Written from your description. Click the title to change it.</span></dd></Show>
          <Show when={titleState() === "naming"}><dd><span class="shimmer">{draftTitle()}</span> <span class="faint">Naming…</span></dd></Show>
          <Show when={titleState() === "named"}><dd><FieldEdit label="Task title" value={title()} save={saveTitle} closed={{ class: "tt ws-edit", text: saved => saved }} /></dd></Show>
          <Show when={titleState() === "failed"}><dd><FieldEdit label="Task title" value={draftTitle()} save={saveTitle} closed={{ class: "tt muted ws-edit", text: saved => saved }} /></dd><dd class="row"><span class="cap st-warn">Title not generated</span><button class="btn btn-sm" onClick={generate}>Retry</button></dd></Show>
        </dl></Show>
        <Show when={hasTaskPanel()} fallback={<Show when={!noGit()}><TaskCheckout /><Target hint={`Git default branch. The task stops at ${step()} for your confirmation.`} /></Show>}>
          <Show when={docked()} fallback={<div class="task-workspace__inline"><TaskWorkspace /></div>}>{mount =>
            <Portal mount={mount()}><TaskWorkspace /></Portal>}
          </Show>
        </Show>
      </div>
    </Show>

    <Show when={kind() === "task"}>
      <div class="nt-foot" role="group" aria-label="Save or start">
        <p class="nt-foot-hint">{ws.store.mode === "real" ? "Save draft saves the task without starting it." : ws.t("newTaskNote")}</p>
        <div class="nt-foot-actions">
          <button class="btn btn-line btn-lg" {...ws.needs("create_task")} onClick={e => { if (!ws.gate("create_task")) submit(false, e.currentTarget); }}>Save draft</button>
          <button class="btn btn-primary btn-lg" {...ws.needs("start_task")} onClick={e => { if (!ws.gate("start_task")) submit(true, e.currentTarget); }}><I n="play" />Start now</button>
        </div>
      </div>
    </Show>
  </div></div>;
}
