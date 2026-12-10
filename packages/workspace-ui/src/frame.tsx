import { viewTransition } from "./view-transition";
import { SprintBar } from "./board";
import { PanelWidthGrip } from "./panel-width-grip";
import { TaskBranch, taskBranch } from "./task-branch";
import { createEffect, createMemo, For, Index, Match, Show, Switch, type JSX } from "solid-js";
import { CopyObjectId, type ObjectId } from "./object-id";
import { LiveTerminal } from "./terminal";
import { FEATURES, sprintCloseBlockers, type Sprint } from "@cortex/workspace-domain";
import { ArchiveFacts, DeleteArchive } from "./archive";
import { rowContextMenu, taskContextMenu, TaskMenuButton } from "./task-menu-trigger";
import { useWs, type PhoneFrame, type WindowChrome } from "./ctx";
import type { CopyKey } from "./copy";
import { machineLine, machineRefusal } from "./phone-words";
import { Confirmed } from "./freshness";
import { CodePanel } from "./code";
import { GitPanel } from "./git";
import { A, BeforeLinkNavigation, closePop, FactLine, I, Keyed, LazyDetails, MenuItem, navigateMenu, OverviewShown, Pop, useWantOverview } from "./kit";
import { revealCutIn, Strip } from "./layout";
import { SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN } from "./prefs";
import { APP_SECTIONS, MACHINE_SECTIONS, ORCHESTRATION_LABELS, ORCHESTRATION_SECTIONS, orchestrationSection, type OrchestrationSection, type Route, type SettingsSection } from "./router";
import { defaultCheckout, repoOf, taskCheckout, unavailableCheckout } from "./review-model";
import { asOf, awaitsOwner, humanStatus, checkCounts, clock, dayClock, engineLimits, limitsText, newestObserved, usageLines, usedOf, homeView, inboxItems, planningNeedsOwner, projectsOn, rowIcon, sameBranch, hasSideRows, sideRows, sideWord, sprintModeLabel, sprintRoute, sprintTitle, sprintView, activeTasks, type EngineLimit, type LimitWindow, type ProjectSummary, type SideRow, type TaskView, limitStatusText, activeProject } from "./selectors";
import { sessionModel, workerLabel, workerState } from "./session-model";
import { same } from "./stable";
import { SprintActions, SprintCrumb } from "./sprint";
import { BranchChip, TaskActions, TaskTitle, taskTitle, taskWhyId } from "./task-chrome";
import { BandActions, ProjectCommit, ProjectMenuDetails } from "./git-actions";
import { progressLine } from "./session";
import { taskAt, TaskWorkToggle, SprintWorkToggle, useWorkAreas } from "./work-dock";
import { Skeleton, unreachable } from "./skeleton";
import "./sidebar-e.css";

const tile = (name: string, n: number) => ({ letter: name[0]?.toUpperCase() ?? "?", cls: `t${(n % 9) + 1}` });
const project = (machine: string, id: string): Route => ({ name: "project", machine, project: id, view: "board", scope: { kind: "all" } });

/** The route's project, on the machine in view. */
function useRouteContext() {
  const ws = useWs();
  const view = createMemo(() => {
    const r = ws.router.route();
    // A sprint's planning task has no title band of its own (no task, Git or commit actions): its address opens its sprint.
    if (r.name !== "task" || ws.store.state().sprints.some(s => s.planningTaskId === r.task)) return null;
    return ws.store.index().byId.get(r.task) ?? null;
  });
  const summary = createMemo(() => {
    const r = ws.router.route();
    const id = r.name === "project" || r.name === "sprint" ? r.project : view()?.project.id;
    return id ? ws.store.index().summaries.get(id) ?? null : null;
  });
  const sprint = createMemo(() => { const r = ws.router.route(); return r.name === "sprint" ? ws.store.state().sprints.find(s => s.id === r.sprint) ?? null : null; });
  const object = createMemo<ObjectId | null>(() => {
    const r = ws.router.route();
    if (r.name === "task" && view()?.machine.id === r.machine) return { kind: "task", id: view()!.task.id };
    if ((r.name !== "project" && r.name !== "sprint") || summary()?.machine.id !== r.machine) return null;
    if (r.name === "project") {
      if (r.scope.kind !== "sprint") return { kind: "project", id: summary()!.project.id };
      const id = r.scope.id;
      const scoped = ws.store.state().sprints.find(s => s.id === id && s.projectId === r.project);
      return scoped ? { kind: "sprint", id: scoped.id } : null;
    }
    if (r.name === "sprint" && sprint()?.projectId === r.project) return { kind: "sprint", id: sprint()!.id };
    return null;
  }, null, { equals: (a, b) => a?.kind === b?.kind && a?.id === b?.id });
  return { view, summary, sprint, object };
}

export const Tile = (props: { name: string; n: number }) => <span class={`mono-tile ${tile(props.name, props.n).cls}`}>{tile(props.name, props.n).letter}</span>;

function Facts() {
  const ws = useWs();
  const home = createMemo(() => homeView(ws.store.index(), ws.machine().id));
  const offline = () => ws.machine().connection !== "connected";
  const known = () => offline() ? " last known" : "";
  return <div class="row sec muted tb-facts" style={{ gap: "14px", "margin-left": "10px" }}>
    <Show when={home().projects.length > 0}><span class="tb-fact-p">{home().projects.length} project{home().projects.length === 1 ? "" : "s"}</span></Show>
    <span class="tb-fact-w">{home().working.length} working{known()}</span>
    <span class={`tb-fact-n${home().attention.length ? " st-warn" : ""}`}>{home().attention.length} need{home().attention.length === 1 ? "s" : ""} you{known()}</span>
    <span class="tb-fact-t faint">{ws.store.mode === "demo" ? (offline() ? `Offline, last confirmed ${clock(ws.machine().lastConfirmedAt)}` : `as of ${clock(ws.store.now)}`) : ""}</span>
  </div>;
}

/** The band moves the window from anywhere that is not a control. Moving a few pixels starts the drag, so a double click stays a double click. */
const BAND_CONTROLS = "a, button, input, textarea, select, label, summary, [popover], [role='button'], [role='separator'], [contenteditable='true']";
const DRAG_SLOP = 3;
export function bandHandlers(chrome: WindowChrome | undefined) {
  if (!chrome) return {};
  const free = (e: MouseEvent) => e.button === 0 && !(e.target as Element).closest(BAND_CONTROLS);
  return {
    onMouseDown(down: MouseEvent) {
      if (!free(down)) return;
      const stop = () => { document.removeEventListener("mousemove", move); document.removeEventListener("mouseup", stop); };
      const move = (e: MouseEvent) => {
        if (e.buttons !== 1) return stop();
        if (Math.hypot(e.clientX - down.clientX, e.clientY - down.clientY) < DRAG_SLOP) return;
        stop();
        chrome.startDragging();
      };
      document.addEventListener("mousemove", move);
      document.addEventListener("mouseup", stop);
    },
    onDblClick(e: MouseEvent) { if (free(e)) chrome.toggleMaximize(); },
  };
}

export function WindowControls() {
  const ws = useWs();
  return <Show when={ws.chrome} fallback={<Show when={ws.store.mode === "demo"}><div class="win" aria-hidden="true">
    <button tabindex="-1"><I n="minus" s={14} /></button>
    <button tabindex="-1"><I n="square" s={14} /></button>
    <button tabindex="-1"><I n="x" s={14} /></button>
  </div></Show>}>{chrome => <div class="win" role="group" aria-label="Window">
    <button aria-label="Minimize" onClick={() => chrome().minimize()}><I n="minus" s={14} /></button>
    <button aria-label={chrome().maximized() ? "Restore" : "Maximize"} onClick={() => chrome().toggleMaximize()}><I n={chrome().maximized() ? "copy" : "square"} s={14} /></button>
    <button aria-label="Close window" onClick={() => chrome().close()}><I n="x" s={14} /></button>
  </div>}</Show>;
}

