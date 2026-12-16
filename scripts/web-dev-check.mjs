// Foreground no-paid browser smoke. The URL capability never goes to stdout.
import {spawn} from "node:child_process";
import {readFile, readdir, writeFile, mkdir} from "node:fs/promises";
import {mkdirSync, readFileSync, writeFileSync} from "node:fs";
import {createHash} from "node:crypto";
import {resolve} from "node:path";
import {fileURLToPath} from "node:url";
import {setTimeout as delay} from "node:timers/promises";

// One absolute deadline covers the critical timeout evidence, socket/browser shutdown and
// the child reap. Stack capture reserves its own part of that same deadline.
export const TEARDOWN_BUDGET_MS=5000;
export const STACK_CAPTURE_BUDGET_MS=3000;
export const SIGTERM_GRACE_MS=1000;
export const SIGKILL_GRACE_MS=1000;

// Teardown measures its one budget with a monotonic clock. A wall-clock correction can
// make a Date.now-based deadline look younger and hide work already spent shutting the
// debugger, event stream and browser down; performance.now() cannot move backwards.
export const monotonicNow=()=>performance.now();

export function createDispatcher({send, onStall=()=>{}, log=()=>{}, nextId=()=>0, timeoutMs=30000, graceMs=30000, budgetMs=90000, now=()=>Date.now(), setTimer=setTimeout, clearTimer=clearTimeout, getPhase=()=>null}) {
  let budget=budgetMs;
  const pending=new Map();
  const start=(entry)=>{
    entry.attempt+=1;
    // Snapshot the run scenario at every dispatch, retries included, so a timeout is
    // attributed to the phase the command was sent in, not to a later checkpoint.
    entry.phase=getPhase();
    entry.id=nextId();
    entry.startedAt=now();
    pending.set(entry.id,entry);
    entry.timer=setTimer(()=>timedOut(entry),timeoutMs);
    send(entry.id,entry.method,entry.params,entry.sessionId);
  };
  const finish=(entry,ok,value)=>{
    if(entry.timer) clearTimer(entry.timer);
    pending.delete(entry.id);
    (ok?entry.resolve:entry.reject)(value);
  };
  const timedOut=(entry)=>{
    if(pending.get(entry.id)!==entry) return;
    pending.delete(entry.id);
    try { onStall({method:entry.method,attempt:entry.attempt,params:entry.params,label:entry.label,phase:entry.phase,elapsedMs:now()-entry.startedAt}); } catch {}
    if(entry.readOnly && entry.attempt===1 && budget>=timeoutMs) {
      budget-=timeoutMs;
      log(`Browser command ${entry.method}${entry.label?" ("+entry.label+")":""} was unanswered for ${Math.round(timeoutMs/1000)} s; renderer stall recorded in browser-stall.json, repeating the read-only observation once.`);
      start(entry);
      return;
    }
    if(entry.readOnly) {
      entry.reject(Error("Browser command timed out: "+entry.method));
      return;
    }
    // A non-replayable command keeps its one dispatch. A late successful reply is
    // still the result of that command, so wait a bounded grace period and resolve it.
    entry.timer=setTimer(()=>{
      if(pending.get(entry.id)===entry) { pending.delete(entry.id); entry.reject(Error("Browser command timed out: "+entry.method)); }
    },graceMs);
    pending.set(entry.id,entry);
  };
  return {
    call(method,params={},sessionId,{label,readOnly=false}={}) {
      return new Promise((resolveCall,rejectCall)=>{
        const entry={method,params,sessionId,label,readOnly:readOnly===true,attempt:0,id:0,startedAt:0,phase:null,timer:null,resolve:resolveCall,reject:rejectCall};
        start(entry);
      });
    },
    reply(message) {
      const entry=pending.get(message.id);
      if(!entry) return false;
      finish(entry,!message.error,message.error?Error("Browser command refused"):message.result);
      return true;
    },
    close(error) {
      for(const entry of [...pending.values()]) finish(entry,false,error);
    },
    get pendingCount() { return pending.size; }
  };
}

