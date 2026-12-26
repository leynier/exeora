import { evictDurableObject, runDurableObjectAlarm } from "cloudflare:test";
import { BASELINE_CAPABILITIES, encodeMessage, TERMINAL_FLOW_FEATURE } from "@exeora/protocol";
import { afterEach, beforeEach, expect, it } from "vitest";
import { attachFakeExecutor, eventually, freshRelay, relay } from "./relay-do-fixtures.js";
import { VIEWER_QUEUE_LIMIT } from "./relay-do-terminal-viewer.js";

/**
 * Several terminals of one machine, in random situations: viewers that fall
 * behind and catch up, windows that take a terminal over, pages that reload,
 * a relay that sleeps. Every line a shell prints is numbered, so a screen shows
 * by itself whether anything is missing, repeated or out of order.
 */

const native = Object.getOwnPropertyDescriptor(WebSocket.prototype, "bufferedAmount");
/** What waits for the viewer of each terminal, by session. */
const waiting = new Map<string, number>();

beforeEach(() => {
  freshRelay();
  waiting.clear();
  Object.defineProperty(WebSocket.prototype, "bufferedAmount", {
    configurable: true,
    get(this: WebSocket) {
      return waiting.get((this.deserializeAttachment() as { id: string }).id) ?? 0;
    },
  });
});

afterEach(() => {
  if (native) Object.defineProperty(WebSocket.prototype, "bufferedAmount", native);
  else Reflect.deleteProperty(WebSocket.prototype, "bufferedAmount");
});

