import { expect, type Page, test } from "@playwright/test";
import { openWorkspace, signedIn } from "./dashboard-mock.js";
import { openInHost } from "./mcp-host.js";
import { mockWorkspaceV2, project } from "./workspace-v2-mock.js";

const FILE = `/dashboard/workspace?project=${project.id}&view=explorer&detail=file:src/main.ts`;

/**
 * Stops the page's clock and never runs a timer of 100 ms or more, so what is
 * drawn cannot have waited for time to pass, however slow the machine is.
 */
async function withoutTime(page: Page) {
  await page.addInitScript(() => {
    performance.now = () => 1_000;
    const start = window.setTimeout.bind(window);
    window.setTimeout = ((run: TimerHandler, delay = 0, ...rest: unknown[]) =>
      delay >= 100 ? 0 : start(run, delay, ...rest)) as typeof window.setTimeout;
  });
}

test("draws a linked file as soon as its code is there", async ({ page }) => {
  await withoutTime(page);
  await signedIn(page);
  await mockWorkspaceV2(page);
  await openWorkspace(page, FILE);

  await expect(page.locator(".cm-content")).toContainText("export const answer = 42;");
  await expect(page.getByRole("treeitem", { name: "readme.md" })).toBeVisible();
});

test("draws the first view and file opened by click as soon as their code is there", async ({
  page,
}) => {
  await withoutTime(page);
  await signedIn(page);
  await mockWorkspaceV2(page);
  await openWorkspace(page, `/dashboard/workspace?project=${project.id}`);
  await expect(page.getByRole("button", { name: /main\.txt/ })).toBeVisible();

  await page.getByRole("button", { name: "Explorer", exact: true }).click();
  await page.getByRole("treeitem", { name: "readme.md" }).click();
  await expect(page.getByRole("heading", { name: "E2E" })).toBeVisible();
});

test("draws ChatGPT's panel as soon as its code is there", async ({ page }) => {
  await withoutTime(page);
  await mockWorkspaceV2(page);
  const panel = await openInHost(page, {
    context: { displayMode: "fullscreen", availableDisplayModes: ["inline", "fullscreen"] },
    input: {},
    result: {
      structuredContent: {
        projectId: project.id,
        workspace: null,
        settings: { defaultTab: "files", showIgnored: false, diffStyle: "unified" },
      },
    },
  });

  await expect(panel.getByRole("treeitem", { name: "readme.md" })).toBeVisible();
});

test("keeps the placeholder until the code arrives, and loads a failed one again on a reload", async ({
  page,
}) => {
  let release = () => {};
  const held = new Promise<void>((resolve) => {
    release = resolve;
  });
  await page.route(/\/assets\/Explorer-[^/]+\.js$/, async (route) => {
    await held;
    await route.abort("connectionreset");
  });
  await signedIn(page);
  await mockWorkspaceV2(page);
  await openWorkspace(page, `/dashboard/workspace?project=${project.id}&view=explorer`);
  await expect(page.getByText("Loading view…")).toBeVisible();

  const failed = page.waitForEvent("pageerror");
  release();
  expect((await failed).message).toContain("dynamically imported module");
  await expect(page.getByText("Loading view…")).toHaveCount(0);

  await page.unroute(/\/assets\/Explorer-[^/]+\.js$/);
  await openWorkspace(page, `/dashboard/workspace?project=${project.id}&view=explorer`);
  await expect(page.getByRole("treeitem", { name: "readme.md" })).toBeVisible();
});