export function TitleBar(props: { drawerOpen?: boolean }) {
  const ws = useWs();
  const ctx = useRouteContext();
  const route = () => ws.router.route();
  const taskRoute = () => { const r = route(); return r.name === "task" && ctx.view() ? r : undefined; };
  const workAreas = useWorkAreas();
  const showTaskChanges = () => workAreas().some(a => a.id === "changes");
  const changedFiles = () => { const r = taskRoute(); return r ? sessionModel(ws.store.index(), r.task)?.session.changes?.files : undefined; };
  const checkoutFiles = () => {
    const view = ctx.view();
    return view ? taskCheckout(ws.store.state(), view.task)?.files.length : undefined;
  };
  const changeCount = () => changedFiles() ?? checkoutFiles();
  const changesLabel = () => {
    const count = changeCount();
    if (count === undefined) return "Changes";
    const files = count === 1 ? "file" : "files";
    return changedFiles() === undefined ? `Changes, ${count} uncommitted ${files}` : `Changes, ${count} ${files}`;
  };
  const crumb = (): string => {
    const r = route();
    return r.name === "home" ? "Home" : r.name === "board" ? "Board" : r.name === "inbox" ? "Inbox" : r.name === "archive" ? "Archive" : r.name === "new" ? (r.kind === "sprint" ? "New sprint" : "New task") : r.name === "settings" ? "Settings" : r.name === "notfound" ? "Not found" : "";
  };
  const areaName = () => { const r = route(); return r.name !== "project" ? null : r.view === "code" ? "Code" : r.view === "git" || r.view === "worktrees" ? "Git" : null; };
  // The window title names the view, so a tab or taskbar entry says where the owner is.
  const VIEW_NAME: Record<string, string> = { board: "Board", list: "List", code: "Code", git: "Git", worktrees: "Worktrees", knowledge: "Knowledge and skills", settings: "Settings" };
  createEffect(() => {
    if (typeof document === "undefined") return;
    const r = route(), name = ctx.summary()?.project.name;
    const part = r.name === "project" ? VIEW_NAME[r.view ?? "board"] : crumb();
    (document.head.querySelector("title") ?? document.head.appendChild(document.createElement("title"))).textContent = [part, r.name === "project" ? name : ""].filter(Boolean).join(" · ");
  });
  const connection = () => ws.machine().connection === "connected" ? { text: "Connected", tone: "st-ok" } : { text: "Offline", tone: "st-idle" };
  return <header ref={revealCutIn} class="titlebar" inert={props.drawerOpen === true} {...bandHandlers(ws.chrome)}>
    <button data-tooltip="Sidebar · Ctrl+B" class="ib panel-t tb-toggle" aria-label="Sidebar" aria-pressed={props.drawerOpen === undefined ? ws.panels.sidebarShown() : undefined} aria-expanded={props.drawerOpen} onClick={() => ws.panels.toggleSidebar()}><I n="panel-left" /></button>
    <div class="tb-side">
      <button class="machine" popovertarget="m-machine">
        <I n={ws.machine().kind === "local" ? "monitor" : "server"} /><span class="trunc">{ws.machine().name}</span>
        <span data-tooltip={connection().text === "Connected" ? "Connected to this machine" : "This machine is not reachable; actions are unavailable"} class={`machine-connection st ${connection().tone}`}><span class="machine-connection-text">{connection().text}</span></span><I n="chevrons-v" s={14} class="faint" />
      </button>
    </div>
    <div class="tb-main">
      <button data-tooltip="" class="ib" classList={{ "tb-nav-off": !ws.router.canBack() }} aria-label="Back" disabled={!ws.router.canBack()} onClick={() => { if (ws.router.canBack()) ws.router.back(); }}><I n="back" /></button>
      <button data-tooltip="" class="ib" classList={{ "tb-nav-off": !ws.router.canForward() }} aria-label="Forward" disabled={!ws.router.canForward()} onClick={() => { if (ws.router.canForward()) ws.router.forward(); }}><I n="forward" /></button>
      <div class="crumbs">
        <Switch fallback={<span class="cur">{crumb()}</span>}>
          <Match when={route().name === "project" && ctx.summary()}>{s => <>
            <Show when={areaName()} fallback={<span class="cur">{s().project.name}</span>}><A to={project(s().machine.id, s().project.id)}>{s().project.name}</A><span class="sep">/</span><span class="cur">{areaName()}</span></Show>
          </>}</Match>
          <Match when={ctx.view()}>{v => <>
            <A to={project(v().machine.id, v().project.id)}>{v().project.name}</A><span class="sep">/</span>
            <TaskTitle view={v()} />
          </>}</Match>
          <Match when={ctx.sprint() && ctx.summary()}>{s => <>
            <A to={project(s().machine.id, s().project.id)}>{s().project.name}</A><span class="sep">/</span>
            <SprintCrumb sprint={ctx.sprint()!} />
          </>}</Match>
        </Switch>
      </div>

      <Show when={ctx.view()}>{v => <BranchChip view={v()} />}</Show>
      <Show when={route().name === "home"}><Facts /></Show>
      <Show when={route().name === "archive"}><ArchiveFacts /></Show>
      <span class="grow"></span>
      <div class="tb-actions">
        <Show when={ctx.view()?.project.hasGit !== false && showTaskChanges() && taskRoute()}>{r => <A class="task-changes-toggle" to={taskAt(r(), "changes")}
          aria-label={changesLabel()} data-tooltip={changesLabel()}>
          <svg aria-hidden="true" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M4 1.8h5.3l3.2 3.2v8.7a.5.5 0 0 1-.5.5H4a.5.5 0 0 1-.5-.5V2.3a.5.5 0 0 1 .5-.5z"/><path d="M9.2 1.8v3.3h3.3M8 6.3v3.4M6.3 8h3.4M6.3 11.6h3.4"/></svg><Show when={changeCount() !== undefined}><b>{changeCount()}</b></Show>
        </A>}</Show>
        <Show when={ctx.view()} fallback={<Show when={ctx.sprint()} fallback={<Show when={route().name === "archive"} fallback={<>
          <Show when={areaName() === "Code"}><button class="btn btn-line" onClick={() => ws.setCodeLeft("search")}><I n="search" s={14} />Search</button></Show>
          <Show when={route().name !== "new" && route().name !== "settings" && !areaName()}><span class="split">
            <button class="btn btn-primary" onClick={() => ws.newItem("task")}><I n="plus" s={14} />New task</button>
            <button class="btn btn-primary" popovertarget="m-new" aria-label="New task or sprint"><I n="chevron-down" s={14} /></button>
          </span></Show>
          {/* Commit sits right before the project menu in every project view, so it keeps its place whether or not New task is shown. */}
          <Show when={route().name === "project" && ctx.summary()}>{s => <ProjectCommit summary={s()} />}</Show>
          <Show when={route().name === "project"}><button data-tooltip="" class="ib" popovertarget="m-project" aria-label="Project actions"><I n="more" /></button></Show>
        </>}><DeleteArchive /></Show>}>{s => <SprintActions summary={ctx.summary() ?? undefined} sprint={s()} tab={(route() as Extract<Route, { name: "sprint" }>).tab} />}</Show>}>{v => <TaskActions view={v()} git={<Show when={ctx.summary()}>{s => <BandActions view={v()} summary={s()} whyId={taskWhyId(v().id)} hasChangesCount={showTaskChanges() && changeCount() !== undefined} />}</Show>} />}</Show>
      </div>
      <div class="tb-fixed">
        {ws.demo?.chip()}
        <button data-tooltip="Terminal · Ctrl+J" class="ib panel-t" classList={{ "ws-hide": !ws.terminalAvailable() }} aria-label="Terminal"
          aria-pressed={ws.terminalAvailable() && ws.panels.terminalOpen()} onClick={() => ws.toggleTerminal()}><I n="panel-bottom" /></button>
        <SprintWorkToggle /><Show when={taskRoute()} fallback={<button data-tooltip="Inspector · Ctrl+Alt+B" class="ib panel-t" classList={{ "ws-hide": !ws.inspectable() }} aria-label="Inspector" aria-pressed={ws.inspectable() && ws.panels.inspectorVisible()} onClick={() => { if (ws.inspectable()) ws.panels.toggleInspector(); }}><I n="panel-right" /></button>}>{r => <TaskWorkToggle route={r()} />}</Show>
      </div>
      <WindowControls />
    </div>
  </header>;
}

