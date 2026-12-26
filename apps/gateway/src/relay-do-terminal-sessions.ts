import { encodeMessage } from "@exeora/protocol";
import { touchDevice } from "./presence.js";
import {
  attachmentOf,
  callerTag,
  executorSocket,
  failCallers,
  failTerminalViewers,
  type TerminalCallerState,
} from "./relay-do-callers.js";
import { nextCatchUp } from "./relay-do-terminal-viewer.js";

export const TERMINAL_IDLE_MS = 30 * 60_000;
export const TERMINAL_MAX_DURATION_MS = 8 * 60 * 60_000;
export const TERMINAL_TICKET_MS = 30_000;
export const TERMINAL_TICKET_PREFIX = "terminal-ticket:";
export const TERMINAL_SESSION_PREFIX = "terminal-session:";

const MAX_REPLAY_BYTES = 32 * 1024;
// Below the roughly ten idle seconds after which a hibernatable object leaves
// memory, so the trailing flush alarm fires before buffered output could go.
const OUTPUT_SAVE_MS = 5_000;
// How often the relay answers for output that nobody watches, in the CLI's
// count: well within what the CLI sends before it waits.
const ANSWER_STEP = 32 * 1024;

export type StoredTerminalSession = {
  sessionId: string;
  projectId: string;
  workspaceId?: string;
  workspaceSlug?: string;
  targetKey: string;
  startedAt: number;
  lastActivityAt: number;
  replay: string[];
  replayBytes: number;
};

export type ListedTerminal = {
  sessionId: string;
  projectId: string;
  workspaceId?: string;
  workspaceSlug?: string;
  startedAt: number;
};

type WriteOptions = { allowUnconfirmed?: boolean };
// The object sends nothing while a write waits to be confirmed, and what a
// person types must not wait for that. A crash in between loses no more than
// it does of the output that is still in memory.
const WHILE_PRINTING: WriteOptions = { allowUnconfirmed: true };

type OutputBuffers = {
  lastSave: Map<string, number>;
  /** Up to where the relay answered for output that nobody watches. */
  answered: Map<string, number>;
  /** Sessions with output not stored yet, written at most once per window. */
  unsaved: Map<string, StoredTerminalSession>;
};

// One set per object: what it buffers goes only to its own storage.
const buffersByObject = new WeakMap<DurableObjectState, OutputBuffers>();

function outputBuffers(ctx: DurableObjectState): OutputBuffers {
  let buffers = buffersByObject.get(ctx);
  if (!buffers) {
    buffers = { lastSave: new Map(), answered: new Map(), unsaved: new Map() };
    buffersByObject.set(ctx, buffers);
  }
  return buffers;
}

export function terminalTargetKey(projectId: string, workspaceId: string | undefined): string {
  return `${projectId}:${workspaceId ?? "main"}`;
}

export async function listStoredTerminals(
  ctx: DurableObjectState,
): Promise<StoredTerminalSession[]> {
  const rows = await ctx.storage.list<StoredTerminalSession>({
    prefix: TERMINAL_SESSION_PREFIX,
  });
  return [...rows.values()];
}

export async function listTerminalSummaries(ctx: DurableObjectState): Promise<ListedTerminal[]> {
  return (await listStoredTerminals(ctx)).map((session) => ({
    sessionId: session.sessionId,
    projectId: session.projectId,
    ...(session.workspaceId ? { workspaceId: session.workspaceId } : {}),
    ...(session.workspaceSlug ? { workspaceSlug: session.workspaceSlug } : {}),
    startedAt: session.startedAt,
  }));
}

export async function storedTerminalByTarget(
  ctx: DurableObjectState,
  targetKey: string,
): Promise<StoredTerminalSession | undefined> {
  return ctx.storage.get<StoredTerminalSession>(`${TERMINAL_SESSION_PREFIX}${targetKey}`);
}

