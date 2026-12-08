# Bundled fonts

Five families the Concept E design names, as static TrueType files Slint can embed
(`import "…ttf"` in a `.slint` file, or the shared fontique collection at run time). Every
directory carries the licence text of its family next to the font files; a test
(`tests/fonts.rs`) fails when a font directory has no licence file or is not listed here.

| Directory | Family | Files | Version / source | Licence |
| --- | --- | --- | --- | --- |
| `inter/` | Inter | `Inter-Variable.ttf` (embedded by `ui/tokens.slint`); `Inter-Regular.ttf`, `Inter-Bold.ttf` (static faces, used by `examples/fonts.rs`) | Variable: 4.001, the `Inter-VariableFont.ttf` that Slint 1.19.1 ships in `i-slint-common/sharedfontique` (wght 100-900, optical size pinned at 14, Private Use Area removed, unchanged copy). Static: 4.001 (release 4.1, `extras/ttf`), <https://github.com/rsms/inter/releases/tag/v4.1> | SIL OFL 1.1 (`LICENSE.txt`; the licence declares no Reserved Font Name) |
| `jetbrains-mono/` | JetBrains Mono | `JetBrainsMono-Regular.ttf`, `JetBrainsMono-Bold.ttf` | 2.304 (release v2.304, `fonts/ttf`), <https://github.com/JetBrains/JetBrainsMono/releases/tag/v2.304> | SIL OFL 1.1 (`OFL.txt`) |
| `noto-sans/` | Noto Sans | `NotoSans-Regular.ttf`, `NotoSans-Bold.ttf` | 2.004, Debian `fonts-noto-core` 20201225-2build1 | SIL OFL 1.1 (`OFL.txt`, text from the Debian copyright file) |
| `noto-serif/` | Noto Serif | `NotoSerif-Regular.ttf`, `NotoSerif-Bold.ttf` | 2.004, Debian `fonts-noto-core` 20201225-2build1 | SIL OFL 1.1 (`OFL.txt`) |
| `charter/` | Charter | `charter_regular.ttf`, `charter_bold.ttf`, `charter_italic.ttf`, `charter_bold_italic.ttf` | Bitstream Charter 2.000 as packaged by `charter-webfont` 4.1.0 (the same files `packages/workspace-ui` ships as woff2) | Bitstream Charter terms (`LICENSE.fonts.txt`); the `LICENSE` file is the MIT licence of the `charter-webfont` repackaging |

Notes that matter when the fonts reach a product screen:

- **OFL families** (Inter, JetBrains Mono, Noto): the fonts are redistributed with the licence
  text beside them. The static files are unmodified upstream releases; `Inter-Variable.ttf` is
  copied byte for byte as Slint ships it, which is itself a pinned and subset instance of the
  upstream variable font. The OFL forbids selling the fonts on their own and requires
  the copyright notice and licence to travel with them; it does not restrict the application
  that uses them. None of the files uses a Reserved Font Name that the bundling alters.
- **Charter** (Bitstream, 1989-1992): redistribution and modification are allowed "for any
  purpose and without restriction", provided the notice stays intact on all copies and
  "BITSTREAM CHARTER is a registered trademark of Bitstream Inc." is acknowledged. The
  notice is in `charter/LICENSE.fonts.txt` and in each font's name table (copyright and
  trademark records); the About screen has to repeat the trademark line. The TrueType files
  were produced from the woff2 files by decompression only (`fontTools` 4.61.1,
  `flavor = None`, glyph outlines untouched).
- **Charter has no Cyrillic.** Text in the design's serif role that needs Cyrillic must fall back
  to another font. The fallback can be made deterministic with the shared fontique
  collection (`examples/fonts.rs`, `SPIKE_FALLBACK=1`), which registers the bundled Noto Serif
  as the `Cyrl` fallback.
- Inter, the UI family, is embedded as a variable font, so the 500 and 550 weights the web
  app uses for titles, labels and controls render as medium, as in the web app's variable
  Inter. The other families bundle only Regular and Bold (and Charter's italics);
  intermediate weights there resolve to the nearest bundled face (see `examples/fontvar.rs`
  and the evidence README for run-time registration of another variable font).
- Total size of this directory: about 4.2 MB. Embedding grows the binary by the size of the
  imported files (Slint embeds the TrueType bytes unchanged).

Checksums (SHA-256) of the files as committed:

```
67e1d68546492dc2522b4fb9c778deb1ef89d640b1f363f7cef706d71697648a  charter/charter_bold_italic.ttf
2027c56d29ee9f6864493ae2caee7534b292bd9f1369fcab56177805819b4b95  charter/charter_bold.ttf
27be29674a0b23704c62a45ab4f53afd8b6c1ba3577189e536a88f637df3bd59  charter/charter_italic.ttf
fa9c4971a3a9800b3573e6fab749178e5536a4bfc2c2ab94b6f3114bf653fc20  charter/charter_regular.ttf
288316099b1e0a47a4716d159098005eef7c0066921f34e3200393dbdb01947f  inter/Inter-Bold.ttf
40d692fce188e4471e2b3cba937be967878f631ad3ebbbdcd587687c7ebe0c82  inter/Inter-Regular.ttf
c333e1de6d6241530a473f480cd1f59a2578cd509825828b89a751c09fb9b61c  inter/Inter-Variable.ttf
5590990c82e097397517f275f430af4546e1c45cff408bde4255dad142479dcb  jetbrains-mono/JetBrainsMono-Bold.ttf
a0bf60ef0f83c5ed4d7a75d45838548b1f6873372dfac88f71804491898d138f  jetbrains-mono/JetBrainsMono-Regular.ttf
e83493c945848ecd4a9ad0f6d19164541a0d3e23a9c952304a00a46e00272ac5  noto-sans/NotoSans-Bold.ttf
89c3c497f618fdaa0b2d1e98fef93582f28c71debd2c4a8cdf41f190ced2909d  noto-sans/NotoSans-Regular.ttf
0af0ff2be8f84910fb21ec5fe1b6b7395e3073250502a334baf6ca2f860c88fe  noto-serif/NotoSerif-Bold.ttf
9d7583b7dc9e812afd32a14280c5cac3160012efe50c8d08938f4fea266ff67f  noto-serif/NotoSerif-Regular.ttf
```
