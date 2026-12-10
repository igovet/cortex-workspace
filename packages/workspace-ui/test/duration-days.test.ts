import { expect, it } from "vitest";
import { duration } from "../src/session-model";
import { spendDuration } from "../src/task-spend";

it("rolls hours past a day into days, the same way the time breakdown writes them", () => {
  const ms = (343 * 24 + 16) * 3_600_000 + 36 * 60_000;
  expect(duration(ms)).toBe("343 d 16 h");
  expect(duration(ms)).toBe(spendDuration(ms));
  expect(duration(24 * 3_600_000)).toBe("1 d");
  expect(duration(3_725_000)).toBe("1h 2m 5s");
});
