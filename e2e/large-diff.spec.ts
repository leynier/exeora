import {
  expect,
  type Frame,
  type FrameLocator,
  type Page,
  type Route,
  test,
} from "@playwright/test";
import { openInChromeShell } from "./chrome-shell.js";
import { comment, openReview } from "./comment-steps.js";
import { openWorkspace, signedIn } from "./dashboard-mock.js";
import { openInHost } from "./mcp-host.js";
import { mockWorkspaceV2, project } from "./workspace-v2-mock.js";

/**
 * A diff too long to draw whole is drawn a part at a time and coloured in a
 * worker. What is on screen has to be what drawing it whole shows.
 */

const DIFF = `/dashboard/workspace?project=${project.id}&view=source&detail=diff:working:main.txt`;
const ALL = `/dashboard/workspace?project=${project.id}&view=source&detail=diffall:working`;
const WORKER = /\/assets\/worker-[^/]+\.js$/;
const LINE = 20;

/** Line `n` of the changed file; every fifth is replaced, one is very long. */
function body(from: number, to: number, word = "item"): string[] {
  const lines: string[] = [];
  for (let n = from; n <= to; n += 1) {
    const text = `  const value${n} = compute("${word}-${n}", { ready: true }); // note ${n}`;
    if (n % 5 === 0) lines.push(`-${text}`, `+${text.replace("true", "false")}`);
    else lines.push(` ${text}${n === 7 ? " long".repeat(150) : ""}`);
  }
  return lines;
}

function filePatch(path: string, from: number, to: number, word?: string): string {
  const count = to - from + 1;
  return [
    `diff --git a/${path} b/${path}`,
    `--- a/${path}`,
    `+++ b/${path}`,
    `@@ -${from},${count} +${from},${count} @@`,
    ...body(from, to, word),
  ].join("\n");
}

/** Answers every diff with what `patch` gives at that moment. */
async function serveDiff(page: Page, patch: () => string) {
  await signedIn(page);
  await mockWorkspaceV2(page);
  await page.route("**/workspace/diff?*", (route) =>
    route.fulfill({
      json: { kind: "diff", path: "src/main.ts", area: "working", patch: patch() },
    }),
  );
  await page.route("**/workspace/reads", async (route) => {
    const asked = route.request().postDataJSON() as { action: string; area?: string };
    if (asked.action !== "diff_all") return route.fallback();
    await route.fulfill({
      json: {
        kind: "diff_all",
        area: asked.area,
        patch: patch(),
        truncated: false,
        untrackedOmitted: false,
      },
    });
  });
}

const rows = (root: Page | FrameLocator) => root.locator(".git-diff [data-line]");
const line = (root: Page | FrameLocator, n: number) =>
  rows(root)
    .filter({ hasText: `value${n} ` })
    .first();

interface Row {
  key: string;
  text: string;
  /** The colour of every character. */
  colours: string[];
  background: string;
  seen: boolean;
}

/** The rows in the page, and which of them are fully on screen. */
function drawn(page: Page | Frame): Promise<Row[]> {
  return page.evaluate(() => {
    const found: Row[] = [];
    for (const host of document.querySelectorAll(".git-diff diffs-container")) {
      const area = host.closest(".overflow-auto")?.getBoundingClientRect() ?? new DOMRect();
      for (const row of host.shadowRoot?.querySelectorAll<HTMLElement>("[data-line]") ?? []) {
        const box = row.getBoundingClientRect();
        const colours: string[] = [];
        const texts = document.createTreeWalker(row, NodeFilter.SHOW_TEXT);
        for (let node = texts.nextNode(); node; node = texts.nextNode()) {
          const colour = getComputedStyle(node.parentElement ?? row).color;
          colours.push(...Array<string>(node.textContent?.length ?? 0).fill(colour));
        }
        found.push({
          key: `${row.dataset.lineType} ${row.dataset.line}`,
          text: row.textContent ?? "",
          colours,
          background: getComputedStyle(row).backgroundColor,
          // The name of a file may cover the first rows.
          seen: box.top >= area.top + 40 && box.bottom <= area.bottom,
        });
      }
    }
    return found;
  });
}

