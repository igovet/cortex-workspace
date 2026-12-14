// The shipped native service, started in its native form (`workspace-service <allowed-root> <runtime-root>`) with a
// disposable HOME and XDG tree, and a client for its length-prefixed JSON-RPC socket. No engine or account exists in it.
import { spawn, type ChildProcess } from "node:child_process";
import { createHash } from "node:crypto";
import { createConnection, type Socket } from "node:net";
import { closeSync, existsSync, mkdirSync, mkdtempSync, openSync, readFileSync, realpathSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, resolve } from "node:path";

const ROOT = resolve(import.meta.dirname, "../../..");
const BINARY = process.env.WORKSPACE_TEST_SERVICE_BINARY ?? resolve(ROOT, "target/debug/workspace-service");
/** Set by the runner after `test-fast --only build`: the SHA-256 of the exact built service. */
const EXPECTED_SHA256 = process.env.WORKSPACE_TEST_SERVICE_SHA256;
const DIGESTS = new Map<string, string>();
let reportedIdentity = false;

function serviceSha256(path: string): string {
  let digest = DIGESTS.get(path);
  if (digest === undefined) {
    digest = createHash("sha256").update(readFileSync(path)).digest("hex");
    DIGESTS.set(path, digest);
  }
  return digest;
}

/** Fail closed when the live service is not the exact binary the build step recorded. */
function assertRecordedIdentity(child: ChildProcess): void {
  if (EXPECTED_SHA256 === undefined) return;
  const actual = serviceSha256(BINARY);
  if (actual !== EXPECTED_SHA256) {
    child.kill("SIGKILL");
    throw new Error(`workspace-service identity mismatch: the build recorded ${EXPECTED_SHA256}, but ${BINARY} is ${actual}`);
  }
  const live = child.pid === undefined ? undefined : realpathSync(`/proc/${child.pid}/exe`);
  if (live !== realpathSync(BINARY)) {
    child.kill("SIGKILL");
    throw new Error(`workspace-service started ${live}, not the recorded build ${BINARY}`);
  }
  if (!reportedIdentity) {
    reportedIdentity = true;
    console.log(`native-machine: service exe=${basename(BINARY)} sha256=${EXPECTED_SHA256}`);
  }
}

const SOCKET = "cortex-workspace-dev/service.sock";

/** Services still running; a worker that exits without running its teardown must not leave them behind. */
const running = new Set<ChildProcess>();
let exitHook = false;
function track(child: ChildProcess) {
  running.add(child);
  child.once("exit", () => { running.delete(child); });
  if (exitHook) return;
  exitHook = true;
  process.once("exit", () => { for (const live of running) if (live.exitCode === null && live.signalCode === null) live.kill("SIGKILL"); });
}

export function nativeServiceHome(): string {
  return mkdtempSync(resolve(tmpdir(), "cw-"));
}

export type Reply = { ok?: boolean; result?: unknown; code?: string; message?: string; [key: string]: unknown };

/** Bound on the socket connect: a connect that never settles would hold a test and its worker past every stage deadline. */
const CONNECT_MS = 10000;

/** Frames are a 4-byte big-endian length and a JSON body, as the desktop and the ACP bridge speak them. */
class Client {
  private number = 0;
  private buffer = Buffer.alloc(0);
  private waiting = new Map<number, { resolve(value: unknown): void; reject(error: Error): void }>();
  private socket: Socket;
  private failure: Error | undefined;
  private opening = { reject: (_error: Error) => {}, timer: undefined as ReturnType<typeof setTimeout> | undefined };
  ready: Promise<void>;
  constructor(path: string) {
    this.socket = createConnection(path);
    this.ready = new Promise((resolveReady, reject) => {
      this.opening.reject = reject;
      this.opening.timer = setTimeout(() => this.fail(new Error(`service socket did not accept the connection within ${CONNECT_MS} ms: ${path}`)), CONNECT_MS);
      this.socket.once("connect", () => { clearTimeout(this.opening.timer); resolveReady(); });
    });
    // One permanent handler: a later socket error (a write after the service died) must reject the
    // calls that observe it, never become an unhandled "error" event that takes the worker down.
    this.socket.on("error", error => this.fail(error));
    this.socket.on("data", chunk => { this.buffer = Buffer.concat([this.buffer, chunk]); this.pump(); });
    this.socket.on("close", () => this.fail(new Error("service closed the connection")));
  }
  private fail(error: Error) {
    this.failure ??= error;
    clearTimeout(this.opening.timer);
    this.opening.reject(error);
    for (const waiter of this.waiting.values()) waiter.reject(error);
    this.waiting.clear();
  }
  private pump() {
    while (this.buffer.length >= 4) {
      const size = this.buffer.readUInt32BE(0);
      if (size === 0 || size > 16 * 1048576) return this.fail(new Error("invalid frame size"));
      if (this.buffer.length < 4 + size) return;
      const message = JSON.parse(this.buffer.subarray(4, 4 + size).toString());
      this.buffer = this.buffer.subarray(4 + size);
      if (message.method) continue; // a notification, not our reply
      const waiting = this.waiting.get(message.id); this.waiting.delete(message.id);
      if (!waiting) continue; // a reply nobody waits for any more (it timed out)
      if (message.error) waiting.reject(new Error("service error: " + JSON.stringify(message.error)));
      else waiting.resolve(message.result);
    }
  }
  async call(method: string, params: unknown, timeout = 30000): Promise<unknown> {
    await this.ready;
    if (this.failure) throw this.failure;
    const id = ++this.number;
    const body = Buffer.from(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
    const header = Buffer.alloc(4); header.writeUInt32BE(body.length);
    const reply = new Promise<unknown>((resolveReply, reject) => {
      const timer = setTimeout(() => { this.waiting.delete(id); reject(new Error("RPC timeout: " + method)); }, timeout);
      this.waiting.set(id, { resolve: value => { clearTimeout(timer); resolveReply(value); }, reject: error => { clearTimeout(timer); reject(error); } });
    });
    this.socket.write(Buffer.concat([header, body]));
    return reply;
  }
  close() { this.socket.destroy(); }
}

export class NativeService {
  private constructor(readonly child: ChildProcess, private client: Client, readonly exited: Promise<number>) {}

