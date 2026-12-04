import { PanelWidthGrip } from "./panel-width-grip";
import { createEffect, createSignal, For, Show, useContext, type JSX } from "solid-js";
import { capabilityOf, FEATURES } from "@cortex/workspace-domain";
import { useWs } from "./ctx";
import { ScreenActive } from "./freshness";
import { A, I } from "./kit";
import { revealCutIn } from "./layout";
import type { Route, TaskTab } from "./router";
import "./work-dock.css";

type TaskRoute = Extract<Route, { name: "task" }>;

export function WorkFold(props: { label: string; icon: string; value?: string; tone?: string; children: JSX.Element; defer?: boolean }) {
  const [visited, setVisited] = createSignal(false);
  return <details class="work-fold" onToggle={e => { if (e.currentTarget.open) setVisited(true); }}>
    <summary><I n={props.icon} s={14} /><span class="work-fold-label">{props.label}</span>
      <Show when={props.value}><span class={`work-fold-value ${props.tone ?? ""}`}>{props.value}</span></Show>
      <I n="chevron-right" class="work-fold-chevron" s={12} /></summary>
    <div class="work-fold-body"><Show when={!props.defer || visited()}>{props.children}</Show></div>
  </details>;
}

const AREAS = [
  { id: "workers", label: "Work details", icon: "list" },
  { id: "changes", label: "Changes", icon: "compare" },
  { id: "code", label: "Code", icon: "code" },
  { id: "chat", label: "Side chat", icon: "message" },
] as const;

export function useWorkAreas() {
  const ws = useWs();
  return () => AREAS.filter(({ id }) => {
    switch (id) {
      case "workers": return true;
      case "changes": {
        const route = ws.router.route();
        if (route.name === "task" && ws.store.index().byId.get(route.task)?.project.hasGit === false) return false;
        return ws.store.mode === "demo" || ws.can(capabilityOf("accept_result")) || ws.can(capabilityOf("request_changes"));
      }
      case "code": return ws.store.mode === "demo" || ws.can(capabilityOf("git_fetch")) || ws.can(FEATURES.editFiles);
      case "chat": return !!ws.store.sideChat || !!ws.store.resultQa && ws.router.route().name === "task" && (ws.router.route() as TaskRoute).tab === "chat";
    }
  });
}

export const taskAt = (route: TaskRoute, tab?: TaskTab): TaskRoute =>
  ({ name: "task", machine: route.machine, task: route.task, tab });

export const workDockId = (taskId: string) => `task-work-panel-${taskId}`;

export function hasTaskPanelDestination(route: TaskRoute, chatAvailable: boolean) {
  return (route.tab === "workers" && route.worker !== "cortex") || route.tab === "changes" || route.tab === "code" || route.tab === "chat" && chatAvailable;
}

export function TaskWorkToggle(props: { route: TaskRoute }) {
  const ws = useWs();
  const open = ws.panels.rightPanelVisible;
  return <button id={`task-work-toggle-${props.route.task}`} class="ib panel-t right-panel-toggle" type="button" aria-label="Work panel"
    aria-controls={workDockId(props.route.task)} aria-pressed={open()}
    data-tooltip="Work panel" onClick={() => ws.panels.setRightPanel(!open())}>
    <I n="panel-right" />
  </button>;
}

export function WorkDock(props: {
  route: TaskRoute;
  open: boolean;
  changes?: number;
  children: JSX.Element;
  close: () => void;
}) {
  const areas = useWorkAreas();
  const ws = useWs();
  const { rightWidth: width, setRightWidth: setWidth } = ws.panels;
  const [height, setHeight] = createSignal<number>();
  const shown = useContext(ScreenActive);
  let dock!: HTMLElement;
  // The shared tab strip and the active task use the same resizable column.
  createEffect(() => {
    if (shown() && props.open) dock?.closest<HTMLElement>(".main")?.style.setProperty("--work-dock-width", `${width()}px`);
  });
  const noGit = () => ws.store.index().byId.get(props.route.task)?.project.hasGit === false;
  const title = () => AREAS.find(a => a.id === props.route.tab)?.label ?? "Terminal";
  const resizeHeight = (next: number) => setHeight(Math.round(Math.max(160, Math.min(640, next))));
  const closer = () => {
    props.close();
    queueMicrotask(() => {
      document.getElementById(`task-work-toggle-${props.route.task}`)?.focus({ preventScroll: true });
    });
  };
  const heightGrip = () => {
    let drag: { pointer: number; pos: number; from: number } | undefined;
    return <div class="work-dock-grip work-dock-grip-y" role="separator" tabindex="0"
      aria-label="Resize work panel" aria-controls={workDockId(props.route.task)}
      aria-orientation="horizontal"
      aria-valuemin={160} aria-valuemax={640} aria-valuenow={height() ?? 340}
      onPointerDown={e => {
        if (e.button !== 0) return;
        e.preventDefault();
        e.currentTarget.focus();
        e.currentTarget.setPointerCapture(e.pointerId);
        const box = e.currentTarget.parentElement!.getBoundingClientRect();
        drag = { pointer: e.pointerId, pos: e.clientY, from: box.height };
      }}
      onPointerMove={e => {
        if (drag?.pointer === e.pointerId) resizeHeight(drag.from + drag.pos - e.clientY);
      }}
      onLostPointerCapture={() => { drag = undefined; }}
      onKeyDown={e => {
        const step = e.shiftKey ? 40 : 10;
        const box = e.currentTarget.parentElement!.getBoundingClientRect();
        const shown = box.height;
        if (e.key === "ArrowUp") resizeHeight(shown + step);
        else if (e.key === "ArrowDown") resizeHeight(shown - step);
        else if (e.key === "Home") resizeHeight(0);
        else if (e.key === "End") resizeHeight(720);
        else return;
        e.preventDefault();
      }} />;
  };
  return <aside ref={dock} id={workDockId(props.route.task)} class="work-dock" aria-label="Work panel" hidden={!props.open}
    style={{ "--work-dock-width": `${width()}px`, "--work-dock-height": height() === undefined ? undefined : `${height()}px` }}
    onKeyDown={e => {
      if (e.key === "Escape" && !e.defaultPrevented && !document.querySelector('[popover="auto"]:popover-open') && !(e.target as HTMLElement).closest("dialog,[popover]")) {
        e.preventDefault();
        e.stopPropagation();
        closer();
      }
    }}>
    <Show when={shown() && props.open}><PanelWidthGrip side="right" class="work-dock-grip work-dock-grip-x" label="Resize work panel" controls={workDockId(props.route.task)} width={width()} min={260} max={720} initial={340} save={setWidth} />{heightGrip()}
    <header class="work-dock-head">
      <nav aria-label="Work panel views"><For each={areas()}>{area =>
        <A class="btn work-dock-tab" to={taskAt(props.route, area.id)} aria-current={props.route.tab === area.id ? "page" : undefined}
          aria-label={area.id === "changes" && props.changes ? `Changes, ${props.changes} files` : area.label}
          data-tooltip={area.label} onClick={e => { if (!e.metaKey && !e.ctrlKey && !e.shiftKey && !e.altKey && props.route.tab === area.id) e.preventDefault(); }}>
          <I n={area.icon} s={14} /><span class="work-dock-tab-label">{area.label}</span>
          <Show when={!noGit() && area.id === "changes" && props.changes}><span class="tnum">{props.changes}</span></Show>
        </A>
      }</For></nav>
      <span class="work-dock-title trunc" aria-hidden="true">{title()}</span>

    </header></Show>
    <div class="work-dock-content" ref={revealCutIn}>{props.children}</div>
  </aside>;
}
