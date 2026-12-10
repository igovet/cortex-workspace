// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { DRAWER_FLICK, EDGE_INSET, EDGE_ZONE, bindDrawerGesture, dragProgress, drawerSettle, inEdgeZone, type DrawerHandle } from "../src/drawer-gesture";
import { closeTopLayer, layerCount, pushLayer, resetLayers } from "../src/back-stack";

describe("drawer arithmetic", () => {
  it("opens from a strip inside the system Back gesture's inset, never from the very edge", () => {
    expect(inEdgeZone(EDGE_INSET - 1, 400, "left")).toBe(false);
    expect(inEdgeZone(EDGE_INSET, 400, "left")).toBe(true);
    expect(inEdgeZone(EDGE_INSET + EDGE_ZONE, 400, "left")).toBe(true);
    expect(inEdgeZone(EDGE_INSET + EDGE_ZONE + 1, 400, "left")).toBe(false);
    expect(inEdgeZone(400 - EDGE_INSET - 10, 400, "right")).toBe(true);
    expect(inEdgeZone(400 - 5, 400, "right")).toBe(false);
  });

  it("follows the finger one to one, clamped to shut and open, for either side", () => {
    expect(dragProgress(0, 90, 300, "left")).toBeCloseTo(.3);
    expect(dragProgress(0, 500, 300, "left")).toBe(1);
    expect(dragProgress(1, -150, 300, "left")).toBeCloseTo(.5);
    expect(dragProgress(1, -900, 300, "left")).toBe(0);
    expect(dragProgress(0, -150, 300, "right")).toBeCloseTo(.5);
    expect(dragProgress(1, 90, 300, "right")).toBeCloseTo(.7);
  });

  it("settles by direction for a flick and by where it would rest otherwise", () => {
    expect(drawerSettle(.1, DRAWER_FLICK, 300)).toBe("open");
    expect(drawerSettle(.9, -DRAWER_FLICK, 300)).toBe("closed");
    expect(drawerSettle(.6, 0, 300)).toBe("open");
    expect(drawerSettle(.4, 0, 300)).toBe("closed");
    // A slow push that would carry it past the middle counts.
    expect(drawerSettle(.4, .3, 300)).toBe("open");
    expect(drawerSettle(.6, -.3, 300)).toBe("closed");
  });
});

type Pt = { clientX: number; clientY: number; identifier: number };
const pt = (clientX: number, clientY = 300): Pt => ({ clientX, clientY, identifier: 1 });
function fire(target: Element, type: string, points: Pt[], ended = false) {
  const event = new Event(type, { bubbles: true, cancelable: true });
  Object.defineProperties(event, { touches: { value: ended ? [] : points }, changedTouches: { value: points } });
  target.dispatchEvent(event);
  return event;
}

describe("drawer drag", () => {
  let now = 0, open = false, handle: DrawerHandle, painted: number[], released: boolean[], committed: boolean[], dispose: () => void, target: HTMLElement;
  const bind = (width = 300) => {
    handle = { width, follow: true, paint: p => painted.push(p), release: o => released.push(o) };
    dispose = bindDrawerGesture({ side: "left", isOpen: () => open, now: () => now, start: () => handle, commit: o => { committed.push(o); open = o; } });
  };
  const drag = (xs: number[], step = 16) => {
    fire(target, "touchstart", [pt(xs[0])]);
    for (const x of xs.slice(1)) { now += step; fire(target, "touchmove", [pt(x)]); }
    fire(target, "touchend", [pt(xs.at(-1)!)], true);
  };
  beforeEach(() => {
    document.body.innerHTML = "<div id=t>page</div>";
    target = document.getElementById("t")!;
    Object.defineProperty(window, "innerWidth", { value: 400, configurable: true });
    now = 0; open = false; painted = []; released = []; committed = [];
  });
  afterEach(() => { dispose?.(); document.body.replaceChildren(); resetLayers(); });

  it("follows a slow drag from the edge strip and opens past the middle", () => {
    bind();
    drag([40, 50, 70, 110, 150, 190]);
    expect(painted.length).toBeGreaterThan(2);
    expect(painted.every((p, i) => i === 0 || p >= painted[i - 1])).toBe(true);
    expect(painted.at(-1)).toBeCloseTo((190 - 40 - 10) / 300, 1);
    expect(committed).toEqual([true]);
  });

  it("opens on a quick short flick and snaps shut on a slow short drag", () => {
    bind();
    drag([40, 60, 100], 6);
    expect(committed).toEqual([true]);
    open = false; committed.length = 0;
    drag([40, 50, 60, 70, 80], 80);
    expect(committed).toEqual([false]);
  });

  it("ignores a touch outside the edge strip, a vertical drag and the wrong direction", () => {
    bind();
    drag([200, 260, 320]);
    drag([30, 30, 30].map(x => x), 16);
    fire(target, "touchstart", [pt(40, 100)]);
    fire(target, "touchmove", [pt(42, 160)]);
    fire(target, "touchend", [pt(42, 160)], true);
    drag([40, 20, 10]);
    expect(committed).toEqual([]);
    expect(painted).toEqual([]);
  });

  it("drags an open drawer shut from anywhere and keeps it open on a small pull", () => {
    bind();
    open = true;
    drag([250, 230, 200, 150, 90], 16);
    expect(committed).toEqual([false]);
    open = true; committed.length = 0;
    drag([250, 240, 235], 100);
    expect(committed).toEqual([true]);
  });

  it("takes the touch from the page once it is a drag, and not before", () => {
    bind();
    fire(target, "touchstart", [pt(40)]);
    expect(fire(target, "touchmove", [pt(44)]).defaultPrevented).toBe(false);
    expect(fire(target, "touchmove", [pt(90)]).defaultPrevented).toBe(true);
    fire(target, "touchend", [pt(90)], true);
  });

  it("returns an interrupted drag to where it began", () => {
    bind();
    fire(target, "touchstart", [pt(40)]);
    fire(target, "touchmove", [pt(120)]);
    fire(target, "touchcancel", []);
    expect(released).toEqual([false]);
    expect(committed).toEqual([false]);
  });
});

describe("drawer and Back", () => {
  afterEach(() => resetLayers());
  it("closes the drawer as the newest layer, and a menu above it first", () => {
    const closed: string[] = [];
    pushLayer(() => closed.push("drawer"));
    pushLayer(() => closed.push("menu"));
    expect(closeTopLayer()).toBe(true);
    expect(closed).toEqual(["menu"]);
    expect(closeTopLayer()).toBe(true);
    expect(closed).toEqual(["menu", "drawer"]);
    expect(layerCount()).toBe(0);
    const spy = vi.fn();
    expect(spy).not.toHaveBeenCalled();
  });
});