export async function storedTerminalById(
  ctx: DurableObjectState,
  sessionId: string,
): Promise<StoredTerminalSession | undefined> {
  return (await listStoredTerminals(ctx)).find((session) => session.sessionId === sessionId);
}

export async function putStoredTerminal(
  ctx: DurableObjectState,
  session: StoredTerminalSession,
  options: WriteOptions = {},
): Promise<void> {
  await ctx.storage.put(`${TERMINAL_SESSION_PREFIX}${session.targetKey}`, session, options);
}

export async function forgetStoredTerminal(
  ctx: DurableObjectState,
  sessionId: string,
): Promise<void> {
  const buffers = outputBuffers(ctx);
  buffers.lastSave.delete(sessionId);
  buffers.answered.delete(sessionId);
  buffers.unsaved.delete(sessionId);
  const session = await storedTerminalById(ctx, sessionId);
  if (session) await ctx.storage.delete(`${TERMINAL_SESSION_PREFIX}${session.targetKey}`);
}

export async function forgetAllStoredTerminals(ctx: DurableObjectState): Promise<void> {
  buffersByObject.delete(ctx);
  const rows = await ctx.storage.list({ prefix: TERMINAL_SESSION_PREFIX });
  const keys = [...rows.keys()];
  if (keys.length > 0) await ctx.storage.delete(keys);
}

function appendReplay(buffer: { replay: string[]; replayBytes: number }, chunk: string): void {
  buffer.replay.push(chunk);
  buffer.replayBytes += chunk.length;
  while (buffer.replayBytes > MAX_REPLAY_BYTES && buffer.replay.length > 1) {
    const removed = buffer.replay.shift();
    if (removed) buffer.replayBytes -= removed.length;
  }
}

export function sendExecutorTerminalClose(ctx: DurableObjectState, sessionId: string): void {
  try {
    executorSocket(ctx)?.send(encodeMessage({ type: "terminal.close", sessionId }));
  } catch {
    // Executor is already gone.
  }
}

/** Says that a viewer that paced its shell is gone, unless another took over. */
function sayViewerLeft(ctx: DurableObjectState, gone: WebSocket, sessionId: string): void {
  const watched = ctx.getWebSockets(callerTag("terminal", sessionId)).some((socket) => {
    const state = attachmentOf(socket);
    return socket !== gone && state?.role === "terminal" && !state.settled;
  });
  if (watched) return;
  // A new shell of the same session counts from the beginning again.
  outputBuffers(ctx).answered.delete(sessionId);
  sendExecutorTerminalShown(ctx, sessionId);
}

export function sendExecutorTerminalShown(
  ctx: DurableObjectState,
  sessionId: string,
  position?: number,
): void {
  try {
    executorSocket(ctx)?.send(encodeMessage({ type: "terminal.shown", sessionId, position }));
  } catch {
    // Executor is already gone.
  }
}

/** Keeps a shell that nobody watches to the pace at which the relay takes it in. */
export function answerForNobody(
  ctx: DurableObjectState,
  sessionId: string,
  position: number | undefined,
): void {
  if (position === undefined) return;
  const { answered } = outputBuffers(ctx);
  if (position - (answered.get(sessionId) ?? 0) < ANSWER_STEP) return;
  answered.set(sessionId, position);
  sendExecutorTerminalShown(ctx, sessionId, position);
}

export async function destroyTerminalSession(
  ctx: DurableObjectState,
  sessionId: string,
): Promise<void> {
  sendExecutorTerminalClose(ctx, sessionId);
  await forgetStoredTerminal(ctx, sessionId);
}

export function liveTerminalForTarget(
  ctx: DurableObjectState,
  targetKey: string,
): WebSocket | undefined {
  return ctx.getWebSockets("terminal").find((socket) => {
    const state = attachmentOf(socket);
    return state?.role === "terminal" && !state.settled && state.targetKey === targetKey;
  });
}

