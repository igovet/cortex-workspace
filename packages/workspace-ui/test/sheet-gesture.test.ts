// @vitest-environment jsdom
import { afterEach, expect, it } from "vitest";
import { bindSheetGesture } from "../src/sheet-gesture";

afterEach(() => {
  delete document.documentElement.dataset.shell;
  document.body.replaceChildren();
});

function touch(target: Element, type: string, y: number) {
  const point = { identifier: 1, clientX: 24, clientY: y };
  const event = Object.assign(new Event(type, { bubbles: true, cancelable: true }), {
    touches: type === "touchend" ? [] : [point], changedTouches: [point],
  });
  target.dispatchEvent(event);
  return event;
}

it("lets an inner scroller consume a downward drag, then dismisses from its top", () => {
  const sheet = document.createElement("section"), content = document.createElement("div");
  sheet.className = "ph-sheet";
  content.style.overflowY = "auto";
  sheet.append(content);
  document.body.append(sheet);
  let closes = 0;
  const dispose = bindSheetGesture(sheet, () => { closes++; });
  for (const top of [38, 0]) {
    content.scrollTop = top;
    touch(content, "touchstart", 70);
    touch(content, "touchmove", 145);
    expect(touch(content, "touchend", 145).defaultPrevented).toBe(top === 0);
  }
  expect(closes).toBe(1);
  dispose();
});

it("consumes a backdrop tap through release and dismisses only the nested menu", () => {
  document.documentElement.dataset.shell = "phone";
  const dialog = document.createElement("dialog"), menu = document.createElement("div");
  dialog.open = true;
  menu.setAttribute("popover", "auto");
  dialog.append(menu);
  document.body.append(dialog);
  let dialogCloses = 0, menuCloses = 0;
  const parent = bindSheetGesture(dialog, () => { dialogCloses++; });
  const child = bindSheetGesture(menu, () => { menuCloses++; });
  menu.dispatchEvent(Object.assign(new Event("beforetoggle"), { newState: "open" }));
  const scrim = dialog.querySelector("[data-sheet-scrim]")!;
  expect(touch(scrim, "touchstart", 10).defaultPrevented).toBe(true);
  expect(menuCloses).toBe(0);
  expect(touch(scrim, "touchend", 10).defaultPrevented).toBe(true);
  expect([menuCloses, dialogCloses]).toEqual([1, 0]);
  child();
  parent();
  expect(dialog.querySelector("[data-sheet-scrim]")).toBeNull();
});