const isColoured = (row: Row) => new Set(row.colours).size > 2;

/** Waits until every row on screen has the colours of code. */
async function onceColoured(page: Page | Frame): Promise<Row[]> {
  let rows: Row[] = [];
  await expect(async () => {
    rows = await drawn(page);
    const seen = rows.filter((row) => row.seen);
    expect(seen.length).toBeGreaterThan(10);
    expect(seen.filter((row) => !isColoured(row))).toEqual([]);
  }).toPass();
  return rows;
}

const area = (page: Page) => page.locator(".overflow-auto:has(> .git-diff, > div > .git-diff)");
const scrollTo = (page: Page, share: number) =>
  area(page).evaluate((element, at) => {
    element.scrollTop = (element.scrollHeight - element.clientHeight) * at;
  }, share);
const height = (page: Page) =>
  page
    .locator(".git-diff diffs-container")
    .first()
    .evaluate((host) => host.clientHeight);

test("shows the rows, colours and height that drawing it whole would", async ({ page }) => {
  let patch = filePatch("src/main.ts", 1, 200);
  await serveDiff(page, () => patch);
  await openWorkspace(page, DIFF);
  const whole = await onceColoured(page);
  expect(whole).toHaveLength(240);
  const around = (await height(page)) - 240 * LINE;

  for (const [share, from, to] of [
    [0, 1, 200],
    [0.5, 650, 850],
    [1, 1_300, 1_500],
  ] as const) {
    patch = filePatch("src/main.ts", from, to);
    await openWorkspace(page, DIFF);
    const expected = new Map((await onceColoured(page)).map((row) => [row.key, row]));

    patch = filePatch("src/main.ts", 1, 1_500);
    await openWorkspace(page, DIFF);
    await onceColoured(page);
    expect(await height(page)).toBe(1_800 * LINE + around);
    await scrollTo(page, share);
    const seen = (await onceColoured(page)).filter((row) => row.seen);
    expect(seen).toEqual(seen.map((row) => ({ ...expected.get(row.key), seen: true })));
  }
});

test("keeps only the rows near the visible ones in the page", async ({ page }) => {
  let patch = filePatch("src/main.ts", 1, 3_000);
  await serveDiff(page, () => patch);
  await openWorkspace(page, DIFF);
  await onceColoured(page);
  expect((await drawn(page)).length).toBeLessThan(300);

  // The same for many files, none of them long.
  patch = Array.from({ length: 60 }, (_, n) => filePatch(`src/part-${n}.ts`, 1, 50)).join("\n");
  await openWorkspace(page, ALL);
  await onceColoured(page);
  expect((await drawn(page)).length).toBeLessThan(500);
  await expect(page.locator(".git-diff section")).toHaveCount(60);
  await scrollTo(page, 1);
  const last = (await onceColoured(page)).filter((row) => row.seen).at(-1);
  expect(last?.text).toContain("value50");
  expect(page.workers()).toHaveLength(1);
});

test("draws an everyday diff whole, without the worker", async ({ page }) => {
  const asked: string[] = [];
  page.on("request", (request) => asked.push(request.url()));
  await serveDiff(page, () => filePatch("src/main.ts", 1, 500));
  await openWorkspace(page, DIFF);
  expect(await onceColoured(page)).toHaveLength(600);
  expect(page.workers()).toHaveLength(0);
  expect(asked.filter((url) => WORKER.test(url))).toEqual([]);
});

test("ends the worker when no large diff is open", async ({ page }) => {
  await serveDiff(page, () => filePatch("src/main.ts", 1, 3_000));
  await openWorkspace(page, DIFF);
  await onceColoured(page);
  expect(page.workers()).toHaveLength(1);
  await page.getByRole("button", { name: "Explorer", exact: true }).click();
  await page.getByRole("treeitem", { name: "readme.md" }).click();
  await expect(page.locator(".git-diff")).toHaveCount(0);
  await expect.poll(() => page.workers().length).toBe(0);
});

