import { batchMembers, isBatch, inputFacts, reportArgument, resultFacts, structuredText } from "./tool-details";
import "./tool-feed.css";
import { exactReportId, ReportContext, ReportLink, reportParts } from "./report-links";
import { LoadingBar } from "./skeleton";
import { createEffect, createMemo, createResource, createSignal, createUniqueId, For, mergeProps, on, onCleanup, Show, useContext, type JSX } from "solid-js";
import type { Activity, Check, EditDiffRef, EditDiffPage, CommandOutput, CommandOutputRead, CommandOutputRef } from "@cortex/workspace-domain";
import { CopySource } from "./message-copy";
import { useWs } from "./ctx";
import { I } from "./kit";
import { taskCheckout } from "./review-model";
import { FileContext, goToCode } from "./result-links";
import { normalizeRoots, relativePath, relativeText, truncatePath } from "./project-paths";
import { detailFailed, displayStep, editDiff, isToolName, isProjectRoot, PROJECT_ROOT, hasRecordedDetail, scriptCallViews, stepHasContent, type DisplayStep, type StepView } from "./tool-names";

/** Which folds and steps the owner opened. It lives above the rows, so no live update or redraw of a row can close one. */
export type OpenState = { is: (key: string) => boolean; toggle: (key: string) => void; clear: () => void };
export function createOpenState(): OpenState {
  const [open, setOpen] = createSignal<Record<string, boolean>>({});
  return { is: key => !!open()[key], toggle: key => setOpen(all => ({ ...all, [key]: !all[key] })), clear: () => setOpen({}) };
}

/** Defence in depth for recorded text: the runtime already redacts credentials before it retains a call, and this masks what still reads
 *  as one so a row never shows it: a credential-named JSON value, well-known secret formats (provider keys, tokens, private keys, JWTs,
 *  bearer/basic credentials) and `NAME=value` assignments. Only the value is masked; the rest stays as recorded. */
const COUNT_WORD = new Set(["count", "counts", "usage", "limit", "max", "min", "total", "budget", "used", "input", "output", "cached", "reasoning", "prompt", "completion"]);
/** Whole-word match on the field name (`apiKey`, `api_key`, `sudo-password`), so `graphRevision` or a token count is not a secret. */
export function isSecretName(name: string): boolean {
  const words = name.replace(/([a-z0-9])([A-Z])/g, "$1 $2").toLowerCase().split(/[^a-z0-9]+/).filter(Boolean);
  const has = (w: string) => words.includes(w);
  const pair = (a: string, b: string) => words.some((w, i) => w === a && words[i + 1] === b);
  return ["password", "passwd", "passphrase", "secret", "secrets", "authorization", "credential", "credentials", "apikey", "apikeys"].some(has)
    || (has("token") && !words.some(w => COUNT_WORD.has(w)))
    || ["api", "access", "private", "secret", "auth", "ssh", "signing"].some(a => pair(a, "key"))
    || pair("client", "secret") || pair("bearer", "token");
}
const MARKER = /^\[(?:REDACTED|HIDDEN_SECRET)/;
const VALUE = String.raw`"[^"\r\n]*"|'[^'\r\n]*'|[^\s'"]+`;
const NAME = String.raw`[A-Za-z0-9_]*(?:api[_-]?key|access[_-]?key|private[_-]?key|token|secret|password|passwd|credential|authorization)[A-Za-z0-9_]*`;
const assignment = (text: string, pattern: RegExp) => text.replace(pattern, (whole, name: string, sep: string, raw: string, offset: number) => {
  if (/^HIDDEN_SECRET$/i.test(name) && text[offset - 1] === "[") return whole;
  const q = raw[0] === '"' || raw[0] === "'" ? raw[0] : "";
  const inner = q ? (raw.length > 1 && raw.endsWith(q) ? raw.slice(1, -1) : raw.slice(1)) : raw;
  if (MARKER.test(inner) || (/token/i.test(name) && /^\d+$/.test(inner))) return whole;
  return `${name}${sep}${q}[REDACTED]${q}`;
});
export function maskSecrets(text: string): string {
  const walk = (value: unknown, key?: string): unknown => {
    if (key && isSecretName(key) && value !== null && typeof value !== "number" && typeof value !== "boolean") return "[REDACTED]";
    if (Array.isArray(value)) return value.map(v => walk(v));
    if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, walk(v, k)]));
    return value;
  };
  let out = text;
  if (text.trimStart()[0] === "{" || text.trimStart()[0] === "[") {
    try {
      const parsed = JSON.parse(text), masked = walk(parsed);
      if (JSON.stringify(masked) !== JSON.stringify(parsed)) out = JSON.stringify(masked, null, 2);
    } catch { out = text; }
  }
  // A bounded page can end inside JSON. Mask any complete credential field name even if the value has no closing quote.
  out = out.replace(/"([A-Za-z0-9_-]+)"(\s*:\s*)"((?:\\.|[^"\\])*)("?)/g, (whole, key: string, separator: string, value: string, end: string) =>
    isSecretName(key) && !MARKER.test(value) ? `"${key}"${separator}"[REDACTED]${end}` : whole);
  out = out
    .replace(/-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z ]*PRIVATE KEY-----|$)/g, "[REDACTED]")
    .replace(/\b(Bearer|Basic|Token)\s+([A-Za-z0-9._~+/=_-]{8,})/gi, (whole, scheme: string, value: string) =>
      MARKER.test(value) || (!/^bearer$/i.test(scheme) && !/[0-9=+/]/.test(value)) ? whole : `${scheme} [REDACTED]`);
  out = assignment(out, new RegExp(String.raw`\b(${NAME})(\s*[=:]\s*)(${VALUE})`, "gi"));
  out = assignment(out, new RegExp(String.raw`\b([A-Z][A-Z0-9_]*_KEYS?)(=)(${VALUE})`, "g"));
  return out
    .replace(/\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}|xox[abposr]-[A-Za-z0-9-]{10,}|sk-proj-[A-Za-z0-9_-]{16,}|sk-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})/g,
      value => /^sk-(?!proj-)/.test(value) && !/\d/.test(value) ? value : "[REDACTED]");
}

