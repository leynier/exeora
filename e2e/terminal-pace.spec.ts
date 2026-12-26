import { expect, test, type WebSocketRoute } from "@playwright/test";
import { mockApi, openWorkspace, project, signedIn } from "./dashboard-mock.js";

const STEP = 32 * 1024;

/** Opens the terminal of the project against a machine the spec plays. */
async function terminal(page: import("@playwright/test").Page) {
  const urls: string[] = [];
  const said: Array<{ type: string; position?: number }> = [];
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
      said.push(JSON.parse(String(message)));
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
  const shown = () =>
    said.filter((frame) => frame.type === "terminal.shown").map((frame) => frame.position);
  return { urls, print, shown };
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
