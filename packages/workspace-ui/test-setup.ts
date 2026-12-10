/**
 * Test environment gap, not product behavior: jsdom has no layout, so `Range.prototype`
 * lacks `getClientRects`. CodeMirror measures its selection layer on a timer after a
 * code view opens and calls it, which logged `TypeError: textRange(...).getClientRects is
 * not a function` to stderr from whichever test happened to be running (the run itself
 * passed). An empty list is what a real browser reports for a range with no layout, and
 * the product code that reads the method (`link-selection.ts`) treats "no measurable
 * glyph" the same as "no method". Tests that need rectangles define their own and
 * restore this one; nothing here hides a failing assertion.
 */
if (typeof Range !== "undefined" && typeof Range.prototype.getClientRects !== "function") {
  Range.prototype.getClientRects = () =>
    ({ length: 0, item: () => null, [Symbol.iterator]: [][Symbol.iterator] }) as unknown as DOMRectList;
}

// Rows of a long feed are built in time slices in a browser; jsdom has no layout and no frames to wait for, so a test builds them at once
// (test/history-slices.test.tsx turns slicing on).
import { sliceRows } from "./src/row-slicing";
sliceRows(false);

// Lazy screens (src/lazy-screens.tsx) are loaded before any test runs, so a render in a test is as synchronous as with static imports.
import { beforeAll } from "vitest";
import { preloadScreens } from "./src/lazy-screens";
// After the test file has registered its mocks (a setup-file import would load the real modules first).
beforeAll(async () => { if (typeof document !== "undefined") await preloadScreens(false); });