/** Technical identities stay in the recorded data. Tool prose links only to reports confirmed in this task. */
function ToolReport(props: { id: string; taskId: string; inert?: boolean }) {
  return <Show when={exactReportId.test(props.id)} fallback="Report">
    <ReportLink id={props.id} verifiedTask={props.taskId} inert={props.inert} />
  </Show>;
}

/** The folders a task's tool paths are shown from: its checkout, the project folder and every worktree of the project. Unknown: none. */
export function useProjectPaths(taskId: () => string | undefined) {
  const ws = useWs();
  const roots = createMemo(() => {
    const state = ws.store.state(), task = state.tasks.find(t => t.id === taskId());
    if (!task) return [] as string[];
    const repo = state.repos.find(r => r.projectId === task.projectId);
    return normalizeRoots([taskCheckout(state, task)?.path, state.projects.find(p => p.id === task.projectId)?.repository, ...(repo?.checkouts.map(c => c.path) ?? [])]);
  });
  return { roots, path: (p: string) => truncatePath(relativePath(p, roots())), text: (t: string) => relativeText(t, roots()) };
}

/** `keepPaths` leaves recorded output exactly as written; every other tool text shows project paths from the project root. */
export function ToolWords(props: { text?: string; taskId?: string; inert?: boolean; keepPaths?: boolean }) {
  const reader = useContext(ReportContext);
  const scope = () => props.taskId ?? reader?.taskId();
  const paths = useProjectPaths(scope);
  return <>{reportParts(props.keepPaths ? maskSecrets(props.text ?? "") : paths.text(maskSecrets(props.text ?? "")), id => {
    const task = scope();
    return task ? <ToolReport id={id} taskId={task} inert={props.inert} /> : "Report";
  })}</>;
}

/** Recorded output exactly as written: a long line scrolls sideways inside this box, never wraps or widens its column. Keys,
 *  the wheel with Shift and a trackpad all move it, so it is a named stop in the tab order. */
export function OutputBox(props: { label: string; class?: string; children: JSX.Element }) {
  return <div class={`ws-out ${props.class ?? "args"}`} tabIndex={0} role="region" aria-label={props.label}>{props.children}</div>;
}

/** An edit's changed lines, the same box wherever an edit opens. It is drawn only with lines in it, never as an empty box. */
export function DiffBox(props: { label: string; lines: string[] }) {
  return <Show when={props.lines.length > 0}><OutputBox label={props.label} class="diff">
    <For each={props.lines}>{line => line.startsWith("@@") ? <div class="h">{line}</div>
      : line.startsWith("+") ? <div class="a">{line}</div>
      : line.startsWith("-") ? <div class="d">−{line.slice(1)}</div>
      : <div>{line}</div>}</For>
  </OutputBox></Show>;
}

/** "+N −M" for an edit whose lines are known. */
export const EditCounts = (props: { add: number; del: number }) => <span class="tnum"><span class="add">+{props.add}</span> <span class="del">−{props.del}</span></span>;

/** Opens a step's file in the task's Code tab, or says why it cannot. The project root opens Code on its files. */
function useOpenFile(taskId: () => string) {
  const ws = useWs();
  const [error, setError] = createSignal("");
  const open = async (file?: string) => {
    const task = ws.store.state().tasks.find(t => t.id === taskId());
    if (!task || !file) return;
    const checkout = taskCheckout(ws.store.state(), task);
    if (!checkout) { setError("Checkout is unavailable. Reconnect and try again."); return; }
    if (isProjectRoot(file) || file.replace(/\/+$/, "") === checkout.path) { goToCode(ws, task.projectId, checkout.id, task.id); return; }
    let path = file;
    if (path.startsWith(checkout.path + "/")) path = path.slice(checkout.path.length + 1);
    if (path.startsWith("/") || path.split("/").includes("..")) { setError("This file is outside the task checkout."); return; }
    try {
      await ws.buffers.open(task.projectId, checkout.id, path);
      goToCode(ws, task.projectId, checkout.id, task.id, path);
    } catch { setError("The file could not be opened. Reconnect and try again."); }
  };
  return { open, error, source: () => { const task = ws.store.state().tasks.find(t => t.id === taskId()); return task ? { projectId: task.projectId, taskId: task.id, checkoutId: taskCheckout(ws.store.state(), task)?.id } : undefined; } };
}

/** Identical target, command and diff presentation wherever a step opens. */
export function StepDetail(props: { step: DisplayStep; taskId: string; metadataOnly?: boolean }) {
  const file = useOpenFile(() => props.taskId), error = file.error, open = () => file.open(props.step.path);
  const diff = createMemo(() => editDiff(props.step));
  const failure = () => { const reason = props.step.failure?.trim(); return reason && (structuredText(reason) ? "Tool reported a failure." : maskSecrets(reason)); };
  const paths = useProjectPaths(() => props.taskId);
  const shownPath = () => isProjectRoot(props.step.path) ? PROJECT_ROOT : maskSecrets(paths.path(props.step.path ?? ""));
  return <Show when={props.step.path || (!props.metadataOnly && (props.step.query || props.step.command)) || diff() || props.step.notice || props.step.batchNotice || failure()}><div class="ws-step-detail">
    <Show when={failure()}>{f => <div class="ws-step-failure st-bad" role="note"><ToolWords text={f()} taskId={props.taskId} /></div>}</Show>
    <Show when={props.step.batchNotice}><div class="cap"><ToolWords text={props.step.batchNotice} taskId={props.taskId} /></div></Show>
    <Show when={props.step.notice}><div class="cap st-warn"><ToolWords text={props.step.notice} taskId={props.taskId} /></div></Show>
    <Show when={props.step.path}><Show when={!isProjectRoot(props.step.path)} fallback={<button class="lnk ws-step-path" onClick={() => void open()} aria-label={`Open ${shownPath()} in Code`}>{shownPath()}</button>}><FileContext path={props.step.path!} source={file.source}><button class="lnk ws-step-path" data-tooltip={maskSecrets(props.step.path!)} onClick={() => void open()} aria-label={`Open ${shownPath()} in Code`}>{shownPath()}</button></FileContext></Show></Show>
    <Show when={error()}><div role="alert">{error()}</div></Show>
    <Show when={!props.metadataOnly && props.step.query}><div>Search <code>{maskSecrets(props.step.query!)}</code></div></Show>
    <Show when={!props.metadataOnly && props.step.command}><pre><code>{maskSecrets(props.step.command!)}</code></pre>
      <OutputBox label="Command output">{props.step.output || (props.step.status === "in_progress" || props.step.status === "pending" ? "Waiting for output…" : "No output was recorded.")}</OutputBox>
    </Show>
    <Show when={diff()}>{d => <DiffBox label="Edit" lines={d().lines.map(maskSecrets)} />}</Show>
  </div></Show>;
}

