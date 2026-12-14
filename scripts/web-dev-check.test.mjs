// Focused regressions for the browser-smoke dispatch and draft-failure evidence.
// These import the real helpers; the smoke body only runs when the file is the main module.
import test from "node:test";
import assert from "node:assert/strict";
import {createDispatcher, createStackProbe, createCaptureLifetime, createStallCapture, allocateCaptureEvidence, teardownTerminalEvidence, pausedFrameSummary, collectDraftFailureDiagnostics, failDraftSave, seededHistoryCapture, TEARDOWN_BUDGET_MS, SIGTERM_GRACE_MS, SIGKILL_GRACE_MS} from "./web-dev-check.mjs";
import {mkdtemp, readFile as readFileAsync, rm, writeFile as writeFileAsync} from "node:fs/promises";
import {tmpdir} from "node:os";
import {join} from "node:path";

const ids=()=>{let n=0;return()=>++n;};
const clock=()=>{let n=0;const timers=new Map();return {
  setTimer:(fn,ms)=>{const id=++n;timers.set(id,{fn,ms});return id;},
  clearTimer:(id)=>{timers.delete(id);},
  tick:(ms)=>{for(const [id,timer] of [...timers]) if(timer.ms<=ms) {timers.delete(id);timer.fn();}},
  size:()=>timers.size,
};};

test("a read-only observation is replayed at most once", async () => {
  const sends=[], stalls=[], c=clock();
  const dispatcher=createDispatcher({send:(...args)=>sends.push(args), onStall:stall=>stalls.push(stall),
    nextId:ids(), timeoutMs:10, graceMs:10, budgetMs:20, setTimer:c.setTimer, clearTimer:c.clearTimer});
  const pending=dispatcher.call("Runtime.evaluate",{expression:"performance.now()"},"s",{readOnly:true,label:"read"});
  assert.equal(sends.length,1);
  c.tick(10);
  assert.equal(sends.length,2);
  assert.equal(sends[0][1],"Runtime.evaluate");
  assert.notEqual(sends[0][0],sends[1][0]);
  c.tick(10);
  await assert.rejects(pending,/timed out/);
  assert.equal(sends.length,2);
  assert.equal(stalls.length,2);
});

test("a timed-out mutation keeps one dispatch and a late reply resolves it", async () => {
  const sends=[], c=clock();
  const dispatcher=createDispatcher({send:(...args)=>sends.push(args), nextId:ids(),
    timeoutMs:10, graceMs:50, setTimer:c.setTimer, clearTimer:c.clearTimer});
  const pending=dispatcher.call("Runtime.evaluate",{expression:"displayFixture.appendActivity(2)"},"s",{label:"append"});
  c.tick(10);
  assert.equal(sends.length,1);
  assert.equal(dispatcher.pendingCount,1);
  dispatcher.reply({id:sends[0][0],result:{result:{value:true}}});
  assert.deepEqual(await pending,{result:{value:true}});
  assert.equal(sends.length,1);
});

test("a late reply to a superseded read attempt is ignored", async () => {
  const sends=[], c=clock();
  const dispatcher=createDispatcher({send:(...args)=>sends.push(args), nextId:ids(),
    timeoutMs:10, graceMs:50, setTimer:c.setTimer, clearTimer:c.clearTimer});
  const pending=dispatcher.call("Runtime.evaluate",{expression:"document.title"},"s",{readOnly:true});
  c.tick(10);
  assert.equal(sends.length,2);
  assert.equal(dispatcher.reply({id:sends[0][0],result:{result:{value:"stale"}}}),false);
  assert.equal(dispatcher.reply({id:sends[1][0],result:{result:{value:"fresh"}}}),true);
  assert.deepEqual(await pending,{result:{value:"fresh"}});
  assert.equal(sends.length,2);
});

test("Input, navigation and configuration are never replayed", async () => {
  for (const method of ["Input.insertText","Page.navigate","Emulation.setDeviceMetricsOverride"]) {
    const sends=[], c=clock();
    const dispatcher=createDispatcher({send:(...args)=>sends.push(args), nextId:ids(),
      timeoutMs:10, graceMs:50, setTimer:c.setTimer, clearTimer:c.clearTimer});
    const pending=dispatcher.call(method,{},"s");
    c.tick(10);
    assert.equal(sends.length,1,method);
    dispatcher.reply({id:sends[0][0],result:{ok:true}});
    assert.deepEqual(await pending,{ok:true},method);
    assert.equal(sends.length,1,method);
  }
});

test("a mutation with no reply fails after the grace period without a second dispatch", async () => {
  const sends=[], c=clock();
  const dispatcher=createDispatcher({send:(...args)=>sends.push(args), nextId:ids(),
    timeoutMs:10, graceMs:20, setTimer:c.setTimer, clearTimer:c.clearTimer});
  const pending=dispatcher.call("Runtime.evaluate",{expression:"x"},"s");
  c.tick(10);
  assert.equal(sends.length,1);
  c.tick(20);
  await assert.rejects(pending,/timed out/);
  assert.equal(sends.length,1);
});

test("unseeded draft failure skips seed-only RPCs and keeps the save error", async () => {
  const calls=[], writes=[], logs=[];
  const failure=await failDraftSave({
    collect:()=>collectDraftFailureDiagnostics({
      seeded:null, out:"/out", evaluate:async()=>({location:"/tasks"}),
      screenshot:async()=>({data:""}), writeFile:async(path)=>writes.push(path),
      resolvePath:(...parts)=>parts.join("/"), request:async(...args)=>calls.push(args),
      token:"t", log:(...args)=>logs.push(args),
    }),
    log:(...args)=>logs.push(args),
  }).catch(error=>error);
  assert.match(failure.message,/Draft save did not complete/);
  assert.equal(calls.length,0);
  assert.deepEqual(writes,["/out/draft-failure.json","/out/draft-failure.png"]);
  assert.ok(logs.some(args=>String(args[0]).startsWith("Draft failure diagnostics saved")));
});

