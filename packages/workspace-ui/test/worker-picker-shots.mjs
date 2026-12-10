// Local rendered regression. Each screenshot comes from the same directory and worker controls the app serves.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { resolve, join } from "node:path";
import { fileURLToPath } from "node:url";
import { setTimeout as delay } from "node:timers/promises";
import { createServer } from "vite";

const root = fileURLToPath(new URL("../", import.meta.url));
const out = resolve(process.argv[2] || join(root, "../../.workspace-build/worker-picker-ui/shots"));
await mkdir(out, { recursive: true, mode: 0o700 });
const scratch = await mkdtemp(join(tmpdir(), "cortex-worker-shots-"));
let browser, server, socket;
try {
  server = await createServer({ root, configFile: join(root, "vite.config.ts"), cacheDir: join(scratch, "vite"), logLevel: "error", server: { host: "127.0.0.1", port: 0 } });
  await server.listen();
  const base = server.resolvedUrls.local[0] + "test/worker-picker.html";
  const profile = join(scratch, "chrome");
  browser = spawn("google-chrome", ["--headless", "--no-first-run", "--disable-gpu", "--user-data-dir=" + profile, "--remote-debugging-port=0", "about:blank"], { stdio: "ignore" });
  let port;
  for (let i = 0; i < 200 && !port; i++) {
    if (browser.exitCode !== null) throw Error("Chrome exited before the render");
    try { port = (await readFile(join(profile, "DevToolsActivePort"), "utf8")).split("\n")[0]; } catch { await delay(50); }
  }
  const pages = await (await fetch("http://127.0.0.1:" + port + "/json/list")).json();
  socket = new WebSocket(pages.find(p => p.type === "page").webSocketDebuggerUrl);
  await new Promise((ok, fail) => { socket.onopen = ok; socket.onerror = fail; });
  let index = 0;
  const pending = new Map(), errors = [];
  socket.onmessage = ({ data }) => {
    const m = JSON.parse(data);
    if (m.method === "Runtime.exceptionThrown") errors.push(m.params.exceptionDetails.exception?.description || m.params.exceptionDetails.text);
    const item = pending.get(m.id);
    if (!item) return;
    pending.delete(m.id);
    if (m.error) item.fail(Error(m.error.message)); else item.ok(m.result);
  };
  const call = (method, params = {}) => new Promise((ok, fail) => {
    const id = ++index; pending.set(id, { ok, fail }); socket.send(JSON.stringify({ id, method, params }));
  });
  const js = async expression => {
    const answer = await call("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    if (answer.exceptionDetails) throw Error(answer.exceptionDetails.exception?.description || answer.exceptionDetails.text);
    return answer.result.value;
  };
  const wait = async expression => {
    for (let i = 0; i < 200; i++) { if (await js(expression)) return; await delay(50); }
    throw Error("Missing browser signal: " + expression + " " + JSON.stringify(errors) + " " + await js("document.activeElement?.outerHTML.slice(0,240) + document.body.innerText.slice(-2500)"));
  };
  const key = async (name, code) => { for (const type of ["keyDown", "keyUp"]) await call("Input.dispatchKeyEvent", { type, key: name, code: name, windowsVirtualKeyCode: code, ...(name === "Enter" && type === "keyDown" ? { text: "\r" } : {}) }); };
  const capture = async name => {
    await js("document.fonts.ready.then(() => new Promise(ok => requestAnimationFrame(() => requestAnimationFrame(ok))))");
    const { data } = await call("Page.captureScreenshot", { format: "png" });
    await writeFile(join(out, name + ".png"), Buffer.from(data, "base64"));
  };
  await call("Runtime.enable");
  const results = [];
  for (const [surface, width, height, count] of [["desktop", 1440, 900, 36], ["phone", 390, 844, 35]]) {
    for (const theme of ["light", "dark"]) {
      await call("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile: false });
      await call("Page.navigate", { url: base + `?theme=${theme}&count=${count}${surface === "phone" ? "&phone" : ""}` });
      await wait("!!document.querySelector('.work-dock-roster-open')");
      await js("document.querySelector('.work-dock-roster-open').focus()");
      await key("Enter", 13);
      await wait("!!document.querySelector('.dock-worker-directory .wcard')");
      const facts = await js(`(() => {
        const panel = document.querySelector(".work-dock"), list = panel.querySelector(".wlist");
        const a = panel.getBoundingClientRect(), b = list.getBoundingClientRect();
        return { count: list.querySelectorAll("[data-worker]").length, heading: panel.querySelector("h2").innerText,
          inPanel: b.x >= a.x && b.right <= a.right + 1 && b.bottom <= a.bottom + 1,
          scrolls: list.scrollHeight > list.clientHeight, overflow: document.documentElement.scrollWidth > innerWidth,
          serviceRows: list.querySelectorAll("[data-worker=cortex],[data-worker=verification]").length };
      })()`);
      assert.deepEqual(facts, { count, heading: "Workers " + count, inPanel: true, scrolls: true, overflow: false, serviceRows: 0 });
      await capture(surface + "-" + theme + "-directory");
      await js("document.querySelector('.wlist .wcard').focus()");
      await key("End", 35);
      const last = await js("document.activeElement.dataset.worker");
      assert.equal(last, await js("Array.from(document.querySelectorAll('.wlist .wcard')).at(-1).dataset.worker"));
      await key("Enter", 13);
      await wait("!!document.querySelector('.dock-worker-detail')");
      await key("Escape", 27);
      await wait("document.activeElement.dataset.worker === " + JSON.stringify(last));
      for (const [id, label, name] of [["w0", "Partially delivered", "partial"], ["w1", "Assignment blocked", "blocked"], ["w2", "Cancelled", "cancelled"], ["w3", "Completed", "completed"]]) {
        await js(`document.querySelector('.wlist [data-worker="${id}"]').focus()`);
        await key("Enter", 13);
        await wait("document.querySelector('.worker-outcome-label')?.innerText.trim() === " + JSON.stringify(label));
        if (id === "w0") await wait("document.querySelector('.worker-outcome-report')?.textContent.includes('Eligibility quiz implementation and verification')");
        const outcomeInView = await js(`(() => {
          const label = document.querySelector(".worker-outcome-label").getBoundingClientRect();
          const feed = document.querySelector(".dock-worker-detail .stream").getBoundingClientRect();
          return label.top >= feed.top - 1 && label.bottom <= feed.bottom + 1;
        })()`);
        assert.equal(outcomeInView, true, surface + " " + name + " outcome is visible on first entry");
        await capture(surface + "-" + theme + "-" + name);
        if (id === "w0") {
          await js("document.querySelector('.worker-outcome-report button').focus()");
          await key("Enter", 13);
          await wait("document.querySelector('dialog[open] h2')?.textContent === 'Eligibility quiz implementation and verification'");
          await wait("document.querySelector('dialog[open] .dlg-b')?.innerText.includes('The site test could not start.')");
          await key("Escape", 27);
          await wait("!document.querySelector('dialog[open]')");
        }
        await key("Escape", 27);
        await wait("document.activeElement.dataset.worker === " + JSON.stringify(id));
      }
      await key("Escape", 27);
      await wait("document.activeElement.matches('.work-dock-roster-open')");
      results.push({ surface, theme, ...facts });
    }
  }
  assert.deepEqual(errors, []);
  console.log(JSON.stringify(results, null, 2));
} finally {
  socket?.close();
  if (browser && browser.exitCode === null) {
    const stopped = new Promise(ok => browser.once("exit", ok));
    browser.kill(); await stopped;
  }
  await server?.close();
  await rm(scratch, { recursive: true, force: true, maxRetries: 3 });
}
