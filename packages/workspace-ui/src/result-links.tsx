import { isSheetScrim } from "./sheet-gesture";
import { createContext, createEffect, createMemo, createSignal, createUniqueId, onCleanup, onMount, Show, useContext, type JSX } from "solid-js";
import { Dynamic, Portal } from "solid-js/web";
import type { WorkspaceCommand } from "@cortex/workspace-domain";
import { WsContext, type Ws } from "./ctx";
import { Keyed, keepInside, place, placeFocus, Pop } from "./kit";
import { selectManualField, writeClipboard } from "./message-copy";
import { suppressSelectionClick } from "./link-selection";
import { checkoutFiles, repoOf, taskCheckout } from "./review-model";

export type ResultTarget = { kind: "url"; url: string } | { kind: "file"; path: string; line?: number; column?: number } | { kind: "reveal"; path: string };
type LinkScope = { projectId: string; taskId?: string; checkoutId?: string; projectCode?: boolean };
export const ResultScope = createContext<() => LinkScope | undefined>();

type FileReference = { path: string; line?: number; column?: number; /** Ambiguous prose: a link only if the checkout lists the exact file. */ tentative?: boolean };
const controls = /[\u0000-\u001f\u007f]/;
const scheme = /^[a-z][a-z\d+.-]*:/i;

