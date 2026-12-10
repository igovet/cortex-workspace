import { createSignal, For, Show } from "solid-js";
import type { SudoPrompt } from "@cortex/workspace-domain";
import { useWs } from "./ctx";
import { createPushedRead, createTicker } from "./freshness";
import { I } from "./kit";
import { ActionBar } from "./layout";
import "./sudo-prompt.css";

/** Safety-net read of the machine's open sudo prompts. The machine tells the window when one opens or closes; this only covers a lost event. */
export const SUDO_POLL_MS = 30_000;
/** How often prompts are read when the machine cannot push (an older port): a prompt waits for minutes, so this is quick enough. */
export const SUDO_POLL_QUICK_MS = 2000;
/** How often the "closes in" minutes are recomputed, only while a prompt is open. */
const CLOCK_MS = 15_000;

const left = (ms: number) => { const m = Math.max(0, Math.ceil(ms / 60000)); return m <= 1 ? "under a minute" : `${m} minutes`; };

/**
 * A command a task runs on the machine asked for root with sudo: the owner types the password here, on the desktop or the
 * phone, or cancels. Only the asking command waits; the task's other work goes on. The password lives in the field only until
 * it is sent, goes to the machine once and is never kept, shown or logged here.
 */
export function SudoPrompts() {
  const ws = useWs();
  const [promptIds, setPromptIds] = createSignal<string[]>([]);
  const [promptById, setPromptById] = createSignal(new Map<string, SudoPrompt>());
  const [phoneAnswers, setPhoneAnswers] = createSignal(true);
  const [now, setNow] = createSignal(Date.now());
  const connected = () => ws.store.connection().state === "connected";
  const read = createPushedRead(async () => {
    try {
      const next = await ws.store.sudoPrompts();
      if (next) {
        setPromptById(new Map(next.prompts.map(prompt => [prompt.promptId, prompt])));
        setPromptIds(next.prompts.map(prompt => prompt.promptId));
        setPhoneAnswers(next.phoneAnswers);
        if (next.prompts.length > 0) setNow(Date.now());
      } else {
        setPromptById(new Map());
        setPromptIds([]);
      }
    } catch { /* the next event or read decides */ }
  }, ws.store.watchSudoPrompts, { slow: SUDO_POLL_MS, quick: SUDO_POLL_QUICK_MS, connected });
  // The "closes in" text and expiry only move while a prompt is on screen.
  createTicker(() => setNow(Date.now()), CLOCK_MS, () => promptIds().length > 0);
  const phone = () => ws.shell.kind === "phone";
  const open = () => promptIds().filter(promptId => (promptById().get(promptId)?.expiresAt ?? 0) > now());
  const closed = (promptId: string) => {
    setPromptById(current => {
      const next = new Map(current);
      next.delete(promptId);
      return next;
    });
    setPromptIds(ids => ids.filter(id => id !== promptId));
  };
  return <Show when={open().length > 0}>
    <div class="sudo-stack" data-shell={phone() ? "phone" : undefined}>
      <For each={open()}>{promptId => <Show when={promptById().get(promptId)}>{p => <SudoCard prompt={p()} now={now()} blocked={phone() && !phoneAnswers()} onClosed={() => { closed(promptId); read(); }} />}</Show>}</For>
    </div>
  </Show>;
}

function SudoCard(props: { prompt: SudoPrompt; now: number; blocked: boolean; onClosed: () => void }) {
  const ws = useWs();
  const [busy, setBusy] = createSignal(false);
  const [problem, setProblem] = createSignal<string | null>(null);
  let field: HTMLInputElement | undefined;
  const message = (error: unknown) => error instanceof Error ? error.message : String(error);
  const where = () => [props.prompt.projectName, props.prompt.task, props.prompt.worker].filter(Boolean).join(" · ");
  const submit = (event: Event) => {
    event.preventDefault();
    if (busy() || !field) return;
    const password = field.value;
    field.value = "";
    if (!password) { setProblem("Type the password, or cancel."); field.focus(); return; }
    setBusy(true); setProblem(null);
    void ws.store.answerSudo(props.prompt.promptId, password).then(props.onClosed, error => setProblem(message(error))).finally(() => setBusy(false));
  };
  const cancel = () => {
    if (busy()) return;
    if (field) field.value = "";
    setBusy(true); setProblem(null);
    void ws.store.cancelSudo(props.prompt.promptId).then(props.onClosed, error => setProblem(message(error))).finally(() => setBusy(false));
  };
  return <form class="sudo-card" role="dialog" aria-modal="false" aria-label="Password for sudo" onSubmit={submit}>
    <div class="row"><I n="shield" class="st-warn" /><span class="w500 trunc">Password for sudo</span><span class="cap faint sudo-left tnum" role="timer">Closes in {left(props.prompt.expiresAt - props.now)}</span></div>
    <Show when={where()}>{w => <p class="cap muted trunc">{w()}</p>}</Show>
    <code class="sudo-command">{props.prompt.command}</code>
    <Show when={props.prompt.cwd}>{cwd => <span class="cap faint mono trunc">in {cwd()}</span>}</Show>
    <p class="cap muted">Only this command waits. The password goes to sudo on the machine and is not saved or shown to the model.</p>
    <Show when={!props.blocked} fallback={<div class="note-box plain" role="status"><I n="alert" s={14} class="faint" /><span>Passwords and tokens from phones are turned off on the computer. Answer on the computer, or cancel.</span></div>}>
      <input ref={field} class="inp" type="password" aria-label="Sudo password" placeholder="Password" autocomplete="off" autocapitalize="off" spellcheck={false} enterkeyhint="send" />
    </Show>
    <Show when={problem()}>{why => <div class="cap st-warn" role="alert">{why()}</div>}</Show>
    <ActionBar place="card">
      <button type="button" class="btn btn-line" aria-busy={busy() ? "true" : undefined} onClick={cancel}>Cancel</button>
      <Show when={!props.blocked}><button type="submit" class="btn btn-primary" aria-busy={busy() ? "true" : undefined}>Submit</button></Show>
    </ActionBar>
  </form>;
}
