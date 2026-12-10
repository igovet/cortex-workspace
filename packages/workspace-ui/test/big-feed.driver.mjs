// The big-feed gate in WebKitGTK: the actual Workspace and RealPort opened on one very large task (big-feed-data.ts: thousands of
// visible Markdown replies, tens of thousands of folded tool rows, 165 workers) and driven the way an owner drives it: open,
// wheel and scrollbar-style climbs, live updates every 400 ms, typing in the composer while they arrive, and the worker pages.
// Run through big-feed.mjs. Main-thread stalls are taken three ways (see big-feed.INSTRUMENT.js); any stall over LIMITS.stallMs
// (a timer more than that late) in a phase fails the run, as does any key that takes over LIMITS.keyMs to its frame.
// Arguments after the label: `quick` runs a smaller task and shorter phases, `turns=N` sets the size.
import {Host, startXvfb, engineEnv, main, sleep, xdotool, probe, join, writeJson} from "./rendered/webkit.mjs";

const base = process.argv[2], label = process.argv[3], args = process.argv.slice(4), evidence = "/evidence";
const quick = args.includes("quick"), turns = +(args.find(a => a.startsWith("turns="))?.slice(6) ?? (quick ? 60 : 130));
const css = args.find(a => a.startsWith("css="))?.slice(4) ?? "";
// BIG_FEED_SIZE=3200x1900 runs a window of a 4K display (software drawing costs by pixel).
const [WIDTH, HEIGHT] = (process.env.BIG_FEED_SIZE ?? "1440x900").split("x").map(Number);
const INSTRUMENT = probe("big-feed.INSTRUMENT.js");
// The gate. A stall is a main-thread task that held a 5 ms timer back by more than `stallMs`; `keyMs` is the time from a key's own
// time stamp to the second frame after it (the keystroke painted); `openMs` the time from start of the page to its first
// conversation entry in the document.
const LIMITS = {stallMs: 50, keyMs: 100, openMs: 1500};
// What does not meet LIMITS yet, as a ratchet: phase -> {stallMs, keyMs}. Each use is printed and going past it fails the run.
// Measured 2026-12-10 on a shared host (load average 10-20) in software-drawn WebKitGTK, three runs each: the first frame of the app
// (bundle, first layout and paint: the same 420-460 ms task whether the big feed is open or not, now one task where ten page reads
// used to split it), a worker page's first paint (110-130 ms) and its live updates (62-75 ms once in six runs), and the screen switch.
// `typing-idle` (first key 440-690 ms before the composer lost its box-shadow transition, now 38-40 ms), `typing-live` (key max 49-82 ms) and every other phase meet LIMITS.
const KNOWN = {"open": {stallMs: 500}, "worker-open": {stallMs: 200}, "worker-live": {stallMs: 70}, "switch": {stallMs: 100}, "report": {stallMs: 100}, "report-live": {stallMs: 150}, ...JSON.parse(process.env.BIG_FEED_KNOWN ?? "{}")};

