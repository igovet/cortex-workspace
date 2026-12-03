import { createEffect, createSignal, on, onCleanup, Show } from "solid-js";
import { LIMITS } from "@cortex/workspace-contract";
import type { ResultTextRead } from "@cortex/workspace-domain";
import { useWs } from "./ctx";
import { Fold } from "./feed";
import { ResultText } from "./result-text";

const PAGE_CHARACTERS = 4096;

export function PreviousResult(props: {
  version: string; text: string | null; reason?: string | null; open: boolean; toggle: () => void;
  scope?: ResultTextRead; active?: boolean;
}) {
  const ws = useWs();
  let card!: HTMLDivElement;
  const [attempt, retry] = createSignal(0);
  const [text, setText] = createSignal("");
  const [phase, setPhase] = createSignal<"loading" | "complete" | "failed">("loading");
  const readable = () => props.text === null && props.open && props.active !== false;
  createEffect(on([
    () => props.scope?.projectId, () => props.scope?.taskId,
    () => props.scope?.executionId, () => props.scope?.sourceEventId, readable, attempt,
  ], ([projectId, taskId, executionId, sourceEventId, open]) => {
    setText("");
    setPhase("loading");
    if (!open || !projectId || !taskId || !executionId || !sourceEventId) return;
    let active = true;
    onCleanup(() => { active = false; });
    const scope = { projectId, taskId, executionId, sourceEventId };
    const current = () => active && readable() && props.scope?.projectId === projectId && props.scope.taskId === taskId
      && props.scope.executionId === executionId && props.scope.sourceEventId === sourceEventId;
    void (async () => {
      let offset = 0, total: number | undefined;
      while (current()) {
        const cursor = String(offset);
        const page = await ws.store.readHistoricalResult(scope, cursor);
        if (!current()) return;
        const characters = [...page.text].length;
        const end = offset + characters;
        if (page.cursor !== cursor || characters === 0 || characters > PAGE_CHARACTERS
          || !Number.isSafeInteger(page.totalCharacters) || page.totalCharacters > LIMITS.textCharacters
          || end > page.totalCharacters || (total !== undefined && total !== page.totalCharacters)
          || page.nextCursor !== (end === page.totalCharacters ? null : String(end))) {
          throw new Error("Invalid result text page");
        }
        total = page.totalCharacters;
        setText(previous => previous + page.text);
        if (end === total) { setPhase("complete"); return; }
        offset = end;
      }
    })().catch(() => { if (current()) setPhase("failed"); });
  }));

  return <div ref={card} class="ws-prev-result" data-result-version={props.version}>
    <Fold text={`Previous result v${props.version}, read-only.${props.reason ? ` ${props.reason}.` : ""}`} open={props.open} onToggle={props.toggle}>
      {() => <Show when={props.text !== null} fallback={
        <Show when={props.scope} fallback={<div>Result text is unavailable.</div>}>
          <Show when={text()}><div class="ws-past-result-body"><ResultText text={text()} inertLinks /></div></Show>
          <Show when={phase() === "loading"}><div role="status">Loading result text…</div></Show>
          <Show when={phase() === "failed"}>
            <div role="alert">{text() ? "The rest of this result could not be loaded." : "This result could not be loaded."}</div>
            <button class="lnk" type="button" onClick={() => {
              card.querySelector<HTMLButtonElement>(".fold")?.focus({ preventScroll: true });
              retry(value => value + 1);
            }}>Retry</button>
          </Show>
        </Show>
      }><div class="ws-past-result-body"><ResultText text={props.text ?? ""} inertLinks /></div></Show>}
    </Fold>
  </div>;
}
