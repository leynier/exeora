import type { ExecutorCapabilities } from "@exeora/protocol";
import { encodeMessage, HEARTBEAT_TIMEOUT_MS } from "@exeora/protocol";
import { type LoggedCall, type LogsSocketState, logEnd } from "./relay-do-logs.js";
import { type MissedOutput, tellMissed } from "./relay-do-terminal-viewer.js";
import type { CallerResponse } from "./relay-internal.js";

/**
 * What the relay's sockets are, and the bookkeeping over them.
 *
 * A Durable Object cannot be split into two classes, but this half of it never
 * needed to be a class at all: every function here reads or writes socket
 * attachments and tags through `ctx`, and none of them touches D1, the
 * environment or any field of the object. Taking `ctx` as an argument says that
 * outright and leaves `relay-do.ts` holding the parts that are genuinely about
 * the connection's life cycle.
 *
 * The state itself lives in `serializeAttachment` rather than in memory, which
 * is what lets a machine sit connected all day without pinning the object: a
 * hibernated relay wakes with everything it needs written on the sockets.
 */

/** How a request to confirm a call ended. */
export type ApprovalOutcome = "approved" | "declined" | "unanswered";

/** A pending approval as the dashboard needs to show it. */
export interface ApprovalView {
  id: string;
  deviceId: string;
  projectId: string;
  workspaceId?: string;
  workspaceSlug?: string;
  /** The tool being confirmed; a proxied MCP tool names itself `mcp__...`. */
  tool: string;
  prompt: string;
  clientName?: string;
  requestedAt: number;
  expiresAt: number;
}

export interface ExecutorSocketState {
  role: "executor";
  deviceId: string;
  /** True only for the executor whose validated hello most recently arrived. */
  active?: boolean;
  /** Absent for an executor that predates the field; read as the baseline. */
  capabilities?: ExecutorCapabilities;
  /** What was sent to it since a heartbeat was answered, and before that one. */
  sent?: { sinceAnswerAt: number; bytes: number; bytesBefore: number };
}

export interface ToolCallerState {
  role: "tool" | "workspace";
  id: string;
  settled: boolean;
  issuedAt?: number;
  /** Set once the call went down to the machine, for the Logs view's end line. */
  log?: LoggedCall;
}

export interface TerminalCallerState {
  role: "terminal";
  id: string;
  projectId: string;
  workspaceId?: string;
  workspaceSlug?: string;
  targetKey: string;
  settled: boolean;
  startedAt: number;
  lastActivityAt: number;
  /** The viewer says what it has shown, and the CLI waits for it. */
  flow?: boolean;
  /** Nobody sees the viewer, so the relay answers the CLI in its place. */
  hidden?: boolean;
  /** Where the last output ended that came from the CLI. */
  position?: number;
  /** What the relay last answered for a hidden viewer. */
  answered?: number;
  /** Set while the viewer is too far behind to be sent more output. */
  missed?: MissedOutput;
}

export interface ApprovalCallerState {
  role: "approval";
  id: string;
  settled: boolean;
  view?: ApprovalView;
}

export type SocketState =
  | ExecutorSocketState
  | ToolCallerState
  | ApprovalCallerState
  | TerminalCallerState
  | LogsSocketState;

export function attachmentOf(socket: WebSocket): SocketState | null {
  const attachment = socket.deserializeAttachment();
  return attachment ? (attachment as SocketState) : null;
}

export function callerTag(
  role: "tool" | "workspace" | "approval" | "terminal",
  id: string,
): string {
  return `${role}:${id}`;
}

export function relayError(
  code: "TOOL_TIMEOUT" | "WORKSPACE_UNAVAILABLE",
  message: string,
): CallerResponse {
  return { type: "error", error: { code, message } };
}

export function offline(message: string): CallerResponse {
  return { type: "error", error: { code: "LOCAL_EXECUTOR_OFFLINE", message } };
}

/** A cloud machine that did not come up in time: the one offline that is worth retrying. */
export function waking(message: string): CallerResponse {
  return { type: "error", error: { code: "EXECUTOR_WAKING", message } };
}

