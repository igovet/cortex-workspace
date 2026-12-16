// Run only through WEBDEV_SEED_PROFILE=latency bash scripts/web-dev.sh run --seed -- node scripts/web-dev-check.mjs
import {writeFile} from "node:fs/promises";

// Installed in the real checkout page. Observe the response without replacing any data or delaying delivery.
function installProbe() {
  const visible = e => {
    if (!e?.checkVisibility({opacityProperty:true,visibilityProperty:true})) return false;
    const r = e.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && e.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2));
  };
  const rendered = (selector,text) => [...document.querySelectorAll(selector)].some(e =>
    !e.children.length && e.textContent.trim().startsWith(text) && visible(e));
  const probe = window.latencyProbe = {visible, rendered, replies:[]};
  const pending = new Set();
  let trace;
  const fetch = window.fetch.bind(window);
  window.fetch = async (...args) => {
    if (args[0] !== "/__webdev/rpc") return fetch(...args);
    const start = performance.now();
    const sent = fetch(...args);
    const body = JSON.parse(args[1].body);
    const operation = body.operation, message = body.message ?? {};
    const target = message.payload?.target ?? message.params?.taskId ?? message.target;
    const rpc = {operation,method:message.operation ?? message.op ?? operation,start,
      task:/^webdev-draft-[0-3]$/.test(target) ? target : undefined,
      plan:message.params?.planDetail || undefined,limit:message.payload?.limit};
    pending.add(rpc);
    trace?.requests.push(rpc);
    let response;
    try {
      response = await sent;
    } catch (error) {
      pending.delete(rpc);
      rpc.failed = performance.now();
      throw error;
    }
    rpc.headers = performance.now();
    rpc.status = response.status;
    // Observe the bridge's own JSON read. A cloned body would add decoding work
    // and time a different promise from the one delivering data to the app.
    const json = response.json.bind(response);
    response.json = async () => {
      try {
        const reply = await json();
        rpc.reply = performance.now();
        const {result,error} = reply;
        if (operation === "tasks.create" || operation === "executions.prompt") {
          probe.replies.push({operation, time:rpc.reply,
            recorded:operation==="tasks.create" && result?.requestId===message.requestId &&
              result?.outcome==="recorded" && !!result.target && message.payload.draftTitle==="Fifth latency draft",
            refused:error==="web_dev_operation_refused"});
        }
        return reply;
      } finally { pending.delete(rpc); }
    };
    return response;
  };
  probe.snapshot = () => {
    const {requests,...times} = trace;
    const relative = time => time == null ? null : time - probe.start;
    const network = requests.map(({start,headers,reply,failed,...info})=>({
      ...info,startMs:relative(start),headersMs:relative(headers),replyMs:relative(reply),
      ...(failed == null ? {} : {failedMs:relative(failed)})
    }));
    trace = undefined;
    return {...times,network};
  };
  probe.arm = (element,ready,dom) => {
    if (!element || !visible(element) || element.disabled || element.getAttribute("aria-disabled")==="true")
      return null;
    const r = element.getBoundingClientRect();
    if (ready) {
      if (ready()) throw Error("Stale content before click");
      probe.start = probe.elapsed = null;
      element.addEventListener("pointerdown",event=>{
        probe.start = event.timeStamp;
        const elapsed = () => performance.now()-event.timeStamp;
        const timed = trace = {handlerMs:elapsed(),requests:[...pending],frames:0};
        // A text-selection handler may consume the browser click in document
        // capture and activate the anchor later. Retain both timestamps.
        window.addEventListener("click",()=>{timed.inputClickMs=elapsed();},{once:true,capture:true});
        element.addEventListener("click",e=>{
          timed.clickMs=elapsed();
          timed.clickTrusted=e.isTrusted;
        },{once:true,capture:true});
        // Check the matching text without forcing layout. Paint readiness below
        // additionally requires the row to be in view and unobscured.
        const observer = new MutationObserver(()=>{
          if (dom()) {
            timed.domMs = elapsed();
            observer.disconnect();
          }
        });
        if (dom) observer.observe(document.body,{subtree:true,childList:true,characterData:true});
        let previous = false;
        // Two consecutive animation frames with the target visible give the browser
        // a paint opportunity. This does not claim a hardware presentation timestamp.
        requestAnimationFrame(function check() {
          timed.frames++;
          timed.firstFrameMs ??= elapsed();
          const shown = ready();
          if (shown) timed.firstVisibleMs ??= elapsed();
          if (shown && previous) {
            probe.elapsed = elapsed();
            observer.disconnect();
          } else if (elapsed() < 10000) {
            previous = shown;
            requestAnimationFrame(check);
          } else observer.disconnect();
        });
      },{once:true,capture:true});
    }
    return {x:r.x+r.width/2,y:r.y+r.height/2};
  };
}

