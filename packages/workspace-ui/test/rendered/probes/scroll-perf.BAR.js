// A scrollbar drag from the end of the conversation to its very top (scroll-perf.driver.mjs `bar`). The press is a pointerdown on
// the scroller itself at its right edge, as the engine's own scrollbar delivers it; each frame then sets the position a step
// higher, as a thumb drag does, until the top. The reader then holds the bar for HOLD_MS (not released), so what the feed does with
// a reader who sits at the top is seen. Sampled every 100 ms: the position, whether history rows are in the viewport, the reads.
window.__bar = null;
(() => {
  const box = document.querySelector('SELECTOR'), start = performance.now(), r = box.getBoundingClientRect();
  const samples = [], HOLD_MS = 4000;
  const rowsOnScreen = () => [...box.querySelectorAll('.ws-history-row')].filter(n => { const b = n.getBoundingClientRect(); return b.height > 0 && b.bottom > r.top + 4 && b.top < r.bottom - 4; }).length;
  const event = (type, buttons) => new PointerEvent(type, {bubbles: true, cancelable: true, clientX: r.right - 6, clientY: r.top + 300, buttons, button: 0, pointerType: 'mouse', pointerId: 1, isPrimary: true});
  box.dispatchEvent(event('pointerdown', 1));
  let reachedTop = null, held = null, reached = true;
  const tick = () => {
    const now = performance.now() - start;
    if (reachedTop === null && now > 6000) { reachedTop = now; reached = false; }
    else if (box.scrollTop > 0 && reachedTop === null) box.scrollTop = Math.max(0, box.scrollTop - 400);
    else if (reachedTop === null) reachedTop = now;
    if (!samples.length || now - samples[samples.length - 1][0] >= 100) samples.push([Math.round(now), Math.round(box.scrollTop), rowsOnScreen(), (window.__earlier && window.__earlier.reads.length) || 0, Math.round((box.querySelector('.ws-reserve') || {getBoundingClientRect: () => ({height: -1})}).getBoundingClientRect().height), box.querySelectorAll('.ws-history-row').length, Math.round((box.querySelector('.ws-history-window') || {getBoundingClientRect: () => ({top: 0})}).getBoundingClientRect().top - r.top)]);
    if (reachedTop !== null && held === null && now - reachedTop > 300) held = Math.round(box.scrollTop);
    // A drag that could not leave the end (taken back every frame) is reported as held at the scroll position it ended on.
    if (reachedTop !== null && now - reachedTop > HOLD_MS) {
      document.dispatchEvent(event('pointerup', 0));
      const rowsAt = samples.find(s => s[0] >= reachedTop && s[2] > 0);
      setTimeout(() => { window.__bar = {done: true, reserveClipped: (() => { const q = box.querySelector('.ws-reserve'); return !q || getComputedStyle(q).overflow === 'clip' || getComputedStyle(q).overflow === 'hidden'; })(), reachedTop: reached, reachedTopMs: Math.round(reachedTop), heldAfterDrag: held, rowsAtMs: rowsAt ? rowsAt[0] - Math.round(reachedTop) : null,
        reads: (window.__earlier && window.__earlier.reads.length) || 0, pages: (window.__earlier && window.__earlier.pages) || 0, afterRelease: Math.round(box.scrollTop), samples: samples.filter((s, i) => i % 5 === 0), note: '[ms, scrollTop, rows on screen, reads, reserve px, rows mounted, window top vs viewport]'}; }, 800);
      return;
    }
    requestAnimationFrame(tick);
  };
  requestAnimationFrame(tick);
})();
return 1;
