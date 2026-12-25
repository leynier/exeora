import { expect, type FrameLocator, type Page } from "@playwright/test";

/** The steps of writing a comment, the same wherever the Workspace is shown. */

type Root = Page | FrameLocator;

/** Selects the first line of the open file in the editor. */
export async function selectFirstLine(page: Page, root: Root) {
  const editor = root.locator(".cm-content");
  await expect(editor).toContainText("export const answer = 42;");
  await editor.locator(".cm-line").first().click();
  await page.keyboard.press("Home");
  await page.keyboard.press("Shift+End");
}

export async function comment(root: Root, button: string, text: string) {
  await root.getByRole("button", { name: button }).click();
  const dialog = root.getByRole("dialog", { name: "Comment on the selection" });
  await dialog.getByLabel("Comment").fill(text);
  await dialog.getByRole("button", { name: "Add comment" }).click();
  await expect(dialog).toBeHidden();
}

export async function openReview(root: Root) {
  await root.getByRole("button", { name: /^Comments, \d+ waiting$/ }).click();
  return root.getByRole("dialog", { name: "Comments" });
}

/** The comments waiting in the review, apart from the batches already attached. */
export const waiting = (review: ReturnType<Root["getByRole"]>) =>
  review.getByRole("region", { name: "Waiting comments" }).getByRole("listitem");