const TEXT_PREVIEW = 1000;
function RecordedText(props: { label: string; text?: string | null; missing: string; box?: string; partial?: boolean; loading?: boolean; raw?: boolean; full?: boolean }) {
  const [all, setAll] = createSignal(false);
  const long = () => !props.full && (props.text?.length ?? 0) > TEXT_PREVIEW;
  const shown = () => all() || !long() ? props.text : props.text!.slice(0, TEXT_PREVIEW) + "…";
  const content = () => props.raw ? shown() : <ToolWords keepPaths text={shown() ?? undefined} />;
  return <section aria-label={props.label}>
    <div class="ev-dh">{props.label}</div>
    <Show when={props.text != null} fallback={<Show when={props.loading} fallback={<div>{props.missing}</div>}><LoadingBar label={props.missing} /></Show>}>
      <Show when={props.text !== ""} fallback={<div>Recorded empty.</div>}>
        <Show when={props.label === "Input"} fallback={<OutputBox label={props.box ?? props.label}>{content()}</OutputBox>}>
          <pre class="args" role="region" tabIndex={0} aria-label="Input"><code>{content()}</code></pre>
        </Show>
      </Show>
      <div class="ws-step-acts">
        <Show when={long()}><button type="button" class="lnk" aria-expanded={all()} onClick={() => setAll(v => !v)}>{all() ? "Show preview" : "Show all retained text"}</button></Show>
        <CopySource text={props.text} label={`Copy ${props.label.toLowerCase()} (${props.partial ? "loaded text" : "retained text"})`} />
      </div>
    </Show>
  </section>;
}

/** Mount retained fields only after the reader explicitly asks for them. */
export function RecordedData(props: { input?: string; output?: string }) {
  const [open, setOpen] = createSignal(false);
  return <Show when={props.input !== undefined || props.output !== undefined}><div class="ws-recorded-data">
    <button class="lnk" type="button" aria-expanded={open()} onClick={() => setOpen(v => !v)}>{open() ? "Hide recorded data" : "Show recorded data"}</button>
    <Show when={open()}><div class="ws-step-detail ws-raw-fields">
      <Show when={props.input !== undefined}><RecordedText raw label="Input" text={maskSecrets(props.input!)} missing="" /></Show>
      <Show when={props.output !== undefined}><RecordedText raw label="Output" text={maskSecrets(props.output!)} missing="" /></Show>
    </div></Show>
  </div></Show>;
}

type ToolOutcome = { text: string; icon: string; tone: string; spin?: boolean };

function OutcomeIcon(props: { state: ToolOutcome; icon?: string; size?: 12 | 14 }) {
  return <span class="step-outcome" role="img" aria-label={maskSecrets(props.state.text)} data-tooltip=""><I n={props.icon ?? props.state.icon} s={props.size ?? 12}
    class={props.state.tone + (props.state.spin ? " spin" : "")} /></span>;
}

function batchIcon(outcome: string, failed: boolean): ToolOutcome {
  if (failed) return { text: maskSecrets(outcome), icon: "x-circle", tone: "st-bad" };
  const icon = ({ Returned: "check-circle", "More pages": "file", "Read image separately": "file", Deferred: "clock", "Did not run": "stop" } as Record<string, string>)[outcome] ?? "question";
  return { text: outcome, icon, tone: outcome === "Returned" ? "st-ok" : "st-warn" };
}

function BatchDetail(props: { step: DisplayStep; taskId: string; input?: string; output?: string; pending: boolean }) {
  const file = useOpenFile(() => props.taskId);
  const paths = useProjectPaths(() => props.taskId);
  const items = createMemo(() => batchMembers({ ...props.step, input: props.input, output: props.output }));
  return <div class="ws-batch-detail">
    <Show when={items().length} fallback={<div class="cap">{props.pending ? "Waiting for read details…" : "Individual read details were not recorded."}</div>}>
      <ul class="ws-batch-steps" aria-label="Batch reads">
        <For each={items()}>{member => <li>
          <span class="ws-batch-action"><OutcomeIcon state={batchIcon(member.outcome, member.failed)} />{maskSecrets(member.action)}</span>
          <Show when={member.path} fallback={<span class="ws-member-target"><Show when={member.reportId} fallback={<code><ToolWords text={member.target} taskId={props.taskId} /></code>}>{id => <ToolReport id={id()} taskId={props.taskId} />}</Show></span>}>{path =>
            <button type="button" class="lnk ws-batch-path" data-tooltip={maskSecrets(path())} onClick={() => void file.open(path())}>{isProjectRoot(path()) ? PROJECT_ROOT : maskSecrets(paths.path(path()))}</button>
          }</Show>
        </li>}</For>
      </ul>
    </Show>
    <Show when={file.error()}><div role="alert">{file.error()}</div></Show>
    <StepDetail step={props.step} taskId={props.taskId} metadataOnly />
    <RecordedData input={props.input} output={props.output} />
  </div>;
}

type CapturedPage = Extract<CommandOutput["output"], { state: "available" }>;

function commandLine(args?: string[] | null) {
  return args?.map(arg => /^[a-z0-9_@%+=:,./-]+$/i.test(arg) ? arg : "'" + arg.replaceAll("'", "'\\''") + "'").join(" ");
}

