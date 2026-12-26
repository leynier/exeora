import { runInDurableObject } from "cloudflare:test";
import { HEARTBEAT_REQUEST, HEARTBEAT_RESPONSE } from "@exeora/protocol";
import { beforeEach, describe, expect, it } from "vitest";
import { callRelayTool, callRelayWorkspace, requestRelayApproval } from "./relay-client.js";
import type { DeviceRelay } from "./relay-do.js";
import {
  attachFakeExecutor,
  CAN_PROMPT,
  eventually,
  failureOf,
  freshRelay,
  question,
  relay,
} from "./relay-do-fixtures.js";

/**
 * A machine whose connection died without a close. The relay still lists its
 * socket, and the only sign is that its heartbeats stopped.
 */

beforeEach(freshRelay);

/**
 * Written out, not computed. The largest answer, 1 MB, takes 125 s at 64 kbit/s
 * and holds up a heartbeat that was due up to 30 s after the last one.
 */
const LATE_MS = 160_000;
const GONE_MS = 181_000;

/** A CLI that can be asked, called and shown in the Workspace. */
const CLI = { ...CAN_PROMPT, features: ["source-control-v1"] };

type Executor = Awaited<ReturnType<typeof attachFakeExecutor>>;

/** One heartbeat and its answer, which the runtime gives and takes the time of. */
async function beat({ socket }: Executor) {
  const answered = new Promise<void>((resolve) => {
    socket.addEventListener("message", (event: MessageEvent) => {
      if (String(event.data) === HEARTBEAT_RESPONSE) resolve();
    });
  });
  socket.send(HEARTBEAT_REQUEST);
  await answered;
}

/** Lets this much time pass for the relay, without a heartbeat. */
async function quietFor(ms: number) {
  await runInDurableObject(relay(), (_instance: DeviceRelay, state) => {
    const until = Date.now();
    const answered = state.getWebSocketAutoResponseTimestamp.bind(state);
    // The relay's own note of that time moves with it.
    for (const socket of state.getWebSockets("executor")) {
      const kept = socket.deserializeAttachment();
      if (!kept?.sent?.sinceAnswerAt) continue;
      const sinceAnswerAt = kept.sent.sinceAnswerAt - ms;
      socket.serializeAttachment({ ...kept, sent: { ...kept.sent, sinceAnswerAt } });
    }
    state.getWebSocketAutoResponseTimestamp = (socket) => {
      const at = answered(socket);
      return at && at.getTime() <= until ? new Date(at.getTime() - ms) : at;
    };
  });
}

const read = () =>
  callRelayTool(relay(), {
    requestId: "req_1",
    projectId: "prj_test",
    tool: "read_file",
    args: { path: "readme.md" },
  });
const status = () =>
  callRelayWorkspace(relay(), {
    requestId: "req_2",
    projectId: "prj_test",
    action: { action: "status" },
  });

describe("a machine that stopped answering", () => {
  it("fails a call at once and sends the machine nothing", async () => {
    const executor = await attachFakeExecutor({ capabilities: CLI, silent: true });
    await beat(executor);
    await quietFor(GONE_MS);

    for (const call of [read, status]) {
      const error = await failureOf(call);
      expect(error).toMatchObject({ code: "LOCAL_EXECUTOR_OFFLINE" });
      expect(String(error)).toContain("stopped answering");
      // An AI client reads this, and would otherwise ask again and again.
      expect(String(error)).toContain("Trying again will not help until it is back.");
    }

    // A round trip through the same socket: anything sent before it has arrived.
    await beat(executor);
    expect([executor.seen, executor.workspaceSeen]).toEqual([[], []]);
  });

  it("gets no terminal, until it is back", async () => {
    const cli = { ...CLI, features: [...CLI.features, "terminal-v1"] };
    const ticket = () =>
      relay().createTerminalTicket("prj_test", undefined, undefined, "https://exeora.dev");
    const executor = await attachFakeExecutor({ capabilities: cli });
    await beat(executor);
    expect(await ticket()).toEqual(expect.any(String));

    await quietFor(GONE_MS);
    expect(await ticket()).toBeNull();

    await beat(executor);
    expect(await ticket()).toEqual(expect.any(String));
  });

  it("still has its question shown, and is called if it is back when that is answered", async () => {
    await beat(await attachFakeExecutor({ capabilities: CLI }));
    await quietFor(GONE_MS);

    const outcome = requestRelayApproval(relay(), question);
    await eventually(async () => expect(await relay().listApprovals()).toHaveLength(1));
    const back = await attachFakeExecutor({ capabilities: CLI });
    await back.ack;
    expect(await relay().answerApproval(question.id, true)).toBe(true);

    expect(await outcome).toBe("approved");
    await expect(read()).resolves.toEqual({ echoed: { path: "readme.md" } });
  });

  it("is called again as soon as a heartbeat is answered", async () => {
    const executor = await attachFakeExecutor();
    await beat(executor);
    await quietFor(GONE_MS);
    await failureOf(read);

    await beat(executor);
    await expect(read()).resolves.toEqual({ echoed: { path: "readme.md" } });
  });

  it("is called again as soon as it reconnects", async () => {
    await beat(await attachFakeExecutor());
    await quietFor(GONE_MS);
    await failureOf(read);

    const back = await attachFakeExecutor();
    await back.ack;
    await expect(read()).resolves.toEqual({ echoed: { path: "readme.md" } });
  });
});