function ProjectRow(props: { summary: ProjectSummary; n: number; openByDefault: boolean; active?: boolean; total: number }) {
  const ws = useWs();
  const id = () => props.summary.project.id;
  const route = () => ws.router.route();
  const current = () => { const r = route(); return r.name === "project" && r.machine === props.summary.machine.id && r.project === id() && r.scope.kind !== "sprint"; };
  const keep = () => props.active ? undefined : ws.unseen?.keep;
  const hasLive = () => hasSideRows(props.summary, keep());
  // Never tied to the route: opening a project must not push the rows below it, or they would move under the pointer.
  const open = () => ws.panels.expanded()[id()] ?? props.openByDefault;
  const rows = createMemo(() => open() ? sideRows(ws.store.index(), props.summary, keep(), props.active ? Infinity : 5) : []);
  // The project row speaks for the changes whose own rows are not on view: all of them while it is folded.
  const cue = () => {
    const unseen = ws.unseen;
    if (!unseen) return false;
    const ids = new Set(rows().map(r => r.kind === "task" ? `t:${r.view.id}` : `s:${r.sprint.id}`));
    return props.summary.views.some(v => !ids.has(`t:${v.id}`) && !(v.sprint && ids.has(`s:${v.sprint.id}`)) && unseen.task(v))
      || props.summary.sprints.some(s => !ids.has(`s:${s.id}`) && unseen.sprint(s));
  };
  return <div class="proj-group">
    <div class="proj-wrap">
      <A class={`proj${cue() ? " unseen" : ""}`} to={project(props.summary.machine.id, id())} aria-current={current() ? "page" : undefined}
        onClick={() => { if (hasLive() && !open()) ws.panels.setExpanded(id(), true); }}>
        <Tile name={props.summary.project.name} n={props.n} /><span class="trunc">{props.summary.project.name}</span>
        <Show when={props.summary.signal}>{s => <span class={`sig ${s().tone}`} role={s().badge ? "img" : undefined} aria-label={s().badge ? s().text : undefined} data-tooltip={s().badge ? s().text : undefined}>
          <Show when={s().badge} fallback={s().text}>{badge => <><I n={badge().icon} s={14} /><span class="ws-sr">{badge().name} </span>{badge().count}</>}</Show>
        </span>}</Show>
        <Show when={cue()}><NewMark text="new updates" /></Show>
      </A>
      <button data-tooltip={open() ? "Hide tasks" : "Show tasks"} class="ib proj-x" aria-label={`${open() ? "Hide" : "Show"} tasks of ${props.summary.project.name}`}
        aria-expanded={open()} classList={{ "ws-hide": !hasLive() }} onClick={() => { if (hasLive()) ws.panels.setExpanded(id(), !open()); }}>
        <I n={open() ? "chevron-down" : "chevron-right"} s={12} />
      </button>
    </div>
    <Show when={open() && hasLive()}>
      <div class="tasks">
        <SideRows rows={rows()} machine={props.summary.machine.id} active={props.active} />
        <Show when={props.total > 1}><A class="task-row all" to={project(props.summary.machine.id, id())}>All {props.total}</A></Show>
      </div>
    </Show>
  </div>;
}

/** The mark of a change the owner has not opened yet: beside a stronger title, and said in words to a screen reader. */
function NewMark(props: { text: string }) {
  return <><span class="sb-new" aria-hidden="true"></span><span class="ws-sr">, {props.text}</span></>;
}

function SideRows(props: { rows: SideRow[]; machine: string; active?: boolean }) {
  const ws = useWs();
  const listed = createMemo(() => new Set(props.rows.flatMap(r => r.kind === "task" ? [r.view.id] : [])));
  // A sprint row also speaks for its tasks whose own rows are not in this list.
  const members = (sprint: Sprint) => {
    const unseen = ws.unseen;
    return !!unseen && sprint.taskIds.some(id => { const v = ws.store.index().byId.get(id); return !!v && !listed().has(id) && unseen.member(v, sprint); });
  };
  return <Keyed each={props.rows} by={r => r.kind === "task" ? `t:${r.view.id}` : `s:${r.sprint.id}`}>{row => {
    const task = () => row() as Extract<SideRow, { kind: "task" }>;
    const sprint = () => row() as Extract<SideRow, { kind: "sprint" }>;
    return row().kind === "task" ? <TaskRow view={task().view} nested={task().nested} needsYou={props.active && !!task().view.liveDecision} />
      : <SprintSideRow row={sprint()} machine={props.machine} members={members(sprint().sprint)} />;
  }}</Keyed>;
}

function SprintSideRow(props: { row: Extract<SideRow, { kind: "sprint" }>; machine: string; members?: boolean }) {
  const ws = useWs();
  const sprint = () => props.row.sprint;
  const current = () => { const r = ws.router.route();
    return (r.name === "sprint" || r.name === "project") && r.machine === props.machine && r.project === sprint().projectId
      && (r.name === "sprint" ? r.sprint === sprint().id : r.scope.kind === "sprint" && r.scope.id === sprint().id);
  };
  // The sprint owns its planning task's questions and permissions.
  const asks = () => planningNeedsOwner(ws.store.state(), sprint());
  const showsProgress = () => !sprint().deletion && sprint().planning === "created";
  const title = () => ws.t("sprintProgressTitle").replace("{title}", () => sprintTitle(sprint()));
  const shownTitle = () => showsProgress() && ws.panels.sidebarWidth() === SIDEBAR_MIN ? sprintTitle(sprint()) : title();
  const word = () => {
    if (!showsProgress()) return sprint().deletion ? "Deleting" : asks() ? "Needs you" : sprint().planning === "ready" ? "Plan ready" : "Planning";
    const { total, done, unavailable } = props.row.progress;
    if (total > 0 && unavailable === total) return ws.t("sprintProgressUnavailable");
    return ws.t(unavailable ? "sprintProgressPartial" : "sprintProgressDone").replace("{done}", String(done)).replace("{total}", String(total));
  };
  const breakdown = createMemo(() => {
    if (!showsProgress()) return "";
    const { total, working, waiting, notStarted, outside, unverifiedDone, closed, archived, unavailable } = props.row.progress;
    const describe = (key: CopyKey, count: number) => ws.t(key).replace("{count}", String(count));
    return [
      ...(total > 0 && unavailable === total ? [] : [describe("sprintProgressWorking", working), describe("sprintProgressWaiting", waiting), describe("sprintProgressNotStarted", notStarted)]),
      outside ? describe("sprintProgressOutside", outside) : "",
      unverifiedDone ? describe("sprintProgressUnverifiedDone", unverifiedDone) : "",
      closed ? describe("sprintProgressClosed", closed) : "",
      archived ? describe("sprintProgressArchived", archived) : "",
      unavailable ? describe("sprintProgressUnknown", unavailable) : "",
    ].filter(Boolean).join(" · ");
  });
  const own = () => ws.unseen?.sprint(sprint()) ?? false;
  const progressLabel = () => [word(), breakdown()].filter(Boolean).join(". ");
  const label = () => [title(), progressLabel(), own() ? "new update" : props.members ? "new update in its tasks" : ""].filter(Boolean).join(" — ");
  const tooltip = () => [sprintTitle(sprint()), progressLabel()].filter(Boolean).join(" — ");
  const actionable = () => !ws.gate("delete_sprint") || (!sprint().archivedAt && !sprint().deletion && !ws.gate("close_sprint") && !sprintCloseBlockers(ws.store.state(), sprint()).length);
  return <div class="task-row-actions" {...rowContextMenu(() => actionable() ? sprint() : undefined, ws.openSprintMenu)}><A class={`task-row${own() || props.members ? " unseen" : ""}`} to={sprintRoute(props.machine, sprint())} aria-current={current() ? "page" : undefined}
    aria-label={label()} data-tooltip={showsProgress() ? tooltip() : undefined}>
    <span class="sb-row-state" aria-hidden="true"><I n="layers" s={14} class="faint" /></span><span class="trunc" data-tooltip-cut={showsProgress() ? undefined : ""}>{shownTitle()}</span>
    <span class={`sig tnum${showsProgress() ? " sb-sprint-progress" : ""}${sprint().deletion || asks() ? " st-warn" : ""}`}>{word()}</span>
    <Show when={own() || props.members}><NewMark text={own() ? "new update" : "new update in its tasks"} /></Show>
  </A><Show when={actionable()}><button type="button" class="ib" data-tooltip="Sprint actions" aria-label={`Actions for sprint ${sprintTitle(sprint())}`} aria-haspopup="menu"
    onClick={e => ws.openSprintMenu(sprint(), e.currentTarget)}><I n="more" s={14} /></button></Show></div>;
}

/** Height in px of a flat Active work row on desktop: a 21px title line, a 15px caption line and 3px above and below. */
export const FLAT_ROW_HEIGHT = 42;

function TaskRow(props: { view: TaskView; nested?: boolean; needsYou?: boolean; caption?: string }) {
  const ws = useWs();
  const current = () => { const r = ws.router.route(); return r.name === "task" && r.machine === props.view.machine.id && r.task === props.view.id; };
  const word = () => props.needsYou ? "Needs you" : sideWord(props.view);
  const attention = () => props.needsYou || awaitsOwner(props.view);
  // Match the sidebar mark to the displayed status; the task retains any concurrent wait details.
  const working = () => word() === "Working";
  const icon = () => working() ? "working" : props.needsYou && props.view.liveDecision ? (props.view.liveDecision.kind === "permission" ? "shield" : "question") : rowIcon(props.view);
  const fresh = () => ws.unseen?.task(props.view) ?? false;
  const branch = () => taskBranch(props.view);
  const label = () => [taskTitle(props.view.task), word(), branch() ? "Branch: " + branch() : "", fresh() ? "new update" : ""].filter(Boolean).join(" — ");
  return <div class="task-row-actions" {...taskContextMenu(() => props.view.id)}><A class={`task-row${props.nested ? " in-sprint" : ""}${props.caption ? " flat" : ""}${fresh() ? " unseen" : ""}`} aria-label={label()} data-tooltip="" to={{ name: "task", machine: props.view.machine.id, task: props.view.id }} aria-current={current() ? "page" : undefined}>
    <span class="sb-row-state" aria-hidden="true"><I n={icon() === "loader" ? "working" : icon()} s={14} class={working() ? "st-run" : attention() ? "st-warn" : props.view.fact.tone} /></span><span class="sb-row-title"><span class="trunc">{taskTitle(props.view.task)}</span><Show when={props.caption} fallback={<TaskBranch view={props.view} />}><span class="sb-row-meta"><span class="sb-row-project trunc">{props.caption}</span><TaskBranch view={props.view} /></span></Show></span><span class={`sig${attention() ? " st-warn" : ""}`}>{word()}</span>
    <Show when={fresh()}><span class="sb-new" aria-hidden="true"></span></Show>
  </A><TaskMenuButton view={props.view} /></div>;
}

