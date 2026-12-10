const bar = document.querySelector(".ws-team");
const fields = [".ws-team-role", ".ws-team-lead > .st", ".ws-team-all > .tnum"];
const expected = ["Performance + Accessibility developer", "Could not finish", "32 finished, 4 cancelled, 11 failed"];
const boxes = [];
for (const [i, selector] of fields.entries()) {
  const element = bar.querySelector(selector);
  const text = [...element.childNodes].find(n => n.nodeType === Node.TEXT_NODE && n.textContent.trim());
  if (text?.textContent !== expected[i]) throw Error("Missing team label: " + expected[i]);
  const range = document.createRange();
  range.selectNodeContents(text);
  const lines = [...range.getClientRects()];
  const button = element.closest("button").getBoundingClientRect();
  if (!lines.length || lines.some(r => r.width < 1 || r.left < button.left - 1 || r.right > button.right + 1 ||
      r.top < button.top - 1 || r.bottom > button.bottom + 1)) throw Error("Team label exceeds its button: " + expected[i]);
  for (const line of lines) for (const other of boxes) {
    if (Math.min(line.right, other.right) - Math.max(line.left, other.left) > 1 &&
        Math.min(line.bottom, other.bottom) - Math.max(line.top, other.top) > 1) throw Error("Overlapping team labels");
  }
  boxes.push(...lines);
}
return boxes.length;
