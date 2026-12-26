import { expect, type Page, test } from "@playwright/test";
import { mockApi, openWorkspace, signedIn } from "./dashboard-mock.js";
import { project } from "./fixtures.js";

/**
 * A refresh that fails is not a page that failed: what was loaded stays on
 * screen under the message, and only a page that never loaded has none.
 */

const POLL = 15_000;

/** The endpoints that answer 503 for as long as they are in the set. */
async function failing(page: Page) {
  const paths = new Set<string>();
  await page.route("**/api/**", async (route) => {
    if (!paths.has(new URL(route.request().url()).pathname)) return route.fallback();
    await route.fulfill({ status: 503, json: { error: "unavailable" } });
  });
  return paths;
}

/** What a browser says when the person comes back to the tab. */
const comeBack = (page: Page) =>
  page.evaluate(() => document.dispatchEvent(new Event("visibilitychange", { bubbles: true })));

/** What the message says above data that stayed, and where there is none. */
const STALE = "Could not refresh. What you see may be out of date.";
const MISSING = "Could not load this data";

const workspaces = `/api/projects/${project.id}/workspaces`;
const cases = [
  { name: "Projects", path: "/projects", fails: "/api/projects", shows: "E2E project" },
  { name: "Overview", path: "/", fails: "/api/machines", shows: "Recent activity" },
  { name: "Machines", path: "/machines", fails: "/api/machines", shows: "Laptop" },
  { name: "Clients", path: "/clients", fails: "/api/projects", shows: "On the account URL" },
  { name: "a project", path: `/projects/${project.id}`, fails: "/api/projects", shows: "Policy" },
  {
    name: "Workspace",
    path: `/workspace?project=${project.id}`,
    fails: workspaces,
    shows: "main.txt",
  },
];

for (const { name, path, fails, shows } of cases) {
  test(`keeps ${name} on screen while a refresh fails, and says so`, async ({ page }) => {
    await page.clock.install();
    await signedIn(page);
    await mockApi(page);
    const down = await failing(page);
    await openWorkspace(page, `/dashboard${path}`);
    const content = page.getByRole("main").getByText(shows).first();
    await expect(content).toBeVisible();

    down.add(fails);
    await page.clock.runFor(POLL);
    // The Workspace says it about its own list, in its own words.
    await expect(page.getByRole("alert")).toContainText(name === "Workspace" ? MISSING : STALE);
    await expect(content).toBeVisible();
    await expect(page.getByText("temporarily unavailable")).toHaveCount(0);

    down.clear();
    await page.clock.runFor(POLL);
    await expect(page.getByRole("alert")).toHaveCount(0);
    await expect(content).toBeVisible();
  });

  test(`says ${name} is unavailable when it never loaded, and loads it later`, async ({ page }) => {
    await page.clock.install();
    await signedIn(page);
    await mockApi(page);
    const down = await failing(page);
    down.add(fails);
    await openWorkspace(page, `/dashboard${path}`);
    const content = page.getByRole("main").getByText(shows).first();
    await expect(page.getByRole("alert")).toContainText(MISSING);
    await expect(content).toHaveCount(0);

    down.clear();
    await page.clock.runFor(POLL);
    await expect(page.getByRole("alert")).toHaveCount(0);
    await expect(content).toBeVisible();
  });
}

for (const [name, path, shows] of [
  ["Projects", "/projects", "E2E project"],
  ["Settings", "/settings", "Plan"],
] as const) {
  test(`keeps ${name} when the account fails to refresh, and asks again by itself`, async ({
    page,
  }) => {
    await page.clock.install();
    await signedIn(page);
    await mockApi(page);
    const down = await failing(page);
    await openWorkspace(page, `/dashboard${path}`);
    const content = page.getByRole("main").getByText(shows).first();
    await expect(content).toBeVisible();

    down.add("/api/me");
    await comeBack(page);
    await expect(page.getByRole("alert")).toContainText(STALE);
    await expect(content).toBeVisible();

    down.clear();
    await page.clock.runFor(POLL);
    await expect(page.getByRole("alert")).toHaveCount(0);
  });
}

test("hides who has access when that cannot be refreshed", async ({ page }) => {
  await page.clock.install();
  await signedIn(page);
  await mockApi(page);
  const down = await failing(page);
  await openWorkspace(page, "/dashboard/clients");
  await expect(page.getByText("On the account URL")).toBeVisible();

  down.add("/api/clients");
  await page.clock.runFor(POLL);
  await expect(page.getByText("Authorization data is temporarily unavailable.")).toBeVisible();
  await expect(page.getByText("On the account URL")).toHaveCount(0);
});

test("asks for the account once while it answers", async ({ page }) => {
  let asked = 0;
  await page.clock.install();
  await signedIn(page);
  await mockApi(page, {
    onRequest: (request) => {
      if (new URL(request.url()).pathname === "/api/me") asked += 1;
    },
  });
  await openWorkspace(page, "/dashboard/projects");
  await expect(page.getByRole("main").getByText("E2E project").first()).toBeVisible();
  const before = asked;
  await page.clock.runFor(4 * POLL);
  expect(asked).toBe(before);
});

test("keeps the calls already listed when loading more of them fails", async ({ page }) => {
  await signedIn(page);
  await mockApi(page);
  let fail = true;
  const call = (id: string, tool: string) => ({
    id,
    projectId: project.id,
    workspaceSlug: null,
    clientName: null,
    tool,
    status: "ok",
    errorCode: null,
    durationMs: 5,
    createdAt: Date.now(),
  });
  await page.route("**/api/tool-calls**", async (route) => {
    const next = new URL(route.request().url()).searchParams.has("cursor");
    if (next && fail) return route.fulfill({ status: 503, json: { error: "unavailable" } });
    await route.fulfill({
      status: 200,
      json: next
        ? { items: [call("c2", "read_file")], cursor: null }
        : { items: [call("c1", "run_command")], cursor: "next" },
    });
  });
  await openWorkspace(page, "/dashboard/activity");
  await expect(page.getByText("run_command")).toBeVisible();

  await page.getByRole("button", { name: "Load more" }).click();
  await expect(page.getByRole("alert")).toContainText("Could not load activity");
  await expect(page.getByText("run_command")).toBeVisible();

  fail = false;
  await page.getByRole("button", { name: "Load more" }).click();
  await expect(page.getByText("read_file")).toBeVisible();
  await expect(page.getByRole("alert")).toHaveCount(0);
});
