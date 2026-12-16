import { isOpen } from "./invariants";
import type { McpServer, ConnectResult } from "./index";
import type { Acceptance, Activity, EditDiffRef, EditDiffPage, CommandOutput, CommandOutputRead, Decision, EngineWeeklyUsage, LiveSprintGraph, Machine, Message, Project, ProjectRepo, SessionOptions, Sprint, Task, TaskChanges, TaskSession, TimelineEntry, Worker, WorkspaceCommand, WorkspaceState } from "./types";

/** A label only. An opaque saved result version must not be printed as an ordinal. */
export const acceptedVersionSuffix = (acceptance?: Acceptance | null): string => {
  const number = acceptance?.displayVersion ?? (typeof acceptance?.version === "number" ? acceptance.version : undefined);
  return number === undefined ? "" : ` v${number}`;
};

/**
 * The one seam between the presentation and any backend. A screen sends intents and reads projections; it never changes
 * state itself. `real` is the machine service. `demo` is the labelled simulation and only ever comes from the demo entry.
 */
export type PortMode = "real" | "demo";
export type PortConnection = { state: "connecting" | "connected" | "disconnected" | "unavailable"; reason: string | null; at: number | null };
/** `everything` is for the demo entry, where every control is simulated. A real port lists what it can do. */
export type PortCapabilities = { everything: boolean; operations: string[] };

/** One project's confirmed facts, as they replace what was shown for that project. */
export type ProjectSlice = { project: Project; tasks: Task[]; sessions: TaskSession[] };
/** A confirmed snapshot. `version` is a decimal string, and a store installs only a newer one.
 * `standIn`: a project's empty placeholder (not activated, or its Cortex away), not a read of what it holds. A real read of a project with
 * no task yet is at version "0" too, so the version alone never tells the two apart. */
export type ProjectionUpdate = { kind: "projection"; version: string; standIn?: true } & ({ scope: "workspace"; state: WorkspaceState } | { scope: "project"; slice: ProjectSlice; generation?: string; patchedTaskIds?: readonly string[] });
/** What the owner decided about a task. The runtime knows nothing of these, so they come from the machine and sit over its facts. */
export type TaskOverlay = Partial<Pick<Task, "title" | "titleState" | "projectReleaseQualification" | "releaseQualification" | "acceptance" | "reviewActions" | "integrationFacts" | "closedAs" | "doneAt" | "archive" | "archiveHold" | "targetBranch" | "sprintId" | "dependencies" | "integration" | "notVerifiedByCortex" | "purgeBlocker" | "work" | "checkout" | "checkoutBranch" | "checkoutBranchSelection" | "settings" | "result" | "conflict" | "merge" | "resolvedBy" | "writeDenials" | "spend" | "reworkAvailable" | "resultReworkAvailable" | "reworkUnavailableReason" | "reworkWarnings" | "reworkVersion" | "reworkOwnerEpoch" | "reworkExecutionId" | "sprintRoute" | "workerPlan" | "workerPlanSummary">> & {
  draftPending?: Task["draftPending"];
  status?: "ready_to_merge" | "done"; automaticReady?: boolean; planning?: boolean; purged?: boolean; retiredPlanner?: boolean;
  /** Latest coordinator attempt clock and reported usage, read with task facts. */
  coordinatorMetrics?: Pick<TaskSession["coordinator"], "elapsedMs" | "runningSince" | "usage">;
  /** The runtime's own verification commands: no worker owns them. */
  verificationCommands?: Activity[];
  verificationRuns?: TaskSession["verificationRuns"];
  /** Owner reopen generation. An older result's presentation facts cannot cross it. */
  reworkEvent?: string;
};
/**
 * One project's facts from the machine itself: Git, workers and owner decisions. They move on their own, without the
 * runtime's project version moving, so they are not a projection and each read replaces the last.
 */
export type ProjectFacts = { hasGit?: boolean; /** The project's own settings profile; null or absent follows the global default. */ profile?: string | null; projectId: string; openBranch: string; defaultBranch: string; repo: ProjectRepo | null; workers: Worker[]; reviews: TaskChanges[]; overlays: Record<string, TaskOverlay>; sprints: Sprint[];
  /** What the owner said or queued in this app. The runtime keeps no owner messages a screen can read back. */
  messages?: Message[];
  /** Answers kept for a batch of questions, which the machine takes only as a whole. By decision. */
  heldAnswers?: Record<string, string>;
  /** Why Cortex is not working for this project now, when it is not. */
  issue?: string | null;
  /** When the port numbers its reads: this read's place in the order the reads began. Facts that began earlier never
   *  replace facts that began later. Absent, facts arriving during a coherent read cause another read instead. */
  readOrder?: number };
/** The machine's own background fetch of the engines' model lists: still running, and the connections whose fetch ended without a list. */
export type CatalogueState = { running: boolean; failed: { connectionId: string; reason: string }[] };
/**
 * What the machine reports about itself. `machine.facts` carries the settings the first screen needs (config, connections,
 * engine usage, the composer's options); `machine.overview` carries only the storage, retention, worktree, version, GitHub CLI
 * and maintenance fields, and omits `engineUsage` and `options`, which an update then leaves as they were.
 */
export type MachineFacts = { machineId: string; patch: Partial<Machine>; engineUsage?: EngineWeeklyUsage[]; options?: SessionOptions; catalogue?: CatalogueState };
/** One verified conversation for an already installed project version and execution. */
export type ConversationUpdate = { kind: "conversation"; projectId: string; executionId: string; version: string; confirmedAt?: number;
  conversation: Pick<TaskSession, "taskId" | "timeline" | "decisions" | "historyRead" | "historyEarlier" | "historyLater"> & {
    conversationRead?: {state:"ready"} | TaskSession["historyRead"]; orderedConversation?: boolean;
  };
};
export type RepositoryReadState = { status: "loading" } | { status: "error"; message: string }
  | { status: "loaded" | "not-a-repository"; repo: ProjectRepo; openBranch: string; defaultBranch: string };
export type RepositoryUpdate = { kind: "repository"; projectId: string; read: RepositoryReadState };
export type PortUpdate = RepositoryUpdate | { kind: "preview"; slice: ProjectSlice; facts: ProjectFacts } | { kind: "enrichment"; update: ProjectionUpdate } | { kind: "project_state"; project: Project; issue: string | null; cause?: string | null } | { kind: "project_migration"; projectId: string; active: boolean } | { kind: "delta"; update: ProjectionUpdate } | { kind: "registry"; projectIds: string[] } | ProjectionUpdate | { kind: "connection"; connection: PortConnection } | { kind: "facts"; facts: ProjectFacts } | { kind: "machine"; facts: MachineFacts }
  /** One recorded message whose saved card could not be settled: the reopen was refused (a confirmed no-op) or its
   *  outcome is unknown. The message itself is sent; this carries no service code or wire text to show. */
  | { kind: "saved_card_unreconciled"; projectId: string; taskId: string; requestId: string; outcome: "refused" | "unknown" }
  /** With `projectId`: that project's events arrived, so its tasks and facts are read again. Without: what the machine can
   *  do changed (a resubscribe, a registry change), so everything is read again. */
  | { kind: "refresh"; projectId?: string; full?: true } | ConversationUpdate | { kind: "conversation_evicted"; projectId: string; taskId: string; executionId: string };