describe("a machine that may still be there", () => {
  it("is called while its heartbeats are only late", async () => {
    const executor = await attachFakeExecutor({ capabilities: CLI });
    await beat(executor);
    await quietFor(LATE_MS);

    await expect(read()).resolves.toEqual({ echoed: { path: "readme.md" } });
    await expect(status()).resolves.toMatchObject({ kind: "status" });
  });

  /** Starts a call that writes this many bytes, and is never answered. */
  const writing = (id: string, bytes: number, signal: AbortSignal) =>
    failureOf(() =>
      callRelayTool(relay(), {
        requestId: `req_${id}`,
        projectId: "prj_test",
        tool: "write_file",
        args: { path: "large.txt", content: "é".repeat(bytes / 2) },
        signal,
      }),
    );

  it.each([false, true])(
    "is called while large files may still be on their way to it, a heartbeat after them: %s",
    async (heartbeatAfter) => {
      const executor = await attachFakeExecutor({ silent: true });
      const stop = new AbortController();
      const calls: Promise<unknown>[] = [];
      const write = async (bytes: number) => {
        const before = executor.seen.length;
        calls.push(writing(`write_${before}`, bytes, stop.signal));
        await eventually(() => expect(executor.seen).toHaveLength(before + 1));
      };
      await beat(executor);
      // At 128 kbit/s these three keep a heartbeat waiting for 206 s, measured.
      // At 64 kbit/s, the slowest link, their 5.7 MB take 713 s.
      for (let file = 0; file < 3; file += 1) await write(1_900_000);
      // The runtime can take one more heartbeat before the files have left.
      if (heartbeatAfter) {
        await beat(executor);
        await write(2);
      }

      await quietFor(880_000);
      await write(2);
      await quietFor(20_000);
      expect(await failureOf(read)).toMatchObject({ code: "LOCAL_EXECUTOR_OFFLINE" });

      stop.abort();
      await Promise.all(calls);
    },
  );

  it("gets no extra time for files that have left, nor for small calls", async () => {
    const executor = await attachFakeExecutor({ silent: true });
    const stop = new AbortController();
    const calls: Promise<unknown>[] = [];
    const write = async (bytes: number) => {
      const before = executor.seen.length;
      calls.push(writing(`write_${before}`, bytes, stop.signal));
      await eventually(() => expect(executor.seen).toHaveLength(before + 1));
    };
    await write(1_900_000);
    for (let round = 0; round < 2; round += 1) {
      await beat(executor);
      await write(2);
    }

    // Somebody who keeps trying does not start the clock again.
    for (let round = 0; round < 3; round += 1) {
      await quietFor(55_000);
      await write(2);
    }
    await quietFor(20_000);
    expect(await failureOf(read)).toMatchObject({ code: "LOCAL_EXECUTOR_OFFLINE" });

    stop.abort();
    await Promise.all(calls);
  });

  it("is called when it never sent one", async () => {
    await attachFakeExecutor();
    await quietFor(GONE_MS);

    await expect(read()).resolves.toEqual({ echoed: { path: "readme.md" } });
  });

  it("is called when it is a cloud machine that slept", async () => {
    await relay().configureCloud({
      url: "https://exeora-test-org.sprites.app",
      spriteName: "exeora-test",
    });
    await runInDurableObject(relay(), (instance: DeviceRelay) => {
      (instance as unknown as { fetcher: typeof fetch }).fetcher = async () =>
        new Response("{}", { status: 200 });
    });
    const executor = await attachFakeExecutor();
    await beat(executor);
    await quietFor(60 * 60_000);

    await expect(read()).resolves.toEqual({ echoed: { path: "readme.md" } });
  });
});
