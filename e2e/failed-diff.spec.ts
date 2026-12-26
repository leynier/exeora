import { expect, test } from "@playwright/test";
import { openWorkspace, signedIn } from "./dashboard-mock.js";
import { commits, mockWorkspaceV2, project } from "./workspace-v2-mock.js";

/**
 * A diff that could not be read is not an empty one: the page says what went
 * wrong and offers to try again, and never that there is nothing to show.
 */

const OFFLINE = "The machine is not connected.";
const patch =
  "diff --git a/main.txt b/main.txt\n--- a/main.txt\n+++ b/main.txt\n@@ -1 +1 @@\n-old\n+new";
const oid = commits[0]?.oid;

for (const [name, detail, asks, empty] of [
  ["one file", "diff:working:main.txt", "diff", "No textual diff"],
  ["all changes", "diffall:working", "diff_all", "Working tree clean"],
  ["everything staged", "diffall:staged", "diff_all", "Nothing staged"],
  ["a commit", `commitdiff:${oid}`, "commit_diff", "No textual diff"],
  ["a branch", "range:main", "range_diff", "Nothing to compare"],
] as const) {
  test(`says why the diff of ${name} could not be read, and reads it again`, async ({ page }) => {
    let down = true;
    let changes = true;
    await signedIn(page);
    await mockWorkspaceV2(page);
    const answer = () =>
      down
        ? { status: 503, json: { error: "LOCAL_EXECUTOR_OFFLINE", message: OFFLINE } }
        : {
            json: {
              kind: asks,
              patch: changes ? patch : "",
              binary: false,
              truncated: false,
              untrackedOmitted: false,
              files: [],
              mergeBase: "0123456789",
            },
          };
    await page.route("**/workspace/diff?*", (route) => route.fulfill(answer()));
    await page.route("**/workspace/reads", (route) =>
      route.request().postDataJSON().action === asks ? route.fulfill(answer()) : route.fallback(),
    );
    const open = `/dashboard/workspace?project=${project.id}&view=source&detail=${detail}`;
    await openWorkspace(page, open);

    const alert = page.getByRole("alert").filter({ hasText: "Could not load this diff" });
    await expect(alert).toContainText(OFFLINE);
    await expect(page.getByText(empty)).toHaveCount(0);

    down = false;
    await alert.getByRole("button", { name: "Try again" }).click();
    await expect(page.locator(".git-diff")).toBeVisible();
    await expect(alert).toHaveCount(0);

    // One that is really empty still says so.
    changes = false;
    await openWorkspace(page, open);
    await expect(page.getByText(empty)).toBeVisible();
    await expect(alert).toHaveCount(0);
  });
}

for (const area of ["working", "staged"]) {
  test(`says nothing about a ${area} file while the list of changes cannot be read`, async ({
    page,
  }) => {
    let down = true;
    await signedIn(page);
    await mockWorkspaceV2(page);
    const failure = { status: 503, json: { error: "LOCAL_EXECUTOR_OFFLINE", message: OFFLINE } };
    await page.route("**/workspace/status*", (route) =>
      down ? route.fulfill(failure) : route.fallback(),
    );
    await page.route("**/workspace/diff?*", (route) =>
      route.fulfill({ json: { kind: "diff", path: "main.txt", area, patch, binary: false } }),
    );
    await openWorkspace(
      page,
      `/dashboard/workspace?project=${project.id}&view=source&detail=diff:${area}:main.txt`,
    );

    const alert = page.getByRole("alert").filter({ hasText: OFFLINE });
    await expect(alert).toBeVisible();
    await expect(page.getByText("No textual diff")).toHaveCount(0);

    down = false;
    await alert.getByRole("button", { name: "Try again" }).click();
    await expect(alert).toHaveCount(0);
    // The list that arrives has the file changed and not staged, so only one of
    // the two is still there to show.
    await expect(page.locator(".git-diff")).toHaveCount(area === "working" ? 1 : 0);
    await expect(page.getByText("No textual diff")).toHaveCount(0);
  });
}
