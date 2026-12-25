import { lazy, type ReactNode, Suspense, useSyncExternalStore } from "react";

let settled = 0;
const boundaries = new Set<() => void>();

function subscribe(redraw: () => void) {
  boundaries.add(redraw);
  return () => {
    boundaries.delete(redraw);
  };
}

/** `lazy`, which also tells every `CodeBoundary` when the code arrives or fails. */
export const lazyCode: typeof lazy = (load) =>
  lazy(() => {
    const code = load();
    const settle = () => {
      settled += 1;
      for (const redraw of boundaries) redraw();
    };
    code.then(settle, settle);
    return code;
  });

/**
 * `Suspense` for `lazyCode` parts, without its fixed wait. When React retries
 * a boundary by itself, it holds the result until 300 ms after the last
 * fallback was shown, and parts inside parts add those waits up. An ordinary
 * update is not held, so the boundary makes one as soon as the code settles.
 */
export function CodeBoundary({ fallback, children }: { fallback: ReactNode; children: ReactNode }) {
  useSyncExternalStore(subscribe, () => settled);
  return <Suspense fallback={fallback}>{children}</Suspense>;
}
