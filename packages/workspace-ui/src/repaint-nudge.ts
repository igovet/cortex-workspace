/**
 * WebKitGTK's GPU (DMA-BUF) renderer on the NVIDIA driver sometimes misses the damage of a node whose content changed: the
 * DOM is right, but the old tile stays on screen (a message frame without its text, an empty Workers row) until something
 * else repaints it, such as a selection. In that shell only, every element whose children or text changed is repainted once
 * more one frame later, after its layout has settled, by flipping a transparent outline (`[data-ws-repaint]` in
 * layout.css). An outline changes paint only: no layout, no layer, no animation. Changes are coalesced into at most one
 * animation frame callback per frame, editors are left alone, and nothing is nudged while the window is blurred or hidden:
 * what changed meanwhile is nudged once when the window is focused or shown again.
 */
export const REPAINT_ATTRIBUTE = "data-ws-repaint";

/** Editors repaint themselves on every key; nudging them would only add work while typing. */
const SKIP = ".cm-editor, [contenteditable]:not([contenteditable=\"false\"])";
/** More changed elements than this in one frame is a whole re-render: the observed root is nudged instead. */
export const REPAINT_CAP = 64;

/** The Linux Tauri shell: WebKitGTK, not a browser and not the Android webview. */
export function isWebKitGtkShell(win: Window): boolean {
  const bridge = (win as Window & { __TAURI_INTERNALS__?: { invoke?: unknown } }).__TAURI_INTERNALS__;
  const ua = win.navigator.userAgent;
  return typeof bridge?.invoke === "function" && /\bLinux\b/.test(ua) && /\bAppleWebKit\//.test(ua)
    && !/Android|Mobile|Chrom(?:e|ium)\//.test(ua);
}

/**
 * The desktop shell sets this when it turned WebKit's damage tracking off (`PropagateDamagingInformation`): WebKit then
 * repaints the whole surface on every frame, and the nudge has nothing left to repair.
 */
export const fullRepaint = (win: Window) => (win as Window & { __CW_FULL_REPAINT__?: unknown }).__CW_FULL_REPAINT__ === true;

/**
 * Starts the nudge for `root` in the WebKitGTK shell, unless the shell already repaints the whole surface; elsewhere it does
 * nothing. Returns the disposer.
 */
export function installRepaintNudge(root: Element, win: Window = window): () => void {
  return isWebKitGtkShell(win) && !fullRepaint(win) ? createRepaintNudge(root, win) : () => {};
}

export function createRepaintNudge(root: Element, win: Window): () => void {
  const html = root.ownerDocument.documentElement;
  // `fresh` changed since the last frame; `settled` has been laid out once since and is nudged on the next frame. A
  // flag stands for the whole root when too many elements changed at once.
  let fresh = new Set<Element>(), settled = new Set<Element>(), freshAll = false, settledAll = false;
  let frame = 0, disposed = false;
  const resting = () => html.hasAttribute("data-blurred") || html.hasAttribute("data-hidden");
  const flip = (el: Element) => el.setAttribute(REPAINT_ATTRIBUTE, el.getAttribute(REPAINT_ATTRIBUTE) === "1" ? "0" : "1");
  const nudge = () => {
    if (settledAll) { flip(root); return; }
    const live = [...settled].filter(el => el.isConnected && root.contains(el));
    // An element's repaint covers its descendants, so only the outermost changed elements are flipped.
    for (const el of live) if (!live.some(other => other !== el && other.contains(el))) flip(el);
  };
  /** Moves what changed since the last frame into what is nudged next. */
  const age = () => {
    settledAll ||= freshAll;
    for (const el of fresh) settled.add(el);
    if (settled.size > REPAINT_CAP) settledAll = true;
    if (settledAll) settled.clear();
    fresh = new Set(); freshAll = false;
  };
  const owed = () => settledAll || settled.size > 0;
  const schedule = () => { if (!frame && !disposed) frame = win.requestAnimationFrame(tick); };
  const tick = () => {
    frame = 0;
    // While the window rests nothing is nudged and no frame is requested; what changed waits for focus.
    if (resting()) { age(); return; }
    nudge();
    settled = new Set(); settledAll = false;
    age();
    if (owed()) schedule();
  };
  const observer = new (win as Window & typeof globalThis).MutationObserver(records => {
    for (const record of records) {
      const el = record.target.nodeType === 1 ? record.target as Element : record.target.parentElement;
      if (!el || el.closest(SKIP)) continue;
      fresh.add(el);
    }
    if (fresh.size > REPAINT_CAP) { freshAll = true; fresh.clear(); }
    if (fresh.size || freshAll) schedule();
  });
  observer.observe(root, { childList: true, characterData: true, subtree: true });
  // press.ts clears data-blurred and data-hidden in the same events, before this listener; what changed while the window
  // rested is nudged once, on the next frame.
  const onWake = () => { if (resting()) return; age(); if (owed()) schedule(); };
  win.addEventListener("focus", onWake);
  root.ownerDocument.addEventListener("visibilitychange", onWake);
  return () => {
    disposed = true;
    observer.disconnect();
    if (frame) win.cancelAnimationFrame(frame);
    frame = 0;
    fresh.clear(); settled.clear(); freshAll = settledAll = false;
    win.removeEventListener("focus", onWake);
    root.ownerDocument.removeEventListener("visibilitychange", onWake);
  };
}