/** One line per engine: its name, a thin bar and its most used window's value ("—" when no window reports one).
 *  The row has a fixed height and three columns, so a long name is cut with an ellipsis and a refresh moves nothing;
 *  the tooltip says every window and when the most used one resets. */
function UsageLine(props: { row: EngineLimit }) {  // `props.row` is reactive: a refreshed value rewrites the text in the same line
  const ws = useWs();
  const used = () => usedOf(props.row);
  const stale = () => props.row.windows.some(w => asOf(w.observedAt, ws.store.clock())?.stale);
  const detail = () => {
    const top = props.row.windows.filter(w => w.usedPercent !== null).sort((a, b) => b.usedPercent! - a.usedPercent!)[0];
    return `${limitsText([props.row])}${top?.resetAt ? `. Resets ${dayClock(top.resetAt)}` : ""}`;
  };
  return <span class={`um${stale() ? " stale" : ""}`} data-tooltip={detail()}><span class="un">{props.row.label}</span>
    <span class="bar"><Show when={used() !== null}><i style={{ width: `${used()}%` }}></i></Show></span>
    <span class="tnum">{used() === null ? "—" : `${Math.round(used()!)}%`}</span>
  </span>;
}
/** Every connected engine is in the list; unknown is never drawn as zero. */
function SidebarUsage() {
  const ws = useWs();
  // Built afresh on every read of the machine: equal limits keep their rows, so a resting pointer and an open list stay put.
  const known = createMemo(() => engineLimits(ws.store.state(), ws.machine()).rows, undefined, { equals: same });
  const lines = createMemo(() => usageLines(known()), undefined, { equals: same });
  const stale = () => known().some(r => r.windows.some(w => asOf(w.observedAt, ws.store.clock())?.stale));
  const label = () => `Engine limits: ${limitsText(known())} used${known().some(r => r.engine === "openkodo") ? "" : " this week"}${stale() ? ", some values are stale" : ""}`;
  return <Show when={known().length > 0}>
    <button class="sb-usage" popovertarget="m-usage" aria-label={label()}>
      <Index each={lines().shown}>{r => <UsageLine row={r()} />}</Index>
      <Show when={lines().more > 0}><span class="um more"><span class="un">+{lines().more} more</span></span></Show>
    </button>
  </Show>;
}
/** The foot: the engine limits, one line per engine (the button opens the full list), and the help control. */
function SidebarFoot() {
  const ws = useWs();
  return <div class="sb-foot">
    <SidebarUsage />
    <Show when={ws.shell.kind === "phone"} fallback={<button data-tooltip="Help and shortcuts" class="ib" aria-label="Help and shortcuts" onClick={() => ws.openHelp()}><I n="help" /></button>}>
      <button class="ib" aria-label="Help" onClick={() => ws.openHelp()}><I n="help" /></button>
    </Show>
  </div>;
}

export function Limit(props: { row: EngineLimit }) {
  const ws = useWs();
  const seen = () => asOf(newestObserved(props.row), ws.store.clock());
  const reported = () => props.row.windows.some(w => w.usedPercent !== null);
  return <div class="u-eng">
    <div class="u-h"><span class="w500">{props.row.label}</span><span class="st st-ok"><I n="check-circle" s={12} />Connected</span></div>
    <For each={props.row.windows}>{w => <div class="u-win"><span>{w.label}</span>
      <Show when={w.usedPercent !== null} fallback={<span class="na">{limitStatusText(props.row) ? "Unavailable" : "Not reported"}</span>}>
        <span class="bar"><i style={{ width: `${w.usedPercent}%` }}></i></span><span class="v">{Math.round(w.usedPercent!)}% used</span>
        <span class="rs">{w.resetAt ? `Resets ${dayClock(w.resetAt)}` : ""}</span>
      </Show>
    </div>}</For>
    <div class={`u-src${seen()?.stale ? " st-warn" : ""}`}>{!reported() ? (limitStatusText(props.row) ?? "Not reported by the provider") : seen() ? `${seen()!.text}, reported by the provider` : "Reported by the provider, time not reported"}</div>
  </div>;
}

function SidebarShell(props: { label: string; children: JSX.Element }) {
  const ws = useWs();
  return <nav class="sidebar sidebar-e" aria-label={props.label}>
    {props.children}
    <SidebarFoot />
    <Show when={ws.shell.kind !== "phone"}><PanelWidthGrip side="left" class="ws-resize" label="Sidebar width" width={ws.panels.sidebarWidth()} min={SIDEBAR_MIN} max={SIDEBAR_MAX} initial={SIDEBAR_DEFAULT} save={ws.panels.setSidebarWidth} /></Show>
  </nav>;
}

function Sidebar() {
  const ws = useWs();
  const index = () => ws.store.index();
  const m = () => ws.machine().id;
  const route = () => ws.router.route();
  const inbox = createMemo(() => inboxItems(index()).length);
  const projects = createMemo(() => {
    const list = projectsOn(index(), m()), mode = ws.panels.sort();
    if (mode === "name") return [...list].sort((a, b) => a.project.name.localeCompare(b.project.name));
    if (mode === "activity") return [...list].sort((a, b) => (b.at ?? -1) - (a.at ?? -1));
    return list;
  });
  const activeView = () => ws.panels.sidebarView() === "active";
  // Why a project cannot be added stands in a strip right under the list head, where the control is.
  const why = () => ws.gate("add_project");
  const flat = createMemo(() => activeTasks(projects()));
  const firstLive = createMemo(() => projects().find(s => hasSideRows(s, ws.unseen?.keep))?.project.id);
  const pinned = createMemo(() => ws.panels.pins().flatMap(id => { const v = index().byId.get(id); return v && v.machine.id === m() ? [v] : []; }));
  const settled = createMemo(() => ws.store.mode !== "real" || unreachable(ws) || (ws.store.ready() && projectsOn(index(), m()).every(s => ws.store.projectSettled(s.project))));
  return <SidebarShell label="Workspace">
    <div class="sb-top">
      <div class="sb-head">
        <A class="sb-newtask" to={{ name: "new", machine: m(), kind: "task", project: null }} aria-current={route().name === "new" ? "page" : undefined}><I n="plus" />New task<Show when={ws.keys("Ctrl+N")}>{k => <span class="kbd">{k()}</span>}</Show></A>
        <button class="ib" data-tooltip="Search · Ctrl+K" aria-label="Search" onClick={() => ws.openPalette()}><I n="search" /></button>
        <Show when={ws.shell.kind === "phone" && ws.shell} fallback={<A data-tooltip="Settings · Ctrl+," class="ib" to={{ name: "settings", section: "appearance", machine: null }} aria-label="Settings"><I n="settings" /></A>}>
          {phone => <button class="ib" aria-label="Settings" onClick={() => phone().openSettings()}><I n="settings" /></button>}
        </Show>
      </div>
      <div class="sb-nav">
        <A class="nav sb-tab" data-tooltip="Inbox" to={{ name: "inbox", machine: m() }} aria-current={route().name === "inbox" ? "page" : undefined}><span class="sb-tab-i"><I n="inbox" /><Show when={inbox() > 0}><span class="count" data-tooltip={`${inbox()} items need you`}>{inbox()}</span></Show></span>Inbox</A>
        <A class="nav sb-tab" data-tooltip="Home" to={{ name: "home", machine: m() }} aria-current={route().name === "home" ? "page" : undefined}><span class="sb-tab-i"><I n="home" /></span>Home</A>
        <A class="nav sb-tab" data-tooltip="Board" to={{ name: "board", machine: m() }} aria-current={route().name === "board" ? "page" : undefined}><span class="sb-tab-i"><I n="board" /></span>Board</A>
        <A class="nav sb-tab" data-tooltip="Archive" to={{ name: "archive", machine: m() }} aria-current={route().name === "archive" ? "page" : undefined}><span class="sb-tab-i"><I n="archive" /><Show when={index().archive.length > 0}><span class="count" data-tooltip={`${index().archive.length} archived tasks`}>{index().archive.length}</span></Show></span>Archive</A>
      </div>
    </div>
    <div class="sb-h sb-view-head">
      <div class="seg" role="group" aria-label="Sidebar view">
        <button type="button" aria-pressed={!activeView()} onClick={() => ws.panels.setSidebarView("projects")}>Projects</button>
        <button type="button" aria-pressed={activeView()} onClick={() => ws.panels.setSidebarView("active")}>Active work</button>
      </div>
      <button data-tooltip="Sort projects" class="ib" popovertarget="m-sort" aria-label="Sort projects"><I n="sort" /></button>
      <button data-tooltip="Add project" class="ib" {...ws.needs("add_project")} aria-describedby={why() ? "sb-why" : undefined} aria-label="Add project" onClick={() => ws.open({ kind: "add-project" })}><I n="plus" /></button>
    </div>
    <Show when={why()}><Strip id="sb-why" class="sb-why">{why()}</Strip></Show>
    <div class="sb-scroll">
      {/* Until every project's board and facts have been read, no part of the list shows: rows appearing project by project reshuffled. */}
      <Show when={settled()} fallback={<div class="ws-skel-pane" aria-busy="true"><Skeleton kind="list" label="Loading projects and tasks…" /></div>}>
      <Show when={pinned().length > 0}>
        <div class="sb-h"><span>Pinned</span></div>
        <Keyed each={pinned()} by={v => v.id}>{v => {
          const fresh = () => ws.unseen?.task(v()) ?? false;
          return <div class="task-row-actions" {...taskContextMenu(() => v().id)}>
            <A class={`task-row${fresh() ? " unseen" : ""}`} style={{ "padding-left": "8px" }} to={{ name: "task", machine: v().machine.id, task: v().id }}><span class="sb-row-state" aria-hidden="true"><I n="pin" s={14} class="faint" /></span><span class="sb-row-title"><span class="trunc" data-tooltip-cut="">{v().task.title}</span><TaskBranch view={v()} /></span><Show when={fresh()}><NewMark text="new update" /></Show></A>
            <TaskMenuButton view={v()} />
          </div>;
        }}</Keyed>
      </Show>
      <section classList={{ "sb-work": activeView() }} aria-label={activeView() ? "Active work" : "Projects"}>
        <Show when={activeView()} fallback={<Show when={projects().length} fallback={<p class="cap faint ws-side-empty">{ws.store.ready() ? "No projects on this machine." : "Not loaded yet."}</p>}>
          <Keyed each={projects()} by={s => s.project.id}>{(s, i) => <ProjectRow summary={s()} n={i()}
            total={index().summaries.get(s().project.id)?.views.length ?? 0} openByDefault={s().project.id === firstLive()} />}</Keyed>
        </Show>}>
          <Show when={flat().length} fallback={<p class="cap faint ws-side-empty">No active work on this machine.</p>}>
            <Keyed each={flat()} by={v => v.id}>{v => <TaskRow view={v()} needsYou={!!v().liveDecision} caption={v().project.name} />}</Keyed>
          </Show>
        </Show>
      </section>
      </Show>
    </div>
  </SidebarShell>;
}