await main(async () => {
  const display = await startXvfb(WIDTH > 1900 || HEIGHT > 1150 ? "3840x2400x24" : undefined);
  const host = await Host.start({width: WIDTH, height: HEIGHT, script: INSTRUMENT, env: engineEnv(display, {compositing: true}), timeout: 60});
  const js = code => host.js(code), results = [];
  let loads = 0;
  const open = async (query, name = 'open') => {
    loads++;
    await host.load(base + `?turns=${turns}&${query}&load=${loads}` + (css ? "&css=" + encodeURIComponent(css) : "") + (args.includes("novt") ? "&novt=1" : ""));
    await host.wait(`window.__load === "${loads}" && window.__opened`, 400, .1);
    const r = await js("return __perf.stop()"); r.phase = name; results.push(r); console.log(JSON.stringify(r));
    return js("return window.__opened");
  };
  const only = args.find(a => a.startsWith("only=")) ? new Set(args.find(a => a.startsWith("only=")).slice(5).split(",")) : null;
  const skip = new Set((args.find(a => a.startsWith("skip="))?.slice(5) ?? "").split(","));
  const phase = async (name, run) => {
    if (skip.has(name) || (only && !only.has(name))) return;
    await js(`__perf.start(${JSON.stringify(name)}); return 1`);
    await run();
    const r = await js("return __perf.stop()");
    results.push(r);
    console.log(JSON.stringify(r));
    return r;
  };
  const origin = async (selector) => {
    const box = await js(`const r=document.querySelector(${JSON.stringify(selector)})?.getBoundingClientRect(); return r?[r.x,r.y,r.width,r.height]:null`);
    if (!box) throw Error("no element " + selector);
    const [ox, oy] = await host.origin();
    return [Math.trunc(ox + box[0] + box[2] / 2), Math.trunc(oy + box[1] + box[3] / 2)];
  };
  const wheel = async (selector, notches) => {
    const [x, y] = await origin(selector);
    xdotool("mousemove", "--sync", x, y);
    await sleep(.2);
    xdotool("click", "--repeat", notches, "--delay", 35, "4");
    await sleep(.5);
    xdotool("click", "--repeat", notches, "--delay", 35, "5");
    await sleep(.5);
  };
  const live = async (seconds, every = 400) => {
    await js(`window.__liveTimer=setInterval(()=>bigFeed.live(),${every}); return 1`);
    await sleep(seconds);
    await js("clearInterval(window.__liveTimer); return 1");
  };
  const stats = () => js("return {viewTransition: typeof document.startViewTransition, workers: typeof Worker, contentVisibility: CSS.supports('content-visibility','auto'), nodes: document.querySelectorAll('*').length, heapMb: performance.memory ? Math.round(performance.memory.usedJSHeapSize / 1048576) : null, reads: bigFeed.stats(), rows: bigFeed.rows()}");
  const finish = () => {
    // The gate.
    let failed = 0;
    const known = name => KNOWN[name] ?? {};
    for (const r of results) {
      const allowed = {stallMs: LIMITS.stallMs, keyMs: LIMITS.keyMs, ...known(r.phase)};
      const bad = [];
      if (r.timerMaxLate > allowed.stallMs) bad.push(`a main-thread stall of ${r.timerMaxLate} ms (limit ${allowed.stallMs})`);
      if (r.keys && r.keyMax > allowed.keyMs) bad.push(`a key took ${r.keyMax} ms to paint (limit ${allowed.keyMs})`);
      if (bad.length) { failed++; console.error(`BREACH ${r.phase}: ${bad.join("; ")}`); }
      else if (known(r.phase).stallMs || known(r.phase).keyMs) console.log(`KNOWN ${r.phase}`);
    }
    return failed ? 1 : 0;
  };
  try {
    // 1. Opening the task.
    const opened = await open(args.find(a => a.startsWith("route=")) ? "route=" + encodeURIComponent(args.find(a => a.startsWith("route=")).slice(6)) : "");
    await phase("open-settle", async () => { await sleep(quick ? 2 : 4); });
    console.log(JSON.stringify({trace: (await js("return window.__trace.map(t => [t.op + (t.sub ? ':' + t.sub : ''), t.start, t.answered])"))}));
    console.log(JSON.stringify({opened, ...await stats(), longtaskObserver: await js("return __perf.longtask")}));
    await host.capture(join(evidence, `${label}-open.png`));
    // 2. Scrolling: the real wheel up and down, then a script climb that makes the port read earlier pages.
    await phase("wheel", async () => { await wheel(".timeline", quick ? 12 : 24); });
    await phase("climb", async () => {
      await js(`window.__climb=true; const el=document.querySelector('.timeline'); const step=()=>{ if(!window.__climb) return; el.scrollTop=Math.max(0,el.scrollTop-48); requestAnimationFrame(step); }; requestAnimationFrame(step); return 1`);
      await sleep(quick ? 4 : 10);
      await js("window.__climb=false; return 1");
    });
    console.log(JSON.stringify({afterClimb: await stats()}));
    // 3. Back at the end, live updates every 400 ms (five times the service's coalesced pace).
    await js("const el=document.querySelector('.timeline'); el.scrollTop=el.scrollHeight; return 1");
    await sleep(1);
    await phase("live", async () => { await live(quick ? 5 : 12); });
    // 4. Typing in the composer while updates arrive.
    // `plain-key`: the same first keystrokes into a bare textarea outside the app, to tell the engine's own first-key cost (input method,
    // text engine) from the app's.
    if (args.includes("plain-key")) {
      await js(`const t=document.createElement("textarea"); t.id="plain-key"; t.style.cssText="position:fixed;top:0;left:0;width:300px;height:40px;z-index:99999"; document.body.append(t); return 1`);
      const [px, py] = await origin("#plain-key");
      xdotool("mousemove", "--sync", px, py); xdotool("click", "1");
      await sleep(.3);
      await phase("plain-key", async () => { xdotool("type", "--delay", "70", "plain textarea"); await sleep(.5); });
      await js("document.getElementById('plain-key').remove(); return 1");
    }
    const composer = ".composer textarea, textarea, [contenteditable='true']";
    const [cx, cy] = await origin(composer);
    xdotool("mousemove", "--sync", cx, cy); xdotool("click", "1");
    await sleep(.3);
    // What the first keys change around the field (diagnosis of the first-key cost): size changes of the feed and the field.
    await js(`window.__sizes=[]; const t0=performance.now(); const ro=new ResizeObserver(es=>{for(const e of es)window.__sizes.push([e.target.className.split(" ")[0]||e.target.tagName, Math.round(performance.now()-t0), Math.round(e.contentRect.height)]);}); for(const el of [document.querySelector(".timeline"), document.querySelector(".composer textarea, textarea")]) if(el) ro.observe(el); return 1`);
    await phase("typing-idle", async () => {
      xdotool("type", "--delay", "70", "typing in a quiet page, one letter at a time");
      await sleep(.5);
    });
    console.log(JSON.stringify({typingSizes: await js("return window.__sizes")}));
    await phase("typing-live", async () => {
      await js(`window.__liveTimer=setInterval(()=>bigFeed.live(),400); return 1`);
      xdotool("type", "--delay", "70", "typing while the conversation updates, one letter at a time");
      await sleep(.5);
      await js("clearInterval(window.__liveTimer); return 1");
    });
    // 5. Scrolling while live updates arrive.
    await phase("wheel-live", async () => {
      await js(`window.__liveTimer=setInterval(()=>bigFeed.live(),400); return 1`);
      await wheel(".timeline", quick ? 12 : 24);
      await js("clearInterval(window.__liveTimer); return 1");
    });
    await host.capture(join(evidence, `${label}-live.png`));
    // 5b. Switching screens and coming back to the big task, as a click on the sidebar does.
    await phase("switch", async () => {
      for (const target of ["Board", "Index the repository", "Inbox", "Index the repository"]) {
        await js(`const t=${JSON.stringify(target)}; const el=[...document.querySelectorAll('.sidebar a, .sidebar button, nav a, nav button, [role=treeitem], [role=link]')].find(e=>e.textContent.trim().startsWith(t)); if(el) el.click(); return !!el`);
        await sleep(1.4);
      }
    });
    // 5c. A report dialog over the big task page, scrolled with the wheel: the 5,000-character report of the field and a 50,000-character one,
    // then the short one again while the task behind keeps working (live updates arrive, as they do for a running task).
    for (const [name, size, from, working] of [["report", 5000, -2, false], ["report-long", 50000, -1, false], ["report-live", 5000, -2, true]]) {
      await js(`bigFeed.report(${size}); document.querySelector('.timeline').scrollTop = 1e9; return 1`);
      await sleep(.8);
      const opened = await js(`const links=[...document.querySelectorAll('.timeline a[aria-haspopup=dialog]')]; const a=links.at(${from}); if(a) a.click(); return !!a`);
      if (!opened) { console.error("no report link in the feed"); break; }
      await host.wait("!!document.querySelector('dialog[open] .ws-result-copy') && document.querySelector('dialog[open]').textContent.length > " + (size / 4), 300, .1);
      await sleep(.5);
      await phase(name, async () => {
        if (working) await js(`window.__liveTimer=setInterval(()=>bigFeed.live(),400); return 1`);
        await wheel("dialog[open] .dlg-b", quick ? 12 : 24);
        if (working) await js("clearInterval(window.__liveTimer); return 1");
      });
      await js(`document.querySelector('dialog[open] button[aria-label="Close report"]')?.click(); return 1`);
      await host.wait("!document.querySelector('dialog[open]')", 50, .1);
      await sleep(.5);
    }
    if (only && !only.has("worker")) return finish();
    // 6. A worker's page: its feed of notes, and the team list of 165.
    const worker = await open("route=" + encodeURIComponent("/m/local/t/task-1/workers/w0"), "worker-open");
    await phase("worker-settle", async () => { await sleep(2); });
    console.log(JSON.stringify({worker, ...await stats()}));
    await phase("worker-wheel", async () => { await wheel(".stream", quick ? 12 : 24); });
    await phase("worker-live", async () => { await live(quick ? 3 : 6); });
    writeJson(join(evidence, `${label}-metrics.json`), {turns, opened, worker, results}, 1);
  } catch (error) {
    console.error(error.name + ": " + error.message);
    try { console.error(await js("return document.body.innerText.slice(0, 600)")); await host.capture(join(evidence, `${label}-failed.png`)); } catch { /* the window is gone */ }
    writeJson(join(evidence, `${label}-metrics.json`), {turns, results, error: String(error)}, 1);
    return 1;
  }
  return finish();
});
