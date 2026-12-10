// @vitest-environment jsdom
import { createRoot, createSignal } from "solid-js";
import { describe, expect, it } from "vitest";
import { autoGrow } from "../src/autogrow";

/** A key press into text that still fits does not fold the field and rewrite its height; text that no longer fits does. */
describe("autoGrow style writes", () => {
  it("rewrites the height only when the text needs another height", () => {
    const el = document.createElement("textarea");
    document.body.append(el);
    let scroll = 40;
    el.getClientRects = () => [{}] as unknown as DOMRectList;
    Object.defineProperty(el, "scrollHeight", { get: () => scroll });
    Object.defineProperty(el, "clientHeight", { get: () => 40 });
    Object.defineProperty(el, "offsetHeight", { get: () => 40 });
    Object.defineProperty(el, "offsetWidth", { get: () => 300 });
    const writes: string[] = [];
    const style = el.style;
    let proto: object | null = style, real: PropertyDescriptor | undefined;
    while (proto && !(real = Object.getOwnPropertyDescriptor(proto, "height"))) proto = Object.getPrototypeOf(proto);
    if (!real) throw new Error("no height property");
    Object.defineProperty(style, "height", { get() { return real!.get!.call(style); }, set(v: string) { writes.push(v); real!.set!.call(style, v); } });
    const [text, setText] = createSignal("a");
    createRoot(() => autoGrow(el, text));
    const first = writes.length;
    expect(first).toBeGreaterThan(0);
    for (const next of ["ab", "abc", "abcd"]) { el.value = next; setText(next); }
    expect(writes.length).toBe(first);
    // The text now overflows the field: it is fitted again.
    scroll = 60; el.value = "abcde"; setText("abcde");
    expect(writes.length).toBeGreaterThan(first);
  });
});
