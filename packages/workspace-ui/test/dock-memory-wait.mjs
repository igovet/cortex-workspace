// Run inside scripts/web-dev.sh; the coordinator fixture is synthetic and cannot run an engine.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFile, mkdir, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { setTimeout as delay } from "node:timers/promises";
const scratch = process.env.WEBDEV_SCRATCH;
if (!scratch) throw Error("Run under scripts/web-dev.sh");
const origin = new URL(await readFile(resolve(scratch, "url"), "utf8")).origin;
const browser = spawn(process.env.WEBDEV_CHROME || "/usr/bin/google-chrome", ["--headless", "--disable-gpu", "--no-first-run", "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0", "--user-data-dir=" + resolve(scratch, "chrome-dock"), "about:blank"], {stdio:"ignore"});
let ws;
try {
  let port;
  for (let i=0; i<200 && !port; i++) { if (browser.exitCode !== null) throw Error("Chrome exited"); try { port=(await readFile(resolve(scratch,"chrome-dock/DevToolsActivePort"),"utf8")).split("\n")[0]; } catch { await delay(50); } }
  if (!port) throw Error("Chrome did not start");
  const info=await (await fetch("http://127.0.0.1:"+port+"/json/version")).json();
  ws=new WebSocket(info.webSocketDebuggerUrl);
  await new Promise((ok,fail)=>{ws.onopen=ok;ws.onerror=fail});
  let id=0; const pending=new Map();
  ws.onmessage=e=>{const m=JSON.parse(e.data);if(m.id && pending.has(m.id)){const {ok,fail}=pending.get(m.id);pending.delete(m.id);m.error?fail(Error(m.error.message)):ok(m.result)}};
  const call=(method,params={},sessionId)=>new Promise((ok,fail)=>{const n=++id;pending.set(n,{ok,fail});ws.send(JSON.stringify({id:n,method,params,...(sessionId?{sessionId}:{})}))});
  const target=await call("Target.createTarget",{url:"about:blank"});
  const {sessionId}=await call("Target.attachToTarget",{targetId:target.targetId,flatten:true});
  const send=(method,params)=>call(method,params,sessionId);
  await send("Page.enable"); await send("Runtime.enable");
  const js=async expression=>{const r=await send("Runtime.evaluate",{expression,returnByValue:true,awaitPromise:true});if(r.exceptionDetails)throw Error(r.exceptionDetails.exception?.description||r.exceptionDetails.text);return r.result.value};
  const until=async expression=>{for(let i=0;i<200;i++){if(await js(expression))return;await delay(50)}throw Error("Fixture not ready: "+expression)};
  const measured="Waiting for stable memory readings (2 s); last measurement: Memory PSI at destination cgroup: full 5.73% ≥ 5%";
  for (const [name,width,height,reason,queued] of [["wide",1440,900,measured,true],["compact",720,800,measured,false],["unbroken",720,800,"W".repeat(300),true],["short",720,800,"Waiting",false]]) {
    await send("Emulation.setDeviceMetricsOverride",{width,height,deviceScaleFactor:1,mobile:false});
    await send("Page.navigate",{url:origin+"/@fs"+fileURLToPath(new URL("./dock-wait-fixture.html",import.meta.url))+"?"+(queued ? "queue=1&" : "")+"wait="+encodeURIComponent(reason)});
    await until(`document.querySelector('.ws-team-lead .st')?.textContent === ${JSON.stringify(reason)}`);
    await js("document.fonts.ready");
    await js(`(() => { const b=document.querySelector(".right-panel-toggle"); if (b && (b.getAttribute("aria-pressed") === "true") !== ${name === "wide"}) b.click(); })()`);
    if (name === "wide") await until('!!document.querySelector(".work-dock:not([hidden])")');
    const facts=await js(`(() => { const s=document.querySelector(".dock-surface"), lead=s.querySelector(".ws-team-lead"), status=lead.querySelector(".st"), plan=s.querySelector(".ws-plan-fab"), team=s.querySelector(".ws-team-all"), field=s.querySelector("textarea"), bar=s.querySelector(".c-bar"), rect=e=>{const r=e.getBoundingClientRect();return {left:r.left,right:r.right,top:r.top,bottom:r.bottom,width:r.width}};return {surface:rect(s),lead:rect(lead),status:rect(status),plan:plan&&rect(plan),team:rect(team),field:rect(field),bar:rect(bar),label:lead.getAttribute("aria-label"),text:status.textContent,scroll:s.scrollWidth,client:s.clientWidth}; })()`);
    console.log(name,JSON.stringify(facts));
    if(process.argv.includes("--baseline")) continue;
    assert.ok(facts.plan && facts.status.right <= facts.lead.right+1 && facts.lead.right <= facts.plan.left+1 && facts.plan.right <= facts.team.left+1, "status or controls overlap");
    assert.ok(facts.team.right <= facts.surface.right+1 && facts.scroll <= facts.client+1, "dock overflows");
    assert.ok(facts.label.includes(reason), "full reason accessible in lead label");
    assert.ok(facts.field.width>0 && facts.bar.width>0);
    if(process.argv[2] && !process.argv[2].startsWith("--") && ["wide","compact"].includes(name)) {await mkdir(process.argv[2],{recursive:true});const shot=await send("Page.captureScreenshot",{format:"png"});await writeFile(resolve(process.argv[2], "dock-memory-wait-"+name+".png"),Buffer.from(shot.data,"base64"));}
    if (name === "compact") {
      const point = await js('(() => {const r=document.querySelector(".ws-team-lead").getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()');
      await send("Input.dispatchTouchEvent",{type:"touchStart",touchPoints:[point]});
      await send("Input.dispatchTouchEvent",{type:"touchEnd",touchPoints:[]});
    } else {
      await js('document.querySelector(".ws-team-lead").focus()');
      for (const type of ["keyDown", "keyUp"]) await send("Input.dispatchKeyEvent", {type, key:"Enter", code:"Enter", windowsVirtualKeyCode:13, ...(type === "keyDown" ? {text:"\r"} : {})});
    }
    await until('!!document.querySelector(".dock-worker-detail .d-title .st")');
    const detail = await js(`(() => { const dock=document.querySelector(".work-dock"); const nodes=[...dock.querySelectorAll(".dock-worker-detail .d-title .st")]; return nodes.map(e => {const r=e.getBoundingClientRect();const p=e.closest(".dock-worker-detail").getBoundingClientRect();return {text:e.textContent, width:r.width, right:r.right, parentRight:p.right, scroll:e.scrollWidth, client:e.clientWidth, display:getComputedStyle(e).display, whiteSpace:getComputedStyle(e).whiteSpace};}); })()`);
    console.log("detail", name, JSON.stringify(detail));
    assert.ok(detail.some(x=>x.text.includes(reason) && x.width>0 && x.right<=x.parentRight+1 && x.scroll<=x.client+1), "full reason visible in worker detail");
    await js("localStorage.clear()");

  }
} finally { ws?.close(); browser.kill("SIGTERM"); await new Promise(ok=>browser.once("exit",ok)); }
