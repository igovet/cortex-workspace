import { onCleanup } from "solid-js";

/** Where the owner left each scrolled box, by key (a task's Work details), for the life of the window. */
const kept = new Map<string, number>();

/**
 * Keeps a scrolled box where the owner left it while live updates change what is in it. A box drawn again (the panel closed
 * and opened, or its content rebuilt) starts where the owner was, not at the top. When its content is briefly shorter (a
 * section waiting for its next read), the browser pulls the box up to the new end; that pull is not the owner's scroll, so the
 * position the owner chose is put back as soon as the content is tall enough again.
 */
export function keepScroll(box: HTMLElement, key: () => string) {
  let want = kept.get(key()) ?? 0, at = key();
  const end = () => Math.max(0, box.scrollHeight - box.clientHeight);
  const restore = () => {
    if (key() !== at) { at = key(); want = kept.get(at) ?? 0; }
    if (want > 0 && Math.abs(box.scrollTop - want) > 1 && end() >= want - 1) box.scrollTop = want;
  };
  const onScroll = () => {
    const top = box.scrollTop;
    // Pulled to a shorter end than the owner's position: the content shrank under it, so the owner's position stands.
    if (top < want && top >= end() - 1) return;
    want = top;
    kept.set(at, top);
  };
  box.addEventListener("scroll", onScroll, { passive: true });
  onCleanup(() => box.removeEventListener("scroll", onScroll));
  queueMicrotask(restore);
  if (typeof ResizeObserver === "undefined") return;
  // The box keeps its own size; its content grows and shrinks. Each child is observed, as is the box for a new window size.
  const observer = new ResizeObserver(restore);
  const watch = () => { observer.observe(box); for (const child of box.children) observer.observe(child); };
  watch();
  const children = new MutationObserver(() => { observer.disconnect(); watch(); restore(); });
  children.observe(box, { childList: true });
  onCleanup(() => { observer.disconnect(); children.disconnect(); });
}