/** Mounted only while the owner has opened this exact command. Pages never enter history. */
function CommandDetail(props: { request: CommandOutputRead; pending: boolean; read: (request: CommandOutputRead) => Promise<CommandOutput> }) {
  const [receipt, setReceipt] = createSignal<CommandOutput>();
  const [page, setPage] = createSignal<CapturedPage>();
  const [text, setText] = createSignal("");
  const [decoding, setDecoding] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [failed, setFailed] = createSignal(false);
  let generation = 0;
  let decoder: TextDecoder | undefined;
  onCleanup(() => { generation++; });

  const load = async (offset?: number) => {
    const run = ++generation;
    setBusy(true);
    setFailed(false);
    try {
      const result = await props.read(offset === undefined ? props.request : { ...props.request, offset });
      if (run !== generation) return;
      const out = result.output;
      if (out.state !== "available") {
        setReceipt(result);
        setPage(undefined);
        setText("");
        return;
      }
      const bytes = out.encoding === "base64" ? Uint8Array.from(atob(out.chunk), c => c.charCodeAt(0)) : new TextEncoder().encode(out.chunk);
      if (out.offset !== (offset ?? 0) || bytes.length !== out.byteLength ||
          out.offset + out.byteLength > out.totalBytes ||
          (out.nextOffset === null ? out.offset + out.byteLength !== out.totalBytes
            : out.byteLength === 0 || out.nextOffset !== out.offset + out.byteLength || out.nextOffset >= out.totalBytes) ||
          (offset !== undefined && out.totalBytes !== page()?.totalBytes)) throw new Error("Invalid command output page");
      if (offset === undefined || !decoder) decoder = new TextDecoder("utf-8", { ignoreBOM: true });
      const chunk = decoder.decode(bytes, { stream: out.nextOffset !== null });
      setText(previous => offset === undefined ? chunk : previous + chunk);
      setDecoding(previous => (offset !== undefined && previous) || out.encoding === "base64");
      setPage(out);
      setReceipt(result);
    } catch {
      if (run === generation) setFailed(true);
    } finally {
      if (run === generation) setBusy(false);
    }
  };
  // Snapshot updates rebuild the step's props even while the command is still running.
  // Read once on open and once on settlement, not on every refresh of those facts.
  const pending = createMemo(() => props.pending);
  createEffect(on(pending, (running, wasRunning) => {
    if (wasRunning === undefined || (wasRunning && !running && !page())) void load();
  }));

  const input = () => {
    const r = receipt();
    if (!r || (r.argv === null && r.cwd === null)) return undefined;
    return JSON.stringify({ argv: r.argv ?? undefined, cwd: r.cwd ?? undefined }, null, 2);
  };
  const nextOffset = () => page()?.nextOffset;
  return <div class="ws-step-detail">
    <RecordedText raw full label="Input" text={receipt()?.argv ? maskSecrets(commandLine(receipt()!.argv)!) : undefined} loading={busy() && !receipt()} missing={receipt() || !busy() ? "No input was recorded." : "Loading command input…"} />
    <Show when={receipt()?.cwd}>{cwd => <div class="ws-command-dir">Directory <code>{maskSecrets(cwd())}</code></div>}</Show>
    <Show when={receipt()}>{r => <div>
      Command {r().status}{r().exitCode !== null ? `, exit ${r().exitCode}` : ""}{r().signal !== null ? `, signal ${r().signal}` : ""}
    </div>}</Show>
    <RecordedText label="Output" box="Command output" text={page() && (text() || page()!.totalBytes === 0) ? maskSecrets(text()) : undefined} partial={nextOffset() != null} loading={busy() && !receipt()}
      missing={failed() ? "Command output could not be loaded." : receipt()?.output.state === "pending" && (pending() || busy()) ? "Waiting for output…" : busy() ? "Loading command output…" : page() ? "Load more bytes to decode the output." : "Command output is unavailable."} />
    <RecordedData input={input()} />
    <Show when={page()}>{p => <>
      <div>{p().offset + p().byteLength} of {p().totalBytes} retained bytes loaded.</div>
      <Show when={p().truncated || !p().captureComplete}><div class="st-warn">{p().truncated ? "Output capture was truncated." : "Output capture is incomplete."}</div></Show>
      <Show when={decoding()}><div>Shown as UTF-8 text; invalid bytes are replaced.</div></Show>
    </>}</Show>
    <Show when={page() && failed()}><div role="alert">More output could not be loaded. Only previously loaded text is shown.</div></Show>
    <Show when={busy() && page() && nextOffset() != null}><LoadingBar label="Loading more output…" /></Show>
    {/* The button keeps its place while a read runs, so the rows under it do not move. */}
    <Show when={failed() || nextOffset() != null || receipt()?.output.state === "pending"}>
      <button type="button" class="lnk" disabled={busy()} onClick={() => void load(nextOffset() ?? undefined)}>
        {failed() ? "Retry output read" : nextOffset() != null ? "Load more output" : "Refresh output"}
      </button>
    </Show>
  </div>;
}