const SECTION_LABEL: Record<SettingsSection, string> = {
  appearance: "Appearance", updates: "Updates", voice: "Voice input", shortcuts: "Shortcuts", machines: "All machines", overview: "Overview",
  orchestration: "Orchestration", connections: "Connections", worktrees: "Worktrees", storage: "Storage and archive", diagnostics: "Diagnostics", remote: "Remote access",
};
const SECTION_ICON: Record<SettingsSection, string> = {
  appearance: "palette", updates: "download", voice: "mic", shortcuts: "keyboard", machines: "server", overview: "laptop",
  orchestration: "sliders", connections: "plug", worktrees: "branch", storage: "database", diagnostics: "activity", remote: "cloud",
};

function SettingsNav() {
  const ws = useWs();
  const r = () => { const x = ws.router.route(); return x.name === "settings" ? x : null; };
  // A component, so each machine read leaves the links in place: a call with the machine's id redrew all of them
  // under a resting pointer whenever the machine's record moved.
  // These are page links, not tabs: the open one says so with aria-current, and Tab moves through them like any link.
  const Item = (p: { section: SettingsSection; machine: string | null }) => <A class="nav snav" to={{ name: "settings", section: p.section, machine: p.machine }} aria-current={r()?.section === p.section && !r()?.page && p.section !== "orchestration" ? "page" : undefined}>
    <I n={SECTION_ICON[p.section]} /><span class="trunc">{SECTION_LABEL[p.section]}</span>
    <Show when={p.section === "machines"}><span class="count">{ws.store.state().machines.length}</span></Show>
  </A>;
  // The eight orchestration sections sit under Orchestration; a page a section opens (Route preview, Files and sources, an MCP
  // server) keeps that section selected. Connections is the machine's own connections route.
  const sectionOn = () => { const x = r(); return x ? orchestrationSection(x, ws.settings.scope()) : null; };
  const page = (id: OrchestrationSection) => <A class="nav snav sub" to={id === "connections" ? { name: "settings", section: "connections", machine: ws.machine().id } : { name: "settings", section: "orchestration", machine: ws.machine().id, page: id }} aria-current={sectionOn() === id ? "page" : undefined}><span class="trunc">{ORCHESTRATION_LABELS[id]}</span></A>;
  const switchTo = (id: string) => { const x = r(); ws.go(x?.machine ? { ...x, machine: id } : { name: "settings", section: "overview", machine: id }); };
  const connection = (m: { connection: string; lastConfirmedAt: string | null; kind: string }) => m.connection === "connected" ? `${m.kind === "local" ? "Local" : "Remote"}, connected` : `Offline, read-only, last seen ${clock(m.lastConfirmedAt)}`;
  return <SidebarShell label="Settings">
    <div class="sb-top"><A class="nav" to={{ name: "home", machine: ws.machine().id }}><I n="arrow-left" />Back to workspace</A></div>
    <div class="sb-scroll">
      <Show when={ws.shell.kind !== "phone"} fallback={<div class="sb-h">{ws.machine().name}</div>}>
      <div class="sb-h">App</div>
      <For each={APP_SECTIONS.filter(s => s !== "machines")}>{s => <Item section={s} machine={null} />}</For>
      <div class="sb-h">Machines</div>
      <Item section="machines" machine={null} />
      <button class="nav ws-set-machine" popovertarget="m-set-machine"><I n={ws.machine().kind === "local" ? "laptop" : "server"} s={14} /><span class="trunc">{ws.machine().name}</span><I n="chevrons-v" s={12} class="faint" />
        <Show when={ws.machine().connection === "connected"} fallback={<span class="st st-idle ws-ml-auto">Offline</span>}><span class="st st-ok ws-ml-auto">Connected</span></Show></button>
      <Pop lazy id="m-set-machine" class="pop-anchor" align="left" label="Settings for" style={{ width: "250px" }}>
        <div class="mi-h">Settings for</div>
        <For each={ws.store.state().machines}>{m => <MenuItem icon={m.kind === "local" ? "laptop" : "server"} label={m.name} sub={connection(m)} check={m.id === ws.machine().id} onSelect={() => switchTo(m.id)} />}</For>
      </Pop>
      </Show>
      {/* A phone reaches this machine's remote access only from the computer itself. */}
      <For each={MACHINE_SECTIONS.filter(s => s !== "connections" && (ws.shell.kind !== "phone" || s !== "remote"))}>{s => <><Item section={s} machine={ws.machine().id} /><Show when={s === "orchestration"}><For each={ORCHESTRATION_SECTIONS}>{page}</For></Show></>}</For>
    </div>
  </SidebarShell>;
}
export const Nav = () => {
  const ws = useWs();
  return <Show when={ws.router.route().name === "settings"} fallback={<Sidebar />}><SettingsNav /></Show>;
};

function Checks(props: { view: TaskView }) {
  const counts = () => checkCounts(props.view.task.result?.checks ?? []);
  return <div class="chk-sum">
    <Show when={counts().passed}><span class="st st-ok"><I n="check-circle" s={12} />{counts().passed} passed</span></Show>
    <Show when={counts().failed}><span class="st st-bad"><I n="x-circle" s={12} />{counts().failed} failed</span></Show>
    <Show when={counts().not_run}><span class="st st-idle"><I n="circle" s={12} />{counts().not_run} not run</span></Show>
    <Show when={counts().unverified}><span class="st st-idle"><I n="help" s={12} />{counts().unverified} unverified</span></Show>
  </div>;
}

