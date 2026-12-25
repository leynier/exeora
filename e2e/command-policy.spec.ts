import { expect, test } from "@playwright/test";
import { mockApi, openWorkspace, project, signedIn } from "./dashboard-mock.js";

test("command lists can be typed key by key, spaces and new lines included", async ({ page }) => {
  await signedIn(page);
  await mockApi(page);
  const saved: unknown[] = [];
  await page.route(`**/api/projects/${project.id}/policy`, async (route) => {
    saved.push(route.request().postDataJSON());
    await route.fulfill({ json: route.request().postDataJSON() });
  });
  await openWorkspace(page, `/dashboard/projects/${project.id}`);
  await page.getByRole("radio", { name: /Listed commands/ }).check();

  const allow = page.getByRole("textbox", { name: /Commands, one per line/ });
  await allow.pressSequentially("npm\ngit push\n");
  await expect(allow).toHaveValue("npm\ngit push\n");
  const deny = page.getByRole("textbox", { name: /Never run, one per line/ });
  await deny.pressSequentially("sudo\n\n rm * ");
  await expect(deny).toHaveValue("sudo\n\n rm * ");

  // What is saved is the commands, without the blank lines and stray spaces.
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect.poll(() => saved.length).toBe(1);
  expect(saved[0]).toMatchObject({ allow: ["npm", "git push"], deny: ["sudo", "rm *"] });
});