/** A numeric line suffix is not a URI scheme. Keep prose detection stricter than an explicit Markdown destination. */
export function fileReference(value: string, explicit = false): FileReference | undefined {
  const match = /^(.+?)(?::(\d+)(?::(\d+))?|#L(\d+))?$/.exec(value);
  if (!match) return;
  const [, path, line, column, fragment] = match;
  if (!path || scheme.test(path) || path.startsWith("//") || path.endsWith("/") || controls.test(path) || /[\\<>]/.test(path)) return;
  const evidence = explicit ? "sure" : proseReference(path, !!(line || fragment));
  if (!evidence) return;
  const positive = (n?: string) => n && Number.isSafeInteger(Number(n)) && Number(n) > 0 ? Number(n) : undefined;
  return { path, line: positive(line ?? fragment), column: positive(column), ...(evidence === "tentative" ? { tentative: true } : {}) };
}

/** Extensionless names that are files only when the checkout has them. */
const EXTENSIONLESS_FILE = /^(?:Makefile|GNUmakefile|Dockerfile|justfile|Justfile|LICENSE|Rakefile|Gemfile|Procfile|Vagrantfile|CODEOWNERS)$/;
/**
 * `example.com/docs/a.html`, `example.co.uk/docs` and `example.de:8080` are more likely hosts than checkout files; only checkout evidence makes
 * them links. A host-like name is dotted alphanumeric labels ending in a lettered label (any top-level domain, no allowlist) or an IPv4
 * address. A hidden directory (`.github`) has an empty first label and a version (`v1.2`) a numeric last label, so neither is host-like.
 */
const HOST_LIKE = /^(?:(?:[\p{L}\d](?:[\p{L}\d-]*[\p{L}\d])?\.)+\p{L}{2,}|\d{1,3}(?:\.\d{1,3}){3})$/u;
const hasLetter = (text: string) => /\p{L}/u.test(text);

/**
 * Prose is not a path unless it carries positive evidence: a leading `/` with a lettered first segment, `./`, `../`, `~/` with a
 * letter after it, a file name with a lettered extension and stem, or a known extensionless file name. Digits, slashes and colons
 * alone (`13:20`, `16/9:1`, `3/4.5`, `1.0.6`, `127.0.0.1:8080`, `TCP/IP`, `and/or`) never qualify.
 * Ambiguous references (such as a numeric file stem, a host-like first segment or an extensionless name with a line suffix)
 * are tentative: only an exact checkout entry makes them links.
 */
function proseReference(path: string, suffix: boolean): "sure" | "tentative" | undefined {
  if (suffix && !/^[\p{L}\d_./~ -]+$/u.test(path)) return;
  const prefixed = /^(?:\.\.?\/|~\/)+/.exec(path);
  if (prefixed) return hasLetter(path.slice(prefixed[0].length)) ? "sure" : undefined;
  const absolute = path.startsWith("/");
  const segments = (absolute ? path.slice(1) : path).split("/");
  if (segments.some(s => !s || s === "." || s === "..")) return;
  const base = segments[segments.length - 1], dot = base.lastIndexOf(".");
  const extension = base.slice(dot + 1);
  const hasExtension = dot >= 0 && /^[\p{L}_-][\p{L}\d_-]*$/u.test(extension);
  const named = hasExtension && (dot === 0 || hasLetter(base.slice(0, dot)));
  const known = EXTENSIONLESS_FILE.test(base);
  if (absolute) return segments.length > 1 ? (hasLetter(segments[0]) ? "sure" : undefined) : named ? "sure" : undefined;
  if (segments.length > 1) {
    // Relative paths such as reports/2026.csv have a plausible extension, but not a lettered stem.
    if (!named && hasExtension && /^\p{L}/u.test(extension)) return "tentative";
    const letters = segments.slice(0, -1).some(hasLetter);
    if (HOST_LIKE.test(segments[0])) return named || suffix ? "tentative" : undefined;
    if (named || (known && letters)) return "sure";
    return suffix && letters && hasLetter(base) ? "tentative" : undefined;
  }
  return suffix && (named || hasLetter(base)) ? "tentative" : undefined;
}

/** A single-segment name in a code span (`README.md`, `Makefile`). It becomes a link only when the checkout lists it. */
export function bareFileReference(value: string): FileReference | undefined {
  if (value.length > 100 || !(/^[\p{L}\d_-][\p{L}\d_.-]*\.[\p{L}\d_-]{1,10}$/u.test(value) || EXTENSIONLESS_FILE.test(value))) return;
  return { path: value, tentative: true };
}

/** Strip only no-op segments. Resolving a parent lexically can change the target of a symlink. */
function tidyPath(path: string) {
  return (path.startsWith("/") ? "/" : "") + path.split("/").filter(part => part && part !== ".").join("/");
}

export function goToCode(ws: Ws, projectId: string, checkoutId: string, taskId?: string, file?: string, line?: number) {
  const machine = ws.machine().id;
  if (taskId) ws.go({ name: "task", machine, task: taskId, tab: "code", file, line });
  else ws.go({ name: "project", machine, project: projectId, view: "code", scope: { kind: "all" }, checkout: checkoutId, file, line });
}

// Match the desktop opener's artifact types; these are opened as files, not read into Code.
const mediaArtifact = /\.(?:mp4|m4v|webm|ogv|mov|mkv|avi|srt|vtt|ass|ssa)$/i;
const CHECKOUT_WAIT_MS = 5000;
type PathInfo = { path: string; codeAvailable?: boolean; notice?: string; artifact?: boolean; resolving?: boolean; address?: boolean };
type LinkAction = { label: string; run: () => Promise<boolean | void> };
function PathPopover(props: { contextMenu: boolean; id: string; trigger: HTMLElement; info: PathInfo; actions: LinkAction[]; retry?: () => void; close: () => void; point?: { x: number; y: number } }) {
  let panel!: HTMLDivElement;
  let copyButton!: HTMLButtonElement;
  const [status, setStatus] = createSignal("");
  const [opening, setOpening] = createSignal<LinkAction>();
  const openingReasonId = createUniqueId();
  const openingReason = () => !props.contextMenu && opening() ? "Waiting for the selected action to finish." : undefined;
  const [manualPath, setManualPath] = createSignal<string | null>(null);
  let manualField: HTMLTextAreaElement | undefined;
  let attempt = 0;
  onCleanup(() => { attempt++; });
  const copy = async () => {
    const id = ++attempt, path = props.info.path;
    const copied = await writeClipboard(path);
    if (id !== attempt || path !== props.info.path) return;
    setManualPath(copied ? null : path);
    setStatus(copied ? (props.info.address ? "Address copied." : "Path copied.") : "Could not copy. Select and copy the text above.");
    if (!copied) { manualField?.focus({ preventScroll: true }); manualField?.select(); }
  };
  const run = async (action: LinkAction) => {
    if (opening()) return;
    if (props.contextMenu) placeFocus(copyButton, { preventScroll: true });
    setOpening(action);
    setStatus("");
    try { if (await action.run() !== false) props.close(); }
    catch (error) { setStatus(typeof error === "string" || error instanceof Error ? String(error) : "Could not complete the action."); }
    finally { setOpening(undefined); }
  };
  const position = () => {
    if (props.point) Object.assign(panel.style, { inset: "auto", left: `${props.point.x}px`, top: `${props.point.y}px` });
    else place(panel, props.trigger, "left");
    keepInside(panel);
  };
  onMount(() => {
    const toggle = (e: Event) => { if ((e as ToggleEvent).newState === "closed") props.close(); };
    const outside = (e: Event) => {
      if (e.target instanceof Node && !panel.contains(e.target) && !isSheetScrim(e.target, panel) && !props.trigger.contains(e.target)) props.close();
    };
    panel.addEventListener("toggle", toggle);
    // A native auto popover can light-dismiss on the release that opened it.
    document.addEventListener("pointerdown", outside, true);
    document.addEventListener("focusin", outside);
    window.addEventListener("resize", position);
    onCleanup(() => {
      panel.removeEventListener("toggle", toggle);
      document.removeEventListener("pointerdown", outside, true);
      document.removeEventListener("focusin", outside);
      window.removeEventListener("resize", position);
    });
    panel.showPopover?.();
    placeFocus(copyButton, { preventScroll: true });
  });
  createEffect(() => {
    // The same dialog grows or shrinks as its path and actions arrive.
    props.info.path; props.info.notice; props.actions; props.retry; props.point; status(); openingReason();
    position();
  });
  return <Portal><Pop manual id={props.id} class="ws-path-pop" role="dialog" label={props.info.address ? "Link actions" : "File path"} ref={el => { panel = el; }}>
    <div onKeyDown={e => { if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); props.close(); } }}>
      <Show when={manualPath() === props.info.path} fallback={<div class="mono ws-path-value">{props.info.path}</div>}>
        <textarea class="inp mono" ref={manualField} aria-label={props.info.address ? "Link address" : "File path"} readonly value={props.info.path} onMouseDown={e => { if (e.button === 0) { e.preventDefault(); selectManualField(e.currentTarget); } }} onClick={e => selectManualField(e.currentTarget)} />
      </Show>
      <Show when={props.info.notice}><div class="muted" aria-live="polite">{props.info.notice}</div></Show>
      <div class="ws-path-actions">
        <button ref={el => { copyButton = el; }} class="btn btn-line btn-sm" type="button" onClick={() => void copy()}>{props.info.address ? "Copy address" : "Copy path"}</button>
        <Show when={props.retry}>{retry => {
          let button!: HTMLButtonElement;
          onCleanup(() => {
            if (document.activeElement === button) placeFocus(copyButton, { preventScroll: true });
          });
          return <button ref={el => { button = el; }} class="btn btn-line btn-sm" type="button" onClick={() => retry()()}>Retry</button>;
        }}</Show>
        <Keyed each={props.contextMenu && opening() ? [] : props.actions} by={action => action.label}>{action => <button class="btn btn-line btn-sm" type="button" aria-disabled={!!opening() || undefined} aria-describedby={opening() ? openingReasonId : undefined} data-why={openingReason()} onClick={() => void run(action())}>{action().label}</button>}</Keyed>
      </div>
      <Show when={openingReason()}>{reason => <div id={openingReasonId} role="status">{reason()}</div>}</Show>
      <Show when={status()}><div role="status">{status()}</div></Show>
    </div>
  </Pop></Portal>;
}