export type CommandEnvelope = {
  requestId: string; operation: WorkspaceCommand["type"];
  /** The version the owner was looking at when they acted. */
  expectedVersion: string | null;
  payload: WorkspaceCommand;
};
/** That a command was recorded. It is not the new state: the screen changes only when a projection confirms it. */
/**
 * What a screen on view shows of a project: its facts, a Git screen (Git, Worktrees, Code, Changes, the merge dialog: Git is
 * also reread on the visible refresh), or a Git status line such as the title band's Git button (Git is read with the facts,
 * on events, on return to the window and after the owner's own action, never on a timer).
 */
export type GitInterest = "facts" | "git" | "status";
export type CommandReceipt = { requestId: string; ok: boolean; outcome: string; message: string; entityId?: string; entityVersion?: string; deletedTaskIds?: string[]; keptPaths?: string[]; worktreeCleanupNotice?: boolean;
  /** A confirmed squash that waits for another task's files, as fields the screens word themselves. */
  queuedSquash?: { target: string; holder: string; holderTitle: string; files: number };
  /** A Finish that brought a moved target into the task branch; `merges` says the armed confirmation merges by itself. */
  updatingTarget?: { target: string; merges: boolean } };

/** One folder the machine found. `git` says a `.git` is there. */
export type DirectoryEntry = { path: string; git: boolean };
/** What a machine found for the text typed. `complete` is false when a limit ended the walk, and `cancelled` when a newer search took over. */
export type DirectorySearch = { query: string; home: string; entries: DirectoryEntry[]; complete: boolean; cancelled?: boolean };

/**
 * `fresh` bypasses repository cache age; `full` rereads all projects even after event invalidations were consumed.
 * `machine.overview` is read on demand, when a screen that shows its fields opens; startup never asks for it.
 */
export type QueryParameters = { "capabilities.get": Record<string, never>; "project.snapshot": { projectId?: string; full?: boolean }; "project.facts": { projectId?: string; taskId?: string; fresh?: boolean; git?: boolean; onOpen?: boolean }; "machine.facts": Record<string, never>; "machine.overview": Record<string, never> };
export type QueryResults = { "capabilities.get": PortCapabilities; "project.snapshot": ProjectionUpdate[]; "project.facts": ProjectFacts[]; "machine.facts": MachineFacts[]; "machine.overview": MachineFacts[] };
export type QueryOperation = keyof QueryResults;

export type BranchRead = { branch: string; headSha: string; commits?: import("./types").Commit[]; directory?: string; entries?: Array<{ name: string; path: string; kind: "file" | "directory" | "symlink" | "submodule" }>; path?: string; text?: string | null };

export type ResultTextRead = { projectId: string; taskId: string; executionId: string; sourceEventId: string };
export type ResultTextPage = { text: string; cursor: string; nextCursor: string | null; totalCharacters: number };

