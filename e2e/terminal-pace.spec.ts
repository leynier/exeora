import { expect, test, type WebSocketRoute } from "@playwright/test";
import { mockApi, openWorkspace, project, signedIn } from "./dashboard-mock.js";

const STEP = 32 * 1024;

/** Opens the terminal of the project against a machine the spec plays. */
async function terminal(page: import("@playwright/test").Page) {
  const urls: string[] = [];
  const messages: Array<{ type: string; position?: number; hidden?: boolean }> = [];
  let server: WebSocketRoute | undefined;
  await signedIn(page);
  await mockApi(page);
  await page.route("**/terminal-ticket*", async (route) => {
    const url = new URL("/terminal/connect?ticket=1", new URL(route.request().url()).origin);
    await route.fulfill({ status: 200, json: { url: url.toString(), expiresInMs: 30_000 } });
  });
  await page.routeWebSocket(/\/terminal\/connect/, (socket) => {
    urls.push(socket.url());
    server = socket;
    socket.onMessage((message) => {
      messages.push(JSON.parse(String(message)));
    });
    socket.send(JSON.stringify({ type: "terminal.opened", sessionId: "term" }));
  });
  await openWorkspace(page, `/dashboard/workspace?project=${project.id}&view=terminal`);
  await page.getByRole("button", { name: "Open terminal" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Open terminal" }).click();
  await expect(page.getByText("live shell")).toBeVisible();
  const print = (text: string, position?: number) =>
    server?.send(
      JSON.stringify({ type: "terminal.output", sessionId: "term", data: btoa(text), position }),
    );
  const said = () =>
    messages
      .filter((frame) => frame.type === "terminal.shown")
      .map(({ position, hidden }) => ({
        ...(position === undefined ? {} : { position }),
        ...(hidden === undefined ? {} : { hidden }),
      }));
  const shown = () => said().map((frame) => frame.position);
  return { urls, print, said, shown };
}

test("says what it has drawn, once for every step and not for every key", async ({ page }) => {
  const { urls, print, shown } = await terminal(page);
  expect(new URL(urls[0] ?? "").searchParams.get("flow")).toBe("1");

  print("a prompt $ ", 100);
  print("k", 200);
  await expect(page.locator(".xterm-rows")).toContainText("a prompt $ k");
  expect(shown()).toEqual([]);

  print("first\r\n", STEP);
  print("second\r\n", STEP + 500);
  print("third\r\n", 3 * STEP);
  await expect.poll(shown).toEqual([STEP, 3 * STEP]);
});

test("draws output without positions as before and says nothing", async ({ page }) => {
  const { print, shown } = await terminal(page);
  for (let n = 0; n < 20; n += 1) print(`${"x".repeat(8_000)}\r\n`);
  print("the end");
  await expect(page.locator(".xterm-rows")).toContainText("the end");
  expect(shown()).toEqual([]);
});

/** What a browser tells a page when its tab is hidden or shown. */
async function turn(page: import("@playwright/test").Page, hidden: boolean) {
  await page.evaluate((hidden) => {
    Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
    document.dispatchEvent(new Event("visibilitychange"));
  }, hidden);
}

test("says when nobody sees it, and has the end once somebody does", async ({ page }) => {
  test.slow();
  const { print, said } = await terminal(page);
  print("before\r\n", STEP);
  await expect.poll(said).toEqual([{ position: STEP }]);
  // From here on nothing is drawn, as in a tab that a browser slows down.
  await page.clock.install();
  await page.clock.pauseAt(new Date(Date.now() + 60_000));
  await turn(page, true);
  await expect.poll(said).toEqual([{ position: STEP }, { position: STEP, hidden: true }]);

  // More than xterm keeps, 60 MB, and the end of it.
  const line = `${"x".repeat(78)}\r\n`;
  const frame = line.repeat(6_250);
  let position = STEP;
  for (let n = 0; n < 120; n += 1) {
    position += frame.length;
    print(frame, position);
  }
  position += 100;
  print("the very end $ ", position);
  await page.clock.resume();
  await turn(page, false);
  const rows = page.locator(".xterm-rows");
  await expect(rows).toContainText("the very end $", { timeout: 60_000 });
  const all = said();
  expect(all.filter((frame) => frame.hidden === false)).toHaveLength(1);
  expect(Math.max(...all.map((frame) => frame.position ?? 0))).toBeGreaterThan(position - STEP);
  print("and on", position + 100);
  await expect(rows).toContainText("the very end $ and on");
});

test("says so at once when it opens while nobody sees it", async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(document, "hidden", { configurable: true, value: true });
  });
  const { said } = await terminal(page);
  await expect.poll(said).toEqual([{ hidden: true }]);
  await turn(page, false);
  await expect.poll(said).toEqual([{ hidden: true }, { hidden: false }]);
});
