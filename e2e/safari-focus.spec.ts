import { expect, type Page, test } from "@playwright/test";
import { mockApi, openWorkspace, project, signedIn, workspace } from "./dashboard-mock.js";

/**
 * Safari does not focus a button that is clicked: pressing the mouse on one
 * blurs whatever had focus, with nothing named as taking it. The suite runs in
 * Chromium, so the same sequence of events is produced here by hand.
 */
async function focusLikeSafari(page: Page) {
  await page.addInitScript(() => {
    document.addEventListener(
      "mousedown",
      (event) => {
        if (!(event.target instanceof Element) || !event.target.closest("button")) return;
        event.preventDefault();
        if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
      },
      true,
    );
  });
}

test.beforeEach(async ({ page }) => {
  await focusLikeSafari(page);
  await signedIn(page);
  await mockApi(page);
});

test("a select's option can be clicked", async ({ page }) => {
  await openWorkspace(page, `/dashboard/workspace?project=${project.id}`);
  await page.getByRole("button", { name: "Workspace main · default branch · Laptop" }).click();
  await page.getByRole("option", { name: "feature/trees · Laptop" }).click();
  await expect(page).toHaveURL(
    `/dashboard/workspace?project=${project.id}&workspace=${workspace.slug}`,
  );
});

test("a branch can be clicked", async ({ page }) => {
  await openWorkspace(page, `/dashboard/workspace?project=${project.id}`);
  await page.getByRole("button", { name: "Current branch main" }).click();
  await page
    .getByRole("dialog", { name: "Branches" })
    .getByRole("option", { name: /experiment/ })
    .first()
    .click();
  await expect(page.getByRole("button", { name: "Current branch experiment" })).toBeVisible();
});

test("a menu's item can be clicked, and leaving the menu closes it", async ({ page }) => {
  await openWorkspace(page, `/dashboard/projects/${project.id}`);
  const trigger = page.getByRole("button", { name: `Actions for ${project.name}` });
  await trigger.click();
  await expect(page.getByRole("menu")).toBeVisible();
  await page.getByRole("heading", { name: project.name }).first().click();
  await expect(page.getByRole("menu")).toBeHidden();

  await trigger.click();
  await page.getByRole("menuitem").first().click();
  await expect(page.getByRole("dialog")).toBeVisible();
});
