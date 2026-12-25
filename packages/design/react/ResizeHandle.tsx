import type { PointerEvent } from "react";
import { useRef } from "react";

/**
 * The right edge of a panel that can be dragged to a new width.
 *
 * A separator in the accessibility tree, with its value range, so the arrow
 * keys work on it too: 16 pixels a step, 32 with Shift, Home and End for the
 * limits. The body's cursor is pinned for the duration of a drag so it does
 * not flicker as the pointer outruns the handle.
 */
export function ResizeHandle({
  value,
  min,
  max,
  onChange,
  onResizingChange,
  label,
  className = "",
}: {
  value: number;
  min: number;
  max: number;
  onChange: (value: number) => void;
  onResizingChange?: (resizing: boolean) => void;
  label: string;
  className?: string;
}) {
  const drag = useRef<{ x: number; value: number } | null>(null);
  const clamp = (next: number) => Math.min(max, Math.max(min, Math.round(next)));

  const release = () => {
    drag.current = null;
    onResizingChange?.(false);
    document.body.style.removeProperty("cursor");
    document.body.style.removeProperty("user-select");
  };

  const finish = (event: PointerEvent<HTMLHRElement>) => {
    if (!event.currentTarget.hasPointerCapture(event.pointerId)) return;
    event.currentTarget.releasePointerCapture(event.pointerId);
    release();
  };

  return (
    <hr
      aria-orientation="vertical"
      aria-label={label}
      aria-valuemin={min}
      aria-valuemax={max}
      aria-valuenow={value}
      tabIndex={0}
      className={`hover:bg-foreground-faint/30 active:bg-foreground-faint/50 absolute inset-y-0 right-0 m-0 h-auto w-2 cursor-col-resize touch-none border-0 ${className}`}
      onPointerDown={(event) => {
        if (event.button !== 0) return;
        event.preventDefault();
        drag.current = { x: event.clientX, value };
        event.currentTarget.setPointerCapture(event.pointerId);
        onResizingChange?.(true);
        document.body.style.cursor = "col-resize";
        document.body.style.userSelect = "none";
      }}
      onPointerMove={(event) => {
        const origin = drag.current;
        if (!origin || !event.currentTarget.hasPointerCapture(event.pointerId)) return;
        onChange(clamp(origin.value + event.clientX - origin.x));
      }}
      onPointerUp={finish}
      onPointerCancel={finish}
      onLostPointerCapture={release}
      onKeyDown={(event) => {
        const step = event.shiftKey ? 32 : 16;
        if (event.key === "ArrowRight") onChange(clamp(value + step));
        else if (event.key === "ArrowLeft") onChange(clamp(value - step));
        else if (event.key === "Home") onChange(min);
        else if (event.key === "End") onChange(max);
        else return;
        event.preventDefault();
      }}
    />
  );
}
