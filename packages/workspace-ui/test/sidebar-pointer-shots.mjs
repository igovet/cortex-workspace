// Rendered sidebar status marks and link/button pointers, run as a driver of scripts/web-dev.sh. No engine, worker or service
// action runs: the page is the scripted sidebar fixture served by the private loop's Vite. Usage: node this.mjs OUTPUT_DIR
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { setTimeout as delay } from "node:timers/promises";

const scratch = process.env.WEBDEV_SCRATCH;
if (!scratch) throw Error("Run under scripts/web-dev.sh");
const out = resolve(process.argv[2] ?? "");
if (!process.argv[2]) throw Error("Output directory required");
await mkdir(out, { recursive: true, mode: 0o700 });
const origin = new URL(await readFile(resolve(scratch, "url"), "utf8")).origin;
const page = origin + "/@fs" + fileURLToPath(new URL("./sidebar-pointer.html", import.meta.url));
const browser = spawn(process.env.WEBDEV_CHROME || "/usr/bin/google-chrome", ["--headless", "--disable-gpu", "--no-first-run",
  "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0", "--user-data-dir=" + resolve(scratch, "chrome-sidebar"), "about:blank"], { stdio: "ignore" });
let ws;
const facts = { page: "sidebar-pointer fixture", viewports: [] };
try {
  let port;
  for (let i = 0; i < 200 && !port; i++) {
    if (browser.exitCode !== null) throw Error("Browser exited at startup");
    try { port = (await readFile(resolve(scratch, "chrome-sidebar/DevToolsActivePort"), "utf8")).split("\n")[0]; } catch { await delay(50); }
  }
  if (!port) throw Error("Browser debugger did not start");
  const info = await (await fetch("http://127.0.0.1:" + port + "/json/version")).json();
  ws = new WebSocket(info.webSocketDebuggerUrl);
  await new Promise((ok, fail) => { ws.onopen = ok; ws.onerror = fail; });
  let id = 0;
  const waiting = new Map(), errors = [];
  ws.onmessage = e => {
    const m = JSON.parse(e.data);
    if (m.method === "Runtime.exceptionThrown") errors.push(m.params.exceptionDetails.exception?.description || m.params.exceptionDetails.text);
    if (m.id && waiting.has(m.id)) { const { ok, fail } = waiting.get(m.id); waiting.delete(m.id); m.error ? fail(Error(m.error.message)) : ok(m.result); }
  };
  const call = (method, params = {}, sessionId) => new Promise((ok, fail) => { const n = ++id; waiting.set(n, { ok, fail }); ws.send(JSON.stringify({ id: n, method, params, ...(sessionId ? { sessionId } : {}) })); });
  const target = await call("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await call("Target.attachToTarget", { targetId: target.targetId, flatten: true });
  const send = (method, params) => call(method, params, sessionId);
  await send("Page.enable"); await send("Runtime.enable"); await send("Log.enable");
  ws.addEventListener("message", e => { const m = JSON.parse(e.data); if (m.method === "Log.entryAdded" && m.params.entry.level === "error" && !/\/favicon\.ico$/.test(m.params.entry.url ?? "")) errors.push("log: " + m.params.entry.text + " " + (m.params.entry.url ?? "").replace(/#.*/, "")); });
  const js = async expression => {
    const r = await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
    if (r.exceptionDetails) throw Error("Browser evaluation failed: " + (r.exceptionDetails.exception?.description || r.exceptionDetails.text));
    return r.result.value;
  };
  const until = async (expression, what) => {
    for (let i = 0; i < 200; i++) { if (await js(expression)) return; await delay(50); }
    const seen = await js("JSON.stringify({ href: location.pathname, fixture: window.sidebarFixture ?? null, root: document.getElementById('root')?.innerHTML.replace(/<svg[\\s\\S]*?<\\/svg>/g, '').slice(0, 1500) })").catch(e => String(e));
    throw Error(what + " " + JSON.stringify(errors) + " " + seen);
  };
  const key = async (name, code) => { for (const type of ["keyDown", "keyUp"]) await send("Input.dispatchKeyEvent", { type, key: name, code: name, windowsVirtualKeyCode: code, ...(name === "Enter" && type === "keyDown" ? { text: "\r" } : {}) }); };
  const hover = async selector => {
    const box = await js(`(() => { const r = (${selector}).getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 }; })()`);
    await send("Input.dispatchMouseEvent", { type: "mouseMoved", x: box.x, y: box.y });
    return js(`(() => { const e = ${selector}; return { hovered: e.matches(":hover"), cursor: getComputedStyle(e).cursor, disabled: e.disabled === true || e.getAttribute("aria-disabled") === "true" }; })()`);
  };
  const ROWS = ["Executing task", "Verifying task", "Waiting task", "Asking task", "Failed task"];
  const row = title => `[...document.querySelectorAll(".sidebar .task-row")].find(r => r.querySelector(".sb-row-title .trunc")?.textContent === ${JSON.stringify(title)})`;
  for (const [name, width, height] of [["wide", 1440, 900], ["narrow", 390, 844]]) {
    await send("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile: false });
    await send("Page.navigate", { url: page });
    await until("window.sidebarFixture === true && !!document.querySelector('.ws-app')", "Fixture did not render");
    if (name === "narrow") {
      // Below 820 px the sidebar is held away in a drawer until asked for; open it with the title bar's own Menu control.
      if (!await js(`!!${row("Executing task")}?.getClientRects().length`)) {
        await js(`[...document.querySelectorAll("header button")].find(b => /^(Menu|Sidebar)$/.test(b.getAttribute("aria-label") || ""))?.click()`);
      }
    }
    await until(ROWS.map(t => `!!${row(t)}?.getClientRects().length`).join(" && "), "Sidebar rows missing at " + name);
    await js("document.fonts.ready.then(() => new Promise(ok => requestAnimationFrame(() => requestAnimationFrame(ok))))");
    const tokens = await js(`(() => { const probe = document.createElement("i"); document.body.append(probe); const read = v => { probe.style.color = "var(" + v + ")"; return getComputedStyle(probe).color; };
      const t = { run: read("--run"), idle: read("--idle"), accent: read("--accent"), danger: read("--danger"), warn: read("--warn") }; probe.remove(); return t; })()`);
    const marks = await js(`(${JSON.stringify(ROWS)}).map(title => { const r = [...document.querySelectorAll(".sidebar .task-row")].find(x => x.querySelector(".sb-row-title .trunc")?.textContent === title);
      const i = r.querySelector(".sb-row-state > .i"); return { title, word: r.querySelector(".sig")?.textContent, classes: i.getAttribute("class"), color: getComputedStyle(i).color, visible: r.getClientRects().length > 0, cursor: getComputedStyle(r).cursor }; })`);
    const controls = await js(`(() => { const all = [...document.querySelectorAll('button, a[href], [role="button"], [role="link"], input[type="button"], input[type="submit"], input[type="reset"]')];
      const off = all.filter(e => e.disabled === true || e.getAttribute("aria-disabled") === "true" || e.hasAttribute("data-busy") || e.closest("[aria-disabled=true],[data-busy]"));
      return { total: all.length, disabled: off.length, notPointer: all.filter(e => getComputedStyle(e).cursor !== "pointer").map(e => e.outerHTML.slice(0, 160)) }; })()`);
    const negatives = await js(`(() => { const c = s => { const e = document.querySelector(s); return e ? getComputedStyle(e).cursor : null; };
      return { body: getComputedStyle(document.body).cursor, textarea: c("textarea"), resizeGrip: c(".ws-resize"), sidebar: c(".sidebar") }; })()`);
    const back = await js(`(() => { const b = document.querySelector(".tb-main .ib[aria-label=Back]"); return b ? { disabled: b.disabled, off: b.classList.contains("tb-nav-off"), opacity: getComputedStyle(b).opacity } : null; })()`);
    const hovers = { disabledBack: back ? await hover(`document.querySelector(".tb-main .ib[aria-label=Back]")`) : null, executingRow: await hover(row("Executing task")) };
    await send("Input.dispatchMouseEvent", { type: "mouseMoved", x: 1, y: height - 2 });
    const shot = resolve(out, `sidebar-${name}.png`);
    const { data } = await send("Page.captureScreenshot", { format: "png" });
    await writeFile(shot, Buffer.from(data, "base64"));
    // Keyboard: Tab walks the page without stopping on a disabled control, and Enter on a sidebar row still opens it.
    await js("document.activeElement?.blur(); document.body.focus()");
    const visited = [];
    let reached = false;
    for (let i = 0; i < 80 && !reached; i++) {
      await key("Tab", 9);
      const now = await js(`(() => { const e = document.activeElement; return { tag: e?.tagName, label: e?.getAttribute("aria-label")?.slice(0, 80) ?? e?.textContent?.trim().slice(0, 40), disabled: e?.disabled === true, row: e?.closest?.(".task-row")?.querySelector(".sb-row-title .trunc")?.textContent ?? null }; })()`);
      visited.push(now);
      reached = now.row === "Waiting task";
    }
    let opened = null;
    if (reached) { await key("Enter", 13); await until("location.pathname.endsWith('/t/wait')", "Enter on the focused row did not open it"); opened = await js("location.pathname"); }
    facts.viewports.push({ name, width, height, screenshot: shot, tokens, marks, controls, negatives, back, hovers, keyboard: { steps: visited.length, focusedDisabled: visited.filter(v => v.disabled).length, reachedRow: reached, opened } });
    // Assertions after the record is kept, so a failure still leaves its observations.
    await writeFile(resolve(out, "facts.json"), JSON.stringify(facts, null, 2));
    const byTitle = Object.fromEntries(marks.map(m => [m.title, m]));
    for (const t of ["Executing task", "Verifying task"]) { assert.equal(byTitle[t].word, "Working", name + " " + t); assert.equal(byTitle[t].color, tokens.run, name + " " + t + " mark colour"); assert.ok(byTitle[t].visible); }
    assert.notEqual(byTitle["Waiting task"].color, tokens.run, name + " waiting mark");
    assert.equal(byTitle["Asking task"].color, tokens.accent, name + " question mark");
    assert.notEqual(byTitle["Failed task"].color, tokens.run, name + " failed mark");
    assert.deepEqual(controls.notPointer, [], name + " controls without pointer");
    assert.equal(negatives.textarea, "text"); assert.equal(negatives.body, "auto");
    if (name === "wide") assert.equal(negatives.resizeGrip, "col-resize");
    assert.equal(hovers.executingRow.cursor, "pointer");
    if (back) { assert.equal(back.disabled, true); assert.equal(hovers.disabledBack.cursor, "pointer"); assert.equal(hovers.disabledBack.hovered, true); }
    assert.equal(visited.filter(v => v.disabled).length, 0, name + " Tab focused a disabled control");
    assert.ok(reached, name + " Tab did not reach the Waiting task row");
  }
  assert.deepEqual(errors, []);
  console.log(JSON.stringify(facts.viewports.map(v => ({ name: v.name, marks: v.marks.map(m => [m.title, m.word, m.color]), controls: [v.controls.total, v.controls.disabled], keyboard: v.keyboard })), null, 1));
} finally {
  await writeFile(resolve(out, "facts.json"), JSON.stringify(facts, null, 2)).catch(() => {});
  ws?.close();
  browser.kill("SIGTERM");
  await Promise.race([new Promise(ok => browser.once("exit", ok)), delay(5000)]);
  if (browser.exitCode === null) { browser.kill("SIGKILL"); await new Promise(ok => browser.once("exit", ok)); }
}