test("seeded draft failure queries the seeded project", async () => {
  const calls=[], logs=[];
  await assert.rejects(failDraftSave({
    collect:()=>collectDraftFailureDiagnostics({
      seeded:{projectId:"p1"}, out:"/out", evaluate:async()=>({location:"/tasks"}),
      screenshot:async()=>({data:""}), writeFile:async()=>{},
      resolvePath:(...parts)=>parts.join("/"),
      request:async(...args)=>{calls.push(args);return {status:200,text:async()=>"{}"};},
      token:"t", log:(...args)=>logs.push(args),
    }),
    log:(...args)=>logs.push(args),
  }),/Draft save did not complete/);
  assert.equal(calls.length,2);
  assert.ok(calls.every(([,operation,message])=>operation==="machine.call" && message.projectId==="p1"));
});

test("a failing observation or evidence write cannot replace the save error", async () => {
  const logs=[];
  await assert.rejects(failDraftSave({
    collect:()=>collectDraftFailureDiagnostics({
      seeded:{projectId:"p1"}, out:"/out", evaluate:async()=>{throw Error("renderer gone");},
      screenshot:async()=>({data:""}), writeFile:async()=>{},
      resolvePath:(...parts)=>parts.join("/"), request:async()=>({}), token:"t",
      log:(...args)=>logs.push(args),
    }),
    log:(...args)=>logs.push(args),
  }),/Draft save did not complete/);
  assert.ok(logs.some(args=>String(args[0]).includes("diagnostics unavailable")));
});

class FakeSocket {
  constructor(url) {
    this.url=url; this.sent=[]; this.closed=false;
    this.onopen=this.onerror=this.onmessage=null;
    FakeSocket.last=this;
    queueMicrotask(()=>this.onopen?.());
  }
  send(data) { this.sent.push(JSON.parse(data)); }
  close() { this.closed=true; }
  emit(message) { this.onmessage?.({data:JSON.stringify(message)}); }
}
const waitFor=async (predicate,ms=2000)=>{
  const start=Date.now();
  while(!predicate()) {
    if(Date.now()-start>ms) throw Error("timed out waiting for the fake socket");
    await new Promise(resolve=>setTimeout(resolve,1));
  }
};
const answer=(socket,method,result)=>{
  const message=[...socket.sent].reverse().find(sent=>sent.method===method && !sent.answered);
  assert.ok(message,"no "+method+" was sent");
  message.answered=true;
  socket.emit({id:message.id,...(message.sessionId?{sessionId:message.sessionId}:{}),result});
};
const openStack=async (timeoutMs=200)=>{
  const probe=createStackProbe({url:"ws://stack",WebSocketImpl:FakeSocket,timeoutMs});
  const opening=probe.open("target-1");
  const socket=FakeSocket.last;
  await waitFor(()=>socket.sent.some(sent=>sent.method==="Target.attachToTarget"));
  answer(socket,"Target.attachToTarget",{sessionId:"s1"});
  await waitFor(()=>socket.sent.some(sent=>sent.method==="Debugger.enable" && !sent.answered));
  answer(socket,"Debugger.enable",{});
  assert.equal(await opening,true);
  return {probe,socket};
};

test("a paused frame summary is sanitized, bounded and keeps the exact position", () => {
  const frames=pausedFrameSummary({callFrames:Array.from({length:12},(_,i)=>({
    functionName:i===0?"":("frame"+i).repeat(40),
    url:i===0?"http://127.0.0.1:9999/packages/workspace-ui/src/feed.ts#capability-fragment":"https://example.invalid/src/app.ts?debug=1#anchor",
    location:{lineNumber:i,columnNumber:i+1},
  }))});
  assert.equal(frames.length,8);
  assert.deepEqual(frames[0],{fn:"(anonymous)",url:"/packages/workspace-ui/src/feed.ts",line:0,column:1});
  assert.equal(frames[1].url,"/src/app.ts");
  assert.ok(frames.every(frame=>frame.url.length<=280 && frame.fn.length<=120));
  assert.deepEqual(pausedFrameSummary(undefined),[]);
});

test("the stack probe attaches, enables and resumes a captured pause", async () => {
  const {probe,socket}=await openStack();
  const pausing=probe.pause();
  await waitFor(()=>socket.sent.some(sent=>sent.method==="Debugger.pause"));
  socket.emit({method:"Debugger.paused",sessionId:"s1",params:{callFrames:[
    {functionName:"blockedFrame",url:"http://127.0.0.1:1234/src/loop.ts#cap",location:{lineNumber:7,columnNumber:3}},
  ]}});
  assert.deepEqual(await pausing,{frames:[{fn:"blockedFrame",url:"/src/loop.ts",line:7,column:3}]});
  assert.ok(socket.sent.some(sent=>sent.method==="Debugger.resume" && sent.sessionId==="s1"));
  probe.close();
});

test("a late paused event is always resumed after the pause bound", async () => {
  const {probe,socket}=await openStack(20);
  assert.deepEqual(await probe.pause(),{unanswered:true});
  socket.emit({method:"Debugger.paused",sessionId:"s1",params:{callFrames:[]}});
  await waitFor(()=>socket.sent.some(sent=>sent.method==="Debugger.resume"));
  probe.close();
});

