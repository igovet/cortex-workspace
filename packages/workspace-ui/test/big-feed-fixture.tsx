// Rendered fixture for the big-feed gate: the actual Workspace and RealPort against a scripted service holding one very large
// task (big-feed-data.ts). `?turns=N&workers=N&notes=N`. `bigFeed.live()` writes one live step; `bigFeed.stats()` the reads made.
import { render } from "solid-js/web";
import { Workspace, createRealPort } from "../src";
import { bigService } from "./big-feed-data";
import "../src/mockup-styles.css";
import "../src/workspace.css";

const query = new URLSearchParams(location.search);
const num = (name: string, fallback: number) => Number(query.get(name) ?? fallback);
const svc = bigService({ turns: num("turns", 130), workers: num("workers", 165), workerNotes: num("notes", 400), toolsPerTurn: num("tools", 8) });
// `?css=...` is an experiment: rules added to the page, to find what a style costs on a big feed.
if (query.get("css")) document.head.append(Object.assign(document.createElement("style"), { textContent: query.get("css")! }));
// `?novt=1` is an experiment: no view transitions, as on an engine without them.
if (query.get("novt")) (document as unknown as { startViewTransition?: unknown }).startViewTransition = undefined;
// Every service call with its start and answer times: the gap after an answer is the page's own work on it.
const trace: { op: string; sub?: string; start: number; answered: number }[] = [];
const request = svc.s.transport.request.bind(svc.s.transport);
svc.s.transport.request = (async (operation: string, message: unknown) => {
  const start = performance.now();
  // The service answers across a process boundary: the reply is its own task, never a continuation of the asker's.
  await new Promise(resolve => setTimeout(resolve, 2));
  try { return await request(operation, message as never); }
  finally { trace.push({ op: operation, sub: (message as { operation?: string })?.operation, start: Math.round(start), answered: Math.round(performance.now()) }); }
}) as typeof svc.s.transport.request;
Object.assign(window, { __trace: trace });
history.replaceState(null, "", query.get("route") ?? svc.route);
Object.assign(window, { __load: query.get("load"), bigFeed: { live: () => svc.live(), report: (n: number) => svc.setReport(n), rows: () => svc.rows.length, stats: () => ({ ...svc.bytes }) } });
// The open is timed from here (the data above is the service's, not the page's): when the first conversation entry is in the
// document, and when the frame after it was painted.
const opened = performance.now();
(window as unknown as { __perf?: { start(name: string): void } }).__perf?.start("open");
new MutationObserver((_, watch) => {
  if (!document.querySelector(".timeline .ai, .timeline .me, .stream .stream-in > *, .board-wrap .card, .l-work .l-page-body")) return;
  watch.disconnect();
  const shown = performance.now() - opened;
  requestAnimationFrame(() => requestAnimationFrame(() => Object.assign(window, { __opened: { shown: Math.round(shown), painted: Math.round(performance.now() - opened) } })));
}).observe(document.documentElement, { childList: true, subtree: true });
render(() => <Workspace port={createRealPort({ transport: svc.s.transport, actorId: "big-feed", registry: true, streamFactsMs: 40 })} />, document.getElementById("root")!);
