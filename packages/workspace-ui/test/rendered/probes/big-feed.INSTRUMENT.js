// Installed before the page's own scripts. Records main-thread stalls in three independent ways, so one engine gap does not hide
// them: a `longtask` observer (when the engine has one), the gap between animation frames, and a 5 ms timer's lateness (a
// task that holds the thread for 80 ms makes its timer 75 ms late whether or not a frame was due). It also times key input from
// the event's own time stamp to the frame that follows it, and the page's own update work (`window.__perf.note`).
(() => {
  const P = window.__perf = { on: false, longtask: false };
  let run = 0, frames, timers, tasks, keys, last, lastTimer, started, phase, slow = [];
  const reset = name => { slow = []; frames = []; timers = []; tasks = []; keys = []; last = 0; lastTimer = 0; phase = name; started = performance.now(); };
  reset("idle");
  try {
    new PerformanceObserver(list => { if (!P.on) return; for (const e of list.getEntries()) tasks.push({ at: Math.round(e.startTime - started), ms: Math.round(e.duration) }); }).observe({ entryTypes: ["longtask"] });
    P.longtask = true;
  } catch { /* WebKitGTK has no long task entries; the frame and timer gaps stand in */ }
  const timer = mine => { if (!P.on || mine !== run) return; const t = performance.now(); if (lastTimer) timers.push({ at: Math.round(t - started), late: Math.round(t - lastTimer - 5) }); lastTimer = t; setTimeout(() => timer(mine), 5); };
  const tick = (t, mine) => { if (!P.on || mine !== run) return; if (last) frames.push({ at: Math.round(t - started), gap: +(t - last).toFixed(1) }); last = t; requestAnimationFrame(t => tick(t, mine)); };
  const keyDown = e => { if (!P.on) return; const at = e.timeStamp; requestAnimationFrame(() => requestAnimationFrame(() => keys.push(+(performance.now() - at).toFixed(1)))); };
  window.addEventListener("keydown", keyDown, { capture: true, passive: true });
  // Which callbacks held the thread: timers, frames, events and observers are wrapped, and any that ran over 12 ms is kept with a
  // snippet of its source (build with BIG_FEED_UNMINIFIED=1 to read names). Work that runs in microtasks counts for the callback
  // that started it.

  const name = fn => (fn.name || "") + " " + String(fn).replace(/\s+/g, " ").slice(0, 90);
  // A callback's promise continuations run right after it returns, so its own time is only part of the work it started: the
  // time until the next message task is kept too (`+microtasks`) when the callback and what it queued took over 30 ms.
  const done = new MessageChannel(), waiting = [];
  done.port1.onmessage = () => { const w = waiting.shift(); if (!w) return; const d = performance.now() - w.t; if (P.on && d > 30) slow.push({ at: Math.round(w.t - started), ms: Math.round(d), kind: w.kind + "+microtasks", fn: w.fn }); };
  const timed = (fn, kind) => { if (typeof fn !== "function" || fn.__timed) return fn; const w = function (...a) { const t = performance.now(); try { return fn.apply(this, a); } finally { const d = performance.now() - t; if (P.on && d > 12) slow.push({ at: Math.round(t - started), ms: Math.round(d), kind, fn: name(fn) }); if (P.on) { waiting.push({ t, kind, fn: name(fn) }); done.port2.postMessage(0); } } }; w.__timed = true; return w; };
  const st = window.setTimeout, si = window.setInterval, raf = window.requestAnimationFrame;
  window.setTimeout = (fn, ...a) => st(timed(fn, "timeout"), ...a);
  window.setInterval = (fn, ...a) => si(timed(fn, "interval"), ...a);
  window.requestAnimationFrame = fn => raf(timed(fn, "frame"));
  const add = EventTarget.prototype.addEventListener, listeners = new WeakMap();
  EventTarget.prototype.addEventListener = function (type, fn, o) { if (typeof fn !== "function") return add.call(this, type, fn, o); let w = listeners.get(fn); if (!w) { w = timed(fn, "event:" + type); listeners.set(fn, w); } return add.call(this, type, w, o); };
  for (const Name of ["ResizeObserver", "MutationObserver", "IntersectionObserver"]) { const O = window[Name]; if (O) window[Name] = class extends O { constructor(cb, ...r) { super(timed(cb, Name), ...r); } }; }
  const q = (xs, p) => { const s = [...xs].sort((a, b) => a - b); return s.length ? +s[Math.min(s.length - 1, Math.floor(p * s.length))].toFixed(1) : 0; };
  P.start = name => { reset(name); P.on = true; const mine = ++run; requestAnimationFrame(t => tick(t, mine)); setTimeout(() => timer(mine), 5); };
  P.stop = () => {
    P.on = false; const gaps = frames.map(f => f.gap), late = timers.map(t => t.late);
    const stalls = [...timers.filter(t => t.late > 50).map(t => ({ at: t.at, ms: t.late, by: "timer" })), ...frames.filter(f => f.gap > 66).map(f => ({ at: f.at, ms: Math.round(f.gap), by: "frame" }))].sort((a, b) => a.at - b.at);
    return { phase, ms: Math.round(performance.now() - started), frames: frames.length, frameP50: q(gaps, .5), frameP95: q(gaps, .95), frameMax: Math.max(0, ...gaps),
      over33: gaps.filter(g => g > 33).length, over50: gaps.filter(g => g > 50).length, timerMaxLate: Math.max(0, ...late), timerOver50: late.filter(l => l > 50).length,
      longtasks: P.longtask ? tasks.length : null, longtaskMax: P.longtask ? Math.max(0, ...tasks.map(t => t.ms)) : null, stalls: stalls.slice(0, 12), slow: slow.sort((a, b) => b.ms - a.ms).slice(0, 8),
      slowKeys: keys.map((k, i) => [i, k]).filter(x => x[1] > 100), keys: keys.length, keyP50: q(keys, .5), keyP95: q(keys, .95), keyMax: Math.max(0, ...keys) };
  };
})();