const handshakeFailure=(name,trigger)=>test("a stack probe that "+name+" gives up within its bound and disposes", async()=>{
  class BrokenSocket {
    constructor() {
      this.sent=[]; this.closed=false; this.onopen=this.onerror=this.onmessage=this.onclose=null;
      BrokenSocket.last=this;
      trigger(this);
    }
    send(data) { this.sent.push(JSON.parse(data)); }
    close() { this.closed=true; }
  }
  const probe=createStackProbe({url:"ws://stack",WebSocketImpl:BrokenSocket,timeoutMs:20});
  const started=Date.now();
  assert.equal(await probe.open("target-1"),false);
  assert.ok(Date.now()-started<1000,"the optional handshake stays within its bound");
  assert.equal(probe.attached,false);
  assert.ok(BrokenSocket.last.closed,"the failed transport is disposed");
  assert.deepEqual(BrokenSocket.last.sent,[],"no command is sent before the target attaches");
  assert.deepEqual(await probe.pause(),{available:false});
});
handshakeFailure("never opens",()=>{});
handshakeFailure("errors",socket=>queueMicrotask(()=>socket.onerror?.(Error("boom"))));
handshakeFailure("closes during the handshake",socket=>queueMicrotask(()=>socket.onclose?.()));

test("a stack probe that closes after attach answers pause as unavailable", async()=>{
  const {probe,socket}=await openStack();
  socket.onclose?.();
  assert.equal(probe.attached,false);
  assert.deepEqual(await probe.pause(),{available:false});
});

test("a terminal timeout starts the stack capture before enrichment and teardown waits for it", async()=>{
  const c=clock();
  const events=[];
  let release=null;
  const enrichment=new Promise(resolve=>{release=resolve;});
  const lifetime=createCaptureLifetime({teardownMs:1000,setTimer:c.setTimer,clearTimer:c.clearTimer,
    capture:async stall=>{ events.push("start:"+stall.attempt); await enrichment; events.push("persist:"+stall.attempt); }});
  const dispatcher=createDispatcher({send:()=>{},nextId:ids(),timeoutMs:10,budgetMs:20,
    onStall:stall=>lifetime.record(stall),setTimer:c.setTimer,clearTimer:c.clearTimer});
  const pending=dispatcher.call("Page.captureScreenshot",{format:"png"},"s",{label:"seeded-accepted-scope",readOnly:true});
  c.tick(10);
  assert.deepEqual(events,["start:1"],"the replayed timeout starts its capture immediately");
  c.tick(10);
  await assert.rejects(pending,/Browser command timed out: Page\.captureScreenshot/,"the terminal decision still fails the run");
  assert.deepEqual(events,["start:1","start:2"],"each attempt keeps its own capture");
  assert.equal(lifetime.pending,2);
  let closed=false;
  const closing=(async()=>{ await lifetime.settle({budgetMs:1000}); closed=true; })();
  await Promise.resolve();
  assert.equal(closed,false,"teardown waits while enrichment is unanswered");
  release();
  await closing;
  assert.deepEqual(events,["start:1","start:2","persist:1","persist:2"]);
  assert.equal(lifetime.pending,0);
  assert.equal(closed,true);
});

test("teardown stays bounded when enrichment never answers", async()=>{
  const lifetime=createCaptureLifetime({teardownMs:20,capture:()=>new Promise(()=>{})});
  lifetime.record({method:"Page.captureScreenshot",attempt:1});
  const started=Date.now();
  const outcome=await lifetime.settle();
  assert.deepEqual(outcome,{settled:false,pending:1});
  assert.ok(Date.now()-started<1000,"the teardown budget ends the wait");
});

test("a timeout capture resumes the debugger while slow enrichment is still pending", async()=>{
  const {probe,socket}=await openStack(200);
  let release=null;
  const enrichment=new Promise(resolve=>{release=resolve;});
  const lifetime=createCaptureLifetime({teardownMs:1000,capture:async()=>{
    const paused=probe.pause();
    await enrichment;
    return paused;
  }});
  lifetime.record({method:"Page.captureScreenshot",attempt:1});
  await waitFor(()=>socket.sent.some(sent=>sent.method==="Debugger.pause"));
  socket.emit({method:"Debugger.paused",sessionId:"s1",params:{callFrames:[
    {functionName:"blocked",url:"http://127.0.0.1:1234/src/loop.ts#cap",location:{lineNumber:3,column:0}},
  ]}});
  await waitFor(()=>socket.sent.some(sent=>sent.method==="Debugger.resume"&&sent.sessionId==="s1"));
  assert.equal(lifetime.pending,1,"slow enrichment keeps the capture tracked");
  release();
  const outcome=await lifetime.settle({budgetMs:1000});
  assert.deepEqual(outcome,{settled:true,pending:0});
  probe.close();
});

// --- Revision-29 terminal-path regressions -------------------------------------------
// Both regressions drive the production capture factory, lifetime and terminal teardown
// directly - the same entry points the launcher wires together - with an injected file,
// sockets, child process and monotonic clock. No source text is sliced and no real time
// passes: the fixture supplies the environment only, never the persistence decision.
const memoryStallFile=()=>{
  // Evidence may be one shared array file or a critical file keyed by run/attempt next to
  // it. Keep every path verbatim and expose one merged, de-duplicated record view so the
  // regressions observe the durable evidence, not one implementation's file layout.
  const files=new Map();
  const parsed=value=>{
    const data=JSON.parse(String(value));
    return Array.isArray(data)?data:[data];
  };
  return {
    read:async(path="browser-stall.json")=>files.get(path)??"[]",
    write:async(path,value)=>{files.set(path,String(value));},
    paths:()=>[...files.keys()],
    records:()=>{
      const merged=new Map();
      for(const value of files.values()) for(const record of parsed(value)) {
        const key=[record?.run??"",record?.attempt??record?.seq??merged.size].join("\u0000");
        merged.set(key,record);
      }
      return [...merged.values()];
    },
  };
};
const deferred=()=>{let resolve;const promise=new Promise(settle=>{resolve=settle;});return {promise,resolve};};