  /** `home` becomes HOME and every XDG directory; `projects` is the one allowed project root. */
  static async start(home: string, projects: string, env: Record<string, string> = {}): Promise<NativeService> {
    if (!existsSync(BINARY) || !statSync(BINARY).isFile()) throw new Error("run `cargo build --locked -p workspace-service` first");
    if (!existsSync(resolve(ROOT, ".git"))) throw new Error("the native service accepts only a source checkout (with .git) or an installed bundle as its runtime root");
    mkdirSync(projects, { recursive: true });
    const dirs = { config: resolve(home, "config"), state: resolve(home, "xdg-state"), cache: resolve(home, "cache"), runtime: resolve(home, "runtime") };
    for (const dir of Object.values(dirs)) mkdirSync(dir, { recursive: true, mode: 0o700 });
    const clean: Record<string, string> = {};
    for (const key of ["PATH", "LANG", "LC_ALL"]) if (process.env[key] !== undefined) clean[key] = process.env[key]!;
    // As in the Rust test processes (`crates/workspace-service/tests/support/hermetic.rs`): the
    // service under test gets its own admission slots instead of the user's host-wide ones,
    // and one fixed quiet host measurement (honoured by this debug build only), so its
    // launches never queue behind the real service or wait on how busy the machine is.
    const isolation = { CORTEX_RESOURCE_NAMESPACE: `ui-test.${process.pid}`, CORTEX_RESOURCE_MEASUREMENTS: "fixed-quiet" };
    Object.assign(clean, { HOME: home, TMPDIR: home, XDG_CONFIG_HOME: dirs.config, XDG_STATE_HOME: dirs.state, XDG_CACHE_HOME: dirs.cache, XDG_RUNTIME_DIR: dirs.runtime }, isolation, env);
    const child = spawn(BINARY, [projects, ROOT], { env: clean, stdio: "ignore" });
    track(child);
    // A failed spawn raises "error" on the child; without a listener that event would crash the worker
    // with no test name, so it is recorded and reported by the wait below instead.
    let spawnError: Error | undefined;
    child.on("error", error => { spawnError = error; });
    const exited = new Promise<number>(resolveExit => child.on("exit", (code, signal) => resolveExit(code ?? (signal ? 1 : 0))));
    // The service socket lives under the channel's runtime namespace; the debug build is the dev channel.
    const socket = resolve(dirs.runtime, SOCKET);
    const deadline = Date.now() + 15000;
    while (!existsSync(socket) && Date.now() < deadline) {
      if (spawnError) { child.kill("SIGKILL"); throw spawnError; }
      if (child.exitCode !== null) throw new Error("service exited");
      await new Promise(r => setTimeout(r, 20));
    }
    if (!existsSync(socket)) {
      child.kill("SIGKILL");
      throw new Error(`service socket did not appear within 15000 ms: ${socket}` + (spawnError ? `: ${spawnError.message}` : ""));
    }
    // The service binds through a directory FD on Linux. Use the same method
    // to connect when TMPDIR makes the full pathname too long for sun_path.
    let dir: number | undefined;
    let client: Client | undefined;
    try {
      if (Buffer.byteLength(socket) < 108) {
        client = new Client(socket);
      } else {
        dir = openSync(dirname(socket), "r");
        client = new Client(`/proc/self/fd/${dir}/${basename(socket)}`);
      }
      // Both paths wait for the connect: a socket that cannot be reached must fail this test by name
      // instead of holding the worker until the stage deadline.
      await client.ready;
      assertRecordedIdentity(child);
      return new NativeService(child, client, exited);
    } catch (error) {
      child.kill("SIGKILL");
      client?.close();
      throw error;
    } finally {
      if (dir !== undefined) closeSync(dir);
    }
  }

  call(method: string, params: unknown) { return this.client.call(method, params); }

  /** One helper operation of the machine endpoint, answered as the service answers it: `{ ok, result }` or a refusal. */
  machine(op: string, projectId: string | undefined, params: unknown = {}): Promise<Reply> {
    return this.client.call("machine.call", { op, ...(projectId ? { projectId } : {}), params }) as Promise<Reply>;
  }

  async stop() {
    try { await this.client.call("service.stop", {}, 10000); } catch { /* it is going away */ }
    this.client.close();
    if (await Promise.race([this.exited.then(() => true), new Promise<boolean>(r => setTimeout(() => r(false), 10000))]) !== true) this.child.kill("SIGKILL");
  }
}