export interface WorkspacePort {
  /** Read an exact local branch without changing any checkout. */
  readBranch?(projectId: string, branch: string, location: { directory?: string; file?: string; headSha?: string }): Promise<BranchRead>;
  readonly mode: PortMode;
  /** True while the port reads each project's facts apart from its board and may deliver either late, project by project (a list built from one before the other would reshuffle). */
  readonly readsFacts?: boolean;
  /** Private owner maintenance input is never retained in command history or receipts. */
  machineAction?(op: "workflow.describe" | "maintenance" | "engine.connection" | "native.engine_login", params: Record<string, unknown>): Promise<Record<string, unknown>>;
  query<O extends QueryOperation>(operation: O, parameters: QueryParameters[O]): Promise<QueryResults[O]>;
  command(envelope: CommandEnvelope): Promise<CommandReceipt>;
  subscribe(listener: (update: PortUpdate) => void): () => void;
  /** Desktop owner only. Omit offset for a preview, otherwise read retained bytes from that offset. */
  readTaskFileDiff?(projectId: string, taskId: string, path: string): Promise<{ file?: import("./types").FileDiff; reason?: string }>;
  readCheckoutFileDiff?(projectId: string, checkoutId: string, path: string): Promise<import("./types").GitFile[]>;
  readEditDiff?(request: EditDiffRef & { projectId: string; taskId: string; path: string; offset?: number }): Promise<EditDiffPage>;
  readCommandOutput?(request: CommandOutputRead): Promise<CommandOutput>;
  /** The whole text of one conversation row a compact conversation read left tool output out of (`rowSeq` of its step): its full input, output and edit text. Rejects when the row cannot be read. */
  readStepText?(projectId: string, taskId: string, rowSeq: number): Promise<string>;
  /** One file of a checkout, read when it is opened. A port with no files has none. */
  /** With a project, a stored environment value is kept from that project's registry instead of the machine's. */
  discoverMcp?(server: McpServer, projectId?: string | null): Promise<ConnectResult>;
  takeDroppedFiles?(): Promise<import("./types").Attachment[]>;
  /** Complete saved text, read only for the open detail or editor. An expected version binds a draft read to its edit base. */
  readTaskDescription?(projectId: string, taskId: string, expectedVersion?: string): Promise<string>;
  /** A saved task's files, fetched on demand rather than duplicated in every board snapshot. */
  readTaskAttachments?(taskId: string): Promise<import("./types").AttachmentInput[]>;
  /** Uploads files the owner just attached, once; every later command carries the references it answers. */
  uploadAttachments?(files: import("./types").Attachment[]): Promise<import("./types").AttachmentRef[]>;
  /** Writes confirmed pasted text to the selected local checkout and returns its relative path. */
  savePastedProjectFile?(projectId: string, checkoutId: string, taskId: string | undefined, text: string): Promise<{path: string; size: number; sha256: string}>;
  /** One saved file's bytes, read only to show or save it. */
  readAttachment?(file: import("./types").AttachmentRef): Promise<import("./types").Attachment>;
  readClipboardImage?(): Promise<import("./types").Attachment[]>;
  /** Saves one attachment where the owner picks, through the system's save dialog. A path of null means the owner cancelled. */
  saveAttachment?(file: import("./types").Attachment): Promise<{ path: string | null }>;
  /** The system's folder chooser. Null when the owner cancelled. */
  pickFolder?(): Promise<string | null>;
  /** Folders on one machine for the text the owner typed. A newer search in the same session replaces the one before it. */
  searchDirectories?(request: { machineId: string; session: string; query: string; limit?: number }): Promise<DirectorySearch>;
  cancelDirectorySearch?(machineId: string, session: string): Promise<void>;
  readTaskPlan?(taskId: string, historyCursor?: number): Promise<NonNullable<TaskSession["plan"]> | null>;
  readWorkerAttempt?(taskId: string, workerId: string, attemptId?: string): Promise<Worker | null>;
  readVerificationRun?(taskId: string, runId: string | null, cursor?: string): Promise<{commands: Activity[]; nextCursor: string | null}>;
  readWorkerActivity?(taskId: string, workerId: string, cursor?: string, attemptId?: string): Promise<Pick<Worker, "activity" | "activityCursor" | "messages">>;
  readReport?(taskId: string, reportId: string, cursor?: string, limit?: number): Promise<import("@cortex/workspace-contract").ReportPage>;
  /** One bounded page from an exact publication in the task's retained Conversation. */
  readHistoricalResult?(scope: ResultTextRead, cursor?: string): Promise<ResultTextPage>;
  /** Retry a Git snapshot without rereading the board. The answer arrives as a project-scoped update. */
  retryRepository?(projectId: string): void;
  /** Reads one task's retained conversation again now, after a read that did not complete. The result arrives as an update. */
  retryHistory?(taskId: string): void;
  /** A closed conversation should reopen at this retained row, or at its end when omitted. */
  rememberConversation?(projectId: string, taskId: string, executionId: string, rowId?: string): void;
  /** Reads the next older part of a task's conversation, when only its latest part is held (`historyEarlier`). The rows
   *  arrive as an update and are put before the ones held; a failed read says so on `historyEarlier`. The optional
   *  tool view tells the reader whether a fold of only runtime steps will be shown. */
  loadEarlierHistory?(taskId: string, showAllTools?: () => boolean): void;
  loadLaterHistory?(taskId: string, latest?: boolean): void;
  /**
   * A screen on view shows one project's facts (`facts`: workers, reviews, queued messages) or its Git data (`git`: the
   * repository snapshot, task diffs, branches). The port reads only what some screen holds interest in; the returned
   * function releases it. `taskId` names the task the screen shows: while a project has interest, its facts carry worker
   * rows only for such tasks. A port that reads nothing in the background has no such registry.
   */
  interest?(projectId: string, kind: GitInterest, taskId?: string, conversation?: boolean): () => void;
  /** A screen on view shows the machine overview (storage, retention, version); it is reread only while one does. */
  watchOverview?(): () => void;
  /**
   * Settles once every board or facts read that `query` stopped waiting for has delivered its late result as an update
   * (or failed). A port whose queries always carry their whole result has none.
   */
  presented?(): Promise<void>;
  /**
   * The local machine's remote access (`remote.*`), when its service advertises it (`FEATURES.remoteAccess`). Each call
   * answers the whole new status. `watch` tells when the service says the status changed.
   */
  remoteAccess?: {
    call<O extends import("./remote").RemoteOperation>(operation: O, message: import("./remote").RemoteRequests[O]): Promise<import("./remote").RemoteStatus>;
    watch(listener: () => void): () => void;
  };
  /**
   * The machine's open sudo password prompts (`askpass.*`), when its service advertises them. `list` answers null from a
   * service without them. The password goes to the machine once and is not kept by the port.
   */
  sudoPrompts?: {
    list(): Promise<import("./sudo").SudoPrompts | null>;
    /** Tells when a prompt opened or closed, so `list` is read then and not on a short timer. Absent where the port cannot be told. */
    watch?(listener: () => void): () => void;
    answer(promptId: string, password: string): Promise<void>;
    remember?(promptId: string, password: string, hours: 1 | 3 | 8 | 24): Promise<void>;
    useSaved?(promptId: string): Promise<void>;
    cancel(promptId: string): Promise<void>;
  };
  /**
   * Access the machine's tasks lack and only the owner can give (`owner_actions.*`), when its service advertises them. `list`
   * answers null from a service without them. A token goes to the machine once and is not kept by the port.
   */
  ownerActions?: {
    list(): Promise<import("./owner-actions").OwnerActions | null>;
    /** Tells when the open actions may have changed, so `list` is read then and not on a short timer. Absent where the port cannot be told. */
    watch?(listener: () => void): () => void;
    act(projectId: string, actionId: string, action: import("./owner-actions").OwnerActionVerb): Promise<import("./owner-actions").OwnerActionReply>;
    token(projectId: string, actionId: string, token: string): Promise<import("./owner-actions").OwnerActionReply>;
    /** Opens a machine MCP sign-in in the computer's browser (desktop only; absent elsewhere). */
    openSignIn?(actionId: string): Promise<void>;
  };
  readFile?(checkoutId: string, file: string): Promise<FileRead>;
  /** A commit message or pull request text the machine wrote from the task's real changes. Null when none could be had; the caller keeps its own text. */
  draftIntegrationText?(request: IntegrationTextRequest): Promise<IntegrationText | null>;
  /** Read-only draft from staged changes, or all changes when nothing is staged. */
  draftCheckoutCommit?(request: { checkoutId: string }): Promise<IntegrationText | null>;
  /** Read-only draft from local commits absent from the selected destination's tracking information. */
  draftPushSummary?(request: { checkoutId: string; remote: string; branch: string }): Promise<IntegrationText | null>;
  /** One picture, video or sound of a checkout as bytes, for viewing only. Its type comes from its name. */
  readMedia?(checkoutId: string, file: string): Promise<FileRead>;
  /**
   * The project's own skills (`.agents/skills`, `.claude/skills`, `.codex/skills`): names, project-relative paths and short
   * descriptions, never a body. Read when a composer's `/` list first opens for that project.
   */
  listProjectSkills?(projectId: string): Promise<ProjectSkills>;
  /**
   * One level of each named checkout folder for the Code tree (`""` is the checkout itself), and with `overview` what the
   * repository snapshot's tree leaves out (ignored files, top-most ignored and untracked folders), never walked into.
   * Read only when Code asks: on open, on its refresh and when the owner expands a folder.
   */
  listFolders?(checkoutId: string, request: FolderListRequest): Promise<FolderListing>;
  /** Writes the owner's text only over the revision they last saw. A port with no writes has no editor. */
  saveFile?(checkoutId: string, file: string, text: string, revision: string | null): Promise<FileSaveResult>;
  /**
   * A created sprint's live graph, read and edited by the desktop owner only (`product.sprint` `live_graph`, `set_dependency`,
   * `move_priority`). `read` throws when the machine could not be asked; a service without this graph answers `unsupported`,
   * and its sprints stay read-only. An edit names the revision the owner saw and is sent once: `unknown` means the answer was
   * lost, so the graph is read again before any other edit.
   */
  sprintGraph?: {
    read(sprintId: string): Promise<SprintGraphRead>;
    edit(edit: SprintGraphEdit): Promise<SprintGraphWrite>;
  };
  /**
   * The task side chat (`product.task` `side_question`, `side_chat_poll`, `side_chat_history`, `side_chat_clear`): the owner's
   * questions about one task, answered by a read-only session on the task's coordinator route or a picked model. Nothing it
   * does reaches the task, its conversation or its store; the machine keeps the history in its own private state.
   * `ask` answers the entry it started or the refusal; `poll` reads one entry again, null when it could not be read.
   */
  sideChat?: SideChatPort;
  /**
   * The machine's settings assistant ("Auto configuration", `machine.call` `settings.assistant`): one owner chat that belongs
   * to no project and no task. A model chosen by automatic selection for the picked goal reconfigures the model settings
   * through the same save path as Settings; each apply keeps a before and after difference and can be undone.
   */
  settingsAssistant?: SettingsAssistantPort;
  resultQa?: ResultQaPort;
  readReleaseLog?(projectId: string, taskId: string, ref: import("./types").ReleaseLogRef): Promise<string>;
  projectRelease?: import("./project-release").ProjectReleasePort;
}

