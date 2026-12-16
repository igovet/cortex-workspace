// Private, synthetic fixture. The store is modified only while its service is stopped.
import {createConnection} from "node:net";
import {readdir, realpath, readFile, writeFile, lstat, stat, mkdir} from "node:fs/promises";
import {resolve, join, relative, isAbsolute, dirname, basename} from "node:path";
import {DatabaseSync} from "node:sqlite";
import {spawnSync} from "node:child_process";
import {writeFileSync, rmSync} from "node:fs";
import {setTimeout as delay} from "node:timers/promises";

const scratch = await realpath(process.env.WEBDEV_SCRATCH || "");
const root = await realpath(resolve(scratch, "projects/example"));
// The run's scratch is made by scripts/web-dev.sh (outside_git_scratch): a `wd.` directory
// outside every checkout, never the system /tmp or /var/tmp.
if (!/^wd\.[A-Za-z0-9]{8}$/.test(basename(scratch)) || /^\/(var\/)?tmp(\/|$)/.test(scratch)
    || !root.startsWith(scratch + "/"))
  throw Error("A private web-dev run is required");
const seedFile = resolve(scratch, "seed.json");
const profile = process.env.WEBDEV_SEED_PROFILE || "default";
if (!["default", "slice", "latency"].includes(profile)) throw Error("Unknown web-dev seed profile");
const taskCount = profile === "default" ? 3 : 4;
const quote = s => "'" + s.replaceAll("'", "''") + "'";
function rpc(method, params) {
  return new Promise((ok, fail) => {
    const socket = createConnection(process.env.WEBDEV_SOCKET);
    let data = Buffer.alloc(0);
    const timer = setTimeout(() => {socket.destroy(); fail(Error("seed RPC timeout for " + method));}, 30000);
    socket.on("error", e => {clearTimeout(timer); fail(e)});
    socket.on("connect", () => {
      const body = Buffer.from(JSON.stringify({jsonrpc:"2.0",id:"seed",method,params}));
      const h = Buffer.alloc(4); h.writeUInt32BE(body.length); socket.write(Buffer.concat([h,body]));
    });
    socket.on("data", chunk => {
      data = Buffer.concat([data,chunk]);
      if (data.length < 4 || data.length < data.readUInt32BE(0)+4) return;
      clearTimeout(timer); socket.destroy();
      const reply = JSON.parse(data.subarray(4,4+data.readUInt32BE(0)));
      if (reply.error) fail(Error("seed RPC refused: "+reply.error.message)); else ok(reply.result);
    });
  });
}
if (process.argv[2] === "register") {
  await mkdir(resolve(root,"src"),{mode:0o700});
  await writeFile(resolve(root,"src/synthetic-settings.rs"),"pub const WEBDEV_WAIT_FIXTURE: bool = true;\n",{mode:0o600});
  const project = await rpc("projects.register",{root,displayName:"Web development"});
  await rpc("projects.activate",{projectId:project.projectId});
  let ready = false;
  for (let i=0;i<300;i++) {
    if ((await rpc("projects.status",{projectId:project.projectId})).ready) {ready=true;break;}
    await delay(100);
  }
  if (!ready) throw Error("Fixture project did not activate");
  await writeFile(seedFile,JSON.stringify({projectId:project.projectId}),{mode:0o600});
} else if (process.argv[2] === "observe") {
  const {projectId} = JSON.parse(await readFile(seedFile,"utf8"));
  try {
    await rpc("projects.activate",{projectId});
  } catch (error) {
    // The restarted service may already be restoring this same registered project.
    if (error.message !== "seed RPC refused: project_activation_running") throw error;
  }
  for (let i=0;i<300;i++) {
    if ((await rpc("projects.status",{projectId})).ready) break;
    if (i===299) throw Error("Seeded project did not activate");
    await delay(100);
  }
  const facts = await rpc("machine.call",{op:"product.facts",projectId,params:{taskIds:["webdev-draft-0"]}});
  const digest = facts?.result?.product?.tasks?.["webdev-draft-0"]?.workspaceDigest;
  if (typeof digest !== "string" || !/^[a-f0-9]{64}$/.test(digest)) throw Error("Seeded project digest unavailable");
  await writeFile(resolve(scratch,"slice-digest"),digest,{mode:0o600});
} else if (["store","finalize"].includes(process.argv[2])) {
  const {projectId} = JSON.parse(await readFile(seedFile,"utf8"));
  try { await lstat(process.env.WEBDEV_SOCKET); throw Error("Stop the fixture service before seeding"); }
  catch (error) { if (error.code !== "ENOENT") throw error; }
  // Only enumerate the private state tree, without following symlinks.
  async function databases(dir) {
    const found=[];
    for (const entry of await readdir(dir,{withFileTypes:true})) {
      const path=join(dir,entry.name);
      if (entry.isDirectory()) found.push(...await databases(path));
      else if (entry.isFile() && entry.name==="cortex.sqlite3") found.push(path);
    }
    return found;
  }
  const candidates=await databases(resolve(scratch,"state"));
  if (candidates.length!==1) throw Error("Expected exactly one private project store");
  const metadata=await lstat(candidates[0]);
  if (!metadata.isFile() || metadata.nlink!==1) throw Error("Unsafe fixture database");
  const db=await realpath(candidates[0]);
  const rel=relative(scratch,db);
  if (rel.startsWith("..") || isAbsolute(rel)) throw Error("Store escaped private run");
  // Format 14 serves history through views over a private index that plain SQLite cannot open:
  // read compact tables here, write through the Core store (cortex-xtask webdev-sql).
  const probe = new DatabaseSync(db,{readOnly:true});
  const format14 = probe.prepare("PRAGMA user_version;").get().user_version === 14;
  probe.close();
  const database = new DatabaseSync(db,{readOnly:format14});
  function coreWrite(sql, count="") {
    database.close();
    const file = resolve(scratch, "seed-batch.sql");
    writeFileSync(file, sql, {mode:0o600});
    try {
      const done = spawnSync(process.env.WEBDEV_XTASK || "", ["webdev-sql", resolve(scratch,"state/cortex-workspace-dev/state"), root, file, ...(count ? [count] : [])], {encoding:"utf8"});
      if (done.status !== 0) throw Error("Fixture write failed: " + done.stderr.trim().split("\n").slice(-3).join(" "));
      return done.stdout.trim();
    } finally { rmSync(file, {force:true}); }
  }
  function sqlite(sql) {
    if (/^(SELECT|PRAGMA (?:user_version|application_id))/i.test(sql)) {
      const row = database.prepare(sql).get();
      return row ? String(Object.values(row)[0]) : "";
    }
    database.exec(sql);
    return "";
  }
  if (sqlite("PRAGMA application_id;")!=="1129467218" || !["12","14"].includes(sqlite("PRAGMA user_version;")))
    throw Error("Unexpected fixture store format");
  const binding=JSON.parse(sqlite("SELECT binding_json FROM store_location WHERE singleton=1;"));
  const rootStat=await stat(root);
  if(binding.project_root!==root || binding.directory!==dirname(db) || binding.channel!==".cortex-dev" ||
     !Array.isArray(binding.root_identity) || binding.root_identity[0]!==rootStat.dev ||
     binding.root_identity[1]!==rootStat.ino || !binding.store_id)
    throw Error("Fixture store binding mismatch");
  if (sqlite("SELECT project_root FROM workspace_projects WHERE project_id="+quote(projectId)+";")!==root)
    throw Error("Fixture store project mismatch");
  const at="2026-01-01T00:00:00Z";
  if (process.argv[2] === "finalize") {
    if (profile !== "slice") throw Error("Slice profile required");
    const digest = await readFile(resolve(scratch,"slice-digest"),"utf8");
    if (!/^[a-f0-9]{64}$/.test(digest)) throw Error("Invalid observed digest");
    const receipt = {receipt:{revision:1,argv:["synthetic-fixture"],revision_digest:digest,observation:{complete:false,exit_code:null,failure:"native_verification_sandbox_unavailable"},tool_call_ref:"synthetic-fixture"}};
    const receiptSql = `INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES ('webdev-runtime-0','NATIVE_COMMAND_FINISHED','webdev',${quote(JSON.stringify(receipt))},${quote(at)});`;
    const lastEvent = "SELECT max(id) FROM runtime_events WHERE task_id='webdev-runtime-0'";
    let version;
    if (format14) version = coreWrite(receiptSql, lastEvent);
    else { sqlite(receiptSql); version = sqlite(lastEvent + ";"); database.close(); }
    const productFile=resolve(scratch,"state/cortex-workspace-dev/product",`${projectId}.json`);
    const product=JSON.parse(await readFile(productFile,"utf8"));
    const done=product.tasks["webdev-draft-0"];
    done.acceptance.version=version;
    done.acceptance.digest=digest;
    // The synthetic command is explicitly not run, not a passing receipt.
    done.acceptance.open.not_run=1;
    done.integration.digest=digest;
    await writeFile(productFile,JSON.stringify(product),{mode:0o600});
    process.exit(0);
  }
  const sql=["PRAGMA foreign_keys=ON; BEGIN IMMEDIATE;"];
  for(let n=0;n<taskCount;n++) {
    const task="webdev-runtime-"+n, draft="webdev-draft-"+n, session="webdev-session-"+n, execution="webdev-execution-"+n;
    sql.push(`INSERT INTO tasks VALUES (${quote(task)},${quote(root)},${quote(at)});
INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at) VALUES (${quote(task)},'COMPLETED',1,'Synthetic history fixture',${quote(at)},${quote(at)});
INSERT INTO task_owners VALUES (${quote(task)},'webdev',1,${quote(at)});
INSERT INTO acp_host_sessions VALUES (${quote(session)},${quote(root)},${quote(task)},'{}','{}','[]',${quote(at)},${quote(at)});
INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at) VALUES (${quote(draft)},${quote(projectId)},${quote("Synthetic history "+n)},${quote(execution)},${quote(at)});
INSERT INTO workspace_executions VALUES (${quote(execution)},${quote(draft)},${quote(task)},${quote(session)},1,1,${quote(at)});
WITH RECURSIVE c(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM c WHERE i<1199)
INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
SELECT ${quote(session)},i,CASE WHEN i%2=0 THEN 'user_message' ELSE 'agent_message' END,
'Synthetic conversation ${n} message '||i,${quote(at)} FROM c;`);
    if (profile === "latency") {
      const tasks = [0,1,2,3].map(i => ({
        id:`node-${n}-${i}`, role:"worker-general", objective:`Measure task ${n} step ${i}`,
        dependencies:[], scope:[], stage:"execution"
      }));
      sql.push(`UPDATE runtime_tasks SET state='EXECUTING',plan_json=${quote(JSON.stringify({tasks}))} WHERE task_id=${quote(task)};`);
      for (const step of tasks) {
        const worker = "worker-" + step.id;
        sql.push(`INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
VALUES (${quote(task)},1,${quote(step.id)},'worker-general',${quote(step.objective)},'[]','[]','execution','running',${quote(worker)});
INSERT INTO delegation_provisioning(idempotency_key,task_id,role_id,step,status,attempt_id,owner_epoch,created_at,updated_at)
VALUES (${quote(worker)},${quote(task)},'worker-general','ready','ready',${quote("attempt-"+step.id)},1,${quote(at)},${quote(at)});`);
      }
    } else if(n===0) sql.push(`INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
VALUES (${quote(task)},1,'worker','worker-general','Synthetic worker','[]','[]','execution','completed','webdev-worker');
INSERT INTO delegation_provisioning(idempotency_key,task_id,role_id,step,status,attempt_id,owner_epoch,created_at,updated_at)
VALUES ('webdev-worker',${quote(task)},'worker-general','ready','completed','webdev-attempt',1,${quote(at)},${quote(at)});
INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
VALUES (${quote(task)},'NATIVE_GUIDANCE_QUEUED','webdev',${quote(JSON.stringify({request:"webdev-guidance",worker:"webdev-worker",text:"Synthetic queued worker guidance"}))},${quote(at)});`);
  }
  if (profile !== "latency") {
  // WEBDEV_SEED_WORKERS=N adds N more completed worker nodes to the first task, to measure long worker lists.
  const extraWorkers = Math.min(Math.max(Number.parseInt(process.env.WEBDEV_SEED_WORKERS || "0", 10) || 0, 0), 500);
  for (let i = 0; i < extraWorkers; i++) {
    const node = "bulk-node-" + i, ref = "bulk-worker-" + i;
    sql.push(`INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
VALUES ('webdev-runtime-0',1,${quote(node)},'worker-general',${quote("Synthetic bulk worker " + i + " " + "work ".repeat(30))},'[]','[]','execution','completed',${quote(ref)});
INSERT INTO delegation_provisioning(idempotency_key,task_id,role_id,step,status,attempt_id,owner_epoch,created_at,updated_at)
VALUES (${quote(ref)},'webdev-runtime-0','worker-general','ready','completed',${quote("bulk-attempt-" + i)},1,${quote(at)},${quote(at)});`);
  }
  const goal = "Synthetic original request: measure speed and memory on iOS and Android devices.";
  const summary = "Synthetic build 47 confirmed on one iPhone; wider device measurements remain unrun.";
  const plan = {outcomes:[{id:"phone",statement:"Confirm build 47 on iPhone."},{id:"ios",statement:"Measure iOS devices with at least 6 GB memory."}]};
  const submission = {text:summary,revision:1,outcomes:[{id:"phone",status:"done",evidence:"Owner confirmed iPhone 11 Pro Max."}],not_verified:[
    {item:"Android speed and memory measurements",blocker:"Android device unavailable."},
    {item:"iOS speed and memory measurements",blocker:"Other iOS devices unavailable."}
  ]};
  sql.push(`UPDATE workspace_tasks SET description=${quote(goal)} WHERE task_id='webdev-draft-0';
UPDATE runtime_tasks SET goal=${quote(goal)}, plan_json=${quote(JSON.stringify(plan))}, synthesis=${quote(summary)} WHERE task_id='webdev-runtime-0';
INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
VALUES ('webdev-runtime-0','SYNTHESIS_SUBMITTED','webdev',${quote(JSON.stringify(submission))},${quote(at)});`);
  const longFuture = "Prepare the independently verified synthetic output and preserve its evidence for the next step. ".repeat(12);
  const waitPlan={tasks:[{id:"webdev-private-wait-node",role:"worker-general",objective:"Update synthetic shared settings",dependencies:[],scope:["src/synthetic-settings.rs"],stage:"execution"},
    {id:"webdev-long-future-a",role:"worker-general",objective:longFuture+"First",dependencies:["webdev-private-wait-node"],scope:["src/future-a.rs"],stage:"execution"},
    {id:"webdev-long-future-b",role:"worker-general",objective:longFuture+"Second",dependencies:["webdev-long-future-a"],scope:["src/future-b.rs"],stage:"execution"}]};
  sql.push(`UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='webdev-runtime-1';
UPDATE runtime_tasks SET state='EXECUTING',plan_json=${quote(JSON.stringify(waitPlan))} WHERE task_id='webdev-runtime-2';
INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
VALUES ('webdev-runtime-2',1,'webdev-private-wait-node','worker-general','Update synthetic shared settings','[]','["src/synthetic-settings.rs"]','execution','pending');
INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status) VALUES
 ('webdev-runtime-2',1,'webdev-long-future-a','worker-general',${quote(longFuture+'First')},'["webdev-private-wait-node"]','["src/future-a.rs"]','execution','pending'),
 ('webdev-runtime-2',1,'webdev-long-future-b','worker-general',${quote(longFuture+'Second')},'["webdev-long-future-a"]','["src/future-b.rs"]','execution','pending');
INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
VALUES ('webdev-runtime-2','NATIVE_WRITE_CONFLICT_WAITING','webdev',${quote(JSON.stringify({node:"webdev-private-wait-node",holder_task:"webdev-runtime-1",paths:["src/synthetic-settings.rs"]}))},${quote(at)});`);
  if (profile === "slice") {
    const question = {question_id:"webdev-question",question:"Which option should the worker use?",options:["Continue", "Revise"]};
    sql.push(`UPDATE runtime_tasks SET state='WAITING_USER' WHERE task_id='webdev-runtime-1';
UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='webdev-runtime-3';
INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
VALUES ('webdev-runtime-1',1,'slice-worker','worker-general','Inspect the specimen and prepare options','[]','[]','execution','completed','slice-worker');
INSERT INTO delegation_provisioning(idempotency_key,task_id,role_id,step,status,attempt_id,owner_epoch,created_at,updated_at)
VALUES ('slice-worker','webdev-runtime-1','worker-general','ready','completed','slice-attempt',1,${quote(at)},${quote(at)});
INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
VALUES ('webdev-question','webdev-runtime-1','slice-question',${quote(question.question)},${quote(JSON.stringify(question.options))},'open',${quote(at)});
INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
VALUES ('webdev-runtime-1','USER_QUESTION_REQUESTED','webdev',${quote(JSON.stringify({question_id:question.question_id,questions:[question],resume_state:'EXECUTING'}))},${quote(at)});`);
  }
  }
  sql.push("COMMIT;");
  const countQuery = "SELECT count(*) FROM host_transcript WHERE session_id LIKE 'webdev-session-%'";
  let historyRows;
  if (format14) {
    // The Core transaction replaces the BEGIN/COMMIT and the foreign-key pragma of the format-12 batch.
    historyRows = coreWrite(sql.slice(1, -1).join("\n"), countQuery);
  } else {
    sqlite(sql.join("\n"));
    historyRows = sqlite(countQuery + ";");
    database.close();
  }
  if (historyRows !== String(taskCount*1200))
    throw Error("Fixture history count mismatch");
  // Product state represents the already accepted decision; the runtime store above
  // supplies the result and its structured disclosures through the real service.
  const productDir=resolve(scratch,"state/cortex-workspace-dev/product");
  await mkdir(productDir,{recursive:true,mode:0o700});
  const productFile=join(productDir,`${projectId}.json`);
  const product=await readFile(productFile,"utf8").then(JSON.parse,()=>({tasks:{},sprints:[],messages:[],comments:{},drafts:{}}));
  product.tasks ??= {};
  // A restored-task hold fences startup drivers. These are synthetic read-only
  // presentation fixtures: no native engine may be resumed by service recovery.
  if (profile === "latency") {
    for (let i=0;i<taskCount;i++)
      product.tasks["webdev-draft-"+i]={archiveHold:"stopped",title:"Synthetic history "+i,titleState:"user"};
    await writeFile(productFile,JSON.stringify(product),{mode:0o600});
    await writeFile(seedFile,JSON.stringify({projectId,profile}),{mode:0o600});
    console.log("Seeded four held tasks, 4800 transcript rows and 16 synthetic worker nodes. No engines.");
    process.exit(0);
  }
  product.tasks["webdev-draft-1"]={archiveHold:"stopped"};
  product.tasks["webdev-draft-2"]={archiveHold:"stopped"};
  product.tasks["webdev-draft-0"]={title:"Synthetic history 0",titleState:"user",status:"done",acceptance:{version:"1",digest:"synthetic-accepted",automatic:true,open:{failed:0,not_run:0,unverified:0}},integration:{method:"squash",targetBranch:"main",digest:"synthetic-accepted",automatic:true},work:"merged"};
  if (profile === "slice") {
    // Keep the execution-scoped product record self-consistent when the service
    // cannot derive review identity from this synthetic, non-running execution.
    const done = product.tasks["webdev-draft-0"];
    done.executionId = "webdev-execution-0";
    // Runtime checks project the result record; finalize binds it to the observed folder.
  }
  await writeFile(productFile,JSON.stringify(product),{mode:0o600});
  if (profile === "slice") {
    // Use the shipped portable preference in the disposable config, without probing an engine.
    const preset=JSON.parse(await readFile(new URL("../policy/model-settings-default.json",import.meta.url),"utf8"));
    const configDir=resolve(scratch,"config/cortex-workspace-dev/cortex");
    await mkdir(configDir,{recursive:true,mode:0o700});
    await writeFile(join(configDir,"defaults.json"),JSON.stringify({defaults:{coordinator:preset.coordinator,language:preset.language}}),{mode:0o600});
    await writeFile(join(configDir,"routing.json"),JSON.stringify(preset.routing),{mode:0o600});
    const identity = {profile, projectId, question:{taskId:"webdev-draft-1",runtimeTaskId:"webdev-runtime-1",title:"Synthetic history 1",questionId:"webdev-question"}, working:{taskId:"webdev-draft-2",title:"Synthetic history 2"}, review:{taskId:"webdev-draft-3",title:"Synthetic history 3"}, done:{taskId:"webdev-draft-0",title:"Synthetic history 0"}};
    const identityFile=resolve(scratch,"slice-specimen.json");
    await writeFile(identityFile,JSON.stringify(identity,null,2),{mode:0o600});
    console.log("Slice specimen:",identityFile);
  } else console.log("Seeded three synthetic tasks, 3600 transcript rows, and one worker node.");
} else throw Error("Expected register or store");
