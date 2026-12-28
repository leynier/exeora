import { evictDurableObject, runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import {
  BASELINE_CAPABILITIES,
  decodeRelayMessage,
  encodeMessage,
  TERMINAL_FLOW_FEATURE,
} from "@exeora/protocol";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { attachFakeExecutor, eventually, freshRelay, relay } from "./relay-do-fixtures.js";

beforeEach(freshRelay);

type Frame = {
  type: string;
  sessionId?: string;
  position?: number;
  hidden?: boolean;
  flow?: boolean;
  data?: string;
};

async function machine({ paces = true } = {}) {
  const executor = await attachFakeExecutor({
    capabilities: {
      ...BASELINE_CAPABILITIES,
      features: ["terminal-v1", ...(paces ? [TERMINAL_FLOW_FEATURE] : [])],
      workspaceRouting: true,
    },
  });
  await executor.ack;
  const frames: Frame[] = [];
  executor.socket.addEventListener("message", (event: MessageEvent) => {
    const message = decodeRelayMessage(String(event.data));
    if (message?.type.startsWith("terminal.")) frames.push(message as Frame);
  });
  const print = (text: string, position?: number) =>
    executor.socket.send(
      encodeMessage({ type: "terminal.output", sessionId: "term", data: btoa(text), position }),
    );
  return { ...executor, frames, print };
}

async function watch({ answers = true } = {}) {
  const response = await relay().fetch(
    new Request(
      `https://relay/caller/terminal?id=term&projectId=prj_test&cols=80&rows=24${answers ? "&flow=1" : ""}`,
      { headers: { Upgrade: "websocket" } },
    ),
  );
  const socket = response.webSocket;
  if (!socket) throw new Error("terminal socket was not returned");
  const frames: Frame[] = [];
  socket.accept();
  socket.addEventListener("message", (event: MessageEvent) => {
    frames.push(JSON.parse(String(event.data)));
  });
  const say = (message: unknown) => socket.send(JSON.stringify(message));
  return { socket, frames, say };
}

const key = { type: "terminal.input", sessionId: "term", data: btoa("k") };
const open = {
  type: "terminal.open",
  sessionId: "term",
  projectId: "prj_test",
  cols: 80,
  rows: 24,
};
/** The viewer is gone, and what was sent counts as shown. */
const alone = { type: "terminal.shown", sessionId: "term" };

describe("the pace of a terminal", () => {
  it.each([
    { paces: true, answers: true, asked: true },
    { paces: true, answers: false, asked: false },
    { paces: false, answers: true, asked: false },
    { paces: false, answers: false, asked: false },
  ])("is the viewer's only when both sides know how: %o", async ({ paces, answers, asked }) => {
    const cli = await machine({ paces });
    const viewer = await watch({ answers });
    await eventually(() =>
      expect(cli.frames).toEqual([{ ...open, ...(asked ? { flow: true } : {}) }]),
    );
    cli.print("hello", asked ? 5 : undefined);
    await eventually(() => expect(viewer.frames).toHaveLength(1));
    expect(viewer.frames[0]).toEqual({
      type: "terminal.output",
      sessionId: "term",
      data: btoa("hello"),
      ...(asked ? { position: 5 } : {}),
    });

    viewer.say({ type: "terminal.shown", sessionId: "term", position: 5 });
    viewer.say(key);
    await eventually(() => expect(cli.frames.at(-1)).toEqual(key));
    const shown = cli.frames.filter((frame) => frame.type === "terminal.shown");
    expect(shown).toEqual(asked ? [{ ...alone, position: 5 }] : []);

    viewer.socket.close(1000, "left");
    await eventually(async () => {
      await runInDurableObject(relay(), async (_instance, state) => {
        expect(state.getWebSockets("terminal")).toHaveLength(0);
      });
    });
    await eventually(() => expect(cli.frames.at(-1)).toEqual(asked ? alone : key));
    cli.socket.close(1000, "done");
  });

  it("ignores what is not an answer to its output", async () => {
    const cli = await machine();
    const viewer = await watch();
    await eventually(() => expect(cli.frames).toHaveLength(1));
    for (const position of [undefined, null, -1, 1.5, "7", 1e300, {}]) {
      viewer.say({ type: "terminal.shown", sessionId: "term", position });
    }
    viewer.say({ type: "terminal.shown", sessionId: "another", position: 1 });
    viewer.say({ type: "terminal.shown", position: 1 });
    viewer.say({ type: "terminal.shown", sessionId: "term", hidden: "yes" });
    viewer.say({ type: "terminal.shown", sessionId: "another", hidden: true });
    viewer.say(key);
    await eventually(() => expect(cli.frames.at(-1)).toEqual(key));
    expect(cli.frames).toEqual([{ ...open, flow: true }, key]);
    cli.socket.close(1000, "done");
  });

  it("does not take an answer for somebody using the terminal", async () => {
    const cli = await machine();
    const viewer = await watch();
    const lastActivity = () =>
      runInDurableObject(relay(), async (_instance, state) => {
        const [attachment] = state
          .getWebSockets("terminal")
          .map((socket) => socket.deserializeAttachment() as { lastActivityAt: number });
        return attachment?.lastActivityAt;
      });
    const before = await lastActivity();
    await new Promise((resolve) => setTimeout(resolve, 5));
    viewer.say({ type: "terminal.shown", sessionId: "term", position: 1 });
    await eventually(() => expect(cli.frames.at(-1)?.type).toBe("terminal.shown"));
    expect(await lastActivity()).toBe(before);
    cli.socket.close(1000, "done");
  });

  it("is nobody's while nobody watches, and the next viewer's again", async () => {
    const cli = await machine();
    const viewer = await watch();
    viewer.socket.close(1000, "left");
    await eventually(() => expect(cli.frames.at(-1)).toEqual(alone));
    // Still on its way when the CLI heard that the viewer left.
    cli.print("late\n", 100_000);
    cli.print("on\n");

    const next = await watch();
    await eventually(() =>
      expect(next.frames.map((frame) => frame.type)).toContain("terminal.output"),
    );
    next.say({ type: "terminal.shown", sessionId: "term", position: 200_000 });
    await eventually(() => expect(cli.frames.at(-1)).toEqual({ ...alone, position: 200_000 }));
    expect(cli.frames).toEqual([
      { ...open, flow: true },
      alone,
      { ...open, flow: true },
      { ...alone, position: 200_000 },
    ]);
    cli.socket.close(1000, "done");
  });

  it("goes on after the relay slept", async () => {
    const cli = await machine();
    const viewer = await watch();
    cli.print("before\n", 100);
    await eventually(() => expect(viewer.frames).toHaveLength(1));
    await runDurableObjectAlarm(relay());
    await evictDurableObject(relay());

    viewer.say({ type: "terminal.shown", sessionId: "term", position: 100 });
    await eventually(() => expect(cli.frames.at(-1)).toEqual({ ...alone, position: 100 }));
    cli.print("after\n", 200);
    await eventually(() => expect(viewer.frames.at(-1)?.position).toBe(200));
    await evictDurableObject(relay());
    viewer.socket.close(1000, "left");
    await eventually(() => expect(cli.frames.at(-1)).toEqual(alone));
    cli.socket.close(1000, "done");
  });

  it("passes on what a viewer says twice or late, for the CLI to judge, in its order", async () => {
    const cli = await machine();
    const viewer = await watch();
    const said = [5, 5, 3, 9];
    for (const position of said)
      viewer.say({ type: "terminal.shown", sessionId: "term", position });
    await eventually(() => expect(cli.frames).toHaveLength(1 + said.length));
    expect(cli.frames.slice(1).map((frame) => frame.position)).toEqual(said);
    cli.socket.close(1000, "done");
  });

  it("is the relay's own while nobody sees the viewer", async () => {
    const cli = await machine();
    const viewer = await watch();
    const answers = () =>
      cli.frames.filter((frame) => frame.type === "terminal.shown").map((frame) => frame.position);
    // The CLI waits for an answer when the page is hidden, and gets it.
    cli.print("one\n", 600_000);
    await eventually(() => expect(viewer.frames).toHaveLength(1));
    viewer.say({ ...alone, position: 1_000, hidden: true });
    await eventually(() => expect(answers()).toEqual([600_000]));
    // From here on once for every step, and also after the relay slept.
    cli.print("two\n", 610_000);
    cli.print("three\n", 640_000);
    await eventually(() => expect(answers()).toEqual([600_000, 640_000]));
    await evictDurableObject(relay());
    cli.print("four\n", 700_000);
    await eventually(() => expect(answers()).toEqual([600_000, 640_000, 700_000]));

    // What it draws meanwhile is not passed on. Seen again it answers itself.
    viewer.say({ ...alone, position: 610_000 });
    viewer.say({ ...alone, position: 650_000, hidden: false });
    await eventually(() => expect(answers().at(-1)).toBe(650_000));
    cli.print("five\n", 900_000);
    await eventually(() => expect(viewer.frames.at(-1)?.position).toBe(900_000));
    viewer.say({ ...alone, position: 900_000 });
    await eventually(() => expect(answers().at(-1)).toBe(900_000));
    expect(answers()).toEqual([600_000, 640_000, 700_000, 650_000, 900_000]);

    // Without a position the CLI would take it that the viewer left.
    viewer.say({ ...alone, hidden: true });
    viewer.say({ ...alone, hidden: false });
    viewer.say(key);
    await eventually(() => expect(cli.frames.at(-1)).toEqual(key));
    expect(answers()).toEqual([600_000, 640_000, 700_000, 650_000, 900_000, 900_000]);
    cli.socket.close(1000, "done");
  });

  it("is not the relay's for the window that takes over from a hidden one", async () => {
    const cli = await machine();
    const first = await watch();
    first.say({ ...alone, hidden: true });
    const second = await watch();
    first.say({ ...alone, hidden: true });
    cli.print("on\n", 500_000);
    await eventually(() => expect(second.frames.at(-1)?.position).toBe(500_000));
    second.say({ ...alone, position: 500_000 });
    await eventually(() => expect(cli.frames.at(-1)).toEqual({ ...alone, position: 500_000 }));
    expect(cli.frames).toEqual([
      { ...open, flow: true },
      alone,
      { ...open, flow: true },
      { ...alone, position: 500_000 },
    ]);
    cli.socket.close(1000, "done");
  });

  it("asks nothing of an older CLI when nobody sees the viewer", async () => {
    const older = await machine({ paces: false });
    const viewer = await watch();
    viewer.say({ ...alone, hidden: true });
    older.print("old\n");
    viewer.say(key);
    await eventually(() => expect(older.frames.at(-1)).toEqual(key));
    expect(older.frames).toEqual([open, key]);
    older.socket.close(1000, "done");
  });

  it("ends with the machine, and a page that comes back starts over", async () => {
    const cli = await machine();
    const viewer = await watch();
    cli.socket.close(1000, "restart");
    await eventually(() => expect(viewer.frames.at(-1)?.type).toBe("terminal.error"));

    // An older CLI after the restart: nothing is asked of it.
    const older = await machine({ paces: false });
    const back = await watch();
    back.say({ type: "terminal.shown", sessionId: "term", position: 7 });
    back.say(key);
    await eventually(() => expect(older.frames.at(-1)).toEqual(key));
    expect(older.frames).toEqual([open, key]);
    older.socket.close(1000, "done");
  });

  it("passes to the window that takes the terminal over, and stays with it", async () => {
    const cli = await machine();
    const first = await watch();
    const second = await watch();
    await eventually(() =>
      expect(cli.frames).toEqual([{ ...open, flow: true }, alone, { ...open, flow: true }]),
    );
    // What the first one still says, and its close, change nothing any more.
    first.say({ type: "terminal.shown", sessionId: "term", position: 1 });
    first.socket.close(1000, "left");
    await eventually(async () => {
      await runInDurableObject(relay(), async (_instance, state) => {
        expect(state.getWebSockets("terminal")).toHaveLength(1);
      });
    });
    second.say({ type: "terminal.shown", sessionId: "term", position: 2 });
    await eventually(() => expect(cli.frames.at(-1)).toEqual({ ...alone, position: 2 }));
    expect(cli.frames).toHaveLength(4);
    cli.socket.close(1000, "done");
  });
});

describe("a viewer that is behind and answers", () => {
  const native = Object.getOwnPropertyDescriptor(WebSocket.prototype, "bufferedAmount");
  let waiting = 0;
  beforeEach(() => {
    waiting = 0;
    Object.defineProperty(WebSocket.prototype, "bufferedAmount", {
      configurable: true,
      get: () => waiting,
    });
  });
  afterEach(() => {
    if (native) Object.defineProperty(WebSocket.prototype, "bufferedAmount", native);
    else Reflect.deleteProperty(WebSocket.prototype, "bufferedAmount");
  });

  it("goes on with its next answer, and can answer for what it missed", async () => {
    const cli = await machine();
    const viewer = await watch();
    waiting = 1e9;
    for (let n = 1; n <= 5; n += 1) cli.print("x".repeat(16_000), n * 16_000);
    await eventually(async () => {
      await runInDurableObject(relay(), async (_instance, state) => {
        const [attachment] = state
          .getWebSockets("terminal")
          .map((socket) => socket.deserializeAttachment() as { missed?: { frames: number } });
        expect(attachment?.missed?.frames).toBe(5);
      });
    });
    expect(viewer.frames).toEqual([]);
    waiting = 0;
    viewer.say({ type: "terminal.shown", sessionId: "term", position: 0 });
    await eventually(() => expect(viewer.frames).toHaveLength(3));
    expect(atob(viewer.frames[0]?.data ?? "")).toContain("64 kB of output not shown");
    expect(viewer.frames[1]).toMatchObject({ data: btoa("x".repeat(16_000)), position: 80_000 });
    expect(viewer.frames[2]).toEqual({ type: "terminal.missed", sessionId: "term" });
    cli.socket.close(1000, "done");
  });

  it("gets less in advance while nobody sees it, and the end once somebody does", async () => {
    const cli = await machine();
    const viewer = await watch();
    waiting = 1024 * 1024;
    cli.print("one\n", 40_000);
    await eventually(() => expect(viewer.frames).toHaveLength(1));
    viewer.say({ ...alone, hidden: true });
    cli.print("two\n", 80_000);
    // The CLI is answered all the same.
    await eventually(() => expect(cli.frames.at(-1)).toEqual({ ...alone, position: 80_000 }));
    expect(viewer.frames).toHaveLength(1);
    viewer.say({ ...alone, hidden: false });
    await eventually(() => expect(viewer.frames).toHaveLength(2));
    expect(viewer.frames[1]).toMatchObject({ data: btoa("two\n"), position: 80_000 });
    cli.socket.close(1000, "done");
  });
});
