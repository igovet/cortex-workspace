import { haptic } from "./haptics";
import { bindSheetGesture, isSheetScrim } from "./sheet-gesture";
const textLink = 'a[href]:not([role="tab"])';
const editor = "input, textarea, [contenteditable]:not([contenteditable='false'])";

function selectedRanges(doc: Document) {
  const selection = doc.getSelection();
  if (!selection || selection.isCollapsed) return [];
  return Array.from({ length: selection.rangeCount }, (_, i) => selection.getRangeAt(i));
}

/** Do not activate a text link on pointer release over its selected text. Keep keyboard activation. */
export function suppressSelectionClick(event: MouseEvent, link: HTMLAnchorElement) {
  if (event.detail === 0 || !link.matches(textLink)) return false;
  if (!selectedRanges(link.ownerDocument).some(range => range.intersectsNode(link))) return false;
  event.preventDefault();
  event.stopPropagation();
  return true;
}

function linkAt(target: EventTarget | null) {
  if (!(target instanceof Element) || target.closest(editor)) return null;
  const link = target.closest<HTMLAnchorElement>(textLink);
  return link?.textContent?.trim() ? link : null;
}

function caretAt(doc: Document, x: number, y: number): { node: Node; offset: number } | undefined {
  const caret = doc.caretPositionFromPoint?.(x, y);
  if (caret) return { node: caret.offsetNode, offset: caret.offset };
  // WebKitGTK exposes only the range form.
  const range = doc.caretRangeFromPoint?.(x, y);
  if (range) return { node: range.startContainer, offset: range.startOffset };
}

/** Caret hit testing can return the nearest text even over padding; require a glyph rectangle at the press. */
function textAtPoint(link: HTMLAnchorElement, caret: ReturnType<typeof caretAt>, x: number, y: number): boolean {
  if (!caret) return true; // An unsupported hit test must preserve text-selection behavior.
  const { node, offset } = caret;
  if (!link.contains(node) || node.nodeType !== Node.TEXT_NODE) return false;
  const length = node.nodeValue?.length ?? 0;
  const range = link.ownerDocument.createRange();
  if (typeof range.getClientRects !== "function") return true;
  let measured = false;
  for (const i of [offset - 1, offset]) {
    if (i < 0 || i >= length) continue;
    range.setStart(node, i); range.setEnd(node, i + 1);
    for (const rect of Array.from(range.getClientRects())) {
      if (rect.width <= 0 || rect.height <= 0) continue;
      measured = true;
      if (x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom) return true;
    }
  }
  // No measurable glyph (for example an unlaid-out DOM) is not evidence of padding.
  return !measured;
}

