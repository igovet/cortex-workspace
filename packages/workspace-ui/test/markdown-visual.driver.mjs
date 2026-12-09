// From packages/workspace-ui: xvfb-run -a -s '-screen 0 1280x900x24 -nolisten tcp' timeout --kill-after=5 60 node test/markdown-visual.driver.mjs
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { dirname, join, basename } from "node:path";
import { mkdtemp, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { setTimeout as sleep } from "node:timers/promises";
import { createServer } from "vite";

assert.match(process.env.DISPLAY ?? "", /^:[1-9][0-9]+$/, "launch with xvfb-run in a private Xvfb");
const authority = process.env.XAUTHORITY ?? "";
assert.equal(basename(authority), "Xauthority");
assert.match(basename(dirname(authority)), /^xvfb-run\./, "require xvfb-run's disposable Xauthority directory");
assert.equal((await stat(dirname(authority))).mode & 0o077, 0, "Xauthority directory must be private");
const scratch = await mkdtemp(join(process.env.CORTEX_COMMAND_TMPDIR || tmpdir(), "cortex-markdown-"));
const env = { ...process.env, HOME: scratch, XDG_CONFIG_HOME: join(scratch, "config"), XDG_CACHE_HOME: join(scratch, "cache"),
  XDG_DATA_HOME: join(scratch, "data"), XDG_STATE_HOME: join(scratch, "state"), WAYLAND_DISPLAY: "", WAYLAND_SOCKET: "", GDK_BACKEND: "x11" };
let server, browser, closed;
try {
  server = await createServer({ root: process.cwd(), cacheDir: join(scratch, "vite"), server: { host: "127.0.0.1", port: 0 } });
  await server.listen();
  const origin = "http://127.0.0.1:" + server.httpServer.address().port;
  browser = spawn("google-chrome", ["--ozone-platform=x11", "--remote-debugging-pipe", "--no-first-run",
    "--no-default-browser-check", "--no-proxy-server", "--disable-background-networking", "--disable-breakpad",
    "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1", "--window-size=1220,860",
    "--force-device-scale-factor=1", "--user-data-dir=" + join(scratch, "chrome"), "about:blank"],
    { env, stdio: ["ignore", "ignore", "ignore", "pipe", "pipe"] });
  closed = new Promise((resolve, reject) => { browser.once("close", resolve); browser.once("error", reject); });
  await exercise(browser, origin);
} finally {
  if (browser && browser.exitCode === null) browser.kill("SIGTERM");
  if (closed) await closed.catch(() => {});
  await server?.close();
  await rm(scratch, { recursive: true, force: true });
}

async function exercise(browser, origin) {
  let seq = 0, pending = "";
  const commands = new Map(), incoming = browser.stdio[4];
  incoming.setEncoding("utf8").on("data", data => {
    pending += data;
    for (let end; (end = pending.indexOf("\0")) >= 0;) {
      const { id, error, result } = JSON.parse(pending.slice(0, end));
      pending = pending.slice(end + 1);
      const waiter = commands.get(id);
      if (!waiter) continue;
      clearTimeout(waiter.timer);
      commands.delete(id);
      if (error) waiter.reject(Error(error.message)); else waiter.resolve(result);
    }
  });
  const call = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
    const id = ++seq;
    const timer = setTimeout(() => { commands.delete(id); reject(Error("Timed out: " + method)); }, 7000);
    commands.set(id, { timer, resolve, reject });
    browser.stdio[3].write(JSON.stringify({ id, method, params, sessionId }) + "\0");
  });
  const { targetId } = await call("Target.createTarget", { url: "about:blank", newWindow: true });
  const { sessionId } = await call("Target.attachToTarget", { targetId, flatten: true });
  const page = (method, params) => call(method, params, sessionId);
  const evaluate = async expression => {
    const response = await page("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
    if (response.exceptionDetails) throw Error(response.exceptionDetails.exception?.description ?? response.exceptionDetails.text);
    return response.result.value;
  };
  const wait = async (expression, expected) => {
    for (let i = 0; i < 160; i++) {
      if (await evaluate(expression) === expected) return;
      await sleep(50);
    }
    assert.equal(await evaluate(expression), expected, expression);
  };
  const x = (...args) => execFileSync("xdotool", args, { env });
  const keys = (...args) => x("key", "--clearmodifiers", ...args);
  const type = text => x("type", "--clearmodifiers", "--", text);
  await call("Target.activateTarget", { targetId });
  await call("Browser.grantPermissions", { origin, permissions: ["clipboardReadWrite", "clipboardSanitizedWrite"] });
  await page("Page.navigate", { url: origin + "/test/markdown-visual.html" });
  await wait("!!window.fixture && !!document.querySelector('.dock textarea[aria-label=Message]')", true);
  await evaluate("document.fonts.ready.then(() => null)");
  await evaluate("window.field = document.querySelector('.dock textarea[aria-label=Message]'); field.focus()");
  await wait("document.activeElement === field", true);

  const tick = String.fromCharCode(96);
  const fence = tick.repeat(3);
  const typed = "---\n\n" + fence + "\nconst answer = 42;\n" + fence;
  const pasted = [
    "/skill-management 3/4.5 [docs](https://example.invalid/docs) and ./guide.md", "", "    ", "---", "",
    fence + "ts", "  const x = 1;   ", "---", fence, "", "After",
  ].join("\n");
  const fieldValue = value => wait("field.value", value);
  const count = (selector, scope = "field.parentElement") => evaluate(scope + ".querySelectorAll(" + JSON.stringify(selector) + ").length");
  const sent = async (index, text, block) => {
    await evaluate("field.closest('.mc').querySelector('[aria-label=\"Send message now\"]').click()");
    await wait("fixture.sent[" + index + "]", text);
    await fieldValue("");
    await wait("[...document.querySelectorAll('.mine')].at(-1)?.querySelector('pre code')?.textContent", block);
    assert.equal(await count("hr", "[...document.querySelectorAll('.mine')].at(-1)"), 1);
  };

  // Take an actual screenshot of the editor and sample its rule, fence and ordinary blank line
  // well away from text and caret. Pixel tests catch a hidden or covered decoration.
  const snapshot = async () => {
    const metrics = await evaluate("(" + (() => {
      const field = document.activeElement;
      const b = field.getBoundingClientRect();
      const r = field.parentElement.querySelector(".md-hr").getBoundingClientRect();
      const first = field.parentElement.querySelector(".md-box-code.md-first");
      const last = field.parentElement.querySelector(".md-box-code.md-last");
      const c = first.getBoundingClientRect();
      const decoration = getComputedStyle(first, "::before"), closing = getComputedStyle(last, "::before");
      const paintedLeft = Math.max(b.left, c.left + parseFloat(decoration.left));
      const paintedRight = Math.min(b.right, c.right - parseFloat(decoration.right));
      const gutter = { left: c.left - paintedLeft, right: paintedRight - c.right,
        top: -parseFloat(decoration.top), bottom: -parseFloat(closing.bottom) };
      const plain = [...field.parentElement.querySelectorAll(".md-l")]
        .find(node => !node.textContent && !node.classList.contains("md-code"));
      const n = plain.getBoundingClientRect();
      return { gutter, x: Math.floor(b.left), y: Math.floor(b.top), width: Math.floor(b.width), height: Math.floor(b.height),
        ruleY: Math.floor((r.top + r.bottom) / 2 - Math.floor(b.top)),
        codeY: Math.floor((c.top + c.bottom) / 2 - Math.floor(b.top)),
        plainY: Math.floor((n.top + n.bottom) / 2 - Math.floor(b.top)) };
    }).toString() + ")()");
    const { x, y, width, height, ruleY, codeY, plainY } = metrics;
    assert.ok(metrics.gutter.left >= 8 && metrics.gutter.right >= 8, "visible fence sides clear the native text column");
    assert.ok(metrics.gutter.top >= 2 && metrics.gutter.bottom >= 2, "fence markers have space above and below");

    const { data } = await page("Page.captureScreenshot", { clip: { x, y, width, height, scale: 1 } });
    const pixels = await evaluate("(" + (async (data, col, rule, code, plain) => {
      const img = new Image();
      img.src = "data:image/png;base64," + data;
      await img.decode();
      const canvas = document.createElement("canvas");
      canvas.width = img.width;
      canvas.height = img.height;
      const ctx = canvas.getContext("2d");
      ctx.drawImage(img, 0, 0);
      const rgb = y => [...ctx.getImageData(col, y, 1, 1).data].slice(0, 3).join(",");
      return { rule: [rule - 1, rule, rule + 1].map(rgb), code: rgb(code), plain: rgb(plain) };
    }).toString() + ")(" + JSON.stringify(data) + "," + [Math.floor(width * 0.8), ruleY, codeY, plainY].join(",") + ")");
    return { ...pixels, sha256: createHash("sha256").update(Buffer.from(data, "base64")).digest("hex") };
  };

  keys("minus", "minus", "minus", "shift+Return", "shift+Return", "grave", "grave", "grave");
  const paired = "---\n\n" + fence + "\n\n" + fence;
  await fieldValue(paired);
  assert.deepEqual(await evaluate("[field.selectionStart, field.selectionEnd]"), [9, 9]);
  keys("ctrl+z");
  assert.notEqual(await evaluate("field.value"), paired);
  keys("ctrl+shift+z");
  await fieldValue(paired);
  await evaluate("field.setSelectionRange(9, 9)");
  type("const answer = 42;");
  await fieldValue(typed);
  const typedPaint = await snapshot();
  await sent(0, typed, "const answer = 42;");

  await page("Emulation.setDeviceMetricsOverride", { width: 390, height: 800, deviceScaleFactor: 1, mobile: false });
  await wait("window.innerWidth", 390);
  const paste = async text => {
    await evaluate("field.focus(); navigator.clipboard.writeText(" + JSON.stringify(text) + ")");
    keys("ctrl+v");
    await fieldValue(text);
  };
  await paste(pasted);
  assert.equal(await count(".md-hr"), 1, "separator inside the fence stays code");
  assert.equal(await count(".md-slash-skill"), 1);
  assert.equal(await evaluate("getComputedStyle(field.parentElement.querySelector('.md-slash-skill')).visibility"), "visible");
  const pastedPaint = await snapshot();
  keys("ctrl+Home", ...Array(8).fill("Right"), ...Array(6).fill("shift+Left"));
  assert.deepEqual(await evaluate("[field.selectionStart, field.selectionEnd, field.selectionDirection]"), [2, 8, "backward"]);
  keys("x");
  await fieldValue(pasted.slice(0, 2) + "x" + pasted.slice(8));
  keys("ctrl+z");
  await fieldValue(pasted);
  keys("ctrl+End");
  await page("Input.imeSetComposition", { text: "中", selectionStart: 1, selectionEnd: 1 });
  await wait("field.parentElement.hasAttribute('data-composing')", true);
  assert.equal(await evaluate("getComputedStyle(field.parentElement.querySelector('.md-fence')).visibility"), "hidden");
  assert.equal(await evaluate("getComputedStyle(field.parentElement.querySelector('.md-slash-skill')).visibility"), "hidden");
  assert.equal(await evaluate("fixture.sent.length"), 1);
  await page("Input.insertText", { text: "中" });
  await fieldValue(pasted + "中");
  await wait("field.parentElement.hasAttribute('data-composing')", false);
  await sent(1, pasted + "中", "  const x = 1;   \n---");
  assert.deepEqual(await evaluate("[...[...document.querySelectorAll('.mine')].at(-1).querySelectorAll('a')].map(a => a.textContent)"), ["docs", "./guide.md"]);
  const sentFrame = await page("Page.captureScreenshot", { format: "png" });
  await paste("> " + fence + "\n> inner\n> " + fence);
  assert.equal(await count(".md-box-quote.md-code"), 3, "quoted Markdown keeps the fence classification");
  assert.notEqual(await evaluate("getComputedStyle(field.parentElement.querySelector('.md-box-quote.md-code')).backgroundColor"), "rgba(0, 0, 0, 0)");

  // Formatted Markdown stays on screen while focused, and focus or blur repaints nothing.
  const rich = ["# Heading **bold**", "", "Some *emphasis* and _more_, ~~gone~~, " + tick + "code" + tick + ", **strong**, a [link](https://example.invalid) and " + "wrapping words ".repeat(12),
    "", "> quoted *line*", "", "- item", "", fence + "ts", "const x = 1;", fence, "", "/skill-management"].join("\n");
  await evaluate("field.focus(); field.select()");
  await paste(rich);
  assert.equal(await evaluate("getComputedStyle(field).webkitTextFillColor"), "rgba(0, 0, 0, 0)", "the focused field's own glyphs stay transparent");
  assert.equal(await evaluate("getComputedStyle(field.parentElement.querySelector('.mc-mirror')).visibility"), "visible", "the formatted layer shows while focused");
  const frame = async () => {
    await evaluate("new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))");
    const clip = await evaluate("(() => { const r = field.parentElement.getBoundingClientRect(); return { x: Math.floor(r.left), y: Math.floor(r.top), width: Math.ceil(r.width), height: Math.ceil(r.height), scale: 1 }; })()");
    return createHash("sha256").update(Buffer.from((await page("Page.captureScreenshot", { clip })).data, "base64")).digest("hex");
  };
  // Only the blinking caret differs between the two states; hide it for the comparison.
  await evaluate("field.style.caretColor = 'transparent'; field.setSelectionRange(field.value.length, field.value.length)");
  const focusedFrame = await frame();
  await evaluate("field.blur()");
  await wait("document.activeElement === field", false);
  const blurredFrame = await frame();
  await evaluate("field.focus(); field.style.caretColor = ''");
  assert.equal(blurredFrame, focusedFrame, "focus and blur paint the same formatted field");
  // Every character of the formatted layer sits where the same text sits laid out plainly with the field's metrics, so the
  // native caret and selection land on the drawn glyphs.
  const drift = await evaluate("(" + (() => {
    const mirror = field.parentElement.querySelector(".mc-mirror");
    const replica = document.createElement("div");
    replica.className = "mc-mirror";
    replica.style.cssText = mirror.style.cssText;
    replica.style.visibility = "hidden";
    replica.textContent = field.value;
    field.parentElement.append(replica);
    const boxes = root => {
      const out = [], base = root.getBoundingClientRect(), walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      for (let node; (node = walker.nextNode());) {
        for (let i = 0; i < node.data.length; i++) {
          if (node.data[i] === "\n") continue;
          const range = document.createRange();
          range.setStart(node, i); range.setEnd(node, i + 1);
          const r = range.getBoundingClientRect();
          out.push([r.left - base.left, r.top - base.top + root.scrollTop]);
        }
      }
      return out;
    };
    const drawn = boxes(mirror), plain = boxes(replica);
    replica.remove();
    let worst = drawn.length === plain.length ? 0 : Infinity;
    for (let i = 0; i < Math.min(drawn.length, plain.length); i++) worst = Math.max(worst, Math.abs(drawn[i][0] - plain[i][0]), Math.abs(drawn[i][1] - plain[i][1]));
    return { worst, chars: drawn.length, lines: new Set(plain.map(p => Math.round(p[1]))).size };
  }).toString() + ")()");
  assert.ok(drift.lines > 12, "the rich draft wraps at phone width");
  assert.ok(drift.worst <= 0.5, "formatted glyphs keep the field's positions: " + JSON.stringify(drift));
  console.log(JSON.stringify({ typedPaint, pastedPaint, focusedFrame, blurredFrame, drift, sentFrameSha256: createHash("sha256").update(Buffer.from(sentFrame.data, "base64")).digest("hex") }));
  for (const [kind, paint] of [["typed", typedPaint], ["pasted", pastedPaint]]) {
    assert.ok(paint.rule.some(pixel => pixel !== paint.plain), kind + " Markdown rule paints while editing");
    assert.notEqual(paint.code, paint.plain, kind + " fenced code paints while editing");
  }
}
