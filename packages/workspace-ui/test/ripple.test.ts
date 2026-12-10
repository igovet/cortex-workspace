import { afterEach, describe, expect, it } from "vitest";
import { installRipple } from "../src/ripple";

const press = (el: Element, x = 20, y = 10) => el.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, button: 0, clientX: x, clientY: y }));
const rect = (el: HTMLElement, width: number, height: number) => { el.getBoundingClientRect = () => ({ x: 0, y: 0, left: 0, top: 0, right: width, bottom: height, width, height, toJSON() { return {}; } }) as DOMRect; };

describe("phone press ripple", () => {
  afterEach(() => { document.body.innerHTML = ""; });

  it("lays one clipped circle over the pressed button and removes it on scroll", () => {
    const stop = installRipple();
    const b = document.createElement("button"); b.className = "btn"; document.body.append(b); rect(b, 100, 40);
    press(b);
    const host = document.querySelector<HTMLElement>(".ws-ripple-host")!;
    expect(host).toBeTruthy();
    expect(host.style.width).toBe("100px");
    expect(host.querySelectorAll(".ws-ripple")).toHaveLength(1);
    document.dispatchEvent(new Event("scroll"));
    expect(document.querySelector(".ws-ripple-host")).toBeNull();
    stop();
  });

  it("ignores disabled controls, surfaces taller than a row and elements that are not targets", () => {
    const stop = installRipple();
    const off = document.createElement("button"); off.className = "btn"; off.disabled = true; rect(off, 100, 40);
    const tall = document.createElement("div"); tall.className = "card"; rect(tall, 300, 400);
    const plain = document.createElement("p"); rect(plain, 300, 30);
    document.body.append(off, tall, plain);
    for (const el of [off, tall, plain]) { press(el); expect(document.querySelector(".ws-ripple-host")).toBeNull(); }
    stop();
  });

  it("stops listening when uninstalled", () => {
    const stop = installRipple(); stop();
    const b = document.createElement("button"); b.className = "btn"; document.body.append(b); rect(b, 100, 40);
    press(b);
    expect(document.querySelector(".ws-ripple-host")).toBeNull();
  });
});
