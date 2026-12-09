/**
 * The runtime appends one "Not verified" section (English or the Russian task language) to a
 * result's text. The same open checks are shown as their own block next to the result, so the
 * conversation text drops that trailing section instead of repeating it. Only a final section
 * made entirely of the runtime's own bullet rows is removed; authored text is kept as it is.
 */
const HEADINGS = ["Not verified", "Не проверено"];
const ROW = /^- .+ — (?:blocker|причина): .+$/u;

export function withoutDisclosure(summary: string): string {
  for (const heading of HEADINGS) {
    const at = summary.lastIndexOf(`\n\n## ${heading}\n\n`);
    if (at < 0) continue;
    const rows = summary.slice(at + heading.length + 7).split("\n");
    if (rows.length && rows.every(row => ROW.test(row))) return summary.slice(0, at);
  }
  return summary;
}