export function liveTerminalForSession(
  ctx: DurableObjectState,
  sessionId: string,
): WebSocket | undefined {
  return ctx.getWebSockets("terminal").find((socket) => {
    const state = attachmentOf(socket);
    return state?.role === "terminal" && !state.settled && state.id === sessionId;
  });
}

export async function persistDetachedTerminal(
  ctx: DurableObjectState,
  socket: WebSocket,
  state: TerminalCallerState,
): Promise<void> {
  if (state.flow) sayViewerLeft(ctx, socket, state.id);
  const stored = (await terminalSession(ctx, state.id)) ?? {
    sessionId: state.id,
    projectId: state.projectId,
    ...(state.workspaceId ? { workspaceId: state.workspaceId } : {}),
    ...(state.workspaceSlug ? { workspaceSlug: state.workspaceSlug } : {}),
    targetKey: state.targetKey,
    startedAt: state.startedAt,
    lastActivityAt: state.lastActivityAt,
    replay: [],
    replayBytes: 0,
  };
  stored.lastActivityAt = Math.max(stored.lastActivityAt, state.lastActivityAt);
  outputBuffers(ctx).unsaved.delete(state.id);
  await putStoredTerminal(ctx, stored);
  await scheduleWorkspaceAlarm(ctx);
}

/** A session with everything it printed so far, stored or not. */
export async function terminalSession(
  ctx: DurableObjectState,
  sessionId: string,
): Promise<StoredTerminalSession | undefined> {
  return outputBuffers(ctx).unsaved.get(sessionId) ?? (await storedTerminalById(ctx, sessionId));
}

/**
 * Keeps what a terminal printed for whoever opens it next, watched or not.
 * Most output only goes to memory. Nothing is returned to wait for then, so
 * that a busy shell does not keep an event of the object open per chunk.
 */
export function recordTerminalOutput(
  ctx: DurableObjectState,
  sessionId: string,
  chunk: string,
): Promise<void> | undefined {
  const { lastSave, unsaved } = outputBuffers(ctx);
  const session = unsaved.get(sessionId);
  const now = Date.now();
  if (!session || now - (lastSave.get(sessionId) ?? 0) >= OUTPUT_SAVE_MS) {
    return saveTerminalOutput(ctx, sessionId, chunk);
  }
  appendReplay(session, chunk);
  session.lastActivityAt = now;
  return undefined;
}

async function saveTerminalOutput(
  ctx: DurableObjectState,
  sessionId: string,
  chunk: string,
): Promise<void> {
  const { lastSave, unsaved } = outputBuffers(ctx);
  const session = await terminalSession(ctx, sessionId);
  if (!session) return;
  const now = Date.now();
  appendReplay(session, chunk);
  session.lastActivityAt = now;
  const queued = unsaved.has(sessionId);
  unsaved.set(sessionId, session);
  // A busy shell (a build, `tail -f`) would otherwise write storage on every
  // chunk. Anything newer than the last write lives in memory until the window
  // ends, a reattach reads the row, or the trailing alarm flushes it.
  const previous = lastSave.get(sessionId) ?? 0;
  if (now - previous >= OUTPUT_SAVE_MS) {
    await flushTerminalOutput(ctx, sessionId, WHILE_PRINTING);
    await scheduleWorkspaceAlarm(ctx, WHILE_PRINTING);
    return;
  }
  if (queued) return;
  // Nothing else wakes the object once output stops, and hibernation would
  // drop the buffer, so the end of the window is an alarm.
  const due = previous + OUTPUT_SAVE_MS;
  const alarm = await ctx.storage.getAlarm();
  if (alarm === null || alarm > due) await ctx.storage.setAlarm(due, WHILE_PRINTING);
}

export async function flushAllTerminalOutput(ctx: DurableObjectState): Promise<void> {
  for (const sessionId of [...outputBuffers(ctx).unsaved.keys()]) {
    await flushTerminalOutput(ctx, sessionId);
  }
}

