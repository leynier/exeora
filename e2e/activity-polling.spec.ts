import { expect, type Page, type Request, test } from "@playwright/test";
import { mockApi, openWorkspace, signedIn } from "./dashboard-mock.js";
import { project } from "./fixtures.js";

/**
 * Reading the activity log is a paid query over the archive, so it is asked for
 * only by the pages that show it, and no more often than new calls get there.
 */

const MINUTE = 60_000;

/** What the activity log was asked for, and how many answers are still to come. */
interface Asked {
  for: string[];
  waiting: number;
}

/** Opens a page and counts what it asks the activity log for. */
async function open(page: Page, path: string, shows: string): Promise<Asked> {
  const asked: Asked = { for: [], waiting: 0 };
  const isIt = (request: Request) => new URL(request.url()).pathname === "/api/tool-calls";
  page.on("request", (request) => {
    if (!isIt(request)) return;
    asked.for.push(new URL(request.url()).search);
    asked.waiting += 1;
  });
  page.on("requestfinished", (request) => {
    if (isIt(request)) asked.waiting -= 1;
  });
  await page.clock.install();
  await signedIn(page);
  await mockApi(page);
  await openWorkspace(page, `/dashboard${path}`);
  await expect(page.getByRole("main").getByText(shows).first()).toBeVisible();
  return asked;
}

/** In steps, each only when the answers are there: the next poll counts from them. */
async function minutes(page: Page, asked: Asked, count: number) {
  for (let step = 0; step < count * 4; step += 1) {
    await expect.poll(() => asked.waiting).toBe(0);
    await page.evaluate(() => fetch("/api/me"));
    await page.clock.runFor(MINUTE / 4);
  }
}

/**
 * How often it was asked for in five minutes, at about once in each: an answer
 * arrives between two steps of 15 s, and moves the rest along by a part of one.
 */
async function expectOnceAMinute(page: Page, asked: Asked) {
  const before = asked.for.length;
  await minutes(page, asked, 5);
  const count = asked.for.length - before;
  expect(count).toBeGreaterThanOrEqual(3);
  expect(count).toBeLessThanOrEqual(5);
}

for (const [name, path, shows] of [
  ["Projects", "/projects", "E2E project"],
  ["Machines", "/machines", "Laptop"],
  ["Clients", "/clients", "On the account URL"],
  ["Settings", "/settings", "Plan"],
  ["Workspace", `/workspace?project=${project.id}`, "main.txt"],
] as const) {
  test(`${name} never asks for the activity log`, async ({ page }) => {
    // The page that opens first is Overview, which does ask, once.
    const asked = await open(page, path, shows);
    const before = asked.for.length;
    expect(before).toBeLessThanOrEqual(1);
    await minutes(page, asked, 3);
    expect(asked.for).toHaveLength(before);
  });
}

test("Overview asks for it once a minute", async ({ page }) => {
  const asked = await open(page, "/", "Recent activity");
  await expect.poll(() => asked.for.length).toBe(1);
  await expectOnceAMinute(page, asked);
});

test("a project asks for its own calls once a minute, and for no others", async ({ page }) => {
  const asked = await open(page, `/projects/${project.id}`, "Recent activity");
  await expect.poll(() => asked.for.at(-1)).toBe(`?projectId=${project.id}`);
  const before = asked.for.length;
  await expectOnceAMinute(page, asked);
  expect(new Set(asked.for.slice(before))).toEqual(new Set([`?projectId=${project.id}`]));
});

for (const path of ["/", "/activity", "/settings", `/workspace?project=${project.id}`]) {
  test(`an expired sign-in still signs out by itself from ${path}`, async ({ page }) => {
    await page.clock.install();
    await signedIn(page);
    await mockApi(page);
    let expired = false;
    await page.route("**/api/**", (route) =>
      expired ? route.fulfill({ status: 401, json: { error: "unauthorized" } }) : route.fallback(),
    );
    await openWorkspace(page, `/dashboard${path}`);
    await expect(page.getByRole("button", { name: "Sign out" })).toBeVisible();

    expired = true;
    await page.clock.runFor(MINUTE / 4);
    await expect(page.getByRole("button", { name: "Sign out" })).toHaveCount(0);
    // Signing out leaves the page, and a page on its way out cannot be asked.
    await expect
      .poll(() =>
        page
          .evaluate(() => sessionStorage.getItem("exeora.access_token"))
          .catch(() => "leaving the page"),
      )
      .toBeNull();
  });
}