function ToolDetail(props: { view: StepView; taskId: string; args?: string; output?: string; tail?: string; active?: boolean; pending?: boolean; commandRef?: CommandOutputRef; fallbackCommand?: string }) {
  const ws = useWs();
  const step = () => props.view.detail;
  const ref = () => props.commandRef ?? step()?.commandOutputRef;
  const pending = () => props.active !== false && (props.pending || /^(pending|in_progress)$/.test(step()?.status ?? ""));
  const read = ws.store.readCommandOutput;
  const request = createMemo(() => {
    const task = ws.store.state().tasks.find(t => t.id === props.taskId), command = ref();
    return task && command && read && ws.shell.kind === "desktop"
      ? JSON.stringify({ projectId: task.projectId, taskId: task.id, ...command }) : undefined;
  });
  const fromTail = () => step()?.output === undefined && props.output === undefined && props.tail !== undefined;
  const output = () => { const text = step()?.output ?? props.output ?? props.tail; return text === undefined ? undefined : maskSecrets(text); };
  const structured = createMemo(() => structuredText(output()));
  const facts = createMemo(() => resultFacts(structured()?.value));
  const command = () => step()?.command ?? props.fallbackCommand;
  const rawInput = () => step()?.input ?? (!displayStep(props.args) ? props.args : undefined);
  const parsedInput = createMemo(() => structuredText(rawInput()));
  const script = () => { const v = parsedInput()?.value as Record<string, unknown> | undefined; return typeof v?.code === "string" ? v.code : typeof v?.script === "string" ? v.script : undefined; };
  const report = () => reportArgument(step());
  const plainInput = () => command() ?? (!parsedInput() ? rawInput() : undefined)
    ?? (!step()?.script && !report() && !step()?.path ? props.view.target || undefined : undefined);
  const inputSummary = createMemo(() => inputFacts(parsedInput()?.value).filter(([, value]) => value !== plainInput()?.slice(0, 200)));
  const batch = () => isBatch(step()?.title) || isBatch(props.view.source);
  return <>
    <Show when={!batch() && step()}>{d => <StepDetail step={d()} taskId={props.taskId} metadataOnly />}</Show>
    <Show when={request()} keyed fallback={<Show when={batch()} fallback={<div class="ws-step-detail">
      <Show when={report()}>{id => <span><ToolReport id={id()} taskId={props.taskId} /></span>}</Show>
      <Show when={!command() && script()}>{code => <RecordedText label="Code" text={maskSecrets(code())} missing="" />}</Show>
      <Show when={inputSummary().length && !batch()}><dl class="ws-result-facts"><For each={inputSummary()}>{pair => <><dt>{pair[0]}</dt><dd><Show when={pair[0] === "Report"} fallback={<ToolWords text={pair[1]} taskId={props.taskId} />}><ToolReport id={pair[1]} taskId={props.taskId} /></Show></dd></>}</For></dl></Show>
      <Show when={plainInput() !== undefined}><RecordedText raw full label="Input" text={maskSecrets(plainInput()!)} missing="" /></Show>
      <Show when={!plainInput() && !rawInput() && !props.view.target && !step()?.ref && !step()?.path}><div class="cap">No input was recorded.</div></Show>
      <Show when={structured() && !ref()} fallback={<RecordedText label="Output" box={props.view.kind === "shell" ? "Command output" : undefined}
        text={ref() ? undefined : output()} missing={ref() ? "Command output is unavailable here." : pending() ? "Waiting for output…" : "No output was recorded."} />}>
        <Show when={facts().length} fallback={<div class="cap">{structured()?.value === undefined ? "Only a partial or unreadable result was recorded." : "Structured result recorded."}</div>}>
          <dl class="ws-result-facts"><For each={facts()}>{pair => <><dt>{pair[0]}</dt><dd><Show when={pair[0] === "Report"} fallback={<ToolWords text={pair[1]} taskId={props.taskId} />}><ToolReport id={pair[1]} taskId={props.taskId} /></Show></dd></>}</For></dl>
        </Show>
      </Show>
      <Show when={!ref() && fromTail()}><div class="cap">Recorded command tail only.</div></Show>
      <RecordedData input={structuredText(rawInput()) ? rawInput() : undefined} output={structured() && !ref() ? output() : undefined} />
    </div>}>
      <BatchDetail step={step() ?? {}} taskId={props.taskId} input={rawInput()} output={output()} pending={!!pending()} />
    </Show>}>{key => <CommandDetail request={JSON.parse(key)} pending={pending()} read={read!} />}</Show>
  </>;
}

function HistoricalEdit(props: { taskId: string; path: string; reference?: EditDiffRef }) {
  const ws = useWs();
  const task = () => ws.store.state().tasks.find(t => t.id === props.taskId);
  const [lines, setLines] = createSignal<string[]>([]), [cursor, setCursor] = createSignal<number | null>(null);
  const [kind, setKind] = createSignal<EditDiffPage["kind"]>("unavailable"), [partial, setPartial] = createSignal(false);
  const [loading, setLoading] = createSignal(false), [error, setError] = createSignal(false);
  const [current, setCurrent] = createSignal<{ lines: string[]; reason: string }>(), [loadingCurrent, setLoadingCurrent] = createSignal(false);
  const request = createMemo(() => {
    const t = task(), ref = props.reference;
    return t && ref && ws.store.readEditDiff ? JSON.stringify({ projectId: t.projectId, taskId: t.id, path: props.path, ...ref }) : undefined;
  });
  let generation = 0;
  onCleanup(() => { generation++; });
  const load = async (offset?: number) => {
    const key = request();
    if (!key || !ws.store.readEditDiff) return;
    const run = generation;
    setLoading(true); setError(false);
    try {
      const page = await ws.store.readEditDiff({ ...JSON.parse(key), offset });
      if (run !== generation) return;
      if (!Array.isArray(page.lines) || !["patch", "replacements", "unavailable"].includes(page.kind) ||
          page.lines.length > 100 || !page.lines.every(line => typeof line === "string" && line.length <= 6100) ||
          (offset && page.kind !== kind()) ||
          (page.nextOffset !== null && (!page.lines.length || page.nextOffset !== (offset ?? 0) + page.lines.length))) throw Error();
      const safe = page.lines.map(maskSecrets);
      setLines(previous => offset ? [...previous, ...safe] : safe); setCursor(page.nextOffset); setKind(page.kind); setPartial(page.partial);
    } catch { if (run === generation) setError(true); }
    finally { if (run === generation) setLoading(false); }
  };
  createEffect(on(request, () => {
    generation++; setLines([]); setCursor(null); setKind("unavailable"); setPartial(false); setCurrent(undefined); setLoadingCurrent(false);
    void load();
  }));
  const checkout = () => { const t = task(); return t && taskCheckout(ws.store.state(), t); };
  const checkoutVersion = createMemo(() => {
    const c = checkout();
    return c && !c.unavailable ? JSON.stringify([c.id, c.branch, c.path]) : undefined;
  });
  createEffect(on(checkoutVersion, () => setCurrent(undefined), { defer: true }));
  const showCurrent = async () => {
    const t=task(), read=ws.store.readCheckoutFileDiff;
    if (!t || !read) return;
    const run=generation;
    setLoadingCurrent(true);
    try {
      if (!checkout()) await ws.store.refreshProjectFacts(t.projectId, true, t.id);
      const c=checkout();
      if (!c || c.unavailable) throw Error();
      const version = checkoutVersion();
      const files = await read(t.projectId, c.id, props.path);
      if (run !== generation || version !== checkoutVersion()) return;
      const lines=files.flatMap(f=>f.hunks.flatMap(h=>[h.header,...h.lines.map(l=>({ctx:" ",add:"+",del:"-"}[l.kind])+l.text)])).map(maskSecrets);
      setCurrent({lines,reason:files.some(f=>!f.hunks.length) ? "Git did not provide all changed lines." : lines.length ? "" : "No change for this file in the current Git snapshot."});
    } catch { if(run===generation) setCurrent({lines:[],reason:"The current checkout could not be read."}); }
    finally { if(run===generation) setLoadingCurrent(false); }
  };
  return <div class="ws-history-edit">
    <Show when={lines().length}><Show when={kind()==="replacements"}><div class="cap">Recorded replacements, in order</div></Show>
      <DiffBox label="Edit" lines={lines()} /></Show>
    <Show when={loading()}><LoadingBar label="Loading recorded changes…" /></Show>
    <Show when={error()}><div class="cap">The historical edit could not be read.</div></Show>
    <Show when={!loading() && (cursor() !== null || error())}><button type="button" class="lnk" onClick={()=>void load(cursor() ?? undefined)}>{error() ? "Retry historical diff" : "Load more changed lines"}</button></Show>
    <Show when={partial()}><div class="cap">The retained edit preview is partial.</div></Show>
    <Show when={!loading() && !lines().length && !error()}><div class="cap">Changed lines were not recorded for this edit.</div></Show>
    <Show when={(!lines().length || partial()) && !loading() && task() && ws.store.readCheckoutFileDiff}>
      <button type="button" class="lnk" disabled={loadingCurrent()} aria-expanded={!!current()} onClick={()=>current() ? setCurrent(undefined) : void showCurrent()}>
        {current() ? "Hide current checkout diff" : "Show current checkout diff"}</button>
      <Show when={current()}>{data=><div><div class="cap">Current checkout · {checkout()?.branch}</div><DiffBox label="Current checkout diff" lines={data().lines} />{data().reason}</div>}</Show>
    </Show>
  </div>;
}

