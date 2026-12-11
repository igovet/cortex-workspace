// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRepaintNudge, installRepaintNudge, isWebKitGtkShell, REPAINT_ATTRIBUTE, REPAINT_CAP } from "../src/repaint-nudge";

const GTK = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/60.5 Safari/605.1.15";
const CHROME = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const ANDROID = "Mozilla/5.0 (Linux; Android 15; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Mobile Safari/537.36";

/** A window whose animation frames run only when the test says so. */
function frames() {
  let queue = new Map<number, FrameRequestCallback>(), next = 1;
  const win = Object.create(window) as Window;
  win.requestAnimationFrame = vi.fn((cb: FrameRequestCallback) => { queue.set(next, cb); return next++; });
  win.cancelAnimationFrame = vi.fn((id: number) => { queue.delete(id); });
  win.addEventListener = window.addEventListener.bind(window);
  win.removeEventListener = window.removeEventListener.bind(window);
  const run = () => { const now = queue; queue = new Map(); for (const cb of now.values()) cb(0); };
  return { win, run, pending: () => queue.size };
}
const mutated = () => Promise.resolve();
const flips = (el: Element) => el.getAttribute(REPAINT_ATTRIBUTE);

let root: HTMLElement, stop: () => void = () => {};
beforeEach(() => {
  root = document.createElement("div");
  root.innerHTML = `<section class="timeline"><p class="msg"></p><p class="other">a</p></section>
    <table><tr><td class="cell"></td></tr></table><div class="cm-editor"><div class="line"></div></div>
    <div contenteditable="true" class="draft"></div>`;
  document.body.append(root);
});
afterEach(() => {
  stop(); stop = () => {};
  root.remove();
  document.documentElement.removeAttribute("data-blurred");
  document.documentElement.removeAttribute("data-hidden");
  vi.restoreAllMocks();
});

describe("repaint nudge", () => {
  it("runs only in the Linux WebKitGTK desktop shell", () => {
    const shell = (ua: string, tauri: boolean) => {
      const win = Object.create(window) as Window;
      Object.defineProperty(win, "navigator", { value: { userAgent: ua } });
      if (tauri) Object.assign(win, { __TAURI_INTERNALS__: { invoke: () => {} } });
      return win;
    };
    expect(isWebKitGtkShell(shell(GTK, true))).toBe(true);
    expect(isWebKitGtkShell(shell(GTK, false))).toBe(false);
    expect(isWebKitGtkShell(shell(CHROME, true))).toBe(false);
    expect(isWebKitGtkShell(shell(ANDROID, true))).toBe(false);

    const observe = vi.spyOn(window.MutationObserver.prototype, "observe");
    installRepaintNudge(root, shell(CHROME, false))();
    installRepaintNudge(root, shell(ANDROID, true))();
    expect(observe).not.toHaveBeenCalled();

    // The shell turned WebKit's damage tracking off: the whole surface repaints, so there is nothing to nudge.
    const repainting = shell(GTK, true);
    Object.assign(repainting, { __CW_FULL_REPAINT__: true });
    installRepaintNudge(root, repainting)();
    expect(observe).not.toHaveBeenCalled();
    installRepaintNudge(root, Object.assign(shell(GTK, true), { __CW_FULL_REPAINT__: false }))();
    expect(observe).toHaveBeenCalledTimes(1);
  });

  it("coalesces a burst into one frame callback and nudges the outermost changed element a frame later", async () => {
    const { win, run, pending } = frames();
    stop = createRepaintNudge(root, win);
    const msg = root.querySelector(".msg")!, section = root.querySelector(".timeline")!;
    for (let i = 0; i < 20; i++) msg.append(`word ${i} `);
    (root.querySelector(".other")!.firstChild as Text).data = "b";
    section.append(document.createElement("p"));
    await mutated();
    expect(win.requestAnimationFrame).toHaveBeenCalledTimes(1);

    run(); // the frame the change is painted in: nothing is touched before its layout
    expect(flips(section)).toBeNull();
    expect(pending()).toBe(1);
    run();
    expect(flips(section)).toBe("1");
    expect(flips(msg)).toBeNull(); // covered by its ancestor's repaint
    expect(pending()).toBe(0);

    msg.append("more");
    await mutated();
    run(); run();
    expect(flips(msg)).toBe("1");
    section.append("x");
    await mutated();
    run(); run();
    expect(flips(section)).toBe("0");
    expect(win.requestAnimationFrame).toHaveBeenCalledTimes(6);
  });

  it("keeps at most one frame callback while changes continue every frame", async () => {
    const { win, run, pending } = frames();
    stop = createRepaintNudge(root, win);
    const cell = root.querySelector(".cell")!;
    for (let frame = 0; frame < 5; frame++) {
      cell.append(`row ${frame}`);
      await mutated();
      expect(pending()).toBe(1);
      run();
    }
    expect(flips(cell)).toBe("0"); // flipped on frames 2, 3, 4 and 5
    run(); // the last change, a frame after it was painted
    expect(flips(cell)).toBe("1");
    expect(pending()).toBe(0);
  });

  it("leaves editors alone", async () => {
    const { win, run } = frames();
    stop = createRepaintNudge(root, win);
    root.querySelector(".cm-editor .line")!.append("typed");
    root.querySelector(".draft")!.append("typed");
    await mutated();
    run(); run();
    expect(win.requestAnimationFrame).not.toHaveBeenCalled();
    expect(root.querySelectorAll(`[${REPAINT_ATTRIBUTE}]`)).toHaveLength(0);
  });

  it("nudges the root once when a whole region re-renders", async () => {
    const { win, run } = frames();
    stop = createRepaintNudge(root, win);
    const section = root.querySelector(".timeline")!;
    const rows = Array.from({ length: REPAINT_CAP + 1 }, () => section.appendChild(document.createElement("p")));
    await mutated();
    rows.forEach(row => row.append("text"));
    await mutated();
    run(); run();
    expect(flips(root)).toBe("1");
    expect(root.querySelectorAll(`[${REPAINT_ATTRIBUTE}]`)).toHaveLength(0);
  });

  it("does not nudge while the window is blurred and nudges once on focus", async () => {
    const { win, run, pending } = frames();
    stop = createRepaintNudge(root, win);
    document.documentElement.setAttribute("data-blurred", "");
    const msg = root.querySelector(".msg")!;
    msg.append("arrived while away");
    await mutated();
    run(); run();
    expect(flips(msg)).toBeNull();
    expect(pending()).toBe(0);

    msg.append(" and more");
    await mutated();
    run();
    expect(pending()).toBe(0);
    document.documentElement.removeAttribute("data-blurred");
    window.dispatchEvent(new Event("focus"));
    expect(pending()).toBe(1);
    run();
    expect(flips(msg)).toBe("1");
    expect(pending()).toBe(0);
    window.dispatchEvent(new Event("focus"));
    expect(pending()).toBe(0); // nothing changed since: no second nudge
  });

  it("disconnects and cancels its frame when disposed", async () => {
    const { win, run, pending } = frames();
    stop = createRepaintNudge(root, win);
    root.querySelector(".msg")!.append("x");
    await mutated();
    expect(pending()).toBe(1);
    stop();
    expect(pending()).toBe(0);
    root.querySelector(".msg")!.append("y");
    await mutated();
    window.dispatchEvent(new Event("focus"));
    run(); run();
    expect(win.requestAnimationFrame).toHaveBeenCalledTimes(1);
    expect(root.querySelectorAll(`[${REPAINT_ATTRIBUTE}]`)).toHaveLength(0);
  });
});
