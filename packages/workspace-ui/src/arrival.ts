/**
 * Smooth arrival in a live feed, with no part in how the feed lays itself out.
 *
 * - A history window that replaces the skeleton fades in once (`data-reveal`, opacity only).
 * - A row that is added at the tail of a feed whose reader is at its end rises into place (`data-arrive`, opacity and a few
 *   pixels of transform; polish.css). The rows are positioned by `top`, so a transform moves the paint and never the box.
 *
 * A row counts as an arrival only after the feed has settled (a first fill, a page of earlier or later history and a re-mount all
 * come in a burst and are never animated) and only while the reader is following the end. A hidden window, and a reader who
 * asked for reduced motion, get nothing. The attribute is removed when the animation ends, so nothing is left on the row.
 */
const SETTLE_MS = 700;
const CLEAR_MS = 420;

export function watchArrivals(feed: HTMLElement, live: () => boolean, tailId: () => string | undefined): () => void {
  if (typeof MutationObserver !== "function") return () => undefined;
  let armedAt = performance.now() + SETTLE_MS;
  const calm = () => typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;
  const mark = (el: HTMLElement, name: "data-arrive" | "data-reveal") => {
    el.setAttribute(name, "");
    const clear = () => { el.removeAttribute(name); el.removeEventListener("animationend", clear); };
    el.addEventListener("animationend", clear);
    setTimeout(clear, CLEAR_MS);
  };
  const watch = new MutationObserver(records => {
    if (document.hidden || calm()) { armedAt = performance.now() + SETTLE_MS; return; }
    for (const record of records) {
      const target = record.target as HTMLElement;
      for (const node of record.addedNodes) {
        if (!(node instanceof HTMLElement)) continue;
        if (node.classList.contains("ws-history-window")) { armedAt = performance.now() + SETTLE_MS; mark(node, "data-reveal"); continue; }
        if (!target.classList?.contains("ws-history-window") || !node.hasAttribute("data-history-row")) continue;
        if (performance.now() < armedAt) continue;
        if (!live() || node.getAttribute("data-history-row") !== tailId()) continue;
        mark(node, "data-arrive");
      }
    }
  });
  watch.observe(feed, { childList: true, subtree: true });
  return () => watch.disconnect();
}
