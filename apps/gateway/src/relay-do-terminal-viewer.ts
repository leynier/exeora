import { encodeMessage, type TerminalOutputMessage } from "@exeora/protocol";
import type { TerminalCallerState } from "./relay-do-callers.js";
import { terminalSession } from "./relay-do-terminal-sessions.js";

/**
 * How terminal output reaches the person watching, within a limit.
 *
 * Every viewer has a bound on the output that may wait for it, and so has the
 * machine for all of them. A viewer at its bound is sent nothing more until it
 * has caught up. It is then told how much it missed and given the end of it,
 * the same end that opening the terminal again would show. The shell and the
 * other viewers never notice.
 */

/** Bytes that may wait for one viewer. */
export const VIEWER_QUEUE_LIMIT = 4 * 1024 * 1024;

/**
 * The same for one that nobody sees. The command does not wait for it, and what
 * waits has to arrive before the end does, once somebody looks again.
 */
export const HIDDEN_QUEUE_LIMIT = 512 * 1024;

/** Bytes that may wait for all the viewers of a machine together. */
export const MACHINE_QUEUE_LIMIT = 16 * 1024 * 1024;

const CATCH_UP_MIN_MS = 1_000;
const CATCH_UP_MAX_MS = 60_000;

/** Output a viewer was not sent because too much was waiting for it already. */
export interface MissedOutput {
  frames: number;
  bytes: number;
  since: number;
  /** Where the last of it ends, for a viewer that says what it has shown. */
  position?: number;
}

/** Said once by each process, since it would be true of every frame. */
let saidMissing = false;

/** What was sent to a socket and has not left yet. */
function queuedBytes(socket: WebSocket): number {
  // Newer than the generated types, and absent from older runtimes. It counts
  // from 0 again after the relay slept.
  const { bufferedAmount } = socket as WebSocket & { bufferedAmount?: number };
  if (bufferedAmount === undefined && !saidMissing) {
    saidMissing = true;
    console.error("terminal output limit is off: the runtime has no WebSocket.bufferedAmount");
  }
  return bufferedAmount ?? 0;
}

/**
 * How much may wait for one viewer now: its own limit, or as much as is left
 * for everybody if that is less, so that there is always some for the next.
 */
function queueLimit(ctx: DurableObjectState, state: TerminalCallerState): number {
  const queued = ctx
    .getWebSockets("terminal")
    .reduce((total, socket) => total + queuedBytes(socket), 0);
  const own = state.hidden ? HIDDEN_QUEUE_LIMIT : VIEWER_QUEUE_LIMIT;
  return Math.min(own, MACHINE_QUEUE_LIMIT - queued);
}

/** Sends output to its viewer, or counts it as missed. Returns the new state. */
export function showOutput(
  ctx: DurableObjectState,
  viewer: WebSocket,
  state: TerminalCallerState,
  message: TerminalOutputMessage,
): TerminalCallerState {
  if (!state.missed) {
    const frame = encodeMessage(message);
    if (queuedBytes(viewer) + frame.length <= queueLimit(ctx, state)) {
      send(viewer, frame);
      return state;
    }
  }
  const { frames, bytes, since } = state.missed ?? { frames: 0, bytes: 0, since: Date.now() };
  return {
    ...state,
    missed: {
      frames: frames + 1,
      bytes: bytes + decodedLength(message.data),
      since,
      ...(message.position === undefined ? {} : { position: message.position }),
    },
  };
}

/** Whether a viewer that missed output has read enough to go on. */
export function hasCaughtUp(
  ctx: DurableObjectState,
  viewer: WebSocket,
  state: TerminalCallerState,
): boolean {
  return queuedBytes(viewer) <= queueLimit(ctx, state) / 2;
}

/** When to look again at a viewer that is behind: less often as time passes. */
export function nextCatchUp(missed: MissedOutput): number {
  const now = Date.now();
  const wait = (now - missed.since) / 4;
  return now + Math.min(Math.max(wait, CATCH_UP_MIN_MS), CATCH_UP_MAX_MS);
}

/** Tells a viewer what it missed and shows the end of it. Returns the new state. */
export async function catchUp(
  ctx: DurableObjectState,
  viewer: WebSocket,
  { missed, ...state }: TerminalCallerState,
): Promise<TerminalCallerState> {
  if (!missed) return state;
  const replay = (await terminalSession(ctx, state.id))?.replay ?? [];
  const end = replay.slice(-missed.frames);
  const kept = end.reduce((total, data) => total + decodedLength(data), 0);
  tellMissed(viewer, state.id, missed.bytes - kept);
  sendReplay(viewer, state.id, end, missed.position);
  // A full screen program does not print again what is missing. The page can ask
  // for it, once it has drawn the end. One from before this does not know it.
  if (missed.bytes > kept) {
    send(viewer, JSON.stringify({ type: "terminal.missed", sessionId: state.id }));
  }
  return state;
}

/** Says on the viewer's screen that some output is not there. */
export function tellMissed(viewer: WebSocket, sessionId: string, bytes: number): void {
  if (bytes <= 0) return;
  const size =
    bytes < 1_000_000 ? `${Math.ceil(bytes / 1000)} kB` : `${(bytes / 1e6).toFixed(1)} MB`;
  // CAN ends an escape sequence the missing output may have left open.
  const text = `\x18\x1b[0m\r\n\x1b[90m[${size} of output not shown: it came faster than this connection could take it]\x1b[0m\r\n`;
  send(viewer, encodeMessage({ type: "terminal.output", sessionId, data: btoa(text) }));
}

/** Kept output, as one frame however many small ones it was printed in. */
export function sendReplay(
  viewer: WebSocket,
  sessionId: string,
  chunks: string[],
  position?: number,
): void {
  if (chunks.length === 0) return;
  const data = Buffer.concat(chunks.map((chunk) => Buffer.from(chunk, "base64"))).toString(
    "base64",
  );
  send(viewer, encodeMessage({ type: "terminal.output", sessionId, data, position }));
}

function decodedLength(base64: string): number {
  return Buffer.byteLength(base64, "base64");
}

function send(viewer: WebSocket, frame: string): void {
  try {
    viewer.send(frame);
  } catch {
    // The browser is gone; the PTY stays until it reconnects or expires.
  }
}