const monotonicClock=()=>{
  let time=0,next=0;
  const timers=new Map();
  const flush=async()=>{for(let i=0;i<100;i+=1) await Promise.resolve();};
  const setTimer=(fn,ms)=>{const id=++next;timers.set(id,{fn,due:time+Math.max(0,Number(ms)||0)});return id;};
  const clearTimer=id=>{timers.delete(id);};
  const delay=ms=>new Promise(resolveTimer=>setTimer(resolveTimer,ms));
  const advance=async ms=>{
    const target=time+Math.max(0,Number(ms)||0);
    await flush();
    for(let steps=0;steps<1000;steps+=1){
      let selected=null;
      for(const [id,timer] of timers) if(timer.due<=target&&(!selected||timer.due<selected[1].due)) selected=[id,timer];
      if(!selected) break;
      timers.delete(selected[0]);
      time=Math.max(time,selected[1].due);
      selected[1].fn();
      await flush();
    }
    time=target;
    await flush();
  };
  return {now:()=>time,setTimer,clearTimer,delay,advance,flush};
};

// An unresponsive paused stack, a capture whose enrichment (the page probe) never answers,
// and a browser that never reports exit. The production dispatcher decides the timeout, the
// production capture decides persistence and the production teardown decides shutdown order.
const terminalFixture=({pause=async()=>({frames:[{fn:"blockedFrame",url:"/src/loop.ts",line:7,column:0}]}),
  pageProbe=()=>new Promise(()=>{}),procText=async()=>null,write,getStackProbe,stackBudgetMs,writeDelayMs=0,phase,getPhase}={})=>{
  const clock=monotonicClock();
  const store=memoryStallFile();
  // A real evidence write completes after the dispatcher already rejected the command, so
  // the delayed variant models the race the terminal path must survive. A custom write hook
  // receives the store so a regression can hold exactly one write (for example the first
  // attempt's optional enrichment) while the terminal attempt still needs its own commit.
  const commitFile=async(path,value)=>{ if(writeDelayMs>0) await clock.delay(writeDelayMs); if(write) await write(path,value,store); else await store.write(path,value); };
  const events=[];
  const snapshots={};
  const signals=[];
  const stackProbe={
    pause,
    close:()=>{events.push("debugger closed");snapshots.debuggerClose=store.records();},
  };
  const captureStall=createStallCapture({
    getStackProbe:getStackProbe??(()=>stackProbe),
    getPageTargetId:()=>"target-1",
    port:42,scratch:"/isolated/fixture",runId:"fixture",harnessSha:"current",stallFile:"browser-stall.json",token:"t",
    readFile:store.read,
    writeFile:commitFile,
    fetch:async()=>({json:async()=>[]}),
    AbortSignal:{timeout:()=>({})},
    request:async()=>({ok:true,status:200,json:async()=>({})}),
    pageProbe,procText,readdir:async()=>[],threadTicks:async()=>[],
    console:{log:()=>{},error:(...args)=>events.push("log:"+String(args[0]))},
    setTimer:clock.setTimer,clearTimer:clock.clearTimer,delay:clock.delay,
    ...(stackBudgetMs?{stackBudgetMs}:{}),
  });
  const lifetime=createCaptureLifetime({capture:captureStall,teardownMs:TEARDOWN_BUDGET_MS,setTimer:clock.setTimer,clearTimer:clock.clearTimer});
  let nextId=0;
  const sends=[];
  let currentPhase=phase;
  const readPhase=getPhase ?? (()=>currentPhase);
  const dispatcher=createDispatcher({
    send:(...args)=>sends.push(args),nextId:()=>++nextId,timeoutMs:10,budgetMs:20,
    getPhase:readPhase,
    onStall:stall=>lifetime.record(stall),
    setTimer:clock.setTimer,clearTimer:clock.clearTimer,now:()=>clock.now(),
  });
  // The child never reports exit, so only the bounded TERM/KILL escalation stops it.
  const browser={
    exitCode:null,
    kill:signal=>{signals.push(signal);events.push("browser "+signal);if(signal==="SIGTERM")snapshots.browserTerminate=store.records();},
    once:()=>{},
  };
  const runTeardown=async()=>{
    const started=clock.now();
    let finished=false;
    const finishing=teardownTerminalEvidence({
      stallDiagnostics:lifetime,stackProbe,
      eventsController:{abort:()=>events.push("events aborted")},
      ws:{close:()=>events.push("protocol closed")},
      browser,budgetMs:TEARDOWN_BUDGET_MS,sigtermGraceMs:SIGTERM_GRACE_MS,sigkillGraceMs:SIGKILL_GRACE_MS,
      now:()=>clock.now(),delay:clock.delay,
      console:{error:(...args)=>events.push("error:"+String(args[0]))},
    }).then(()=>{finished=true;});
    await clock.flush();
    while(!finished&&clock.now()-started<6000) await clock.advance(50);
    assert.ok(finished,"the terminal teardown ends inside its budget");
    await finishing;
    return {elapsedMs:clock.now()-started,events,snapshots,signals};
  };
  return {clock,store,lifetime,dispatcher,sends,setPhase:value=>{currentPhase=value;},events,snapshots,signals,runTeardown};
};