/** Whole steps already read, by row, so opening a step again costs nothing: bounded by entries and by characters. */
const WHOLE_ENTRIES = 64, WHOLE_CHARS = 4_000_000;
const wholeSteps = new Map<string, { step: Promise<DisplayStep>; chars: number }>();
let wholeChars = 0;
function wholeStep(read: (projectId: string, taskId: string, rowSeq: number) => Promise<string>, projectId: string, taskId: string, rowSeq: number): Promise<DisplayStep> {
  const key = `${projectId}\n${taskId}\n${rowSeq}`, held = wholeSteps.get(key);
  if (held) { wholeSteps.delete(key); wholeSteps.set(key, held); return held.step; }
  const entry = { chars: 0, step: read(projectId, taskId, rowSeq).then(text => {
    const step = displayStep(text);
    if (!step) throw new Error("The service returned an unreadable step.");
    entry.chars = text.length; wholeChars += text.length;
    while (wholeSteps.size > WHOLE_ENTRIES || wholeChars > WHOLE_CHARS) {
      const [oldest] = wholeSteps.keys();
      if (oldest === key) break;
      wholeChars -= wholeSteps.get(oldest)!.chars; wholeSteps.delete(oldest);
    }
    return step;
  }, error => { wholeSteps.delete(key); throw error; }) };
  wholeSteps.set(key, entry);
  return entry.step;
}
/** Forgets the whole steps read (tests). */
export function clearWholeSteps() { wholeSteps.clear(); wholeChars = 0; }

