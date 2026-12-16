import { CODE_LANGUAGE, type LocalCodePort } from "./code-support";
import { batch, createComputed, createMemo, createRoot, createSignal, onCleanup, untrack } from "solid-js";
import { applyConversation, sessionInState, withoutConversation, applyFacts, applyTaskFacts, applyMachineFacts, applyProjection, applySprintDeletion, capabilityOf, compareVersions, emptyWorkspace, engineSetupUnderWay, FEATURES, hasCapability, isOpen, noCapabilities, projectionKey } from "@cortex/workspace-domain";
import { FactsReadOrder } from "./facts-order";
import type { ConversationUpdate, ResultTextRead } from "@cortex/workspace-domain";
import type { Attachment, AttachmentInput, AttachmentRef, CommandEnvelope, CommandReceipt, FileRead, GitInterest, FolderListing, FolderListRequest, IntegrationText, IntegrationTextRequest, LiveSprintGraph, MachineFacts, RemoteOperation, RemoteRequests, RemoteStatus, PortCapabilities, PortConnection, PortUpdate, ProjectFacts, RepositoryReadState, ProjectRepo, ProjectionUpdate, ProjectSkills, SprintGraphEdit, SprintGraphWrite, SprintOrder, TaskOverlay, WorkspaceCommand, WorkspacePort, WorkspaceState } from "@cortex/workspace-domain";
import type { Decision, OwnerActionVerb } from "@cortex/workspace-domain";
import { downloadAttachment } from "./attachments";
import { COPY, REQUESTING } from "./copy";
import { buildIndex, revisionHeld, stableIndex, type WorkspaceIndex } from "./selectors";
import { same, share } from "./stable";
import { createSends } from "./sends";
import { slowRead } from "./first-view";
import type { FirstViewPort, ScopedFacts } from "./port/real";
import type { MarketplacePort } from "./port/marketplace";

