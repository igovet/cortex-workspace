import type { MachineConfig, Profile, ProfileRef, Project, Sprint, Task } from "./types";
import { activeProfile } from "./config";

/**
 * Which settings profile a piece of work runs under.
 *
 * Order, first match wins: the task's own profile, the sprint's (a sprint hands its profile to the
 * tasks created from it), the project's own choice, then the global default. The global default is
 * the machine's active profile: its files are what the machine reads, so work that names no profile
 * simply follows them, and changing the global default moves exactly the projects that follow it.
 * An explicit profile is pinned when the task or sprint is saved, so editing the profile later never
 * changes work that already started; "Re-apply" pins the current content again.
 */
export type ProfileSource = "task" | "sprint" | "project" | "global" | "none";
export type EffectiveProfile = {
  source: ProfileSource;
  /** The profile id, or null when no profile applies at all (the machine has none active). */
  id: string | null;
  /** The saved profile, or null when none applies or an explicit one was deleted since. */
  profile: Profile | null;
  /** An explicit profile that no longer exists. A pinned task keeps its snapshot; a project falls back to the global default. */
  deleted: boolean;
};

/** What a project says: `follow_global`, or an explicit profile id. */
export type ProjectProfileChoice = "follow_global" | { profile: string };
export const projectProfileChoice = (project: Pick<Project, "profile"> | undefined): ProjectProfileChoice => project?.profile ? { profile: project.profile } : "follow_global";

/** The global default profile: the machine's active one. */
export const globalDefaultProfile = (config: MachineConfig): Profile | null => activeProfile(config);

const find = (config: MachineConfig, id: string) => config.profiles.find(p => p.id === id) ?? null;

/** The profile a project's new tasks and sprints start with (its own choice, else the global default). */
export function projectEffectiveProfile(config: MachineConfig, project: Pick<Project, "profile"> | undefined): EffectiveProfile {
  const choice = projectProfileChoice(project);
  if (choice !== "follow_global") {
    const profile = find(config, choice.profile);
    // A deleted project profile falls back to the global default; the page says so.
    if (profile) return { source: "project", id: profile.id, profile, deleted: false };
    return { ...globalFallback(config), deleted: true };
  }
  return globalFallback(config);
}
function globalFallback(config: MachineConfig): EffectiveProfile {
  const global = globalDefaultProfile(config);
  return global ? { source: "global", id: global.id, profile: global, deleted: false } : { source: "none", id: null, profile: null, deleted: false };
}

/** The profile one task runs under: its own, its sprint's, its project's, or the global default. */
export function effectiveProfile(config: MachineConfig, scope: { project?: Pick<Project, "profile">; sprint?: { settings?: { profile?: ProfileRef } } | null; task?: { settings?: { profile?: ProfileRef } } | null }): EffectiveProfile {
  for (const [source, ref] of [["task", scope.task?.settings?.profile], ["sprint", scope.sprint?.settings?.profile]] as const) {
    if (!ref) continue;
    const profile = find(config, ref.id);
    return { source, id: ref.id, profile, deleted: !profile };
  }
  return projectEffectiveProfile(config, scope.project);
}

/**
 * The profile reference a new task or sprint is created with. `picked` is the owner's choice (null: keep what is inherited).
 * A task that joins a sprint carries the sprint's pinned profile, because the sprint, not the project, sets its settings.
 * Nothing is sent when the work simply follows the project's profile or the global default: the service applies those.
 */
export function profileForNewWork(config: MachineConfig, project: Pick<Project, "profile"> | undefined, sprint: { settings?: { profile?: ProfileRef } } | null | undefined, picked: string | null): ProfileRef | undefined {
  const sprintProfile = sprint?.settings?.profile;
  if (picked === null) return sprintProfile;
  if (sprintProfile?.id === picked) return sprintProfile;
  const inherited = projectEffectiveProfile(config, project);
  return inherited.source === "project" && inherited.id === picked && !sprintProfile ? undefined : { id: picked };
}

export type ProfileUsers = { projects: string[]; sprints: string[]; tasks: string[] };
/** Where a profile is chosen explicitly: by a project, a sprint or a task. Work that follows the global default is not listed. */
export function profileUsers(id: string, projects: readonly Pick<Project, "id" | "profile">[], sprints: readonly Pick<Sprint, "id" | "settings" | "archivedAt">[], tasks: readonly Pick<Task, "id" | "settings">[]): ProfileUsers {
  return {
    projects: projects.filter(p => p.profile === id).map(p => p.id),
    sprints: sprints.filter(s => s.settings?.profile?.id === id && !s.archivedAt).map(s => s.id),
    tasks: tasks.filter(t => t.settings?.profile?.id === id).map(t => t.id),
  };
}
/**
 * Deleting a profile is refused while a project names it: the project would silently change settings. Sprints and tasks keep
 * the content they were pinned with, so they never block it. The reason is shown on the Delete action.
 */
export function profileDeleteBlocker(id: string, projects: readonly Pick<Project, "id" | "name" | "profile">[]): string | null {
  const using = projects.filter(p => p.profile === id);
  return using.length ? `Used as the default profile of ${using.map(p => p.name).join(", ")}. Choose another profile there first.` : null;
}
/** The profile ids a project would follow if the global default changed to `next`: only projects that follow it move. */
export const projectsFollowingGlobal = (projects: readonly Pick<Project, "id" | "profile">[]) => projects.filter(p => !p.profile).map(p => p.id);