export async function flushTerminalOutput(
  ctx: DurableObjectState,
  sessionId: string,
  options: WriteOptions = {},
): Promise<void> {
  const { lastSave, unsaved } = outputBuffers(ctx);
  const session = unsaved.get(sessionId);
  if (!session) return;
  unsaved.delete(sessionId);
  lastSave.set(sessionId, Date.now());
  await putStoredTerminal(ctx, session, options);
}

/**
 * The later of the stored and the attached socket's activity. While a browser
 * is attached, typing and output only touch the socket attachment, so the row
 * alone would expire a terminal that is in active use.
 */
export function lastTerminalActivity(
  ctx: DurableObjectState,
  session: StoredTerminalSession,
): number {
  const socket = liveTerminalForSession(ctx, session.sessionId);
  const state = socket ? attachmentOf(socket) : null;
  return state?.role === "terminal"
    ? Math.max(session.lastActivityAt, state.lastActivityAt)
    : session.lastActivityAt;
}

export async function scheduleWorkspaceAlarm(
  ctx: DurableObjectState,
  options: WriteOptions = {},
): Promise<void> {
  const deadlines = ctx
    .getWebSockets("terminal")
    .map(attachmentOf)
    .filter((state): state is TerminalCallerState => state?.role === "terminal" && !state.settled)
    .flatMap((state) => [
      state.lastActivityAt + TERMINAL_IDLE_MS,
      state.startedAt + TERMINAL_MAX_DURATION_MS,
      ...(state.missed ? [nextCatchUp(state.missed)] : []),
    ]);
  for (const session of await listStoredTerminals(ctx)) {
    deadlines.push(
      lastTerminalActivity(ctx, session) + TERMINAL_IDLE_MS,
      session.startedAt + TERMINAL_MAX_DURATION_MS,
    );
  }
  const { lastSave, unsaved } = outputBuffers(ctx);
  for (const sessionId of unsaved.keys()) {
    deadlines.push((lastSave.get(sessionId) ?? 0) + OUTPUT_SAVE_MS);
  }
  const tickets = await ctx.storage.list<{ expiresAt: number }>({
    prefix: TERMINAL_TICKET_PREFIX,
  });
  deadlines.push(...[...tickets.values()].map((ticket) => ticket.expiresAt));
  if (deadlines.length === 0) {
    await ctx.storage.deleteAlarm();
    return;
  }
  await ctx.storage.setAlarm(Math.max(Date.now() + 1_000, Math.min(...deadlines)), options);
}

/**
 * PTYs die with the executor process; dashboard viewers must detach with them.
 *
 * A replaced executor is the exception: the replacement's `hello` already reset
 * every terminal, and anything opened since belongs to the new process.
 */
export async function dropExecutor(
  ctx: DurableObjectState,
  env: Pick<Env, "DB">,
  deviceId: string,
  replaced: boolean,
  reason: string,
): Promise<void> {
  await touchDevice(env, deviceId, { force: true, connected: replaced });
  if (replaced) return;
  failTerminalViewers(ctx, reason);
  await forgetAllStoredTerminals(ctx);
  // Only what was sent down this socket is lost with it. A caller not yet
  // dispatched is waiting on a wake, whose reconnect is what closed this
  // socket, and it belongs to the socket about to say hello.
  failCallers(ctx, reason, { dispatchedOnly: true });
}

/**
 * A new executor never owns an earlier connection's PTYs: every CLI kills its
 * shells when its socket drops. Rows that outlived a close this object never
 * saw (a deploy, an eviction) would otherwise list and reattach dead sessions.
 */
export async function resetExecutorTerminals(ctx: DurableObjectState): Promise<void> {
  failTerminalViewers(ctx, "The machine reconnected, so its terminals were closed.");
  await forgetAllStoredTerminals(ctx);
  await scheduleWorkspaceAlarm(ctx);
}
