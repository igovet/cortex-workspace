/**
 * The phone shell's press ripple: a radial fill that expands from the finger over the pressed row or button, then fades.
 * Only transform and opacity move. The fill lives in its own fixed, clipped overlay laid over the pressed element, so the
 * element keeps its box, its overflow and its own press styles. A scroll or a cancelled press removes it at once.
 */
const TARGETS = ".btn, .ib, .chip, .sel, .pick, .scope-btn, .nav, .proj, .task-row, .mi, .opt, .need, .item, .lrow, .tr, .wrow, .wcard, .ph-row, .machine, .tab, .ptab, .seg > *, .ws-pal-o, .queue-h, .step-row";
/** A taller box is a surface, not a row or a button. */
const MAX_HEIGHT = 140;
const DURATION = 420;

export function installRipple(root: Document = document): () => void {
  let host: HTMLElement | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const clear = () => { clearTimeout(timer); host?.remove(); host = null; };
  const reduced = () => { try { return root.defaultView?.matchMedia("(prefers-reduced-motion: reduce)").matches ?? false; } catch { return false; } };
  const onDown = (e: PointerEvent) => {
    if (e.button !== 0 || !(e.target instanceof Element) || reduced()) return;
    const target = e.target.closest<HTMLElement>(TARGETS);
    if (!target || target.matches("[disabled], [aria-disabled='true']")) return;
    const box = target.getBoundingClientRect();
    if (box.width < 8 || box.height < 8 || box.height > MAX_HEIGHT) return;
    clear();
    const x = e.clientX - box.left, y = e.clientY - box.top;
    const radius = Math.hypot(Math.max(x, box.width - x), Math.max(y, box.height - y));
    const view = root.defaultView;
    const shape = view?.getComputedStyle(target).borderRadius || "0";
    host = root.createElement("span");
    host.className = "ws-ripple-host";
    host.setAttribute("aria-hidden", "true");
    host.style.cssText = `left:${box.left}px;top:${box.top}px;width:${box.width}px;height:${box.height}px;border-radius:${shape}`;
    const wave = root.createElement("span");
    wave.className = "ws-ripple";
    wave.style.cssText = `left:${x - radius}px;top:${y - radius}px;width:${radius * 2}px;height:${radius * 2}px`;
    host.append(wave);
    root.body.append(host);
    timer = setTimeout(clear, DURATION + 80);
  };
  root.addEventListener("pointerdown", onDown, true);
  root.addEventListener("pointercancel", clear, true);
  root.addEventListener("scroll", clear, true);
  return () => {
    root.removeEventListener("pointerdown", onDown, true);
    root.removeEventListener("pointercancel", clear, true);
    root.removeEventListener("scroll", clear, true);
    clear();
  };
}
