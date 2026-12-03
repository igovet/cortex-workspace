import { describe, expect, it } from "vitest";
import { paneIsIdle, shouldReleasePane } from "../src/pane-retention";

describe("workspace pane retention", () => {
  it("evicts an inactive recent pane after the deterministic TTL", () => {
    const last = new Map([[2, 1_000]]);
    const base = { id: 2, activeId: 1, now: 5_999, lastActive: last, recent: [1, 2], mayRelease: true, ttl: 5_000 };
    expect(shouldReleasePane(base)).toBe(false);
    expect(shouldReleasePane({ ...base, now: 6_000 })).toBe(true);
    expect(paneIsIdle(6_000, 1_000, 5_000)).toBe(true);
  });

  it("does not release the active pane or a pane holding unsent/in-flight data", () => {
    const base = { id: 2, activeId: 1, now: 10_000, lastActive: new Map([[2, 0]]), recent: [1, 2], mayRelease: true, ttl: 1 };
    expect(shouldReleasePane({ ...base, id: 1 })).toBe(false);
    expect(shouldReleasePane({ ...base, mayRelease: false })).toBe(false);
  });

  it("allows a cold pane outside the recent bound to be released immediately", () => {
    expect(shouldReleasePane({ id: 4, activeId: 1, now: 10, lastActive: new Map([[4, 10]]), recent: [1, 2, 3], mayRelease: true })).toBe(true);
  });
});
