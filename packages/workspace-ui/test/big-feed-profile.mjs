// Opt-in diagnostic: where the big task's main-thread time goes, by phase, in headless Chrome (CDP): script, style, layout and
// paint time from Performance.getMetrics, long tasks, and the hottest functions of a CPU profile. Chrome is not the shipped
// engine (WebKitGTK is; big-feed.mjs is the gate), but it names functions, which WebKitGTK cannot.
// `node packages/workspace-ui/test/big-feed-profile.mjs [turns=N] [phases=open,scroll,live,typing]`
import {build} from "vite";
import {createServer} from "node:http";
import {spawn} from "node:child_process";
import {readFile, mkdir, rm, mkdtemp} from "node:fs/promises";
import {tmpdir} from "node:os";
import {join} from "node:path";
import {fileURLToPath} from "node:url";
import {setTimeout as delay} from "node:timers/promises";
const root=fileURLToPath(new URL("../../../",import.meta.url));
const args=process.argv.slice(2);
const turns=+(args.find(a=>a.startsWith("turns="))?.slice(6)??130);
const wanted=(args.find(a=>a.startsWith("phases="))?.slice(7)??"open,scroll,live,dock-live,switch,typing").split(",");
const scratchBase=process.env.TMPDIR||join(process.env.HOME,".cache/cortex-scratch");
await mkdir(scratchBase,{recursive:true});
const scratch=await mkdtemp(join(scratchBase,"big-feed-profile-"));
const out=scratch+"/bundle";
await build({configFile:root+"packages/workspace-ui/vite.config.ts",root:root+"packages/workspace-ui",logLevel:"error",build:{outDir:out,emptyOutDir:true,minify:false,sourcemap:false,rollupOptions:{input:root+"packages/workspace-ui/test/big-feed.html"}}});
const server=createServer(async(req,res)=>{
 try {
  const path=new URL(req.url,"http://localhost").pathname;
  if(path.includes(".."))throw Error("Invalid path");
  const body=await readFile(out+(path.startsWith("/assets/")?path:"/test/big-feed.html"));
  res.setHeader("Content-Type",path.endsWith(".js")?"text/javascript":path.endsWith(".css")?"text/css":"text/html");
  res.end(body);
 } catch {res.writeHead(404);res.end();}
});
await new Promise(resolve=>server.listen(0,"127.0.0.1",resolve));
const url=`http://127.0.0.1:${server.address().port}/?turns=${turns}`;
const browser=spawn("google-chrome",["--headless=new","--disable-gpu","--no-first-run","--no-sandbox","--remote-debugging-port=0","--user-data-dir="+scratch+"/chrome","--window-size=1440,900","about:blank"],{stdio:"ignore"});
let ws;
try {
  let port;
  for(let i=0;i<200&&!port;i++){try{port=(await readFile(scratch+"/chrome/DevToolsActivePort","utf8")).split("\n")[0];}catch{await delay(50);}}
  const info=await (await fetch("http://127.0.0.1:"+port+"/json/version")).json();
  ws=new WebSocket(info.webSocketDebuggerUrl);
  await new Promise((ok,fail)=>{ws.onopen=ok;ws.onerror=fail;});
  let id=0;const pending=new Map();
  ws.onmessage=e=>{const m=JSON.parse(e.data);if(m.id&&pending.has(m.id)){const {ok,fail}=pending.get(m.id);pending.delete(m.id);m.error?fail(Error(m.error.message)):ok(m.result);}};
  const call=(method,params={},sessionId)=>new Promise((ok,fail)=>{const n=++id;pending.set(n,{ok,fail});ws.send(JSON.stringify({id:n,method,params,...(sessionId?{sessionId}:{})}));});
  const target=await call("Target.createTarget",{url:"about:blank"});
  const {sessionId}=await call("Target.attachToTarget",{targetId:target.targetId,flatten:true});
  const send=(m,p)=>call(m,p,sessionId);
  await send("Page.enable");await send("Runtime.enable");await send("Performance.enable");await send("Profiler.enable");
  await send("Emulation.setDeviceMetricsOverride",{width:1440,height:900,deviceScaleFactor:1,mobile:false});
  const js=async expression=>{const r=await send("Runtime.evaluate",{expression,returnByValue:true,awaitPromise:true});if(r.exceptionDetails)throw Error(r.exceptionDetails.exception?.description||r.exceptionDetails.text);return r.result.value;};
  const metrics=async()=>Object.fromEntries((await send("Performance.getMetrics")).metrics.map(m=>[m.name,m.value]));
  const until=async expr=>{for(let i=0;i<600;i++){if(await js(expr))return;await delay(50);}throw Error("timeout: "+expr);};
  // A long-task and frame recorder in the page.
  const RECORD=`(()=>{const R=window.__rec={long:[],frames:[]};try{new PerformanceObserver(l=>{for(const e of l.getEntries())R.long.push(Math.round(e.duration));}).observe({entryTypes:["longtask"]});}catch{}
    let last=0;const tick=t=>{if(last)R.frames.push(t-last);last=t;requestAnimationFrame(tick);};requestAnimationFrame(tick);})()`;
  await send("Page.addScriptToEvaluateOnNewDocument",{source:RECORD});
  const report=async(name,run)=>{
    if(!wanted.includes(name))return;
    await js("window.__rec.long.length=0;window.__rec.frames.length=0;1");
    const a=await metrics();await send("Profiler.start");
    await run();
    const {profile}=await send("Profiler.stop");const b=await metrics();
    const rec=await js("({long:__rec.long,frames:__rec.frames})");
    const ms=k=>Math.round(((b[k]??0)-(a[k]??0))*1000);
    const self=new Map(),byId=new Map(profile.nodes.map(n=>[n.id,n]));
    const dt=profile.timeDeltas;profile.samples.forEach((s,i)=>{const n=byId.get(s),k=`${n.callFrame.functionName||"(anonymous)"} ${n.callFrame.url.split("/").pop()}:${n.callFrame.lineNumber+1}`;self.set(k,(self.get(k)??0)+(dt[i]??0));});
    const top=[...self.entries()].sort((x,y)=>y[1]-x[1]).slice(0,12).map(([k,v])=>`${Math.round(v/1000)} ms  ${k}`);
    const frames=[...rec.frames].sort((x,y)=>x-y);
    console.log(JSON.stringify({phase:name,scriptMs:ms("ScriptDuration"),styleMs:ms("RecalcStyleDuration"),layoutMs:ms("LayoutDuration"),taskMs:ms("TaskDuration"),
      longTasks:rec.long.length,longTaskMax:Math.max(0,...rec.long),frameP95:Math.round(frames[Math.floor(frames.length*.95)]??0),frameMax:Math.round(frames.at(-1)??0),nodes:await js("document.querySelectorAll('*').length")}));
    console.log(top.map(l=>"    "+l).join("\n"));
  };
  await send("Page.navigate",{url:"about:blank"});
  if(!wanted.includes("open")){await send("Page.navigate",{url});await until("window.__opened");await delay(3000);}
  await report("open",async()=>{
    await send("Page.navigate",{url});
    await until("window.__opened");
    await delay(3000);
  });
  await report("scroll",async()=>{
    // Climb to the very top of the history, reading every earlier page on the way (until the top has held for a second).
    await js(`new Promise(done=>{const el=document.querySelector('.timeline');let n=0,top=0;const step=()=>{el.scrollTop=Math.max(0,el.scrollTop-300);top=el.scrollTop===0?top+1:0;if(++n<6000&&top<60)requestAnimationFrame(step);else done(1);};requestAnimationFrame(step);})`);
  });
  console.log(JSON.stringify({held:await js("bigFeed.stats()"),nodes:await js("document.querySelectorAll('*').length")}));
  await js("(()=>{const el=document.querySelector('.timeline');el.scrollTop=el.scrollHeight;return 1})()");
  await delay(1000);
  await report("live",async()=>{
    await js("window.__t=setInterval(()=>bigFeed.live(),400);1");
    await delay(8000);
    await js("clearInterval(window.__t);1");
  });
  await js("(()=>{const b=document.querySelector('.right-panel-toggle');if(b&&b.getAttribute('aria-pressed')!=='true')b.click();return 1})()");
  await delay(1500);
  await report("dock-live",async()=>{
    await js("window.__t=setInterval(()=>bigFeed.live(),400);1");
    await delay(8000);
    await js("clearInterval(window.__t);1");
  });
  await report("switch",async()=>{
    for(const target of ["Board","Index the repository","Inbox","Index the repository"]){
      await js(`(()=>{const t=${JSON.stringify(target)};const el=[...document.querySelectorAll('.sidebar a, .sidebar button, nav a, nav button, [role=treeitem], [role=link]')].find(e=>e.textContent.trim().startsWith(t));if(el)el.click();return !!el})()`);
      await delay(1400);
    }
  });
  await report("typing",async()=>{
    await js("window.__t=setInterval(()=>bigFeed.live(),400);document.querySelector('textarea')?.focus();1");
    for(const ch of "typing while it updates"){await send("Input.dispatchKeyEvent",{type:"keyDown",text:ch,key:ch});await send("Input.dispatchKeyEvent",{type:"keyUp",key:ch});await delay(70);}
    await js("clearInterval(window.__t);1");
  });
} finally {
  ws?.close();browser.kill("SIGTERM");await new Promise(ok=>browser.once("exit",ok));server.close();await rm(scratch,{recursive:true,force:true});
}