// The launcher sequence: a read-only observation times out, is replayed once, and the second
// attempt is terminal. Each timeout reports a stall to the lifetime, as the launcher does.
const terminalTimeout=async(fixture)=>{
  const pending=fixture.dispatcher.call("Page.captureScreenshot",{format:"png"},"session",{label:"seeded-accepted-scope",readOnly:true});
  const outcome=pending.then(value=>({value}),error=>({error}));
  await fixture.clock.advance(10);
  await fixture.clock.advance(10);
  return outcome;
};

// Critical settlement is bounded here too: a regression that never commits must fail the
// assertion instead of hanging the regression on an injected clock.
const settleCritical=async(fixture)=>{
  const settling=fixture.lifetime.settle({budgetMs:TEARDOWN_BUDGET_MS,criticalOnly:true});
  await fixture.clock.advance(TEARDOWN_BUDGET_MS);
  return settling;
};

test("terminal timeout commits its stack before browser shutdown", async () => {
  const fixture=terminalFixture({writeDelayMs:100});
  const outcome=await terminalTimeout(fixture);
  assert.ok(outcome.error,"the original terminal failure still rejects");
  assert.match(outcome.error.message,/Browser command timed out: Page\.captureScreenshot/,"the original terminal failure still rejects");
  const {snapshots}=await fixture.runTeardown();
  const stackAtBoundary=["debuggerClose","browserTerminate"].map(boundary=>{
    const terminalRecord=snapshots[boundary]?.find(record=>record?.attempt===2);
    assert.ok(terminalRecord,"the terminal attempt must be persisted at "+boundary);
    return terminalRecord.stack?.frames?.[0]?.fn;
  });
  assert.deepEqual(stackAtBoundary,["blockedFrame","blockedFrame"],"stack must already be persisted at shutdown");
});

test("terminal cleanup shares a single five-second deadline", async () => {
  // The critical commit never finishes, so the wait spends its own share of the one budget
  // and must still leave the fixed termination reserve inside the same five seconds.
  const fixture=terminalFixture({write:()=>new Promise(()=>{})});
  const outcome=await terminalTimeout(fixture);
  assert.ok(outcome.error,"the terminal failure still rejects while its evidence commit stalls");
  const result=await fixture.runTeardown();
  assert.deepEqual(result.signals,["SIGTERM","SIGKILL"],"an unresponsive browser escalates from SIGTERM to SIGKILL");
  assert.ok(result.elapsedMs<=5000,"total teardown must not exceed 5000 ms");
  assert.ok(result.events.some(line=>line.startsWith("error:Renderer stall critical evidence did not finish")),"the bounded wait is reported, not hidden");
});

test("a blocked host read cannot delay the minimal record or its stack", async () => {
  const fixture=terminalFixture({procText:()=>new Promise(()=>{})});
  const outcome=await terminalTimeout(fixture);
  assert.ok(outcome.error,"the terminal failure still rejects");
  const settled=await settleCritical(fixture);
  assert.equal(settled.settled,true,"critical settlement does not wait for the blocked /proc read");
  const records=fixture.store.records();
  assert.deepEqual(records.map(record=>record.attempt),[1,2],"each attempt keeps its own minimal record");
  assert.ok(records.every(record=>record.stack?.frames?.[0]?.fn==="blockedFrame"),"the stack is committed before any /proc read");
  assert.ok(records.every(record=>record.load===undefined),"no optional host read was committed");
});

test("a terminal stall record keeps its run, harness and phase without a command label", async () => {
  // The historical unlabeled Runtime.evaluate stalls named no phase. A labelled checkpoint
  // supplies the phase, and the record still binds it to the exact run and harness bytes.
  const fixture=terminalFixture({phase:"accepted-scope"});
  const pending=fixture.dispatcher.call("Runtime.evaluate",{expression:"performance.now()"},"session",{readOnly:true});
  const outcome=pending.then(value=>({value}),error=>({error}));
  await fixture.clock.advance(10);
  await fixture.clock.advance(10);
  assert.ok((await outcome).error,"the unlabeled read still reaches its terminal decision");
  await settleCritical(fixture);
  const records=fixture.store.records().sort((a,b)=>a.attempt-b.attempt);
  assert.deepEqual(records.map(record=>[record.run,record.harness,record.phase,record.label,record.method,record.attempt]), [
    ["fixture","current","accepted-scope",null,"Runtime.evaluate",1],
    ["fixture","current","accepted-scope",null,"Runtime.evaluate",2],
  ]);
});

test("an unlabeled coordinator wait after worker-scroll keeps its own dispatch phase", async () => {
  // The smoke captures worker-scroll, then navigates to the coordinator screen and waits
  // without another labelled capture. A timeout in that wait must name the coordinator
  // scenario, not the previous worker-scroll checkpoint.
  const fixture=terminalFixture({phase:"worker-scroll"});
  const worker=fixture.dispatcher.call("Page.captureScreenshot",{format:"png"},"session",{label:"worker-scroll",readOnly:true});
  fixture.dispatcher.reply({id:fixture.sends.at(-1)[0],result:{data:"png"}});
  await worker;
  fixture.setPhase("coordinator-auto");
  const pending=fixture.dispatcher.call("Runtime.evaluate",{expression:"document.querySelector('[data-route-model]')"},"session",{readOnly:true});
  const outcome=pending.then(value=>({value}),error=>({error}));
  await fixture.clock.advance(10);
  await fixture.clock.advance(10);
  assert.ok((await outcome).error,"the unlabeled coordinator wait still reaches its terminal decision");
  await settleCritical(fixture);
  const records=fixture.store.records().sort((a,b)=>a.attempt-b.attempt);
  assert.deepEqual(records.map(record=>[record.label,record.phase,record.method,record.attempt]), [
    [null,"coordinator-auto","Runtime.evaluate",1],
    [null,"coordinator-auto","Runtime.evaluate",2],
  ]);
});

