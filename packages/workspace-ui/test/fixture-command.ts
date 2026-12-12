// Synchronous fixture setup runs before a test's first await, so Vitest's per-test timer
// cannot interrupt it: a child that never exits parks the worker until the outer stage
// deadline, leaving no test name. Bound the one such external command in this suite.
import { spawnSync } from "node:child_process";

/** Below the stage's 60000 ms per-test deadline, so a wedged command fails the test by name. */
export const FIXTURE_COMMAND_MS = 30000;

export function runFixtureCommand(
  command: string,
  args: readonly string[],
  { cwd, env, timeoutMs = FIXTURE_COMMAND_MS }: { cwd: string; env?: Record<string, string>; timeoutMs?: number },
) {
  const result = spawnSync(command, args, { cwd, env, encoding: "utf8", timeout: timeoutMs, killSignal: "SIGKILL" });
  if (result.error) throw new Error(`${command} ${args[0] ?? ""} did not complete within ${timeoutMs} ms: ${result.error.message}`);
  return result;
}
