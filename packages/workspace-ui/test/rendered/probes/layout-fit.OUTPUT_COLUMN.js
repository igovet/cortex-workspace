// A long diff line or path in an opened edit step scrolls only inside its own box: no ancestor, up to the window, grows past its width.
const problems = [], R = n => Math.round(n * 100) / 100, doc = document.documentElement;
const diffs = [...document.querySelectorAll('.ws-out.diff')].filter(b => b.getClientRects().length);
if (!diffs.length) problems.push('no opened diff box');
const inputs = [...document.querySelectorAll('.ws-step-detail pre.args, .ws-step-detail .ws-out.args')].filter(b => b.getClientRects().length);
const out = [];
// A plain Markdown code block, in the owner's message and the coordinator's reply, keeps its lines inside the column.
const codes = [...document.querySelectorAll('.ws-code')].filter(b => b.getClientRects().length);
if (!codes.length) problems.push('no markdown code block');
for (const b of codes) {
  for (let a = b; a && a !== doc; a = a.parentElement) {
    if (a.clientWidth > 0 && a.scrollWidth > a.clientWidth + 1) problems.push(`a code block line widens ${a.tagName}.${a.className}: ${a.scrollWidth}>${a.clientWidth}`);
    if (a.getBoundingClientRect().right > innerWidth + 1) problems.push(`a code block pushes ${a.tagName}.${a.className} past the window`);
  }
  out.push({code: true, width: R(b.getBoundingClientRect().width)});
}
for (const b of [...diffs, ...inputs.slice(0, 1)]) {
  const isDiff = b.classList.contains('diff');
  if (isDiff && b.scrollWidth <= b.clientWidth + 1) problems.push(`the diff box does not scroll sideways: ${b.scrollWidth}<=${b.clientWidth}`);
  const widest = [...b.children].reduce((n, c) => Math.max(n, c.getBoundingClientRect().width), 0);
  if (isDiff && widest < b.scrollWidth - 24) problems.push(`diff lines do not span the scroll width: ${R(widest)}<${b.scrollWidth}`);
  for (let a = b.parentElement; a && a !== doc; a = a.parentElement) {
    if (a.clientWidth > 0 && a.scrollWidth > a.clientWidth + 1) problems.push(`a long line widens ${a.tagName}.${a.className}: ${a.scrollWidth}>${a.clientWidth}`);
    if (a.getBoundingClientRect().right > innerWidth + 1) problems.push(`a long line pushes ${a.tagName}.${a.className} past the window: ${R(a.getBoundingClientRect().right)}>${innerWidth}`);
  }
  out.push({diff: isDiff, scroll: [b.scrollWidth, b.clientWidth], widest: R(widest)});
}
if (doc.scrollWidth > doc.clientWidth + 1) problems.push(`page scrolls sideways: ${doc.scrollWidth}>${doc.clientWidth}`);
return {problems: [...new Set(problems)], boxes: out};
