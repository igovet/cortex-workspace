// Foreground no-paid browser smoke. The URL capability never goes to stdout.
import {spawn} from "node:child_process";
import {readFile, writeFile, mkdir} from "node:fs/promises";
import {readFileSync, writeFileSync} from "node:fs";
import {resolve} from "node:path";
import {setTimeout as delay} from "node:timers/promises";
const scratch = process.env.WEBDEV_SCRATCH;
if (!scratch) throw Error("Run under scripts/web-dev.sh");
const url = await readFile(resolve(scratch,"url"),"utf8");
const seeded = await readFile(resolve(scratch,"seed.json"),"utf8").then(JSON.parse, () => null);
const endpoint = new URL("/__webdev/rpc", url);
const token = new URL(url).hash.slice(1);
const request = (headers, operation, message={}) => fetch(endpoint, {method:"POST", headers:{"content-type":"application/json",...headers}, body:JSON.stringify({operation, message})});
if ((await request({}, "service.status")).status !== 403) throw Error("Missing token was accepted");
if ((await request({"x-webdev-token":token, origin:"https://example.invalid"}, "service.status")).status !== 403) throw Error("Foreign origin was accepted");
if ((await request({"x-webdev-token":token}, "executions.prompt")).status !== 400) throw Error("Engine action was accepted");
if ((await request({"x-webdev-token":token}, "executions.control",{action:"worker_message"})).status !== 400) throw Error("Worker action was accepted");
if ((await request({"x-webdev-token":token}, "native.history.follow")).status !== 400) throw Error("Native follow was accepted");
if ((await request({"x-webdev-token":token}, "tasks.create", {operation:"tasks.create",payload:{description:"draft"}})).status !== 400) throw Error("Automatic title request was accepted");
const status = await request({"x-webdev-token":token}, "service.status");
if (!status.ok || (await status.json()).result.channel !== "dev") throw Error("Dev service not observed");
const uploaded = await request({"x-webdev-token":token}, "machine.call", {op:"product.attachment",params:{action:"upload",files:[{name:"sample.txt",mimeType:"text/plain",data:"aGVsbG8="}]}});
const stored = await uploaded.json();
if (!uploaded.ok || stored.result?.ok !== true || !stored.result.result?.[0]?.sha256) throw Error("Attachment upload failed");
const read = await request({"x-webdev-token":token}, "machine.call", {op:"product.attachment",params:{action:"read",sha256:stored.result.result[0].sha256}});
const body = await read.json();
if (!read.ok || body.result?.ok !== true || body.result.result?.data !== "aGVsbG8=") throw Error("Attachment readback failed");
const eventsController=new AbortController();
const events=await fetch(new URL("/__webdev/events",url),{headers:{"x-webdev-token":token},signal:eventsController.signal});
if(!events.ok || !events.body) throw Error("Event stream unavailable");
const eventReader=events.body.getReader();
const nextEvent=(async()=>{
  let pending="";
  while(!pending.includes("\n")) {
    const {value,done}=await eventReader.read();
    if(done) throw Error("Event stream closed");
    pending+=new TextDecoder().decode(value);
  }
  return JSON.parse(pending.slice(0,pending.indexOf("\n")));
})();
void nextEvent.catch(()=>{}); // Handle an early failure until the check awaits it.
const out = resolve(process.cwd(), ".workspace-build/web-dev-evidence");
await mkdir(out,{recursive:true,mode:0o700});
const browser = spawn(process.env.WEBDEV_CHROME || "/usr/bin/google-chrome", [
  "--headless","--disable-gpu","--no-first-run",
  "--remote-debugging-address=127.0.0.1","--remote-debugging-port=0",
  "--user-data-dir="+resolve(scratch,"chrome"),"about:blank"
], {stdio:"ignore"});
let ws;
try {
  let port;
  for (let i=0;i<200;i++) {
    if (browser.exitCode !== null) throw Error("Browser exited at startup");
    try { port=(await readFile(resolve(scratch,"chrome/DevToolsActivePort"),"utf8")).split("\n")[0]; break; }
    catch { await delay(50); }
  }
  if (!port) throw Error("Browser debugger did not start");
  const info=await (await fetch("http://127.0.0.1:"+port+"/json/version")).json();
  ws = new WebSocket(info.webSocketDebuggerUrl);
  await new Promise((ok,fail) => {ws.onopen=ok;ws.onerror=fail;});
  let id=0;
  const waiting=new Map();
  ws.onmessage=e=>{const m=JSON.parse(e.data);if(m.id && waiting.has(m.id)) {
    const {ok,fail}=waiting.get(m.id);waiting.delete(m.id);
    m.error ? fail(Error("Browser command refused")) : ok(m.result);
  }};
  function call(method,params={},sessionId) {
    return new Promise((ok,fail)=>{const n=++id;waiting.set(n,{ok,fail});ws.send(JSON.stringify({id:n,method,params,...(sessionId?{sessionId}:{})}));});
  }
  const target=await call("Target.createTarget",{url:"about:blank"});
  const {sessionId}=await call("Target.attachToTarget",{targetId:target.targetId,flatten:true});
  await call("Page.enable",{},sessionId);
  await call("Emulation.setDeviceMetricsOverride",{width:1280,height:800,deviceScaleFactor:1,mobile:false},sessionId);
  await call("Page.navigate",{url},sessionId);
  async function evaluate(expression) {
    const r=await call("Runtime.evaluate",{expression,returnByValue:true,awaitPromise:true},sessionId);
    if(r.exceptionDetails) throw Error("Browser evaluation failed");
    return r.result.value;
  }
  let ready=false;
  for(let i=0;i<300;i++) {
    ready=await evaluate("document.body.innerText.includes('Connected') && document.body.innerText.includes('Web development')");
    if(ready) break;
    await delay(100);
  }
  if(!ready) throw Error("Connected fixture did not render");
  // Edit an actual development UI module, observe Vite update this same page,
  // then restore its exact bytes. Refuse to overwrite a concurrent change.
  const probe=resolve(process.cwd(),"packages/workspace-ui/production/web-dev-hmr.ts");
  const original=readFileSync(probe,"utf8");
  const changed=original.replace('"baseline"','"observed-hot-update"');
  if(changed===original || await evaluate("document.documentElement.dataset.webdevHotProbe")!=="baseline")
    throw Error("Hot-update probe baseline missing");
  const restore=()=>{if(readFileSync(probe,"utf8")===changed) writeFileSync(probe,original);};
  process.once("exit",restore);
  const terminate=()=>{restore();process.exit(143);};
  process.once("SIGTERM",terminate); process.once("SIGINT",terminate);
  try {
    const timeOrigin=await evaluate("performance.timeOrigin");
    writeFileSync(probe,changed);
    let updated=false;
    for(let i=0;i<200;i++) {
      updated=await evaluate("document.documentElement.dataset.webdevHotProbe === 'observed-hot-update'");
      if(updated) break;
      await delay(100);
    }
    if(!updated || await evaluate("performance.timeOrigin")!==timeOrigin)
      throw Error("Vite hot update was not observed on the existing page");
  } finally {
    restore();
    process.removeListener("exit",restore);
    process.removeListener("SIGTERM",terminate); process.removeListener("SIGINT",terminate);
  }
  if(readFileSync(probe,"utf8")!==original) throw Error("Hot-update source was not restored");
  console.log("Vite propagated a UI module edit to the existing browser page; source restored.");
  // Exercise an actual pointer against the project row.
  const box=await evaluate(`(() => {const e=[...document.querySelectorAll("button,a,div")].find(x=>x.textContent.trim()==="Web development" && x.getBoundingClientRect().width>0);if(!e)return null;const r=e.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
  if(!box) throw Error("Project target not rendered");
  await call("Input.dispatchMouseEvent",{type:"mouseMoved",...box},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...box},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...box},sessionId);
  await delay(500);
  let projectOpened=false;
  for(let i=0;i<100;i++) {
    projectOpened=await evaluate(seeded
      ? "document.body.innerText.includes('Synthetic history 0')"
      : "document.body.innerText.includes('No tasks in this project yet')");
    if(projectOpened) break;
    await delay(100);
  }
  if (!projectOpened) throw Error("Project or seeded tasks did not render after pointer input");
  if (seeded) {
    const history=await request({"x-webdev-token":token},"native.query",{
      protocol:{major:2,mapping:2},requestId:"seed-history",projectId:seeded.projectId,
      operation:"history.page",payload:{target:"webdev-draft-0",cursor:null,limit:20}
    });
    const result=await history.json();
    const page=result.result?.data?.value;
    if(!history.ok || !Array.isArray(page?.items) || page.items.length!==20 ||
       !page.items.some(item=>String(item.text).includes("Synthetic conversation 0 message")))
      throw Error("Seeded history page did not return synthetic messages");
    const factsResponse=await request({"x-webdev-token":token},"machine.call",{
      op:"product.facts",projectId:seeded.projectId,params:{}
    });
    const facts=await factsResponse.json();
    if(!factsResponse.ok || !facts.result?.result?.workers?.some(w=>w.id==="webdev-worker"))
      throw Error("Seeded worker was not projected by the service");
    if(!facts.result?.result?.product?.messages?.some(m=>m.workerId==="webdev-worker" && m.delivery==="queued" && m.text==="Synthetic queued worker guidance"))
      throw Error("Seeded worker guidance was not projected");
    const taskBox=await evaluate(`(() => {const e=[...document.querySelectorAll("a,button")].find(x=>x.textContent.includes("Synthetic history 0") && x.getBoundingClientRect().width>0);if(!e)return null;const r=e.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
    if(!taskBox) throw Error("Seeded task link unavailable");
    await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...taskBox},sessionId);
    await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...taskBox},sessionId);
    let shown=false;
    for(let i=0;i<200;i++) {
      shown=await evaluate("document.body.innerText.includes('Synthetic conversation 0 message')");
      if(shown) break;
      await delay(100);
    }
    if(!shown) throw Error("Seeded conversation did not render");
    // Read the same focused projection the task screen uses, then observe the
    // accepted card through its normal conversation route.
    const scopeResponse=await request({"x-webdev-token":token},"machine.call",{
      op:"product.facts",projectId:seeded.projectId,params:{taskIds:["webdev-draft-0"]}
    });
    const scopeBody=await scopeResponse.json();
    const scopeTask=scopeBody.result?.result?.product?.tasks?.["webdev-draft-0"];
    if(!scopeResponse.ok || scopeTask?.acceptance?.automatic!==true ||
       !scopeTask.result?.originalGoal?.includes("measure speed and memory") ||
       !scopeTask.result?.criteria?.some(c=>c.id==="ios" && c.status==="open") ||
       !scopeTask.result?.openChecks?.some(c=>c.name.includes("Android")) ||
       !scopeTask.result?.openChecks?.some(c=>c.name.includes("iOS")))
      throw Error("Accepted result scope was not projected by the real service");
    let scopeShown=false;
    for(let i=0;i<200;i++) {
      scopeShown=await evaluate(`(() => {const card=[...document.querySelectorAll(".rcard")].find(e=>e.textContent.includes("Synthetic build 47"));
        return !!card && card.textContent.includes("accepted automatically") &&
          !card.textContent.includes("Synthetic original request") && card.textContent.includes("Still open or unassessed") &&
          card.textContent.includes("Android speed and memory measurements") && card.textContent.includes("iOS speed and memory measurements");})()`);
      if(scopeShown) break;
      await delay(100);
    }
    if(!scopeShown) throw Error("Accepted result scope did not render on the task conversation");
    const scopeShot=await call("Page.captureScreenshot",{format:"png"},sessionId);
    await writeFile(resolve(out,"seeded-accepted-scope.png"),Buffer.from(scopeShot.data,"base64"),{mode:0o600});
    console.log("Accepted result scope projected and rendered on the task conversation; screenshot saved.");
    const historyShot=await call("Page.captureScreenshot",{format:"png"},sessionId);
    await writeFile(resolve(out,"seeded-history.png"),Buffer.from(historyShot.data,"base64"),{mode:0o600});
    console.log("Seeded history page and rendered conversation observed; screenshot saved.");
    const pressTarget=async (expression, scroll = false) => {
      let point=null;
      for(let i=0;i<100;i++) {
        point=await evaluate(`(() => {const e=${expression};if(!e)return null;if(${scroll})e.scrollIntoView({block:"nearest"});const r=e.getBoundingClientRect();return r.width && r.height ? {x:r.x+r.width/2,y:r.y+r.height/2}:null})()`);
        if(point) break;
        await delay(100);
      }
      if(!point) throw Error("Pointer target unavailable: "+expression);
      await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...point},sessionId);
      await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...point},sessionId);
    };
    const openWorkDetails = async () => {
      const closedToggle = "document.querySelector('.titlebar button[aria-label=\"Work panel\"][aria-pressed=false]')";
      if (await evaluate(`Boolean(${closedToggle})`)) await pressTarget(closedToggle);
      for(let i=0;i<100;i++) {
        if(await evaluate("document.querySelector('.work-dock:not([hidden]) .work-dock-overview')?.getClientRects().length > 0")) return;
        await delay(100);
      }
      throw Error("Work details dock did not open");
    };
    await openWorkDetails();
    await pressTarget("document.querySelector('.work-dock:not([hidden]) .work-dock-roster-open')");
    await pressTarget("document.querySelector('.work-dock:not([hidden]) .dock-worker-directory a[href$=\"/workers/webdev-worker\"]')");
    let workerOpened=false;
    for(let i=0;i<100;i++) {
      workerOpened=await evaluate(`(() => {
        const worker=document.querySelector('.work-dock:not([hidden]) .livepane');
        return location.pathname.endsWith('/workers/webdev-worker') && worker?.querySelector('.d-title .st')?.textContent === 'Finished'
          && !!worker.querySelector('.stream') && !worker.querySelector('[aria-label="Worker composer"]')
          && document.querySelector('.task-conversation-column .task-conversation')?.getClientRects().length > 0;
      })()`);
      if(workerOpened) break;
      await delay(100);
    }
    if(!workerOpened) throw Error("Seeded finished worker did not open as read-only activity beside the conversation");
    const workerView=await call("Page.captureScreenshot",{format:"png"},sessionId);
    await writeFile(resolve(out,"seeded-worker.png"),Buffer.from(workerView.data,"base64"),{mode:0o600});
    console.log("Seeded finished worker observed in the work panel; screenshot saved. Queued guidance verified in the service projection; rendered queued guidance unobserved.");
    // Normal real-service task routes: synthetic file contention is observable without starting an engine.
    const waitDiagnostic=async () => {
      const response=await request({"x-webdev-token":token},"native.query",{protocol:{major:2,mapping:2},requestId:"synthetic-wait-diagnostic",projectId:seeded.projectId,operation:"tasks.get",payload:{id:"webdev-draft-2"}});
      const body=await response.json();
      const task=body.result?.data?.value;
      const diagnostic={httpStatus:response.status,replyType:body.result?.data?.type,errorCode:body.error?.code,
        task:task && {taskId:task.taskId,phase:task.phase,runtimeState:task.runtimeState,executionState:task.executionState,warnings:task.warnings,waitReason:task.waitReason,filesWait:task.filesWait,orchestrationWaits:task.orchestrationWaits},
        ui:await evaluate(`(() => ({path:location.pathname,waits:[...document.querySelectorAll('.ws-waiting')].map(e=>e.textContent),strips:[...document.querySelectorAll('.l-lane .l-strip')].map(e=>e.textContent),loading:[...document.querySelectorAll('[aria-busy="true"]')].map(e=>e.getAttribute('aria-label'))}))()`)};
      await writeFile(resolve(out,"seeded-wait-diagnostic.json"),JSON.stringify(diagnostic,null,2),{mode:0o600});
      console.log("Synthetic wait diagnostic: "+JSON.stringify(diagnostic));
    };
    const openWait=async () => {
      await pressTarget(`[...document.querySelectorAll('a.nav')].find(e=>e.textContent.trim()==='Home' && e.getBoundingClientRect().width>0)`);
      await pressTarget(`[...document.querySelectorAll('a')].find(e=>e.textContent.trim()==='Web development' && e.getBoundingClientRect().width>0)`);
      await pressTarget(`[...document.querySelectorAll("a,button")].find(e=>e.textContent.includes("Synthetic history 2"))`);
      for(let i=0;i<100;i++) {
        if(await evaluate(`!!document.querySelector('.ws-waiting .ws-file-wait-link')`)) return;
        await delay(100);
      }
      await waitDiagnostic();
      throw Error("Real-service file wait did not render in conversation (safe synthetic projection retained in seeded-wait-diagnostic.json)");
    };
    await openWait();
    const fileLink="document.querySelector('.ws-waiting a.ws-file-wait-link')";
    if(!await evaluate(`(() => {
      const wait=document.querySelector('.ws-waiting'), link=${fileLink};
      link.scrollIntoView({block:"nearest"});
      const rect=link.getBoundingClientRect(), viewport=wait.closest('.timeline')?.getBoundingClientRect();
      return link.textContent==='src/synthetic-settings.rs' && rect.width>0 && rect.height>0 &&
        rect.left>=0 && rect.right<=innerWidth && rect.top>=0 && rect.bottom<=innerHeight &&
        (!viewport || (rect.top>=viewport.top && rect.bottom<=viewport.bottom)) &&
        wait.textContent.includes('Synthetic history 1') && wait.textContent.includes('Work resumes automatically') &&
        !document.querySelector('.l-lane .l-strip') && !wait.querySelector('details');
    })()`))
      throw Error("The sole file wait path was not directly visible in the conversation");
    const waitShot=await call("Page.captureScreenshot",{format:"png"},sessionId);
    await writeFile(resolve(out,"seeded-file-wait.png"),Buffer.from(waitShot.data,"base64"),{mode:0o600});
    await pressTarget(fileLink, true);
    for(let i=0;i<100;i++) {
      if(await evaluate(`location.pathname.endsWith('/t/webdev-draft-2/code') && new URLSearchParams(location.search).get('file')==='src/synthetic-settings.rs' && document.body.innerText.includes('WEBDEV_WAIT_FIXTURE')`)) break;
      await delay(100);
    }
    if(!await evaluate(`location.pathname.endsWith('/t/webdev-draft-2/code') && new URLSearchParams(location.search).get('file')==='src/synthetic-settings.rs' && document.body.innerText.includes('WEBDEV_WAIT_FIXTURE')`))
      throw Error("File wait link did not open the fixture file in the waiting task's Code tab");
    await openWait();
    const holderHref=await evaluate(`document.querySelector('.ws-waiting a:not(.ws-file-wait-link)').getAttribute('href')`);
    if(!holderHref?.includes('/t/webdev-draft-1')) throw Error('File-holder link does not target the synthetic holding task');
    await pressTarget(`document.querySelector('.ws-waiting a:not(.ws-file-wait-link)')`);
    for(let i=0;i<100;i++) {
      if(await evaluate(`location.pathname+location.search===${JSON.stringify(holderHref)}`)) break;
      await delay(100);
    }
    if(!await evaluate(`location.pathname+location.search===${JSON.stringify(holderHref)}`)) throw Error("File-holder link did not open the holding task");
    await openWait();
    await openWorkDetails();
    if(await evaluate(`!!document.querySelector('[aria-label="Waiting"], .ws-wait-list')`))
      throw Error("Future-step Waiting section was rendered");
    const waitCardsShot=await call("Page.captureScreenshot",{format:"png"},sessionId);
    await writeFile(resolve(out,"seeded-work-details.png"),Buffer.from(waitCardsShot.data,"base64"),{mode:0o600});
    console.log("Real-service synthetic file wait, Code and holder links, and Work details without future-step Waiting section observed; screenshots saved.");
  }
  const button = await evaluate(`(() => {const e=[...document.querySelectorAll("button,a.nav")].find(x=>x.textContent.trim().startsWith("New task") && x.getBoundingClientRect().width>0);if(!e)return null;const r=e.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
  if(!button) throw Error("New task button unavailable");
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...button},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...button},sessionId);
  let input;
  for(let i=0;i<100;i++) {
    input=await evaluate(`(() => {if(!document.querySelector('[aria-label="Task title (optional)"]'))return null;const e=document.querySelector("textarea");if(!e)return null;const r=e.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
    if(input) break;
    await delay(100);
  }
  if(!input) throw Error("Task composer not rendered");
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...input},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...input},sessionId);
  await call("Input.insertText",{text:"Long draft ".repeat(10000)},sessionId);
  const length=await evaluate("document.querySelector('textarea').value.length");
  if(length!==110000) throw Error("Long draft not retained");
  const shot=await call("Page.captureScreenshot",{format:"png"},sessionId);
  await writeFile(resolve(out,"connected.png"),Buffer.from(shot.data,"base64"),{mode:0o600});
  const titleBox=await evaluate(`(() => {const e=document.querySelector('[aria-label="Task title (optional)"]');if(!e)return null;const r=e.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
  if(!titleBox) throw Error("Draft title input unavailable");
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...titleBox},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...titleBox},sessionId);
  await call("Input.insertText",{text:"Web loop draft"},sessionId);
  const saveBox=await evaluate(`(() => {const e=document.querySelector('[aria-label="Save draft"]');if(!e || e.getAttribute("aria-disabled")==="true")return null;const r=e.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
  if(!saveBox) throw Error("Save draft unavailable");
  if(!await evaluate(`document.querySelector('[aria-label="Save draft"]').contains(document.elementFromPoint(${saveBox.x},${saveBox.y}))`))
    throw Error("Save draft is obscured at its pointer target");
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...saveBox},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...saveBox},sessionId);
  let saved=false;
  for(let i=0;i<200;i++) {
    saved=await evaluate("document.body.innerText.includes('Web loop draft') && !document.querySelector('[aria-label=\\\"Task title (optional)\\\"]')");
    if(saved) break;
    await delay(100);
  }
  if(!saved) {
    const diagnostics=await evaluate(`(() => {const e=document.querySelector('[aria-label="Save draft"]');const r=e?.getBoundingClientRect();const hit=r&&document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);return {location:location.pathname,viewport:{w:innerWidth,h:innerHeight},save:e?{disabled:e.disabled,ariaDisabled:e.getAttribute('aria-disabled'),rect:{x:r.x,y:r.y,w:r.width,h:r.height},hit:hit?.outerHTML?.slice(0,500)}:null,alerts:[...document.querySelectorAll('[role="alert"],.error,[aria-live]')].map(x=>x.textContent?.slice(0,400)),buttons:[...document.querySelectorAll('button')].map(x=>({text:x.textContent?.trim().slice(0,100),label:x.getAttribute('aria-label'),disabled:x.disabled})),hasTitle:!!document.querySelector('[aria-label="Task title (optional)"]'),hasDraft:document.body.innerText.includes('Web loop draft')}})()`);
    await writeFile(resolve(out,"draft-failure.json"),JSON.stringify(diagnostics,null,2),{mode:0o600});
    const failureShot=await call("Page.captureScreenshot",{format:"png"},sessionId);
    await writeFile(resolve(out,"draft-failure.png"),Buffer.from(failureShot.data,"base64"),{mode:0o600});
    for (const [label,operation,message] of [
      ["product-board","machine.call",{op:"product.board",projectId:seeded.projectId,params:{}}],
      ["product-facts","machine.call",{op:"product.facts",projectId:seeded.projectId,params:{}}],
    ]) {
      try {const response=await request({"x-webdev-token":token},operation,message);const body=await response.text();await writeFile(resolve(out,"draft-failure-"+label+".json"),body,{mode:0o600});console.error("draft RPC",label,"status",response.status,"bytes",body.length);}
      catch(error){console.error("draft RPC",label,"error",String(error));}
    }
    console.error("Draft failure diagnostics saved:",JSON.stringify(diagnostics));
    throw Error("Draft save did not complete");
  }
  const event=await Promise.race([nextEvent,delay(10000).then(()=>{throw Error("No framed service event");})]);
  if(!event || typeof event.type!=="string") throw Error("Invalid service event");
  console.log("A newline-framed service event was observed after subscription.");
  console.log("Connected fixture opened by pointer; 110000-character draft saved; screenshot saved to .workspace-build/web-dev-evidence/connected.png");
  // The separate scripted fixture has a fake working worker and never calls the service.
  await call("Page.navigate",{url:new URL("/__webdev-worker?view=workers",url).href},sessionId);
  let workerInput;
  for(let i=0;i<200;i++) {
    workerInput=await evaluate(`(() => {const e=document.querySelector('[aria-label="Worker composer"] textarea:not([disabled])'); if(!e)return null;const r=e.getBoundingClientRect();return r.width ? {x:r.x+r.width/2,y:r.y+r.height/2} : null})()`);
    if(workerInput) break;
    await delay(100);
  }
  if(!workerInput) throw Error("Mock working-worker composer did not render");
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...workerInput},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...workerInput},sessionId);
  await call("Input.insertText",{text:"Synthetic worker message"},sessionId);
  if(!await evaluate("document.querySelector('[aria-label=\\\"Worker composer\\\"] textarea')?.value === 'Synthetic worker message'"))
    throw Error("Mock worker composer did not retain input");
  const workerShot=await call("Page.captureScreenshot",{format:"png"},sessionId);
  await writeFile(resolve(out,"mock-worker.png"),Buffer.from(workerShot.data,"base64"),{mode:0o600});
  console.log("No-engine worker mock opened and accepted text; screenshot saved.");
  // Coordinator Auto on the real production UI and port, over scripted data: a test-only catalogue and a resolved route, no
  // engine, account or service. It proves the control and its rendering; the runtime is covered by the targeted source tests.
  await call("Page.navigate",{url:new URL("/__webdev-worker?view=coordinator",url).href},sessionId);
  const menuExpr="document.querySelector('[aria-label=\"Task settings\"][popover]')";
  const itemExpr=label=>`[...${menuExpr}.querySelectorAll('[role="menuitem"]')].find(b=>b.querySelector('.grow')?.firstChild?.textContent===${JSON.stringify(label)})`;
  const pressAt=async expression => {
    let point=null;
    for(let i=0;i<100;i++) {
      point=await evaluate(`(() => {const e=${expression};if(!e)return null;const r=e.getBoundingClientRect();return r.width && r.height ? {x:r.x+r.width/2,y:r.y+r.height/2}:null})()`);
      if(point) break;
      await delay(100);
    }
    if(!point) throw Error("Coordinator pointer target unavailable: "+expression);
    await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...point},sessionId);
    await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...point},sessionId);
  };
  const until=async (expression,failure) => {
    for(let i=0;i<150;i++) { if(await evaluate(expression)) return; await delay(100); }
    throw Error(failure);
  };
  await until(`!!${menuExpr}?.querySelector('[role="menuitem"]') && document.querySelector('[data-route-model]')?.textContent==='Auto'`,"Coordinator section did not render Auto for the scripted task");
  const openMenu=async () => {
    if(await evaluate(`${menuExpr}.matches(':popover-open')`)) return;
    await pressAt(`document.querySelector('[popovertarget="'+${menuExpr}.id+'"]')`);
    await until(`${menuExpr}.matches(':popover-open')`,"Coordinator menu did not open");
  };
  await openMenu();
  const headings=await evaluate(`[...${menuExpr}.querySelectorAll('.mi-h')].map(h=>h.textContent)`);
  for(const heading of ["Coordinator","Routing strategy"]) if(!headings.includes(heading)) throw Error("Coordinator section is missing: "+heading);
  const chosen=await evaluate(`[...${menuExpr}.querySelectorAll('[role="menuitem"]')].map(b=>({label:b.querySelector('.grow')?.firstChild?.textContent,checked:!!b.querySelector('.i-check')}))`);
  for(const label of ["Auto","Balanced","Adaptive escalation"]) if(!chosen.some(i=>i.label===label && i.checked))
    throw Error(`Auto, Balanced and Adaptive escalation are not shown as chosen: ${JSON.stringify(chosen)}`);
  if(await evaluate(`(${itemExpr("Classifier")}).querySelector('.sub').textContent`)!=="6 Luna, Low" || await evaluate(`(${itemExpr("Model pool")}).querySelector('.sub').textContent`)!=="Coordinator models (1)")
    throw Error("Classifier or model pool are not shown");
  await pressAt(itemExpr("Quality"));
  await until("displayFixture.savedSettings().some(s=>s.coordinator?.mode==='auto' && s.coordinator.strategy==='quality' && s.coordinator.adaptiveEscalation===true)","The Quality strategy was not saved with adaptive escalation on");
  await until(`document.querySelector('[data-route-effort]')?.textContent==='Quality'`,"The chosen strategy is not shown on the control");
  await openMenu();
  await pressAt(itemExpr("Adaptive escalation"));
  await until("displayFixture.savedSettings().some(s=>s.coordinator?.strategy==='quality' && s.coordinator.adaptiveEscalation===false)","Turning adaptive escalation off was not saved");
  console.log("Coordinator Auto control observed over scripted data: section, strategy, escalation, classifier and pool shown; Quality and escalation-off saved.");
  const autoShot=await call("Page.captureScreenshot",{format:"png"},sessionId);
  await writeFile(resolve(out,"coordinator-auto.png"),Buffer.from(autoShot.data,"base64"),{mode:0o600});
  const closedToggle="document.querySelector('.titlebar button[aria-label=\"Work panel\"][aria-pressed=false]')";
  if(await evaluate(`Boolean(${closedToggle})`)) await pressAt(closedToggle);
  await until("!!document.querySelector('[data-auto-route]')","The resolved Auto route did not render in the task's run details");
  const route=(await evaluate("document.querySelector('[data-auto-route]').textContent")).replace(/\s+/g,"");
  for(const part of ["Autorouting","Resolvedmodel6Sol","Selectionreason","Classificationconfidence92%"]) if(!route.includes(part)) throw Error("Resolved Auto route is missing: "+part);
  console.log("Resolved Auto route (model, selection reason, confidence) rendered from scripted data.");
} finally {
  eventsController.abort();
  ws?.close();
  browser.kill("SIGTERM");
  await Promise.race([new Promise(ok=>browser.once("exit",ok)),delay(5000)]);
  if(browser.exitCode === null) {browser.kill("SIGKILL");await new Promise(ok=>browser.once("exit",ok));}
}
