import { evictDurableObject, runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { BASELINE_CAPABILITIES, encodeMessage } from "@exeora/protocol";
import { afterEach, beforeEach, describe, expect, inject, it, vi } from "vitest";
import { attachFakeExecutor, eventually, freshRelay, relay } from "./relay-do-fixtures.js";
import { MACHINE_QUEUE_LIMIT, VIEWER_QUEUE_LIMIT } from "./relay-do-terminal-viewer.js";

const native = Object.getOwnPropertyDescriptor(WebSocket.prototype, "bufferedAmount");
/** What waits for the viewer of each terminal, by session. */
const waiting = new Map<string, number>();

function pretendQueues() {
  Object.defineProperty(WebSocket.prototype, "bufferedAmount", {
    configurable: true,
    get(this: WebSocket) {
      return waiting.get((this.deserializeAttachment() as { id: string }).id) ?? 0;
    },
  });
}

beforeEach(() => {
  freshRelay();
  waiting.clear();
});

afterEach(() => {
  if (native) Object.defineProperty(WebSocket.prototype, "bufferedAmount", native);
  else Reflect.deleteProperty(WebSocket.prototype, "bufferedAmount");
});

async function machine() {
  const executor = await attachFakeExecutor({
    capabilities: { ...BASELINE_CAPABILITIES, features: ["terminal-v1"], workspaceRouting: true },
  });
  await executor.ack;
  const print = (sessionId: string, text: string) =>
    executor.socket.send(encodeMessage({ type: "terminal.output", sessionId, data: btoa(text) }));
  return { ...executor, print };
}

async function dialTerminal(id: string): Promise<WebSocket> {
  const query = `id=${id}&projectId=prj_test&workspaceId=${id}&workspaceSlug=${id}&cols=80&rows=24`;
  const response = await relay().fetch(
    new Request(`https://relay/caller/terminal?${query}`, { headers: { Upgrade: "websocket" } }),
  );
  if (!response.webSocket) throw new Error("terminal socket was not returned");
  return response.webSocket;
}

async function watch(id: string) {
  const socket = await dialTerminal(id);
  const types: string[] = [];
  let screen = "";
  socket.accept();
  socket.addEventListener("message", (event: MessageEvent) => {
    const frame = JSON.parse(String(event.data)) as { type: string; data?: string };
    types.push(frame.type);
    if (frame.type === "terminal.output") screen += atob(frame.data ?? "");
  });
  return { socket, types, screen: () => screen };
}

/** Waits until the relay has handled everything the machine sent before. */
async function handled(cli: Awaited<ReturnType<typeof machine>>) {
  const id = `after-${crypto.randomUUID()}`;
  const viewer = await watch(id);
  cli.print(id, "handled");
  await eventually(() => expect(viewer.screen()).toBe("handled"));
}

const isBehind = (id: string) =>
  runInDurableObject(relay(), async (_instance, state) =>
    state
      .getWebSockets(`terminal:${id}`)
      .some((socket) => Boolean((socket.deserializeAttachment() as { missed?: unknown }).missed)),
  );

const line = (n: number) => `${String(n).padStart(6, "0")}${"x".repeat(1_018)}\n`;

// The first one here, since it is said once for the whole file.
it("says once in the log when the runtime does not tell what waits", async () => {
  Reflect.deleteProperty(WebSocket.prototype, "bufferedAmount");
  const said = vi.spyOn(console, "error").mockImplementation(() => undefined);
  const cli = await machine();
  const viewer = await watch("v0");
  for (let n = 0; n < 3; n += 1) cli.print("v0", "x");
  await eventually(() => expect(viewer.screen()).toBe("xxx"));
  expect(said.mock.calls.filter(([text]) => String(text).includes("limit is off"))).toHaveLength(1);
  said.mockRestore();
});

describe("a viewer that is behind", () => {
  it("is told how much it missed, sees the end of it, and goes on", async () => {
    pretendQueues();
    const cli = await machine();
    const viewer = await watch("slow");
    cli.print("slow", "before\n");
    await eventually(() => expect(viewer.screen()).toBe("before\n"));

    waiting.set("slow", VIEWER_QUEUE_LIMIT);
    for (let n = 0; n < 100; n += 1) cli.print("slow", line(n));
    await eventually(async () => expect(await isBehind("slow")).toBe(true));
    await handled(cli);
    expect(viewer.screen()).toBe("before\n");

    waiting.set("slow", 0);
    await runDurableObjectAlarm(relay());
    await eventually(() => expect(viewer.screen()).toContain(line(99)));
    cli.print("slow", "after\n");
    await eventually(() => expect(viewer.screen()).toContain("after\n"));

    // Every byte is on the screen or counted, once and in order.
    const [, size, rest = ""] =
      /^before\n[^[]*\[0m\r\n[^[]*\[90m\[(\d+) kB of output not shown[^\n]*\n([\s\S]*)$/.exec(
        viewer.screen(),
      ) ?? [];
    const shown = (rest.length - "after\n".length) / line(0).length;
    expect(rest).toBe(
      `${Array.from({ length: shown }, (_, n) => line(100 - shown + n)).join("")}after\n`,
    );
    expect(Number(size)).toBe(Math.ceil(((100 - shown) * line(0).length) / 1000));
    // The page is told once, behind the end and in front of what follows.
    expect(viewer.types.filter((type) => type === "terminal.missed")).toHaveLength(1);
    expect(viewer.types.at(-2)).toBe("terminal.missed");
    cli.socket.close(1000, "done");
  });

  it("misses nothing when the relay still has all of it", async () => {
    pretendQueues();
    const cli = await machine();
    const viewer = await watch("brief");
    waiting.set("brief", VIEWER_QUEUE_LIMIT);
    for (const text of ["one\n", "two\n", "three\n"]) cli.print("brief", text);
    await eventually(async () => expect(await isBehind("brief")).toBe(true));
    await handled(cli);

    waiting.set("brief", 0);
    cli.print("brief", "four\n");
    await eventually(() => expect(viewer.screen()).toBe("one\ntwo\nthree\nfour\n"));
    expect(viewer.types).not.toContain("terminal.missed");
    cli.socket.close(1000, "done");
  });

  it("goes on after the relay slept", async () => {
    pretendQueues();
    const cli = await machine();
    const viewer = await watch("asleep");
    waiting.set("asleep", VIEWER_QUEUE_LIMIT);
    cli.print("asleep", "kept\n");
    await eventually(async () => expect(await isBehind("asleep")).toBe(true));
    await runDurableObjectAlarm(relay());
    expect(await isBehind("asleep")).toBe(true);

    await evictDurableObject(relay());
    waiting.set("asleep", 0);
    await runDurableObjectAlarm(relay());
    await eventually(() => expect(viewer.screen()).toBe("kept\n"));
    cli.socket.close(1000, "done");
  });

  it("sees the end of the output before the shell's exit", async () => {
    pretendQueues();
    const cli = await machine();
    const viewer = await watch("leaving");
    waiting.set("leaving", VIEWER_QUEUE_LIMIT);
    cli.print("leaving", "last words\n");
    cli.socket.send(encodeMessage({ type: "terminal.exit", sessionId: "leaving", exitCode: 0 }));
    await eventually(() => expect(viewer.types).toContain("terminal.exit"));
    expect(viewer.screen()).toBe("last words\n");
    expect(viewer.types.at(-1)).toBe("terminal.exit");
    cli.socket.close(1000, "done");
  });

  it("is told what it missed when the machine drops", async () => {
    pretendQueues();
    const cli = await machine();
    const viewer = await watch("dropped");
    waiting.set("dropped", VIEWER_QUEUE_LIMIT);
    cli.print("dropped", "x".repeat(5_000));
    await eventually(async () => expect(await isBehind("dropped")).toBe(true));
    cli.socket.close(1000, "offline");
    await eventually(() => expect(viewer.types).toContain("terminal.error"));
    expect(viewer.screen()).toContain("[5 kB of output not shown");
  });

  it("costs nobody else their terminal, their keys or their answer", async () => {
    pretendQueues();
    const cli = await machine();
    const others = 8;
    for (let n = 0; n < others; n += 1) await watch(`slow${n}`);
    // As far as each may get when all the others are behind as well.
    for (let n = 0; n < others; n += 1) waiting.set(`slow${n}`, MACHINE_QUEUE_LIMIT / (others + 1));
    for (let n = 0; n < others; n += 1) cli.print(`slow${n}`, "more\n");
    await eventually(async () => expect(await isBehind(`slow${others - 1}`)).toBe(true));

    const quick = await watch("quick");
    cli.print("quick", "hello\n");
    await eventually(() => expect(quick.screen()).toBe("hello\n"));
    const typed: string[] = [];
    cli.socket.addEventListener("message", (event: MessageEvent) => {
      typed.push(String(event.data));
    });
    quick.socket.send(
      encodeMessage({ type: "terminal.input", sessionId: "quick", data: btoa("k") }),
    );
    await eventually(() => expect(typed.join("")).toContain("terminal.input"));
    expect(await relay().isOnline()).toBe(true);
    cli.socket.close(1000, "done");
  });
});

describe("what the relay keeps of a terminal", () => {
  it("is there after a sleep, also what was printed while someone watched", async () => {
    const cli = await machine();
    const viewer = await watch("watched");
    cli.print("watched", "seen\n");
    await eventually(() => expect(viewer.screen()).toBe("seen\n"));
    await runDurableObjectAlarm(relay());
    await evictDurableObject(relay());
    viewer.socket.close(1000, "reload");
    await eventually(async () => {
      await runInDurableObject(relay(), async (_instance, state) => {
        expect(state.getWebSockets("terminal")).toHaveLength(0);
      });
    });
    const again = await watch("watched");
    await eventually(() => expect(again.screen()).toBe("seen\n"));
    cli.socket.close(1000, "done");
  });
});

// Runs where the runtime tells how much waits in a socket, which the one that
// wrangler installs has to do. CI runs this file with that one as well.
describe.skipIf(!native && !inject("wranglerRuntime"))("the queue of a real socket", () => {
  it("stays within the limits, for one viewer and for many", async () => {
    const cli = await machine();
    const sockets = new Map<string, WebSocket>();
    for (let n = 0; n < 10; n += 1) sockets.set(`v${n}`, await dialTerminal(`v${n}`));
    const queues = () =>
      runInDurableObject(relay(), async (_instance, state) =>
        state
          .getWebSockets("terminal")
          .map((socket) => (socket as WebSocket & { bufferedAmount: number }).bufferedAmount),
      );
    const text = "x".repeat(16_000);
    for (let n = 0; n < 400; n += 1) cli.print("v0", text);
    await eventually(async () => expect(await isBehind("v0")).toBe(true));
    expect(Math.max(...(await queues()))).toBeLessThanOrEqual(VIEWER_QUEUE_LIMIT);
    expect(Math.max(...(await queues()))).toBeGreaterThan(VIEWER_QUEUE_LIMIT - 30_000);

    for (let turn = 0; turn < 200; turn += 1) for (const id of sockets.keys()) cli.print(id, text);
    await eventually(async () => expect(await isBehind("v9")).toBe(true));
    await handled(cli);
    const total = (await queues()).reduce((sum, queued) => sum + queued, 0);
    expect(total).toBeLessThanOrEqual(MACHINE_QUEUE_LIMIT);
    expect(total).toBeGreaterThan(MACHINE_QUEUE_LIMIT * 0.8);
    expect(await relay().isOnline()).toBe(true);
    cli.socket.close(1000, "done");
  });
});