for (const [how, answer] of [
  ["cannot be fetched", { abort: true }],
  ["is not a script", { status: 200, contentType: "text/html", body: "<p>signed out</p>" }],
  ["fails when it starts", { contentType: "text/javascript", body: "throw new Error('no')" }],
  ["never answers", { contentType: "text/javascript", body: "" }],
] as const) {
  test(`reads as plain text when the worker ${how}`, async ({ page }) => {
    await page.route(WORKER, (route) =>
      "abort" in answer ? route.abort("connectionreset") : route.fulfill(answer),
    );
    const asked = page.waitForRequest(WORKER);
    await serveDiff(page, () => filePatch("src/main.ts", 1, 3_000));
    await openWorkspace(page, DIFF);
    await expect(line(page, 1)).toBeVisible();
    await scrollTo(page, 1);
    await expect(line(page, 2999)).toBeVisible();
    await asked;
    // Colouring here instead would freeze the page: the text stays plain.
    await page.waitForTimeout(500);
    const seen = (await drawn(page)).filter((row) => row.seen);
    expect(seen.length).toBeGreaterThan(10);
    expect(seen.filter(isColoured)).toEqual([]);
  });
}

test("reads as plain text when the worker dies, and still shows what changes", async ({ page }) => {
  await page.addInitScript(() => {
    const Started = window.Worker;
    window.Worker = class extends Started {
      constructor(url: string | URL, options?: WorkerOptions) {
        super(url, options);
        // It has answered once, that it is ready, and never does again.
        this.addEventListener("message", () => setTimeout(() => this.terminate()), { once: true });
      }
    };
  });
  let patch = filePatch("src/main.ts", 1, 3_000);
  await serveDiff(page, () => patch);
  await openWorkspace(page, ALL);
  await expect(line(page, 1)).toBeVisible();
  patch = filePatch("src/main.ts", 1, 3_000, "later");
  await expect(line(page, 1)).toContainText("later-1", { timeout: 15_000 });
});

test("draws a large diff the same way in the Chrome side panel", async ({ page }) => {
  await serveDiff(page, () => filePatch("src/main.ts", 1, 3_000));
  const panel = await openInChromeShell(page);
  await panel
    .getByRole("button", { name: /main\.txt/ })
    .first()
    .click();
  await expect(line(panel, 1)).toBeVisible();
  const frame = page.frames().find((each) => each.url().includes("/dashboard/panel"));
  expect(frame).toBeDefined();
  if (frame) expect((await onceColoured(frame)).length).toBeLessThan(300);
  expect(page.workers()).toHaveLength(1);
});

test("reads as plain text in ChatGPT's panel, where the worker is refused", async ({ page }) => {
  await serveDiff(page, () => filePatch("main.txt.ts", 1, 3_000));
  const panel = await openInHost(page, {
    context: { displayMode: "fullscreen", availableDisplayModes: ["inline", "fullscreen"] },
    input: {},
    result: {
      structuredContent: {
        projectId: project.id,
        workspace: null,
        settings: { defaultTab: "source", showIgnored: false, diffStyle: "unified" },
      },
    },
  });
  await panel
    .getByRole("button", { name: /main\.txt/ })
    .first()
    .click();
  await expect(line(panel, 1)).toBeVisible();
  expect(await rows(panel).count()).toBeLessThan(300);
  expect(page.workers()).toHaveLength(0);

  // Asked for, it is drawn whole there too, and then with colours.
  await showWhole(panel).click();
  await expect(rows(panel)).toHaveCount(3_600);
  await expect
    .poll(() =>
      line(panel, 1).evaluate(
        (row) =>
          new Set([...row.querySelectorAll("span")].map((s) => getComputedStyle(s).color)).size,
      ),
    )
    .toBeGreaterThan(2);
});

