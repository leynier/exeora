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

/** Moves every heartbeat answered so far, and only those, this far back. */
async function quietFor(ms: number) {
  await runInDurableObject(relay(), (_instance: DeviceRelay, state) => {
    const until = Date.now();
    const answered = state.getWebSocketAutoResponseTimestamp.bind(state);
    state.getWebSocketAutoResponseTimestamp = (socket) => {
      const at = answered(socket);
      return at && at.getTime() <= until ? new Date(until - ms) : at;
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
    }

    // A round trip through the same socket: anything sent before it has arrived.
    await beat(executor);
    expect([executor.seen, executor.workspaceSeen]).toEqual([[], []]);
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