export function TaskPanel(props: { view: TaskView; heading: string }) {
  const task = () => props.view.task;
  return <>
    <div class="ins-sec">
      <div class="ins-h"><span>{props.heading}</span></div>
      <div class="w500 selectable" style={{ "font-size": "14px", "line-height": "20px" }}>{task().title}</div>
      <div style={{ "margin-top": "6px" }}><FactLine fact={props.view.fact} /></div>
    </div>
    <Show when={props.view.project.hasGit !== false}><div class="ins-sec">
      <div class="ins-h"><span>Checkout</span></div>
      <dl class="kv">
        <dt>Type</dt><dd>{task().checkout.kind === "worktree" ? "Worktree" : "Project folder"}</dd>
        <Show when={taskBranch(props.view)}>{branch => <><dt>Branch</dt><dd class="mono">{branch()}</dd></>}</Show>
        <Show when={task().checkout.kind === "worktree"}><dt>Path</dt><dd class="mono">{(task().checkout as { path: string }).path}</dd></Show>
        <Show when={props.view.target}><dt>{sameBranch(task(), props.view.target) ? "Target branch" : "Merge into"}</dt><dd class="mono">{props.view.target}</dd></Show>
      </dl>
    </div></Show>
    <Show when={props.view.workers.length > 0}>
      <div class="ins-sec">
        <div class="ins-h"><span>Workers</span><span>{props.view.running} of {props.view.workers.length} running</span></div>
        <For each={props.view.workers}>{w => <div class="wins"><I n={workerState(w).icon} s={14} class="faint" /><span class="trunc">{workerLabel(w)}</span><span class="st st-idle">{workerState(w).label}</span></div>}</For>
      </div>
    </Show>
    <Show when={task().result}>
      <div class="ins-sec"><div class="ins-h"><span>Checks</span></div><Checks view={props.view} /></div>
    </Show>
  </>;
}

function SprintPanel(props: { sprintId: string }) {
  const ws = useWs();
  const sprint = createMemo(() => ws.store.state().sprints.find(s => s.id === props.sprintId));
  const view = createMemo(() => { const s = sprint(); return s ? sprintView(ws.store.index(), s) : null; });
  return <Show when={view()}>{v => <>
    <div class="ins-sec">
      <div class="ins-h"><span>Sprint</span></div>
      <div class="w500 selectable" style={{ "font-size": "14px", "line-height": "20px" }}>{v().title}</div>
      <div class="st st-idle" style={{ "margin-top": "6px" }}>{v().state}</div>
    </div>
    <div class="ins-sec">
      <div class="ins-h"><span>Run</span></div>
      <dl class="kv">
        <dt>Mode</dt><dd>{sprintModeLabel[v().sprint.runMode]}</dd>
        <Show when={ws.store.index().summaries.get(v().sprint.projectId)?.project.hasGit !== false}><dt>Target branch</dt><dd class="mono">{v().sprint.targetBranch ?? ws.store.index().summaries.get(v().sprint.projectId)?.project.defaultBranch}</dd>
        <dt>Finishing</dt><dd>{v().sprint.runMode === "automatic" ? "Automatic on the current branch; another target needs confirmation" : "Each task waits for your confirmation"}</dd></Show>
        <Show when={v().sprint.pauseReason}><dt>Paused</dt><dd>{humanStatus(v().sprint.pauseReason)}</dd></Show>
      </dl>
    </div>
    <Show when={v().views.length > 0}>
      <div class="ins-sec">
        <div class="ins-h"><span>Tasks</span></div>
        <Keyed each={v().views} by={t => t.id}>{t => <div class="wins"><I n={rowIcon(t())} s={14} class={t().fact.tone} /><span class="trunc">{t().task.title}</span><TaskBranch view={t()} /></div>}</Keyed>
      </div>
    </Show>
  </>}</Show>;
}

function boardQueueId(route: Route, summary?: ProjectSummary | null) {
  const id = route.name === "project" && route.scope.kind === "sprint" ? route.scope.id : null;
  return id && route.name === "project" && (!route.view || route.view === "board" || route.view === "list")
    && summary?.project.activated !== false && summary?.sprints.some(s => s.id === id) ? id : null;
}

export function Inspector(props: { taskWorkspaceDock?: (element: HTMLElement) => void; taskWorkspaceVisible?: boolean } = {}) {
  const ws = useWs();
  const ctx = useRouteContext();
  const route = () => ws.router.route();
  const selected = () => { const id = ws.selected(); return id ? ws.store.index().byId.get(id) ?? null : null; };
  const scopeSprint = () => { const r = route(); return r.name === "project" && r.scope.kind === "sprint" ? r.scope.id : null; };
  const firstNeed = () => homeView(ws.store.index(), ws.machine().id).needs[0] ?? null;
  const repoArea = () => { const r = route(); return r.name === "project" && (r.view === "code" || ctx.summary()?.project.hasGit !== false && ["git", "worktrees"].includes(r.view ?? "")) && !!repoOf(ws.store.state(), r.project); };
  // A component: called with the task, the button was redrawn every time the task moved on.
  const Open = (p: { v: TaskView }) => <div class="ins-sec"><A class="btn btn-line ws-wide" to={{ name: "task", machine: p.v.machine.id, task: p.v.id }}>Open task<I n="arrow-right" s={14} /></A></div>;
  const Details = () =>
    <Switch fallback={<MachinePanel />}>
      <Match when={selected()}>{v => <><TaskPanel view={v()} heading="Selected task" /><Open v={v()} /></>}</Match>
      <Match when={ws.compactControls?.() && boardQueueId(route(), ctx.summary())}>{id =>
        <BeforeLinkNavigation.Provider value={() => ws.panels.setRightPanel(false)}>
          <SprintBar panel summary={ctx.summary()!} sprintId={id()} />
        </BeforeLinkNavigation.Provider>}</Match>
      <Match when={repoArea() && ctx.summary()}>{s => {
        const repo = () => repoOf(ws.store.state(), s().project.id)!;
        const r = () => route() as Extract<Route, { name: "project" }>;
        const selected = () => {
          const id = r().checkout;
          return id && unavailableCheckout(ws.store.state(), repo().projectId, id) ? null : defaultCheckout(repo(), id);
        };
        return <Show when={selected()} fallback={<div class="ins-sec cap muted">Checkout unavailable</div>}>{c =>
          <Show when={r().view === "code"} fallback={<GitPanel summary={s()} repo={repo()} checkout={c()} />}><CodePanel repo={repo()} checkout={c()} file={r().file} /></Show>
        }</Show>;
      }}</Match>
      <Match when={scopeSprint()}>{id => <SprintPanel sprintId={id()} />}</Match>
      <Match when={route().name === "project" && ctx.summary()}>{s => <ProjectPanel summary={s()} />}</Match>
      <Match when={route().name === "home" && firstNeed()}>{v => <><TaskPanel view={v()} heading="First decision" /><Open v={v()} /></>}</Match>
    </Switch>;
  return <aside ref={revealCutIn} class="inspector" id="workspace-inspector" tabindex="-1" aria-label="Inspector" data-task-workspace-dock={props.taskWorkspaceVisible ? "" : undefined}>
    <div hidden={!props.taskWorkspaceVisible} ref={element => props.taskWorkspaceDock?.(element)} />
    <Show when={props.taskWorkspaceVisible} fallback={<Details />}><LazyDetails class="task-workspace__machine" summary={<summary>{ws.t("taskWorkspaceMachineDetails")}</summary>}>
      <Details />
    </LazyDetails></Show>
  </aside>;
}

function ProjectPanel(props: { summary: ProjectSummary }) {
  const ws = useWs();
  const view = () => { const r = ws.router.route(); return r.name === "project" ? r.view : null; };
  const hint = () => { const v = view(); return !v || v === "board" || v === "list" ? "Press Space on a card, or use its menu, to preview it here." : v === "knowledge" ? "Select an entry to read it, or collect knowledge from the project." : v === "settings" ? "Changes to this project apply when you save them." : ""; };
  return <>
    <div class="ins-sec">
      <div class="ins-h"><span>Project</span></div>
      <div class="w500 selectable" style={{ "font-size": "14px", "line-height": "20px" }}>{props.summary.project.name}</div>
      <Show when={hint()}><p class="cap muted ws-kb-hint" style={{ "margin-top": "4px" }}>{hint()}</p></Show>
    </div>
    <div class="ins-sec">
      <dl class="kv">
        <dt>{props.summary.project.hasGit === false ? "Folder" : "Repository"}</dt><dd class="mono">{props.summary.project.repository}</dd>
        <Show when={props.summary.project.hasGit !== false && props.summary.project.openBranch}><dt>Open branch</dt><dd class="mono">{props.summary.project.openBranch}</dd></Show>
        <Show when={props.summary.project.hasGit !== false && props.summary.project.defaultBranch}><dt>Default branch</dt><dd class="mono">{props.summary.project.defaultBranch}</dd></Show>
        <dt>Machine</dt><dd>{props.summary.machine.name}</dd>
      </dl>
    </div>
  </>;
}