/** Mulberry32: the same play on every run. */
function random(seed: number) {
  let state = seed;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** Lines of many lengths, from a prompt to a page of a log. */
const line = (n: number) => `<${String(n).padStart(6, "0")}${"x".repeat((n * 7919) % 1_500)}>\n`;

const GAP =
  /\p{Cc}{2}\[0m\r\n\p{Cc}\[90m\[([\d.]+ [kM]B) of output not shown[^\]]*\]\p{Cc}\[0m\r\n/uy;
const LINE = /<(\d{6})x*>\n/y;

/** As the viewer is told it: the bytes of the lines from one to another. */
function sizeOf(from: number, to: number): string {
  let bytes = 0;
  for (let n = from; n < to; n += 1) bytes += line(n).length;
  return bytes < 1_000_000 ? `${Math.ceil(bytes / 1000)} kB` : `${(bytes / 1e6).toFixed(1)} MB`;
}

/** Reads a screen from top to bottom, and says which line it ends with. */
function readScreen(screen: string, label: string): { last: number; gaps: number } {
  let at = 0;
  let last: number | undefined;
  let gap: string | undefined;
  let gaps = 0;
  while (at < screen.length) {
    GAP.lastIndex = at;
    LINE.lastIndex = at;
    const told = GAP.exec(screen);
    const printed = told ? null : LINE.exec(screen);
    if (told) {
      expect(gap, `${label}: two notices in a row`).toBeUndefined();
      gap = told[1];
      gaps += 1;
      at = GAP.lastIndex;
      continue;
    }
    if (!printed)
      throw new Error(`${label}: unexpected ${JSON.stringify(screen.slice(at, at + 80))}`);
    const n = Number(printed[1]);
    expect(printed[0]).toBe(line(n));
    if (gap !== undefined) expect(gap, `${label}: before ${n}`).toBe(sizeOf((last ?? -1) + 1, n));
    else if (last !== undefined) expect(n, label).toBe(last + 1);
    gap = undefined;
    last = n;
    at = LINE.lastIndex;
  }
  expect(gap, `${label}: a notice with nothing after it`).toBeUndefined();
  return { last: last ?? -1, gaps };
}

interface Frame {
  type: string;
  data?: string;
  position?: number;
}

async function watch(id: string, paced: boolean) {
  const query = `id=${id}&projectId=prj_test&workspaceId=${id}&workspaceSlug=${id}&cols=80&rows=24${paced ? "&flow=1" : ""}`;
  const response = await relay().fetch(
    new Request(`https://relay/caller/terminal?${query}`, { headers: { Upgrade: "websocket" } }),
  );
  const socket = response.webSocket;
  if (!socket) throw new Error("terminal socket was not returned");
  const frames: string[] = [];
  socket.accept();
  socket.addEventListener("message", (event: MessageEvent) => {
    frames.push(String(event.data));
  });
  const parsed = () => frames.map((raw) => JSON.parse(raw) as Frame);
  const screen = () =>
    parsed()
      .filter((frame) => frame.type === "terminal.output")
      .map((frame) => atob(frame.data ?? ""))
      .join("");
  return { socket, frames, parsed, screen };
}

const STEPS = 60;

it.each([2, 3, 5, 7])(
  "every screen is complete or says what it lacks, seed %i",
  async (seed) => {
    // Half of the plays with viewers that say how far they have shown.
    const paced = seed > 3;
    const next = random(seed);
    const pick = <T>(from: readonly T[]) => from[Math.floor(next() * from.length)] as T;
    const cli = await attachFakeExecutor({
      capabilities: {
        ...BASELINE_CAPABILITIES,
        features: ["terminal-v1", TERMINAL_FLOW_FEATURE],
        workspaceRouting: true,
      },
    });
    await cli.ack;
    const sentTo = new Map<string, number>();
    const send = (sessionId: string, text: string) => {
      const data = btoa(text);
      const position = paced ? (sentTo.get(sessionId) ?? 0) + data.length : undefined;
      if (position !== undefined) sentTo.set(sessionId, position);
      const frame = encodeMessage({ type: "terminal.output", sessionId, data, position });
      cli.socket.send(frame);
      return frame;
    };

    // The last one always keeps up: nothing about the others may show in it.
    const ids = ["one", "two", "quick"];
    const terminals = await Promise.all(
      ids.map(async (id) => ({
        id,
        printed: 0,
        viewer: await watch(id, paced),
        sent: [] as string[],
      })),
    );
    const marker = await watch("marker", false);
    let marks = 0;
    /** Waits until the relay has handled everything the machine sent. */
    const handled = async () => {
      send("marker", ".");
      marks += 1;
      await eventually(() => expect(marker.screen()).toHaveLength(marks));
    };

    let gaps = 0;
    for (let step = 0; step < STEPS; step += 1) {
      const terminal = pick(terminals);
      const slow = terminal.id !== "quick";
      const roll = next();
      if (roll < 0.55) {
        for (let left = pick([1, 3, 25, 25]); left > 0; left -= 1) {
          let text = "";
          for (let lines = pick([1, 1, 2, 8]); lines > 0; lines -= 1) {
            text += line(terminal.printed);
            terminal.printed += 1;
          }
          terminal.sent.push(send(terminal.id, text));
        }
      } else if (roll < 0.8) {
        await handled();
        if (slow) waiting.set(terminal.id, pick([0, VIEWER_QUEUE_LIMIT, VIEWER_QUEUE_LIMIT]));
      } else if (roll < 0.88) {
        await handled();
        await runDurableObjectAlarm(relay());
      } else if (roll < 0.94) {
        await handled();
        await runDurableObjectAlarm(relay());
        await evictDurableObject(relay());
      } else if (slow) {
        await handled();
        // Another window, or the same page once more.
        const before = readScreen(terminal.viewer.screen(), `${terminal.id} at ${step}`);
        gaps += before.gaps;
        waiting.set(terminal.id, 0);
        if (next() < 0.5) terminal.viewer.socket.close(1000, "reload");
        terminal.viewer = await watch(terminal.id, paced);
      }
    }

    // All of them catch up. One that ended meanwhile shows its end first.
    await handled();
    const [leaving] = terminals;
    if (!leaving) throw new Error("no terminal");
    send(leaving.id, line(leaving.printed));
    leaving.printed += 1;
    cli.socket.send(encodeMessage({ type: "terminal.exit", sessionId: leaving.id, exitCode: 0 }));
    await eventually(() => expect(leaving.viewer.parsed().at(-1)?.type).toBe("terminal.exit"));
    waiting.clear();
    await runDurableObjectAlarm(relay());

    for (const { id, printed, viewer, sent } of terminals) {
      if (printed === 0) continue;
      await eventually(() => expect(readScreen(viewer.screen(), id).last).toBe(printed - 1));
      // Without the last position a viewer could never answer for the end.
      const positions = viewer.parsed().flatMap(({ position }) => position ?? []);
      if (paced) expect(positions.at(-1)).toBe(sentTo.get(id));
      if (id === "quick") expect(viewer.frames).toEqual(sent);
      else gaps += readScreen(viewer.screen(), id).gaps;
    }
    // A play in which nobody ever missed anything would prove little.
    expect(gaps).toBeGreaterThan(0);
    cli.socket.close(1000, "done");
  },
  60_000,
);
