/**
 * Paths in tool rows are shown from the project root: the reader already knows which project this is, so a leading
 * `/home/user/Projects/app/` only clutters the row. A path outside every known root stays whole. This is presentation only;
 * the recorded call keeps its full text and a tooltip may show it.
 *
 * One shared helper serves every place a tool path is drawn (conversation tool groups, worker activity, Work details, batch
 * members, recorded edits), so they can never disagree.
 */

/** Roots without trailing slashes, never `/` itself, no duplicates, longest first so a worktree inside the project wins. */
export function normalizeRoots(roots: readonly (string | null | undefined)[]): string[] {
  const out = new Set<string>();
  for (const root of roots) {
    const clean = (root ?? "").trim().replace(/\/+$/, "");
    if (clean.length > 1 && clean.startsWith("/")) out.add(clean);
  }
  return [...out].sort((a, b) => b.length - a.length);
}

/** `/proj/a/b.ts` is `a/b.ts` and `/proj` (or `/proj/`) is `.` for root `/proj`. `/proj-other/x` and `/elsewhere/x` stay as written,
 *  and so does everything when no root is known. */
export function relativePath(path: string, roots: readonly string[]): string {
  if (!path || !path.startsWith("/")) return path;
  const bare = path.length > 1 ? path.replace(/\/+$/, "") : path;
  for (const root of roots) {
    if (bare === root) return ".";
    if (path.startsWith(root + "/")) return path.slice(root.length + 1).replace(/^\/+/, "") || ".";
  }
  return path;
}

const escape = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
// A root counts only where an absolute path begins (not after another path character) and ends at a path boundary.
const BEFORE = String.raw`(^|[\s"'=(\[<:,;@])`, AFTER = String.raw`(?=$|[\s"')\]>:,;])`;

/** Rewrites every path inside the roots that is embedded in a longer text (a command, a title, a label). */
export function relativeText(text: string, roots: readonly string[]): string {
  if (!text || !roots.length || !text.includes("/")) return text;
  let out = text;
  for (const root of roots) {
    if (!out.includes(root)) continue;
    out = out.replace(new RegExp(BEFORE + escape(root) + String.raw`(?:/+([^\s"'()\[\]<>,;]*))?` + AFTER, "g"),
      (_whole, lead: string, rest?: string) => lead + (rest ? rest : "."));
  }
  return out;
}

/** Shortens a long path from the middle of its folders, keeping the first folder and the file: `src/…/deep/file.ts`. */
export function truncatePath(path: string, max = 100): string {
  if (path.length <= max || !path.includes("/")) return path.length <= max ? path : path.slice(0, max - 1) + "…";
  const parts = path.split("/");
  const head = parts[0] === "" ? "/" + (parts[1] ?? "") : parts[0], tail: string[] = [];
  let length = head.length + 2;
  for (let i = parts.length - 1; i > (parts[0] === "" ? 1 : 0); i--) {
    if (length + parts[i].length + 1 > max && tail.length) break;
    tail.unshift(parts[i]); length += parts[i].length + 1;
  }
  const shown = `${head}/…/${tail.join("/")}`;
  return shown.length <= max ? shown : "…/" + parts[parts.length - 1].slice(-(max - 2));
}
