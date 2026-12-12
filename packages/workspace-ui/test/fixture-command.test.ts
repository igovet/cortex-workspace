// @vitest-environment node
// The stage harness starts real processes synchronously before its first await. Vitest's
// per-test timer cannot run during such a call, so a hung child used to be visible only as
// the outer stage deadline. These regressions exercise that bound directly.
import { expect, it } from "vitest";
import { FIXTURE_COMMAND_MS, runFixtureCommand } from "./fixture-command";

it("bounds a fixture command that would otherwise park the worker", () => {
  const started = Date.now();
  expect(() => runFixtureCommand(process.execPath, ["-e", "setTimeout(() => {}, 60000)"], { cwd: process.cwd(), timeoutMs: 250 }))
    .toThrow(/did not complete within 250 ms/);
  // The child was killed and reaped inside the bound; it cannot hold this worker.
  expect(Date.now() - started).toBeLessThan(15000);
});

it("keeps the fixture command bound inside the stage's per-test deadline", () => {
  expect(FIXTURE_COMMAND_MS).toBeGreaterThan(0);
  expect(FIXTURE_COMMAND_MS).toBeLessThan(60000);
});