export async function measureLatency({evaluate,until,seeded,capturePath,input,facts}) {
  const report = {projectId:seeded.projectId, load:"4 held synthetic tasks, 16 worker nodes, no engines",
    sendConfirmation:"not_applicable: no-paid bridge refuses delivery", samples:[]};
  const path = capturePath("latency.json");
  const click = async (target,ready,label,dom) => {
    const point = await evaluate(`latencyProbe.arm(${target},${ready ? "()=>("+ready+")" : "null"},${dom ? "()=>("+dom+")" : "null"})`);
    if (!point) throw Error("Unavailable pointer target: "+target);
    for (const type of ["mousePressed","mouseReleased"])
      await input("Input.dispatchMouseEvent",{type,button:"left",clickCount:1,...point});
    if (!ready) return;
    await until("Number.isFinite(latencyProbe.elapsed)","No visible frame for "+label,110);
    return evaluate("latencyProbe.elapsed");
  };
  const type = async (selector,text) => {
    await click(`document.querySelector(${JSON.stringify(selector)})`);
    await input("Input.insertText",{text});
  };
  const message = "Synthetic send latency observation";
  const title = `document.querySelector('[aria-label="Task title (optional)"]')`;
  try {
    const workers = (await (await facts()).json()).result?.result?.workers;
    if (!Array.isArray(workers) || workers.length!==16 || workers.some(w=>!/^worker-node-[0-3]-[0-3]$/.test(w.id)
        || w.taskId!=="webdev-draft-"+w.id.split("-")[2]) || new Set(workers.map(w=>w.id)).size!==16)
      throw Error("Expected four workers per seeded task");
    report.workerStates = workers.map(({id,status})=>({id,status}));
    await evaluate(`(${installProbe})()`);
    for (let i=0;i<20;i++) {
      const n = i%4;
      const row = {task:n};
      report.samples.push(row);
      const target = `[...document.querySelectorAll("a,button")].find(e=>e.textContent.includes("Synthetic history ${n}") && latencyProbe.visible(e))`;
      await until(`!!(${target})`,"Task link missing: "+n);
      row.chatMs = await click(target,
        `latencyProbe.rendered(".task-conversation .timeline *","Synthetic conversation ${n} message ")`,"chat "+n,
        `document.querySelector(".task-conversation .timeline")?.textContent.includes("Synthetic conversation ${n} message ")`);
      row.chat = await evaluate("latencyProbe.snapshot()");
      const plan = 'document.querySelector(".ws-plan-fab")';
      await until(`latencyProbe.visible(${plan})`,"Plan button missing: "+n);
      row.planMs = await click(plan,
        `latencyProbe.rendered(".ws-plan-pop:popover-open .ws-plan-pop-title","Measure task ${n} step ")`,"plan "+n,
        `document.querySelector(".ws-plan-pop:popover-open")?.textContent.includes("Measure task ${n} step ")`);
      row.plan = await evaluate("latencyProbe.snapshot()");
      await click(plan);
      await until('!document.querySelector(".ws-plan-pop:popover-open")',"Task plan did not close");
      console.log("Latency sample",JSON.stringify(row));
    }
    const p95 = key => report.samples.map(row=>row[key]).sort((a,b)=>a-b)[Math.ceil(report.samples.length*0.95)-1];
    report.p95Ms = {chat:p95("chatMs"),plan:p95("planMs")};
    try {
      await type('[aria-label="Task composer"] textarea',message);
      const send = `document.querySelector('[aria-label="Task composer"] .mc-send[aria-label^="Send"]')`;
      await until(`latencyProbe.visible(${send})`,"Send control missing");
      report.sendFeedbackMs = await click(send,
        `latencyProbe.rendered(".task-conversation .timeline *","${message}")`,"local send row");
      report.send = await evaluate("latencyProbe.snapshot()");
      await until("latencyProbe.replies.some(r=>r.refused && r.operation==='executions.prompt')","Missing no-paid refusal");
      report.sendRefusalMs = await evaluate("latencyProbe.replies.find(r=>r.refused && r.operation==='executions.prompt').time-latencyProbe.start");
    } catch (error) {
      // Keep the independent draft measurement, then fail the regression.
      report.sendError = error.message;
    }
    report.newFormMs = await click('document.querySelector("a.sb-newtask")',`latencyProbe.visible(${title})`,"new task",title);
    report.newForm = await evaluate("latencyProbe.snapshot()");
    await type("textarea","Synthetic fifth task for latency measurement");
    await type('[aria-label="Task title (optional)"]',"Fifth latency draft");
    const saved = `!${title} && document.body.innerText.includes("Fifth latency draft")`;
    report.saveFeedbackMs = await click(`document.querySelector('[aria-label="Save draft"]')`,
      `(${title}?.disabled && latencyProbe.visible(${title})) || (${saved})`,"save feedback");
    await until("latencyProbe.replies.some(r=>r.recorded)","Missing tasks.create receipt");
    report.save = await evaluate("latencyProbe.snapshot()");
    report.saveConfirmationMs = await evaluate("latencyProbe.replies.find(r=>r.recorded).time-latencyProbe.start");
    await until(saved,"Fifth draft missing from project");
    if (report.sendError) throw Error(report.sendError);
    if (report.p95Ms.chat>300 || report.p95Ms.plan>300 || report.saveFeedbackMs>100 || report.sendFeedbackMs>100)
      throw Error("Latency budget exceeded");
    report.status = "synthetic regression passed";
  } catch (error) {
    report.status = "failed";
    report.error = error.message;
    throw error;
  } finally {
    await writeFile(path,JSON.stringify(report,null,2),{flag:"wx",mode:0o600});
    console.log("Synthetic latency report",path,report);
  }
}