test("a command keeps its dispatch phase and a retry snapshots the phase at its own dispatch", async () => {
  const fixture=terminalFixture({phase:"worker-scroll"});
  const pending=fixture.dispatcher.call("Page.captureScreenshot",{format:"png"},"session",{label:"worker-scroll",readOnly:true});
  const outcome=pending.then(value=>({value}),error=>({error}));
  fixture.setPhase("coordinator-auto");
  await fixture.clock.advance(10);
  await fixture.clock.advance(10);
  assert.ok((await outcome).error,"the stalled worker-scroll capture still terminates");
  await settleCritical(fixture);
  const records=fixture.store.records().sort((a,b)=>a.attempt-b.attempt);
  assert.deepEqual(records.map(record=>[record.label,record.phase,record.attempt]), [
    ["worker-scroll","worker-scroll",1],
    ["worker-scroll","coordinator-auto",2],
  ]);
});

test("an unattached probe still commits a bounded unavailable reason", async () => {
  const fixture=terminalFixture({getStackProbe:()=>null});
  const outcome=await terminalTimeout(fixture);
  assert.ok(outcome.error,"the terminal failure still rejects");
  await settleCritical(fixture);
  const terminalRecord=fixture.store.records().find(record=>record.attempt===2);
  assert.deepEqual(terminalRecord.stack,{unavailable:"no stack probe attached"});
});

test("an unanswered pause commits the bounded reason instead of a stack", async () => {
  const fixture=terminalFixture({pause:async()=>({unanswered:true})});
  const outcome=await terminalTimeout(fixture);
  assert.ok(outcome.error,"the terminal failure still rejects");
  await settleCritical(fixture);
  const terminalRecord=fixture.store.records().find(record=>record.attempt===2);
  assert.deepEqual(terminalRecord.stack,{unavailable:"renderer pause did not answer"});
});

test("a pause that never answers leaves a bounded explicit reason", async () => {
  const fixture=terminalFixture({pause:()=>new Promise(()=>{}),stackBudgetMs:200});
  const outcome=await terminalTimeout(fixture);
  assert.ok(outcome.error,"the terminal failure still rejects");
  await fixture.clock.advance(200);
  await settleCritical(fixture);
  const terminalRecord=fixture.store.records().find(record=>record.attempt===2);
  assert.deepEqual(terminalRecord.stack,{unavailable:"renderer pause did not answer within 200 ms"});
});

test("overlapping attempts keep their own stack through a late enrichment write", async () => {
  const gates=[];
  const fixture=terminalFixture({pause:()=>new Promise(resolve=>gates.push(resolve))});
  const first=fixture.lifetime.record({method:"Page.captureScreenshot",attempt:1,label:"first"});
  const second=fixture.lifetime.record({method:"Page.captureScreenshot",attempt:2,label:"second"});
  await fixture.clock.flush();
  assert.equal(gates.length,2,"every overlapping attempt starts its own paused stack request");
  gates[0]({frames:[{fn:"firstFrame"}]});
  gates[1]({frames:[{fn:"secondFrame"}]});
  await settleCritical(fixture);
  const stacks=records=>Object.fromEntries(records.map(record=>[record.attempt,record.stack?.frames?.[0]?.fn]));
  assert.deepEqual(stacks(fixture.store.records()),{1:"firstFrame",2:"secondFrame"});
  // Both enrichments finish long after the stacks were committed; neither may erase a stack
  // or move one attempt's evidence onto the other.
  await fixture.clock.advance(7000);
  await first;
  await second;
  assert.deepEqual(stacks(fixture.store.records()),{1:"firstFrame",2:"secondFrame"});
  assert.equal(fixture.store.records().length,2,"no capture writes another attempt's record");
});

test("a failed persistence is a bounded diagnostic, not a record", async () => {
  const fixture=terminalFixture({write:async()=>{throw Error("disk full");}});
  fixture.lifetime.record({method:"Page.captureScreenshot",attempt:1,label:"seeded-accepted-scope"});
  const settled=await settleCritical(fixture);
  assert.equal(settled.settled,true,"the critical wait ends even when the write fails");
  assert.deepEqual(fixture.store.records(),[],"a failed write leaves no record behind");
  assert.equal(fixture.lifetime.uncommitted,1,"the failed commit is not counted as a record");
  assert.ok(fixture.events.includes("log:Browser stall minimal evidence not persisted:"),"the minimal write failure is reported");
  assert.ok(fixture.events.includes("log:Browser stall stack evidence not persisted:"),"the stack write failure is reported");
});

