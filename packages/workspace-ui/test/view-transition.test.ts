import { afterEach, expect, it, vi } from "vitest";
import { resetViewTransitionHealth, viewTransition, viewTransitionsWanted } from "../src/view-transition";

const WEBKIT_GTK = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";
const CHROME = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
const SAFARI_MAC = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";
const ANDROID = "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36";

afterEach(() => { delete document.documentElement.dataset.shell; resetViewTransitionHealth(); vi.restoreAllMocks(); delete (document as unknown as { startViewTransition?: unknown }).startViewTransition; });

it("keeps view transitions off WebKitGTK, where the page is drawn in software, and on GPU-composited engines", () => {
  expect(viewTransitionsWanted(WEBKIT_GTK)).toBe(false);
  expect(viewTransitionsWanted(CHROME)).toBe(true);
  expect(viewTransitionsWanted(SAFARI_MAC)).toBe(true);
  expect(viewTransitionsWanted(ANDROID)).toBe(true);
});

it("makes the change at once, exactly once, when the engine should not transition", () => {
  const start = vi.fn();
  (document as unknown as { startViewTransition: unknown }).startViewTransition = start;
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(WEBKIT_GTK);
  const update = vi.fn();
  viewTransition(update, "forward");
  expect(update).toHaveBeenCalledTimes(1);
  expect(start).not.toHaveBeenCalled();
});

it("uses a transition where the engine composites on the GPU", () => {
  document.documentElement.dataset.shell = "phone";
  const finished = Promise.resolve();
  const start = vi.fn((update: () => void) => { update(); return { finished }; });
  (document as unknown as { startViewTransition: unknown }).startViewTransition = start;
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(CHROME);
  const update = vi.fn();
  viewTransition(update, "fade");
  expect(start).toHaveBeenCalledTimes(1);
  expect(update).toHaveBeenCalledTimes(1);
});

it("stops asking for transitions for the session once one was slow", async () => {
  document.documentElement.dataset.shell = "phone";
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(CHROME);
  let release!: () => void;
  const finished = new Promise<void>(resolve => { release = resolve; });
  const start = vi.fn((update: () => void) => { update(); return { finished }; });
  (document as unknown as { startViewTransition: unknown }).startViewTransition = start;
  const clock = vi.spyOn(performance, "now");
  clock.mockReturnValue(1000);
  viewTransition(() => undefined, "fade");
  clock.mockReturnValue(1600);
  release();
  await finished; await Promise.resolve();
  expect(viewTransitionsWanted(CHROME)).toBe(false);
  const update = vi.fn();
  viewTransition(update, "fade");
  expect(update).toHaveBeenCalledTimes(1);
  expect(start).toHaveBeenCalledTimes(1);
});

it("changes desktop screens at once even where the engine has view transitions", () => {
  const start = vi.fn();
  (document as unknown as { startViewTransition?: unknown }).startViewTransition = start;
  const update = vi.fn();
  viewTransition(update);
  expect(update).toHaveBeenCalledTimes(1);
  expect(start).not.toHaveBeenCalled();
});
