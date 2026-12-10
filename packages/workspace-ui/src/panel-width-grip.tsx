import { onCleanup } from "solid-js";

export function PanelWidthGrip(props: {
  side: "left" | "right"; class: string; label: string; controls?: string;
  width: number; min: number; max: number; initial: number; save: (value: number) => void;
}) {
  const sign = props.side === "left" ? 1 : -1;
  const clamp = (value: number) => Math.round(Math.max(props.min, Math.min(props.max, value)));
  let drag: { id: number; start: number; width: number; guide: HTMLDivElement } | undefined;
  const cancel = () => {
    window.removeEventListener("pointermove", move);
    window.removeEventListener("pointerup", finish);
    window.removeEventListener("pointercancel", interrupted);
    window.removeEventListener("blur", cancel);
    drag?.guide.remove();
    drag = undefined;
  };
  function move(e: PointerEvent) {
    if (!drag || drag.id !== e.pointerId) return;
    drag.guide.style.transform = `translateX(${sign * (target(e.clientX) - drag.width)}px)`;
  }
  function finish(e: PointerEvent) {
    if (!drag || drag.id !== e.pointerId) return;
    if (e.clientX !== drag.start) props.save(target(e.clientX));
    cancel();
  }
  function interrupted(e: PointerEvent) {
    if (drag?.id === e.pointerId) cancel();
  }
  onCleanup(cancel);
  const target = (x: number) => clamp(drag!.width + sign * (x - drag!.start));
  return <div class={props.class} role="separator" aria-orientation="vertical" aria-label={props.label}
    aria-controls={props.controls} aria-valuemin={props.min} aria-valuemax={props.max} aria-valuenow={props.width} tabindex="0"
    onPointerDown={e => {
      if (e.button !== 0 || drag) return;
      e.preventDefault();
      e.currentTarget.focus({ preventScroll: true });
      e.currentTarget.setPointerCapture?.(e.pointerId);
      const box = e.currentTarget.parentElement!.getBoundingClientRect();
      const guide = document.createElement("div");
      guide.className = "panel-resize-guide";
      guide.style.left = (sign === 1 ? box.right : box.left) + "px";
      guide.style.top = box.top + "px";
      guide.style.height = box.height + "px";
      document.body.append(guide);
      drag = { id: e.pointerId, start: e.clientX, width: box.width, guide };
      window.addEventListener("pointermove", move);
      window.addEventListener("pointerup", finish);
      window.addEventListener("pointercancel", interrupted);
      window.addEventListener("blur", cancel);
    }}
    onDblClick={() => props.save(props.initial)}
    onKeyDown={e => {
      const width = e.currentTarget.parentElement!.getBoundingClientRect().width || props.width;
      const step = props.side === "left" ? 16 : e.shiftKey ? 40 : 10;
      if (e.key === "Escape" && drag) { cancel(); e.preventDefault(); e.stopPropagation(); return; }
      if (e.key === "ArrowRight") props.save(clamp(width + sign * step));
      else if (e.key === "ArrowLeft") props.save(clamp(width - sign * step));
      else if (e.key === "Home") props.save(props.min);
      else if (e.key === "End") props.save(props.max);
      else return;
      e.preventDefault();
    }} />;
}
