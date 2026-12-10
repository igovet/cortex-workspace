/**
 * The Android shell draws the page behind the status and navigation bars (edge to edge). It reports their sizes as `--sys-*`
 * custom properties and offers `window.CortexBars`, which this module feeds: the bars take the page's own canvas colour, and
 * the system picks light or dark icons to match. Anywhere else (no bridge) nothing happens.
 */
type Bridge = { set?: (color: string, lightBackground: boolean) => void; insets?: () => void };

/** True when a colour (`rgb(...)`, `#rrggbb`) is light enough to need dark icons on it. */
export function isLightColor(color: string): boolean {
  const hex = /^#([0-9a-f]{6})$/i.exec(color.trim());
  const rgb = /^rgba?\((\d+)[ ,]+(\d+)[ ,]+(\d+)/i.exec(color.trim());
  const [r, g, b] = hex ? [0, 2, 4].map(i => parseInt(hex[1].slice(i, i + 2), 16)) : rgb ? [+rgb[1], +rgb[2], +rgb[3]] : [0, 0, 0];
  return (0.299 * r + 0.587 * g + 0.114 * b) / 255 > 0.6;
}

/** `rgb(r, g, b)` as `#rrggbb`, which is what the native side parses. */
export function toHex(color: string): string | null {
  const hex = /^#([0-9a-f]{6})$/i.exec(color.trim());
  if (hex) return `#${hex[1]}`;
  const rgb = /^rgba?\((\d+)[ ,]+(\d+)[ ,]+(\d+)/i.exec(color.trim());
  return rgb ? `#${[rgb[1], rgb[2], rgb[3]].map(n => Number(n).toString(16).padStart(2, "0")).join("")}` : null;
}

export function syncSystemBars(root: HTMLElement = document.documentElement, bridge: Bridge | undefined = (window as unknown as { CortexBars?: Bridge }).CortexBars): () => void {
  if (!bridge?.set) return () => undefined;
  const apply = () => {
    const color = toHex(getComputedStyle(root).getPropertyValue("--bg-canvas") || "");
    if (color) { try { bridge.set?.(color, isLightColor(color)); } catch { /* the bars keep their colour */ } }
  };
  apply();
  try { bridge.insets?.(); } catch { /* the sizes arrive with the next change */ }
  const watch = new MutationObserver(apply);
  watch.observe(root, { attributes: true, attributeFilter: ["data-theme", "class", "style"] });
  return () => watch.disconnect();
}
