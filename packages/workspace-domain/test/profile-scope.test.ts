import { describe, expect, it } from "vitest";
import { effectiveProfile, emptyWorkspace, profileDeleteBlocker, profileForNewWork, profileUsers, projectEffectiveProfile, projectsFollowingGlobal, type MachineConfig, type Profile } from "../src";

const profile = (id: string): Profile => ({ id, name: id, description: "", updatedAt: null, sections: {} });
function config(active: string | null, ...ids: string[]): MachineConfig {
  const c = emptyWorkspace().machines[0].config;
  return { ...c, profiles: ids.map(profile), active };
}
const project = (id: string, profile?: string | null) => ({ id, name: id, profile });

describe("settings profile resolution", () => {
  it("follows the global default when a project names no profile", () => {
    const c = config("profile-1", "profile-1", "profile-2");
    expect(projectEffectiveProfile(c, project("p"))).toMatchObject({ source: "global", id: "profile-1" });
    expect(projectEffectiveProfile(c, project("p", null))).toMatchObject({ source: "global", id: "profile-1" });
  });
  it("moves only the projects that follow the global default when it changes", () => {
    const projects = [project("follows"), project("explicit", "profile-2")];
    const before = config("profile-1", "profile-1", "profile-2", "profile-3");
    const after = { ...before, active: "profile-3" };
    const resolve = (c: MachineConfig) => Object.fromEntries(projects.map(p => [p.id, projectEffectiveProfile(c, p).id]));
    expect(resolve(before)).toEqual({ follows: "profile-1", explicit: "profile-2" });
    expect(resolve(after)).toEqual({ follows: "profile-3", explicit: "profile-2" });
    expect(projectsFollowingGlobal(projects)).toEqual(["follows"]);
  });
  it("resolves task, then sprint, then project, then the global default", () => {
    const c = config("profile-1", "profile-1", "profile-2", "profile-3", "profile-4");
    const p = project("p", "profile-2");
    const sprint = { settings: { profile: { id: "profile-3" } } };
    const task = { settings: { profile: { id: "profile-4" } } };
    expect(effectiveProfile(c, { project: p, sprint, task })).toMatchObject({ source: "task", id: "profile-4" });
    expect(effectiveProfile(c, { project: p, sprint, task: {} })).toMatchObject({ source: "sprint", id: "profile-3" });
    expect(effectiveProfile(c, { project: p, sprint: null, task: null })).toMatchObject({ source: "project", id: "profile-2" });
    expect(effectiveProfile(c, { project: project("q") })).toMatchObject({ source: "global", id: "profile-1" });
    expect(effectiveProfile({ ...c, active: null }, { project: project("q") })).toMatchObject({ source: "none", id: null });
  });
  it("lets a task override its sprint's profile and keeps a pinned task on a deleted profile visible", () => {
    const c = config("profile-1", "profile-1", "profile-3");
    const sprint = { settings: { profile: { id: "profile-3" } } };
    expect(effectiveProfile(c, { sprint, task: { settings: { profile: { id: "profile-1" } } } })).toMatchObject({ source: "task", id: "profile-1" });
    expect(effectiveProfile(c, { task: { settings: { profile: { id: "profile-9", digest: "d" } } } })).toMatchObject({ source: "task", id: "profile-9", deleted: true, profile: null });
  });
  it("falls back to the global default when the project's profile was deleted", () => {
    const c = config("profile-1", "profile-1");
    expect(projectEffectiveProfile(c, project("p", "profile-9"))).toMatchObject({ source: "global", id: "profile-1", deleted: true });
  });
  it("creates new work with the picked profile, the sprint's when it joins one, and nothing when it just inherits", () => {
    const c = config("profile-1", "profile-1", "profile-2", "profile-3");
    const sprint = { settings: { profile: { id: "profile-3", digest: "d" } } };
    expect(profileForNewWork(c, project("p"), null, null)).toBeUndefined();
    expect(profileForNewWork(c, project("p", "profile-2"), null, "profile-2")).toBeUndefined();
    expect(profileForNewWork(c, project("p", "profile-2"), null, "profile-1")).toEqual({ id: "profile-1" });
    expect(profileForNewWork(c, project("p"), null, "profile-1")).toEqual({ id: "profile-1" });
    expect(profileForNewWork(c, project("p", "profile-2"), sprint, null)).toEqual({ id: "profile-3", digest: "d" });
    expect(profileForNewWork(c, project("p", "profile-2"), sprint, "profile-3")).toEqual({ id: "profile-3", digest: "d" });
    expect(profileForNewWork(c, project("p", "profile-2"), sprint, "profile-1")).toEqual({ id: "profile-1" });
  });
  it("refuses deleting a profile a project uses, but not one only pinned work uses", () => {
    expect(profileDeleteBlocker("profile-2", [project("a", "profile-2"), project("b")])).toMatch(/\ba\b/);
    expect(profileDeleteBlocker("profile-2", [project("b")])).toBeNull();
    const users = profileUsers("profile-2", [project("a", "profile-2")], [{ id: "s", settings: { model: "m", effort: "", profile: { id: "profile-2" } } }], [{ id: "t", settings: { model: "m", effort: "", mode: "guarded", language: "auto", profile: { id: "profile-2" } } }]);
    expect(users).toEqual({ projects: ["a"], sprints: ["s"], tasks: ["t"] });
  });
});
