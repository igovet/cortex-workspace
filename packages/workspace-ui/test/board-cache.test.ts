import { describe, expect, it, vi } from "vitest";
import { createRoot } from "solid-js";
import { createRealPort } from "../src/port/real";
import { createWorkspaceStore } from "../src/store";
import { buildIndex } from "../src/selectors";
import { readBoards, writeBoard, writeBoards, type CachedBoard } from "../src/port/board-cache";
import { capabilitiesWire, scriptedTransport, wireTask } from "./support";
const project = {projectId:"p",name:"Saved project",repository:"/p",openBranch:"main",defaultBranch:"main",activated:true};
const items = Array.from({length:31},(_,i)=>wireTask({taskId:"task-"+i}));
const saved: CachedBoard = {project,items,product:{tasks:{},sprints:[{
  id:"sprint",projectId:"p",description:"Saved sprint",runMode:"automatic",planning:"created",
  targetBranch:null,conversation:[],plan:null,materializedVersion:1,taskIds:items.map(t=>t.taskId),queueState:"running",pauseReason:null,
}]}};
it.each(["manual", "hybrid", "automatic"] as const)("round-trips %s without relabeling a newly cached board", mode => {
  const storage = memory();
  writeBoards(storage, "owner", [{ ...saved, product: { ...saved.product, sprints: [{ ...saved.product.sprints[0], runMode: mode }] } }]);
  expect(readBoards(storage, "owner")[0].product.sprints[0].runMode).toBe(mode);
});

it("shows an unversioned cached Automatic sprint as Hybrid and rejects malformed modes", () => {
  const storage = memory();
  storage.setItem(legacyKey, JSON.stringify({ actor: "owner", boards: [saved] }));
  expect(readBoards(storage, "owner")[0].product.sprints[0].runMode).toBe("hybrid");
  const bad = { ...saved, product: { ...saved.product, sprints: [{ ...saved.product.sprints[0], runMode: ["hybrid"] }] } };
  storage.setItem(legacyKey, JSON.stringify({ actor: "owner", boards: [bad] }));
  expect(readBoards(storage, "owner")).toEqual([]);
});

it("round-trips an Automatic hold, native continuation and an already-landed finish without caching results", () => {
  const storage = memory(), board = structuredClone(saved), first = items[0].taskId, second = items[1].taskId;
  const hold = { kind:"continuation" as const, taskId:first, code:"outcome_unknown", reason:"Commit not confirmed", needsOwner:false };
  board.product.sprints[0] = {...board.product.sprints[0], automaticQueue:hold, queueState:"paused", pauseReason:hold.reason};
  board.items[0].automaticContinuation = {policy:"automatic_continuation",continuationCount:2,lastContinuationReason:null,
    pause:{eventId:"evt",kind:"outcome_unknown",reason:hold.reason}};
  board.product.tasks[second] = { status:"done", acceptance:{automatic:true,version:1,digest:"d"},
    integration:{method:"commit",targetBranch:"dev",digest:"d",automatic:true,committed:false} };
  writeBoards(storage,"owner",[board]);
  const cached = readBoards(storage,"owner")[0];
  expect(cached.product.sprints[0].automaticQueue).toEqual(hold);
  expect(cached.items[0].automaticContinuation).toEqual(board.items[0].automaticContinuation);
  expect(cached.product.tasks[second]).toEqual({status:"done",integration:board.product.tasks[second].integration});
  board.product.sprints[0].automaticQueue = {...hold, needsOwner:true};
  writeBoards(storage,"owner",[board]);
  expect(readBoards(storage,"owner")[0].product.sprints[0].automaticQueue).toEqual({...hold, needsOwner:true});
  board.product.sprints[0].automaticQueue = {...hold, code:"external_blocker", needsOwner:true};
  const legacy = memory();
  legacy.setItem(legacyKey, JSON.stringify({actor:"owner",sprintRunModeVersion:1,boards:[board]}));
  expect(readBoards(legacy,"owner")).toEqual([]);
});

const legacyKey = "cw.confirmed-board.v1";
const memory = () => {
  const values = new Map<string, string>();
  return {getItem:(key: string) => values.get(key) ?? null,
    setItem:(key: string, value: string) => {values.set(key, value);},
    removeItem:(key: string) => {values.delete(key);}};
};

it("keeps the previous status of archived tasks and restored holds in the cold board", () => {
  const storage = memory(), board = structuredClone(saved);
  board.product.tasks[items[0].taskId] = { archive:{at:40, previousStatus:"draft"} };
  board.product.tasks[items[1].taskId] = { archive:{at:40, previousStatus:"done", retentionAt:30} };
  board.product.tasks[items[2].taskId] = { archive:{at:40, previousStatus:"done", retentionAt:null} };
  board.product.tasks[items[3].taskId] = { archive:{at:40, previousStatus:"stopping", unfinished:true, stopUnconfirmed:true} };
  board.product.tasks[items[4].taskId] = { archiveHold:"unconfirmed" };
  writeBoards(storage,"owner",[board]);
  expect(readBoards(storage,"owner")[0].product.tasks).toEqual(board.product.tasks);
});

