/**
 * Workers dispatched one after another with nothing between them are one team, and a lone worker is a team of one. The first dispatch of a run
 * stands for the run in the feed; `teams` maps it to every dispatch of the run, itself first.
 */
export function groupTeams<T extends { id: string; kind: string }>(rows: readonly T[]): { shown: T[]; teams: Map<string, T[]> } {
  const shown: T[] = [], teams = new Map<string, T[]>();
  let run: T[] = [];
  const close = () => {
    if (run.length) teams.set(run[0].id, run);
    run = [];
  };
  for (const row of rows) {
    if (row.kind === "worker_attempt") {
      if (!run.length) shown.push(row);
      run.push(row);
      continue;
    }
    close();
    shown.push(row);
  }
  close();
  return { shown, teams };
}
