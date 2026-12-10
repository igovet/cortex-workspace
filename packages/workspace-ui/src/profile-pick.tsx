import { For, Show } from "solid-js";
import { effectiveProfile, type EffectiveProfile, type MachineConfig, type Project, type ProfileRef } from "@cortex/workspace-domain";
import { I, MenuItem, Pop } from "./kit";

/** One word for where an effective profile comes from, used beside its name wherever work shows its profile. */
export const PROFILE_SOURCE_WORD = { task: "this task", sprint: "its sprint", project: "the project's default", global: "the global default", none: "no profile" } as const;
/** The name shown for an effective profile; a deleted one keeps its id so the owner can still tell what the work was pinned to. */
export const profileName = (e: EffectiveProfile) => e.profile?.name ?? (e.id ? `${e.id} (deleted)` : "No profile");

/**
 * Chooses the settings profile of new work or of a project. The first entry keeps what is inherited, named with the profile it
 * resolves to now ("Same as the global default (profile-1)"), so changing the global default visibly moves what follows it.
 */
export function ProfileMenu(props: {
  id: string; label: string; config: MachineConfig;
  /** What is inherited when nothing is chosen: the project's profile, or the global default. */
  inherited: EffectiveProfile;
  /** The explicit choice, or null to inherit. */
  value: string | null;
  onPick: (id: string | null) => void;
  disabled?: string; toolbar?: boolean;
}) {
  const inheritWord = () => props.inherited.source === "global" || props.inherited.source === "none" ? "Same as the global default" : props.inherited.source === "project" ? "Same as the project" : "Same as the sprint";
  const inheritLabel = () => `${inheritWord()} (${props.inherited.profile?.name ?? "no profile"})`;
  const shown = () => props.value === null ? inheritLabel() : props.config.profiles.find(p => p.id === props.value)?.name ?? `${props.value} (deleted)`;
  return <>
    <button class={props.toolbar ? "pick l-scope" : "pick"} popovertarget={props.disabled ? undefined : props.id} aria-disabled={props.disabled ? "true" : undefined} data-why={props.disabled} aria-label={`${props.label}: ${shown()}`}>
      <I n="sliders" s={14} class="faint" /><span class="trunc">{shown()}</span><I n="chevron-down" s={12} />
    </button>
    <Pop id={props.id} class="pop-anchor" align="left" label={props.label} style={{ width: "280px" }}>
      <div class="mi-h">{props.label}</div>
      <MenuItem option label={inheritLabel()} sub="Follows it when it changes" check={props.value === null} onSelect={() => props.onPick(null)} />
      <For each={props.config.profiles}>{p => <MenuItem option label={p.name} sub={p.description || undefined} check={props.value === p.id} onSelect={() => props.onPick(p.id)} />}</For>
      <Show when={props.config.profiles.length === 0}><div class="mi-h">No saved profiles yet</div></Show>
    </Pop>
  </>;
}

/** What a profile reference of a task or sprint means in words, for chrome that shows where its settings come from. */
export function profileLine(config: MachineConfig, project: Pick<Project, "profile"> | undefined, scope: { sprint?: { settings?: { profile?: ProfileRef } } | null; task?: { settings?: { profile?: ProfileRef } } | null }) {
  const e = effectiveProfile(config, { project, ...scope });
  return { effective: e, text: e.id ? `${profileName(e)}, from ${PROFILE_SOURCE_WORD[e.source]}` : "No profile applies" };
}
