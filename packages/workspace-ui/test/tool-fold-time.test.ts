import { expect, it } from "vitest";
import { activeMs, activeTookText } from "../src/tool-names";

const at = (...seconds: number[]) => seconds.map(s => s * 1000);

it("sums only the active gaps, so a long wait is not counted as work", () => {
  expect(activeMs(at(0, 10, 25))).toBe(25_000);
  expect(activeMs(at(0, 10, 3600, 3610))).toBe(20_000);
});
it("shows active time and names the wall interval only when waits made it longer", () => {
  expect(activeTookText(at(0, 10, 25))).toBe("25s");
  expect(activeTookText(at(0, 10, 3600, 3610))).toBe("20s (over 60m 10s)");
  expect(activeTookText(at(5))).toBe("");
});