/** A drag may start on an anchor even in engines that prohibit native selection from that point. */
export function installLinkSelection(doc: Document, copyText: (text: string) => Promise<boolean>) {
  const removeCopy = installLinkSelectionCopy(doc);
  let origin: { id: number; x: number; y: number; link: HTMLAnchorElement; caret: NonNullable<ReturnType<typeof caretAt>> } | undefined;
  let touchLink: HTMLAnchorElement | null = null;
  let hold: { id: number; x: number; y: number; trigger: HTMLElement; selected: boolean; moved: boolean } | undefined;
  let holdTimer: ReturnType<typeof setTimeout>;
  let handledHold: HTMLElement | undefined;
  const cancelHold = () => clearTimeout(holdTimer);
  const actionTrigger = (target: EventTarget | null) => target instanceof Element ? target.closest<HTMLElement>("[data-link-actions]") : null;
  let suppressClick = false;
  // Set by pointerdown and consumed by the compatibility mousedown of the same press.
  let pressSeen = false;
  // GTK supplies its configured interval at window creation. Browser-only shells use the GTK default.
  const clickInterval = (doc.defaultView as (Window & { __CW_DOUBLE_CLICK_MS__?: number }) | null)?.__CW_DOUBLE_CLICK_MS__ ?? 400;
  // Keep the link on screen while a second mouse press can still select its text.
  let pending: { link: HTMLAnchorElement; timer: ReturnType<typeof setTimeout> } | undefined;
  const cancelActivation = () => { clearTimeout(pending?.timer); pending = undefined; };
  let mouseLink: HTMLAnchorElement | null = null;
  let mouseText = true;
  let copyMenu: HTMLElement | undefined;
  let unbindCopyMenu: (() => void) | undefined;
  const closeCopyMenu = () => {
    unbindCopyMenu?.();
    unbindCopyMenu = undefined;
    copyMenu?.remove();
    copyMenu = undefined;
  };
  const onDown = (event: PointerEvent) => {
    if (!event.isPrimary) { if (hold) hold.moved = true; cancelHold(); return; }
    cancelHold();
    hold = undefined;
    handledHold = undefined;
    pressSeen = true;
    mouseLink = null;
    mouseText = true;
    if (copyMenu && event.target instanceof Node && (copyMenu.contains(event.target) || isSheetScrim(event.target, copyMenu))) return;
    closeCopyMenu();
    origin = undefined;
    touchLink = null;
    suppressClick = false;
    if (event.button !== 0 || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
    const link = linkAt(event.target);
    if (event.pointerType === "touch") {
      touchLink = link;
      const trigger = actionTrigger(event.target), target = event.target;
      if (!trigger || !(target instanceof Element)) return;
      const { pointerId: id, clientX: x, clientY: y } = event;
      const selected = selectedRanges(doc).some(range => range.intersectsNode(trigger));
      hold = { id, x, y, trigger, selected, moved: false };
      if (!selected) holdTimer = setTimeout(() => {
        if (target.isConnected) { haptic("press"); target.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: x, clientY: y })); }
      }, 500);
    } else if (link && event.pointerType === "mouse") {
      mouseLink = link;
      const caret = caretAt(doc, event.clientX, event.clientY);
      mouseText = textAtPoint(link, caret, event.clientX, event.clientY);
      if (caret && link.contains(caret.node)) origin = { id: event.pointerId, x: event.clientX, y: event.clientY, link, caret };
      // WebKit can leave the previous link selection intact after a fresh click.
      // Clear it on the new plain press so only a selection made by this gesture suppresses activation.
      if (selectedRanges(doc).some(range => range.intersectsNode(link))) doc.getSelection()?.removeAllRanges();
    }
  };
  // Cancel the compatibility mousemove, which is where engines would otherwise update native mouse selection.
  const onMove = (event: MouseEvent) => {
    if (!origin || !origin.link.isConnected || !(event.buttons & 1)) return;
    if (!suppressClick && Math.hypot(event.clientX - origin.x, event.clientY - origin.y) < 5) return;
    suppressClick = true;
    event.preventDefault();
    const end = caretAt(doc, event.clientX, event.clientY);
    const { node, offset } = origin.caret;
    if (!end || !end.node.isConnected || !origin.link.contains(node)) return;
    const length = node.nodeValue?.length ?? node.childNodes.length;
    doc.getSelection()?.setBaseAndExtent(node, Math.min(offset, length), end.node, end.offset);
  };
  const onPointerMove = (event: PointerEvent) => {
    if (hold?.id === event.pointerId && Math.hypot(event.clientX - hold.x, event.clientY - hold.y) >= 10) {
      hold.moved = true;
      cancelHold();
    }
  };
  const onUp = (event: PointerEvent) => {
    if (origin?.id === event.pointerId) origin = undefined;
    if (hold?.id === event.pointerId) cancelHold();
  };
  // WebKit decides at drag time whether a press drags the current selection. Once onMove has extended
  // the selection over the press point it would start a native text drag-and-drop instead of selecting.
  const onDragStart = (event: DragEvent) => { if (origin) event.preventDefault(); };
  // After a native drag WebKit reports no pointerup and no pointerdown for the next press.
  // Do not let a stale drag swallow that next click.
  const onDragEnd = () => { origin = undefined; mouseLink = null; suppressClick = false; };
  const onMouseDown = (event: MouseEvent) => {
    if (event.detail >= 2 && pending?.link === linkAt(event.target)) cancelActivation();
    if (!pressSeen) { origin = undefined; mouseLink = null; suppressClick = false; }
    pressSeen = false;
  };
  const onBlur = () => { cancelHold(); origin = undefined; touchLink = null; mouseLink = null; cancelActivation(); };
  const onClick = (event: MouseEvent) => {
    if (event.detail === 0 || (event.target instanceof Node && copyMenu?.contains(event.target))) return;
    if (!suppressClick) {
      const link = linkAt(event.target);
      if (!link || link !== mouseLink || event.button !== 0 || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
      cancelActivation();
      // Workspace navigation acts on release. The pointer gesture still
      // extends a selection and cancels activation when it was a drag.
      if (!mouseText || link.hasAttribute("data-workspace-navigation")) return;
      if (event.detail >= 2 && !selectedRanges(doc).some(range => range.intersectsNode(link))) {
        const caret = caretAt(doc, event.clientX, event.clientY), selection = doc.getSelection();
        if (selection && caret && link.contains(caret.node)) {
          selection.collapse(caret.node, caret.offset);
          if (typeof selection.modify === "function") {
            const unit = event.detail === 2 ? "word" : "paragraphboundary";
            selection.modify("move", "backward", unit);
            selection.modify("extend", "forward", unit);
          }
          if (selection.isCollapsed) selection.selectAllChildren(link);
        }
      }
      if (event.detail === 1 && !selectedRanges(doc).some(range => range.intersectsNode(link))) {
        const href = link.href, page = doc.URL;
        pending = { link, timer: setTimeout(() => {
          pending = undefined;
          if (link.isConnected && link.href === href && doc.URL === page) link.click();
        }, clickInterval) };
      }
    }
    suppressClick = false;
    event.preventDefault();
    event.stopPropagation();
  };
  const onContextMenu = (event: MouseEvent) => {
    const trigger = actionTrigger(event.target);
    const link = linkAt(event.target);
    if (trigger && !event.defaultPrevented) {
      cancelActivation();
      const touch = hold?.trigger === trigger || (event as PointerEvent).pointerType === "touch" || (!!link && link === touchLink);
      if (!touch && handledHold !== trigger) return;
      cancelHold();
      if (handledHold === trigger) {
        event.preventDefault();
        event.stopPropagation();
      } else if (hold?.selected) {
        event.stopPropagation();
      } else if (hold?.moved) {
        event.preventDefault();
        event.stopPropagation();
      } else {
        // Some engines select the label during this same hold. Keep prior selections, but
        // discard this automatic selection so focus and the touch release belong to the menu.
        if (selectedRanges(doc).some(range => range.intersectsNode(trigger))) doc.getSelection()?.removeAllRanges();
        handledHold = trigger;
        suppressClick = true;
      }
      return;
    }
    if (!link || event.defaultPrevented || ((event as PointerEvent).pointerType !== "touch" && link !== touchLink)) return;
    // Some touch engines select surrounding text but skip live links. Don't replace native selection/handles.
    if (selectedRanges(doc).some(range => range.intersectsNode(link))) return;
    const selection = doc.getSelection();
    if (!selection) return;
    selection.selectAllChildren(link);
    const text = selection.toString();
    if (!text) return;
    const menu = doc.createElement("div");
    event.preventDefault();
    closeCopyMenu();
    copyMenu = menu;
    suppressClick = true;
    if (typeof menu.showPopover === "function") menu.popover = "auto";
    menu.className = "ws-link-copy";
    menu.style.setProperty("--x", `${event.clientX}px`);
    menu.style.setProperty("--y", `${event.clientY}px`);
    const button = doc.createElement("button");
    button.type = "button";
    button.textContent = "Copy link text";
    const status = doc.createElement("span");
    status.setAttribute("aria-live", "polite");
    button.onclick = async () => {
      const copied = await copyText(text);
      if (copyMenu !== menu) return;
      if (copied) closeCopyMenu();
      else status.textContent = "Not copied. Try again.";
    };
    menu.append(button, status);
    unbindCopyMenu = bindSheetGesture(menu, closeCopyMenu);
    menu.addEventListener("toggle", event => {
      if ((event as ToggleEvent).newState === "closed" && copyMenu === menu) closeCopyMenu();
    });
    doc.body.append(menu);
    menu.showPopover?.();
  };

  const listeners = [
    ["pointerdown", onDown], ["pointermove", onPointerMove], ["mousedown", onMouseDown], ["mousemove", onMove], ["pointerup", onUp],
    ["pointercancel", onUp], ["dragstart", onDragStart], ["dragend", onDragEnd], ["click", onClick],
    ["contextmenu", onContextMenu],
  ] as const;
  for (const [type, listener] of listeners) doc.addEventListener(type, listener as EventListener, true);
  doc.defaultView?.addEventListener("blur", onBlur);
  return () => {
    for (const [type, listener] of listeners) doc.removeEventListener(type, listener as EventListener, true);
    doc.defaultView?.removeEventListener("blur", onBlur);
    closeCopyMenu();
    cancelHold();
    cancelActivation();
    removeCopy();
  };
}

/** Copy the visible selection (including surrounding text) without rich markup. */
export function installLinkSelectionCopy(doc: Document) {
  const copy = (event: ClipboardEvent) => {
    const target = event.target;
    if (target instanceof Element && target.closest(editor)) return;
    const clipboard = event.clipboardData;
    if (event.defaultPrevented || !clipboard) return;
    if (!selectedRanges(doc).some(range => {
      const node = range.commonAncestorContainer;
      const element = node instanceof Element ? node : node.parentElement;
      return !!element && (!!element.closest(textLink) ||
        Array.from(element.querySelectorAll(textLink)).some(link => range.intersectsNode(link)));
    })) return;
    const text = doc.getSelection()?.toString();
    if (!text) return;
    clipboard.clearData();
    clipboard.setData("text/plain", text);
    event.preventDefault();
  };
  doc.addEventListener("copy", copy);
  return () => doc.removeEventListener("copy", copy);
}