export type SideChatEntry = {
  id: string; question: string; at: number; state: "running" | "done" | "failed" | "interrupted"; answer?: string; reason?: string;
  route?: { engine?: string; model?: string; effort?: string | null; fileAccess?: "read_tools" | "context_only" };
};
export type AssistantGoalId = "saving" | "balanced" | "quality";
export type AssistantTarget = { kind: "active" } | { kind: "new_profile"; name: string; replace?: false } | { kind: "saved_profile"; name: string; replace: boolean };
export type AssistantDiffRow = { path: string; before: string | null; after: string | null };
export type AssistantRevision = {
  id: string; entry: string; at: number; summary: string; surfaces: string[]; diff: AssistantDiffRow[]; truncated: boolean; undone: boolean;
  profile?: { kind: "saved" | "created" | "created_inactive" | "replaced" | "restored" | "removed" | "kept" | "none"; name?: string; failed?: string; reason?: string };
};
/** One model of the owner's selection for Auto configuration: a switched-on model of an engine. */
export type AssistantModel = { engine: string; id: string };
export type AssistantJson = null | boolean | number | string | AssistantJson[] | { [key: string]: AssistantJson };
export type AssistantPreviewSection = { section: string; disposition: "global_only_not_saved" | "preserved" | "unchanged" | "changed"; active: { count: number; diff: AssistantDiffRow[]; slots: AssistantJson }; infinity: { status: string; [key: string]: AssistantJson } };
export type AssistantWorkAssignment = { primary: { engine: string; model: string }; backup: { engine: string; model: string }; reason: string; backupCondition: string };
export type AssistantPreview = { id: string; goal: AssistantGoalId; models: AssistantModel[]; automationModels: AssistantModel[]; target: AssistantTarget; activeProfile: string | null; reference: "present" | "absent"; sections: AssistantPreviewSection[]; work: Record<string, AssistantWorkAssignment>; coordinator: AssistantJson; reasons: string[] };
export type AssistantChoice = AssistantModel & { label: string | null };
export type ModelCleanupNotice = { id: string; models: { engine: string; model: string; count: number; active: boolean; profiles: string[] }[] };
export type AssistantEntry = SideChatEntry & { strategy?: string; /** The models selected when this reply was asked for. */ models?: AssistantModel[] };
export type AssistantChat = {
  strategy: AssistantGoalId | null; /** The models the chat configures; null before the first message. */ models: AssistantModel[] | null; target: AssistantTarget; entries: AssistantEntry[]; revisions: AssistantRevision[];
  goals: { id: AssistantGoalId; label: string }[];
  automationModels: AssistantModel[]; preview: AssistantPreview | null;
};
export type AssistantRefusal = { ok: false; code: string; message: string };
export type SettingsAssistantPort = {
  history(): Promise<AssistantChat | null>;
  /** Generate a pending preview; this does not apply settings. */
  start(goal: AssistantGoalId, target?: AssistantTarget, models?: AssistantModel[], automationModels?: AssistantModel[]): Promise<{ ok: true; preview: AssistantPreview; chat: AssistantChat } | AssistantRefusal>;
  modelChoices(): Promise<{ ok: true; auto: true; models: AssistantChoice[] } | AssistantRefusal>;
  confirm(previewId: string): Promise<{ ok: true; changed: boolean; chat: AssistantChat } | AssistantRefusal>;
  cleanupHistory(): Promise<{ ok: true; notices: ModelCleanupNotice[] } | AssistantRefusal>;
  /** Null assistantModel explicitly selects Auto; omitted preserves the service's Auto behavior. */
  send(message: string, target?: AssistantTarget, models?: AssistantModel[], automationModels?: AssistantModel[], assistantModel?: AssistantModel | null): Promise<{ ok: true; entry: AssistantEntry; chat: AssistantChat } | AssistantRefusal>;
  poll(entryId: string): Promise<{ entry: AssistantEntry; chat: AssistantChat } | null>;
  undo(revisionId: string): Promise<{ ok: true; chat: AssistantChat } | AssistantRefusal>;
  clear(): Promise<boolean>;
};
export type ResultBinding = { taskId: string; sourceVersion: string; digest: string };
export type ResultQaPort = {
  history(binding: ResultBinding): Promise<SideChatEntry[]>;
  ask(request: ResultBinding & { question: string; requestId: string }): ReturnType<SideChatPort["ask"]>;
  poll(binding: ResultBinding, entryId: string): Promise<SideChatEntry | null>;
};
export type SideChatAsk = { taskId: string; question: string; model?: string; effort?: string };
export type SideChatPort = {
  history(taskId: string): Promise<SideChatEntry[]>;
  ask(request: SideChatAsk): Promise<{ ok: true; entry: SideChatEntry } | { ok: false; code: string; message: string }>;
  poll(taskId: string, entryId: string): Promise<SideChatEntry | null>;
  clear(taskId: string): Promise<boolean>;
};

