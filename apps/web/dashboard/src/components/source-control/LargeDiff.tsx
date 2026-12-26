import type { FileDiffOptions } from "@pierre/diffs";
import {
  PatchDiff,
  useWorkerPool,
  Virtualizer,
  WorkerPoolContextProvider,
} from "@pierre/diffs/react";
import DiffWorker from "@pierre/diffs/worker/worker.js?worker";
import { type ReactNode, useEffect, useMemo, useState } from "react";
import { widestLines } from "./patchSplit.js";

/**
 * Patches too long to draw whole: only the rows near the visible ones are in
 * the page, and colours are worked out in one worker that every patch on
 * screen shares and that ends with the last of them.
 */

const pool = {
  workerFactory: () => new DiffWorker(),
  poolSize: 1,
  // The text is already on screen, so a slow network may take its time.
  workerInitializationTimeout: 30_000,
};
const highlighter = { theme: { dark: "pierre-dark", light: "pierre-dark" } as const };

/** The scrolling area large patches are drawn in. */
export function LargeDiffArea({ className, children }: { className: string; children: ReactNode }) {
  return (
    <WorkerPoolContextProvider poolOptions={pool} highlighterOptions={highlighter}>
      <Virtualizer className={className}>{children}</Virtualizer>
    </WorkerPoolContextProvider>
  );
}

/**
 * One file's patch inside a `LargeDiffArea`.
 *
 * It is always drawn as plain text first. Pierre would otherwise keep showing
 * the previous patch until the worker has coloured the new one, and a comment
 * would be about lines that are not on screen. Colours are asked for only
 * once the worker has answered: where it cannot run (ChatGPT's panel loads
 * its code from another origin) Pierre would colour here and freeze the page.
 */
export function LargePatchDiff({
  patch,
  options,
}: {
  patch: string;
  options: FileDiffOptions<undefined, undefined>;
}) {
  const ready = useWorkerReady();
  const [drawn, setDrawn] = useState<string | null>(null);
  useEffect(() => setDrawn(patch), [patch]);
  const plain = !ready || drawn !== patch;
  const width = useMemo(() => widthOf(patch), [patch]);
  return (
    <PatchDiff
      patch={patch}
      options={{
        ...options,
        unsafeCSS: `${options.unsafeCSS ?? ""} ${width}`,
        ...(plain ? { tokenizeMaxLength: 0 } : {}),
      }}
    />
  );
}

/**
 * Keeps the columns as wide as the longest line, on screen or not. They would
 * otherwise follow the rows drawn, and scrolling down would lose the place to
 * the right. A line has a column of padding on each side.
 */
function widthOf(patch: string): string {
  const widest = widestLines(patch);
  const rule = (side: string, columns: number) =>
    `[data-code][data-${side}] { --diffs-code-grid: var(--diffs-grid-number-column-width) minmax(${columns + 2}ch, 1fr); }`;
  return [
    rule("unified", Math.max(widest.old, widest.new)),
    rule("deletions", widest.old),
    rule("additions", widest.new),
  ].join(" ");
}

function useWorkerReady(): boolean {
  const workers = useWorkerPool();
  const [ready, setReady] = useState(() => workers?.isInitialized() ?? false);
  useEffect(() => {
    let current = true;
    workers?.initialize().then(
      () => current && setReady(workers.isInitialized()),
      // The pool has said why in the console; the patch stays plain text.
      () => undefined,
    );
    return () => {
      current = false;
    };
  }, [workers]);
  return ready;
}
