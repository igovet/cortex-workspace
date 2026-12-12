import { Keyed } from "./kit";

/** A label, its value, and whether the value is a code piece (a path or a branch), drawn in the mono face. */
export type KvRow = [label: string, value: string, mono?: boolean];

/** Longer values than this read as prose: they go under their label, full width, instead of beside it. */
export const KV_INLINE_MAX = 28;
/** Whether a value goes under its label: a sentence or a list does, a number, a name or a short phrase stays beside it. */
export const kvStacks = (value: string) => value.length > KV_INLINE_MAX;

/**
 * Label and value rows of a side panel. A short value stays on the label's line, at its end, and never wraps: the label wraps
 * instead. A long one goes under its label as left-aligned secondary text across the whole width, so it never becomes a
 * narrow right-aligned column. A row with nothing to say is left out, never shown as an empty line.
 */
// Keyed by each row's label: the rows are built afresh on every read, and a row rebuilt for nothing drops the text the owner selected in it.
export function Kv(props: { rows: KvRow[] }) {
  // A label shown twice (two engines' windows of one name) keeps one row each.
  const rows = () => {
    const seen = new Map<string, number>();
    return props.rows.filter(r => r[1]).map(r => { const n = seen.get(r[0]) ?? 0; seen.set(r[0], n + 1); return { key: `${r[0]}#${n}`, r }; });
  };
  return <dl class="kv kv-split"><Keyed each={rows()} by={x => x.key}>{x =>
    <div class="kv-row" data-stack={kvStacks(x().r[1]) ? "" : undefined}>
      <dt>{x().r[0]}</dt><dd class={x().r[2] ? "mono" : undefined} data-whole={x().r[2] ? x().r[1] : undefined}>{x().r[1]}</dd>
    </div>}</Keyed></dl>;
}