// --- Revision-31 counterexample regressions -------------------------------------------
// The revision-31 review reached two concrete counterexamples through the production
// entry points. An optional enrichment write held for the first attempt still delayed the
// retry's critical evidence, and the production Date.now default let a backward wall-time
// step hide shutdown work. Both regressions below drive the real dispatcher, capture,
// lifetime and teardown; the fixture supplies only the environment.
test("a held first-attempt enrichment write cannot hide the terminal attempt's stack", async () => {
  const gate=deferred();
  let held=false;
  const fixture=terminalFixture({
    // Let the first attempt finish every optional probe and reach its final enrichment
    // write; the retry must not wait behind that write for its own critical evidence.
    pageProbe:async()=>({status:200}),
    write:async (path,value,store)=>{
      const data=JSON.parse(String(value));
      const records=Array.isArray(data)?data:[data];
      if(!held && records.some(record=>record?.attempt===1 && record?.page)) {
        held=true;
        await gate.promise;
      }
      await store.write(path,value);
    },
  });
  const outcome=await terminalTimeout(fixture);
  assert.ok(outcome.error,"the terminal failure still rejects");
  await fixture.clock.flush();
  assert.equal(held,true,"the first attempt's optional persistence is genuinely held");
  const {snapshots}=await fixture.runTeardown();
  // Release the held optional write only after teardown observed the debugger boundary,
  // then let both captures finish so a stale rewrite has a chance to erase the retry.
  gate.resolve();
  await fixture.clock.advance(7000);
  await fixture.clock.flush();
  const observed=boundary=>snapshots[boundary]?.find(record=>record?.attempt===2);
  for(const boundary of ["debuggerClose","browserTerminate"]) {
    const terminal=observed(boundary);
    assert.ok(terminal,"the terminal attempt is durable at "+boundary+" while attempt 1's optional write is held");
    assert.equal(terminal.stack?.frames?.[0]?.fn,"blockedFrame","the terminal attempt keeps its own stack at "+boundary);
  }
  const records=fixture.store.records();
  const terminal=records.find(record=>record?.attempt===2);
  assert.ok(terminal,"the terminal attempt survives the late optional write");
  assert.equal(terminal.stack?.frames?.[0]?.fn,"blockedFrame","the late optional write cannot erase the retry's stack");
  assert.equal(records.find(record=>record?.attempt===1)?.stack?.frames?.[0]?.fn,"blockedFrame","the first attempt keeps its own stack");
  assert.equal(records.length,2,"neither attempt rewrites the other attempt's record");
});

test("the production teardown clock survives a backward wall-time step with shutdown cost", async () => {
  // Exercise the production clock default (no injected now) while a backward wall-clock
  // correction lands between the critical wait and termination. The monotonic sources are
  // the only ones advanced by the simulated shutdown work, so a Date.now default fails.
  const realDateNow=Date.now;
  const realPerformanceNow=performance.now;
  const realHrtimeBigint=process.hrtime.bigint;
  let elapsed=0, correction=0;
  const signals=[], waits=[];
  Date.now=()=>50000+elapsed-correction;
  performance.now=()=>elapsed;
  process.hrtime.bigint=()=>BigInt(Math.round(elapsed))*1000000n;
  try {
    await teardownTerminalEvidence({
      stallDiagnostics:{settle:async({budgetMs})=>{elapsed+=budgetMs;correction=1000;return {settled:false,pending:1};}},
      stackProbe:{close(){elapsed+=400;}},
      browser:{exitCode:null,once(){},kill(signal){signals.push(signal);}},
      delay:async ms=>{waits.push(ms);elapsed+=ms;},
      console:{error(){}},
    });
  } finally {
    Date.now=realDateNow;
    performance.now=realPerformanceNow;
    process.hrtime.bigint=realHrtimeBigint;
  }
  assert.deepEqual(signals,["SIGTERM","SIGKILL"],"an unresponsive browser still escalates");
  assert.ok(waits.every(ms=>ms<=SIGTERM_GRACE_MS),"no termination wait exceeds its nominal grace");
  assert.ok(elapsed<=TEARDOWN_BUDGET_MS,"a backward wall-time step cannot extend the teardown budget (elapsed "+elapsed+" ms)");
});

// --- Revision-33 cross-run evidence isolation -----------------------------------------
// Foreground smokes can share one checkout evidence root. Each run must retain its own
// critical file, so a late commit from run A cannot rewrite the stack run B already
// reported; this drives the production allocation, capture and persistence queues.
test("interleaved runs keep their own retained critical evidence", async () => {
  const root=await mkdtemp(join(tmpdir(),"cortex-stall-"));
  try {
    const logs=[];
    // The same run id must still allocate distinct locations: exclusivity, not the
    // launcher's run name, is what makes the retained path collision-free.
    const first=allocateCaptureEvidence({out:root,runId:"shared",log:line=>logs.push(line)});
    const second=allocateCaptureEvidence({out:root,runId:"shared",log:line=>logs.push(line)});
    assert.notEqual(first.criticalFile,second.criticalFile,"runs must not share a critical file");
    assert.notEqual(first.enrichmentFile,second.enrichmentFile,"runs must not share an enrichment file");
    assert.equal(logs.length,2,"each allocation reports its retained locations");
    for(const [line,paths] of [[logs[0],first],[logs[1],second]]) {
      assert.ok(line.includes(paths.criticalFile),"the actual critical path is printed");
      assert.ok(line.includes(paths.enrichmentFile),"the actual enrichment path is printed");
    }
    const firstMinimal=deferred();
    const releaseFirst=deferred();
    const capture=(run,paths)=>createStallCapture({
      getStackProbe:()=>({pause:async()=>({frames:[{fn:run+"Frame"}]})}),
      getPageTargetId:()=>run+"-target",
      port:1,scratch:"/isolated/fixture",runId:run,harnessSha:"current",
      stallFile:paths.criticalFile,enrichmentFile:paths.enrichmentFile,token:"t",
      readFile:readFileAsync,
      // Hold run A's minimal commit until run B has committed its own stack, then let the
      // two files diverge exactly as two real foreground processes would.
      writeFile:async(path,value,options)=>{
        if(run==="A"&&path===paths.criticalFile&&!JSON.parse(String(value)).some(record=>record.stack)) {
          firstMinimal.resolve();
          await releaseFirst.promise;
        }
        await writeFileAsync(path,value,options);
      },
      fetch:async()=>({json:async()=>[]}),
      AbortSignal:{timeout:()=>({})},
      request:async()=>({ok:true,status:200,json:async()=>({})}),
      pageProbe:async()=>({main:{value:1},animationFrame:{frames:2}}),
      procText:async()=>null,readdir:async()=>[],threadTicks:async()=>[],
      console:{log:()=>{},error:()=>{}},
    });
    const captureA=capture("A",first),captureB=capture("B",second);
    const stall={method:"Page.captureScreenshot",attempt:1,label:"seeded-accepted-scope"};
    const pendingA=captureA(stall);
    await firstMinimal.promise;
    await captureB(stall);
    const readCritical=async paths=>JSON.parse(await readFileAsync(paths.criticalFile,"utf8"));
    assert.deepEqual((await readCritical(second)).map(record=>[record.run,record.stack?.frames?.[0]?.fn]),[["B","BFrame"]],"run B has already committed its own stack");
    await assert.rejects(readFileAsync(first.criticalFile),/ENOENT/,"run A's blocked commit has not reached its own file");
    releaseFirst.resolve();
    await pendingA;
    assert.deepEqual((await readCritical(first)).map(record=>[record.run,record.stack?.frames?.[0]?.fn]),[["A","AFrame"]],"run A retains its own minimal and stack records");
    assert.deepEqual((await readCritical(second)).map(record=>[record.run,record.stack?.frames?.[0]?.fn]),[["B","BFrame"]],"run A's later commit cannot erase run B's stack");
  } finally {
    await rm(root,{recursive:true,force:true});
  }
});

