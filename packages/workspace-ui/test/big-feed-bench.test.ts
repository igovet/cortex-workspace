import { it } from "vitest";
import { appendFileSync } from "node:fs";
import { conversationOf } from "../src/port/history";
import { displayStep } from "../src/tool-names";
import { bigService } from "./big-feed-data";
const note = (...a: unknown[]) => appendFileSync(process.env.BIG_FEED_LOG ?? "/dev/null", a.map(x => typeof x === "string" ? x : JSON.stringify(x)).join(" ") + "\n");
it.skipIf(!process.env.BIG_FEED_PROFILE)("conversationOf over all held rows", () => {
  const svc = bigService({ turns: 130 });
  const rows = svc.rows as never[];
  for (const n of [200, 600, 1200, rows.length]) {
    const slice = rows.slice(rows.length - n);
    const t: number[] = [];
    for (let i = 0; i < 8; i++) { const s = performance.now(); conversationOf(structuredClone(slice), { description: "x", answers: [], partial: true }); t.push(performance.now() - s); }
    t.sort((a, b) => a - b);
    const ds: number[] = [];
    for (let i = 0; i < 8; i++) { const s0 = performance.now(); for (const r of slice as { text?: string; kind: string }[]) if (r.kind === "tool") displayStep(r.text ?? ""); ds.push(performance.now() - s0); }
    ds.sort((a, b) => a - b);
    note("  displayStep alone over the rows: median ms", Math.round(ds[4]));
    note("rows", n, "median ms", Math.round(t[4]), "text MB", Math.round(slice.reduce((a: number, r: any) => a + (r.text?.length ?? 0), 0) / 1e5) / 10);
  }
});
