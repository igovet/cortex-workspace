import { createMemo, createSignal, Match, onCleanup, onMount, Show, Switch } from "solid-js";
import type { Attachment, AttachmentRef } from "@cortex/workspace-domain";
import { ATTACHMENT_TEXT_LIMIT, attachmentFile, attachmentPreview, attachmentText, keepBytes } from "./attachments";
import { useWs } from "./ctx";
import { I, placeFocus } from "./kit";
import { ResultText } from "./result-text";
import { attachmentHtml } from "./static-html";

const fit = { scale: 1, x: 0, y: 0 };
const clamp = (n: number, limit: number) => Math.min(limit, Math.max(-limit, n));

/** A viewport overlay. The native top layer keeps the underlying form intact and out of the focus order. */
export function AttachmentViewer(props: { file: Attachment | AttachmentRef; onClose: () => void }) {
  const ws = useWs();
  const [file, setFile] = createSignal(attachmentFile(props.file));
  const [readError, setReadError] = createSignal("");
  const source = createMemo(() => { const opened = file(); return opened ? attachmentPreview(opened) : null; });
  let active = true;
  onCleanup(() => { active = false; });
  const read = async () => {
    const ref = props.file;
    if (!("sha256" in ref)) return;
    setReadError("");
    try {
      const loaded = await ws.store.readAttachment(ref);
      if (!active) return;
      keepBytes(ref, loaded.data);
      setFile(loaded);
    } catch (e) {
      if (active) setReadError(e instanceof Error ? e.message : "This file could not be opened.");
    }
  };
  const [view, setView] = createSignal(fit);
  const [broken, setBroken] = createSignal(false), [dragging, setDragging] = createSignal(false);
  const [saved, setSaved] = createSignal(""), [failure, setFailure] = createSignal(""), [saving, setSaving] = createSignal(false);
  let overlay!: HTMLDialogElement, stage!: HTMLDivElement, close!: HTMLButtonElement;
  let image: HTMLImageElement | undefined;
  let resize: ResizeObserver | undefined;
  let drag: { id: number; x: number; y: number } | undefined;
  const preview = () => !!source() && !broken();
  const move = (scale: number, x: number, y: number) => {
    if (!image || scale === 1) { setView(fit); return; }
    const xLimit = Math.max(0, (image.clientWidth * scale - stage.clientWidth) / 2);
    const yLimit = Math.max(0, (image.clientHeight * scale - stage.clientHeight) / 2);
    setView({ scale, x: clamp(x, xLimit), y: clamp(y, yLimit) });
  };
  const zoom = (factor: number, atX = 0, atY = 0) => {
    const { scale, x, y } = view();
    const next = Math.min(8, Math.max(1, scale * factor));
    const ratio = next / scale;
    move(next, atX + (x - atX) * ratio, atY + (y - atY) * ratio);
  };
  const wheel = (e: WheelEvent) => {
    if (!preview() || !e.deltaY) return;
    e.preventDefault();
    const rect = stage.getBoundingClientRect();
    const pixels = e.deltaY * (e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? stage.clientHeight : 1);
    zoom(Math.exp(clamp(-pixels * 0.0025, 1)), e.clientX - rect.left - rect.width / 2, e.clientY - rect.top - rect.height / 2);
  };
  const save = async () => {
    const opened = file();
    if (!opened || saving()) return;
    setSaving(true); setSaved(""); setFailure("");
    try { const where = await ws.store.saveAttachment(opened); if (active && where.path) setSaved(`Saved to ${where.path}.`); }
    catch (e) { if (active) setFailure(e instanceof Error ? e.message : "The file could not be saved."); }
    finally { if (active) setSaving(false); }
  };
  onMount(() => {
    const opener = document.activeElement;
    if (typeof overlay.showModal === "function") overlay.showModal(); else overlay.setAttribute("open", "");
    placeFocus(close);
    if (!file()) void read();
    stage.addEventListener("wheel", wheel, { passive: false });
    resize = typeof ResizeObserver === "undefined" ? undefined : new ResizeObserver(() => {
      const { scale, x, y } = view(); move(scale, x, y);
    });
    resize?.observe(stage);
    if (image) resize?.observe(image);

    onCleanup(() => {
      stage.removeEventListener("wheel", wheel);
      resize?.disconnect();
      if (overlay.open && typeof overlay.close === "function") overlay.close(); else overlay.removeAttribute("open");
      if (opener instanceof HTMLElement && opener.isConnected) opener.focus({ preventScroll: true });
    });
  });
  const endDrag = (e: PointerEvent) => { if (drag?.id === e.pointerId) { drag = undefined; setDragging(false); } };
  const key = (e: KeyboardEvent) => {
    if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); props.onClose(); return; }
    if (!preview() || e.altKey || e.ctrlKey || e.metaKey) return;
    const { scale, x, y } = view();
    switch (e.key) {
      case "+": case "=": zoom(1.25); break;
      case "-": zoom(0.8); break;
      case "0": setView(fit); break;
      case "ArrowLeft": move(scale, x + 48, y); break;
      case "ArrowRight": move(scale, x - 48, y); break;
      case "ArrowUp": move(scale, x, y + 48); break;
      case "ArrowDown": move(scale, x, y - 48); break;
      default: return;
    }
    e.preventDefault();
  };
  return <dialog ref={overlay} class="ws-attachment-overlay" aria-label={`Attachment: ${props.file.name}`}
    on:keydown={key} onCancel={e => { e.preventDefault(); props.onClose(); }}>
    <div ref={stage} class="ws-attachment-stage" data-raster={preview() ? "" : undefined} data-zoomed={view().scale > 1 ? "" : undefined} data-dragging={dragging() ? "" : undefined}
      on:pointerdown={e => {
        if (!preview() || view().scale <= 1 || drag || e.button !== 0) return;
        drag = { id: e.pointerId, x: e.clientX, y: e.clientY }; setDragging(true);
        stage.setPointerCapture?.(e.pointerId);
      }}
      on:pointermove={e => {
        if (!drag || drag.id !== e.pointerId) return;
        const { scale, x, y } = view();
        move(scale, x + e.clientX - drag.x, y + e.clientY - drag.y);
        drag = { id: e.pointerId, x: e.clientX, y: e.clientY };
      }}
      on:pointerup={endDrag} on:pointercancel={endDrag} on:lostpointercapture={endDrag}>
      <Show when={preview()} fallback={
        <div class="ws-attachment-document">
          <h2>{props.file.name}</h2>
          <Switch>
            <Match when={broken()}><p role="alert">This image could not be displayed.</p></Match>
            <Match when={readError()}><p role="alert">{readError()}</p><button class="btn" type="button" onClick={() => void read()}>Retry</button></Match>
            <Match when={file()} keyed>{opened => <DocumentPreview file={opened} />}</Match>
            <Match when={!file()}><p role="status">Opening attachment…</p></Match>
          </Switch>
        </div>
      }>
        <img ref={el => { image = el; resize?.observe(el); }} class="ws-att-big" src={source()!} alt={props.file.name} draggable={false}
          style={{ transform: `translate(${view().x}px, ${view().y}px) scale(${view().scale})` }}
          onError={() => { setBroken(true); setView(fit); }} />
      </Show>
    </div>
    <button ref={close} type="button" class="ib ws-attachment-close" aria-label="Close attachment" onClick={props.onClose}><I n="x" /></button>
    <div class="ws-attachment-controls">
      <Show when={preview()}>
        <button type="button" class="ib" aria-label="Zoom out" onClick={() => zoom(0.8)}><I n="minus" /></button>
        <button type="button" class="btn" aria-label="Reset zoom" onClick={() => setView(fit)}>{Math.round(view().scale * 100)}%</button>
        <button type="button" class="ib" aria-label="Zoom in" onClick={() => zoom(1.25)}><I n="plus" /></button>
      </Show>
      <Show when={file() && ws.store.canSaveAttachment()}><button type="button" class="btn" disabled={saving()} onClick={() => void save()}>Save a copy</button></Show>
      <Show when={saved()}><span class="cap" role="status">{saved()}</span></Show>
      <Show when={failure()}><span class="cap st-warn" role="alert">{failure()}</span></Show>
    </div>
  </dialog>;
}

