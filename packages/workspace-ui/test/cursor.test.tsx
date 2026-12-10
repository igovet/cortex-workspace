import { existsSync, readdirSync, readFileSync } from "node:fs";
// The sources, from the package or from the repository root.
const SRC = existsSync("src/layout.css") ? "src/" : "packages/workspace-ui/src/";
import ts from "typescript";
import { afterEach, expect, it } from "vitest";

afterEach(() => { document.body.innerHTML = ""; document.head.querySelector("#cursor-styles")?.remove(); });
const controls = [
  '<button>Button</button>', '<a href="#">Link</a>', '<summary>Summary</summary>', '<select><option>Choice</option></select>',
  '<input type="button">', '<input type="checkbox">', '<input type="radio">', '<input type="range">',
  '<label>Toggle</label>', '<div role="button"></div>', '<div role="tab"></div>', '<div role="option"></div>',
  '<div role="menuitem"></div>', '<div role="treeitem"></div>', '<div role="switch"></div>', '<div role="checkbox"></div>',
  '<g class="ws-node"></g>', '<article class="card"></article>', '<div class="ws-pointer"></div>', '<div class="ws-tr"></div>', '<div class="pt-row"></div>',
];
it("every custom clickable source element uses a covered pointer family", () => {
  const uncovered: string[] = [];
  for (const name of readdirSync(SRC).filter(n => n.endsWith(".tsx"))) {
    const file = ts.createSourceFile(name, readFileSync(SRC + name, "utf8"), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
    const visit = (node: ts.Node) => {
      if (ts.isJsxOpeningElement(node) || ts.isJsxSelfClosingElement(node)) {
        const tag = node.tagName.getText(file), attrs = node.attributes.properties;
        const click = attrs.find(a => ts.isJsxAttribute(a) && a.name.getText(file) === "onClick");
        const activator = click?.getText(file);
        if (activator && /^[a-z]/.test(tag) && !/^(button|a|input|select|textarea|summary|label)$/.test(tag)) {
          const role = attrs.find(a => ts.isJsxAttribute(a) && a.name.getText(file) === "role")?.getText(file) ?? "";
          const cls = attrs.find(a => ts.isJsxAttribute(a) && a.name.getText(file) === "class")?.getText(file) ?? "";
          // Propagation guards activate nothing; dialog's handler dismisses only its backdrop.
          const guard = /^onClick=\{\w+ => \w+\.stopPropagation\(\)\}$/.test(activator);
          const backdrop = tag === "dialog" && activator.includes("e.target === el");
          if (!guard && !backdrop && !/role="(?:button|tab|option|menuitem|treeitem|switch|checkbox|radio|link)"/.test(role) && !/\b(?:ws-pointer|ws-tr|pt-row|ws-node)\b/.test(cls))
            uncovered.push(name + ":" + (file.getLineAndCharacterOfPosition(node.pos).line + 1));
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(file);
  }
  expect(uncovered).toEqual([]);
});
function style() {
  const s = document.createElement("style"); s.id = "cursor-styles";
  s.textContent = readFileSync(SRC + "mockup-styles.css", "utf8") + readFileSync(SRC + "workspace.css", "utf8"); document.head.append(s);
}
it("every clickable control family has a pointer in the actual shared cascade", () => {
  style(); document.body.innerHTML = controls.join("");
  const wrong = [...document.body.children].filter(e => getComputedStyle(e).cursor !== "pointer").map(e => e.outerHTML);
  expect(wrong).toEqual([]);
});
it("links and buttons keep the pointer while disabled or busy, local overrides included, and stay disabled", () => {
  style();
  document.body.innerHTML = [
    '<button id="off" disabled>Off <span>label</span></button>', '<button aria-disabled="true">Off</button>', '<button data-busy>Busy</button>',
    '<a href="#" aria-disabled="true">Off <span>link</span></a>', '<a href="#" data-busy>Busy</a>', '<div role="button" aria-disabled="true">Off</div>',
    '<div role="button" data-busy>Busy</div>', '<div role="link" aria-disabled="true">Off</div>', '<input type="button" disabled>', '<input type="submit" disabled>',
    // Local rules that used to put the default arrow back on a control.
    '<div class="tb-main"><button class="ib tb-nav-off" disabled>Back</button></div>', '<button class="ws-edit" aria-disabled="true">Title</button>',
    '<button class="btn" aria-busy="true">Saving</button>', '<div class="dc-opts"><label class="opt ws-ask-option ws-ask-disabled"><button class="ws-ask-radio" role="radio" aria-disabled="true"></button></label></div>',
    // A control inside a container that is off or busy is still a link or a button.
    '<div aria-disabled="true"><button>Inner <span>label</span></button><a href="#">Inner</a></div>', '<div data-busy><button>Inner</button></div>',
  ].join("");
  const controls = [...document.querySelectorAll<HTMLElement>("button, a[href], [role=button], [role=link], [role=radio], input")];
  expect(controls.length).toBe(17);
  const wrong = controls.filter(e => getComputedStyle(e).cursor !== "pointer").map(e => e.outerHTML);
  expect(wrong).toEqual([]);
  // What a pointer rests on inside the control reads the same.
  for (const inner of document.querySelectorAll<HTMLElement>("button span, a[href] span")) expect(getComputedStyle(inner).cursor, inner.parentElement!.outerHTML).toBe("pointer");
  // Only the cursor changed: a disabled button is still disabled, unfocusable and does not activate.
  const off = document.getElementById("off") as HTMLButtonElement;
  let pressed = 0; off.addEventListener("click", () => pressed++);
  off.click(); off.focus();
  expect(off.disabled).toBe(true);
  expect(pressed).toBe(0);
  expect(document.activeElement).not.toBe(off);
});
it("other disabled controls, notes, grips and text keep their own cursors", () => {
  style();
  document.body.innerHTML = [
    '<input type="text" disabled>', '<select disabled><option>Off</option></select>', '<textarea disabled></textarea>', '<input type="checkbox" disabled>',
    '<div aria-disabled="true">Off group</div>', '<div data-busy>Busy area</div>', '<span class="chip ws-static">Static</span>',
    '<div class="mc"><span class="sel mc-fixed" role="note">Model</span></div>', '<div class="tn ws-tree-note" role="treeitem">Note</div>', '<div aria-disabled="true"><span>text</span></div>',
  ].join("");
  const defaults = [...[...document.body.children].filter(e => !e.classList.contains("mc")), ...document.querySelectorAll(".mc-fixed, [aria-disabled] > span")];
  expect(defaults.length).toBe(11);
  expect(defaults.filter(e => getComputedStyle(e).cursor !== "default").map(e => e.outerHTML)).toEqual([]);
  document.body.innerHTML = '<input type="text"><textarea></textarea><div contenteditable="true"></div><p class="selectable">Copy me</p>';
  for (const e of document.body.children) expect(getComputedStyle(e).cursor, e.outerHTML).toBe("text");
  document.body.innerHTML = '<div class="sidebar"><div class="ws-resize" role="separator"></div></div>';
  expect(getComputedStyle(document.querySelector(".ws-resize")!).cursor).toBe("col-resize");
});
