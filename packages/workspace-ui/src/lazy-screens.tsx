import { lazy } from "solid-js";

/**
 * Screens and dialogs that are not on the first frame of a conversation or the board load as their own chunks, so the
 * first frame evaluates and builds only the shell and the visible screen. Each is preloaded when the window is idle
 * (`preloadScreens`), so opening one afterwards does not wait for the network or the parse. Tests preload them all before
 * running (test-setup.ts), which keeps a test's render synchronous.
 */
export const SettingsPage = lazy(() => import("./settings").then(m => ({ default: m.SettingsPage })));
export const NewPage = lazy(() => import("./newtask").then(m => ({ default: m.NewPage })));
export const Palette = lazy(() => import("./palette").then(m => ({ default: m.Palette })));
export const Help = lazy(() => import("./palette").then(m => ({ default: m.Help })));
export const MachineDialogs = lazy(() => import("./machine-dialogs").then(m => ({ default: m.MachineDialogs })));

const ALL = [SettingsPage, NewPage, Palette, Help, MachineDialogs];

/** Loads every lazy screen, one per idle period, after the first frame; the returned promise settles when all are in. */
let preloaded = false;
export function preloadScreens(idle: boolean): Promise<unknown> {
  if (preloaded) return Promise.resolve();
  if (!idle) { preloaded = true; return Promise.all(ALL.map(screen => screen.preload())); }
  return new Promise<void>(done => {
    let next = 0;
    const later = (run: () => void) => typeof requestIdleCallback === "function" ? requestIdleCallback(run, { timeout: 2000 }) : setTimeout(run, 200);
    const step = () => {
      if (next >= ALL.length) return done();
      void ALL[next++].preload().catch(() => undefined).then(() => later(step));
    };
    later(step);
  });
}
