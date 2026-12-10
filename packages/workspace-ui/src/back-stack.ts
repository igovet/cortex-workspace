/**
 * What Back closes first: the sheets, menus and dialogs that are open, newest first. The phone app's Back button (Tauri's
 * `back-button` event, which keeps the WebView from walking its own history while a listener exists) asks `closeTopLayer`.
 * A plain browser at a narrow width has no such event, so `useHistoryBack` gives each open layer one history entry: the
 * browser's Back then arrives as `popstate` and closes the newest layer instead of leaving the page.
 */
type Layer = { close: () => void };

const layers: Layer[] = [];
let historyBack = false;
/** History entries this module added and has not yet walked back over. */
let entries = 0;
/** The address each of those entries was pushed at: an address that has since changed means the owner navigated while the layer was open. */
let entryHrefs: string[] = [];
/** True from the moment this module asks history to move until the popstate that answers it: history moves asynchronously. */
let moving = false;
let listening = false;

const MARK = "cwLayer";

function onPop() {
  if (moving) { moving = false; reconcile(); return; }
  if (entries > 0) { entries--; entryHrefs.pop(); }
  const top = layers.at(-1);
  if (top) closeLayer(top);
  else reconcile();
}

/** Closes one layer without asking history to move again for it. */
function closeLayer(layer: Layer) {
  const at = layers.indexOf(layer);
  if (at < 0) return;
  layers.splice(at, 1);
  layer.close();
  reconcile();
}

/**
 * Brings the history entries this module added in line with the open layers: one per layer. It never starts a move while a
 * previous one is still on its way (a menu opened right after another closed would otherwise be undone by the first move).
 */
function reconcile() {
  if (!historyBack || moving) return;
  if (entries < layers.length) {
    try {
      history.pushState({ ...(history.state ?? {}), [MARK]: layers.length }, "", location.href);
      entries++;
      entryHrefs.push(location.href);
      reconcile();
    } catch { /* a sandbox may forbid it: Back then leaves the page as before */ }
  } else if (entries > layers.length) {
    const extra = entries - layers.length;
    const dropped = entryHrefs.splice(entryHrefs.length - extra, extra);
    entries -= extra;
    // The route changed while the layer was open (a drawer destination, a sheet's link): the layer's entry now holds the new
    // route, and walking history back over it would rewind to the old one. It is left in place as an ordinary entry.
    if (dropped.some(href => href !== location.href)) return;
    moving = true;
    history.go(-extra);
  }
}

/** Opts a plain browser in to history-backed layers. The phone shell leaves it off: Tauri's Back event owns it there. */
export function useHistoryBack(on: boolean): () => void {
  historyBack = on && typeof history !== "undefined" && typeof history.pushState === "function";
  if (historyBack && !listening) { window.addEventListener("popstate", onPop); listening = true; }
  return () => {
    historyBack = false;
    if (listening) { window.removeEventListener("popstate", onPop); listening = false; }
    entries = 0; entryHrefs = [];
    moving = false;
  };
}

/** Registers an open layer. Returns the way to retire it (call it when the layer closes by any route). */
export function pushLayer(close: () => void): () => void {
  const layer: Layer = { close };
  layers.push(layer);
  reconcile();
  return () => {
    const at = layers.indexOf(layer);
    if (at < 0) return;
    layers.splice(at, 1);
    reconcile();
  };
}

export const layerCount = () => layers.length;

/** Closes the newest open layer. False when none is open. */
export function closeTopLayer(): boolean {
  const top = layers.at(-1);
  if (!top) return false;
  closeLayer(top);
  return true;
}

/** For tests. */
export function resetLayers() { layers.length = 0; entries = 0; entryHrefs = []; moving = false; }
