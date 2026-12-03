// WebKitGTK exposes rendered metrics but no platform-font inspector.
async function measureWorkspaceType() {
  const designs = [
    { key: "sans", token: "--font", generic: "sans-serif",
      system: ["Inter", "Segoe UI", "Noto Sans", "Helvetica Neue", "Arial"],
      offline: ["Workspace Inter", "Workspace Noto Sans"] },
    { key: "serif", token: "--serif", generic: "serif",
      system: ["Charter", "Bitstream Charter", "Iowan Old Style", "Georgia", "Noto Serif"],
      offline: ["Workspace Charter", "Workspace Noto Serif"] },
    { key: "mono", token: "--mono", generic: "monospace",
      system: ["JetBrains Mono", "SFMono-Regular", "Menlo", "DejaVu Sans Mono"],
      offline: ["Workspace JetBrains Mono"] },
  ];
  const samples = { Latin: "Cortex Workspace Rg", Cyrillic: "ПриветЖФДЩ" };
  const metrics = {};
  const context = document.createElement("canvas").getContext("2d");
  if (!context) return metrics;
  const style = getComputedStyle(document.documentElement);
  const family = name => JSON.stringify(name);
  const joined = names => names.map(family).join(", ");
  const readStack = value => value.split(",").map(name => name.trim().replace(/^["']|["']$/g, ""));
  const measure = (stack, sample) => {
    context.font = `32px ${stack}`;
    const m = context.measureText(sample);
    return [m.width, m.actualBoundingBoxLeft, m.actualBoundingBoxRight, m.actualBoundingBoxAscent, m.actualBoundingBoxDescent].map(n => Math.round(n * 100) / 100);
  };
  const same = (left, right) => left.every((value, i) => value === right[i]);
  const load = async (name, sample) => {
    const faces = await document.fonts.load(`32px ${family(name)}`, sample).catch(() => []);
    return faces.some(face => face.status === "loaded" && readStack(face.family)[0] === name);
  };

  const bundled = [
    ["Workspace Inter", "Latin", "Cyrillic"],
    ["Workspace Noto Sans", "Latin", "Cyrillic"],
    ["Workspace Charter", "Latin"],
    ["Workspace Noto Serif", "Latin", "Cyrillic"],
    ["Workspace JetBrains Mono", "Latin", "Cyrillic"],
  ];
  metrics.bundled = await Promise.all(bundled.map(async ([name, ...scripts]) => ({
    name, scripts: await Promise.all(scripts.map(async script => {
      const sample = samples[script];
      const loaded = await load(name, sample);
      const serif = measure("serif", sample), mono = measure("monospace", sample);
      const measured = measure(`${family(name)}, serif`, sample);
      const stable = same(measured, measure(`${family(name)}, monospace`, sample));
      return { script, loaded, distinguishable: stable && !same(measured, serif) && !same(measured, mono) };
    })),
  })));
  metrics.bundledValid = metrics.bundled.every(face =>
    face.scripts.every(script => script.loaded && script.distinguishable));

  for (const { key, token, generic, system, offline } of designs) {
    const actualStack = style.getPropertyValue(token).trim();
    const expectedOrder = [...system, ...offline, generic];
    const stackOrder = JSON.stringify(readStack(actualStack)) === JSON.stringify(expectedOrder);
    const systemOnly = joined(system), offlineOnly = joined(offline);
    for (const [script, sample] of Object.entries(samples)) {
      const actual = measure(actualStack, sample);
      const expected = measure(`${systemOnly}, ${offlineOnly}, ${generic}`, sample);
      const reference = measure(`${systemOnly}, ${generic}`, sample);
      let systemGlyphs = 0, bundledGlyphs = 0, indistinguishableGlyphs = 0;
      let selectionValid = true;
      for (const glyph of new Set([...sample].filter(c => !/\s/.test(c)))) {
        // If both distinct sentinels paint the same metrics after the system
        // prefix, a named system font supplied the glyph before fallback.
        const sentinels = [family("Workspace Inter"), family("Workspace JetBrains Mono"), "serif"];
        const bare = sentinels.map(s => measure(s, glyph));
        if (bare.every(m => same(m, bare[0]))) {
          indistinguishableGlyphs++;
          continue;
        }
        const probes = sentinels.map(s => measure(`${systemOnly}, ${s}`, glyph));
        const hasNamed = probes.every(m => same(m, probes[0]));
        const expectedGlyph = hasNamed ? probes[0] : measure(`${offlineOnly}, ${generic}`, glyph);
        if (hasNamed) systemGlyphs++; else bundledGlyphs++;
        selectionValid &&= same(measure(actualStack, glyph), expectedGlyph);
      }
      const valid = stackOrder && same(actual, expected) && selectionValid && systemGlyphs + bundledGlyphs > 0;
      metrics[key + script] = { valid, stackOrder, actual, reference, systemGlyphs, bundledGlyphs, indistinguishableGlyphs };
    }
  }
  return metrics;
}