test("keeps the place when the patch changes, and across the limit", async ({ page }) => {
  let patch = filePatch("src/main.ts", 1, 700);
  await serveDiff(page, () => patch);
  await openWorkspace(page, ALL);
  await onceColoured(page);
  await area(page).evaluate((element) => {
    element.scrollTop = 6_000;
  });
  const top = () => area(page).evaluate((element) => element.scrollTop);
  const first = async () => (await drawn(page)).find((row) => row.seen)?.key;
  const before = await first();

  // Grows past the limit, changes while large, and shrinks back: all by the refresh.
  for (const [last, word] of [
    [2_000, "grown"],
    [2_000, "again"],
    [400, "small"],
  ] as const) {
    patch = filePatch("src/main.ts", 1, last, word);
    await expect(
      rows(page)
        .filter({ hasText: `"${word}-` })
        .first(),
    ).toBeAttached({ timeout: 15_000 });
    await onceColoured(page);
    expect(await top()).toBe(6_000);
    expect(await first()).toBe(before);
  }
});

test("is as wide as its longest line, and keeps the place to the right", async ({ page }) => {
  let patch = filePatch("src/main.ts", 1, 200);
  await serveDiff(page, () => patch);
  const code = page.locator(".git-diff code").first();
  const width = () => code.evaluate((element) => element.scrollWidth);
  await openWorkspace(page, DIFF);
  await onceColoured(page);
  const whole = await width();

  patch = filePatch("src/main.ts", 1, 3_000);
  await openWorkspace(page, DIFF);
  await onceColoured(page);
  await code.evaluate((element) => element.scrollTo({ left: 2_000 }));
  await scrollTo(page, 0.5);
  await expect(line(page, 1500)).toBeAttached();
  await expect(line(page, 7)).toHaveCount(0);
  expect(await code.evaluate((element) => element.scrollLeft)).toBe(2_000);
  // The numbers of a longer file take one column more.
  expect(Math.abs((await width()) - whole)).toBeLessThan(20);
});

test("comments on lines far down a large diff, after shift-selecting them", async ({ page }) => {
  await serveDiff(page, () => filePatch("src/main.ts", 1, 3_000));
  await openWorkspace(page, DIFF);
  await onceColoured(page);
  await scrollTo(page, 0.5);
  const numbers = page.locator('[data-column-number][data-line-type="change-addition"]');
  await expect(numbers.filter({ hasText: "1500" })).toBeVisible();
  await numbers.filter({ hasText: "1500" }).click();
  await numbers.filter({ hasText: "1505" }).click({ modifiers: ["Shift"] });
  await comment(page, "Comment on the selected lines", "Far down");
  const review = await openReview(page);
  await expect(
    review.getByRole("listitem", { name: /^Comment on src\/main\.ts, working tree diff/ }),
  ).toContainText("value1505");
});

const showWhole = (root: Page | FrameLocator) =>
  root.getByRole("button", { name: "Show whole diff", exact: true });
const top = (page: Page) => area(page).evaluate((element) => element.scrollTop);

test("draws the whole diff when asked, from the same place, until another one opens", async ({
  page,
}) => {
  let patch = filePatch("src/main.ts", 1, 1_500);
  await serveDiff(page, () => patch);
  await openWorkspace(page, ALL);
  await onceColoured(page);
  await expect(page.getByText(/^Find and select all only cover the lines near/)).toContainText(
    "Showing all 1,804 takes 1 second or more.",
  );
  await area(page).evaluate((element) => {
    element.scrollTop = 12_000;
  });
  await expect(line(page, 500)).toBeVisible();
  const before = (await onceColoured(page)).filter((row) => row.seen);
  const at = await top(page);

  await showWhole(page).focus();
  await page.keyboard.press("Enter");
  await expect(rows(page)).toHaveCount(1_800);
  await expect(showWhole(page)).toHaveCount(0);
  const after = (await onceColoured(page)).filter((row) => row.seen);
  expect(await top(page)).toBe(at);
  // The notice above has gone, so there is room for a few rows more.
  expect(after.length).toBeGreaterThanOrEqual(before.length);
  const same = new Map(after.map((row) => [row.key, row]));
  expect(before.slice(0, 10).map((row) => same.get(row.key))).toEqual(before.slice(0, 10));
  await expect(page.locator(".git-diff [data-line]", { hasText: "value1500 " })).toHaveCount(2);
  expect(page.workers()).toHaveLength(0);
  // The keyboard goes on in the diff.
  await page.keyboard.press("End");
  await expect(line(page, 1500)).toBeInViewport();

  // It stays whole when the patch changes.
  patch = filePatch("src/main.ts", 1, 1_500, "later");
  await expect(line(page, 1)).toContainText("later-1", { timeout: 15_000 });
  await expect(rows(page)).toHaveCount(1_800);

  await page
    .getByRole("button", { name: /main\.txt/ })
    .first()
    .click();
  await expect(showWhole(page)).toBeVisible();
  expect(await rows(page).count()).toBeLessThan(300);
});