describe("confirmed board cache",()=>{
  it("paints 31 real saved tasks synchronously before a cold service read without granting actions",()=>{
    const storage=memory();writeBoards(storage,"owner",[saved]);
    const s=scriptedTransport({"service.capabilities":()=>new Promise(()=>{})});
    const p=createRealPort({transport:s.transport,registry:true,actorId:"owner",boardStorage:storage});
    let dispose!:()=>void;
    const store=createRoot(d=>{dispose=d;return createWorkspaceStore(p);});
    try {
      expect(store.ready()).toBe(true);
      expect(store.state().tasks).toHaveLength(31);
      expect(store.state().sprints[0]?.queueState).toBe("running");
      expect(store.state().projects[0]?.issue).toBeNull();
      expect(store.can("tasks.start")).toBe(false);
      expect(store.connection().state).toBe("connecting");
    } finally {dispose();}
  });
  it("keeps both old linked and newly classified planners out of the cold board", () => {
    const storage = memory(), board = structuredClone(saved);
    const [legacy, classified] = ["legacy-planner", "classified-planner"];
    board.items.push(wireTask({ taskId: legacy }), wireTask({ taskId: classified, planningSprintId: "sprint" }));
    board.product.sprints[0] = {
      ...board.product.sprints[0], planningTaskId: legacy,
      conversation: [{ kind: "note", text: "Do not cache this note." }],
    };
    writeBoards(storage, "owner", [board]);
    const cached = readBoards(storage, "owner")[0];
    expect(cached.product.sprints[0].planningTaskId).toBe(legacy);
    expect(cached.product.sprints[0].conversation).toEqual([]);
    expect(cached.items.at(-1)?.planningSprintId).toBe("sprint");

    const s = scriptedTransport({ "service.capabilities": () => new Promise(() => {}) });
    const p = createRealPort({ transport: s.transport, registry: true, actorId: "owner", boardStorage: storage });
    createRoot(dispose => {
      try {
        const store = createWorkspaceStore(p);
        const index = buildIndex(store.state(), Date.now());
        expect(index.byId.has(legacy)).toBe(true);
        expect(index.byId.has(classified)).toBe(true);
        expect(index.views.map(v => v.id)).toEqual(items.map(item => item.taskId));
      } finally { dispose(); }
    });
  });

  it("does not revive a retired legacy planner on the cold board",()=>{
    const storage=memory(), board=structuredClone(saved), id=items[0].taskId;
    board.product.sprints[0].taskIds = board.product.sprints[0].taskIds.filter(task => task !== id);
    board.product.tasks[id] = {retiredPlanner:true,status:"done",closedAs:"cancel"};
    writeBoards(storage,"owner",[board]);
    expect(readBoards(storage,"owner")[0].product.tasks[id]).toEqual({retiredPlanner:true});
    const s=scriptedTransport({"service.capabilities":()=>new Promise(()=>{})});
    const p=createRealPort({transport:s.transport,registry:true,actorId:"owner",boardStorage:storage});
    let dispose!:()=>void;
    const store=createRoot(d=>{dispose=d;return createWorkspaceStore(p);});
    try {
      const index=buildIndex(store.state(),Date.now());
      expect(index.byId.has(id)).toBe(true);
      expect(index.views.map(v=>v.id)).not.toContain(id);
      expect(index.summaries.get("p")?.views).toHaveLength(30);
    } finally {dispose();}
  });
  it("retains the last complete board through bounded failed refreshes and only then reports a real failure",async()=>{
    const storage=memory();writeBoards(storage,"owner",[saved]);
    const s=scriptedTransport({
      "service.capabilities":()=>({methods:["native.query","native.board"],machine:true}),
      "projects.list":()=>[{projectId:"p",displayName:"Saved project",canonicalRoot:"/p",activation:{}}],
      "capabilities.get":()=>capabilitiesWire(["capabilities.get","project.snapshot"]),
      "native.board":()=>{throw Error("storage_format_unsupported");},
      "machine.call":()=>({ok:true,result:saved.product}),
    });
    const p=createRealPort({transport:s.transport,registry:true,actorId:"owner",boardStorage:storage});
    let dispose!:()=>void;
    const store=createRoot(d=>{dispose=d;return createWorkspaceStore(p);});
    try {
      await vi.waitFor(()=>expect(store.connection().state).toBe("connected"));
      expect(store.state().projects[0]?.issue).toBeNull();
      await store.reload();
      expect(store.state().projects[0]?.issue).toBeNull();
      await store.reload();
      expect(store.state().projects[0]?.issue).toContain("could not be read");
      expect(store.state().tasks).toHaveLength(31);
      expect(store.state().sprints[0].queueState).toBe("running");
      expect(readBoards(storage,"owner")[0].items).toHaveLength(31);
    } finally {dispose();}
  });
  it("does not load another actor's cache, corrupt data, incomplete membership or quota failures",()=>{
    const storage=memory();writeBoards(storage,"owner",[saved]);
    expect(readBoards(storage,"other")).toEqual([]);
    storage.setItem("cw.confirmed-board.v2:owner:p", "{");
    expect(readBoards(storage,"owner")).toEqual([]);
    const incomplete = memory();
    writeBoards(incomplete,"owner",[{...saved,items:[]}]);
    expect(readBoards(incomplete,"owner")).toEqual([]);
    expect(()=>writeBoards({getItem:()=>null,setItem:()=>{throw Error("quota");}},"owner",[saved])).not.toThrow();
  });
  it("rewrites only the changed project and skips identical writes", () => {
    const storage = memory();
    const writes = vi.spyOn(storage, "setItem");
    const other = {project:{...project,projectId:"other",repository:"/other"},items:[],product:{tasks:{},sprints:[]}};
    storage.setItem(legacyKey, JSON.stringify({actor:"owner",sprintRunModeVersion:1,boards:[saved,other]}));
    writeBoard(storage, "owner", saved);
    writes.mockClear();
    const updated = {...saved,project:{...project,name:"Renamed project"}};
    writeBoard(storage, "owner", updated);
    expect(writes).toHaveBeenCalledTimes(1);
    expect(writes.mock.calls[0][0]).toBe("cw.confirmed-board.v2:owner:p");
    expect(readBoards(storage, "owner").map(board => board.project)).toEqual([updated.project, other.project]);
    writeBoard(storage, "owner", updated);
    expect(writes).toHaveBeenCalledTimes(1);
    storage.setItem("cw.confirmed-board.v2:owner:p", "{");
    expect(readBoards(storage,"owner").map(board => board.project)).toEqual([other.project]);
  });

  it("rebuilds a corrupt cache index from the next confirmed board", () => {
    const storage = memory();
    storage.setItem("cw.confirmed-board.v2:owner", "{");
    expect(readBoards(storage, "owner")).toEqual([]);
    writeBoard(storage, "owner", saved);
    expect(readBoards(storage, "owner").map(board => board.project)).toEqual([saved.project]);
  });

  it("loads cards and saved sprint membership from the same native response", async () => {
    const storage = memory();
    let incomplete = false;
    const s = scriptedTransport({
      "service.capabilities":() => ({methods:["native.query","native.board","native.board.snapshot"],machine:true}),
      "projects.list":() => [{projectId:"p",displayName:project.name,canonicalRoot:"/p",activation:{}}],
      "capabilities.get":() => capabilitiesWire(["capabilities.get","project.snapshot"]),
      "native.board.snapshot":() => ({
        projection:{protocol:{major:2,mapping:2},projectId:"p",generation:"g",version:"2",highWatermark:"3",
          data:{type:"board",value:{items:incomplete ? items.slice(1) : items,nextCursor:null,highWatermark:"3"}}},
        boardProduct:saved.product,
      }),
      "machine.call":raw => ({ok:true,result:(raw as {op:string}).op === "repo.snapshot" ? null : saved.product}),
    });
    const port = createRealPort({transport:s.transport,registry:true,actorId:"owner",boardStorage:storage});
    const stop = port.subscribe(() => {});
    try {
      await port.query("capabilities.get", {});
      expect(await port.query("project.snapshot", {})).toHaveLength(1);
      expect(readBoards(storage,"owner")[0].product.sprints[0].taskIds).toHaveLength(items.length);
      expect(s.calls.filter(call => call.operation === "native.board.snapshot")).toHaveLength(1);
      expect(s.calls.some(call => call.operation === "native.board" ||
        (call.message as {op?:string}).op === "product.board")).toBe(false);
      incomplete = true;
      expect(await port.query("project.snapshot", {projectId:"p"})).toEqual([]);
      expect(readBoards(storage,"owner")[0].items).toHaveLength(items.length);
    } finally { stop(); }
  });

  it("removes a detached or root-changed cached identity when the registry answers",async()=>{
    const storage=memory();writeBoards(storage,"owner",[saved]);
    const s=scriptedTransport({"service.capabilities":()=>({methods:[]}),"projects.list":()=>[]});
    const p=createRealPort({transport:s.transport,registry:true,actorId:"owner",boardStorage:storage});
    await p.query("capabilities.get",{}).catch(()=>{}); // no ACP capabilities are needed for cache invalidation
    expect(readBoards(storage,"owner")).toEqual([]);
  });
});

it("caches the observed branch without the task checkout path or saved branch configuration", () => {
  const storage = memory(), board = structuredClone(saved), id = items[0].taskId;
  board.product.tasks[id] = {
    checkoutBranch: "actual-task-head",
    checkout: { kind: "worktree", branch: "saved-branch", path: "/private/task-path" },
  };
  writeBoards(storage, "owner", [board]);
  const draft = items[1].taskId;
  board.product.tasks[draft] = { checkoutBranchSelection: "dev" };
  writeBoards(storage, "owner", [board]);
  const cached = readBoards(storage, "owner")[0].product.tasks;
  expect(cached[id]).toEqual({ checkoutBranch: "actual-task-head" });
  expect(cached[draft]).toEqual({ checkoutBranchSelection: "dev" });
});