export type SprintGraphRead = { kind: "graph"; graph: LiveSprintGraph } | { kind: "unsupported" } | { kind: "refused"; code: string; message: string };
/** One live edge to add or remove, or one move of a ready draft's priority. Both carry the revision the owner saw. */
export type SprintGraphEdit =
  | { action: "set_dependency"; sprintId: string; dependentTaskId: string; predecessorTaskId: string; present: boolean; expectedGraphRevision: string }
  | { action: "move_priority"; sprintId: string; taskId: string; direction: "up" | "down"; expectedGraphRevision: string }
  | { action: "apply_revision"; sprintId: string; revisionId: string; expectedGraphRevision: string }
  | { action: "reject_revision"; sprintId: string; revisionId: string };
/** `unchanged`: the graph already was as asked. `unknown`: no answer, or the service could not confirm its save. */
export type SprintGraphWrite = { outcome: "changed" } | { outcome: "unchanged" } | { outcome: "refused"; code: string; message: string } | { outcome: "unknown"; message?: string };

/** One read of a checkout file. `revision` is the hash of its bytes; `readOnly` and `writer` say why saving it is not possible now. */
/** `pathOnly`: a bundled skill has the same name, so only the path names this file. `omitted` counts skills past the bound. */
export type ProjectSkill = { name: string; path: string; description: string | null; pathOnly: boolean };
/** One of Cortex's own topic skills the coordinator reads with `read_skill`. */
export type CortexSkill = { id: string; description: string };
export type ProjectSkills = { skills: ProjectSkill[]; omitted: number; cortex?: CortexSkill[] };
export type FileRead = { text: string | null; reason?: string; revision?: string | null; size?: number; readOnly?: string | null; writer?: string | null; media?: FileMedia };
export type FolderListRequest = { dirs: string[]; overview?: boolean };
/** `ignored` is Git's verdict (in a folder without Git: one of the folders its tree does not walk); null when Git could not say. */
export type FolderEntry = { name: string; dir: boolean; link?: boolean; ignored: boolean | null };
/** At most a bounded number of entries; `more` counts the rest, a lower bound when `exact` is false. */
export type FolderRead = { dir: string; entries: FolderEntry[]; more: number; exact: boolean } | { dir: string; code: string; message: string };
export type FolderOverview = { truncated: boolean; entries: { path: string; dir: boolean; ignored: boolean }[] };
export type FolderListing = { overview: FolderOverview | null; folders: FolderRead[] };
export type IntegrationTextRequest = { taskId: string; method: "commit" | "squash" | "pr"; targetBranch: string; paths?: string[]; summary?: string };
/** Draft origin; a saved Push body is marked separately from its suggested PR title. */
export type IntegrationText = { source: "model" | "template" | "fallback"; message?: string; title?: string; body?: string; model?: string; reason?: string; bodySource?: "saved_push_summary" };
/** Base64 bytes and the MIME type the machine chose from the file name. */
export type FileMedia = { mime: string; data: string };
/** `unknown` means the reply was lost, which says nothing about the write. */
export type FileSaveResult = { outcome: "saved"; revision: string; size: number } | { outcome: "conflict"; revision: string | null } | { outcome: "writer_active"; writer: string } | { outcome: "refused"; message: string } | { outcome: "unknown" };

/** Native read snapshots and patches use a separate generation/sequence domain from mutation receipts. */
export type NativeTaskSnapshot = {
  projectId: string; generation: string; highWatermark: string; version: string;
  items: import("@cortex/workspace-contract").Task[];
  /** Paired product records identify display rows that have no committed task version yet. */
  pendingDraftIds?: ReadonlySet<string>;
};
export type NativeHistoryHead = { taskId: string; executionId: string; position: string; questionsEmpty: boolean };
export type NativeTaskDeltaScope = { taskId: string; history: boolean; historyReset?: boolean; card: boolean; decisions: boolean; result: boolean };
export type NativeTaskDelta = { projectId: string; historyHeads?: NativeHistoryHead[]; taskChanges?: NativeTaskDeltaScope[]; batch: { generation: string; streamKey: { scope: "project"; project_id: string }; fromSequence: string; throughSequence: string; changes: NativeTaskChange[] } };
export type NativeTaskChange = { kind: "task" | "project"; id: string; baseVersion: string; newVersion: string; operation: { type: "remove" | "invalidate" } | { type: "upsert"; data: { kind: "task_projection"; data: import("@cortex/workspace-contract").Task } } };
type NativeTaskRow = NativeTaskSnapshot["items"][number];
type NativeTaskOverlay = { prior: NativeTaskSnapshot; changes: ReadonlyMap<string, NativeTaskRow | null>; depth: number };
const nativeTaskRows = new WeakMap<NativeTaskSnapshot, Map<string, NativeTaskRow>>();
const nativeTaskOverlays = new WeakMap<NativeTaskSnapshot, NativeTaskOverlay>();

function nativeRows(snapshot: NativeTaskSnapshot): Map<string, NativeTaskRow> {
  const cached = nativeTaskRows.get(snapshot);
  if (cached) return cached;
  let base = snapshot;
  const patches: NativeTaskOverlay["changes"][] = [];
  for (let overlay = nativeTaskOverlays.get(base); overlay; overlay = nativeTaskOverlays.get(base)) {
    patches.push(overlay.changes);
    base = overlay.prior;
  }
  const baseRows = nativeTaskRows.get(base) ?? new Map(base.items.map(task => [task.taskId, task]));
  const items = patches.length ? new Map(baseRows) : baseRows;
  for (let i = patches.length - 1; i >= 0; i--) {
    for (const [id, task] of patches[i]) {
      if (task) items.set(id, task); else items.delete(id);
    }
  }
  nativeTaskRows.set(snapshot, items);
  nativeTaskOverlays.delete(snapshot);
  return items;
}

export function nativeTaskAt(snapshot: NativeTaskSnapshot, id: string): NativeTaskRow | undefined {
  const overlay = nativeTaskOverlays.get(snapshot);
  if (!overlay) return nativeRows(snapshot).get(id);
  return overlay.changes.has(id) ? overlay.changes.get(id) ?? undefined : nativeTaskAt(overlay.prior, id);
}

