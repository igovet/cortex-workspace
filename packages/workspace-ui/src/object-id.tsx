import { createSignal, onCleanup, Show } from "solid-js";
import { useWs } from "./ctx";
import { I } from "./kit";
import { selectManualField, writeClipboard } from "./message-copy";

export type ObjectId = { kind: "task" | "sprint" | "project"; id: string };

/** The parent keys this control to the current object, including pending clipboard feedback. */
export function CopyObjectId(props: { object: ObjectId; menu?: boolean; labeled?: boolean; autofocus?: boolean }) {
  const ws = useWs();
  const [result, setResult] = createSignal<"idle" | "copied" | "manual">("idle");
  let attempt = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let field: HTMLInputElement | undefined;
  let button: HTMLButtonElement | undefined;
  const label = () => ws.t(({ task: "copyTaskId", sprint: "copySprintId", project: "copyProjectId" } as const)[props.object.kind]);
  onCleanup(() => { attempt++; clearTimeout(timer); });
  async function copy() {
    const current = ++attempt;
    clearTimeout(timer);
    setResult("idle");
    const copied = await writeClipboard(props.object.id);
    if (current !== attempt) return;
    setResult(copied ? "copied" : "manual");
    if (copied) timer = setTimeout(() => setResult("idle"), 1600);
    else { field?.focus(); field?.select(); }
  }
  return <span class={props.menu ? "ws-object-id ws-object-id-menu" : "ws-object-id"}>
    <button ref={button} type="button" autofocus={props.autofocus} class={props.menu ? "mi" : props.labeled ? "btn btn-line" : "ib"} role={props.menu ? "menuitem" : undefined} aria-label={label()} data-tooltip={props.menu || props.labeled ? undefined : label()} onClick={() => void copy()}>
      <I n={result() === "copied" ? "check" : "copy"} s={props.menu ? undefined : 14} /><Show when={props.menu}><span class="grow">{label()}</span></Show><Show when={props.labeled}>{label()}</Show>
    </button>
    <span aria-live="polite">{result() === "copied" ? ws.t("objectIdCopied") : ""}</span>
    <Show when={result() === "manual"}><span class="ws-object-id-manual"><label>
      {ws.t("objectIdManual")}
      <input class="inp mono" ref={field} readonly value={props.object.id} onMouseDown={e => { if (e.button === 0) { e.preventDefault(); selectManualField(e.currentTarget); } }} onClick={e => selectManualField(e.currentTarget)}
        onKeyDown={e => { if (e.key === "Escape") { e.stopPropagation(); setResult("idle"); button?.focus(); } }} />
    </label><button type="button" class="ib" aria-label="Close" onClick={() => { setResult("idle"); button?.focus(); }}><I n="x" s={14} /></button></span></Show>
  </span>;
}
