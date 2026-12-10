// Capture the real, private seeded web loop. The capability URL is never printed.
import {spawn} from "node:child_process";
import {readFile, writeFile, mkdir} from "node:fs/promises";
import {resolve} from "node:path";
import {setTimeout as delay} from "node:timers/promises";

const scratch=process.env.WEBDEV_SCRATCH;
if (!scratch || process.argv.length !== 3) throw Error("Run under web-dev.sh with one output directory");
const specimen=JSON.parse(await readFile(resolve(scratch,"slice-specimen.json"),"utf8"));
if (specimen.profile !== "slice") throw Error("Slice seed required");
const url=await readFile(resolve(scratch,"url"),"utf8");
const out=resolve(process.argv[2]);
await mkdir(out,{recursive:true});
const browser=spawn(process.env.WEBDEV_CHROME || "/usr/bin/google-chrome",[
  "--headless","--disable-gpu","--no-first-run","--remote-debugging-address=127.0.0.1",
  "--remote-debugging-port=0","--user-data-dir="+resolve(scratch,"capture-chrome"),"about:blank"
],{stdio:"ignore"});
let ws;
try {
  let port;
  for(let i=0;i<200;i++) {
    if(browser.exitCode!==null) throw Error("Chrome exited");
    try {port=(await readFile(resolve(scratch,"capture-chrome/DevToolsActivePort"),"utf8")).split("\n")[0];break} catch {await delay(50)}
  }
  if(!port) throw Error("Chrome debugger unavailable");
  const info=await (await fetch("http://127.0.0.1:"+port+"/json/version")).json();
  ws=new WebSocket(info.webSocketDebuggerUrl);
  await new Promise((ok,fail)=>{ws.onopen=ok;ws.onerror=fail});
  let id=0; const pending=new Map();
  ws.onmessage=e=>{const m=JSON.parse(e.data);if(m.id && pending.has(m.id)) {
    const {ok,fail}=pending.get(m.id);pending.delete(m.id);
    m.error?fail(Error(JSON.stringify(m.error))):ok(m.result);
  }};
  const call=(method,params={},sessionId)=>new Promise((ok,fail)=>{const n=++id;pending.set(n,{ok,fail});ws.send(JSON.stringify({id:n,method,params,...(sessionId?{sessionId}:{})}))});
  const target=await call("Target.createTarget",{url:"about:blank"});
  const {sessionId}=await call("Target.attachToTarget",{targetId:target.targetId,flatten:true});
  await call("Page.enable",{},sessionId);
  const evaluate=async expression=>{const r=await call("Runtime.evaluate",{expression,returnByValue:true,awaitPromise:true},sessionId);if(r.exceptionDetails)throw Error("Browser evaluation failed: "+expression);return r.result.value};
  const until=async (expression,label)=>{for(let i=0;i<300;i++){if(await evaluate(expression))return;await delay(100)} console.error("Visible text:",await evaluate("document.body.innerText"));throw Error("Not rendered: "+label)};
  await call("Emulation.setDeviceMetricsOverride",{width:1280,height:800,deviceScaleFactor:1,mobile:false},sessionId);
  await call("Page.navigate",{url},sessionId);
  await until("document.body.innerText.includes('Connected') && document.body.innerText.includes('Web development')","connected project");
  const machine=await evaluate("location.pathname.split('/')[2]");
  if(!machine) throw Error("Machine route unavailable");
  const encoded=encodeURIComponent(machine);
  const root="/m/"+encoded;
  const cases=[
    ["conversation-question",root+"/t/"+specimen.question.taskId,[[960,540],[1280,800],[1920,1080]],specimen.question.questionId,"Which option should the worker use?"],
    ["conversation-result",root+"/t/"+specimen.done.taskId,[[960,540],[1280,800],[1920,1080]],null,"Synthetic build 47"],
    ["board-columns",root+"/board",[[960,540],[1280,800],[1920,1080]],null,"Synthetic history 1"],
    ["settings-defaults","/settings/machine/"+encoded+"/orchestration/defaults",[[960,540],[1280,800],[1920,1080]],null,"Defaults"],
    ["home-first-view",root,[[390,844]],null,"Synthetic history 1"],
    ["conversation-phone",root+"/t/"+specimen.question.taskId,[[390,844]],specimen.question.questionId,"Which option should the worker use?"]
  ];
  const inventory=[];
  for(const theme of ["light","dark"]) for(const [screen,path,sizes,question,visible] of cases) for(const [width,height] of sizes) {
    await call("Emulation.setDeviceMetricsOverride",{width,height,deviceScaleFactor:1,mobile:false},sessionId);
    await evaluate(`localStorage.setItem("cw.theme",${JSON.stringify(theme)});document.documentElement.dataset.theme=${JSON.stringify(theme)};document.documentElement.style.colorScheme=${JSON.stringify(theme)};history.pushState({}, "", ${JSON.stringify(path)});window.dispatchEvent(new PopStateEvent("popstate"))`);
    await until(`document.body.innerText.includes(${JSON.stringify(visible)})`,screen+" "+width+" "+theme);
    if(screen === "conversation-result") {
      await until(`Array.from(document.querySelectorAll('.rcard')).some(e=>e.textContent.includes('Synthetic build 47') && e.textContent.toLowerCase().includes('accepted automatically'))`,"accepted result");
      await call("Input.dispatchMouseEvent",{type:"mouseWheel",x:width-30,y:height/2,deltaX:0,deltaY:-900},sessionId);
      await evaluate(`Array.from(document.querySelectorAll('.rcard')).find(e=>e.textContent.includes('Synthetic build 47')).scrollIntoView({block:'start'})`);
      await delay(1200); // Wait for initial conversation scroll restoration.
      await evaluate(`Array.from(document.querySelectorAll('.rcard')).find(e=>e.textContent.includes('Synthetic build 47')).scrollIntoView({block:'start'})`);
      await delay(300);
      await until(`(() => {const e=Array.from(document.querySelectorAll('.rcard')).find(e=>e.textContent.includes('Synthetic build 47'));const r=e.getBoundingClientRect();return r.top>=40 && r.top<innerHeight/2})()`,"result card position");
    }
    if(screen === "board-columns") await until(`['Synthetic history 0','Synthetic history 1','Synthetic history 2','Synthetic history 3'].every(s=>document.body.innerText.includes(s))`,"four board tasks");
    if(screen === "settings-defaults") {
      await until(`document.body.innerText.includes('claude-agent-acp|opus')`,"saved coordinator");
      if (height <= 800) {
        await evaluate(`Array.from(document.querySelectorAll('*')).find(e=>e.textContent.trim()==='claude-agent-acp|opus').scrollIntoView({block:'center'})`);
        await delay(300);
      }
    }
    await call("Runtime.evaluate",{expression:"document.fonts.ready",awaitPromise:true},sessionId);
    const shot=await call("Page.captureScreenshot",{format:"png"},sessionId);
    const file=screen+"-"+width+"x"+height+"-"+theme+".png";
    await writeFile(resolve(out,file),Buffer.from(shot.data,"base64"));
    inventory.push({file,path,theme,width,height,question});
    console.log("Captured",file);
  }
  await writeFile(resolve(out,"specimen.json"),JSON.stringify({specimen,inventory},null,2));
} finally {
  if(ws)ws.close();
  browser.kill("SIGTERM");
  await Promise.race([new Promise(ok=>browser.once("exit",ok)),delay(3000)]);
}