/** Throw on a gap or a conflicting base; callers keep confirmed state and resnapshot, never guess. */
export function applyNativeTaskDelta(snapshot: NativeTaskSnapshot, delta: NativeTaskDelta): NativeTaskSnapshot {
  const { batch } = delta;
  if (delta.projectId !== snapshot.projectId || batch.streamKey.project_id !== snapshot.projectId || batch.generation !== snapshot.generation) throw new Error("Native stream changed");
  if (compareVersions(batch.throughSequence, snapshot.highWatermark) <= 0) return snapshot;
  if (BigInt(batch.fromSequence) !== BigInt(snapshot.highWatermark) + 1n || compareVersions(batch.throughSequence, batch.fromSequence) < 0) throw new Error("Native stream gap");
  const changes = new Map<string, NativeTaskRow | null>();
  for (const change of batch.changes) {
    if (change.kind === "project") throw new Error("Native project requires resnapshot");
    const prior = changes.has(change.id) ? changes.get(change.id)
      : snapshot.pendingDraftIds?.has(change.id) ? undefined : nativeTaskAt(snapshot, change.id);
    if ((prior?.version ?? "0") !== change.baseVersion || compareVersions(change.newVersion, change.baseVersion) <= 0) throw new Error("Native entity base changed");
    if (change.operation.type === "remove") changes.set(change.id, null);
    else if (change.operation.type === "upsert") {
      const task = change.operation.data.data;
      if (task.taskId !== change.id || task.version !== change.newVersion) throw new Error("Native entity identity mismatch");
      changes.set(change.id, task);
    } else throw new Error("Native entity requires resnapshot");
  }
  const depth = nativeTaskOverlays.get(snapshot)?.depth ?? 0;
  // Limit lookup depth and retention of historical immutable snapshots. Pure
  // watermark progress otherwise updates only the changed task records.
  if (depth >= 32) nativeRows(snapshot);
  let rows: NativeTaskRow[] | undefined;
  const next: NativeTaskSnapshot = {
    projectId:snapshot.projectId, generation:snapshot.generation, version:snapshot.version, highWatermark:batch.throughSequence,
    ...(snapshot.pendingDraftIds?.size
      ? {pendingDraftIds: new Set([...snapshot.pendingDraftIds].filter(id => !changes.has(id)))}
      : {}),
    get items() { return rows ??= [...nativeRows(next).values()]; },
  };
  nativeTaskOverlays.set(next, {prior:snapshot,changes,depth:depth >= 32 ? 1 : depth+1});
  return next;
}

const DECIMAL = /^(0|[1-9][0-9]*)$/;
/** Versions are wire decimals, which can pass the safe integer range. */
export function compareVersions(a: string, b: string): -1 | 0 | 1 {
  if (!DECIMAL.test(a) || !DECIMAL.test(b)) throw new Error(`Not a decimal version: ${a}, ${b}`);
  const x = BigInt(a), y = BigInt(b);
  return x === y ? 0 : x < y ? -1 : 1;
}
/** Each project has its own version line, so a project is only ever compared with itself. */
export const projectionKey = (update: ProjectionUpdate) => update.scope === "workspace" ? "workspace" : `project:${update.slice.project.id}`;

/** A runtime fact stays until the owner's decision replaces it, and a decided task no longer reports a live phase. */
export function overlayTask(task: Task, overlay: TaskOverlay | undefined, branch: string): Task {
  const checkout = task.checkout.kind === "main" ? { kind: "main" as const, branch } : task.checkout;
  if (!overlay) return { ...task, checkout };
  const { status, automaticReady, planning: _planning, purged: _purged, coordinatorMetrics: _coordinatorMetrics, verificationCommands: _verificationCommands, verificationRuns: _verificationRuns, ...facts } = overlay;
  // Runtime activity supersedes acceptance of an older result, even if a
  // machine-state write failed after durable steering capture.
  const ownerPaused = task.observedPhase === "paused" && !task.automaticContinuation?.pause;
  const reopened = (task.process === "live" || ownerPaused) && status === "ready_to_merge";
  const next: Task = { ...task, ...facts, checkout: facts.checkout ?? checkout, status: reopened ? task.status : status ?? task.status };
  if (overlay.draftPending !== true || next.status !== "draft" || next.executionId !== null) delete next.draftPending;
  if (facts.settings) delete next.settingsPlaceholder;
  if (reopened) {
    next.acceptance = null;
    next.observedPhase = task.observedPhase;
    if (ownerPaused) next.integration = null;
  }
  // A fallback read can derive the display ordinal only from the same result.
  if (next.acceptance && next.acceptance.displayVersion === undefined && next.result?.sourceVersion &&
      (typeof next.acceptance.version === "string" ? next.acceptance.version === next.result.sourceVersion
        : Number.isSafeInteger(next.acceptance.version) && String(next.acceptance.version) === next.result.sourceVersion) &&
      next.acceptance.digest === next.result.digest) {
    next.acceptance = { ...next.acceptance, displayVersion: next.result.version };
  }
  if (status && !reopened) next.observedPhase = undefined;
  // A recorded automatic finish is settled even if the native read is still catching up.
  if (status === "done" && next.integration?.automatic === true) {
    next.process = "stopped";
    next.issue = null;
  }
  if (task.closedAs === "external" && task.warnings?.includes("owner_completed_externally")) {
    return { ...next, status: "done", process: "stopped", observedPhase: task.observedPhase, issue: task.issue,
      closedAs: "external", doneAt: task.doneAt, notVerifiedByCortex: true, acceptance: null, integration: null, work: "unmerged" };
  }
  if (task.closedAs === "unconfirmed") {
    // Older saved presentation must not replace the durable close or imply
    // that an earlier result was accepted for the disputed execution.
    return { ...next, status: "closed_unverified", process: "unknown", observedPhase: task.observedPhase,
      closedAs: "unconfirmed", doneAt: task.doneAt, notVerifiedByCortex: true, archive: next.archive,
      acceptance: null, integration: null };
  }
  if (next.archive?.stopUnconfirmed) next.process = "unknown";
  if (!next.archive && next.archiveHold === "unconfirmed" && next.process !== "stopped") {
    next.status = "paused";
    next.process = "unknown";
    next.observedPhase = "unknown";
  }
  if (!reopened && automaticReady && next.result) next.result = { ...next.result, automaticReady: true };
  return next;
}

