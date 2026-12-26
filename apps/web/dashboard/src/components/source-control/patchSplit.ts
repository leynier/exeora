/**
 * A patch of many files, cut into one patch per file.
 *
 * The diff renderer takes one file at a time, and git's aggregate output is
 * one stream. Each `diff --git` header starts a file; what precedes the
 * first header (a commit's message in `git show` output) belongs to none.
 */
export type FilePatch = { path: string; patch: string };

export function splitPatch(patch: string): FilePatch[] {
  const files: FilePatch[] = [];
  const lines = patch.split("\n");
  let current: string[] | null = null;
  let path = "";
  const flush = () => {
    if (current && current.length > 0) files.push({ path, patch: current.join("\n") });
  };
  for (const line of lines) {
    if (line.startsWith("diff --git ")) {
      flush();
      current = [line];
      path = pathOf(line);
      continue;
    }
    if (current) current.push(line);
  }
  flush();
  return files;
}

/** Lines from which a patch is drawn a part at a time (`LargeDiff.tsx`). */
const LARGE_LINES = 1_000;

/**
 * Whether a patch is too long to draw whole. One that is already drawn as a
 * large one stays so until it is half that, so that edits around the limit do
 * not switch it back and forth.
 */
export function isLargePatch(patch: string, already = false): boolean {
  const limit = already ? LARGE_LINES / 2 : LARGE_LINES;
  let lines = 1;
  for (let at = patch.indexOf("\n"); at >= 0 && lines < limit; at = patch.indexOf("\n", at + 1)) {
    lines += 1;
  }
  return lines >= limit;
}

export function countLines(patch: string): number {
  let lines = 1;
  for (let at = patch.indexOf("\n"); at >= 0; at = patch.indexOf("\n", at + 1)) lines += 1;
  return lines;
}

/** Characters that take two columns: Chinese, Japanese and Korean. */
const WIDE =
  /[\u1100-\u115f\u2e80-\ua4cf\uac00-\ud7a3\uf900-\ufaff\ufe30-\ufe6f\uff00-\uff60\uffe0-\uffe6]/g;

/**
 * How many columns the longest line of the old and of the new file takes, so
 * that a patch drawn a part at a time is as wide as all of it. A tab is two,
 * and so is a Chinese, Japanese or Korean character,
 * and lines are cut at a thousand, as the renderer does both.
 */
export function widestLines(patch: string): { old: number; new: number } {
  const widest = { old: 0, new: 0 };
  let inHunk = false;
  for (const line of patch.split("\n")) {
    if (line.startsWith("@@ ")) inHunk = true;
    if (!inHunk || !/^[ +-]/.test(line)) continue;
    const wide = line.slice(0, 1_001).match(WIDE)?.length ?? 0;
    const columns = Math.min(line.length - 1 + line.split("\t").length - 1, 1_000) + wide;
    if (line[0] !== "+") widest.old = Math.max(widest.old, columns);
    if (line[0] !== "-") widest.new = Math.max(widest.new, columns);
  }
  return widest;
}

/** The new path of a `diff --git a/x b/y` line; the old one for a deletion is the same. */
function pathOf(header: string): string {
  const rest = header.slice("diff --git ".length);
  const at = rest.indexOf(" b/");
  if (at >= 0) return rest.slice(at + 3);
  return rest.replace(/^a\//, "");
}