function MachinePanel() {
  const ws = useWs();
  const m = () => ws.machine();
  useWantOverview(() => ws.inspectable() && ws.panels.inspectorVisible(), true);
  return <div class="ins-sec">
    <div class="ins-h"><span>Machine</span></div>
    <dl class="kv">
      <dt>Name</dt><dd><OverviewShown inline><>{m().name}</></OverviewShown></dd>
      <dt>Kind</dt><dd>{m().kind === "local" ? "Local" : "Remote"}</dd>
      <dt>Connection</dt><dd>{m().connection === "connected" ? "Connected" : `Offline, last confirmed ${clock(m().lastConfirmedAt)}`}</dd>
      <dt>Projects</dt><dd>{projectsOn(ws.store.index(), m().id).length}</dd>
      <dt>Archive kept</dt><dd><OverviewShown inline><>{m().retentionDays} days</></OverviewShown></dd>
    </dl>
  </div>;
}

/** Belongs to the checkout in view. It says so when no shell is connected. */
export function Terminal() {
  const ws = useWs();
  const ctx = useRouteContext();
  const projectId = () => ctx.view()?.project.id ?? ctx.summary()?.project.id;
  if (ws.terminal) return <Show when={projectId()} keyed>{id =>
    <LiveTerminal projectId={id} repository={ws.store.state().projects.find(p => p.id === id)?.repository ?? ""} port={ws.terminal!} />
  }</Show>;
  const where = () => {
    const v = ctx.view(), s = ctx.summary(), r = ws.router.route();
    const repo = !v && s ? repoOf(ws.store.state(), s.project.id) : null;
    if (v?.project.hasGit === false) return v.project.repository;
    if (s?.project.hasGit === false) return s.project.repository;
    if (repo && r.name === "project" && r.checkout) {
      const c = defaultCheckout(repo, r.checkout);
      if (c) return `${c.path} (${c.kind === "main" ? "project folder" : "worktree"}, ${c.branch})`;
    }
    if (v) return `${v.task.checkout.kind === "worktree" ? `${(v.task.checkout as { path: string }).path} (worktree` : `${v.project.repository} (project folder`}, ${v.task.checkout.branch})`;
    return s ? `${s.project.repository} (project folder, ${s.project.openBranch})` : "";
  };
  return <section class="terminal" aria-label="Terminal">
    <div class="term-h">
      <span class="term-tab" aria-selected="true"><I n="terminal" s={12} />bash</span>
      <button data-tooltip="" class="ib" style={{ width: "24px", height: "24px" }} data-why={ws.t("notAvailable")} aria-label="New shell in this checkout" aria-disabled="true"><I n="plus" s={14} /></button>
      <span class="mono faint" style={{ "margin-left": "6px" }}>{where()}</span>
    </div>
    <div class="term-body">{ws.t("terminalBody")}</div>
  </section>;
}

/** Only the menu shells stay mounted so their triggers can open them natively. */
export function FrameMenus(props: { compactWeb?: boolean }) {
  const ws = useWs();
  const ctx = useRouteContext();
  const machines = () => ws.store.state().machines;
  const current = () => ws.machine();
  const limits = createMemo(() => engineLimits(ws.store.state(), current()), undefined, { equals: same });
  const projectId = () => { const r = ws.router.route(); return r.name === "project" ? r.project : null; };
  const sub = (m: typeof machines extends () => (infer T)[] ? T : never) => `${m.kind === "local" ? "Local" : "Remote"}, ${m.connection === "connected" ? "connected" : `offline, last seen ${clock(m.lastConfirmedAt)}`}`;
  return <>
    <Pop id="m-usage" class="pop-usage">
      <div class="mi-h">Engine limits on {current().name}</div>
      <For each={limits().rows}>{(r, i) => <><Show when={i() > 0}><div class="mi-sep"></div></Show><Limit row={r} /></>}</For>
      <div class="mi-sep"></div>
      <MenuItem icon="gauge" label="All limits and windows" onSelect={() => ws.go({ name: "settings", section: "connections", machine: current().id })} />
    </Pop>
    <Pop lazy id="m-machine" class="pop-tl" label="Machines">
      <div class="mi-h">Machines</div>
      <For each={machines()}>{m => <MenuItem icon={m.kind === "local" ? "laptop" : "server"} label={m.name} sub={sub(m)} check={m.id === current().id} onSelect={() => ws.go({ name: "home", machine: m.id })} />}</For>
      <div class="mi-sep"></div>
      <MenuItem icon="plus" label="Add remote machine…" needs="pair_machine" onSelect={() => ws.open({ kind: "add-machine" })} />
      <MenuItem icon="settings" label="Machine settings" onSelect={() => ws.go({ name: "settings", section: "overview", machine: current().id })} />
    </Pop>
    <Pop lazy id="m-new" class="pop-right" align="right" label="New">
      <MenuItem icon="plus" label="New task" keys="Ctrl+N" onSelect={() => ws.newItem("task")} />
      <MenuItem icon="layers" label="New sprint" keys="Ctrl+Shift+N" needs="create_sprint" onSelect={() => ws.newItem("sprint")} />
    </Pop>
    <Pop id="m-project" class="pop-right" align="right" label="Project actions" onKeyDown={navigateMenu}>
      <Show when={!!projectId() && ctx.summary()}>{summary => <>
        <Show when={ctx.object()} keyed>{object => <CopyObjectId menu autofocus object={object} />}</Show>
        <ProjectMenuDetails summary={summary()} />
        <Show when={props.compactWeb}><ProjectCommit menu summary={summary()} /></Show>
        <Show when={summary().project.hasGit !== false && ["git", "worktrees"].includes((ws.router.route() as Extract<Route, { name: "project" }>).view ?? "")}><MenuItem icon="branch" label="New branch" needs="create_branch" onSelect={() => ws.open({ kind: "branch", projectId: summary().project.id })} /></Show>
      </>}</Show>
      <Show when={props.compactWeb}><WorkspaceMenuLink /></Show>
      <MenuItem icon="settings" label="Project settings" onSelect={() => { const id = projectId(); if (id) ws.go({ name: "project", machine: current().id, project: id, view: "settings", scope: { kind: "all" } }); }} />
      <div class="mi-sep"></div>
      <MenuItem icon="x" label="Remove project…" danger needs="remove_project" onSelect={() => { const id=projectId(); if (id) ws.open({kind:"confirm",title:"Remove this project?",danger:true,action:"Remove",note:"Stops its work and removes this project from the list. Files, branches and task history are kept. You can add the folder again.",go:async()=>{const result=await ws.run({type:"remove_project",projectId:id,confirmed:true});if(result.ok)ws.go({name:"home",machine:current().id});return result.ok;}}); }} />
    </Pop>
    <Pop lazy id="m-sort" class="pop-anchor" align="left" label="Sort projects">
      <MenuItem label="Default order" check={ws.panels.sort() === "default"} onSelect={() => ws.panels.setSort("default")} />
      <MenuItem label="Name" check={ws.panels.sort() === "name"} onSelect={() => ws.panels.setSort("name")} />
      <MenuItem label="Recent activity" check={ws.panels.sort() === "activity"} onSelect={() => ws.panels.setSort("activity")} />
    </Pop>
    {ws.demo?.menu()}
  </>;
}

/** Pages the drawer opens from. Anywhere else the band offers Back, when there is somewhere to go back to. */
const PHONE_TOP = new Set<Route["name"]>(["root", "home", "board", "inbox", "archive", "settings", "notfound"]);
/**
 * The phone's title band: the menu, Back when available, the page's title, and its primary action. No tabs, window controls or drag
 * region; everything else a desktop band holds is in the drawer or the page itself.
 */
export function PhoneBar(props: { syncing: boolean; title: string; drawerOpen: boolean; openDrawer: () => void; webActions?: JSX.Element }) {
  const ws = useWs();
  const ctx = useRouteContext();
  const route = () => ws.router.route();
  const boardQueue = () => boardQueueId(route(), ctx.summary());
  const back = () => !props.webActions && !PHONE_TOP.has(route().name) && ws.router.canBack();
  const taskRoute = () => { const r = route(); return r.name === "task" && ctx.view() ? r : undefined; };
  const taskModel = createMemo(() => { const r = taskRoute(); return r && sessionModel(ws.store.index(), r.task); });
  const decision = () => taskModel()?.mode === "live" && taskModel()?.view.liveDecision;
  const taskProgress = () => {
    const model = taskModel(), pending = decision();
    return pending ? (pending.kind === "question" ? "Waiting for your answer" : "Needs your decision") : model && progressLine(model, false);
  };
  // The tab text carries the area ("Project: Code"); the bar already shows the area beside the title, so it names the project only.
  const title = () => { const r = route(), s = ctx.summary(); return r.name === "project" && s && r.scope.kind !== "sprint" ? s.project.name : props.title; };
  const area = () => { const r = route(); return r.name === "project" && ["code", "git", "worktrees"].includes(r.view ?? ""); };
  return <header class="titlebar ws-phonebar" inert={props.drawerOpen}>
    {/* A screen below the top shows Back in the menu's place (the menu is one swipe from the left edge); a top screen shows the menu. */}
    <Show when={back()} fallback={<button class="ib" aria-label="Menu" aria-expanded={props.drawerOpen} onClick={() => props.openDrawer()}><I n="panel-left" /></button>}>
      <button class="ib" aria-label="Back" onClick={() => viewTransition(() => ws.router.back(), "back")}><I n="arrow-left" /></button>
    </Show>
    <span class="ws-phonebar-t work-phone-title"><span class="trunc">{title()}</span><Show when={taskProgress()}>{phase => <span class="cap muted trunc" classList={{ "work-phone-attention": !!decision() }}>{phase()}</span>}</Show></span>
    <span class="ws-phone-sync" role="status"><Show when={props.syncing}><I n="loader" s={14} class="spin" /><span class="ws-sr">Updating confirmed state…</span></Show></span>
    <div class="ws-phonebar-a">
      <SprintWorkToggle /><Show when={taskRoute()}>{r => <TaskWorkToggle route={r()} />}</Show>
      <Show when={!taskRoute() && ws.inspectable()}><Show when={boardQueue()} fallback={<button class="ib right-panel-toggle" aria-label="Details" aria-controls="workspace-inspector" aria-pressed={ws.panels.inspectorVisible()} onClick={() => ws.panels.toggleInspector()}><I n="panel-right" /></button>}>
        <button class="btn btn-line right-panel-toggle board-queue-trigger" aria-label="Sprint queue" aria-controls="workspace-inspector" aria-pressed={ws.panels.inspectorVisible() && !ws.selected()} onClick={() => {
          if (ws.selected()) { ws.select(null); ws.panels.setRightPanel(true); } else ws.panels.toggleInspector();
        }}><I n="panel-right" s={14} />Queue</button>
      </Show></Show>
      <Show when={route().name === "project" && ctx.summary()}>{summary => <>
        <Show when={ws.shell.kind !== "phone" && !props.webActions}><ProjectCommit summary={summary()} /></Show>
        <Show when={!area()}><button class="btn btn-primary" classList={{ "board-queue-new": !!boardQueue() }} aria-label="New task" onClick={() => ws.newItem("task")}><I n="plus" s={14} /><span>New task</span></button></Show>
      </>}</Show>
      <Show when={ctx.sprint()}>{sprint => <SprintActions sprint={sprint()} summary={ctx.summary() ?? undefined} tab={(route() as Extract<Route, { name: "sprint" }>).tab} compactMenu={props.webActions ? <WorkspaceMenuLink /> : undefined} />}</Show>
      <Show when={!props.webActions} fallback={props.webActions}>

      <Show when={ctx.view()} fallback={<>
        <Show when={["home", "inbox"].includes(route().name) && !area()}><button class="btn btn-primary" onClick={() => ws.newItem("task")}><I n="plus" s={14} />New task</button></Show>

        <Show when={route().name === "project"}><button class="ib" popovertarget="m-project" aria-label="Project actions"><I n="more" /></button></Show>
      </>}>{v => <button class="ib" aria-label="Task actions" onClick={e => ws.openTaskMenu(v().id, e.currentTarget)}><I n="more" /></button>}</Show>
      </Show>
    </div>
  </header>;
}

function WorkspaceMenuLink() {
  return <button type="button" class="mi" role="menuitem" popovertarget="compact-web-actions" onClick={e => closePop(e.currentTarget)}><I n="layers" /><span>Tabs and workspace actions</span></button>;
}

/** Desktop-capable commands within the compact Web title bar. */
export function CompactWebActions(props: { tabs: JSX.Element }) {
  const ws = useWs();
  const ctx = useRouteContext();
  const route = () => ws.router.route();
  const menu = "compact-web-actions";
  const target = () => ctx.sprint() ? "m-sprint-menu" : route().name === "project" && ctx.summary() ? "m-project" : menu;
  return <>
    {/* On a task, the dots are the task's own menu; the tabs and workspace commands have their own button beside them. */}
    <Show when={ctx.view()?.id}>{id => <button class="ib" type="button" aria-label="Task actions" onClick={e => ws.openTaskMenu(id(), e.currentTarget)}><I n="more" /></button>}</Show>
    <button class="ib" type="button" aria-label={ctx.view() ? "Tabs and workspace" : "More actions"} aria-haspopup={target() === menu ? "dialog" : "menu"} popovertarget={target()}><I n={ctx.view() ? "layers" : "more"} /></button>
    <Pop id={menu} class="compact-web-actions" align="right" role="dialog" label="More actions">
      {props.tabs}
      <div class="compact-web-commands">
        <Show when={ws.router.canBack()}><button type="button" class="btn btn-line" onClick={e => { closePop(e.currentTarget); ws.router.back(); }}><I n="arrow-left" s={14} />Back</button></Show>
        <Show when={ws.router.canForward()}><button type="button" class="btn btn-line" onClick={e => { closePop(e.currentTarget); ws.router.forward(); }}><I n="arrow-right" s={14} />Forward</button></Show>
        <Show when={ws.terminalAvailable()}><button type="button" class="btn btn-line" aria-pressed={ws.panels.terminalOpen()} onClick={e => { closePop(e.currentTarget); ws.toggleTerminal(); }}><I n="panel-bottom" s={14} />Terminal</button></Show>
        <Show when={ws.inspectable()}><button type="button" class="btn btn-line" aria-pressed={ws.panels.inspectorVisible()} onClick={e => { closePop(e.currentTarget); ws.panels.toggleInspector(); }}><I n="panel-right" s={14} />Inspector</button></Show>
        <button type="button" class="btn btn-line" popovertarget="m-machine"><I n="laptop" s={14} />Machine</button>
        <button type="button" class="btn btn-line" popovertarget="m-new"><I n="plus" s={14} />New task or sprint</button>
        <Show when={ctx.object()} keyed>{object => <CopyObjectId labeled object={object} />}</Show>
      </div>
      <Show when={ctx.view()}>{view => <div class="compact-web-commands">
        <TaskTitle view={view()} />
        <BranchChip view={view()} />
        <TaskActions place="menu" view={view()} git={<Show when={ctx.summary()}>{summary => <BandActions compact view={view()} summary={summary()} whyId={taskWhyId(view().id)} />}</Show>} />
      </div>}</Show>
      <Show when={route().name === "project" && ctx.summary()}>{summary => <div class="compact-web-commands">
        <Show when={(route() as Extract<Route, { name: "project" }>).view === "code"}><button class="btn btn-line" type="button" onClick={e => { closePop(e.currentTarget); ws.setCodeLeft("search"); }}><I n="search" s={14} />Search files</button></Show>
      </div>}</Show>
      <Show when={route().name === "archive" && ws.store.index().archive.length}><div class="compact-web-commands"><DeleteArchive /></div></Show>
    </Pop>
  </>;
}

/** The drawer's head: the machine in view and how it is reached. It opens the machine sheet. */
export function PhoneDrawerHead(props: { onOpen: () => void }) {
  const ws = useWs();
  const phone = ws.shell as PhoneFrame;
  const line = () => machineLine(phone.machine());
  return <button class="ws-machine-m" aria-label={`Machines. ${phone.machine().name}, ${line().text}`} onClick={() => { props.onOpen(); phone.openMachines(); }}>
    <I n="monitor" /><span class="ws-machine-m-t"><span class="trunc w500">{phone.machine().name}</span><span class={`cap trunc ${line().tone}`}>{line().text}</span></span><I n="chevrons-v" s={14} class="faint" />
  </button>;
}

/**
 * The band under the phone's title band while the machine is out of reach. The last known state stays on screen with its time,
 * and every control that needs the machine is off with the reason: nothing is queued for later.
 */
export function PhoneConnection() {
  const ws = useWs();
  const phone = ws.shell as PhoneFrame;
  const refusal = () => machineRefusal(phone.machine().state);
  const lost = () => {
    const s = ws.store.connection().state;
    return !!refusal() || s === "disconnected" || s === "unavailable" || (ws.store.ready() && (s === "connecting" || phone.machine().state !== "connected"));
  };
  const asOf = () => { const at = ws.store.lastRead(); return at === null ? "" : ` Shown as of ${clock(at)}.`; };
  return <Show when={lost()}><Strip class="ws-conn ws-phone-conn" role="alert" tone="warn" icon={<I n="wifi-off" s={14} />}
    action={phone.machine().state === "rejected" ? undefined : <button class="btn btn-sm" onClick={() => { phone.retry(); void ws.store.reload(); }}>Retry</button>}>{`${refusal() ?? `Reconnecting to ${phone.machine().name}…`}${asOf()}`}</Strip></Show>;
}