/** Edits reveal historical lines and use the path menu for navigation. Other tools reveal their recorded evidence. */
export function StepRow(outer: { view: StepView; taskId: string; outcome?: ToolOutcome; status?: JSX.Element; editLines?: string[]; editRef?: EditDiffRef; content?: () => JSX.Element; extra?: JSX.Element; hasExtra?: boolean; args?: string; output?: string; tail?: string; active?: boolean; pending?: boolean; commandRef?: CommandOutputRef; fallbackCommand?: string; state: OpenState; stateKey: string }) {
  // A step the conversation read left its input and output out of (compact) is read whole when it is opened, once per row.
  const store = useWs().store;
  const stub = () => outer.view.detail?.lazy && outer.view.detail.rowSeq !== undefined ? outer.view.detail : undefined;
  const [retry, setRetry] = createSignal(0);
  const [whole] = createResource(
    () => { const d = stub(), task = store.state().tasks.find(t => t.id === outer.taskId); return d && task && store.readStepText && outer.state.is(outer.stateKey) ? { projectId: task.projectId, taskId: task.id, rowSeq: d.rowSeq!, retry: retry() } : undefined; },
    ({ projectId, taskId, rowSeq }) => wholeStep(store.readStepText!, projectId, taskId, rowSeq));
  const loaded = () => whole.state === "ready" || whole.state === "refreshing" ? whole.latest : undefined;
  const props = mergeProps(outer, { get view(): StepView {
    const d = stub(), full = loaded();
    if (!d || !full) return outer.view;
    const { lazy: _lazy, rowSeq: _rowSeq, ...rest } = d;
    return { ...outer.view, detail: { ...rest, ...full, lazy: undefined, rowSeq: undefined } };
  } });
  const waiting = createMemo(() => !!stub() && !loaded());
  const open = () => props.state.is(props.stateKey);
  const detail = () => props.view.detail;
  const scriptCalls = createMemo(() => {
    const d = detail();
    return d?.script ? scriptCallViews(d) : [];
  });
  const detailId = createUniqueId();
  const editPath = () => props.view.kind === "edit" ? detail()?.path : undefined;
  const legacyEdit = () => props.view.kind === "edit" && props.output !== undefined && !displayStep(props.args);
  const recorded = () => hasRecordedDetail(props.view) || legacyEdit();
  const expandable = () => props.content !== undefined || !!editPath() || !!props.editLines?.length || recorded() || (!!detail() && stepHasContent(detail()!)) || !!props.hasExtra;
  // Plain reads open the current file. Edits keep their historical diff on the primary action.
  const file = useOpenFile(() => props.taskId);
  const paths = useProjectPaths(() => props.taskId);
  const linked = () => !expandable() && !!detail()?.path && (props.view.kind === "read" || props.view.kind === "edit");
  const report = () => reportArgument(detail());
  const label = () => {
    if (props.view.kind === "shell" && props.view.label === "Shell" && detail()?.status === "completed" && !detailFailed(detail())) return "Ran";
    if (editPath() && props.view.label === "Edit") {
      if (detailFailed(detail())) return "Edit";
      if (detail()?.status === "completed") return "Edited";
    }
    return report() && props.view.label.endsWith(": " + report()) ? props.view.label.slice(0, -report()!.length - 2) : props.view.label;
  };
  const outcome = (): ToolOutcome | undefined => {
    if (props.outcome) return props.outcome;
    if (detailFailed(detail())) return { text: "Failed", icon: "x-circle", tone: "st-bad" };
    if (detail()?.batchNotice) return { text: "More to read", icon: "alert", tone: "st-warn" };
    switch (detail()?.status) {
      case "completed": return { text: "Completed", icon: "check-circle", tone: "st-ok" };
      case "in_progress": return props.active === false ? undefined : { text: "Running", icon: "loader", tone: "st-run", spin: true };
      case "pending": return props.active === false ? undefined : { text: "Pending", icon: "clock", tone: "st-idle" };
    }
  };
  // The row's words are its target (a path, a command, a report). A call with none shows its name after the icon, never an empty row.
  const nameShown = () => !report() && !props.view.target.trim();
  const ordinaryRow = () => <>
    <Show when={outcome()} fallback={<I n={props.view.icon} s={14} class="faint" />}>{state =>
      <OutcomeIcon state={state()} size={14} icon={state().tone === "st-ok" ? props.view.icon : state().icon} />
    }</Show>
    <span class={nameShown() ? "step-l step-t" : "step-l ws-sr"}><ToolWords text={label().trim() || "Tool"} taskId={props.taskId} inert /></span>
    <Show when={report()}>{id => <span class="step-t"><ToolReport id={id()} taskId={props.taskId} inert /></span>}</Show>
    <Show when={props.view.target.trim() && props.view.target !== report()}>
      <Show when={linked()} fallback={<span class="step-t" data-tooltip={maskSecrets(props.view.target)}><ToolWords text={props.view.target} taskId={props.taskId} inert /></span>}>
        <FileContext path={detail()!.path!} source={file.source}><button class="lnk step-t" data-tooltip={maskSecrets(props.view.target)} onClick={() => void file.open(detail()?.path)} aria-label={`Open ${maskSecrets(paths.path(props.view.target))} in Code`}>{maskSecrets(paths.path(props.view.target))}</button></FileContext>
      </Show>
    </Show>
    <Show when={props.status}><span class="step-r">{props.status}</span></Show>
  </>;
  // Keep the outcome on the wrapper. A completed script does not prove that
  // each conditional call ran, or that each nested operation succeeded.
  const row = () => <Show when={scriptCalls().length} fallback={ordinaryRow()}>
    <span class="ws-script-calls">
      <For each={scriptCalls()}>{call => {
        const target = call.target || (call.kind === "read" ? "Path unavailable" : "");
        return <span>
          <I n={call.icon} s={14} class="faint" />
          <span class={target && !open() ? "step-l ws-sr" : "step-l step-t"}><ToolWords text={call.label} taskId={props.taskId} inert /></span>
          <Show when={target}>
            <span class="step-t ws-script-target" data-tooltip={`${maskSecrets(call.label)} · ${maskSecrets(target)}`}>
              <ToolWords text={target} taskId={props.taskId} inert />
            </span>
          </Show>
          <Show when={!call.confirmed}><span class="step-r" data-tooltip="Unconfirmed">
            <Show when={!open()}><I n="question" s={14} class="faint" /></Show>
            <span classList={{ "ws-sr": !open() }}>Unconfirmed</span>
          </span></Show>
        </span>;
      }}</For>
    </span>
    <Show when={outcome()}>{state => <Show when={state().tone !== "st-ok"} fallback={<span class="ws-sr">Script · {state().text}</span>}>
      <OutcomeIcon state={{ ...state(), text: `Script · ${state().text}` }} size={14} />
    </Show>}</Show>
    <Show when={props.status}><span class="step-r">{props.status}</span></Show>
  </Show>;
  const toggle = () => <button type="button" class="ev-toggle step-row" aria-expanded={open()} aria-controls={open() ? detailId : undefined} onClick={() => props.state.toggle(props.stateKey)}>
    <I n={open() ? "chevron-down" : "chevron-right"} s={12} class="faint" />{row()}
  </button>;
  const lines = () => props.editLines?.length ? props.editLines : detail() ? editDiff(detail()!)?.lines : undefined;
  const showRecordedEdit = createMemo(() => props.view.kind === "edit" && (!!lines()?.length || (!!editPath() && !legacyEdit())));
  const failureText = () => {
    const reason = detail()?.failure?.trim();
    return reason && (structuredText(reason) ? "Tool reported a failure." : reason);
  };
  const body = () => {
    if (props.content) return props.content();
    if (waiting()) return whole.error
      ? <div class="ws-step-detail"><div class="cap st-warn" role="alert">This step's output could not be loaded.</div><button type="button" class="lnk" onClick={() => setRetry(n => n + 1)}>Retry</button></div>
      : <div class="ws-step-detail"><LoadingBar label="Loading this step…" /></div>;
    if (showRecordedEdit()) return <div class="ws-step-detail">
      <Show when={editPath()}>{path => <RecordedText raw full label="Input" text={maskSecrets(paths.path(path()))} missing="" />}</Show>
      <Show when={failureText()}>{reason => <div class="ws-step-failure st-bad"><ToolWords text={reason()} taskId={props.taskId} /></div>}</Show>
      <Show when={detail()?.notice}>{notice => <div class="cap"><ToolWords text={notice()} taskId={props.taskId} /></div>}</Show>
      <Show when={lines()?.length} fallback={<HistoricalEdit taskId={props.taskId} path={editPath()!} reference={props.editRef ?? (detail()?.callId && !detailFailed(detail()) ? { callId: detail()!.callId! } : undefined)} />}>
        <DiffBox label={editPath() ? "Edit" : "Diff"} lines={lines()!.map(maskSecrets)} />
      </Show>
    </div>;
    return <Show when={recorded()} fallback={<Show when={detail()}>{d => <StepDetail step={d()} taskId={props.taskId} />}</Show>}>
      <ToolDetail view={props.view} taskId={props.taskId} args={props.args} output={props.output} tail={props.tail}
        active={props.active} pending={props.pending} commandRef={props.commandRef} fallbackCommand={props.fallbackCommand} />
    </Show>;
  };
  return <div class="step tool-step">
    <Show when={expandable()} fallback={<><div class="step-row" tabIndex={linked() ? undefined : 0}>{row()}</div><Show when={file.error()}><div class="step-sub" role="alert">{file.error()}</div></Show></>}>
      <Show when={editPath()} fallback={toggle()}>{path =>
        <FileContext path={path()} source={file.source}>{toggle()}</FileContext>
      }</Show>
    </Show>
    <Show when={open() && expandable()}><div class="step-sub" id={detailId}>
      <div class="cap muted"><Show when={scriptCalls().length} fallback={<ToolWords text={label()} taskId={props.taskId} inert />}>
        Script<Show when={outcome()}>{state => <> · {maskSecrets(state().text)}</>}</Show>
      </Show></div>
      {body()}
      {props.extra}
    </div></Show>
  </div>;
}

