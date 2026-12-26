import { expect, type Page, test } from "@playwright/test";
import { mockApi, openWorkspace, signedIn } from "./dashboard-mock.js";
import { project } from "./fixtures.js";

/**
 * Reading the activity log is a paid query over the archive, so it is asked for
 * only by the pages that show it, and no more often than new calls get there.
 */

const MINUTE = 60_000;

/** Opens a page and counts what it asks the activity log for. */
async function open(page: Page, path: string, shows: string) {
  const asked: string[] = [];
  await page.clock.install();
  await signedIn(page);
  await mockApi(page, {
    onRequest: (request) => {
      const url = new URL(request.url());
      if (url.pathname === "/api/tool-calls") asked.push(url.search);
    },
  });
  await openWorkspace(page, `/dashboard${path}`);
  await expect(page.getByRole("main").getByText(shows).first()).toBeVisible();
  return asked;
}

/** In steps, so that each answer arrives before the next poll is due. */
async function minutes(page: Page, count: number) {
  for (let step = 0; step < count * 4; step += 1) {
    await page.clock.runFor(MINUTE / 4);
    await page.evaluate(() => fetch("/api/me"));
  }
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
    const before = asked.length;
    expect(before).toBeLessThanOrEqual(1);
    await minutes(page, 3);
    expect(asked).toHaveLength(before);
  });
}

test("Overview asks for it once a minute", async ({ page }) => {
  const asked = await open(page, "/", "Recent activity");
  await expect.poll(() => asked.length).toBe(1);
  await minutes(page, 3);
  expect(asked).toHaveLength(4);
});

test("a project asks for its own calls once a minute, and for no others", async ({ page }) => {
  const asked = await open(page, `/projects/${project.id}`, "Recent activity");
  await expect.poll(() => asked.at(-1)).toBe(`?projectId=${project.id}`);
  const before = asked.length;
  await minutes(page, 3);
  expect(asked.slice(before)).toEqual(Array(3).fill(`?projectId=${project.id}`));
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
