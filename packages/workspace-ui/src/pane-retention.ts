/** Bounds for mounted Workspace panes. The route/tab remains durable; this only
 * controls the in-memory screen scope and its loaded history projection. */
export const MAX_RETAINED_PANES = 3;
export const PANE_IDLE_TTL_MS = 5 * 60_000;
/** A coarse tick avoids one timer per tab while still making idle release prompt. */
export const PANE_RETENTION_TICK_MS = 60_000;

export function paneIsIdle(now: number, lastActive: number | undefined, ttl = PANE_IDLE_TTL_MS) {
  return lastActive !== undefined && now - lastActive >= ttl;
}

export function shouldReleasePane(input: {
  id: number;
  activeId: number;
  now: number;
  lastActive: ReadonlyMap<number, number>;
  recent: readonly number[];
  mayRelease: boolean;
  ttl?: number;
}) {
  if (input.id === input.activeId || !input.mayRelease) return false;
  return !input.recent.includes(input.id) || paneIsIdle(input.now, input.lastActive.get(input.id), input.ttl);
}
