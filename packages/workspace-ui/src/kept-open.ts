import { createSignal, untrack, type Accessor } from "solid-js";

/**
 * Which disclosures the reader opened or closed, by stable id, kept above the rows that show them. A refresh replaces the data
 * objects and so redraws their rows; the choice lives here, not in the row, and the default (`fallback`) only stands until the
 * reader toggles. Use `bind` for a native <details>, or `is` / `set` for a button-driven fold.
 */
export type KeptOpen = {
  is: (key: string, fallback?: boolean) => boolean;
  set: (key: string, open: boolean) => void;
  /** Props for a native <details>: its open state follows the reader's choice, else `fallback`. */
  bind: (key: string, fallback?: Accessor<boolean> | boolean) => { readonly open: boolean; onToggle: (e: Event & { currentTarget: HTMLDetailsElement }) => void };
};
export function createKeptOpen(): KeptOpen {
  const [chosen, setChosen] = createSignal<Record<string, boolean>>({});
  const is = (key: string, fallback = false) => chosen()[key] ?? fallback;
  const set = (key: string, open: boolean) => { if (untrack(chosen)[key] !== open) setChosen(all => ({ ...all, [key]: open })); };
  const base = (fallback?: Accessor<boolean> | boolean) => typeof fallback === "function" ? fallback() : fallback ?? false;
  return {
    is, set,
    bind: (key, fallback) => ({
      get open() { return is(key, base(fallback)); },
      // A toggle that only echoes the default (the attribute being applied) is not a choice.
      onToggle: e => { const open = e.currentTarget.open; if (open !== untrack(() => is(key, base(fallback)))) set(key, open); },
    }),
  };
}