/** Not a machine capability: whether this shell may save an attachment where the owner picks. Only a shell withholds it. */
export const SAVE_ATTACHMENT = "workspace.save_attachment";
export type StoreOptions = {
  /** The clock figures start from. A real machine uses the current time. */
  now?: number;
  /** What to show on the first frame. Only a backend that already holds its state can give one. */
  initial?: { state: WorkspaceState; version: string; capabilities: PortCapabilities };
  /** Told about every action that takes time, so the control that started it can say so. */
  track?: <T>(work: Promise<T>) => Promise<T>;
  /** Capabilities this shell never uses, whatever the machine offers: a phone has no terminal, editor or system folder chooser. */
  withhold?: readonly string[];
};
const requestId = () => globalThis.crypto?.randomUUID?.() ?? `request-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
const reasonOf = (error: unknown) => error instanceof Error ? error.message : String(error);
const UNKNOWN_OUTCOME = "The result of this action is not known. It was not sent again.";
/** A recorded message whose saved card did not settle: the reopen was refused, or its outcome is unknown. */
export type SavedCardWarning = Extract<PortUpdate, { kind: "saved_card_unreconciled" }>;
/** The same command, whenever it was pressed. Its clock reading is not part of what it asks for. */
const commandKey = (command: WorkspaceCommand) => JSON.stringify({ ...command, now: undefined });
const RETRY_MS = 3000;
// A conversation and a board enrichment may share a project version and arrive
// in either order. Only durable outcomes survive a replay of the same question.
function keepClosedQuestions<T extends { taskId: string; decisions: Decision[] }>(state: WorkspaceState, incoming: T): T {
  if (!incoming.decisions.some(d => d.kind === "question" && isOpen(d) && d.draftBinding)) return incoming;
  const prior = sessionInState(state, incoming.taskId)?.decisions;
  if (!prior?.length || prior === incoming.decisions) return incoming;
  const closed = new Map(prior.filter(d => d.kind === "question" && !d.held && !isOpen(d)).map(d => [d.id, d]));
  if (!closed.size) return incoming;
  let changed = false;
  const decisions = incoming.decisions.map(d => {
    const saved = closed.get(d.id);
    if (!saved || d.kind !== "question" || !isOpen(d) || !d.draftBinding || saved.batchId !== d.batchId
      || !same(saved.draftBinding, d.draftBinding)) return d;
    changed = true;
    return saved;
  });
  return changed ? { ...incoming, decisions } : incoming;
}

/** The longest a read the port answers late keeps "Updating confirmed state" on after the coherent read itself ended. */
const LATE_CONFIRM_MS = 10_000;
/** How long the machine's settings (models, efforts) may be slow before `loaded()` stops waiting for them. The frame no longer waits: it stands on `ready()`. */
export const MACHINE_WAIT_MS = 15_000;
/** How long the first screen waits for the machine to fetch the engines' model lists when it has none saved, and how often it asks. */
export const MODELS_WAIT_MS = 90_000, MODELS_POLL_MS = 1500;
/** While an engine's model list has failed, the settings are read again after this, doubling up to the bound. */
export const CATALOGUE_RETRY_MS = 10_000, CATALOGUE_RETRY_MAX_MS = 300_000;
/**
 * The shortest gap between refreshes a stream of one project's machine events can cause: the first event reads at once,
 * the rest of a burst arrive together in one read after the gap. Each project has its own gap, so one project's events
 * never delay another's. A hidden window needs them even less often.
 */
export const PUSH_GAP_MS = 250, HIDDEN_PUSH_GAP_MS = 15_000;
/** A screen showing the machine overview that opens again rereads it when the last read is older than this. */
export const OVERVIEW_STALE_MS = 60_000;
const sameConnection = (a: PortConnection, b: PortConnection) => a.state === b.state && a.reason === b.reason;
/**
 * A sprint's live graph as last read. `unsupported`: this backend has no live graph, so the sprint is read-only. A failed read
 * keeps the graph read before it, marked as not current. `key` names what the screens showed when it was asked for.
 */
export type LiveGraphState = { status: "loading" | "ready" | "unsupported" | "failed"; graph: LiveSprintGraph | null; message: string | null; key: string | null };
const transientRead = (error: unknown) => /^(machine_busy|machine_tool_timeout|service_request_failed|bridge_request_refused|resync_required)$/.test(String((error as { code?: unknown })?.code ?? reasonOf(error)).replace(/^refused:/, ""));

/** The machine this app runs on is connected exactly when its service is. */
/** The local machine as the connection shows it, made once per record: a read while offline must not hand every screen a new machine. */
const shownLocal = new WeakMap<WorkspaceState["machines"][number], WorkspaceState["machines"][number]>();
/** How often an acknowledged answer is checked against the projection; it is kept while the projection still lists the decision open. */
export const ANSWERED_CARD_HOLD_MS = 60_000;
type AcknowledgedAnswer = { text: string; at: number; binding?: Decision["draftBinding"] };
/** The state with every acknowledged-but-still-open decision marked sent. A permission card also reads as answered; a question
 *  form keeps its own answered state and only leaves the open set (`SessionModel.open`). The same object when nothing applies.
 *  A recorded answer never makes the same decision open again, so a projection that has not caught up yet never reads as
 *  "waiting for you". */
export function withAnswered(state: WorkspaceState, answered: ReadonlyMap<string, AcknowledgedAnswer>): WorkspaceState {
  if (!answered.size) return state;
  let changed = false;
  const settles = (d: Decision) => {
    const receipt = answered.get(d.id);
    return !!receipt && isOpen(d) && !d.held && !d.sent && (!receipt.binding || same(receipt.binding, d.draftBinding));
  };
  const settled = (d: Decision): Decision => d.kind === "permission" ? { ...d, answer: { text: answered.get(d.id)!.text, at: null }, sent: true } : { ...d, sent: true };
  const sessions = state.sessions.map(session => {
    if (!session.decisions.some(settles)) return session;
    changed = true;
    return { ...session, decisions: session.decisions.map(d => settles(d) ? settled(d) : d) };
  });
  return changed ? { ...state, sessions } : state;
}
/** Whether a projection still lists this decision open: its acknowledged answer is kept over it until it does not. */
export const listedOpen = (state: WorkspaceState, id: string, binding?: Decision["draftBinding"]) =>
  state.sessions.some(s => s.decisions.some(d => d.id === id && isOpen(d) && (!binding || same(binding, d.draftBinding))));
function withConnection(state: WorkspaceState, connection: PortConnection): WorkspaceState {
  const live = connection.state === "connected" ? "connected" : "disconnected";
  const local = state.machines.find(m => m.kind === "local");
  if (!local || local.connection === live) return state;
  let shown = shownLocal.get(local);
  if (shown?.connection !== live) { shown = { ...local, connection: live, lastConfirmedAt: local.lastConfirmedAt }; shownLocal.set(local, shown); }
  return { ...state, machines: state.machines.map(m => m === local ? shown! : m) };
}

/**
 * The screens' only view of a backend. Versioned projections and acknowledged rename/queue patches change the display.
 * A command receipt settles before its background reconciliation. A failure stays a failure; no requested effect is guessed.
 */
export function createWorkspaceStore(port: WorkspacePort & LocalCodePort, options: StoreOptions = {}) {
  const now = options.now ?? Date.now();
  const opened = Date.now();
  const versions = new Map<string, string>();
  const projectGenerations = new Map<string, string>();
  let registered: Set<string> | undefined;
  let latest: string | null = options.initial?.version ?? null;
  if (options.initial) versions.set("workspace", options.initial.version);
  const [projected, setHeld] = createSignal(options.initial?.state ?? emptyWorkspace("Machine"));
  // Only what really changed reaches the screens: an unchanged read leaves every record the same object.
  const deletions = new Map<string, Set<string>>();
  const projectIssues = new Map<string, string | null>(), projectCauses = new Map<string, string | null>();
  const [repositoryReads, setRepositoryReads] = createSignal<ReadonlyMap<string, RepositoryReadState>>(new Map());
  // Task/board reads may carry older Git data. Keep the last confirmed snapshot independently of their order.
  const repositories = new Map<string, Extract<RepositoryReadState, { repo: ProjectRepo }>>();
  const [movingHistory, setMovingHistory] = createSignal<ReadonlySet<string>>(new Set());
  const setProjected = (change: (current: WorkspaceState) => WorkspaceState) => setHeld(current => {
    let next = change(current);
    // An older in-flight read cannot resurrect an acknowledged deletion.
    for (const [sprintId, taskIds] of deletions) next = applySprintDeletion(next, sprintId, taskIds);
    next = { ...next, projects: next.projects.map(p => {
      const repository = repositories.get(p.id);
      if (repository) p = { ...p, hasGit: repository.status === "loaded", openBranch: repository.openBranch, defaultBranch: repository.defaultBranch };
      if (!projectIssues.has(p.id)) return p;
      // The precise cause stays beside the owner's words while the port's read issue stands, and goes with it.
      const { issueCause: _old, ...rest } = p, cause = projectIssues.get(p.id) ? projectCauses.get(p.id) : null;
      return {...rest, issue: projectIssues.get(p.id) ?? p.issue ?? null, ...(cause ? {issueCause: cause} : {})};
    }) };
    if (repositories.size) {
      next = { ...next, repos: [
        ...next.repos.filter(r => !repositories.has(r.projectId)),
        ...next.projects.flatMap(p => { const r = repositories.get(p.id); return r ? [withRepoSources(r.repo)] : []; }),
      ] };
    }
    return share(current, next);
  });
  const track = options.track ?? (<T,>(work: Promise<T>) => work);
  const running = new Map<string, Promise<CommandReceipt>>();
  // A read that changed nothing leaves these alone: every screen and the whole index hang off them.
  const [connection, setConnection] = createSignal<PortConnection>({ state: options.initial ? "connected" : "connecting", reason: null, at: null }, { equals: sameConnection });
  const [capabilities, setCapabilities] = createSignal(options.initial?.capabilities ?? noCapabilities(), { equals: (a, b) => JSON.stringify(a) === JSON.stringify(b) });
  const [ready, setReady] = createSignal(!!options.initial);
  // The machine's own settings (the models and efforts a composer offers) arrive in a read of their own. Until they have, an empty
  // list means "not yet", never "none"; `settled` ends the wait for them, whether they came, failed, or ran out of time.
  const [machineLoaded, setMachineLoaded] = createSignal(!!options.initial);
  const [machineSettled, setMachineSettled] = createSignal(!!options.initial);
  const [machineIssue, setMachineIssue] = createSignal<string | null>(null);
  // The machine fetches the model lists no connection has saved yet, on its own. While it does and no model is offered, the composer's
  // pickers say they are loading and a send waits. `modelsIssue` is the honest end of that wait.
  const [modelsPending, setModelsPending] = createSignal(false);
  const [modelsIssue, setModelsIssue] = createSignal<"failed" | "slow" | null>(null);
  // Storage, retention, worktrees, the version and GitHub CLI are read only once a screen that shows them asks (`wantOverview`).
  // They never gate the first screen; until they arrive, the screens that show them say so instead of a stand-in value.
  const [overviewLoaded, setOverviewLoaded] = createSignal(!!options.initial);
  const [overviewIssue, setOverviewIssue] = createSignal<string | null>(null);
  const [readIssue, setReadIssue] = createSignal<string | null>(null);
  /** The latest coherent read failed (not only slow), shown or not: an owner's explicit re-check says so at once. */
  const [lastReadFailed, setLastReadFailed] = createSignal(false);
  const [syncing, setSyncing] = createSignal(false);
  const [rejected, setRejected] = createSignal(0);
  const [receipt, setReceipt] = createSignal<CommandReceipt | null>(null);
  const [draftSave, setDraftSave] = createSignal<{ requestId: string; projectId: string; taskId: string }>();
  // Presentation only: one entry per dispatched request, never per click or per reconciliation read.
  const [pendingRequests, setPendingRequests] = createSignal<ReadonlyMap<string, WorkspaceCommand>>(new Map());
  const [savedProjects, setSavedProjects] = createSignal<ReadonlyMap<string, string>>(new Map());
  const [acceptanceIssue, setAcceptanceIssue] = createSignal<{ taskId: string; message: string } | null>(null);
  /**
   * Permissions and questions the service acknowledged an answer to from this window. A projection read before (or delivered
   * again after) that acknowledgement, or a view that has not reread its decisions yet, can still list the same decision as
   * open; it reads as answered here until the projection no longer lists it open, so neither the card nor a worker's
   * "waiting for you" comes back after the owner answered. A new decision (another id) is never covered.
   */
  const [answeredCards, setAnsweredCards] = createSignal<ReadonlyMap<string, AcknowledgedAnswer>>(new Map());
  const state = createMemo(() => withAnswered(port.mode === "real" ? withConnection(projected(), connection()) : projected(), answeredCards()));
  const rememberAnswered = (command: WorkspaceCommand, bindings: Map<string, Decision["draftBinding"]>) => {
    if (command.type !== "answer_decision" && command.type !== "answer_planning") return;
    const given = (command.answers?.length ? command.answers.map(a => ({ id: a.decisionId, text: a.answer })) : [{ id: command.decisionId, text: command.answer }]).flatMap(g => g.id ? [{ id: g.id, text: g.text }] : []);
    if (!given.length) return;
    const at = Date.now();
    setAnsweredCards(prior => { const next = new Map(prior); for (const g of given) next.set(g.id, { text: g.text, at, binding: bindings.get(g.id) }); return next; });
    const ids = given.map(g => g.id);
    const release = () => setAnsweredCards(prior => {
      const mine = ids.filter(id => prior.get(id)?.at === at);
      if (!mine.length) return prior;
      // Still listed open: the view has not caught up with the recorded answer, so it stays answered and is checked again.
      const current = untrack(projected), done = mine.filter(id => !listedOpen(current, id, prior.get(id)?.binding));
      if (done.length < mine.length) setTimeout(release, ANSWERED_CARD_HOLD_MS);
      if (!done.length) return prior;
      const next = new Map(prior); for (const id of done) next.delete(id); return next;
    });
    setTimeout(release, ANSWERED_CARD_HOLD_MS);
  };
  // Unchanged task views and summaries stay the same objects across reads, so rows built from them are not rebuilt.
  // ---------- Live sprint graphs: read when a screen shows the sprint, and again when what it shows changes ----------
  const [graphs, setGraphs] = createSignal<ReadonlyMap<string, LiveGraphState>>(new Map());
  const graphReads = new Map<string, { seq: number; running: boolean; again: string | null }>();
  const putGraph = (sprintId: string, next: LiveGraphState) => setGraphs(held => new Map(held).set(sprintId, next));
  const readGraph = (sprintId: string, key: string | null, force = false): Promise<void> => {
    const held = graphs().get(sprintId), read = graphReads.get(sprintId) ?? { seq: 0, running: false, again: null };
    graphReads.set(sprintId, read);
    if (!port.sprintGraph) { if (held?.status !== "unsupported") putGraph(sprintId, { status: "unsupported", graph: null, message: null, key }); return Promise.resolve(); }
    if (read.running) { if (force || key !== held?.key) read.again = key ?? ""; return Promise.resolve(); }
    if (!force && held && held.key === key && held.status !== "failed") return Promise.resolve();
    const seq = ++read.seq;
    read.running = true;
    putGraph(sprintId, { status: "loading", graph: held?.graph ?? null, message: null, key });
    return port.sprintGraph.read(sprintId).then(reply => {
      if (read.seq !== seq) return;
      putGraph(sprintId, reply.kind === "graph" ? { status: "ready", graph: reply.graph, message: null, key }
        : reply.kind === "unsupported" ? { status: "unsupported", graph: null, message: null, key }
        : { status: "failed", graph: held?.graph ?? null, message: reply.message, key });
    }, error => {
      if (read.seq === seq) putGraph(sprintId, { status: "failed", graph: held?.graph ?? null, message: reasonOf(error) || "The sprint graph could not be read.", key });
    }).finally(() => {
      read.running = false;
      const again = read.again;
      read.again = null;
      if (again !== null) void readGraph(sprintId, again === "" ? key : again, true);
    });
  };
  /** The service's execution order of each sprint whose live graph is current. A stale or failed read orders nothing. */
  const orders = createMemo<ReadonlyMap<string, SprintOrder>>(() => new Map([...graphs()].flatMap(([id, g]) => g.status === "ready" && g.graph ? [[id, g.graph.order] as const] : [])),
    new Map(), { equals: (a, b) => a.size === b.size && [...a].every(([id, o]) => b.get(id) === o) });
  /** The drafts a sprint revision still holds back, from every sprint graph read (a failed reread keeps the last graph's). */
  const revisionHolds = createMemo<ReadonlySet<string>>(() => new Set([...graphs().values()].flatMap(g => revisionHeld(g.graph))),
    new Set(), { equals: (a, b) => a.size === b.size && [...a].every(id => b.has(id)) });
  // Timeline text changes do not affect a card, its decision, or its
  // dependencies. Retain the board index while exposing the new session state.
  const textOnlyBoardSource = new WeakMap<WorkspaceState, WorkspaceState>();
  const indexInput = createMemo(() => {
    const current = projected();
    const board = textOnlyBoardSource.get(current) ?? current;
    return withAnswered(port.mode === "real" ? withConnection(board, connection()) : board, answeredCards());
  });
  const boardIndex = createMemo<WorkspaceIndex>(prev => stableIndex(prev, buildIndex(indexInput(), now, orders(), revisionHolds())));
  const index = createMemo<WorkspaceIndex>(() => {
    const board = boardIndex();
    return {...board, get state() { return state(); }};
  });
  // Only an unstarted draft can replace its initial attachments. Keep references for
  // recently opened executions in this store. Legacy replies can contain whole files.
  const initialFiles = new Map<string, { executionId: string; projectId: string; files: AttachmentInput[] }>();
  // The projects whose tasks a confirmed read delivered in this run. A cached first frame is not one, and neither is the empty
  // stand-in (`standIn`) of a project whose Cortex is away or not activated: neither says what the project holds.
  const [readProjects, setReadProjects] = createSignal<ReadonlySet<string>>(new Set(options.initial?.state.projects.map(p => p.id) ?? []));
  const confirmRead = (update: ProjectionUpdate) => {
    const ids = update.scope === "workspace" ? update.state.projects.map(p => p.id) : update.standIn ? [] : [update.slice.project.id];
    if (ids.some(id => !readProjects().has(id))) setReadProjects(held => new Set([...held, ...ids]));
  };

  /**
   * One update applied on its own: one that cannot be projected (a malformed record, say) is left out and logged, and every
   * other update, and every later read, still applies. A throw here once stopped the queued reads after a coherent read, and
   * the sidebar, header and menus stayed as they were for the rest of the session.
   */
  const guarded = <T,>(apply: () => T, otherwise: T): T => {
    try { return apply(); } catch (error) { console.error("Workspace: an update could not be applied", error); return otherwise; }
  };
  const install = (update: ProjectionUpdate, coherent = false) => {
    if (update.scope === "project" && registered && !registered.has(update.slice.project.id)) { setRejected(n => n + 1); return false; }
    const key = projectionKey(update), have = versions.get(key);
    const generation = update.scope === "project" ? update.generation : undefined;
    const previousGeneration = projectGenerations.get(key);
    const replaced = generation !== undefined && previousGeneration !== undefined && generation !== previousGeneration;
    if (replaced && update.scope === "project" && update.patchedTaskIds) { setRejected(n => n + 1); return false; }
    if (!replaced && have !== undefined && (compareVersions(update.version, have) < 0 || (!coherent && compareVersions(update.version, have) === 0))) {
      // An equal-version read confirms the same record again, without replacing its contents.
      if (port.mode === "real" && update.scope === "project" && compareVersions(update.version, have) === 0) {
        const project = update.slice.project;
        const held = projected().projects.find(p => p.id === project.id);
        if (held && (held.name !== project.name || held.confirmedAt !== project.confirmedAt)) {
          setProjected(state => ({ ...state, projects: state.projects.map(p => p === held
            ? { ...p, name: project.name, confirmedAt: project.confirmedAt } : p) }));
        }
      }
      setRejected(n => n + 1); return false;
    }
    if (!replaced) {
      const current = untrack(projected);
      if (update.scope === "project") {
        update = { ...update, slice: { ...update.slice, sessions: update.slice.sessions.map(s => keepClosedQuestions(current, s)) } };
      } else {
        update = { ...update, state: { ...update.state, sessions: update.state.sessions.map(s => keepClosedQuestions(current, s)) } };
      }
    }
    versions.set(key, update.version);
    if (generation !== undefined) projectGenerations.set(key, generation);
    latest = update.version;
    if (update.scope === "project" && update.patchedTaskIds) {
      const held = facts.get(update.slice.project.id);
      if (update.patchedTaskIds.length) setHeld(current => {
        if ([...deletions.values()].some(ids => update.patchedTaskIds!.some(id => ids.has(id)))) return current;
        return applyProjection(current, update, held);
      });
    } else setProjected(current => {
      const held = update.scope === "project" ? facts.get(update.slice.project.id) : undefined;
      const next = applyProjection(current, update);
      return held && !coherent ? applyFacts(next, held) : next;
    });
    confirmRead(update);
    // Even an empty replacement (for example, a deactivated project) stops showing the saved board.
    if (update.scope === "workspace") {
      if (savedProjects().size) setSavedProjects(new Map());
    } else if (savedProjects().has(update.slice.project.id)) {
      setSavedProjects(held => { const next = new Map(held); next.delete(update.slice.project.id); return next; });
    }
    return true;
  };
  // Facts sit over a projection, so a newer one never wipes what the machine said about Git or the owner's decisions.
  const facts = new Map<string, ProjectFacts>();
  const sources = new Map<string, string>();
  const checkoutDrafts = new Map<string, string>();
  let repoPresentations = new WeakMap<ProjectRepo, ProjectRepo>();
  const withRepoSources = (repo: ProjectRepo): ProjectRepo => {
    const cached = repoPresentations.get(repo);
    if (cached) return cached;
    const decorated = { ...repo, checkouts: repo.checkouts.map(c => ({
      ...c, draft: checkoutDrafts.get(c.id) ?? c.draft,
      sources: Object.fromEntries([...sources].flatMap(([key, text]) => key.startsWith(`${c.id}|`) ? [[key.slice(c.id.length + 1), text]] : [])),
    })) };
    repoPresentations.set(repo, decorated);
    return decorated;
  };
  const withSources = (held: ProjectFacts): ProjectFacts => !held.repo ? held : { ...held, repo: withRepoSources(held.repo) };
  /** A warning per project and task: a task id another project also uses never overwrites this project's warning. */
  const [savedCardWarnings, setSavedCardWarnings] = createSignal<ReadonlyMap<string, SavedCardWarning>>(new Map());
  /** The review state a saved card shows, which a later reopen clears from its saved record. */
  const cardDisposition = (overlay: TaskOverlay | undefined) => !!overlay
    && (overlay.status !== undefined || overlay.acceptance != null || overlay.automaticReady === true);
  const factsOrder = new FactsReadOrder();
  /**
   * Per project, the tasks that were already on the board when its last facts read was installed: for those, a missing saved
   * record is an answer (the task has none). A task that appeared after it (just created) is not covered until the next one.
   * The signal moves on every install, so a screen waiting for that read hears of it even when nothing else changed.
   */
  const factsCovered = new Map<string, ReadonlySet<string>>();
  const [factsInstalls, setFactsInstalls] = createSignal(0);
  const installFacts = (reply: ScopedFacts) => {
    if (registered && !registered.has(reply.projectId)) return false;
    const accepted = factsOrder.accept(facts.get(reply.projectId), reply);
    if (!accepted) return false;
    const {update: scoped, aggregate} = accepted;
    const update: ProjectFacts = scoped, scope = scoped.workerScope;
    let next: ProjectFacts = update;
    if (scope) {
      // A read scoped to the tasks on view carries no worker rows for the others. A task whose workers an earlier read
      // confirmed for its current execution keeps them (the last confirmed view, until a read for it replaces them):
      // replaced by another task's rows, a task opened again read as ready with its workers gone. Another execution keeps
      // nothing and is not ready until a read for it arrives.
      const executionOf = (taskId: string) => projected().tasks.find(t => t.id === taskId)?.executionId ?? null;
      const inScope = new Set(scope), kept = new Map<string, string>();
      for (const [taskId, execution] of factsScoped().get(update.projectId) ?? []) if (!inScope.has(taskId) && execution !== null && execution === executionOf(taskId)) kept.set(taskId, execution);
      const retained = facts.get(update.projectId)?.workers.filter(w => kept.has(w.taskId) && !update.workers.some(x => x.id === w.id)) ?? [];
      if (retained.length) {
        const said = new Set((update.messages ?? []).map(x => x.id));
        next = { ...update, workers: [...update.workers, ...retained], messages: [...(update.messages ?? []), ...retained.flatMap(w => w.messages ?? []).filter(x => !said.has(x.id))] };
      }
      // The tasks whose workers, results and messages are now known, with the execution they were read for.
      const confirmed = new Map<string, string | null>([...kept, ...scope.map(taskId => [taskId, scoped.workerExecutions?.[taskId] ?? executionOf(taskId)] as const)]);
      setFactsScoped(all => new Map(all).set(update.projectId, confirmed));
    }
    const held = withSources(next);
    const selected = scoped.taskScope;
    const cached: ScopedFacts = selected ? {
      ...held, readOrder: aggregate.readOrder, taskScope: aggregate.taskScope, workerScope: aggregate.workerScope,
      workerExecutions: aggregate.workerExecutions,
    } : held;
    facts.set(update.projectId, cached);
    if (selected) setHeld(current => {
      const covered = factsCovered.get(update.projectId) ?? new Set<string>();
      factsCovered.set(update.projectId, new Set([...covered, ...selected]));
      return applyTaskFacts(current, held, new Set(selected));
    }); else setProjected(current => {
      factsCovered.set(update.projectId, new Set(current.tasks.flatMap(t => t.projectId === update.projectId ? [t.id] : [])));
      return applyFacts(current, held);
    });
    // A saved-card warning ends once a read for this project shows the card without its review state. A read scoped
    // to other tasks, or one for another project, says nothing about this card and leaves its warning alone.
    const warnings = savedCardWarnings();
    if (warnings.size) {
      const reopened = (warning: SavedCardWarning) => warning.projectId === update.projectId
        && (!scoped.taskScope || scoped.taskScope.includes(warning.taskId))
        && !cardDisposition(scoped.overlays[warning.taskId]);
      const kept = new Map([...warnings].filter(([, warning]) => !reopened(warning)));
      if (kept.size !== warnings.size) setSavedCardWarnings(kept);
    }
    setFactsInstalls(n => n + 1);
    return true;
  };
  /** Per project, the tasks a facts read confirmed the workers of, and the execution each was read for. */
  const [factsScoped, setFactsScoped] = createSignal<ReadonlyMap<string, ReadonlyMap<string, string | null>>>(new Map());
  const firstViewPort = port as Partial<FirstViewPort>;
  const installMachine = (update: MachineFacts) => setProjected(current => applyMachineFacts(current, update));
  let machineTimer: ReturnType<typeof setTimeout> | undefined, machineRetry: ReturnType<typeof setTimeout> | undefined;
  let modelsTimer: ReturnType<typeof setTimeout> | undefined, modelsPoll: ReturnType<typeof setTimeout> | undefined, modelsGaveUp = false;
  let overviewReading: Promise<void> | undefined, overviewAgain = false, overviewRetry: ReturnType<typeof setTimeout> | undefined, machineAsked = false;
  let overviewShown = 0, overviewAt: number | null = null;
  const readOverview = () => {
    // A read already under way may predate the command that asked for this one: read once more after it.
    if (overviewReading) { overviewAgain = true; return; }
    clearTimeout(overviewRetry);
    overviewReading = port.query("machine.overview", {}).then(updates => {
      if (!active) return;
      overviewAt = Date.now();
      batch(() => { for (const update of updates ?? []) installMachine(update); setOverviewIssue(null); setOverviewLoaded(true); });
    }).catch(error => {
      if (!active) return;
      setOverviewIssue(reasonOf(error));
      // Like the machine's settings: nothing else would ask again soon, while a screen showing it is on view.
      // The rest of the interface never waits for it.
      clearTimeout(overviewRetry);
      if (overviewShown > 0) overviewRetry = setTimeout(readOverview, RETRY_MS);
    }).finally(() => {
      overviewReading = undefined;
      if (overviewAgain && active) { overviewAgain = false; readOverview(); }
    });
  };
  /**
   * A screen on view shows the machine's overview fields, until the returned function is called. The first call reads them,
   * once the service has said what it offers. An inspector opening asks for a fresh read; other screens share a snapshot up to
   * `OVERVIEW_STALE_MS`. While such a screen is on view the port's machine poll keeps them current; with none, nothing does.
   */
  const wantOverview = (fresh = false) => {
    overviewShown++;
    const release = port.watchOverview?.() ?? (() => {});
    if (machineAsked && !overviewReading && (fresh || overviewAt === null || Date.now() - overviewAt >= OVERVIEW_STALE_MS)) readOverview();
    let released = false;
    return () => { if (released) return; released = true; overviewShown--; if (!overviewShown) { clearTimeout(overviewRetry); overviewAgain = false; } release(); };
  };
  const giveUpOnModels = () => {
    modelsGaveUp = true;
    batch(() => { setModelsPending(false); setModelsIssue("slow"); setMachineSettled(true); });
  };
  const IDLE_READS_MAX = 4;
  let failedReads = 0, idleReads = 0;
  /**
   * What any settings read (the store's own or the port's machine poll) said about the engines' model lists: whether the
   * first screen waits, what the composer says, and when to read again. The options themselves were installed with the read.
   */
  const followCatalogue = (updates: readonly MachineFacts[]) => {
    const catalogue = updates.map(u => u.catalogue).find(Boolean);
    const withOptions = updates.filter(u => u.options), offered = withOptions.length ? withOptions.some(u => u.options!.models.length > 0) : state().options.models.length > 0;
    // A model list is on its way while the machine refreshes it (the catalogue report) or while its automatic first-run setup
    // (adapter, native-account connection, first list) runs: the report does not see that setup, and until it ends no model is
    // offered. An empty list then is no answer.
    const fetching = catalogue?.running === true || updates.some(u => engineSetupUnderWay(u.patch.config?.setup));
    const waiting = fetching && !offered && !modelsGaveUp;
    setModelsPending(waiting);
    setModelsIssue(offered ? null : fetching ? (modelsGaveUp ? "slow" : null) : catalogue?.failed.length ? "failed" : null);
    if (waiting && modelsTimer === undefined) modelsTimer = setTimeout(giveUpOnModels, MODELS_WAIT_MS);
    if (!waiting) { clearTimeout(modelsTimer); modelsTimer = undefined; setMachineSettled(true); }
    clearTimeout(modelsPoll); modelsPoll = undefined;
    // Still fetching: ask again soon, so the lists appear as soon as they are saved, without anyone pressing anything.
    if (fetching) { failedReads = 0; idleReads = 0; modelsPoll = setTimeout(() => readMachine(), modelsGaveUp ? RETRY_MS : MODELS_POLL_MS); return; }
    // An engine's list failed (other engines' may be offered). The machine tries it again soon after a later read, so keep
    // reading, less and less often: its models then reach the composer without a relaunch.
    if (catalogue?.failed.length) { idleReads = 0; modelsPoll = setTimeout(() => readMachine(), Math.min(CATALOGUE_RETRY_MS * 2 ** failedReads, CATALOGUE_RETRY_MAX_MS)); failedReads++; return; }
    failedReads = 0;
    // Nothing is offered and nothing says why or that anything is coming (a setup that has not begun, a connection made a moment
    // after this read): the answer so far stands, but the settings are read again, less and less often, so models that arrive
    // later reach the composer without a relaunch, reopening the task or pressing Start.
    // It stops after IDLE_READS_MAX such reads: a machine with no engines does not read the same answer for as long as the window is open.
    if (catalogue && !offered) { if (idleReads < IDLE_READS_MAX) { modelsPoll = setTimeout(() => readMachine(), Math.min(RETRY_MS * 2 ** idleReads, CATALOGUE_RETRY_MAX_MS)); idleReads++; } }
    else idleReads = 0;
  };
  /** `overview`: this is a refresh after the service answered or a command, so an overview a screen asked for is read again too. */
  const readMachine = (overview = false) => {
    machineAsked = true;
    if (overview && overviewShown > 0) readOverview();
    if (machineReading) return;
    machineReading = port.query("machine.facts", {}).then(updates => {
      if (!active) return;
      batch(() => {
        for (const update of updates ?? []) installMachine(update);
        setMachineIssue(null); setMachineLoaded(true);
        followCatalogue(updates ?? []);
      });
      clearTimeout(machineTimer);
    }).catch(error => {
      if (!active) return;
      // A read that was only slow is no issue: what the machine last said stays, and it is read again.
      if (!slowRead(error)) setMachineIssue(reasonOf(error));
      // Busy or a lost read is worth the wait; a refusal is an answer: open the interface now and say so, still retrying.
      if (!transientRead(error) && !slowRead(error)) { clearTimeout(machineTimer); setMachineSettled(true); }
      // Nothing else would ask again soon: the composer must not stay without its models until some later refresh.
      clearTimeout(machineRetry);
      machineRetry = setTimeout(() => readMachine(), RETRY_MS);
    }).finally(() => { machineReading = undefined; });
  };
  let refreshing: Promise<void> | undefined, transientFailures = 0;
  const queuedReads = new Set<string | undefined>();
  const freshReviewProjects = new Set<string>();
  // Sparse updates for different tasks can share one project watermark. Keep
  // their delivery order while a coherent read is active.
  const queuedPresentation: ({kind:"projection" | "enrichment"; update:ProjectionUpdate} | {kind:"facts"; facts:ProjectFacts})[] = [];
  const queuedConversations = new Map<string, ConversationUpdate>();
  const installConversation = (update: ConversationUpdate) => {
    if (registered && !registered.has(update.projectId)) return;
    if (versions.get(`project:${update.projectId}`) !== update.version) return;
    setHeld(current => {
      const conversation = keepClosedQuestions(current, update.conversation);
      const next = applyConversation(current, { ...update, conversation }, facts.get(update.projectId));
      if (next === current) return current;
      const taskId = update.conversation.taskId;
      if (same(sessionInState(current, taskId)?.decisions, sessionInState(next, taskId)?.decisions)) {
        textOnlyBoardSource.set(next, textOnlyBoardSource.get(current) ?? current);
      }
      return next;
    });
  };
  const installEnrichment = (update: ProjectionUpdate) => batch(() => {
    if (!install(update, true) || update.scope !== "project") return;
    const held = facts.get(update.slice.project.id);
    if (held && !update.patchedTaskIds) installFacts(held);
  });
  let actionEpoch = 0, streamEpoch = 0, fullReadQueued = false;
  /** A discarded read is read again with its own scope: one project's read never turns into a reread of every project. */
  const requeueRead = (projectId?: string) => {
    queuedReads.add(projectId);
    // The port may already have consumed an event's invalidation set.
    if (!projectId) fullReadQueued = true;
  };
  /** The project an owner action concerns is read first after the read under way, before other queued reads. */
  const queueFirst = (projectId: string) => {
    const rest = [...queuedReads].filter(id => id !== projectId);
    queuedReads.clear(); queuedReads.add(projectId);
    for (const id of rest) queuedReads.add(id);
  };
  // The confirmed state is settled once the coherent read ended and what the port answers late of it has arrived too.
  let settling = 0;
  const settleSyncing = () => {
    const late = port.presented?.();
    if (!late) { setSyncing(false); return; }
    const mine = ++settling;
    let timer: ReturnType<typeof setTimeout> | undefined;
    void Promise.race([late, new Promise<void>(resolve => { timer = setTimeout(resolve, LATE_CONFIRM_MS); })]).then(() => {
      clearTimeout(timer);
      if (active && mine === settling && !refreshing) setSyncing(false);
    });
  };
  // Sprints a create command answered, until a facts read that began after the answer has delivered their project: the sprint owns
  // its page, so until then "not in the model" means "not read yet", never "not found".
  const [awaitingSprints, setAwaitingSprints] = createSignal<ReadonlyMap<string, string>>(new Map());
  const settleAwaiting = (began: ReadonlyMap<string, string>, deliveredProjects: ReadonlySet<string>) => {
    const done = [...began].filter(([id, project]) => deliveredProjects.has(project) && awaitingSprints().get(id) === project);
    if (done.length) setAwaitingSprints(held => { const next = new Map(held); for (const [id] of done) next.delete(id); return next; });
  };
  /** One project's list rows are final: its board and its facts were both read in this run (or it has nothing to read). */
  const projectSettled = (project: Pick<WorkspaceState["projects"][number], "id" | "repository" | "activated" | "issue">): boolean => {
    if (port.mode !== "real" || project.activated === false || project.issue) return true;
    factsInstalls();
    const factsOn = port.readsFacts === true;
    return savedProjects().get(project.id) === project.repository || (readProjects().has(project.id) && (!factsOn || facts.has(project.id)));
  };
  let machineReading: Promise<void> | undefined;
  /** `first`: an owner action's project, read before anything else already queued. */
  const refresh = (projectId?: string, first = false): Promise<void> => {
    if (refreshing) { if (first && projectId) queueFirst(projectId); else queuedReads.add(projectId); return refreshing; }
    const full = !projectId && fullReadQueued;
    if (!projectId) fullReadQueued = false;
    coveredBy(projectId);
    const freshReview = projectId !== undefined && freshReviewProjects.delete(projectId);
    refreshing = readCoherent(projectId, full, freshReview).finally(() => {
      refreshing = undefined;
      if (active) batch(() => {
        for (const event of queuedPresentation) {
          if (event.kind === "facts") guarded(() => installFacts(event.facts), undefined);
          else if (event.kind === "enrichment") guarded(() => installEnrichment(event.update), undefined);
          else guarded(() => install(event.update), false);
        }
        for (const update of queuedConversations.values()) guarded(() => installConversation(update), undefined);
      });
      queuedPresentation.length = 0;
      queuedConversations.clear();
      if (queuedReads.size && active) {
        // Always read again after a command reply, even when an older poll is in flight. One project at a time, in the
        // order queued (an owner action's project at the head), and a read of every project last: a project read never
        // widens into a reread of the whole machine.
        const next = [...queuedReads].find(id => id !== undefined);
        queuedReads.delete(next);
        void refresh(next);
      } else settleSyncing();
    });
    return refreshing;
  };
  const readCoherent = async (projectId?: string, full = false, freshReview = false) => {
    const epoch = actionEpoch, source = streamEpoch;
    const began = awaitingSprints();
    let serviceAnswered = false;
    try {
      const offered = projectId ? capabilities() : await port.query("capabilities.get", {});
      serviceAnswered = true;
      // The machine's settings are asked for as soon as the service has said what it offers, beside the task reads and not after
      // them: the first screen needs both, and neither should wait for the other.
      if (!projectId) { if (!machineSettled() && machineTimer === undefined) machineTimer = setTimeout(() => { if (!modelsPending()) setMachineSettled(true); }, MACHINE_WAIT_MS); readMachine(true); }
      const parameters = projectId ? { projectId } : {};
      // Facts own sprint membership, hidden planning/purged rows and owner decisions. Both are asked for at once, in this
      // order: the port binds the facts read to the task read it follows (the same projects, and the board it prepares).
      const [snapshots, read] = await Promise.all([
        port.query("project.snapshot", full ? { full: true } : parameters),
        port.query("project.facts", freshReview ? { ...parameters, fresh: true, git: false } : parameters),
      ]);
      const product = read ?? [];
      if (!active || source !== streamEpoch) return;
      if (epoch !== actionEpoch) {
        if (freshReview && projectId) freshReviewProjects.add(projectId);
        requeueRead(projectId);
        return;
      }
      batch(() => {
        setCapabilities(offered);
        for (const update of snapshots) guarded(() => install(update, true), false);
        // Facts own archived, purged and planning rows. A late, failed or older (rejected) facts read does not replace
        // them: keep the last confirmed facts over the board in the same batch, before any sidebar selector runs.
        const delivered = new Set<string>();
        for (const update of product) if (guarded(() => installFacts(update), false)) delivered.add(update.projectId);
        const boards = snapshots.flatMap(u => u.scope === "workspace" ? u.state.projects.map(p => p.id) : [u.slice.project.id]);
        for (const id of new Set(boards)) {
          const held = facts.get(id);
          if (held && !delivered.has(id)) guarded(() => setProjected(current => applyFacts(current, held)), undefined);
        }
        settleAwaiting(began, delivered);
        setConnection({ state: "connected", reason: null, at: Date.now() });
        setReady(true);
        setReadIssue(null);
        setLastReadFailed(false);
        transientFailures = 0;
        lastRead = Date.now();
      });
    } catch (error) {
      if (!active || source !== streamEpoch) return;
      if (epoch !== actionEpoch) {
        if (freshReview && projectId) freshReviewProjects.add(projectId);
        requeueRead(projectId);
        return;
      }
      // A slow read is never shown as a failure, however often it recurs; it is simply read again. Once a view is confirmed,
      // a failed read keeps it silently: only a failure that persists over three reads in a row is shown.
      const quiet = slowRead(error) || (ready() && ++transientFailures < 3);
      if (!slowRead(error)) setLastReadFailed(true);
      if (!quiet) setReadIssue(reasonOf(error));
      // A refused product/repository read is not evidence that the service is offline.
      if (serviceAnswered) setConnection({ state: "connected", reason: null, at: Date.now() });
      else if (!quiet && !projectId) {
        setCapabilities(noCapabilities());
        setConnection({ state: "unavailable", reason: reasonOf(error), at: Date.now() });
      }
      // Nothing else would ask again, so a passing failure must not leave the app offline until the owner notices.
      clearTimeout(again);
      if (active) again = setTimeout(() => void refresh(projectId), RETRY_MS);
      return;
    }
    // Machine settings do not determine task placement.
    // Discovery/disk accounting must not keep ordinary actions spinning after task facts arrived.

  };
  let active = true, again: ReturnType<typeof setTimeout> | undefined, lastRead: number | null = null;
  // Coalesces a burst of machine events, per project (the key "" is a refresh of everything): the first refreshes at once,
  // the rest arrive together after the gap. While a read runs, an event only queues its project, with no timer: the read
  // after it starts as soon as the one under way ends.
  const pushes = new Map<string, { at: number; timer?: ReturnType<typeof setTimeout> }>();
  /** A read that starts now covers every event that came before it: its project's (or, read whole, every) wait ends. */
  const coveredBy = (projectId?: string) => {
    for (const [key, push] of pushes) if (!projectId || key === projectId) { clearTimeout(push.timer); push.timer = undefined; }
  };
  const pushRefresh = (projectId?: string) => {
    const push = pushes.get(projectId ?? "") ?? { at: -Infinity };
    pushes.set(projectId ?? "", push);
    if (push.timer !== undefined) return;
    if (refreshing) { queuedReads.add(projectId); return; }
    const gap = typeof document !== "undefined" && document.hidden ? HIDDEN_PUSH_GAP_MS : PUSH_GAP_MS;
    const wait = push.at + gap - Date.now();
    if (wait <= 0) { push.at = Date.now(); void refresh(projectId); return; }
    push.timer = setTimeout(() => { push.timer = undefined; push.at = Date.now(); if (active) void refresh(projectId); }, wait);
  };
  onCleanup(() => { active = false; for (const push of pushes.values()) clearTimeout(push.timer); clearTimeout(machineTimer); clearTimeout(machineRetry); clearTimeout(modelsTimer); clearTimeout(modelsPoll); clearTimeout(overviewRetry); });
  const reload = () => { if (!ready()) setConnection({ state: "connecting", reason: null, at: null }); return refresh(); };
  const onUpdate = (update: PortUpdate) => {
    if (update.kind === "preview") {
      // Cached data paints the first frame but cannot seed command versions,
      // capabilities or a native event generation.
      if (!registered && !versions.size) batch(() => {
        const p = update.slice.project;
        setSavedProjects(held => new Map(held).set(p.id, p.repository));
        setProjected(current => applyFacts(applyProjection(current,{kind:"projection",scope:"project",version:"0",slice:update.slice}),update.facts));
        setReady(true);
      });
      return;
    }
    if (update.kind === "repository") {
      if (registered && !registered.has(update.projectId)) return;
      batch(() => {
        if ("repo" in update.read) {
          repositories.set(update.projectId, update.read);
          setProjected(current => current);
        }
        setRepositoryReads(previous => new Map(previous).set(update.projectId, update.read));
      });
      return;
    }
    if (update.kind === "project_migration") {
      setMovingHistory(previous => {
        const next = new Set(previous);
        if (update.active) next.add(update.projectId); else next.delete(update.projectId);
        return next;
      });
      return;
    }
    if (update.kind === "project_state") {
      if (registered && !registered.has(update.project.id)) return;
      projectIssues.set(update.project.id, update.issue);
      projectCauses.set(update.project.id, update.cause ?? null);
      setProjected(current => ({...current, projects: current.projects.some(p => p.id === update.project.id)
        ? current.projects.map(p => p.id === update.project.id ? {...p, name:update.project.name, repository:update.project.repository, issue:update.issue} : p)
        : [...current.projects, {...update.project, issue:update.issue}]}));
      return;
    }
    if (update.kind === "enrichment") {
      if (refreshing) { queuedPresentation.push(update); return; }
      installEnrichment(update.update);
      return;
    }
    if (update.kind === "conversation_evicted") {
      const { projectId, taskId, executionId } = update;
      queuedConversations.delete(taskId);
      // A project projection queued during refresh may hold an earlier
      // snapshot of the now hidden feed, including a sprint planning session.
      for (const event of queuedPresentation) {
        if (event.kind === "facts" || event.update.scope !== "project" || event.update.slice.project.id !== projectId) continue;
        const { slice } = event.update;
        const task = slice.tasks.find(task => task.id === taskId);
        if (task && task.executionId !== executionId) continue;
        if (slice.sessions.some(session => session.taskId === taskId)) {
          event.update = {...event.update, slice:{...slice, sessions:slice.sessions.map(session =>
            session.taskId === taskId ? withoutConversation(session) : session)}};
        }
      }
      setProjected(current => {
        if (!current.tasks.some(task => task.projectId === projectId && task.id === taskId && task.executionId === executionId)
          && !current.sprints.some(sprint => sprint.projectId === projectId && sprint.planningTaskId === taskId)) return current;
        return { ...current, sessions: current.sessions.map(session => session.taskId === taskId ? withoutConversation(session) : session) };
      });
      return;
    }
    if (update.kind === "conversation") {
      if (refreshing) queuedConversations.set(update.conversation.taskId, update);
      installConversation(update);
      return;
    }
    if (update.kind === "registry") {
      const keep = new Set(update.projectIds);
      setMovingHistory(previous => new Set([...previous].filter(id => keep.has(id))));
      registered = keep;
      for (const id of repositories.keys()) if (!keep.has(id)) repositories.delete(id);
      setRepositoryReads(previous => new Map([...previous].filter(([id]) => keep.has(id))));
      if ([...readProjects()].some(id => !keep.has(id))) setReadProjects(held => new Set([...held].filter(id => keep.has(id))));
      for (const [taskId, cached] of initialFiles) if (!keep.has(cached.projectId)) initialFiles.delete(taskId);
      // Re-adding a detached project may legitimately return its unchanged projection.
      for (const key of versions.keys()) if (key.startsWith("project:") && !keep.has(key.slice(8))) {
        versions.delete(key);
        projectGenerations.delete(key);
      }
      for (const id of facts.keys()) if (!keep.has(id)) { facts.delete(id); factsOrder.delete(id); }
      setProjected(current => {
        // A planning run's task never reaches the board, but its session holds the sprint's questions.
        const taskIds = new Set([...current.tasks.filter(t => keep.has(t.projectId)).map(t => t.id), ...current.sprints.flatMap(s => keep.has(s.projectId) && s.planningTaskId ? [s.planningTaskId] : [])]);
        return {...current,projects:current.projects.filter(p => keep.has(p.id)),tasks:current.tasks.filter(t => taskIds.has(t.id)),
          sessions:current.sessions.filter(s => taskIds.has(s.taskId)),workers:current.workers.filter(w => taskIds.has(w.taskId)),
          reviews:current.reviews.filter(r => taskIds.has(r.taskId)),messages:current.messages.filter(m => taskIds.has(m.taskId)),
          repos:current.repos.filter(r => keep.has(r.projectId)),sprints:current.sprints.filter(s => keep.has(s.projectId))};
      });
      return;
    }
    // Discard polls begun before this coherent read; they must not overwrite its newer facts.
    if (update.kind === "delta") {
      if (refreshing) queuedPresentation.push({kind:"projection",update:update.update});
      else install(update.update);
      return;
    }
    if (update.kind === "projection") { if (refreshing) queuedPresentation.push({kind:"projection",update}); else install(update); return; }
    if (update.kind === "facts") {
      // The port remembers this notification, so unchanged polls will not send it again.
      if (!refreshing) { installFacts(update.facts); return; }
      // Numbered facts are applied after the coherent read, and only when they began after the facts it installs.
      if (update.facts.readOrder !== undefined) { queuedPresentation.push(update); return; }
      // Unnumbered facts cannot be ordered against it: reread rather than replay possibly older ones over it.
      requeueRead(update.facts.projectId);
      return;
    }
    // The port's own machine poll carries the same settings read: what it says about the model lists is followed too.
    if (update.kind === "machine") { batch(() => { installMachine(update.facts); if (update.facts.catalogue) followCatalogue([update.facts]); }); return; }
    if (update.kind === "refresh") {
      if (update.full) {
        streamEpoch++;
        queuedPresentation.length = 0;
        queuedConversations.clear();
        fullReadQueued = true;
        setSyncing(true);
        void refresh();
      } else pushRefresh(update.projectId);
      return;
    }
    if (update.kind === "saved_card_unreconciled") {
      // The message itself is delivered: this only remembers that its saved card did not settle, for that task's
      // screens. A read showing the card reopened, the owner's Dismiss, or leaving the task ends it.
      setSavedCardWarnings(held => new Map(held).set(`${update.projectId}\u0000${update.taskId}`, update));
      return;
    }
    if (update.kind !== "connection") return;
    const back = update.connection.state === "connected" && connection().state !== "connected";
    setConnection(update.connection);
    // What happened while it was away arrives as a fresh snapshot, never as a guess.
    if (back) {
      fullReadQueued = true;
      if (ready()) setSyncing(true);
      // The subscription also emits a full refresh on reconnect. Let that
      // authoritative event start the read when both arrive together.
      queueMicrotask(() => { if (active && fullReadQueued) void refresh(); });
    }
  };
  onCleanup(port.subscribe(update => guarded(() => onUpdate(update), undefined)));
  if (!options.initial) void reload();

  const withheld = new Set(options.withhold ?? []);
  const can = (capability: string) => connection().state === "connected" && !withheld.has(capability) && hasCapability(capabilities(), capability);
  const rememberSource = (projectId: string, checkoutId: string, file: string, text: string) => {
    sources.set(`${checkoutId}|${file}`, text);
    repoPresentations = new WeakMap();
    const held = facts.get(projectId);
    if (held) installFacts(held); else if (repositories.has(projectId)) setProjected(current => current);
  };
  // A refused message is sent again through the store's own dispatch, as one press would.
  const sends = createSends(state, (command: WorkspaceCommand): Promise<CommandReceipt> => self.dispatch(command));
  const self = {
    sends,
    draftSave,
    dismissDraftSave: () => setDraftSave(undefined),
    pendingRequest: (command: WorkspaceCommand) => pendingRequests().has(commandKey(command)),
    pendingTask: (type: "start_task" | "close_task" | "accept_result" | "archive_task", taskId: string) =>
      [...pendingRequests().values()].some(c => c.type === type && c.taskId === taskId),
    savedView: (project: Pick<WorkspaceState["projects"][number], "id" | "repository">) => savedProjects().get(project.id) === project.repository,
    /** A recorded message's saved card did not settle for this task, until a read shows it reopened or the owner dismisses it. */
    savedCardWarning: (taskId: string): SavedCardWarning | undefined => {
      const projectId = projected().tasks.find(task => task.id === taskId)?.projectId;
      return [...savedCardWarnings().values()].find(warning => warning.taskId === taskId
        && (projectId === undefined || warning.projectId === projectId));
    },
    /** The owner read the notice or left the task: it stays gone, and no later read brings it back. */
    dismissSavedCardWarning: (taskId: string) => setSavedCardWarnings(held => {
      const kept = new Map([...held].filter(([, warning]) => warning.taskId !== taskId));
      return kept.size === held.size ? held : kept;
    }),
    /** A sprint page's id is not in the model yet and no confirmed read has answered for it: it is loading, not missing. */
    sprintPending: (sprintId: string, projectId: string): boolean => {
      if (port.mode !== "real" || state().sprints.some(s => s.id === sprintId)) return false;
      const project = state().projects.find(p => p.id === projectId);
      return awaitingSprints().has(sprintId) || (!!project && !projectSettled(project));
    },
    projectSettled,
    mode: port.mode, state, index, ready, readProjects, readIssue, lastReadFailed, machineLoaded, machineIssue, modelsPending, modelsIssue,
    /** The composer's lists are known: the machine answered and is not still fetching the models. Until then an empty list means "not yet". */
    optionsKnown: () => machineLoaded() && !modelsPending(),
    /**
     * The task's own route (its saved settings) has been read. A task's model, effort, access and language come only with its
     * saved record, read with the project's facts; until then the task is not known to use the machine's defaults, and a
     * screen shows a placeholder rather than those defaults. A task that appeared after the project's last facts read (just
     * created) is known once a facts read installed while it was on the board has its record, or still has none.
     */
    /** Moves on every confirmed facts install: a screen holding its last confirmed mode releases it when this moves. */
    factsInstalls,
    /** Saved checkout binding, scoped to today's facts for its project. */
    taskWorkspaceOverlay: (projectId: string, taskId: string) => {
      factsInstalls();
      return facts.get(projectId)?.overlays[taskId];
    },
    taskRouteKnown: (taskId: string): boolean => {
      const task = state().tasks.find(t => t.id === taskId);
      if (!task) return false;
      // A project whose facts were never read (its machine reads no saved records) has nothing more to say: the machine's route.
      const held = facts.get(task.projectId);
      factsInstalls();
      return !!task.settings.model || !held || !!held.overlays[taskId] || !!factsCovered.get(task.projectId)?.has(taskId);
    },
    /** Storage, retention, worktrees, the version and GitHub CLI have arrived. Until then a screen that shows them says they are loading. */
    overviewLoaded, overviewIssue, wantOverview,
    /** Settings are in (or waiting ran out). Not the frame's gate: the frame stands on `ready()`; composers use `optionsKnown()`. */
    loaded: () => ready() && machineSettled(),
    syncing, now, receipt, acceptanceIssue, connection, rejected, can, reload: () => track(reload()),
    /** Result recovery rereads only its own board and asks for current review facts, not just the prepared board facts. */
    refreshResult: (projectId: string) => {
      freshReviewProjects.add(projectId);
      void track(refresh(projectId, true));
    },
    repositoryRead: (projectId: string) => repositoryReads().get(projectId),
    retryRepository: (projectId: string) => port.retryRepository?.(projectId),
    movingProjectHistory: (projectId: string) => movingHistory().has(projectId),
    /** Opening a project's screen, or its manual refresh, keeps the confirmed display and asks only for this project's moving
     *  facts; with `git`, its repository too, read afresh. */
    refreshProjectFacts: async (projectId: string, git = true, taskId?: string, onOpen = false) => {
      if (port.mode !== "real") return;
      if (!taskId) await refreshing;
      if (!active) return;
      const issue = "The project's latest facts could not be read. The last confirmed state is still shown; it will retry automatically.";
      try {
        for (const update of await port.query("project.facts", { projectId, fresh: true, git, ...(taskId && {taskId}), ...(onOpen && {onOpen}) })) if (active) installFacts(update);
        if (active) setReadIssue(current => current === issue ? null : current);
      } catch (error) {
        if (active && !slowRead(error)) setReadIssue(issue);
      }
    },
    /**
     * A screen on view shows a project's facts (`facts`) or its Git data (`git`) until the returned function is called. The
     * port reads in the background only what some screen holds interest in; opening one reads it once, now. `taskId` is
     * the task it shows: only such tasks' worker rows are read.
     */
    interest: (projectId: string, kind: GitInterest, taskId?: string, conversation?: boolean) => {
      const release = port.interest?.(projectId, kind, taskId, conversation) ?? (() => {});
      const stopExitWatch = taskId && kind !== "status" && firstViewPort.refreshExitWait ? createRoot(dispose => {
        const pending = createMemo(() => {
          const task = index().byId.get(taskId)?.task;
          return task?.projectId === projectId && task.status === "paused" && task.warnings?.includes("external_close_waiting_for_exit")
            ? task.executionId : null;
        });
        createComputed(() => {
          const execution = pending();
          if (!execution) return;
          let watching = true;
          const current = () => active && watching && pending() === execution;
          const tick = async () => {
            if (!current()) return;
            try { await firstViewPort.refreshExitWait!(projectId, taskId, execution, current); }
            catch { /* Keep the last confirmed state and retry while the task stays open. */ }
            if (current()) timer = setTimeout(tick, RETRY_MS);
          };
          let timer = setTimeout(tick, RETRY_MS);
          onCleanup(() => { watching = false; clearTimeout(timer); });
        });
        return dispose;
      }) : undefined;
      const close = () => { stopExitWatch?.(); release(); };
      // Only a task's own facts read waits for startup. A project or Git screen keeps its read synchronous, so an
      // opening screen still joins the read under way instead of issuing a second one after it.
      if (taskId === undefined || kind !== "facts") {
        void self.refreshProjectFacts(projectId, kind !== "facts", kind !== "git" ? taskId : undefined, kind !== "git");
        return close;
      }
      let opened = true;
      const readScoped = async () => {
        // A restored task can already be visible from disk before the port has a registry or board.
        // Keep its history interest now, but don't lose the first scoped facts request to startup.
        const waited = !readProjects().has(projectId);
        if (waited) await refreshing;
        if (!opened) return;
        // That startup read carried the repository too, so this follow-up does not ask for it again.
        void self.refreshProjectFacts(projectId, false, taskId, waited ? false : true);
      };
      void readScoped();
      return () => { opened = false; close(); };
    },
    /** When this app last heard from the machine, for a record with no stamp of its own. */
    lastRead: () => lastRead,
    takeDroppedFiles: () => port.takeDroppedFiles?.() ?? Promise.resolve([]),
    readClipboardImage: () => port.readClipboardImage?.() ?? Promise.resolve([]),
    readTaskDescription: (projectId: string, taskId: string, expectedVersion?: string) =>
      port.readTaskDescription?.(projectId, taskId, expectedVersion) ?? Promise.reject(new Error("Full descriptions are unavailable.")),
    /** The files of a saved task, read when its page opens. Nothing here when this backend keeps none. */
    async readTaskAttachments(taskId: string) {
      const task = index().byId.get(taskId)?.task;
      const cached = initialFiles.get(taskId);
      if (task?.executionId && cached?.executionId === task.executionId && cached.projectId === task.projectId) return cached.files.slice();
      const files = await port.readTaskAttachments?.(taskId) ?? [];
      const current = index().byId.get(taskId)?.task;
      if (task?.executionId && current?.executionId === task.executionId && current.projectId === task.projectId
          && files.every(file => typeof file === "string" || "sha256" in file)) {
        initialFiles.set(taskId, { executionId: task.executionId, projectId: task.projectId, files: files.slice() });
        if (initialFiles.size > 32) initialFiles.delete(initialFiles.keys().next().value!);
      }
      return files;
    },
    /** Files just attached go to the machine once and come back as references. A backend with no machine keeps the bytes in the draft. */
    uploadAttachments: (files: Attachment[]): Promise<AttachmentInput[]> => port.uploadAttachments ? port.uploadAttachments(files) : Promise.resolve(files),
    canSavePastedProjectFile: () => !!port.savePastedProjectFile && can("workspace.paste_project_file"),
    savePastedProjectFile: (projectId: string, checkoutId: string, taskId: string | undefined, text: string) =>
      port.savePastedProjectFile && can("workspace.paste_project_file")
        ? port.savePastedProjectFile(projectId, checkoutId, taskId, text)
        : Promise.reject(new Error("Saving pasted text to a checkout needs the local Workspace app.")),
    /** One saved file's bytes, read only when it is opened. */
    readAttachment: (file: AttachmentRef) => port.readAttachment ? port.readAttachment(file) : Promise.reject(new Error("This file can only be opened on the machine that keeps it.")),
    /** Whether this shell can save a copy of an attachment at all. */
    canSaveAttachment: () => !withheld.has(SAVE_ATTACHMENT),
    saveAttachment: (file: Attachment) => { if (withheld.has(SAVE_ATTACHMENT)) return Promise.reject(new Error(COPY.notOffered)); if (port.saveAttachment) return track(port.saveAttachment(file)); downloadAttachment(file); return Promise.resolve({ path: null }); },
    pickFolder: () => withheld.has(FEATURES.pickFolder) ? Promise.resolve(null) : track(port.pickFolder?.() ?? Promise.resolve(null)),
    /** The local machine's remote access, when its service offers it; otherwise a refusal in words. */
    remoteAccess: <O extends RemoteOperation>(operation: O, message: RemoteRequests[O]): Promise<RemoteStatus> => port.remoteAccess && can(FEATURES.remoteAccess) ? port.remoteAccess.call(operation, message) : Promise.reject(new Error("Remote access is not available in this build.")),
    watchRemoteAccess: (listener: () => void) => port.remoteAccess?.watch(listener) ?? (() => {}),
    /** The machine's open sudo password prompts; null when its service has none. The password is sent once and never kept. */
    watchSudoPrompts: port.sudoPrompts?.watch ? (listener: () => void) => port.sudoPrompts!.watch!(listener) : undefined,
    watchOwnerActions: port.ownerActions?.watch ? (listener: () => void) => port.ownerActions!.watch!(listener) : undefined,
    sudoPrompts: () => port.sudoPrompts ? port.sudoPrompts.list() : Promise.resolve(null),
    rememberSudo: (id: string, password: string, hours: 1 | 3 | 8 | 24) => port.sudoPrompts?.remember?.(id, password, hours) ?? Promise.reject(new Error(COPY.notOffered)),
    useSavedSudo: (id: string) => port.sudoPrompts?.useSaved?.(id) ?? Promise.reject(new Error(COPY.notOffered)),
    answerSudo: (promptId: string, password: string) => port.sudoPrompts ? port.sudoPrompts.answer(promptId, password) : Promise.reject(new Error(COPY.notOffered)),
    cancelSudo: (promptId: string) => port.sudoPrompts ? port.sudoPrompts.cancel(promptId) : Promise.reject(new Error(COPY.notOffered)),
    /** Access the machine's tasks lack (sign-ins, sudo); null when its service has none. A token is sent once and never kept. */
    ownerActions: () => port.ownerActions ? port.ownerActions.list() : Promise.resolve(null),
    actOwner: (projectId: string, actionId: string, action: OwnerActionVerb) => port.ownerActions ? port.ownerActions.act(projectId, actionId, action) : Promise.reject(new Error(COPY.notOffered)),
    ownerToken: (projectId: string, actionId: string, token: string) => port.ownerActions ? port.ownerActions.token(projectId, actionId, token) : Promise.reject(new Error(COPY.notOffered)),
    openSignIn: (actionId: string) => port.ownerActions?.openSignIn ? port.ownerActions.openSignIn(actionId) : Promise.reject(new Error(COPY.notOffered)),
    canOpenSignIn: () => !!port.ownerActions?.openSignIn,
    /** A sprint's live graph as last read, or undefined before any screen asked for it. */
    liveGraph: (sprintId: string): LiveGraphState | undefined => graphs().get(sprintId),
    /** Reads the live graph when `key` (what the screen shows) differs from the last read's, or the last read failed. */
    readLiveGraph: (sprintId: string, key: string | null = null, force = false) => readGraph(sprintId, key, force),
    /**
     * One owner edit of a live graph, sent once with the revision the owner saw. Whatever its answer, the graph is read again
     * at once: a refusal or a lost answer never leaves the old revision on screen as if it were current.
     */
    editLiveGraph: async (edit: SprintGraphEdit): Promise<SprintGraphWrite> => {
      if (!port.sprintGraph) return { outcome: "refused", code: "not_available", message: COPY.notOffered };
      const held = graphs().get(edit.sprintId);
      let result: SprintGraphWrite;
      try { result = await track(port.sprintGraph.edit(edit)); } catch { result = { outcome: "unknown" }; }
      if (result.outcome !== "unchanged" && held) putGraph(edit.sprintId, { ...held, status: "loading" });
      await readGraph(edit.sprintId, held?.key ?? null, true);
      return result;
    },
    /** Null when this backend has no folder search. */
    searchDirectories: (request: Parameters<NonNullable<WorkspacePort["searchDirectories"]>>[0]) => port.searchDirectories?.(request) ?? Promise.resolve(null),
    cancelDirectorySearch: (machineId: string, session: string) => port.cancelDirectorySearch?.(machineId, session) ?? Promise.resolve(),
    discoverMcp: port.discoverMcp,
    machineAction: (op: "workflow.describe" | "maintenance" | "engine.connection" | "native.engine_login", params: Record<string, unknown>) => track(port.machineAction?.(op, params) ?? Promise.reject(new Error("This action needs the local desktop service."))),
    version: (key: string) => versions.get(key) ?? null,
    /** The time figures start from, plus the real time since the app opened, so stamps and elapsed figures move on. */
    clock: () => now + (Date.now() - opened),
    clearReceipt: () => setReceipt(null),
    readTaskPlan: port.readTaskPlan?.bind(port),
    readWorkerAttempt: port.readWorkerAttempt?.bind(port),
    readVerificationRun: port.readVerificationRun?.bind(port),
    readWorkerActivity: (taskId: string, workerId: string, cursor?: string, attemptId?: string) => {
      if (!port.readWorkerActivity) return Promise.reject(new Error("Older activity is not available on this machine."));
      return track(port.readWorkerActivity(taskId, workerId, cursor, attemptId));
    },
    readTaskFileDiff: port.readTaskFileDiff?.bind(port),
    readCheckoutFileDiff: port.readCheckoutFileDiff?.bind(port),
    readEditDiff: port.readEditDiff?.bind(port),
    readCommandOutput: port.readCommandOutput?.bind(port),
    readStepText: port.readStepText?.bind(port),
    /** Reads a task's conversation again after a read that did not complete. */
    retryHistory: (taskId: string) => port.retryHistory?.(taskId),
    rememberConversation: (projectId: string, taskId: string, executionId: string, rowId?: string) =>
      port.rememberConversation?.(projectId, taskId, executionId, rowId),
    /**
     * Whether a facts read for this task's screen has arrived: its workers, result and messages are then what the machine
     * says, and an empty list means none. Null when this port does not say which tasks a facts read was for, so nothing waits.
     */
    expectsConversationRead: firstViewPort.readsConversation === true,
    factsShown: (projectId: string, taskId: string): boolean | null => {
      const scoped = firstViewPort.scopesFacts?.();
      if (scoped === null) return false; // Capabilities haven't been negotiated yet.
      if (!scoped) return null;
      const read = factsScoped().get(projectId);
      // Read for this execution: readiness never carries over into a new one.
      return !!read?.has(taskId) && read.get(taskId) === (projected().tasks.find(t => t.id === taskId)?.executionId ?? null);
    },
    /** Reads again what a task's screen first waits for (its conversation, questions and facts), after that did not finish. */
    retryFirstView: (projectId: string, taskId: string) => { firstViewPort.retryFirstView?.(taskId); void self.refreshProjectFacts(projectId, false, taskId); },
    /** Reads the next older part of a conversation of which only the latest part is held. */
    loadEarlierHistory: (taskId: string, showAllTools?: () => boolean) => port.loadEarlierHistory?.(taskId, showAllTools),
    loadLaterHistory: (taskId: string, latest?: boolean) => port.loadLaterHistory?.(taskId, latest),
    readReport: (taskId: string, reportId: string, cursor?: string) => {
      if (!port.readReport) return Promise.reject(new Error("Reports are not available on this machine."));
      return track(port.readReport(taskId, reportId, cursor));
    },
    readReportTitle: (taskId: string, reportId: string) => port.readReport?.(taskId, reportId, undefined, 1),
    readHistoricalResult: (scope: ResultTextRead, cursor: string) => {
      if (!port.readHistoricalResult) return Promise.reject(new Error("Historical result text is unavailable."));
      // The fold remains operable while a page is in flight so it can be dismissed.
      return port.readHistoricalResult(scope, cursor);
    },
    /** Reads one file of a checkout into its record, so the Code view and search can show it. */
    async loadSource(projectId: string, checkoutId: string, file: string) {
      const read = await port.readFile?.(checkoutId, file).catch(() => null);
      if (typeof read?.text === "string") rememberSource(projectId, checkoutId, file, read.text);
    },
    rememberSource,
    /** A port with no writes has no editor, and Code stays a viewer. */
    codeLease: withheld.has(FEATURES.editFiles) ? undefined : port.codeLease,
    codeLanguage: () => can(CODE_LANGUAGE) ? port.codeLanguage : undefined,
    canEdit: () => !!port.codeLease && can(FEATURES.editFiles),
    readFile: (checkoutId: string, file: string): Promise<FileRead> => port.readFile?.(checkoutId, file) ?? Promise.resolve({ text: null }),
    /** A commit or pull request text written from the task's changes, or null when this port has none. */
    draftIntegrationText: (request: IntegrationTextRequest): Promise<IntegrationText | null> => port.draftIntegrationText?.(request).catch(() => null) ?? Promise.resolve(null),
    draftCheckoutCommit: (request: Parameters<NonNullable<WorkspacePort["draftCheckoutCommit"]>>[0]) => port.draftCheckoutCommit?.(request).catch(() => null) ?? Promise.resolve(null),
    draftPushSummary: (request: Parameters<NonNullable<WorkspacePort["draftPushSummary"]>>[0]) => port.draftPushSummary?.(request).catch(() => null) ?? Promise.resolve(null),
    /** The task side chat, or undefined where this port has none. It changes nothing the store holds. */
    sideChat: port.sideChat,
    settingsAssistant: port.settingsAssistant,
    resultQa: port.resultQa,
    readReleaseLog: port.readReleaseLog,
    readBranch: port.readBranch,
    projectRelease: port.projectRelease,
    /** The MCP catalog and its install wizard, or undefined where this port has none. Its drafts are never held here. */
    marketplace: (port as { marketplace?: MarketplacePort }).marketplace,
    /** Bytes of one picture, video or sound; a port without them shows the file as not viewable. */
    readMedia: (checkoutId: string, file: string): Promise<FileRead> => port.readMedia?.(checkoutId, file) ?? Promise.resolve({ text: null, reason: "Viewing this file is not available here." }),
    /** The project's own skills for a composer's `/` list; null when this port has no such read or it failed. */
    listProjectSkills: (projectId: string): Promise<ProjectSkills | null> => port.listProjectSkills?.(projectId).catch(() => null) ?? Promise.resolve(null),
    /** One level of checkout folders for Code's tree. A port without it lists nothing beyond the repository snapshot. */
    listFolders: async (checkoutId: string, request: FolderListRequest): Promise<FolderListing> => {
      const read = await port.listFolders?.(checkoutId, request);
      return { overview: read?.overview ?? null, folders: Array.isArray(read?.folders) ? read.folders : [] };
    },
    dispatch(command: WorkspaceCommand, opts: { quiet?: boolean } = {}): Promise<CommandReceipt> {
      const settle = (result: CommandReceipt) => {
        // A result that moved on is followed by a fresh read at once: the screen shows the new version's Accept, not an error strip.
        if (command.type === "accept_result") setAcceptanceIssue(result.ok || result.outcome === "stale_result" ? null : { taskId: command.taskId, message: result.message });
        if (!opts.quiet) setReceipt(result); return result;
      };
      // However it was pressed, one action runs once: a repeat joins the one already under way.
      const key = commandKey(command), joined = running.get(key);
      if (joined) return joined;
      const id = requestId();
      // A message reads where it was sent from the press on; its receipt only says whether it arrived.
      sends.begin(id, command);
      if (!can(capabilityOf(command.type))) { const refused: CommandReceipt = { requestId: id, ok: false, outcome: "unsupported", message: COPY.notOffered }; sends.settle(id, refused); return Promise.resolve(settle(refused)); }
      // Owner text is local, not a machine projection. Publish it before a same-tick Commit.
      if (command.type === "git_draft") {
        checkoutDrafts.set(command.checkoutId, command.message);
        repoPresentations = new WeakMap();
        const held = [...facts.values()].find(f => f.repo?.checkouts.some(c => c.id === command.checkoutId));
        if (held) installFacts(held); else setProjected(current => current);
      }
      const envelope: CommandEnvelope = { requestId: id, operation: command.type, expectedVersion: latest, payload: command };
      const runFromHold = command.type === "run_sprint"
        ? projected().sprints.find(s => s.id === command.sprintId)?.automaticQueue?.holdId
        : undefined;
      const showPending = Object.hasOwn(REQUESTING, command.type);
      const answerBindings = command.type === "answer_decision" || command.type === "answer_planning"
        ? new Map(untrack(projected).sessions.flatMap(s => s.decisions.filter(isOpen).map(d => [d.id, d.draftBinding] as const)))
        : undefined;
      const work = port.command(envelope).catch((): CommandReceipt => ({ requestId: id, ok: false, outcome: "unknown_outcome", message: UNKNOWN_OUTCOME })).then(result => {
        // A title job only starts: it changes nothing a read could confirm now. The task shows its description label until
        // the job ends, and then the port rereads that project (an ordinary refresh, never "Updating confirmed state").
        const background = command.type === "generate_title" || command.type === "generate_sprint_title";
        if (!background) actionEpoch++;
        if (result.ok) setProjected(state => ({ ...state,
          projects: command.type === "set_project_profile" ? state.projects.map(p => p.id === command.projectId ? { ...p, profile: command.profile } : p) : state.projects,
          tasks: command.type === "rename_task" ? state.tasks.map(t => t.id === command.taskId ? {...t,title:command.title} : t) : state.tasks,
          sprints: state.sprints.map(s => {
            if (!("sprintId" in command) || s.id !== command.sprintId) return s;
            if (command.type === "rename_sprint") return {...s,title:command.title};
            if (command.type === "run_sprint") {
              // The patch receipt acknowledges a start, not a hold published by a later scheduler pass.
              const hold = s.automaticQueue?.holdId;
              if (s.queueState === "paused" && hold && hold !== runFromHold) return s;
              return {...s,queueState:"running",pauseReason:null};
            }
            if (command.type === "pause_sprint") return {...s,queueState:"paused",pauseReason:"Paused by you"};
            if (command.type === "set_run_mode") return {...s,runMode:command.runMode};
            return s;
          }),
        }));
        // A partial batch is acknowledged only locally by the real port. It
        // must remain visible as an open question until the final batch is
        // recorded by the machine.
        if (result.ok && result.outcome !== "local" && answerBindings) rememberAnswered(command, answerBindings);
        if (port.mode === "real" && command.type === "create_task" && !command.sprintId
            && result.ok && result.outcome === "recorded" && result.requestId === id && result.entityId) {
          setDraftSave({ requestId: id, projectId: command.projectId, taskId: result.entityId });
        }
        if (result.ok && command.type === "create_sprint" && result.entityId && !projected().sprints.some(s => s.id === result.entityId)) setAwaitingSprints(held => new Map(held).set(result.entityId!, command.projectId));
        if (result.ok && command.type === "git_commit" && checkoutDrafts.get(command.checkoutId) === command.message) {
          checkoutDrafts.delete(command.checkoutId);
          repoPresentations = new WeakMap();
        }
        if (command.type === "delete_sprint" && result.ok) {
          // This is the service's confirmed deletion, not an optimistic project refresh.
          deletions.set(command.sprintId, new Set(result.deletedTaskIds ?? []));
          setProjected(state => state);
        }
        // An acknowledgement is not a projection. Reconciliation never holds its button busy.
        if (port.mode === "real" && result.outcome !== "local" && !background) {
          setSyncing(true);
          const projectId = ("projectId" in command && command.projectId)
            || ("taskId" in command && state().tasks.find(t => t.id === command.taskId)?.projectId)
            || ("sprintId" in command && state().sprints.find(s => s.id === command.sprintId)?.projectId)
            || ("checkoutId" in command && state().repos.find(r => r.checkouts.some(c => c.id === command.checkoutId))?.projectId);
          const registryChange = ["add_project","activate_project","rename_project","remove_project"].includes(command.type);
          void refresh(registryChange ? undefined : projectId || undefined, true);
          // A refusal that says the displayed state is stale is followed at once by a fresh read of the project's facts.
          if (!result.ok && projectId) {
            if (command.type === "integrate" && result.outcome === "review_required") {
              // Integration can merge the target into the source before requiring review.
              void self.refreshProjectFacts(projectId, true, command.taskId);
            } else if (STALE_STATE_REFUSALS.has(result.outcome)) void self.refreshProjectFacts(projectId, false);
          }
        }
        sends.settle(id, result);
        return settle(result);
      }).finally(() => {
        running.delete(key);
        if (showPending) setPendingRequests(held => { const next = new Map(held); next.delete(key); return next; });
      });
      running.set(key, work);
      if (showPending) setPendingRequests(held => new Map(held).set(key, command));
      return track(work);
    },
  };
  return self;
}
/** Receipt outcomes that mean the owner acted on a state that has moved on. */
const STALE_STATE_REFUSALS = new Set(["task_not_paused", "task_paused", "stale_version", "stale_epoch", "task_not_resumable", "pause_settling", "stale_result"]);
export type WorkspaceStore = ReturnType<typeof createWorkspaceStore>;
