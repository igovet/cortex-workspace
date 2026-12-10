// @vitest-environment jsdom
import { createSignal, For } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, describe, expect, it } from "vitest";
import { createKeptOpen } from "../src/kept-open";
import { Keyed, LazyDetails } from "../src/kit";

/*
 * A refresh hands the page new data objects with the same ids. What the reader opened or closed lives above the rows, so a
 * redrawn row (a plain For over new objects) and a recomputed default both leave the reader's choice as it was.
 */
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });
const tick = () => new Promise(resolve => setTimeout(resolve, 0));
/** What a click on the summary does: the browser flips `open` and fires `toggle`. */
const flip = async (d: HTMLDetailsElement, open = !d.open) => { d.open = open; d.dispatchEvent(new Event("toggle")); await tick(); };
const details = () => [...document.querySelectorAll<HTMLDetailsElement>("details")];

describe("kept disclosure state", () => {
  it("keeps a reader's choice when a refresh redraws the rows with new objects and a new default", async () => {
    const [rows, setRows] = createSignal([{ id: "a", n: 3 }, { id: "b", n: 20 }]);
    const kept = createKeptOpen();
    dispose = render(() => <For each={rows()}>{row => <details {...kept.bind(row.id, () => row.n <= 12)}><summary>{row.id}</summary></details>}</For>, document.body);
    await tick();
    const first = details();
    expect(first.map(d => d.open)).toEqual([true, false]);
    await flip(first[0], false);
    await flip(first[1], true);
    // A fresh read: new objects, and the defaults trade places.
    setRows([{ id: "a", n: 20 }, { id: "b", n: 3 }]);
    await tick();
    const second = details();
    expect(second[0]).not.toBe(first[0]);
    expect(second.map(d => d.open)).toEqual([false, true]);
    // Only a row the reader never touched follows its default.
    setRows([{ id: "a", n: 20 }, { id: "b", n: 3 }, { id: "c", n: 1 }]);
    await tick();
    expect(details().map(d => d.open)).toEqual([false, true, true]);
  });

  it("does not take the default being applied for a choice", async () => {
    const [n, setN] = createSignal(3);
    const kept = createKeptOpen();
    dispose = render(() => <details {...kept.bind("x", () => n() <= 12)}><summary>x</summary></details>, document.body);
    await tick();
    const d = details()[0];
    expect(d.open).toBe(true);
    setN(30);
    await tick();
    d.dispatchEvent(new Event("toggle"));
    await tick();
    expect(d.open).toBe(false);
    setN(3);
    await tick();
    expect(d.open).toBe(true);
  });

  it("keeps a button-driven fold by id through the same state", () => {
    const kept = createKeptOpen();
    expect(kept.is("k")).toBe(false);
    expect(kept.is("k", true)).toBe(true);
    kept.set("k", false);
    expect(kept.is("k", true)).toBe(false);
  });

  it("keeps a lazy disclosure the reader opened when its computed default flips", async () => {
    const [startsOpen, setStartsOpen] = createSignal(false);
    dispose = render(() => <LazyDetails open={startsOpen()} summary={<summary>Evidence</summary>}><p>body</p></LazyDetails>, document.body);
    await tick();
    const d = details()[0];
    expect(d.open).toBe(false);
    // The default moving before any choice is followed.
    setStartsOpen(true);
    await tick();
    expect(d.open).toBe(true);
    // The reader closes it; the default flips again, and again after that.
    await flip(d, false);
    setStartsOpen(false);
    await tick();
    setStartsOpen(true);
    await tick();
    expect(d.open).toBe(false);
    expect(document.body.textContent).not.toContain("body");
  });

  it("keeps a Keyed row, and the disclosure inside it, through a refresh with new objects", async () => {
    const [rows, setRows] = createSignal([{ id: "a", text: "one" }]);
    dispose = render(() => <Keyed each={rows()} by={r => r.id}>{r => <details><summary>{r().text}</summary></details>}</Keyed>, document.body);
    await tick();
    const d = details()[0];
    await flip(d, true);
    setRows([{ id: "a", text: "two" }]);
    await tick();
    expect(details()[0]).toBe(d);
    expect(d.open).toBe(true);
    expect(d.textContent).toBe("two");
  });
});
