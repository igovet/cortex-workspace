import { createEffect, Match, onCleanup, Show, Switch, useContext } from "solid-js";
import { AttachChips } from "./composer";
import { useWs } from "./ctx";
import { ScreenActive } from "./freshness";
import { I, Keyed } from "./kit";
import { Strip } from "./layout";
import { CopySource } from "./message-copy";
import { ResultText } from "./result-text";
import { humanStatus } from "./selectors";
import type { Sending, SendPlace } from "./sends";

/** Delivery status and recovery actions for a confirmed refusal. */
function SentStatus(props: { e: Sending }) {
  const ws = useWs();
  return <Switch>
    <Match when={props.e.state === "sending"}><I n="loader" s={12} class="spin ws-wait" /><span aria-live="polite">Sending…</span></Match>
    <Match when={props.e.state === "sent"}><I n="check" s={12} /><span aria-live="polite">Sent</span></Match>
    <Match when={props.e.state === "unconfirmed"}><I n="alert" s={12} /><span role="alert">Delivery unconfirmed. Check the conversation before sending again.</span></Match>
    <Match when={props.e.state === "failed"}><I n="alert" s={12} class="st-bad" /><span class="st-bad" role="alert">Not sent: {humanStatus(props.e.reason)}</span>
      <span class="act">
        <button type="button" class="lnk" onClick={() => void ws.store.sends.retry(props.e.key)}>Retry</button>
        <button type="button" class="lnk" onClick={() => ws.store.sends.edit(props.e.key)}>Edit</button>
      </span></Match>
  </Switch>;
}

/**
 * The owner's messages sent from this window that do not read in their place yet: shown the moment they are sent, with their
 * state, until the machine's record of each takes its place. A confirmed refusal keeps its text and files available for
 * retry or editing.
 */
export function SentMessages(props: { place: SendPlace; worker?: boolean }) {
  const ws = useWs();
  const shown = () => ws.store.sends.shown(props.place);
  // A recorded message's saved task card may not have reopened. The message itself is delivered: this is a separate
  // notice, never a failed send, and it offers only reading the task again, never sending the words again.
  const taskId = () => props.place.kind === "task" ? props.place.taskId : null;
  const warning = () => { const id = taskId(); return id === null ? undefined : ws.store.savedCardWarning(id); };
  const onView = useContext(ScreenActive);
  createEffect(() => { const id = taskId(); if (id !== null && !onView()) ws.store.dismissSavedCardWarning(id); });
  onCleanup(() => { const id = taskId(); if (id !== null) ws.store.dismissSavedCardWarning(id); });
  return <>
    <Keyed each={shown()} by={e => e.key}>{e => <Show when={props.worker} fallback={<>
      <div class={`mine${e().state === "failed" ? " ws-sent-bad" : ""}`} data-sent={e().state}><ResultText breaks text={e().text} /><AttachChips files={e().attachments} open /></div>
      <div class="mine-meta ws-sent-meta"><SentStatus e={e()} /><CopySource text={e().text} /></div>
    </>}>
      <div class={`me${e().state === "failed" ? " bad" : ""}`} data-sent={e().state}>
        <div class="b"><ResultText breaks text={e().text} /><AttachChips files={e().attachments} open /></div>
        <div class="ms"><SentStatus e={e()} /><CopySource text={e().text} /></div>
      </div>
    </Show>}</Keyed>
    <Show when={warning()}>{w => <Strip class="ws-saved-card" role="alert" tone="warn" icon={<I n="alert" s={14} class="st-warn" />}
      action={<>
        <button type="button" class="btn btn-line btn-sm" onClick={() => void ws.store.refreshProjectFacts(w().projectId, false, w().taskId)}>Refresh</button>
        <button type="button" class="btn btn-sm" onClick={() => ws.store.dismissSavedCardWarning(w().taskId)}>Dismiss</button>
      </>}>
      {w().outcome === "refused"
        ? "Your message was delivered, but the saved task card could not be reopened, so it may still show its earlier review state. Refresh reads the task again."
        : "Your message was delivered. Whether the saved task card was reopened could not be confirmed. Refresh reads the task again."}
    </Strip>}</Show>
  </>;
}