test("a second run cannot replace the first run's authoritative captures", async () => {
  const root=await mkdtemp(join(tmpdir(),"cortex-capture-"));
  try {
    const first=allocateCaptureEvidence({out:root,runId:"shared"});
    const second=allocateCaptureEvidence({out:root,runId:"shared"});
    assert.notEqual(first.dir,second.dir,"runs must not share an authoritative capture directory");
    const name="seeded-history.png";
    await writeFileAsync(join(first.dir,name),Buffer.from("first-run-bytes"));
    await writeFileAsync(join(second.dir,name),Buffer.from("second-run-bytes"));
    assert.equal(await readFileAsync(join(first.dir,name),"utf8"),"first-run-bytes","the first run's bytes survive the second run");
    assert.equal(await readFileAsync(join(second.dir,name),"utf8"),"second-run-bytes");
  } finally {
    await rm(root,{recursive:true,force:true});
  }
});

test("the seeded history capture needs drawn transcript rows, not the accepted-scope card", () => {
  const feed={top:100,bottom:700,height:600}, viewport={top:0,bottom:800,height:800};
  const row=(text,top,height=40)=>({text,top,bottom:top+height,width:600,height});
  const ready=seededHistoryCapture({feed,viewport,rows:[
    row("Synthetic conversation 0 message 1196",120),row("Synthetic conversation 0 message 1197",170),
    row("Synthetic conversation 0 message 1198",220),row("Synthetic conversation 0 message 1199",270)]});
  assert.equal(ready.ready,true,"drawn rows in the upper feed make a history frame");
  assert.equal(ready.upper,4);
  assert.deepEqual(ready.texts,["Synthetic conversation 0 message 1196","Synthetic conversation 0 message 1197",
    "Synthetic conversation 0 message 1198","Synthetic conversation 0 message 1199"]);

  const clipped=seededHistoryCapture({feed,viewport,rows:[
    row("Synthetic conversation 0 message 1196",120),row("Synthetic conversation 0 message 1197",170),
    {text:"Synthetic conversation 0 message 1198",top:690,bottom:730,width:600,height:40},
    {text:"Synthetic conversation 0 message 1199",top:220,bottom:260,width:0,height:40}]});
  assert.equal(clipped.ready,false,"a row cut by the feed edge or not drawn is not in the frame");
  assert.deepEqual(clipped.texts,["Synthetic conversation 0 message 1196","Synthetic conversation 0 message 1197"]);

  const lower=seededHistoryCapture({feed,viewport,rows:[
    row("Synthetic conversation 0 message 1197",420),row("Synthetic conversation 0 message 1198",470),
    row("Synthetic conversation 0 message 1199",520)]});
  assert.equal(lower.upper,0);
  assert.equal(lower.ready,false,"rows below the feed's upper half are not a history frame");

  const covered=seededHistoryCapture({feed,viewport,rows:[
    row("Synthetic conversation 0 message 1196",120),row("Synthetic conversation 0 message 1197",170),
    row("Synthetic conversation 0 message 1198",220)],scopeCard:{top:400,bottom:700,width:600,height:300}});
  assert.equal(covered.scopeOverlap,300);
  assert.equal(covered.ready,false,"the accepted-scope card covering half the feed is not history evidence");

  const elsewhere=seededHistoryCapture({feed,viewport,rows:[
    row("Synthetic conversation 0 message 1196",120),row("Synthetic conversation 0 message 1197",170),
    row("Synthetic conversation 0 message 1198",220)],scopeCard:{top:720,bottom:900,width:600,height:180}});
  assert.equal(elsewhere.scopeOverlap,0);
  assert.equal(elsewhere.ready,true,"a card below the frame does not block a history frame");

  assert.equal(seededHistoryCapture({}).ready,false,"a missing feed is never a captured history frame");
});
