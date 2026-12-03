import { ResultScope } from "./result-links";
import { useReportTitle } from "./report-titles";
import { createContext, Show, useContext, type JSX } from "solid-js";

export const exactReportId = /^r_[0-9a-f]{12}$/;
const reportIds = () => /(?<![\p{L}\p{N}_./:@%\\-])r_[0-9a-f]{12}(?![\p{L}\p{N}_/@%\\-]|[.:][\p{L}\p{N}_])/gu;

export type ReportActions = { projectId: () => string; taskId: () => string | undefined; open: (id: string, label?: string) => void; label: (id: string) => string };
export const ReportContext = createContext<ReportActions>();

export const maskReportIds = (text: string, label = "Report") => text.replace(reportIds(), label);

export function ReportLink(props: { id: string; class?: string; caption?: string; button?: boolean; inert?: boolean; verifiedTask?: string; children?: JSX.Element }) {
  const report = useContext(ReportContext), scope = useContext(ResultScope);
  const inTask = () => props.verifiedTask === undefined || (report?.taskId() === props.verifiedTask && (!scope?.() || (scope()?.projectId === report.projectId() && scope()?.taskId === props.verifiedTask)));
  const title = useReportTitle(() => scope?.()?.projectId ?? report?.projectId() ?? "", () => scope?.()?.taskId ?? report?.taskId() ?? "", () => inTask() ? props.id : undefined);
  const label = () => title() || props.caption || report?.label(props.id) || "Report";
  const open = (event: MouseEvent) => {
    event.preventDefault();
    event.stopPropagation();
    if (event.currentTarget instanceof HTMLElement) event.currentTarget.focus({ preventScroll: true });
    report?.open(props.id, label());
  };
  const canOpen = () => !!report && !props.inert && inTask() && (props.verifiedTask === undefined || !!title());
  return <Show when={canOpen()} fallback={inTask() ? label() : "Report"}>{props.button
    ? <button class={props.class} type="button" aria-haspopup="dialog" on:click={open}>{props.children ?? label()}</button>
    : <a class={props.class ?? "lnk"} href="#report" aria-haspopup="dialog"
      on:keydown={event => { if (event.key === "Enter") event.stopPropagation(); }}
      onClick={open}>{props.children ?? label()}</a>}</Show>;
}

/** Preserve the surrounding wording and make only complete report IDs interactive. */
export function ReportText(props: { text?: string }) {
  return <>{reportParts(props.text ?? "", id => <ReportLink id={id} />)}</>;
}

export function reportParts(text: string, render: (id: string) => JSX.Element): JSX.Element {
  let offset = 0;
  const parts: JSX.Element[] = [];
  for (const match of text.matchAll(reportIds())) {
    const start = match.index;
    parts.push(text.slice(offset, start), render(match[0]));
    offset = start + match[0].length;
  }
  return offset ? [...parts, text.slice(offset)] : text;
}
