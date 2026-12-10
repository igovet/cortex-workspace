import { createEffect, createMemo, createSignal, on, onCleanup, Show, type JSX } from "solid-js";
import type { ReportPage } from "@cortex/workspace-contract";
import { useWs } from "./ctx";
import { I, Modal } from "./kit";
import { LoadingStrip } from "./skeleton";
import { ReportContext } from "./report-links";
import { reportDisplayTitle } from "./report-titles";
import { ResultText } from "./result-text";

export function ReportReader(props: { projectId: string; taskId?: string; children: JSX.Element }) {
  const ws = useWs();
  const [target, setTarget] = createSignal<{ id: string; title: string }>();
  const [page, setPage] = createSignal<ReportPage>();
  const [titles, setTitles] = createSignal<Record<string, string>>({});
  const [error, setError] = createSignal(""), [loading, setLoading] = createSignal(false);
  let generation = 0;
  const close = () => { generation++; setTarget(undefined); setLoading(false); };
  const scopeIdentity = createMemo(() => JSON.stringify([props.projectId, props.taskId]));
  createEffect(on(scopeIdentity, () => { close(); setTitles({}); }, { defer: true }));
  onCleanup(() => { generation++; });
  const task = () => ws.store.state().tasks.find(task => task.id === props.taskId && task.projectId === props.projectId);
  const label = (id: string) => {
    const author = ws.store.state().workers.find(worker => worker.taskId === props.taskId && worker.result?.reportId === id);
    if (titles()[id]) return titles()[id];
    if (author?.role === "code-reviewer") return "Review report";
    if (author) return "Worker report";
    return "Report";
  };
  const read = async (id: string, title = label(id)) => {
    const guard = ++generation, selected = task();
    setTarget({ id, title }); setPage(undefined); setError(""); setLoading(true);
    try {
      if (!selected) throw new Error("Report unavailable");
      const first = await ws.store.readReport(selected.id, id);
      if (guard !== generation) return;
      if (first.reportId !== id) throw new Error("Report identity mismatch");
      const publishedTitle = reportDisplayTitle(first.title, id) || title;
      setTitles(current => ({ ...current, [id]: publishedTitle }));
      let markdown = first.markdown, cursor = first.nextCursor;
      const seen = new Set<string>();
      while (cursor) {
        if (seen.has(cursor)) throw new Error("Report cursor repeated");
        seen.add(cursor);
        const next = await ws.store.readReport(selected.id, id, cursor);
        if (guard !== generation) return;
        if (next.reportId !== id || next.sha256 !== first.sha256 || next.totalCharacters !== first.totalCharacters)
          throw new Error("The report changed. Reopen it.");
        markdown += next.markdown; cursor = next.nextCursor;
      }
      setPage({ ...first, title: publishedTitle, markdown, nextCursor: null, partial: false });
    } catch (reason) {
      if (guard !== generation) return;
      const message = reason instanceof Error ? reason.message : "";
      const safe = ["The report changed. Reopen it.", "This report is no longer available.", "This report cannot be opened right now. Retry."];
      setError(safe.includes(message) ? message.replace(/ Retry\.$/, "") : "This report could not be opened.");
    } finally { if (guard === generation) setLoading(false); }
  };
  return <ReportContext.Provider value={{ projectId: () => props.projectId, taskId: () => props.taskId, open: (id, caption) => { void read(id, caption); }, label }}>
    {props.children}
    <Modal open={!!target()} onClose={close} label="Worker report" class="ws-report-reader">
      <div class="dlg-h"><h2>{page()?.title ?? target()?.title ?? "Report"}</h2><button data-tooltip="Close report · Esc" class="ib" aria-label="Close report" onClick={close}><I n="x" /></button></div>
      <div class="dlg-b">
        <Show when={loading()}><LoadingStrip label="Loading report…" /></Show>
        <Show when={error()}><div role="alert">{error()} <button class="lnk" onClick={() => { const report = target(); if (report) void read(report.id, report.title); }}>Retry</button></div></Show>
        <Show when={page()}>{p => <>
          <div class="cap muted">{p().totalCharacters} characters</div>
          <ResultText text={p().markdown} />
        </>}</Show>
      </div>
    </Modal>
  </ReportContext.Provider>;
}