test("leaves the keyboard where the person went while the diff was being drawn", async ({
  page,
}) => {
  // No worker, so the colours are asked for only when the button is pressed.
  await page.route(WORKER, (route) => route.abort("connectionreset"));
  await serveDiff(page, () => filePatch("src/main.ts", 1, 1_500));
  await openWorkspace(page, ALL);
  await expect(line(page, 1)).toBeVisible();
  let arrive = () => {};
  const late = new Promise<void>((resolve) => {
    arrive = resolve;
  });
  let held = 0;
  await page.route(/\/assets\//, async (route) => {
    held += 1;
    await late;
    await route.continue();
  });
  await showWhole(page).click();
  await expect(page.getByText(/^Drawing all 1,804 lines/)).toBeVisible();
  await expect.poll(() => held).toBeGreaterThan(0);

  const message = page.getByRole("textbox", { name: "Commit message" });
  await message.click();
  await page.keyboard.type("written while ");
  arrive();
  await page.keyboard.type("it is drawn, and after", { delay: 40 });
  await expect(rows(page)).toHaveCount(1_800);
  await page.keyboard.type(" that");
  await expect(message).toHaveValue("written while it is drawn, and after that");
  await expect(message).toBeFocused();
});

test("offers no whole diff where it is whole already", async ({ page }) => {
  await serveDiff(page, () => filePatch("src/main.ts", 1, 500));
  await openWorkspace(page, DIFF);
  await onceColoured(page);
  await expect(showWhole(page)).toHaveCount(0);
});

test("says that a very large diff is being drawn before the page stops answering", async ({
  page,
}) => {
  test.slow();
  await serveDiff(page, () => filePatch("src/main.ts", 1, 5_000));
  await openWorkspace(page, DIFF);
  await onceColoured(page);
  await expect(page.getByRole("status").filter({ hasText: "Find and select all" })).toContainText(
    "Showing all 6,004 takes 3 seconds or more and freezes the page meanwhile.",
  );
  // What was painted, and for how long, before the rows are there.
  await page.evaluate(() => {
    const seen: { painted: boolean } = { painted: false };
    Object.assign(window, { seen });
    const look = () => {
      const status = [...document.querySelectorAll("[role=status]")].some((element) =>
        element.textContent?.startsWith("Drawing all 6,004 lines."),
      );
      if (status) seen.painted = true;
      requestAnimationFrame(look);
    };
    look();
  });
  await showWhole(page).click();
  await expect(rows(page)).toHaveCount(6_000, { timeout: 30_000 });
  expect(
    await page.evaluate(() => (window as unknown as { seen: { painted: boolean } }).seen.painted),
  ).toBe(true);
});

for (const [how, answer] of [
  ["is lost", (route: Route) => route.abort("connectionreset")],
  ["hangs", () => undefined],
] as const) {
  test(`draws the whole text when the connection ${how}`, async ({ page }) => {
    // The worker cannot start, so no colour was loaded either.
    await page.route(WORKER, (route) => route.abort("connectionreset"));
    await serveDiff(page, () => filePatch("src/main.ts", 1, 1_500));
    await openWorkspace(page, DIFF);
    await expect(line(page, 1)).toBeVisible();
    await page.route(/\/assets\//, answer);
    await showWhole(page).click();
    await expect(rows(page)).toHaveCount(1_800, { timeout: 15_000 });
    await expect(line(page, 1500)).toBeAttached();
  });
}