export function executorSocket(ctx: DurableObjectState): WebSocket | undefined {
  const sockets = ctx.getWebSockets("executor");
  return (
    sockets.find((socket) => {
      const state = attachmentOf(socket);
      return state?.role === "executor" && state.active === true;
    }) ??
    sockets.find((socket) => {
      const state = attachmentOf(socket);
      return state?.role === "executor" && state.active !== false;
    })
  );
}

/**
 * When a heartbeat was last answered this long ago, the CLI is not there: it
 * drops a connection whose answers stop for the timeout. Twice that, because on
 * a slow uplink a heartbeat waits behind the answer being sent, and the largest
 * one takes two minutes at 64 kbit/s.
 */
const EXECUTOR_SILENT_MS = 2 * HEARTBEAT_TIMEOUT_MS;

/** 64 kbit/s, the slowest link a machine is expected to work on. */
const SLOWEST_BYTES_PER_MS = 8;

/** When the machine's last heartbeat was answered, which the runtime does and keeps. */
const answeredAt = (ctx: DurableObjectState, executor: WebSocket) =>
  ctx.getWebSocketAutoResponseTimestamp(executor)?.getTime() ?? 0;

/**
 * Sends the machine a frame that can be large, and notes its size, on the
 * socket, where it outlives a hibernated relay. See `silentExecutor`.
 */
export function sendToExecutor(
  ctx: DurableObjectState,
  executor: WebSocket,
  message: Parameters<typeof encodeMessage>[0],
): void {
  const frame = encodeMessage(message);
  const state = attachmentOf(executor);
  // Noted first: a failure here must not pass for a frame that was not sent.
  if (state?.role === "executor") {
    const { sent } = state;
    const sinceAnswerAt = answeredAt(ctx, executor);
    const same = sent?.sinceAnswerAt === sinceAnswerAt;
    executor.serializeAttachment({
      ...state,
      sent: {
        sinceAnswerAt,
        bytes: (same ? sent.bytes : 0) + new TextEncoder().encode(frame).byteLength,
        bytesBefore: (same ? sent.bytesBefore : sent?.bytes) ?? 0,
      },
    } satisfies ExecutorSocketState);
  }
  executor.send(frame);
}

/**
 * The most that can still have been on its way to the machine when its last
 * heartbeat was answered, or was sent after it. The runtime reads a heartbeat
 * only when the answer to the one before has left, and that waits behind what
 * was sent earlier: so all from before the last two answers has left.
 */
function bytesOnTheWay(sent: ExecutorSocketState["sent"], answered: number): number {
  if (!sent) return 0;
  return sent.sinceAnswerAt === answered ? sent.bytes + sent.bytesBefore : sent.bytes;
}

/**
 * What to tell a caller of a machine whose connection died without a close, as
 * when it loses its network, or null when there is no sign of that. A frame
 * sent to it would be answered by nobody, and waited for until the deadline.
 *
 * The runtime answers the heartbeats and keeps the time of the last one. A
 * connection that has none yet says nothing: it is new, or of a CLI from before
 * them. Files on their way to the machine hold up its heartbeats, so it gets the
 * time that the slowest link needs for them. Not for a cloud machine, which is
 * silent whenever it sleeps.
 */
export function silentExecutor(ctx: DurableObjectState): CallerResponse | null {
  const executor = executorSocket(ctx);
  const answered = executor && answeredAt(ctx, executor);
  if (!answered) return null;
  const state = attachmentOf(executor);
  const onTheWay = state?.role === "executor" ? bytesOnTheWay(state.sent, answered) : 0;
  const patience = EXECUTOR_SILENT_MS + onTheWay / SLOWEST_BYTES_PER_MS;
  if (Date.now() - answered <= patience) return null;
  return offline(
    "The machine stopped answering. It may be asleep or without a network. Trying again will not help until it is back.",
  );
}

/**
 * Keep one routable CLI socket after a reconnect. Workerd may still list the
 * dead connection first, which would otherwise swallow calls until timeout.
 */