type EvidenceStepProps = { taskId: string; state: OpenState; stateKey: string };

/** A worker's result can name an edited path and counts even when no historical lines were retained. */
export function RecordedEditStep(props: EvidenceStepProps & { path: string; add?: number; del?: number; lines?: string[]; editRef?: EditDiffRef; label?: string; failed?: boolean }) {
  return <StepRow view={{kind: "edit", label: props.label ?? "Edited", icon: "pencil", target: props.path, detail: {path: props.path}}}
    taskId={props.taskId} state={props.state} stateKey={props.stateKey} outcome={props.failed ? {text: "Failed", icon: "x-circle", tone: "st-bad"} : undefined} editLines={props.lines} editRef={props.editRef}
    status={props.add !== undefined && props.del !== undefined ? <EditCounts add={props.add} del={props.del} /> : undefined} />;
}

/** The check's own output and source stay attached to this check even when a later attempt ran the same command. */
export function VerificationStep(props: EvidenceStepProps & { check: Check; activity?: Activity }) {
  const check = () => props.check;
  const detail = createMemo(() => displayStep(props.activity?.args));
  const ref = () => props.activity?.commandOutputRef ?? detail()?.commandOutputRef;
  const command = () => detail()?.command ?? (props.activity?.command && !isToolName(props.activity.text) ? props.activity.text : undefined) ?? commandLine(check().command);
  const recordedOutput = () => detail()?.output ?? props.activity?.output ?? check().output;
  const label = () => check().running ? "Shell" : command() && (check().outcome === "failed" || check().outcome === "passed") ? "Ran" : "Check";
  const outcome = () => check().running ? "Running" : ({ passed: "Passed", failed: "Failed", not_run: "Not run", unverified: "Unverified" })[check().outcome];
  const body = () => <div class="ws-step-detail">
    <div>{outcome()}<Show when={check().source}> · {check().source === "runtime" ? "Recorded by runtime" : "Reported by worker"}</Show></div>
    <Show when={command() && check().name !== command()}><div><ToolWords text={check().name} taskId={props.taskId} /></div></Show>
    <Show when={check().cwd}><div>Directory <code>{maskSecrets(check().cwd!)}</code></div></Show>
    <Show when={!ref() && command()}>{text => <RecordedText raw full label="Input" text={maskSecrets(text())} missing="" />}</Show>
    <Show when={!ref() && (check().exitCode ?? props.activity?.command?.exit) != null}><div>Exit {check().exitCode ?? props.activity?.command?.exit}</div></Show>
    <Show when={check().detail}><div><ToolWords text={check().detail} taskId={props.taskId} /></div></Show>
    <Show when={ref()} fallback={<>
      <RecordedText label="Output" box="Command output" text={recordedOutput() !== undefined ? maskSecrets(recordedOutput()!) : props.activity?.command?.tail ? maskSecrets(props.activity.command.tail) : undefined}
        missing={check().running ? "Waiting for output…" : "No output was recorded."} />
      <Show when={recordedOutput() === undefined && props.activity?.command?.tail}><div class="cap">Recorded command tail only.</div></Show>
    </>}><ToolDetail taskId={props.taskId} view={{kind: "shell", label: "Ran", icon: "terminal", target: command() ?? check().name, detail: null}}
      fallbackCommand={command()} commandRef={ref()} pending={!!check().running} /></Show>
  </div>;
  return <StepRow view={{ kind: "shell", label: label(), icon: "terminal", target: command() ?? check().name, detail: null }}
    taskId={props.taskId} state={props.state} stateKey={props.stateKey} content={body}
    outcome={{ text: outcome(), icon: check().running ? "loader" : ({ passed: "check-circle", failed: "x-circle", not_run: "stop", unverified: "question" })[check().outcome],
      spin: !!check().running, tone: check().running ? "st-run" : ({ passed: "st-ok", failed: "st-bad", not_run: "st-idle", unverified: "st-warn" })[check().outcome] }} />;
}

/** A turn's tool calls as one collapsed line that opens on its steps. The same block in Conversation and in a worker's feed. */
export function Fold(props: { text: string; open: boolean; onToggle: () => void; loading?: boolean; right?: JSX.Element; children: () => JSX.Element }) {
  return <div class="fold-block">
    <div class="fold-h">
      <button class="fold" aria-expanded={props.open ? "true" : "false"} onClick={() => props.onToggle()}>
        <I n={props.open ? "chevron-down" : "chevron-right"} s={14} />
        <Show when={props.loading}><I n="loader" s={12} class="spin ws-wait" /></Show>
        <span class="fold-t"><ToolWords text={props.text} inert /></span>
      </button>
      <Show when={props.right}><span class="fold-r">{props.right}</span></Show>
    </div>
    <Show when={props.open}><div class="steps">{props.children()}</div></Show>
  </div>;
}

/** Steps of a Conversation fold, as the feed recorded them. */
export function TextSteps(props: { steps: string[]; taskId: string; view: (step: string) => StepView; state: OpenState; scope: string }) {
  // A step's recorded text changes with every status update; its call id does not.
  const ids = createMemo(() => props.steps.map((step, i) => displayStep(step)?.callId || `${i}:${step}`), undefined, { equals: (a, b) => a.length === b.length && a.every((id, i) => id === b[i]) });
  const steps = createMemo(() => new Map(props.steps.map((step, i) => [displayStep(step)?.callId || `${i}:${step}`, step])));
  return <For each={ids()}>{id => {
    const step = () => steps().get(id) ?? "";
    const detail = createMemo(() => displayStep(step()));
    const diff = createMemo(() => { const d = detail(); return d ? editDiff(d) : null; });
    return <StepRow view={props.view(step())} taskId={props.taskId} state={props.state} stateKey={`${props.scope}:${id}`}
      status={diff() ? <EditCounts add={diff()!.add} del={diff()!.del} /> : undefined} />;
  }}</For>;
}
