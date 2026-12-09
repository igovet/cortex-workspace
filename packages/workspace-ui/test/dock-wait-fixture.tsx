// Synthetic Workspace projection: no service or engine.
import { render } from "solid-js/web";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID, type Worker, type Message } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { projection, scriptedPort, withTask } from "./support";
import "../src/fonts.css";
import "../src/mockup-styles.css";
import "../src/workspace.css";
import "../src/layout.css";

const query = new URLSearchParams(location.search);
const state = withTask(emptyWorkspace(), "Dock fixture");
state.machines[0].connection = "connected";
state.tasks[0].status = "working";
state.tasks[0].process = "live";
state.tasks[0].executionId = "e";
const wait = query.get("wait") ?? "";
const worker = { id:"w", taskId:"t", executionId:"e", role:"general", status:"working", lane:"execution", goal:"Synthetic goal",
  now:query.get("summary"), waitsFor:null, scope:[], route:null, attempt:null, elapsedMs:null, runningSince:null, context:null, usage:null,
  activity:[], result:null, ...(wait ? { waitLabel: wait } : {}) } as Worker;
state.workers = [worker];
const session = emptySession("t");
session.plan = {revision:1, note:"", nodes:[{id:"a",title:"Synthetic step",who:"general",workerId:"w"}]};
state.sessions = [session];
if (query.has("queue")) state.messages = [{id:"q",taskId:"t",workerId:null,text:"Synthetic queued message",mode:"queue",delivery:"queued",at:1,deliveredAt:null,failure:null} as Message];
const port = scriptedPort({capabilities:{everything:true,operations:[]}});
history.replaceState(null,"",`/m/${LOCAL_MACHINE_ID}/t/t`);
render(() => <Workspace port={port.port} />, document.getElementById("root")!);
const settle = async () => { for (let i=0;i<8;i++) await new Promise(ok=>setTimeout(ok,0)); };
void settle().then(()=>{port.emit(projection("1",state));return settle()}).then(()=>{(window as unknown as { dockFixture:boolean }).dockFixture=true});