export function sanitizeScriptUrl(value,limit=280) {
  // A script URL can carry the run's capability in a fragment or query; evidence keeps
  // only the service-relative module path so a stall record is safe to retain.
  return String(value??"")
    .replace(/^(?:[a-z][a-z0-9+.-]*:)?\/\/[^/]+/i,"")
    .replace(/[?#].*$/,"")
    .slice(0,limit);
}

export function pausedFrameSummary(params,{limit=8,urlLimit=280}={}) {
  const frames=Array.isArray(params?.callFrames)?params.callFrames:[];
  return frames.slice(0,limit).map(frame=>({
    fn:String(frame?.functionName??"").slice(0,120)||"(anonymous)",
    url:sanitizeScriptUrl(frame?.url,urlLimit),
    line:Number.isInteger(frame?.location?.lineNumber)?frame.location.lineNumber:null,
    column:Number.isInteger(frame?.location?.columnNumber)?frame.location.columnNumber:null,
  }));
}

// A second CDP client on the page target, armed before the seeded navigation. A renderer
// blocked in a long task answers no ordinary command, but Debugger.pause is delivered as an
// inspector interrupt and yields the blocked JavaScript frames. The probe works only on the
// failure path (after a command already timed out), always resumes immediately, and never
// rejects: a missing stack is recorded as a bounded diagnostic, not as a new failure.
export function createStackProbe({url, WebSocketImpl=WebSocket, timeoutMs=2000}={}) {
  let ws=null, session=null, nextId=0;
  const waiters=new Map();
  let pendingPause=null;
  const command=(method,params={},bound=timeoutMs)=>new Promise(done=>{
    if(!ws) { done(null); return; }
    const id=++nextId;
    const timer=setTimeout(()=>{waiters.delete(id);done(null);},bound);
    waiters.set(id,message=>{clearTimeout(timer);done(message);});
    try { ws.send(JSON.stringify({id,method,params,...(session?{sessionId:session}:{})})); }
    catch { clearTimeout(timer); waiters.delete(id); done(null); }
  });
  const resume=()=>{ void command("Debugger.resume",{},timeoutMs); };
  const probe={
    async open(targetId) {
      try {
        const socket=new WebSocketImpl(url);
        ws=socket;
        // The handshake is optional diagnostics: a socket that never opens, errors or
        // closes early may cost at most one probe bound, then the smoke continues without
        // a stack and the failed transport is disposed.
        await new Promise((ok,fail)=>{
          let settled=false;
          const finish=(error)=>{
            if(settled) return;
            settled=true;
            clearTimeout(timer);
            if(!error) { ok(); return; }
            try { socket.close(); } catch {}
            if(ws===socket) { ws=null; session=null; }
            fail(error);
          };
          const timer=setTimeout(()=>finish(Error("renderer stack probe connection timed out")),timeoutMs);
          socket.onopen=()=>finish();
          socket.onerror=()=>finish(Error("renderer stack probe connection failed"));
          socket.onclose=()=>{ if(ws===socket) { ws=null; session=null; } finish(Error("renderer stack probe connection closed")); };
        });
        socket.onerror=()=>{ if(ws!==socket) return; ws=null; session=null; for(const [id,waiter] of [...waiters]) { waiters.delete(id); waiter(null); } };
        socket.onclose=()=>{ if(ws===socket) { ws=null; session=null; } for(const [id,waiter] of [...waiters]) { waiters.delete(id); waiter(null); } };
        socket.onmessage=event=>{
          let message;
          try { message=JSON.parse(event.data); } catch { return; }
          if(message.id && waiters.has(message.id)) {
            const waiter=waiters.get(message.id); waiters.delete(message.id); waiter(message); return;
          }
          if(message.method==="Debugger.paused" && message.sessionId===session) {
            const frames=pausedFrameSummary(message.params);
            resume();
            if(pendingPause) { const finish=pendingPause; pendingPause=null; finish(frames); }
          }
        };
        const attached=await command("Target.attachToTarget",{targetId,flatten:true});
        if(!attached?.result?.sessionId) throw Error("renderer stack probe could not attach");
        session=attached.result.sessionId;
        const enabled=await command("Debugger.enable");
        if(!enabled || enabled.error) throw Error("renderer stack probe could not enable the debugger");
        return true;
      } catch(error) { console.error("Renderer stack probe could not attach:",String(error)); probe.close(); return false; }
    },
    pause() {
      return new Promise(done=>{
        if(!ws) { done({available:false}); return; }
        const timer=setTimeout(()=>{ if(pendingPause===finish) pendingPause=null; done({unanswered:true}); },timeoutMs);
        const finish=frames=>{clearTimeout(timer);done({frames});};
        pendingPause=finish;
        void command("Debugger.pause",{},timeoutMs).then(reply=>{
          if((!reply || reply.error) && pendingPause===finish) {
            clearTimeout(timer); pendingPause=null;
            done({error:reply?.error?.message??"Debugger.pause was not answered"});
          }
        });
      });
    },
    close() {
      if(pendingPause) { const finish=pendingPause; pendingPause=null; finish({closed:true}); }
      for(const [id,waiter] of [...waiters]) { waiters.delete(id); waiter(null); }
      try { ws?.close(); } catch {}
      ws=null; session=null;
    },
    get attached() { return ws!==null && session!==null; }
  };
  return probe;
}

// One bounded lifetime for stall diagnostics. A capture starts the moment the dispatcher
// reports the timeout; teardown awaits the tracked capture (at most the shared budget) so
// its pause/persistence can finish before the debugger socket and renderer are closed.
export function createCaptureLifetime({capture, teardownMs=5000, setTimer=setTimeout, clearTimer=clearTimeout}={}) {
  // Critical commits are separate from the whole capture: a capture reports when its
  // durable run/attempt plus stack evidence is on disk, and teardown may wait only for
  // that commit. Best-effort enrichment keeps running behind it and never extends the
  // terminal deadline. The default settle still waits for every capture for the existing
  // whole-lifetime callers.
  const outstanding=new Set();
  const critical=new Set();
  let uncommitted=0;
  return {
    record(context) {
      const entry={done:false,promise:null,committed:false};
      let resolveCritical;
      entry.promise=new Promise(resolve=>{resolveCritical=resolve;});
      // Critical settlement reports whether the durable commit actually happened, so a
      // failed write leaves the capture uncommitted rather than looking like a record.
      const markCritical=(committed=true)=>{
        if(entry.done) return;
        entry.done=true;
        entry.committed=committed!==false;
        if(!entry.committed) uncommitted+=1;
        critical.delete(entry);
        resolveCritical();
      };
      critical.add(entry);
      let pending;
      try { pending=Promise.resolve(capture(context,{markCritical})); }
      catch(error) { pending=Promise.reject(error); }
      const tracked=pending.catch(()=>{}).finally(()=>{markCritical(false);outstanding.delete(tracked);});
      outstanding.add(tracked);
      return tracked;
    },
    async settle({budgetMs=teardownMs,criticalOnly=false}={}) {
      const snapshot=criticalOnly?[...critical]:[...outstanding];
      if(snapshot.length===0) return {settled:true,pending:0};
      const waiting=criticalOnly?snapshot.map(entry=>entry.promise):snapshot;
      let timer;
      const bound=new Promise(done=>{timer=setTimer(()=>done(false),budgetMs);});
      try { await Promise.race([Promise.all(waiting).then(()=>true),bound]); }
      finally { clearTimer(timer); }
      return {settled:criticalOnly?critical.size===0:outstanding.size===0,pending:outstanding.size};
    },
    get pending() { return outstanding.size; },
    // Captures whose critical commit never reached the file; each one emitted its own
    // bounded diagnostic and must not be read as a stored record.
    get uncommitted() { return uncommitted; }
  };
}

export const DRAFT_DIAGNOSTIC_EXPRESSION = `(() => {const e=document.querySelector('[aria-label="Save draft"]');const r=e?.getBoundingClientRect();const hit=r&&document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);return {location:location.pathname,viewport:{w:innerWidth,h:innerHeight},save:e?{disabled:e.disabled,ariaDisabled:e.getAttribute('aria-disabled'),rect:{x:r.x,y:r.y,w:r.width,h:r.height},hit:hit?.outerHTML?.slice(0,500)}:null,alerts:[...document.querySelectorAll('[role="alert"],.error,[aria-live]')].map(x=>x.textContent?.slice(0,400)),buttons:[...document.querySelectorAll('button')].map(x=>({text:x.textContent?.trim().slice(0,100),label:x.getAttribute('aria-label'),disabled:x.disabled})),hasTitle:!!document.querySelector('[aria-label="Task title (optional)"]'),hasDraft:document.body.innerText.includes('Web loop draft')}})()`;

// Best-effort failure evidence. A missing seed only skips the seed-only RPCs;
// every observation and write here may fail without replacing the save error.
export async function collectDraftFailureDiagnostics({seeded, out, evaluate, screenshot, writeFile, resolvePath, request, token, log=()=>{}}) {
  const data=await evaluate(DRAFT_DIAGNOSTIC_EXPRESSION);
  await writeFile(resolvePath(out,"draft-failure.json"),JSON.stringify(data,null,2),{mode:0o600});
  const failureShot=await screenshot();
  await writeFile(resolvePath(out,"draft-failure.png"),Buffer.from(failureShot.data,"base64"),{mode:0o600});
  if(seeded && typeof seeded.projectId==="string" && seeded.projectId) {
    for (const [label,operation,message] of [
      ["product-board","machine.call",{op:"product.board",projectId:seeded.projectId,params:{}}],
      ["product-facts","machine.call",{op:"product.facts",projectId:seeded.projectId,params:{}}],
    ]) {
      try {const response=await request({"x-webdev-token":token},operation,message);const body=await response.text();await writeFile(resolvePath(out,"draft-failure-"+label+".json"),body,{mode:0o600});log("draft RPC",label,"status",response.status,"bytes",body.length);}
      catch(error){log("draft RPC",label,"error",String(error));}
    }
  }
  log("Draft failure diagnostics saved:",JSON.stringify(data));
  return data;
}

export async function failDraftSave({collect, log=()=>{}, message="Draft save did not complete"}) {
  try { await collect(); } catch(error) { log("Draft failure diagnostics unavailable:",String(error)); }
  throw Error(message);
}

// Every foreground run retains its own evidence directory under the checkout root. An
// exclusive mkdir makes the location collision-free across processes: a repeated run id
// takes the next free suffix instead of rewriting a file another run already committed.
export function allocateCaptureEvidence({out, runId="run", log=()=>{}}={}) {
  if(!out) throw Error("Capture evidence root is required");
  const safe=String(runId??"run").replace(/[^A-Za-z0-9._-]+/g,"-").replace(/^[.-]+|[.-]+$/g,"").slice(0,80)||"run";
  for(let suffix=0;suffix<1000;suffix+=1) {
    const dir=resolve(out,suffix===0?`run-${safe}`:`run-${safe}-${suffix}`);
    try { mkdirSync(dir,{mode:0o700}); }
    catch(error) {
      if(error?.code==="EEXIST") continue;
      throw error;
    }
    const paths={dir,criticalFile:resolve(dir,"browser-stall.json"),enrichmentFile:resolve(dir,"browser-stall-enrichment.json")};
    try { log(`Browser stall evidence locations: critical ${paths.criticalFile}; enrichment ${paths.enrichmentFile}`); } catch {}
    return paths;
  }
  throw Error("could not allocate a private browser stall evidence directory");
}

// Terminal evidence has two separate paths. The critical path commits the exact
// run/attempt record and then the paused stack, or an explicit unavailable reason,
// before any renderer sampling, bridge call or page probe. The enrichment path adds
// those optional observations afterwards on the same evidence object, so a later
// write can never clear the stack or reattribute another attempt. The factory is
// exported because the smoke and its regressions must call this same entry point.
export function createStallCapture({
  getStackProbe=()=>null,
  getPageTargetId=()=>null,
  port,
  scratch,
  runId,
  harnessSha,
  stallFile,
  enrichmentFile: enrichmentOverride,
  token,
  readFile: read=readFile,
  writeFile: write=writeFile,
  fetch: fetchImpl=fetch,
  AbortSignal: abortSignal=globalThis.AbortSignal,
  request,
  pageProbe,
  procText,
  readdir: listDir=readdir,
  threadTicks,
  console: output=console,
  setTimer=setTimeout,
  clearTimer=clearTimeout,
  delay: wait=delay,
  stackBudgetMs=STACK_CAPTURE_BUDGET_MS,
}={}) {
  let stallSeq=0;
  const recordKey=(entry)=>`${entry?.run}\u0000${entry?.seq}\u0000${entry?.attempt}`;
  const cloneEvidence=(entry)=>JSON.parse(JSON.stringify(entry));
  // Critical evidence and optional enrichment keep separate files and separate write
  // queues. A delayed enrichment update can therefore neither hold the minimal/stack
  // commit for its own or another attempt nor rewrite it after teardown.
  const enrichmentFile=enrichmentOverride ?? (stallFile.endsWith(".json")
    ? `${stallFile.slice(0,-5)}-enrichment.json`
    : `${stallFile}-enrichment.json`);
  const createStore=(file)=>{
    const records=new Map();
    let loading=null;
    let writes=Promise.resolve();
    const load=()=>loading??(loading=(async()=>{
      try {
        const stored=JSON.parse(await read(file,"utf8"));
        if(Array.isArray(stored)) for(const entry of stored) if(entry && typeof entry==="object") records.set(recordKey(entry),entry);
      } catch {}
    })());
    const persist=(evidence)=>{
      const writeEntry=async()=>{
        await load();
        // Key the merge by run and the capture sequence (the command/attempt identity),
        // so one attempt can only replace its own record.
        records.set(recordKey(evidence),cloneEvidence(evidence));
        await write(file,JSON.stringify([...records.values()],null,2),{mode:0o600});
      };
      writes=writes.then(writeEntry,writeEntry);
      return writes;
    };
    return persist;
  };
  const persistCritical=createStore(stallFile);
  const persistEnrichment=createStore(enrichmentFile);
  const bounded=async(promise,ms,unavailable)=>{ let timer; try { return await Promise.race([promise,new Promise(done=>{timer=setTimer(()=>done(unavailable),ms);})]); } finally { clearTimer(timer); } };
  const probeFailure=(error)=>({unavailable:String(error)});
  const stackEvidence=(value)=>{
    if(value?.frames) return value;
    if(value?.unavailable) return {unavailable:String(value.unavailable)};
    if(value?.unanswered) return {unavailable:"renderer pause did not answer"};
    if(value?.available===false) return {unavailable:"no stack probe attached"};
    return {unavailable:"renderer pause returned no frames"};
  };
  // A failed write is a bounded diagnostic, never evidence that a record exists: it is
  // reported here and nowhere counted as a commit.
  const commit=async(label,evidence)=>{
    try { await persistCritical(evidence); return true; }
    catch(error) {
      evidence.persistence=probeFailure(error);
      try { output.error(`Browser stall ${label} evidence not persisted:`,String(error)); } catch {}
      return false;
    }
  };
  const capture=async(stall,{markCritical=()=>{}}={})=>{
    // Dispatch the pause before any slow host or bridge read: teardown may close the
    // debugger socket and renderer as soon as the terminal failure unwinds.
    const probe=getStackProbe();
    const stackPromise=probe
      ? probe.pause().catch(error=>probeFailure(error))
      : Promise.resolve({unavailable:"no stack probe attached"});
    // The minimal run/harness/target/command/attempt record is committed before the stack
    // and before any /proc, host, page or bridge read, so a blocked optional read can never
    // keep the fact of this terminal timeout off disk.
    const evidence={at:new Date().toISOString(),seq:++stallSeq,run:runId,harness:harnessSha,pageTarget:getPageTargetId(),
      label:stall.label??null,phase:stall.phase??null,elapsedMs:stall.elapsedMs??null,method:stall.method,attempt:stall.attempt,
      expression:typeof stall.params?.expression==="string"?stall.params.expression.slice(0,400):null};
    await commit("minimal",evidence);
    // Commit the stack (or its bounded explicit unavailable reason) on the critical path,
    // independently of every optional probe below.
    try {
      const stack=await bounded(stackPromise,stackBudgetMs,{unavailable:`renderer pause did not answer within ${stackBudgetMs} ms`});
      evidence.stack=stackEvidence(stack);
    } catch(error) {
      evidence.stack={unavailable:"stack capture could not be recorded"};
    }
    // Critical settlement means this stack commit is durable; an unfinished write leaves
    // the capture uncommitted instead of pretending the stack reached the file.
    markCritical(await commit("stack",evidence));
    try {
      evidence.load=(await procText("/proc/loadavg"))?.trim()??null;
      evidence.memory=((await procText("/proc/meminfo"))??"").split("\n").filter(line=>/^(MemFree|MemAvailable|SwapFree):/.test(line));
    } catch(error) { evidence.load=probeFailure(error); evidence.memory=[]; }
    try {
      const targets=await bounded(fetchImpl("http://127.0.0.1:"+port+"/json/list",{signal:abortSignal.timeout(2000)}).then(response=>response.json()),2500,{timeout:true});
      evidence.targets=targets?.timeout?targets:targets.filter(t=>t.type==="page").map(t=>({id:t.id,url:String(t.url).replace(/#.*$/,""),title:t.title}));
    } catch(error) { evidence.targets=probeFailure(error); }
    try {
      // Chrome starts renderers from its zygote, not directly from the browser, so scan
      // the process table for this run own user-data-dir instead of following children.
      const profile="--user-data-dir="+scratch+"/chrome";
      const pids=await listDir("/proc").catch(()=>[]);
      evidence.renderers=[];
      for(const name of pids.filter(name=>/^\d+$/.test(name))) {
        const cmd=(await procText(`/proc/${name}/cmdline`))??"";
        if(!cmd.includes("--type=renderer") || !cmd.includes(profile)) continue;
        const pid=name;
        const first=await threadTicks(pid);
        await wait(1000);
        const second=await threadTicks(pid);
        const before=new Map((first??[]).map(t=>[t.tid,t.ticks]));
        const status=(await procText(`/proc/${pid}/status`))??"";
        evidence.renderers.push({pid:Number(pid),rss:(status.match(/VmRSS:\s*(\d+ kB)/)??[])[1]??null,
          threads:(second??[]).map(t=>({...t,ticksDelta:t.ticks-(before.get(t.tid)??t.ticks)}))});
      }
    } catch(error) { evidence.renderers=probeFailure(error); }
    try {
      const started=Date.now();
      const response=await bounded(request({"x-webdev-token":token},"service.status"),2000,{timeout:true});
      if(response?.timeout) evidence.bridge=response;
      else {
        const body=response.ok?await bounded(response.json(),1000,null):null;
        evidence.bridge={status:response.status,latencyMs:Date.now()-started,channel:body?.result?.channel??null};
      }
    } catch(error) { evidence.bridge=probeFailure(error); }
    try { evidence.page=await bounded(pageProbe(),6000,{timeout:true}); } catch(error) { evidence.page=probeFailure(error); }
    try {
      evidence.cgroup={max:(await procText("/sys/fs/cgroup/cpu.max"))?.trim()??null,
        stat:((await procText("/sys/fs/cgroup/cpu.stat"))??"").split("\n").filter(line=>/^(usage_usec|nr_throttled|throttled_usec) /.test(line))};
    } catch(error) { evidence.cgroup=probeFailure(error); }
    const renderers=Array.isArray(evidence.renderers)?evidence.renderers.map(r=>({pid:r.pid,rss:r.rss,threads:r.threads?.length??null,busy:(r.threads??[]).filter(t=>t.ticksDelta>0).length})):evidence.renderers;
    // The human-readable summary is emitted before the best-effort enrichment write, so a
    // delayed optional write cannot hide the terminal command, stack and host observations.
    output.error("Browser renderer stall recorded:",JSON.stringify({run:runId,harness:evidence.harness,label:evidence.label,phase:evidence.phase,elapsedMs:evidence.elapsedMs,method:stall.method,targets:evidence.targets,bridge:evidence.bridge,page:evidence.page,stack:evidence.stack,renderers}));
    try { await persistEnrichment(evidence); } catch(error) { output.error(`Browser stall enrichment evidence not persisted (${enrichmentFile}):`,String(error)); }
  };
  return capture;
}

// One absolute monotonic deadline covers the critical evidence wait, debugger/protocol
// shutdown, SIGTERM and a remaining-time-capped SIGKILL and reap. The critical wait
// stops before the termination reserve, and both termination waits are capped by the
// remaining monotonic time and skipped once it is spent, so neither a wall-clock
// correction nor a stalled optional probe can extend teardown past the five-second budget.
export async function teardownTerminalEvidence({
  stallDiagnostics=null,stackProbe=null,eventsController=null,ws=null,browser,
  budgetMs=TEARDOWN_BUDGET_MS,sigtermGraceMs=SIGTERM_GRACE_MS,sigkillGraceMs=SIGKILL_GRACE_MS,
  now=monotonicNow,delay: wait=delay,console: output=console,
}={}) {
  const started=now();
  const deadline=started+budgetMs;
  const remaining=()=>Math.max(0,deadline-now());
  const safely=(operation)=>{ try { operation(); } catch {} };
  const exit=()=>new Promise(done=>{ try { browser.once("exit",done); } catch { done(); } });
  const settleBudget=Math.max(0,remaining()-sigtermGraceMs-sigkillGraceMs);
  const settled=stallDiagnostics?await stallDiagnostics.settle({budgetMs:settleBudget,criticalOnly:true}):{settled:true,pending:0};
  if(!settled.settled) output.error("Renderer stall critical evidence did not finish within the teardown budget ("+settled.pending+" pending); browser-stall.json may hold only the minimal record.");
  else if(stallDiagnostics?.uncommitted>0) output.error("Renderer stall evidence was not committed for "+stallDiagnostics.uncommitted+" capture(s); the failed write is a diagnostic, not a stored record.");
  safely(()=>stackProbe?.close());
  safely(()=>eventsController?.abort());
  safely(()=>ws?.close());
  const waitForExit=(cap)=>{
    const left=Math.min(cap,remaining());
    if(left<=0) return Promise.resolve();
    return Promise.race([exit(),wait(left)]);
  };
  safely(()=>browser.kill("SIGTERM"));
  if(browser.exitCode===null) await waitForExit(sigtermGraceMs);
  if(browser.exitCode===null) {
    safely(()=>browser.kill("SIGKILL"));
    await waitForExit(sigkillGraceMs);
  }
}

// The seeded-history frame must show rendered transcript rows, not the accepted
// result card that the accepted-scope frame records. The decision uses the row and
// feed boxes observed in the page, never pixel or byte comparisons.
export function seededHistoryCapture({rows=[], feed=null, viewport={top:0,bottom:0,height:0}, scopeCard=null}={}) {
  if (!feed || !(feed.height > 0)) return {texts:[],upper:0,scopeOverlap:0,ready:false};
  const shown = rows.filter(row => row.width > 0 && row.height > 0 &&
    row.top >= feed.top && row.bottom <= feed.bottom &&
    row.top >= viewport.top && row.bottom <= viewport.bottom);
  const upper = shown.filter(row => row.top < feed.top + feed.height / 2);
  const overlap = scopeCard
    ? Math.max(0, Math.min(scopeCard.bottom, feed.bottom, viewport.bottom) - Math.max(scopeCard.top, feed.top, viewport.top))
    : 0;
  return {texts:shown.map(row => row.text), upper:upper.length, scopeOverlap:overlap,
    ready:upper.length >= 3 && overlap < feed.height / 2};
}

const isMain = Boolean(process.argv[1]) && resolve(process.argv[1]) === fileURLToPath(new URL(import.meta.url));
if (isMain) {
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
// Bind every stall record to the exact harness bytes that produced it, so evidence from
// different rewrites is never attributed to the wrong revision.
const harnessSha=createHash("sha256").update(readFileSync(fileURLToPath(import.meta.url))).digest("hex");
const browser = spawn(process.env.WEBDEV_CHROME || "/usr/bin/google-chrome", [
  "--headless","--disable-gpu","--no-first-run",
  // The checked document is an automation target, not a background tab: keep its
  // renderer scheduled while it loads routes instead of letting Chrome throttle it.
  "--disable-background-timer-throttling","--disable-backgrounding-occluded-windows",
  "--disable-renderer-backgrounding",
  "--remote-debugging-address=127.0.0.1","--remote-debugging-port=0",
  "--user-data-dir="+resolve(scratch,"chrome"),"about:blank"
], {stdio:"ignore"});
let ws;
let pageTargetId=null;
let stackProbe=null;
let stallDiagnostics=null;
// The module-level TEARDOWN_BUDGET_MS is one absolute deadline for this teardown.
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
  const probes=new Map();
  // Each run scenario names its phase explicitly before its navigation and waits. The
  // dispatcher snapshots that phase at every dispatch (retries included), so a timeout is
  // attributed to the scenario the command was sent in, never to a later checkpoint.
  let phase="startup";
  const scenario=(name)=>{ phase=String(name); };
  const dispatcher=createDispatcher({
    send:(n,method,params,sessionId)=>ws.send(JSON.stringify({id:n,method,params,...(sessionId?{sessionId}:{})})),
    nextId:()=>++id,
    getPhase:()=>phase,
    onStall:(stall)=>{ stallDiagnostics?.record({...stall,phase:stall.phase??phase}); },
    log:(line)=>console.log(line),
  });
  ws.onmessage=e=>{const m=JSON.parse(e.data);
    if(m.id && probes.has(m.id)) {
      const p=probes.get(m.id); probes.delete(m.id); clearTimeout(p.timer); p.done(m.result??null); return;
    }
    dispatcher.reply(m);
  };
  ws.onclose=()=>{for(const p of probes.values()){clearTimeout(p.timer);p.done(null);}probes.clear();
    dispatcher.close(Error("Browser connection closed"));};
  // A blocked webview main thread leaves every renderer-side DevTools command unanswered
  // while the browser process still serves its own endpoints. Record what the host reports
  // about that exact stall, and let one read-only observation repeat on the same 30 s
  // deadline so a starved renderer is not mistaken for a product hang.
  const runId=resolve(scratch).split("/").pop();
  // Each run writes its own critical and enrichment files: a later smoke process in the
  // same checkout must never rewrite a stack this run already reported as persisted.
  const evidencePaths=allocateCaptureEvidence({out,runId,log:line=>console.log(line)});
  // Every authoritative capture for this run lands in the run's exclusive directory, so a
  // later foreground smoke allocates a new directory and cannot overwrite these bytes.
  const capturePath=(name)=>resolve(evidencePaths.dir,name);
  console.log("Authoritative capture directory: "+evidencePaths.dir);
  const stallFile=evidencePaths.criticalFile;
  // Read-only page observation while a command is outstanding. A plain evaluate
  // answers only if the renderer still services its command queue; the
  // requestAnimationFrame count then separates "the page produced no frames"
  // from "the page runs but this particular capture stayed unanswered".
  const cdpProbe=async (params,timeoutMs)=>new Promise(done=>{
    const n=++id;
    const timer=setTimeout(()=>{if(probes.delete(n)) done(null);},timeoutMs);
    probes.set(n,{timer,done});
    try { ws.send(JSON.stringify({id:n,method:"Runtime.evaluate",params,sessionId})); }
    catch { if(probes.delete(n)) { clearTimeout(timer); done(null); } }
  });
  const pageProbe=async ()=>{
    const plain=await cdpProbe({expression:"performance.now()",returnByValue:true},2000);
    const frames=await cdpProbe({expression:"(() => new Promise(resolve => {const t0=performance.now();let n=0;const step=()=>{n++;if(performance.now()-t0>=1000)resolve({frames:n,ms:Math.round(performance.now()-t0),visibility:document.visibilityState,focus:document.hasFocus()});else requestAnimationFrame(step);};requestAnimationFrame(step);}))()",returnByValue:true,awaitPromise:true},3000);
    return {
      main:plain?{value:plain.result?.value??null,exception:!!plain.exceptionDetails}:{unanswered:true},
      animationFrame:frames?(frames.exceptionDetails?{exception:true}:frames.result?.value??null):{unanswered:true}
    };
  };
  const procText=(path)=>readFile(path,"utf8").catch(()=>null);
  const threadTicks=async (pid)=>{
    let tids;
    try { tids=await readdir(`/proc/${pid}/task`); } catch { return null; }
    const rows=[];
    for(const tid of tids) {
      const stat=await procText(`/proc/${pid}/task/${tid}/stat`);
      if(!stat) continue;
      const fields=stat.slice(stat.lastIndexOf(")")+2).split(" ");
      rows.push({tid:Number(tid),state:fields[0],ticks:Number(fields[11])+Number(fields[12]),
        wchan:(await procText(`/proc/${pid}/task/${tid}/wchan`))?.trim()??"?"});
    }
    return rows;
  };
  // Critical timeout evidence is committed by the shared production factory before any
  // best-effort enrichment; teardown waits only for that commit inside one deadline.
  const captureStall=createStallCapture({
    getStackProbe:()=>stackProbe,
    getPageTargetId:()=>pageTargetId,
    port,scratch,runId,harnessSha,stallFile,enrichmentFile:evidencePaths.enrichmentFile,token,
    readFile,writeFile,fetch,AbortSignal,request,pageProbe,
    procText,readdir,threadTicks,console,delay,
  });
  stallDiagnostics=createCaptureLifetime({capture:captureStall,teardownMs:TEARDOWN_BUDGET_MS});
  // Only explicitly opted-in read-only observations repeat, at most once. Mutations,
  // Input, navigation and configuration keep exactly one dispatch; a late successful
  // reply is still that command's result. Read-only observations opt in per call.
  const call=(method,params={},sessionId,attempt=1,label,options={})=>dispatcher.call(method,params,sessionId,{label,...options});
  const target=await call("Target.createTarget",{url:"about:blank"});
  const {sessionId}=await call("Target.attachToTarget",{targetId:target.targetId,flatten:true});
  await call("Page.enable",{},sessionId);
  pageTargetId=target.targetId;
  stackProbe=createStackProbe({url:info.webSocketDebuggerUrl});
  if(!await stackProbe.open(pageTargetId)) {
    stackProbe=null;
    console.error("Renderer stack probe unavailable; a stall record will omit the paused JavaScript frames.");
  }
  scenario("startup");
  await call("Emulation.setDeviceMetricsOverride",{width:1280,height:800,deviceScaleFactor:1,mobile:false},sessionId);
  await call("Page.navigate",{url},sessionId);
  async function evaluate(expression) {
    const r=await call("Runtime.evaluate",{expression,returnByValue:true,awaitPromise:true},sessionId);
    if(r.exceptionDetails) throw Error("Browser evaluation failed");
    return r.result.value;
  }
  async function read(expression) {
    const r=await call("Runtime.evaluate",{expression,returnByValue:true,awaitPromise:true},sessionId,1,undefined,{readOnly:true});
    if(r.exceptionDetails) throw Error("Browser evaluation failed");
    return r.result.value;
  }
  async function until(expression,failure,attempts=150) {
    for(let i=0;i<attempts;i++) { if(await read(expression)) return; await delay(100); }
    throw Error(failure);
  }
  const connected = "document.body?.innerText.includes('Connected') && document.body?.innerText.includes('Web development')";
  const machineConnected = "document.querySelector('.machine-connection-text')?.textContent === 'Connected'";
  await until(connected,"Connected fixture did not render",300);
  // Reload a History API route as Vite does after a full hot update.
  const diagnostics = new URL("/settings/machine/local/diagnostics", url);
  scenario("settings-route");
  await call("Page.navigate",{url:diagnostics.href},sessionId);
  await until("location.pathname === '/settings/machine/local/diagnostics' && document.body?.innerText.includes('Run diagnostics')","Deep link lost the disposable web transport or its route");
  // Reopening the capability URL loads a fresh document. The tab layer restores
  // the tab saved before that reload, so the active route is the Settings
  // diagnostics page, not Home. Observe the restored page and the live machine
  // connection, then navigate Home explicitly for the checks that need it.
  const beforeReload = JSON.stringify(await evaluate("performance.timeOrigin"));
  scenario("settings-restore");
  await call("Page.navigate",{url},sessionId);
  const restored = `performance.timeOrigin !== ${beforeReload}` +
    " && location.pathname === '/settings/machine/local/diagnostics'" +
    " && document.body.innerText.includes('Run diagnostics') && " + machineConnected;
  await until(restored,"Fixture did not restore its saved Settings tab as a connected fresh document",300);
  const backToWorkspace = "(()=>[...document.querySelectorAll('a.nav')].find(e=>e.textContent.trim()==='Back to workspace' && e.getBoundingClientRect().width>0))()";
  let backPoint=null;
  for(let i=0;i<100;i++) {
    backPoint=await evaluate(`(() => {const e=${backToWorkspace};if(!e)return null;const r=e.getBoundingClientRect();return r.width && r.height ? {x:r.x+r.width/2,y:r.y+r.height/2}:null})()`);
    if(backPoint) break;
    await delay(100);
  }
  if(!backPoint) throw Error("Restored Settings tab has no visible Back to workspace link");
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...backPoint},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...backPoint},sessionId);
  await until(connected,"Explicit navigation from the restored tab did not reach the connected Home",300);
  console.log("Reconnect observed on a fresh document with the saved Settings tab restored; explicit navigation reached the connected Home.");
  // Edit the development UI module the Dev entry imports, observe Vite update this same
  // page, then restore its exact bytes. The server serves a copy of the reviewed module from
  // this run's private scratch, so the tracked checkout is never written. Refuse to
  // overwrite a concurrent change.
  scenario("hot-update");
  const probe=resolve(scratch,"web-dev-hmr.ts");
  const original=readFileSync(probe,"utf8");
  if(original!==readFileSync(resolve(process.cwd(),"packages/workspace-ui/production/web-dev-hmr.ts"),"utf8"))
    throw Error("Hot-update scratch copy differs from the reviewed module");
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
  scenario("project-open");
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
  if (seeded?.profile === "latency") {
    scenario("latency");
    const {measureLatency} = await import("./web-dev-latency.mjs");
    await measureLatency({evaluate, until, seeded, capturePath,
      input:(method,params)=>call(method,params,sessionId),
      facts:()=>request({"x-webdev-token":token},"machine.call",{op:"product.facts",projectId:seeded.projectId,params:{}})});
  } else {
  if (seeded) {
    scenario("seeded");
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
    if(facts.result?.result?.product?.messages?.filter(m=>m.id==="webdev-guidance" && m.taskId==="webdev-draft-0"
      && m.workerId==="webdev-worker" && m.delivery==="queued" && m.text==="Synthetic queued worker guidance").length!==1)
      throw Error("Seeded worker guidance was not projected");
    const taskBox=await evaluate(`(() => {const e=[...document.querySelectorAll("a,button")].find(x=>x.textContent.includes("Synthetic history 0") && x.getBoundingClientRect().width>0);if(!e)return null;const r=e.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
    if(!taskBox) throw Error("Seeded task link unavailable");
    // Measure on the page clock so the driver's polling interval is excluded.
    // The second frame is a paint opportunity, not a measurement of GPU output.
    await evaluate(`(() => {
      const visible = () => document.body.innerText.includes("Synthetic conversation 0 message");
      if (visible()) return;
      document.addEventListener("click", () => {
        const start = performance.now();
        const observer = new MutationObserver(() => {
          if (!visible()) return;
          observer.disconnect();
          requestAnimationFrame(() => requestAnimationFrame(() => {
            window.__seededConversationMs = performance.now() - start;
          }));
        });
        observer.observe(document.body, {subtree:true, childList:true, characterData:true});
        setTimeout(() => observer.disconnect(), 20000);
      }, {capture:true, once:true});
    })()`);
    await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...taskBox},sessionId);
    await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...taskBox},sessionId);
    let shown=false;
    for(let i=0;i<200;i++) {
      shown=await evaluate("document.body.innerText.includes('Synthetic conversation 0 message')");
      if(shown) break;
      await delay(100);
    }
    if(!shown) throw Error("Seeded conversation did not render");
    const firstFrameMs = await evaluate("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve(window.__seededConversationMs ?? null))))");
    console.log("Seeded conversation click to first frame opportunity (ms):", firstFrameMs ?? "unobserved");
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
    scenario("accepted-scope");
    let scopeShown=false;
    for(let i=0;i<200;i++) {
      scopeShown=await evaluate(`(() => {const card=[...document.querySelectorAll(".rcard")].find(e=>e.textContent.includes("Synthetic build 47"));
        return !!card && card.textContent.includes("accepted automatically") &&
          !card.textContent.includes("Synthetic original request") && card.textContent.includes("Still open or unassessed") &&
          card.textContent.includes("Android speed and memory measurements") && card.textContent.includes("iOS speed and memory measurements");})()`);
      if(scopeShown) break;
      await delay(100);
    }
    if(!scopeShown) {
      const facts = await evaluate(`Array.from(document.querySelectorAll(".rcard")).slice(-5).map(card =>
        ["Synthetic build 47", "accepted automatically", "Synthetic original request", "Still open or unassessed",
         "Android speed and memory measurements", "iOS speed and memory measurements"].map(label => card.textContent.includes(label)))`);
      throw Error("Accepted result scope did not render on the task conversation. Card checks " + JSON.stringify(facts));
    }
    const scopeCard=`Array.from(document.querySelectorAll(".rcard")).find(e=>e.textContent.includes("Synthetic build 47"))`;
    // The accepted-scope frame records the card itself, so the card must be drawn in the feed.
    let scopeFrame=null;
    for(let i=0;i<20;i++) {
      scopeFrame=await read(`(() => {const card=${scopeCard};if(!card)return null;const r=card.getBoundingClientRect(),
        feed=card.closest(".timeline")?.getBoundingClientRect()??{top:0,bottom:innerHeight};
        const top=Math.max(r.top,feed.top,0),bottom=Math.min(r.bottom,feed.bottom,innerHeight);
        return {width:r.width,height:r.height,visible:Math.max(0,bottom-top)};})()`);
      if(scopeFrame?.width>0 && scopeFrame.height>0 && scopeFrame.visible>=200) break;
      await evaluate(`(() => {const card=${scopeCard};if(card)card.scrollIntoView({block:"end"});return !!card;})()`);
      await delay(100);
      scopeFrame=null;
    }
    if(!scopeFrame) throw Error("Accepted result scope card was not drawn in the conversation for its capture");
    const scopeShot=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"seeded-accepted-scope",{readOnly:true});
    await writeFile(capturePath("seeded-accepted-scope.png"),Buffer.from(scopeShot.data,"base64"),{mode:0o600});
    console.log("Accepted result scope projected and rendered on the task conversation; screenshot saved.");
    scenario("seeded-history");
    // The documented history frame must show the rendered transcript. A wheel up over
    // the feed is the reader's own move, so the feed stops pinning its end and the rows
    // recorded here stay in view instead of repeating the accepted-scope card.
    const feedBox=await read(`(() => {const feed=document.querySelector(".task-conversation .timeline");if(!feed)return null;
      const r=feed.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2};})()`);
    if(!feedBox) throw Error("Seeded conversation feed unavailable for the history capture");
    const seededRowPrefix="Synthetic conversation 0 message ";
    const seededRows=`Array.from(document.querySelectorAll(".task-conversation .timeline *")).filter(e=>{if(e.children.length!==0)return false;
      const t=e.textContent.trim();if(!t.startsWith(${JSON.stringify(seededRowPrefix)}))return false;
      const n=t.slice(${JSON.stringify(seededRowPrefix.length)});return n.length>0 && !Number.isNaN(Number(n));})`;
    const observeHistory=()=>read(`(() => {const feed=document.querySelector(".task-conversation .timeline");if(!feed)return null;
      const f=feed.getBoundingClientRect(),card=${scopeCard},c=card?.getBoundingClientRect()??null;
      return {feed:{top:f.top,bottom:f.bottom,height:f.height},viewport:{top:0,bottom:innerHeight,height:innerHeight},
        rows:${seededRows}.map(e=>{const r=e.getBoundingClientRect();return {text:e.textContent.trim(),top:r.top,bottom:r.bottom,width:r.width,height:r.height};}),
        scopeCard:c&&{top:c.top,bottom:c.bottom,width:c.width,height:c.height}};})()`);
    let historyScene=seededHistoryCapture(await observeHistory()??{});
    for(let i=0;i<20 && !historyScene.ready;i++) {
      await call("Input.dispatchMouseEvent",{type:"mouseWheel",x:feedBox.x,y:feedBox.y,deltaX:0,deltaY:-600},sessionId);
      await delay(300);
      historyScene=seededHistoryCapture(await observeHistory()??{});
    }
    if(!historyScene.ready) throw Error("Seeded conversation history rows did not fill the visible feed for the history capture: "+JSON.stringify({upper:historyScene.upper,scopeOverlap:historyScene.scopeOverlap}));
    const historyShot=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"seeded-history",{readOnly:true});
    await writeFile(capturePath("seeded-history.png"),Buffer.from(historyShot.data,"base64"),{mode:0o600});
    console.log("Seeded history transcript observed in the conversation ("+historyScene.upper+" drawn rows in the upper feed: "+historyScene.texts.slice(0,3).join(" | ")+"); screenshot saved.");
    // Return the feed to its end so the later frames keep the result card in view.
    await evaluate(`(() => {const feed=document.querySelector(".task-conversation .timeline");if(!feed)return false;feed.scrollTop=feed.scrollHeight;return true;})()`);
    for(let i=0;i<100;i++) {
      if(await read(`(() => {const card=${scopeCard};if(!card)return false;const r=card.getBoundingClientRect();return r.width>0 && r.height>0 && r.bottom>0 && r.top<innerHeight;})()`)) break;
      await delay(100);
    }
    let pointerSequence=0, lastPointer=null;
    const pointerDiagnostic=async (kind, expected) => {
      const observed=await cdpProbe({expression:"JSON.stringify({path:location.pathname,search:location.search,viewport:{width:innerWidth,height:innerHeight}})",returnByValue:true},500);
      await writeFile(capturePath("pointer-failure.json"),JSON.stringify({kind,expected,lastPointer,observed:observed?.result?.value??null,unanswered:!observed},null,2),{mode:0o600});
    };
    const pressTarget=async (expression, scroll = true) => {
      let point=null, previous=null, observation=null;
      for(let i=0;i<100;i++) {
        observation=await evaluate(`(() => {const e=${expression};if(!e)return null;if(${scroll})e.scrollIntoView({block:"nearest"});const r=e.getBoundingClientRect(),x=r.x+r.width/2,y=r.y+r.height/2,hit=document.elementFromPoint(x,y),u=e.getAttribute('href')?new URL(e.getAttribute('href'),location.href):null;
          return {x,y,width:r.width,height:r.height,inside:x>=0&&y>=0&&x<innerWidth&&y<innerHeight,hitMatches:!!hit&&(hit===e||e.contains(hit)),target:e.tagName,hit:hit?{tag:hit.tagName,class:hit.getAttribute('class')}:null,path:location.pathname,search:location.search,href:u?{path:u.pathname,search:u.search}:null};})()`);
        const valid=observation?.width>0 && observation.height>0 && observation.inside && observation.hitMatches;
        if(valid && previous && ["x","y","width","height"].every(k=>Math.abs(previous[k]-observation[k])<.5) && previous.path===observation.path && previous.search===observation.search) {
          point={x:observation.x,y:observation.y};
          break;
        }
        previous=valid?observation:null;
        await delay(100);
      }
      lastPointer={sequence:++pointerSequence,expression,previous,observation,point};
      await writeFile(capturePath(`pointer-${String(pointerSequence).padStart(3,"0")}.json`),JSON.stringify(lastPointer,null,2),{mode:0o600});
      if(!point) {
        await pointerDiagnostic("target",expression);
        throw Error("Pointer target unavailable, moving or occluded: "+expression);
      }
      await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...point},sessionId);
      await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...point},sessionId);
    };
    const navigateTarget=async (expression) => {
      let target=null;
      for(let i=0;i<100;i++) {
        target=await read(`(() => {const e=${expression};if(!e||e.tagName!=='A'||!e.getBoundingClientRect().width)return null;const u=new URL(e.href,location.href);return {path:u.pathname,search:u.search};})()`);
        if(target) break;
        await delay(100);
      }
      if(!target) throw Error("Navigation target unavailable: "+expression);
      await pressTarget(expression);
      try {
        await until(`location.pathname === ${JSON.stringify(target.path)} && location.search === ${JSON.stringify(target.search)}`,
          "Pointer navigation did not commit its exact target route");
      } catch(error) {
        await pointerDiagnostic("navigation",target);
        throw error;
      }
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
    scenario("seeded-worker");
    await openWorkDetails();
    await pressTarget("document.querySelector('.work-dock:not([hidden]) .work-dock-roster-open')");
    await pressTarget("document.querySelector('.work-dock:not([hidden]) .dock-worker-directory a[href$=\"/workers/webdev-worker\"]')");
    const workerShowsGuidance=`(() => {
      const worker=document.querySelector('.work-dock:not([hidden]) .livepane');
      const conversation=document.querySelector('.task-conversation-column .task-conversation');
      if(!location.pathname.endsWith('/workers/webdev-worker') || worker?.querySelector('.d-title .st')?.textContent !== 'Finished'
        || worker.querySelector('[aria-label="Worker composer"]') || !conversation?.getClientRects().length) return false;
      const rows=[...worker.querySelectorAll('.stream .me')].filter(row=>
        row.querySelector('.b')?.textContent.trim()==='Synthetic queued worker guidance');
      if(rows.length!==1 || !rows[0].querySelector('.ms')?.textContent.includes('Queued for this worker. Delivery not confirmed.')) return false;
      const bubble=rows[0].getBoundingClientRect(), stream=worker.querySelector('.stream').getBoundingClientRect();
      return bubble.width>0 && bubble.height>0 && bubble.bottom>stream.top && bubble.top<stream.bottom
        && !conversation.textContent.includes('Synthetic queued worker guidance');
    })()`;
    await until(workerShowsGuidance,"Seeded worker panel did not show exactly one queued guidance message");
    const workerView=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"seeded-worker",{readOnly:true});
    await writeFile(capturePath("seeded-worker.png"),Buffer.from(workerView.data,"base64"),{mode:0o600});
    const guidancePageOrigin=JSON.stringify(await read("performance.timeOrigin"));
    scenario("seeded-worker-reload");
    await call("Page.reload",{},sessionId);
    await until(`performance.timeOrigin !== ${guidancePageOrigin} && ${machineConnected} && (${workerShowsGuidance})`,
      "Seeded worker guidance was missing or duplicated after a fresh document reload");
    const reloadedWorkerView=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"seeded-worker-reload",{readOnly:true});
    await writeFile(capturePath("seeded-worker-reload.png"),Buffer.from(reloadedWorkerView.data,"base64"),{mode:0o600});
    console.log("Exactly one queued guidance row was visible in the seeded worker panel before and after reload. The fixture provides no delivery receipt.");
    // Normal real-service task routes: synthetic file contention is observable without starting an engine.
    const waitDiagnostic=async () => {
      const response=await request({"x-webdev-token":token},"native.query",{protocol:{major:2,mapping:2},requestId:"synthetic-wait-diagnostic",projectId:seeded.projectId,operation:"tasks.get",payload:{id:"webdev-draft-2"}});
      const body=await response.json();
      const task=body.result?.data?.value;
      const diagnostic={httpStatus:response.status,replyType:body.result?.data?.type,errorCode:body.error?.code,
        task:task && {taskId:task.taskId,phase:task.phase,runtimeState:task.runtimeState,executionState:task.executionState,warnings:task.warnings,waitReason:task.waitReason,filesWait:task.filesWait,orchestrationWaits:task.orchestrationWaits},
        ui:await evaluate(`(() => ({path:location.pathname,waits:[...document.querySelectorAll('.ws-waiting')].map(e=>e.textContent),strips:[...document.querySelectorAll('.l-lane .l-strip')].map(e=>e.textContent),loading:[...document.querySelectorAll('[aria-busy="true"]')].map(e=>e.getAttribute('aria-label'))}))()`)};
      await writeFile(capturePath("seeded-wait-diagnostic.json"),JSON.stringify(diagnostic,null,2),{mode:0o600});
      console.log("Synthetic wait diagnostic: "+JSON.stringify(diagnostic));
    };
    const openWait=async () => {
      scenario("file-wait");
      // Retained tabs can leave earlier anchors in the document. Click only
      // a drawn target and observe each committed route before choosing the
      // next one; queued clicks on the previous screen do not prove navigation.
      await navigateTarget(`[...document.querySelectorAll('a.nav')].find(e=>e.textContent.trim()==='Home' && e.getBoundingClientRect().width>0)`);
      await navigateTarget(`[...document.querySelectorAll('a')].find(e=>e.textContent.trim()==='Web development' && e.getBoundingClientRect().width>0)`);
      await navigateTarget(`[...document.querySelectorAll("a")].find(e=>e.textContent.includes("Synthetic history 2") && e.getBoundingClientRect().width>0)`);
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
    const waitShot=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"seeded-file-wait",{readOnly:true});
    await writeFile(capturePath("seeded-file-wait.png"),Buffer.from(waitShot.data,"base64"),{mode:0o600});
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
    await navigateTarget(`document.querySelector('.ws-waiting a:not(.ws-file-wait-link)')`);
    for(let i=0;i<100;i++) {
      if(await evaluate(`location.pathname+location.search===${JSON.stringify(holderHref)}`)) break;
      await delay(100);
    }
    if(!await evaluate(`location.pathname+location.search===${JSON.stringify(holderHref)}`)) throw Error("File-holder link did not open the holding task");
    await openWait();
    scenario("work-details");
    await openWorkDetails();
    if(await evaluate(`!!document.querySelector('[aria-label="Waiting"], .ws-wait-list')`))
      throw Error("Future-step Waiting section was rendered");
    const waitCardsShot=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"seeded-work-details",{readOnly:true});
    await writeFile(capturePath("seeded-work-details.png"),Buffer.from(waitCardsShot.data,"base64"),{mode:0o600});
    console.log("Real-service synthetic file wait, Code and holder links, and Work details without future-step Waiting section observed; screenshots saved.");
  }
  scenario("connected-draft");
  const button = await evaluate(`(() => {const e=document.querySelector("a.sb-newtask") ?? [...document.querySelectorAll("a,button")].find(x=>x.textContent.trim().startsWith("New task") && x.getBoundingClientRect().width>0);if(!e || e.getBoundingClientRect().width===0)return null;const r=e.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
  if(!button) throw Error("New task control unavailable");
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...button},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...button},sessionId);
  let input;
  for(let i=0;i<100;i++) {
    input=await read(`(() => {if(!document.querySelector('[aria-label="Task title (optional)"]'))return null;const e=document.querySelector("textarea");if(!e)return null;const r=e.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
    if(input) break;
    await delay(100);
  }
  if(!input) throw Error("Task composer not rendered");
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...input},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...input},sessionId);
  await call("Input.insertText",{text:"Long draft ".repeat(10000)},sessionId);
  const length=await evaluate("document.querySelector('textarea').value.length");
  if(length!==110000) throw Error("Long draft not retained");
  const shot=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"connected-draft",{readOnly:true});
  await writeFile(capturePath("connected.png"),Buffer.from(shot.data,"base64"),{mode:0o600});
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
    saved=await read("document.body.innerText.includes('Web loop draft') && !document.querySelector('[aria-label=\\\"Task title (optional)\\\"]')");
    if(saved) break;
    await delay(100);
  }
  if(!saved) {
    await failDraftSave({
      collect:()=>collectDraftFailureDiagnostics({
        seeded,
        out,
        evaluate,
        screenshot:()=>call("Page.captureScreenshot",{format:"png"},sessionId,1,"draft-failure",{readOnly:true}),
        writeFile,
        resolvePath:resolve,
        request,
        token,
        log:(...args)=>console.error(...args),
      }),
      log:(...args)=>console.error(...args),
    });
  }
  const event=await Promise.race([nextEvent,delay(10000).then(()=>{throw Error("No framed service event");})]);
  if(!event || typeof event.type!=="string") throw Error("Invalid service event");
  console.log("A newline-framed service event was observed after subscription.");
  console.log("Connected fixture opened by pointer; 110000-character draft saved; screenshot saved to "+capturePath("connected.png"));
  // The separate scripted fixture has a fake working worker and never calls the service.
  scenario("mock-worker");
  await call("Page.navigate",{url:new URL("/__webdev-worker?view=workers",url).href},sessionId);
  let workerInput;
  for(let i=0;i<200;i++) {
    workerInput=await read(`(() => {const e=document.querySelector('[aria-label="Worker composer"] textarea:not([disabled])'); if(!e)return null;const r=e.getBoundingClientRect();return r.width ? {x:r.x+r.width/2,y:r.y+r.height/2} : null})()`);
    if(workerInput) break;
    await delay(100);
  }
  if(!workerInput) throw Error("Mock working-worker composer did not render");
  await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...workerInput},sessionId);
  await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...workerInput},sessionId);
  await call("Input.insertText",{text:"Synthetic worker message"},sessionId);
  if(!await evaluate("document.querySelector('[aria-label=\\\"Worker composer\\\"] textarea')?.value === 'Synthetic worker message'"))
    throw Error("Mock worker composer did not retain input");
  const workerShot=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"mock-worker",{readOnly:true});
  await writeFile(capturePath("mock-worker.png"),Buffer.from(workerShot.data,"base64"),{mode:0o600});
  console.log("No-engine worker mock opened and accepted text; screenshot saved.");
  // Work details worker pane: only the worker's own activity scrolls (no range over the blank space under the composer), and
  // Latest shows only while newer content lies below the reader. Real wheel and pointer input on the scripted worker.
  const paneState=`(() => {const c=document.querySelector('.work-dock .work-dock-content'), s=c?.querySelector('.stream'), d=c?.querySelector('.dock-w'), last=s?.querySelector('.stream-in')?.lastElementChild;
    if(!c||!s||!d)return null; const sr=s.getBoundingClientRect(), dr=d.getBoundingClientRect(), cr=c.getBoundingClientRect(), pill=c.querySelector('.ws-pill');
    return {dockRange:c.scrollHeight-c.clientHeight, dockScrollable:/^(auto|scroll)$/.test(getComputedStyle(c).overflowY) && c.scrollHeight>c.clientHeight, dockTop:c.scrollTop,
      range:s.scrollHeight-s.clientHeight, gap:s.scrollHeight-s.clientHeight-s.scrollTop, composerBottom:dr.bottom, paneBottom:cr.bottom, streamBottom:sr.bottom,
      lastVisible:!!last && last.getBoundingClientRect().bottom<=sr.bottom+1, pill:pill?pill.textContent:null}})()`;
  const openWorker=async (query,width=1280,height=800) => {
    scenario("worker-scroll");
    await call("Emulation.setDeviceMetricsOverride",{width,height,deviceScaleFactor:1,mobile:false},sessionId);
    await call("Page.navigate",{url:new URL("/__webdev-worker?view=workers&"+query,url).href},sessionId);
    for(let i=0;i<200;i++){ if(await read(`!!document.querySelector('[aria-label="Worker composer"] textarea') && !!document.querySelector('.work-dock .stream')`)) break; await delay(100); }
    await delay(600);
    return evaluate(paneState);
  };
  const wheel=async deltaY => {
    const p=await evaluate(`(() => {const r=document.querySelector('.work-dock .stream').getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
    await call("Input.dispatchMouseEvent",{type:"mouseWheel",...p,deltaX:0,deltaY},sessionId); await delay(250);
  };
  const toEnd=async () => { for(let i=0;i<40 && (await evaluate(paneState)).gap>1;i++) await wheel(300); await delay(500); return evaluate(paneState); };
  const fits=(label,state) => {
    if(!state) throw Error(label+": worker pane did not render");
    if(state.dockScrollable || state.dockTop!==0) throw Error(label+": the dock around the worker scrolls: "+JSON.stringify(state));
    if(Math.abs(state.composerBottom-state.paneBottom)>1) throw Error(label+": blank space under the worker composer: "+JSON.stringify(state));
  };
  const workerChecks=[];
  let pane=await openWorker("activity=3");
  fits("short activity",pane);
  if(pane.range>1 || pane.pill!==null || !pane.lastVisible) throw Error("Short activity has a scroll range or Latest: "+JSON.stringify(pane));
  await evaluate("displayFixture.appendActivity(1)"); await delay(1200);
  pane=await evaluate(paneState); fits("short activity after append",pane);
  if(pane.gap>1 || pane.pill!==null || !pane.lastVisible) throw Error("Short activity lost its end after an append: "+JSON.stringify(pane));
  workerChecks.push({case:"short",range:pane.range,pill:pane.pill,dockRange:pane.dockRange});
  for(const [w,h] of [[1280,800],[1600,1200]]) {
    pane=await openWorker("activity=80",w,h);
    fits(`long activity ${w}x${h}`,pane);
    if(pane.gap>1 || pane.pill!==null || !pane.lastVisible) throw Error("Long activity did not open at its end without Latest: "+JSON.stringify(pane));
    for(let round=0;round<2;round++) {
      await wheel(-500); pane=await evaluate(paneState);
      if(pane.gap<=1 || pane.pill!=="Latest") throw Error("Latest did not show away from the end: "+JSON.stringify(pane));
      pane=await toEnd();
      if(pane.gap>1 || pane.pill!==null) throw Error("Latest stayed after scrolling to the end by wheel: "+JSON.stringify(pane));
    }
    await wheel(-500);
    await evaluate("displayFixture.appendActivity(2)"); await delay(1200);
    pane=await evaluate(paneState);
    if(pane.pill!=="2 new") throw Error("New activity below a reader was not counted: "+JSON.stringify(pane));
    const pill=await evaluate(`(() => {const r=document.querySelector('.work-dock .ws-pill').getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
    await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...pill},sessionId);
    await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...pill},sessionId);
    await delay(600); pane=await evaluate(paneState);
    if(pane.gap>1 || pane.pill!==null || !pane.lastVisible) throw Error("Pressing Latest did not bring the end: "+JSON.stringify(pane));
    await evaluate("displayFixture.appendActivity(1)"); await delay(1200);
    pane=await evaluate(paneState);
    if(pane.gap>1 || pane.pill!==null) throw Error("Following did not keep the end as activity arrived: "+JSON.stringify(pane));
    // Resize the window while following and while away: the end, or Latest, stay right.
    await call("Emulation.setDeviceMetricsOverride",{width:w,height:h-200,deviceScaleFactor:1,mobile:false},sessionId); await delay(700);
    pane=await evaluate(paneState); fits(`long activity resized ${w}x${h-200}`,pane);
    if(pane.gap>1 || pane.pill!==null) throw Error("A resize lost the followed end: "+JSON.stringify(pane));
    workerChecks.push({case:`long ${w}x${h}`,range:pane.range,dockRange:pane.dockRange});
  }
  const scrollShot=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"worker-scroll",{readOnly:true});
  await writeFile(capturePath("worker-scroll.png"),Buffer.from(scrollShot.data,"base64"),{mode:0o600});
  console.log("Worker pane scrolling observed: "+JSON.stringify(workerChecks)+"; Latest shown away from the end, gone at the end by wheel and by pressing it, counted for new activity; no dock scroll range.");
  scenario("coordinator-auto");
  await call("Emulation.setDeviceMetricsOverride",{width:1280,height:800,deviceScaleFactor:1,mobile:false},sessionId);
  // Coordinator Auto on the real production UI and port, over scripted data: a test-only catalogue and a resolved route, no
  // engine, account or service. It proves the control and its rendering; the runtime is covered by the targeted source tests.
  await call("Page.navigate",{url:new URL("/__webdev-worker?view=coordinator",url).href},sessionId);
  const menuExpr="document.querySelector('[aria-label=\"Task settings\"][popover]')";
  const itemExpr=label=>`[...${menuExpr}.querySelectorAll('[role="menuitem"]')].find(b=>b.querySelector('.grow')?.firstChild?.textContent===${JSON.stringify(label)})`;
  const pressAt=async expression => {
    let point=null;
    await evaluate(`(${expression})?.scrollIntoView({block:"nearest"})`);
    for(let i=0;i<100;i++) {
      point=await read(`(() => {const e=${expression};if(!e)return null;const r=e.getBoundingClientRect();return r.width && r.height ? {x:r.x+r.width/2,y:r.y+r.height/2}:null})()`);
      if(point) break;
      await delay(100);
    }
    if(!point) throw Error("Coordinator pointer target unavailable: "+expression);
    await call("Input.dispatchMouseEvent",{type:"mousePressed",button:"left",clickCount:1,...point},sessionId);
    await call("Input.dispatchMouseEvent",{type:"mouseReleased",button:"left",clickCount:1,...point},sessionId);
  };
  await until(`!!${menuExpr}?.querySelector('[role="menuitem"]') && document.querySelector('[data-route-model]')?.textContent==='Auto'`,"Coordinator section did not render Auto for the scripted task");
  const openMenu=async () => {
    if(await evaluate(`${menuExpr}.matches(':popover-open')`)) return;
    await pressAt(`document.querySelector('[popovertarget="'+${menuExpr}.id+'"]')`);
    await until(`${menuExpr}.matches(':popover-open')`,"Coordinator menu did not open");
  };
  const label = await evaluate(`document.querySelector(".c-route-combined button.sel")?.getAttribute("aria-label")`);
  if(label !== "Model and effort: Auto - Balanced - 6 Sol - Extra high") throw Error("Resolved route label missing: "+label);
  if(await evaluate(`!!document.querySelector("[data-auto-resolved]")`)) throw Error("Duplicate resolved line remains");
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
  const autoShot=await call("Page.captureScreenshot",{format:"png"},sessionId,1,"coordinator-auto",{readOnly:true});
  await writeFile(capturePath("coordinator-auto.png"),Buffer.from(autoShot.data,"base64"),{mode:0o600});
  const closedToggle="document.querySelector('.titlebar button[aria-label=\"Work panel\"][aria-pressed=false]')";
  if(await evaluate(`Boolean(${closedToggle})`)) await pressAt(closedToggle);
  const runDetails = `[...document.querySelectorAll('.work-dock .work-fold > summary')].find(el=>el.textContent.includes('Run details'))`;
  await until(`!!(${runDetails})`,"Run details summary did not render");
  if(await evaluate("!!document.querySelector('[data-auto-route]')")) throw Error("Closed Run details rendered its route");
  await pressAt(runDetails);
  await until("!!document.querySelector('[data-auto-route]')","The resolved Auto route did not render after opening Run details");
  const route=(await evaluate("document.querySelector('[data-auto-route]').textContent")).replace(/\s+/g,"");
  for(const part of ["Autorouting","Resolvedmodel6Sol","Selectionreason","Classificationconfidence92%"]) if(!route.includes(part)) throw Error("Resolved Auto route is missing: "+part);
  console.log("Resolved Auto route (model, selection reason, confidence) rendered from scripted data.");
  // The same picker by keyboard: focus it, open it with Enter, Tab to Balanced, choose it with Enter, and Escape closes.
  const key=async (key,code=key,keyCode=0) => {
    await call("Input.dispatchKeyEvent",{type:"rawKeyDown",key,code,windowsVirtualKeyCode:keyCode},sessionId);
    if(key==="Enter") await call("Input.dispatchKeyEvent",{type:"char",key,code,text:"\r",windowsVirtualKeyCode:keyCode},sessionId);
    await call("Input.dispatchKeyEvent",{type:"keyUp",key,code,windowsVirtualKeyCode:keyCode},sessionId);
    await delay(120);
  };
  const pickerExpr=`document.querySelector('[aria-label="Task composer"] .c-route-combined button.sel')`;
  if(await evaluate(`${menuExpr}.matches(':popover-open')`)) { await key("Escape","Escape",27); }
  await evaluate(`${pickerExpr}.focus()`);
  if(!await evaluate(`document.activeElement===${pickerExpr}`)) throw Error("Route picker did not take keyboard focus");
  await key("Enter","Enter",13);
  await until(`${menuExpr}.matches(':popover-open')`,"Enter did not open the route picker");
  let reached=false;
  for(let i=0;i<30 && !reached;i++) {
    await key("Tab","Tab",9);
    reached=await read(`document.activeElement===(${itemExpr("Balanced")})`);
  }
  if(!reached) throw Error("Tab did not reach Balanced in the open route picker");
  await key("Enter","Enter",13);
  await until("displayFixture.savedSettings().at(-1)?.coordinator?.strategy==='balanced'","Balanced chosen by keyboard was not saved");
  if(await evaluate(`${menuExpr}.matches(':popover-open')`)) { await key("Escape","Escape",27); await until(`!${menuExpr}.matches(':popover-open')`,"Escape did not close the route picker"); }
  await until(`${pickerExpr}.getAttribute("aria-label")==="Model and effort: Auto - Balanced - 6 Sol - Extra high"`,"Full accessible name after keyboard choice: "+await evaluate(`${pickerExpr}.getAttribute("aria-label")`));
  if(await evaluate(`document.querySelectorAll("[data-auto-resolved]").length`)!==0) throw Error("Duplicate resolved line after keyboard choice");
  console.log("Route picker operated by keyboard: opened with Enter, Balanced chosen with Tab and Enter and saved; full accessible name read back: Model and effort: Auto - Balanced - 6 Sol - Extra high.");
  // The sprint planner keeps its saved strategy; its materialized member has no pinned model.
  scenario("planner");
  for (const [surface, strategy] of [["planning", "Balanced"], ["member", "Quality"]]) {
    for (const resolution of ["matched", "stale", "absent"]) {
      await call("Page.navigate",{url:new URL(`/__webdev-worker?view=coordinator&sprint=${surface}&resolution=${resolution}`,url).href},sessionId);
      const expected = `Auto - ${strategy}${resolution === "matched" ? " - 6 Sol - Extra high" : ""}`;
      const expectedLabel = "Model and effort: " + expected;
      await until(`(${pickerExpr})?.getAttribute("aria-label") === ${JSON.stringify(expectedLabel)} && (${pickerExpr})?.textContent === ${JSON.stringify(expected)}`,
        `Sprint ${surface} with ${resolution} resolution did not show ${expected}`);
      await openMenu();
      const heading = surface === "planning" ? "Default routing strategy" : "Routing strategy";
      if (!await evaluate(`[...${menuExpr}.querySelectorAll(".mi-h")].some(h=>h.textContent===${JSON.stringify(heading)})`))
        throw Error(`Sprint ${surface} did not show its strategy menu`);
      const summary = await evaluate(`${menuExpr}.querySelector("[data-route-full]")?.textContent ?? null`);
      if (summary !== (resolution === "matched" ? expected : null)) throw Error(`Sprint ${surface} has an incorrect ${resolution} route summary: ${summary}`);
    }
  }
  console.log("Sprint planning and member pickers showed their Auto strategies, included the matching model and effort, and omitted stale and absent selections.");
  scenario("narrow-composer");
  await call("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true},sessionId);
  await call("Page.navigate",{url:new URL("/__webdev-worker?view=coordinator&long=1",url).href},sessionId);
  await until(`document.querySelector(".c-route-combined button.sel")?.getAttribute("aria-label")?.includes("An exceptionally long model display name for responsive testing")`,"Long route label missing");
  const layout = await evaluate(`(() => {const composer=document.querySelector('[aria-label="Task composer"]'); const picker=composer?.querySelector(".c-route-combined button.sel"); const send=composer?.querySelector(".mc-send"); const a=picker?.getBoundingClientRect(), b=send?.getBoundingClientRect(); return {width:document.documentElement.clientWidth, scroll:document.documentElement.scrollWidth, picker:a?.toJSON(), send:b?.toJSON()};})()`);
  if(!layout.picker || !layout.send || layout.scroll > layout.width || layout.picker.width < 20 || layout.send.width < 20 || layout.picker.right > layout.send.left || layout.send.right > layout.width) throw Error("Narrow composer controls overflow: "+JSON.stringify(layout));
  await openMenu();
  await pressAt(itemExpr("Quality"));
  await until("displayFixture.savedSettings().some(s=>s.coordinator?.strategy==='quality')","Narrow picker did not save Quality");
  console.log("Narrow long-label composer retained accessible label and usable route and send controls; Quality saved.");
  // The coordinator dock is one surface: a burst of workers, a long summary and a long queue must not move the field or the
  // send control, replace the draft or take focus, and the queue stays within its bound.
  scenario("dock");
  await call("Emulation.setDeviceMetricsOverride",{width:1280,height:800,deviceScaleFactor:1,mobile:false},sessionId);
  await call("Page.navigate",{url:new URL("/__webdev-worker?view=coordinator&history=3&summary=Editing+the+header",url).href},sessionId);
  // The status capsule and the composer share the dock: the capsule is the surface's sibling, not its child.
  const dockExpr="document.querySelector('.task-panel > .dock')";
  const surfaceExpr=`${dockExpr}?.querySelector('.dock-surface')`;
  await until(`(() => {const d=${dockExpr}; return !!d?.querySelector('.mc-status-lead .mc-status-who')?.textContent && !!d.querySelector('.mc-status-lead .mc-status-what')?.textContent && !!d.querySelector('.dock-surface textarea')})()`,"Coordinator dock did not render its worker status and field");
  const dockGeometry=()=>evaluate(`(() => {const s=${surfaceExpr}, r=e=>{const b=e.getBoundingClientRect();return [b.x,b.y,b.width,b.height].map(Math.round).join(",")}, t=s.querySelector("textarea"), q=s.querySelector(".queue");
    return {field:r(t), send:r(s.querySelector(".mc-send")), draft:t.value, caret:t.selectionStart, focus:document.activeElement===t, queue:q?{h:Math.round(q.getBoundingClientRect().height),rows:q.querySelectorAll(".qrow").length}:null,
      page:document.documentElement.scrollHeight<=document.documentElement.clientHeight, titles:document.querySelectorAll(".task-panel > .dock [title]").length};})()`);
  await evaluate(`${surfaceExpr}.querySelector('textarea').focus()`);
  await call("Input.insertText",{text:"Dock draft"},sessionId);
  await evaluate(`${surfaceExpr}.querySelector('textarea').setSelectionRange(4,4)`);
  const dockBefore=await dockGeometry();
  await evaluate("displayFixture.dock({workers:35, summary:'A long worker summary that does not fit on one line of the dock '.repeat(4), queue:12})");
  await until(`${surfaceExpr}.querySelectorAll('.queue .qrow').length===12 && /35/.test(${dockExpr}.querySelector('.ws-team-all')?.textContent ?? '')`,"Coordinator dock burst did not render");
  await delay(300);
  const dockAfter=await dockGeometry();
  if(dockAfter.field!==dockBefore.field || dockAfter.send!==dockBefore.send || dockAfter.draft!=="Dock draft" || dockAfter.caret!==4 || !dockAfter.focus || !dockAfter.page || dockAfter.titles!==0 || dockAfter.queue.h>150)
    throw Error("Coordinator dock moved or lost the draft under a burst: "+JSON.stringify({dockBefore,dockAfter}));
  console.log("Coordinator dock kept its field, send control, draft, caret and focus through a burst of 35 workers, a long summary and 12 queued messages; the queue stayed bounded.");
  // A scripted machine, never the web bridge, answers confirmed project Push attempts.
  // These responses test rendering only; the service classifier is exercised separately.
  await call("Emulation.setDeviceMetricsOverride",{width:1280,height:800,deviceScaleFactor:1,mobile:false},sessionId);
  scenario("git");
  for (const [kind, message] of [
    ["generic", "Git refused this operation. Inspect the checkout in Git; no automatic retry was made."],
    ["transport", "The remote could not be reached or does not exist. Nothing was pushed. Check the network and the remote's address in Git settings, then try again."],
    ["auth", "The remote did not accept this machine's credentials. Nothing was pushed. Check your Git login or SSH key for this remote in the terminal (Ctrl+J), then try again."],
  ]) {
    await call("Page.navigate",{url:new URL("/__webdev-worker?view=git&case="+kind,url).href},sessionId);
    const push='document.querySelector(".git-cmd[aria-label=Push]")';
    await until(`!!${push}`,"Scripted Git page did not render Push");
    await pressAt(push);
    await until(`document.body.innerText.includes("Summary of commits being pushed")`,"Push confirmation did not open");
    if (await evaluate("displayFixture.gitCalls().length") !== 0) throw Error("Push ran before confirmation");
    await pressAt(`[...document.querySelectorAll('[role=dialog] button, dialog button')].find(e=>e.textContent.trim()==="Push")`);
    await until(`displayFixture.gitCalls().length===1`,"Confirmed Push did not reach scripted port");
    await until(`[...document.querySelectorAll("body *")].some(e=>e.children.length===0 && e.textContent?.includes(${JSON.stringify(message)}) && e.getBoundingClientRect().width>0 && e.getBoundingClientRect().height>0)`,"Push diagnosis not visibly rendered: "+kind);
    const sent=await evaluate("displayFixture.gitCalls()[0]");
    if(sent.action!=="push" || sent.confirmed!==true || sent.branch!=="dev" || sent.remote!=="origin") throw Error("Unexpected scripted Push: "+JSON.stringify(sent));
    console.log("Scripted project Push confirmation rendered "+kind+" diagnosis; no Git operation performed.");
  }
  }
} finally {
  await teardownTerminalEvidence({stallDiagnostics,stackProbe,eventsController,ws,browser,budgetMs:TEARDOWN_BUDGET_MS});
}
}