const FACT_ENTRY = "facts:";
/** The timeline holds the runtime's record, then what only the machine knows: the workers, and what the owner said here. Each read replaces these. */
const factByTask = new WeakMap<ProjectFacts, {workers: Map<string, string[]>; messages: Map<string, Message[]>}>();
function withFactEntries(session: TaskSession, facts: ProjectFacts, wireTimeline = false): TaskSession {
  let index = factByTask.get(facts);
  if (!index) {
    index = {workers:new Map(),messages:new Map()};
    for (const w of facts.workers) {
      const ids = index.workers.get(w.taskId);
      if (ids) ids.push(w.id); else index.workers.set(w.taskId, [w.id]);
    }
    for (const m of facts.messages ?? []) {
      if (m.workerId !== null || m.delivery === "queued") continue;
      const own = index.messages.get(m.taskId);
      if (own) own.push(m); else index.messages.set(m.taskId, [m]);
    }
    factByTask.set(facts, index);
  }
  const workers = index.workers.get(session.taskId) ?? [];
  const ownMessages = index.messages.get(session.taskId) ?? [];
  // A message the runtime already recorded is that record, so it reads once, in its place.
  const recorded = ownMessages.length ? new Set(session.timeline.flatMap(e => e.kind === "said" ? [e.text.trim()] : [])) : undefined;
  // With only the latest part of the conversation read, a message sent before that part has its record among the rows not
  // read yet: it is not added at the end as if it had just been said.
  const since = session.historyEarlier?.since ?? null, until = session.historyLater?.until ?? null;
  const said = ownMessages.filter(m => !recorded?.has(m.text.trim())
    && !(since !== null && m.at !== null && m.at < since)
    && !(session.historyLater && (until === null || m.at === null || m.at > until)));
  const entries: TimelineEntry[] = [
    ...(workers.length ? [{ id: `${FACT_ENTRY}workers`, kind: "workers" as const, title: "Workers", workerIds: workers }] : []),
    ...(facts.overlays[session.taskId]?.acceptance?.automatic ? [{
      id: `${FACT_ENTRY}automatic-acceptance`,
      kind: "line" as const, icon: "check-circle",
      text: `Automatically accepted${acceptedVersionSuffix(facts.overlays[session.taskId]!.acceptance)}`,
      at: facts.overlays[session.taskId]!.acceptance!.at ?? null, rule: false,
    }] : []),
    ...said.map(m => ({ id: `${FACT_ENTRY}message:${m.id}`, kind: "message" as const, messageId: m.id })),
  ];
  const kept = wireTimeline ? session.timeline : session.timeline.filter(e => !e.id.startsWith(FACT_ENTRY)), held = facts.heldAnswers ?? {};
  const decisions = session.decisions.map((d): Decision => {
    if (held[d.id] !== undefined) return d.answer && !d.held ? d : { ...d, answer: { text: held[d.id], at: null }, held: true };
    if (!d.held) return d;
    const { held: _held, ...open } = d;
    return { ...open, answer: null };
  });
  const metrics = facts.overlays[session.taskId]?.coordinatorMetrics;
  const coordinator = metrics ? { ...session.coordinator, ...metrics } : session.coordinator;
  const commands = facts.overlays[session.taskId]?.verificationCommands;
  const runs = facts.overlays[session.taskId]?.verificationRuns;
  return { ...session, coordinator, ...(runs ? { verificationRuns: runs, verificationCommands: commands } : commands ? { verificationCommands: commands } : {}), decisions, timeline: entries.length ? [...kept, ...entries] : kept };
}

const taskOffsets = new WeakMap<WorkspaceState["tasks"], Map<string, number>>();
const sessionOffsets = new WeakMap<WorkspaceState["sessions"], Map<string, number>>();
function offset<Row>(rows: Row[], cache: WeakMap<Row[], Map<string, number>>, idOf: (row: Row) => string) {
  let index = cache.get(rows);
  if (!index) { index = new Map(rows.map((row, i) => [idOf(row), i])); cache.set(rows, index); }
  return index;
}
export function taskInState(state: WorkspaceState, id: string) {
  const i = offset(state.tasks, taskOffsets, task => task.id).get(id);
  return i === undefined ? undefined : state.tasks[i];
}
export function sessionInState(state: WorkspaceState, id: string) {
  const i = offset(state.sessions, sessionOffsets, session => session.taskId).get(id);
  return i === undefined ? undefined : state.sessions[i];
}

export function applyConversation(state: WorkspaceState, update: ConversationUpdate, facts?: ProjectFacts): WorkspaceState {
  const { conversation, projectId, executionId, confirmedAt } = update;
  const task = taskInState(state, conversation.taskId);
  if (task?.projectId !== projectId || task.executionId !== executionId) return state;
  const indices = offset(state.sessions, sessionOffsets, session => session.taskId);
  const i = indices.get(conversation.taskId);
  if (i === undefined) return state;
  const sessions = state.sessions.slice();
  const next = { ...sessions[i], ...conversation };
  sessions[i] = facts ? withFactEntries(next, facts, true) : next;
  sessionOffsets.set(sessions, indices);
  const projects = confirmedAt === undefined ? state.projects : state.projects.map(project =>
    project.id === projectId && (project.confirmedAt ?? -Infinity) < confirmedAt ? { ...project, confirmedAt } : project);
  return { ...state, projects, sessions };
}

/** Drop the retained conversation body while leaving the independently actionable decisions available. */
export function withoutConversation(session: TaskSession): TaskSession & Pick<ConversationUpdate["conversation"], "conversationRead"> {
  return { ...session, timeline: [], decisions: session.decisions.filter(d => isOpen(d) || d.held),
    historyEarlier: undefined, historyLater: undefined, historyRead: {state:"loading"}, conversationRead: {state:"loading"} };
}

/** One project's records replaced by what its facts say now. When they are the same records in the same order, each stays
 *  where it stood, so reading unchanged facts again leaves every list as it was and nothing on screen redraws; otherwise the
 *  project's records move to the end, as they arrive. */
function reinstall<T>(list: T[], owned: (item: T) => boolean, next: T[], keyOf: (item: T) => string): T[] {
  const old = list.filter(owned);
  if (old.length === next.length && old.every((item, i) => keyOf(item) === keyOf(next[i]))) { let i = 0; return list.map(item => owned(item) ? next[i++] : item); }
  return [...list.filter(item => !owned(item)), ...next];
}

export function applyTaskFacts(state: WorkspaceState, facts: ProjectFacts, ids: ReadonlySet<string>): WorkspaceState {
  const taskIndex = offset(state.tasks, taskOffsets, task => task.id);
  const sessionIndex = offset(state.sessions, sessionOffsets, session => session.taskId);
  let tasks = state.tasks.slice(), sessions = state.sessions.slice();
  const removed = new Set<string>();
  for (const id of ids) {
    const task = taskIndex.get(id), session = sessionIndex.get(id), overlay = facts.overlays[id];
    if (task !== undefined && tasks[task].projectId === facts.projectId) {
      if (overlay?.purged || overlay?.planning) removed.add(id);
      else tasks[task] = overlayTask(tasks[task], overlay, facts.openBranch);
    }
    if (session !== undefined) sessions[session] = withFactEntries(sessions[session], facts);
  }
  if (removed.size) tasks = tasks.filter(task => !removed.has(task.id));
  else taskOffsets.set(tasks, taskIndex);
  sessionOffsets.set(sessions, sessionIndex);
  return {...state,tasks,sessions,
    workers:reinstall(state.workers, w => ids.has(w.taskId), facts.workers.filter(w => ids.has(w.taskId)), w => w.id),
    reviews:reinstall(state.reviews, r => ids.has(r.taskId), facts.reviews.filter(r => ids.has(r.taskId)), r => r.taskId),
    messages:reinstall(state.messages, m => ids.has(m.taskId), (facts.messages ?? []).filter(m => ids.has(m.taskId)), m => m.id)};
}