/** No model-written URL is used as a webview navigation. Hand off only from a direct activation. */
export function ResultLink(props: { href: string; reference?: FileReference; class?: string; inert?: boolean; contextOnly?: boolean; children: JSX.Element }) {
  const ws = useContext(WsContext), scope = useContext(ResultScope);
  const [info, setInfo] = createSignal<PathInfo>();
  const [relativePath, setRelativePath] = createSignal<{ path: string; artifact?: boolean } & LinkScope>();
  const [checkoutTimedOut, setCheckoutTimedOut] = createSignal(false);
  const [point, setPoint] = createSignal<{ x: number; y: number }>();
  const address = () => /^(https?:\/\/|mailto:)/i.test(props.href);
  const [busy, setBusy] = createSignal(false);
  const [status, setStatus] = createSignal("");
  let active = true;
  let element!: HTMLElement;
  const [contextMenu, setContextMenu] = createSignal(false);
  const [menuTrigger, setMenuTrigger] = createSignal<HTMLElement>();
  // A link and its popover keep one shared identity for the life of the link.
  const linkId = ws && (props.reference || address()) ? `result-path-${createUniqueId()}` : undefined;
  onCleanup(() => { active = false; });
  const artifactInfo = (path: string): PathInfo => ({
    path, artifact: true, notice: !contextMenu() && (!ws?.openResultTarget || !ws.can("workspace.open_editor")) ? "Opening in a desktop app is unavailable." : undefined,
  });
  const checkoutForScope = () => {
    const source = scope?.();
    if (!source || !ws) return;
    const state = ws.store.state();
    const { taskId, projectId, checkoutId } = source;
    const task = state.tasks.find(t => t.id === taskId && t.projectId === projectId);
    const repo = repoOf(state, projectId);
    if (checkoutId) return repo?.checkouts.find(c => c.id === checkoutId);
    return taskId ? task && taskCheckout(state, task) : repo?.checkouts.find(c => c.kind === "main");
  };
  const resolvedRelativePath = createMemo(() => {
    const request = relativePath();
    if (!ws || !request) return;
    const { path, projectId, taskId, checkoutId } = request, state = ws.store.state();
    const task = state.tasks.find(t => t.id === taskId && t.projectId === projectId);
    const checkout = checkoutForScope();
    const root = checkout?.path ?? (!checkoutId && (!taskId || task?.checkout.kind === "main") ? state.projects.find(p => p.id === projectId)?.repository : undefined);
    // Preserve parent segments: symlinks affect which file they name. Never use the main root for a worktree.
    if (root?.startsWith("/")) return `${root.replace(/\/$/, "")}/${path}`;
  });
  const pathInfo = createMemo((): PathInfo | undefined => {
    const fallback = info();
    if (fallback) return fallback;
    const request = relativePath();
    if (!request) return;
    const path = resolvedRelativePath();
    if (path) return request.artifact ? artifactInfo(path) : { path };
    const timedOut = checkoutTimedOut();
    return { path: request.path, artifact: request.artifact, resolving: !timedOut,
      notice: timedOut ? "Could not confirm the checkout path." : "Finding the checkout path…" };
  });
  createEffect(() => {
    if (!relativePath() || resolvedRelativePath()) return;
    const timer = setTimeout(() => setCheckoutTimedOut(true), CHECKOUT_WAIT_MS);
    onCleanup(() => clearTimeout(timer));
  });
  const resolvePath = (request: NonNullable<ReturnType<typeof relativePath>>) => {
    setCheckoutTimedOut(false);
    setRelativePath({ ...request });
    // Registry reads can return before the repository publishes its verified checkout.
    if (!resolvedRelativePath()) void ws?.store.refreshProjectFacts(request.projectId);
  };
  const retry = () => {
    const request = relativePath();
    if (request) resolvePath(request);
  };
  const close = () => {
    setInfo(undefined);
    setRelativePath(undefined);
    setPoint(undefined);
    if (document.activeElement === document.body || document.activeElement?.closest(".ws-path-pop")) (menuTrigger() ?? element).focus({ preventScroll: true });
  };
  const openAddress = async () => {
    if (ws?.openResultTarget) await ws.openResultTarget({ kind: "url", url: props.href });
    else window.open(props.href, "_blank", "noopener,noreferrer");
  };
  const fileInCheckout = (path: string, root: string) => {
    const prefix = tidyPath(root).replace(/\/$/, "") + "/";
    const full = tidyPath(path);
    if (!full.startsWith(prefix) || full.split("/").includes("..")) return;
    return full.slice(prefix.length) || undefined;
  };
  const openCode = async () => {
    const ref = props.reference, source = scope?.();
    if (!ws || !ref || !source || busy()) return false;
    const { projectId, taskId, checkoutId, projectCode } = source;
    const state = ws.store.state;
    setBusy(true);
    let full = ref.path;
    try {
      if (!checkoutForScope()) await ws.store.refreshProjectFacts(projectId);
      if (!active) return;
      const checkout = checkoutForScope(), repo = repoOf(state(), projectId);
      const project = state().projects.find(p => p.id === projectId);
      const task = taskId ? state().tasks.find(t => t.id === taskId) : undefined;
      const root = checkout?.path ?? (!checkoutId && (!taskId || task?.checkout.kind === "main") ? project?.repository : undefined);
      if (root?.startsWith("/") && !ref.path.startsWith("/")) full = tidyPath(`${root}/${ref.path}`);
      if (!root?.startsWith("/")) { setInfo({ path: full, codeAvailable: false, notice: "Checkout is unavailable. Reconnect and try again." }); return false; }
      const file = fileInCheckout(full, root);
      if (!file) { setInfo({ path: full }); return false; }
      if (!checkout || !repo) { setInfo({ path: full, codeAvailable: false, notice: "Checkout is unavailable. Reconnect and try again." }); return false; }
      // Code combines the snapshot with checkout changes and bounded on-demand directory listings.
      const files = checkoutFiles(state(), repo, checkout);
      const diff = files.diffs.find(d => d.path === file);
      let found = files.tree.includes(file) && diff?.status !== "D";
      if (!found) {
        const slash = file.lastIndexOf("/");
        const dir = slash < 0 ? "" : file.slice(0, slash), name = file.slice(slash + 1);
        const page = await ws.store.listFolders(checkout.id, { dirs: [dir] });
        if (!active) return;
        const folder = page.folders.find(f => f.dir === dir);
        found = !!folder && "entries" in folder && folder.entries.some(e => e.name === name && !e.dir);
        if (!found && folder && ("entries" in folder ? !folder.exact || folder.more > 0 : folder.code !== "folder_missing")) {
          setInfo({ path: full, codeAvailable: false, notice: "Could not confirm this file in the checkout. Refresh and try again." });
          return false;
        }
      }
      if (!found) { setInfo({ path: full, codeAvailable: false, notice: "File not found in this checkout" }); return false; }
      if (ws.store.canEdit()) await ws.buffers.open(projectId, checkout.id, file);
      if (active) goToCode(ws, projectId, checkout.id, projectCode ? undefined : taskId, file, ref.line);
      return true;
    } catch {
      if (active) setInfo({ path: full, codeAvailable: false, notice: "Could not confirm this file in the checkout. Refresh and try again." });
      return false;
    } finally { if (active) setBusy(false); }
  };
  const artifact = () => !!props.reference && !props.href.startsWith("#") && ws?.machine().kind === "local" && mediaArtifact.test(props.reference.path);
  const showActions = (position?: { x: number; y: number }, target?: EventTarget | null) => {
    const ref = props.reference, source = scope?.();
    if (!ws || (!address() && (!ref || !source))) return false;
    setStatus("");
    setInfo(undefined);
    setRelativePath(undefined);
    setContextMenu(!!target);
    setMenuTrigger(target instanceof Element ? target.closest<HTMLElement>("button, a, [tabindex]") ?? element : element);
    setPoint(position);
    if (address()) setInfo({ path: props.href, address: true });
    else if (ref && source) {
      if (ref.path.startsWith("/") || ref.path.startsWith("~/")) {
        setInfo(artifact() ? artifactInfo(ref.path) : { path: ref.path });
        if (!artifact() && ref.path.startsWith("/") && !checkoutForScope()) void ws.store.refreshProjectFacts(source.projectId);
      } else resolvePath({ ...source, path: ref.path, artifact: artifact() });
    }
    return true;
  };
  const activate = async (event: MouseEvent) => {
    event.preventDefault();
    event.stopPropagation();
    if (props.inert || !ws || busy()) return;
    if (pathInfo()) { close(); return; }
    setStatus("");
    setContextMenu(false);
    if (address()) {
      setBusy(true);
      try { await openAddress(); }
      catch { setStatus("Could not open this link in another app."); }
      finally { setBusy(false); }
    } else if (props.href.startsWith("#") && !props.reference) {
      const slug = (s: string) => s.toLowerCase().replace(/[^\p{L}\d\s_-]/gu, "").trim().replace(/\s+/g, "-");
      const heading = [...(element.closest(".ws-result-copy")?.querySelectorAll("h1,h2,h3,h4,h5,h6") ?? [])].find(el => slug(el.textContent ?? "") === props.href.slice(1));
      if (heading) heading.scrollIntoView?.({ block: "nearest" });
      else setStatus("Could not find this heading.");
    } else if (!props.reference || !scope?.()) setStatus("Could not open this link.");
    else if (artifact() || props.reference.path.startsWith("~/")) showActions();
    else await openCode();
  };
  const commands = (command: WorkspaceCommand) => async () => {
    const receipt = await ws!.run(command);
    if (!receipt.ok) throw receipt.message;
  };
  const actions = createMemo((): LinkAction[] => {
    const path = pathInfo(), source = scope?.();
    if (!ws || !path) return [];
    if (path.address) return [{ label: "Open link", run: openAddress }];
    if (!source || !path.path.startsWith("/") || path.resolving) return [];
    const checkout = checkoutForScope();
    const file = checkout && fileInCheckout(path.path, checkout.path);
    const list: LinkAction[] = [];
    if (file && path.codeAvailable !== false) list.push({ label: "Open in Code", run: openCode });
    if (ws.machine().kind !== "local" || ws.shell?.kind === "phone") return list;
    const opener = ws.openResultTarget;
    const fileTarget = (): ResultTarget => ({ path: path.path, line: props.reference?.line, column: props.reference?.column, kind: "file" });
    if (file && checkout && path.codeAvailable !== false) {
      const params = { projectId: source.projectId, checkoutId: checkout.id, file };
      if (ws.can("workspace.open_editor")) list.push({ label: ws.externalLabel(), run: commands({ type: "open_editor", ...params, line: props.reference?.line, column: props.reference?.column }) });
      if (ws.can("workspace.reveal_file")) list.push({ label: "Show in file manager", run: commands({ type: "reveal_file", ...params }) });
    } else if (!file && checkout && !tidyPath(path.path).split("/").includes("..") && opener) {
      if (!path.artifact && ws.can("workspace.open_editor")) list.push({ label: ws.externalLabel(), run: () => opener(fileTarget()) });
      if (ws.can("workspace.reveal_file")) list.push({ label: "Show in file manager", run: () => opener({ kind: "reveal", path: path.path }) });
    }
    if (path.artifact && opener && ws.can("workspace.open_editor")) list.push({ label: "Open in default app", run: () => opener(fileTarget()) });
    return list;
  });
  const reason = () => {
    const path = pathInfo();
    if (!path || path.address) return;
    if (path.notice || contextMenu()) return path.notice;
    if (path.path.startsWith("~/")) return "Copy this path to open it from your home folder.";
    if (tidyPath(path.path).split("/").includes("..") && !path.artifact) return "A parent-relative path cannot be opened here. Copy the path or use an absolute file link.";
    if (ws?.machine().kind !== "local" || ws?.shell?.kind === "phone") return "The editor and file manager are available on the local desktop.";
    const checkout = checkoutForScope();
    if (!checkout && !path.artifact) return "The checkout could not be confirmed.";
    if (!actions().some(action => action.label !== "Open in Code")) return "No desktop file opener is available.";
    if (checkout && !fileInCheckout(path.path, checkout.path) && !path.artifact) return "This file is outside the checkout, so Code cannot open it.";
  };
  const present = createMemo(() => {
    if (!props.reference?.tentative) return true;
    const source = scope?.();
    if (!ws || !source) return false;
    const state = ws.store.state(), task = source.taskId ? state.tasks.find(t => t.id === source.taskId && t.projectId === source.projectId) : undefined;
    const repo = repoOf(state, source.projectId);
    const checkout = source.taskId ? task && taskCheckout(state, task) : repo?.checkouts.find(c => c.kind === "main");
    if (!repo || !checkout) return false;
    const files = checkoutFiles(state, repo, checkout), path = props.reference.path;
    return files.tree.includes(path) && files.diffs.find(d => d.path === path)?.status !== "D";
  });
  const hasActions = () => !!ws && (address() || (!!scope && !!props.reference));
  return <Show when={present()} fallback={props.children}><Dynamic component={props.contextOnly ? "span" : "a"} id={linkId} ref={(el: HTMLElement) => { element = el; }}
    class={props.contextOnly ? "ws-file-context" : props.class} href={props.contextOnly ? undefined : props.href} rel={props.contextOnly ? undefined : "noreferrer"} draggable={props.contextOnly ? undefined : false}
    data-link-actions={hasActions() ? "" : undefined}
    aria-busy={busy() || pathInfo()?.resolving || undefined} aria-haspopup={hasActions() ? "dialog" : undefined} aria-expanded={hasActions() ? !!pathInfo() : undefined}
    aria-controls={pathInfo() && linkId ? `${linkId}-details` : undefined}
    on:contextmenu={(e: MouseEvent) => {
      if (e.defaultPrevented || !showActions(e.clientX || e.clientY ? { x: e.clientX, y: e.clientY } : undefined, e.target)) return;
      e.preventDefault();
      e.stopPropagation();
    }}
    on:keydown={(e: KeyboardEvent) => {
      if ((e.key === "ContextMenu" || (e.shiftKey && e.key === "F10")) && showActions(undefined, e.target)) {
        e.preventDefault();
        e.stopPropagation();
      }
    }}
    onClick={props.contextOnly ? undefined : (e: MouseEvent) => { if (!suppressSelectionClick(e, element as HTMLAnchorElement)) void activate(e); }}
    onAuxClick={props.contextOnly ? undefined : (e: MouseEvent) => { e.preventDefault(); e.stopPropagation(); }}>{props.children}</Dynamic>
    <Show when={status()}><span role="status"> {status()}</span></Show>
    <Show when={pathInfo()}>{path => <PathPopover contextMenu={contextMenu()} id={`${linkId}-details`} trigger={menuTrigger() ?? element} info={{ ...path(), notice: reason() }} point={point()} actions={actions()} close={close}
      retry={checkoutTimedOut() && relativePath() && !resolvedRelativePath() ? retry : undefined} />}</Show></Show>;
}

/** Add the same actions to a control that already has button, tab or tree semantics. */
export function FileContext(props: { path: string; source: () => LinkScope | undefined; children: JSX.Element }) {
  return <ResultScope.Provider value={props.source}>
    <ResultLink href={props.path} reference={fileReference(props.path, true)} contextOnly>{props.children}</ResultLink>
  </ResultScope.Provider>;
}