export function replaceOtherExecutors(ctx: DurableObjectState, current: WebSocket): void {
  let replaced = false;
  for (const socket of ctx.getWebSockets("executor")) {
    if (socket === current) continue;
    replaced = true;
    const state = attachmentOf(socket);
    if (state?.role === "executor") {
      socket.serializeAttachment({ ...state, active: false } satisfies ExecutorSocketState);
    }
    try {
      socket.send(
        encodeMessage({
          type: "shutdown",
          reason: "This device connected through a newer Exeora CLI session.",
        }),
      );
    } catch {
      // A stale socket is exactly what this cleanup expects to find.
    }
    try {
      socket.close(1008, "executor replaced");
    } catch {
      // It may have finished closing between the list and this call.
    }
  }

  // A call already sent down the socket being replaced can never be answered:
  // the CLI cancels its in-flight work the moment its socket ends, and the
  // session that just said hello never saw the frame. Settling those callers
  // now saves each one the full relay timeout. A caller still waiting to be
  // dispatched has no `issuedAt` yet and goes to the new socket as normal.
  if (!replaced) return;
  for (const role of ["tool", "workspace"] as const) {
    for (const caller of ctx.getWebSockets(role)) {
      const state = attachmentOf(caller);
      if (state?.role === role && !state.settled && state.issuedAt !== undefined) {
        settleCaller(caller, offline("The machine reconnected while the call was in flight."), ctx);
      }
    }
  }
}

/**
 * A caller that stopped listening: the machine is told to stop, and a call
 * the Logs view showed starting is shown ending there.
 */
export function cancelCaller(ctx: DurableObjectState, state: ToolCallerState): void {
  sendCancel(ctx, state.id);
  if (state.log) logEnd(ctx, state.id, state.log, { ok: false, errorCode: "CANCELLED" });
}

/** Best-effort cancellation for a caller that is no longer listening. */
export function sendCancel(ctx: DurableObjectState, requestId: string): void {
  try {
    executorSocket(ctx)?.send(encodeMessage({ type: "cancel", requestId }));
  } catch {
    // A disconnected executor has already lost the work.
  }
}

/**
 * Whether another routable executor is still attached.
 *
 * A reconnect marks the previous socket `active: false` before closing it. The
 * hibernation API may keep that stale socket in `getWebSockets()` until its close
 * event is delivered, so counting every attached socket can leave presence
 * recorded as connected after the replacement has also gone. Match
 * `executorSocket()` here and ignore executors that were explicitly replaced.
 */
export function hasOtherExecutor(ctx: DurableObjectState, closing: WebSocket): boolean {
  return ctx.getWebSockets("executor").some((socket) => {
    if (socket === closing) return false;
    const state = attachmentOf(socket);
    return state?.role === "executor" && state.active !== false;
  });
}

export function callerSocket(
  ctx: DurableObjectState,
  role: "tool" | "workspace" | "approval" | "terminal",
  id: string,
): WebSocket | undefined {
  return ctx.getWebSockets(callerTag(role, id)).find((socket) => {
    const state = attachmentOf(socket);
    return state?.role !== "executor" && state?.settled === false;
  });
}

/**
 * Answers a caller once. With `ctx`, a call the Logs view showed starting is
 * shown ending with the same answer.
 */
export function settleCaller(
  socket: WebSocket,
  response: CallerResponse,
  ctx?: DurableObjectState,
): void {
  const state = attachmentOf(socket);
  if (!state || state.role === "executor" || state.role === "logs" || state.settled) return;
  socket.serializeAttachment({ ...state, settled: true } satisfies SocketState);
  if (ctx && state.role === "tool" && state.log) {
    logEnd(ctx, state.id, state.log, outcomeOf(response));
  }
  try {
    socket.send(JSON.stringify(response));
  } catch {
    // The caller has already gone; its Worker owns the timeout/error.
  }
  socket.close(1000, "settled");
}