export function applyFacts(state: WorkspaceState, facts: ProjectFacts): WorkspaceState {
  const own = (t: Task) => t.projectId === facts.projectId;
  const ids = new Set(state.tasks.filter(own).map(t => t.id));
  const gone = (id: string) => { const o = facts.overlays[id]; return !!o && (o.purged === true || o.planning === true); };
  // A planning run has no task on the board, but its questions and held answers are still the owner's to read.
  const planning = new Set(Object.entries(facts.overlays).flatMap(([id, o]) => o.planning === true ? [id] : []));
  return {
    ...state,
    projects: state.projects.map(p => p.id === facts.projectId ? { ...p, openBranch: facts.openBranch, defaultBranch: facts.defaultBranch, issue: facts.issue ?? null, hasGit: facts.hasGit ?? facts.repo?.hasGit ?? (facts.repo ? true : p.hasGit), ...(facts.profile !== undefined ? { profile: facts.profile } : {}) } : p),
    tasks: state.tasks.filter(t => !own(t) || !gone(t.id)).map(t => own(t) ? overlayTask(t, facts.overlays[t.id], facts.openBranch) : t),
    workers: reinstall(state.workers, w => ids.has(w.taskId), facts.workers, w => w.id),
    repos: reinstall(state.repos, r => r.projectId === facts.projectId, facts.repo ? [facts.repo] : facts.hasGit === false ? [] : state.repos.filter(r => r.projectId === facts.projectId), r => r.projectId),
    reviews: reinstall(state.reviews, r => ids.has(r.taskId), facts.reviews, r => r.taskId),
    sprints: reinstall(state.sprints, s => s.projectId === facts.projectId, facts.sprints, s => s.id),
    messages: reinstall(state.messages, m => ids.has(m.taskId), facts.messages ?? [], m => m.id),
    sessions: state.sessions.map(s => ids.has(s.taskId) || planning.has(s.taskId) ? withFactEntries(s, facts) : s),
  };
}

export function applyMachineFacts(state: WorkspaceState, facts: MachineFacts): WorkspaceState {
  return { ...state, machines: state.machines.map(m => m.id === facts.machineId ? { ...m, ...facts.patch } : m), engineUsage: facts.engineUsage ?? state.engineUsage, options: facts.options ?? state.options };
}

export function applyProjection(state: WorkspaceState, update: ProjectionUpdate, facts?: ProjectFacts): WorkspaceState {
  if (update.scope === "workspace") return update.state;
  const { project, tasks, sessions } = update.slice;
  if (update.patchedTaskIds) {
    if (!update.patchedTaskIds.length) return state;
    const ids = new Set(update.patchedTaskIds);
    const cards = new Map(tasks.flatMap(t => {
      const overlay = facts?.overlays[t.id];
      return overlay?.purged || overlay?.planning ? [] : [[t.id, facts ? overlayTask(t, overlay, facts.openBranch) : t] as const];
    }));
    const conversations = new Map(sessions.map(session => [session.taskId, facts ? withFactEntries(session, facts) : session]));
    const taskIndex = offset(state.tasks, taskOffsets, task => task.id);
    const sessionIndex = offset(state.sessions, sessionOffsets, session => session.taskId);
    // Existing rows retain their slot. Insertion and removal use the normal
    // array replacement to retain board order and planning-session membership.
    if (cards.size === ids.size && [...ids].every(id => taskIndex.has(id))
      && [...conversations.keys()].every(id => sessionIndex.has(id))) {
      const nextTasks = state.tasks.slice(), nextSessions = conversations.size ? state.sessions.slice() : state.sessions;
      for (const [id, card] of cards) nextTasks[taskIndex.get(id)!] = card;
      for (const [id, session] of conversations) nextSessions[sessionIndex.get(id)!] = session;
      taskOffsets.set(nextTasks, taskIndex);
      sessionOffsets.set(nextSessions, sessionIndex);
      return { ...state, tasks: nextTasks, sessions: nextSessions,
        projects: state.projects.map(p => p.id === project.id && (p.confirmedAt ?? -Infinity) < (project.confirmedAt ?? -Infinity)
          ? { ...p, confirmedAt: project.confirmedAt } : p) };
    }
    const nextTasks = state.tasks.flatMap(task => {
      if (task.projectId !== project.id || !ids.has(task.id)) return [task];
      const next = cards.get(task.id);
      cards.delete(task.id);
      return next ? [next] : [];
    });
    const removed = new Set(update.patchedTaskIds.filter(id => !tasks.some(task => task.id === id)));
    const nextSessions = state.sessions.flatMap(session => {
      if (removed.has(session.taskId)) return [];
      const next = conversations.get(session.taskId);
      conversations.delete(session.taskId);
      return [next ?? session];
    });
    return { ...state, projects: state.projects.map(p => p.id === project.id && (p.confirmedAt ?? -Infinity) < (project.confirmedAt ?? -Infinity)
      ? { ...p, confirmedAt: project.confirmedAt } : p),
      tasks: [...nextTasks, ...cards.values()], sessions: [...nextSessions, ...conversations.values()] };
  }
  // A planning run's session outlives its hidden task, so what arrives replaces it too.
  const owned = new Set([...state.tasks.filter(t => t.projectId === project.id).map(t => t.id), ...sessions.map(s => s.taskId)]);
  const known = state.projects.some(p => p.id === project.id);
  return {
    ...state,
    projects: known ? state.projects.map(p => p.id === project.id ? project : p) : [...state.projects, project],
    tasks: [...state.tasks.filter(t => t.projectId !== project.id), ...tasks],
    sessions: [...state.sessions.filter(s => !owned.has(s.taskId)), ...sessions],
  };
}

/** Apply only a service-confirmed deletion, including all secondary task surfaces. */
export function applySprintDeletion(state: WorkspaceState, sprintId: string, taskIds: ReadonlySet<string>): WorkspaceState {
  return {...state,sprints:state.sprints.filter(s => s.id !== sprintId),
    tasks:state.tasks.filter(t => !taskIds.has(t.id)),sessions:state.sessions.filter(s => !taskIds.has(s.taskId)),
    workers:state.workers.filter(w => !taskIds.has(w.taskId)),messages:state.messages.filter(m => !taskIds.has(m.taskId)),
    events:state.events.filter(e => !taskIds.has(e.taskId)),reviews:state.reviews.filter(r => !taskIds.has(r.taskId))};
}
