const HTML_KEEP = new Set(["p", "br", "hr", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li", "dl", "dt", "dd", "blockquote", "pre", "code", "em", "strong", "b", "i", "u", "s",
  "del", "ins", "sub", "sup", "small", "mark", "span", "div", "section", "article", "header", "footer", "main", "nav", "aside", "table", "thead", "tbody", "tfoot", "tr", "th", "td",
  "caption", "figure", "figcaption", "a", "img", "abbr", "kbd", "q", "cite", "details", "summary", "time", "address"]);
const HTML_DROP = new Set(["script", "style", "template", "iframe", "frame", "frameset", "object", "embed", "applet", "link", "meta", "base", "form", "input", "button", "textarea", "select",
  "option", "noscript", "svg", "math", "video", "audio", "source", "track", "canvas", "head", "title", "portal", "dialog"]);
const MAX_NODES = 20000;
/** A template is inert even during parsing, so discarded resource attributes cannot start a load. */
export function safeHtml(text: string, styled = false) {
  const inert = document.createElement("template");
  inert.innerHTML = text;
  const owner = inert.content.ownerDocument;
  const styles: string[] = [];
  const out = owner.createDocumentFragment();
  let budget = MAX_NODES, partial = false;
  const copyStyle = (from: Element, to: Element) => {
    if (!styled) return;
    for (const attr of ["class", "id", "style", "dir", "lang"]) {
      const value = from.getAttribute(attr);
      if (value !== null) to.setAttribute(attr, value);
    }
  };
  const copy = (from: Node, to: Node, depth = 0) => {
    if (depth >= 64) { partial = true; return; }
    for (const child of Array.from(from.childNodes)) {
      if (budget-- <= 0) { partial = true; return; }
      if (child.nodeType === Node.TEXT_NODE) { to.appendChild(owner.createTextNode(child.textContent ?? "")); continue; }
      if (child.nodeType !== Node.ELEMENT_NODE) continue;
      const el = child as Element, tag = el.tagName.toLowerCase();
      if (el.namespaceURI !== "http://www.w3.org/1999/xhtml") continue;
      if (styled && tag === "style") styles.push(el.textContent ?? "");
      if (HTML_DROP.has(tag)) continue;
      if (!HTML_KEEP.has(tag)) { copy(el, to, depth + 1); continue; }
      if (tag === "img") {
        const src = el.getAttribute("src") ?? "", alt = el.getAttribute("alt") ?? "";
        if (/^data:image\/(png|jpe?g|gif|webp|bmp|avif);base64,[a-z0-9+/=\s]+$/i.test(src)) {
          const img = owner.createElement("img"); img.src = src; img.alt = alt;
          copyStyle(el, img); to.appendChild(img);
        } else to.appendChild(Object.assign(owner.createElement("span"), { className: "fv-alt", textContent: alt ? `[image: ${alt}]` : "[image]" }));
        continue;
      }
      const made = owner.createElement(tag);
      copyStyle(el, made);
      // A link retains its label without its destination.
      if (tag === "a") made.classList.add("fv-link");
      if (tag === "td" || tag === "th") for (const a of ["colspan", "rowspan"]) { const v = el.getAttribute(a); if (v && /^\d{1,3}$/.test(v)) made.setAttribute(a, v); }
      if (tag === "ol") { const v = el.getAttribute("start"); if (v && /^-?\d{1,6}$/.test(v)) made.setAttribute("start", v); }
      if (tag === "details" && el.hasAttribute("open")) made.setAttribute("open", "");
      to.appendChild(made);
      if (el.hasChildNodes()) copy(el, made, depth + 1);
    }
  };
  copy(inert.content, out);
  return { node: out, partial, styles };
}
/** Rebuild the document inside an opaque-origin, scriptless iframe. Source styles only enter this document. */
export function attachmentHtml(text: string) {
  const { node, partial, styles } = safeHtml(text, true);
  const container = document.createElement("template");
  container.content.append(node);
  const style = styles.join("\n").replace(/<\/style/gi, "\\3c /style");
  const content = container.innerHTML;
  if (!content.trim()) return null;

  // The frame inherits the host CSP. This policy adds a deny-by-default resource boundary for the preview itself.
  const csp = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'";
  const defaults = "body { overflow-wrap: anywhere; } img { max-width: 100%; } pre { overflow: auto; }";
  return {
    document: `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${csp}"><meta name="viewport" content="width=device-width, initial-scale=1"><style>${defaults}</style><style>${style}</style></head><body>${content}</body></html>`,
    partial,
  };
}
