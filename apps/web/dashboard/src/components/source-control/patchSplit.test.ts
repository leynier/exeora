import { describe, expect, it } from "vitest";
import { isLargePatch, splitPatch, widestLines } from "./patchSplit.js";

describe("splitPatch", () => {
  it("cuts at every file header and names each file", () => {
    const patch = [
      "diff --git a/src/a.ts b/src/a.ts",
      "--- a/src/a.ts",
      "+++ b/src/a.ts",
      "@@ -1 +1 @@",
      "-x",
      "+y",
      "diff --git a/docs/b.md b/docs/b.md",
      "new file mode 100644",
      "--- /dev/null",
      "+++ b/docs/b.md",
      "@@ -0,0 +1 @@",
      "+hello",
    ].join("\n");
    const files = splitPatch(patch);
    expect(files.map((file) => file.path)).toEqual(["src/a.ts", "docs/b.md"]);
    expect(files[0]?.patch.split("\n")).toHaveLength(6);
    expect(files[1]?.patch).toContain("+hello");
  });

  it("drops what precedes the first header and handles an empty patch", () => {
    expect(splitPatch("")).toEqual([]);
    expect(
      splitPatch("commit abc\n\n    message\n\ndiff --git a/x b/x\n+1").map((f) => f.path),
    ).toEqual(["x"]);
  });
});

describe("isLargePatch", () => {
  const lines = (count: number) => Array.from({ length: count }, () => "+x").join("\n");

  it("draws everyday patches whole, and those of 1,000 lines a part at a time", () => {
    expect(isLargePatch("")).toBe(false);
    expect(isLargePatch(lines(999))).toBe(false);
    expect(isLargePatch(lines(1_000))).toBe(true);
  });

  it("keeps a patch around the limit the way it is drawn", () => {
    expect(isLargePatch(lines(999), true)).toBe(true);
    expect(isLargePatch(lines(500), true)).toBe(true);
    expect(isLargePatch(lines(499), true)).toBe(false);
  });
});

describe("widestLines", () => {
  it("measures the lines of each side, not the headers", () => {
    const patch = [
      `diff --git a/${"long".repeat(50)} b/x`,
      `--- a/${"long".repeat(50)}`,
      "+++ b/x",
      "@@ -1,3 +1,3 @@ function withALongNameThatIsNotALine()",
      " both",
      "-old line",
      "+\ta new line",
      "\\ No newline at end of file",
    ].join("\n");
    expect(widestLines(patch)).toEqual({ old: 8, new: 12 });
    expect(widestLines(`${patch}\n-${"x".repeat(5_000)}`)).toEqual({ old: 1_000, new: 12 });
    expect(widestLines("@@ -1 +1 @@\n-差分\n+差分 ok")).toEqual({ old: 4, new: 7 });
    expect(widestLines("")).toEqual({ old: 0, new: 0 });
  });
});