function DocumentPreview(props: { file: Attachment }) {
  const view = attachmentText(props.file);
  switch (view.kind) {
    case "unsupported": return <p>There is no preview for this kind of file.</p>;
    case "unreadable": return <p>This file could not be read as UTF-8 text.</p>;
    case "empty": return <p>This file is empty.</p>;
    case "largeHtml": return <p>This HTML file exceeds the 256 KiB preview limit.</p>;
    case "html": {
      const page = attachmentHtml(view.text);
      return <Show when={page} fallback={<p>This HTML file has no visible content.</p>}>{content => <>
        <p class="ws-attachment-note">Static preview. Links and external resources are disabled.{content().partial ? " Only part of this page is shown." : ""}</p>
        <iframe class="ws-attachment-html" aria-label={props.file.name} sandbox="" referrerpolicy="no-referrer" srcdoc={content().document} />
      </>}</Show>;
    }
    default: return <TextPreview text={view.text} name={props.file.name} markdown={view.kind === "markdown"} />;
  }
}

function TextPreview(props: { text: string; name: string; markdown: boolean }) {
  const [page, setPage] = createSignal({ offset: 0, number: 1 });
  const section = createMemo(() => {
    const offset = page().offset;
    // UTF-16 uses at most two code units per character. Bound the rendered page without splitting a pair.
    return [...props.text.slice(offset, offset + ATTACHMENT_TEXT_LIMIT * 2)].slice(0, ATTACHMENT_TEXT_LIMIT).join("");
  });
  const next = () => page().offset + section().length;
  const more = () => next() < props.text.length;
  let reader!: HTMLDivElement;
  const go = (offset: number, number: number) => {
    setPage({ offset, number });
    reader.scrollTop = 0;
    reader.focus({ preventScroll: true });
  };
  return <>
    <div class="ws-attachment-reader" ref={reader} tabIndex={0} aria-label={`Text of ${props.name}`}>
      <Show when={props.markdown} fallback={<pre class="ws-attachment-text">{section()}</pre>}>
        <ResultText text={section()} inertLinks breaks />
      </Show>
    </div>
    <Show when={more() || page().number > 1}>
      <div class="ws-attachment-pages">
        <span class="ws-attachment-note" role="status">{page().number === 1 ? "Showing the first 20,000 characters." : `Part ${page().number}`}</span>
        <Show when={page().number > 1}><button type="button" class="btn" onClick={() => go(0, 1)}>First part</button></Show>
        <Show when={more()}><button type="button" class="btn" onClick={() => go(next(), page().number + 1)}>Next part</button></Show>
      </div>
    </Show>
  </>;
}