/** Drop dashboard terminal viewers without leaving them marked as live. */
export function failTerminalViewers(ctx: DurableObjectState, reason: string): void {
  for (const socket of ctx.getWebSockets("terminal")) {
    const state = attachmentOf(socket);
    if (state?.role !== "terminal") continue;
    socket.serializeAttachment({ ...state, settled: true } satisfies SocketState);
    if (state.missed && !state.settled) tellMissed(socket, state.id, state.missed.bytes);
    try {
      socket.send(JSON.stringify({ type: "terminal.error", sessionId: state.id, message: reason }));
    } catch {
      // Browser is already gone.
    }
    socket.close(1011, "executor offline");
  }
}

/**
 * Settles every caller with an offline error, or, with `dispatchedOnly`, only
 * those whose call already went down a socket. A caller still waiting to be
 * dispatched (on a machine being woken, whose CLI drops its old socket to
 * reconnect) has lost nothing yet: it goes to the socket that comes next, or
 * is settled by the wake's own outcome.
 */
export function failCallers(
  ctx: DurableObjectState,
  reason: string,
  options: { dispatchedOnly?: boolean } = {},
): void {
  for (const role of ["tool", "workspace"] as const) {
    for (const socket of ctx.getWebSockets(role)) {
      const state = attachmentOf(socket);
      if (options.dispatchedOnly && state?.role === role && state.issuedAt === undefined) continue;
      settleCaller(socket, offline(reason), ctx);
    }
  }
  failTerminalViewers(ctx, reason);
  for (const socket of ctx.getWebSockets("approval")) {
    const state = attachmentOf(socket);
    if (state?.role !== "approval") continue;
    if (options.dispatchedOnly && state.view === undefined) continue;
    settleCaller(socket, { type: "approval.result", outcome: "unanswered" });
    resolveTerminalApproval(ctx, state.id);
  }
}

export function settleApproval(
  ctx: DurableObjectState,
  id: string,
  outcome: ApprovalOutcome,
): boolean {
  const caller = callerSocket(ctx, "approval", id);
  if (!caller) return false;
  const state = attachmentOf(caller);
  if (state?.role !== "approval" || !state.view) return false;
  if (state.view.expiresAt <= Date.now()) {
    settleCaller(caller, { type: "approval.result", outcome: "unanswered" });
    resolveTerminalApproval(ctx, id);
    return false;
  }
  settleCaller(caller, { type: "approval.result", outcome });
  resolveTerminalApproval(ctx, id);
  return true;
}

export function resolveTerminalApproval(ctx: DurableObjectState, id: string): void {
  const executor = executorSocket(ctx);
  try {
    executor?.send(encodeMessage({ type: "approval.resolved", id }));
  } catch {
    // Best effort: the prompt goes away on its own deadline regardless.
  }
}

/**
 * Settles the caller of a result frame that did not decode.
 *
 * Dropping it, as any other malformed frame is dropped, left the caller waiting
 * out the whole relay timeout for an answer that had already arrived. The CLI
 * and the gateway ship separately, so a result can be valid to one and not the
 * other; the caller hears that at once rather than minutes later.
 */
export function failUnreadableResult(ctx: DurableObjectState, raw: string): void {
  let frame: unknown;
  try {
    frame = JSON.parse(raw);
  } catch {
    return;
  }
  if (typeof frame !== "object" || frame === null) return;
  const { type, requestId } = frame as { type?: unknown; requestId?: unknown };
  if (typeof requestId !== "string") return;
  const role =
    type === "workspace.result"
      ? "workspace"
      : type === "tool.result" || type === "mcp.result"
        ? "tool"
        : null;
  if (!role) return;
  const caller = callerSocket(ctx, role, requestId);
  if (!caller) return;
  settleCaller(
    caller,
    {
      type: "error",
      error: {
        code: "INTERNAL_ERROR",
        message: "The Exeora CLI sent a result this gateway could not read. Update the CLI.",
      },
    },
    ctx,
  );
}

function outcomeOf(response: CallerResponse): { ok: boolean; errorCode?: string } {
  if (response.type === "tool.result") {
    return response.result.ok ? { ok: true } : { ok: false, errorCode: response.result.error.code };
  }
  return response.type === "error" ? { ok: false, errorCode: response.error.code } : { ok: true };
}
