import {
  encodeMessage,
  TERMINAL_FLOW_FEATURE,
  TerminalCloseMessage,
  type TerminalErrorMessage,
  type TerminalExitMessage,
  TerminalInputMessage,
  type TerminalOpenedMessage,
  type TerminalOutputMessage,
  TerminalResizeMessage,
  TerminalShownMessage,
} from "@exeora/protocol";
import {
  attachmentOf,
  callerSocket,
  callerTag,
  executorSocket,
  sendToExecutor,
  type TerminalCallerState,
} from "./relay-do-callers.js";
import {
  destroyTerminalSession,
  flushAllTerminalOutput,
  flushTerminalOutput,
  forgetStoredTerminal,
  lastTerminalActivity,
  listStoredTerminals,
  liveTerminalForSession,
  liveTerminalForTarget,
  persistDetachedTerminal,
  putStoredTerminal,
  recordTerminalOutput,
  scheduleWorkspaceAlarm,
  sendExecutorTerminalShown,
  storedTerminalByTarget,
  TERMINAL_IDLE_MS,
  TERMINAL_MAX_DURATION_MS,
  TERMINAL_TICKET_MS,
  TERMINAL_TICKET_PREFIX,
  terminalTargetKey,
} from "./relay-do-terminal-sessions.js";
import { catchUp, hasCaughtUp, sendReplay, showOutput } from "./relay-do-terminal-viewer.js";

/** How much output of a hidden viewer one answer to the CLI covers. */
const HIDDEN_STEP = 32 * 1024;

type TerminalExecutorMessage =
  | TerminalOpenedMessage
  | TerminalOutputMessage
  | TerminalExitMessage
  | TerminalErrorMessage;

export async function acceptTerminalSocket(
  ctx: DurableObjectState,
  url: URL,
  client: WebSocket,
  server: WebSocket,
): Promise<Response> {
  const requestedId = url.searchParams.get("id");
  const projectId = url.searchParams.get("projectId");
  const workspaceId = url.searchParams.get("workspaceId") ?? undefined;
  const workspaceSlug = url.searchParams.get("workspaceSlug") ?? undefined;
  const cols = Number(url.searchParams.get("cols"));
  const rows = Number(url.searchParams.get("rows"));
  if (
    !requestedId ||
    !projectId ||
    !Number.isInteger(cols) ||
    cols < 20 ||
    cols > 500 ||
    !Number.isInteger(rows) ||
    rows < 5 ||
    rows > 300
  ) {
    return new Response("Invalid terminal request.", { status: 400 });
  }
  if ((workspaceId && !workspaceSlug) || (!workspaceId && workspaceSlug)) {
    return new Response("Invalid workspace target.", { status: 400 });
  }

  const executor = executorSocket(ctx);
  const executorState = executor ? attachmentOf(executor) : null;
  if (
    !executor ||
    executorState?.role !== "executor" ||
    !executorState.capabilities?.features?.includes("terminal-v1") ||
    (workspaceId !== undefined && !executorState.capabilities.workspaceRouting)
  ) {
    return new Response("The connected CLI does not support web terminals.", { status: 409 });
  }

  const flow =
    url.searchParams.get("flow") === "1" &&
    executorState.capabilities.features.includes(TERMINAL_FLOW_FEATURE);

  const targetKey = terminalTargetKey(projectId, workspaceId);
  // The newest viewer wins. A second tab, or a socket left half-open by a
  // sleeping laptop, would otherwise lock the terminal until it expired.
  const previous = liveTerminalForTarget(ctx, targetKey);
  if (previous) await detachViewer(ctx, previous, "The terminal was attached in another window.");

  const pending = await storedTerminalByTarget(ctx, targetKey);
  if (pending) await flushTerminalOutput(ctx, pending.sessionId);
  const stored = await storedTerminalByTarget(ctx, targetKey);
  const id = stored?.sessionId ?? requestedId;
  const now = Date.now();
  const startedAt = stored?.startedAt ?? now;
  ctx.acceptWebSocket(server, ["caller", "terminal", callerTag("terminal", id)]);
  const state: TerminalCallerState = {
    role: "terminal",
    id,
    projectId,
    ...(workspaceId ? { workspaceId } : {}),
    ...(workspaceSlug ? { workspaceSlug } : {}),
    targetKey,
    settled: false,
    startedAt,
    lastActivityAt: now,
    ...(flow ? { flow } : {}),
  };
  server.serializeAttachment(state);

  const session = stored ?? {
    sessionId: id,
    projectId,
    ...(workspaceId ? { workspaceId } : {}),
    ...(workspaceSlug ? { workspaceSlug } : {}),
    targetKey,
    startedAt,
    lastActivityAt: now,
    replay: [],
    replayBytes: 0,
  };
  session.lastActivityAt = now;
  await putStoredTerminal(ctx, session);

  if (stored) {
    try {
      server.send(encodeMessage({ type: "terminal.opened", sessionId: id }));
    } catch {
      // The browser dropped during attach; the PTY stays for retry.
    }
    sendReplay(server, id, session.replay);
  }
  // Also on reattach: the CLI attaches to the shell it has for this root and
  // resizes it, and starts a fresh one when a stale row outlived its PTY.
  try {
    executor.send(
      encodeMessage({
        type: "terminal.open",
        sessionId: id,
        projectId,
        workspaceId,
        workspaceSlug,
        cols,
        rows,
        ...(flow ? { flow } : {}),
      }),
    );
  } catch {
    // The executor's close handler detaches this viewer.
  }
  await scheduleWorkspaceAlarm(ctx);
  return new Response(null, { status: 101, webSocket: client });
}

export function forwardTerminalMessage(
  ctx: DurableObjectState,
  message: TerminalExecutorMessage,
): Promise<void> | undefined {
  return message.type === "terminal.output"
    ? forwardOutput(ctx, message)
    : forwardState(ctx, message);
}

function forwardOutput(
  ctx: DurableObjectState,
  message: TerminalOutputMessage,
): Promise<void> | undefined {
  const { sessionId, data } = message;
  const caller = callerSocket(ctx, "terminal", sessionId);
  const attached = caller ? attachmentOf(caller) : null;
  if (!caller || attached?.role !== "terminal") {
    return recordTerminalOutput(ctx, sessionId, data);
  }
  const { position } = message;
  const now = { ...attached, lastActivityAt: Date.now(), ...(position ? { position } : {}) };
  const state = answerFor(ctx, showOutput(ctx, caller, now, message));
  caller.serializeAttachment(state);
  const saved = recordTerminalOutput(ctx, sessionId, data);
  return state.missed ? afterMissing(ctx, caller, !attached.missed, saved) : saved;
}

/** Looks after a viewer that was not sent the last output, now or later. */
async function afterMissing(
  ctx: DurableObjectState,
  caller: WebSocket,
  first: boolean,
  saved: Promise<void> | undefined,
): Promise<void> {
  await saved;
  // As it is by now: the viewer may have said something meanwhile.
  const state = attachmentOf(caller);
  if (state?.role !== "terminal" || !state.missed) return;
  if (hasCaughtUp(ctx, caller, state)) {
    caller.serializeAttachment(await catchUp(ctx, caller, state));
  }
  // Output may end here, and nothing else would look at the viewer again.
  else if (first) await scheduleWorkspaceAlarm(ctx);
}

async function forwardState(
  ctx: DurableObjectState,
  message: Exclude<TerminalExecutorMessage, TerminalOutputMessage>,
): Promise<void> {
  const caller = callerSocket(ctx, "terminal", message.sessionId);
  const attached = caller ? attachmentOf(caller) : null;
  let state = attached?.role === "terminal" ? attached : null;
  if (caller && state) state = { ...state, lastActivityAt: Date.now() };

  const ended = message.type === "terminal.exit" || message.type === "terminal.error";
  if (caller && state) {
    // The end of what it printed comes before the news that it is over.
    if (ended && state.missed) state = await catchUp(ctx, caller, state);
    caller.serializeAttachment(ended ? { ...state, settled: true } : state);
    try {
      caller.send(encodeMessage(message));
    } catch {
      // The browser is gone; keep the PTY until they reconnect or the session expires.
    }
  }
  if (!ended) return;
  if (message.type === "terminal.error") await destroyTerminalSession(ctx, message.sessionId);
  else await forgetStoredTerminal(ctx, message.sessionId);
  caller?.close(message.type === "terminal.exit" ? 1000 : 1011, message.type);
}

/** Goes on with every viewer that was behind and has read what waited for it. */
async function catchUpViewers(ctx: DurableObjectState): Promise<void> {
  for (const socket of ctx.getWebSockets("terminal")) {
    const state = attachmentOf(socket);
    if (state?.role !== "terminal" || state.settled || !state.missed) continue;
    if (hasCaughtUp(ctx, socket, state))
      socket.serializeAttachment(await catchUp(ctx, socket, state));
  }
}

/**
 * Answers the CLI for a viewer that nobody sees. The command then goes on as
 * fast as the relay takes its output in, however slowly the viewer draws, and
 * not faster: what the viewer says next would wait behind all that output.
 */
function answerFor(ctx: DurableObjectState, state: TerminalCallerState): TerminalCallerState {
  const { hidden, position, answered = 0 } = state;
  if (!hidden || position === undefined || position - answered < HIDDEN_STEP) return state;
  sendExecutorTerminalShown(ctx, state.id, position);
  return { ...state, answered: position };
}

export async function handleTerminalCallerMessage(
  ctx: DurableObjectState,
  socket: WebSocket,
  state: TerminalCallerState,
  raw: string,
): Promise<void> {
  if (state.settled) return;
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    return;
  }
  const shown = TerminalShownMessage.safeParse(value);
  if (shown.success) {
    // Not activity: a page left alone says it as well.
    const { sessionId, position, hidden } = shown.data;
    if (!state.flow || sessionId !== state.id) return;
    if (hidden !== undefined) {
      socket.serializeAttachment(answerFor(ctx, { ...state, hidden, answered: 0 }));
    }
    // What a hidden viewer has drawn holds nothing up. Without a position the
    // CLI would take it that the viewer left.
    if (position !== undefined && !(hidden ?? state.hidden)) {
      sendExecutorTerminalShown(ctx, sessionId, position);
    }
    if (state.missed) await catchUpViewers(ctx);
    return;
  }
  const input = TerminalInputMessage.safeParse(value);
  const resize = TerminalResizeMessage.safeParse(value);
  const close = TerminalCloseMessage.safeParse(value);
  const message = input.success
    ? input.data
    : resize.success
      ? resize.data
      : close.success
        ? close.data
        : null;
  if (!message || message.sessionId !== state.id) return;

  socket.serializeAttachment({
    ...state,
    lastActivityAt: Date.now(),
  } satisfies TerminalCallerState);
  const executor = executorSocket(ctx);
  if (!executor) {
    socket.close(1011, "executor offline");
    return;
  }
  try {
    sendToExecutor(ctx, executor, message);
  } catch {
    socket.close(1011, "executor offline");
    return;
  }
  if (message.type === "terminal.close") {
    socket.serializeAttachment({ ...state, settled: true } satisfies TerminalCallerState);
    void forgetStoredTerminal(ctx, state.id);
    socket.close(1000, "terminal closed");
  }
}

/**
 * A one-use ticket for a dashboard socket. A terminal's needs a CLI that can
 * open one; a logs socket's needs nothing from the machine, which may be
 * asleep: watching it is no reason to wake it. The kind is kept with the
 * ticket, so one can never be spent as the other.
 */
export async function issueTerminalTicket(
  ctx: DurableObjectState,
  projectId: string,
  workspaceId: string | undefined,
  workspaceSlug: string | undefined,
  origin: string,
  kind: "terminal" | "logs" = "terminal",
): Promise<string | null> {
  const executor = executorSocket(ctx);
  const state = executor ? attachmentOf(executor) : null;
  if (
    kind === "terminal" &&
    (!executor ||
      state?.role !== "executor" ||
      !state.capabilities?.features?.includes("terminal-v1") ||
      (workspaceId !== undefined && !state.capabilities.workspaceRouting))
  ) {
    return null;
  }
  const bytes = new Uint8Array(32);
  crypto.getRandomValues(bytes);
  const token = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  await ctx.storage.put(`${TERMINAL_TICKET_PREFIX}${token}`, {
    projectId,
    workspaceId,
    workspaceSlug,
    origin,
    ...(kind === "logs" ? { kind } : {}),
    expiresAt: Date.now() + TERMINAL_TICKET_MS,
  });
  await scheduleWorkspaceAlarm(ctx);
  return token;
}

export async function consumeTerminalTicket(
  ctx: DurableObjectState,
  token: string,
  projectId: string,
  workspaceId: string | undefined,
  workspaceSlug: string | undefined,
  origin: string,
  kind: "terminal" | "logs" = "terminal",
): Promise<boolean> {
  const consumed = await ctx.storage.transaction(async (transaction) => {
    const key = `${TERMINAL_TICKET_PREFIX}${token}`;
    const ticket = await transaction.get<{
      projectId: string;
      workspaceId?: string;
      workspaceSlug?: string;
      origin: string;
      kind?: "logs";
      expiresAt: number;
    }>(key);
    await transaction.delete(key);
    return Boolean(
      ticket &&
        (ticket.kind ?? "terminal") === kind &&
        ticket.projectId === projectId &&
        ticket.workspaceId === workspaceId &&
        ticket.workspaceSlug === workspaceSlug &&
        ticket.origin === origin &&
        ticket.expiresAt >= Date.now(),
    );
  });
  await scheduleWorkspaceAlarm(ctx);
  return consumed;
}

export async function expireWorkspaceSessions(ctx: DurableObjectState): Promise<void> {
  await flushAllTerminalOutput(ctx);
  await catchUpViewers(ctx);
  const now = Date.now();
  const tickets = await ctx.storage.list<{ expiresAt: number }>({
    prefix: TERMINAL_TICKET_PREFIX,
  });
  const expired = [...tickets.entries()]
    .filter(([, ticket]) => ticket.expiresAt < now)
    .map(([key]) => key);
  if (expired.length > 0) await ctx.storage.delete(expired);

  for (const session of await listStoredTerminals(ctx)) {
    if (
      now - lastTerminalActivity(ctx, session) < TERMINAL_IDLE_MS &&
      now - session.startedAt < TERMINAL_MAX_DURATION_MS
    ) {
      continue;
    }
    const socket = liveTerminalForSession(ctx, session.sessionId);
    if (socket) {
      const state = attachmentOf(socket);
      try {
        socket.send(
          JSON.stringify({
            type: "terminal.error",
            sessionId: session.sessionId,
            message: "Terminal session expired.",
          }),
        );
      } catch {
        // Already disconnected.
      }
      if (state?.role === "terminal") {
        socket.serializeAttachment({ ...state, settled: true } satisfies TerminalCallerState);
      }
      socket.close(1000, "terminal expired");
    }
    await destroyTerminalSession(ctx, session.sessionId);
  }
  await scheduleWorkspaceAlarm(ctx);
}

/** Hands the terminal to another viewer, keeping its output for the next one. */
async function detachViewer(
  ctx: DurableObjectState,
  socket: WebSocket,
  message: string,
): Promise<void> {
  const state = attachmentOf(socket);
  if (state?.role !== "terminal") return;
  socket.serializeAttachment({ ...state, settled: true } satisfies TerminalCallerState);
  await persistDetachedTerminal(ctx, state);
  try {
    // Browser-only frame: the viewer stops without treating the shell as gone.
    socket.send(JSON.stringify({ type: "terminal.detached", sessionId: state.id, message }));
    socket.close(4000, "terminal attached elsewhere");
  } catch {
    // Already disconnected.
  }
}

/** Ends the PTY for one target, including one no browser can attach to. */
export async function closeTerminalTarget(
  ctx: DurableObjectState,
  projectId: string,
  workspaceId: string | undefined,
): Promise<boolean> {
  const targetKey = terminalTargetKey(projectId, workspaceId);
  const socket = liveTerminalForTarget(ctx, targetKey);
  const state = socket ? attachmentOf(socket) : null;
  if (socket && state?.role === "terminal") {
    socket.serializeAttachment({ ...state, settled: true } satisfies TerminalCallerState);
    try {
      // Another window may be showing it; the shell is gone for everyone.
      socket.send(encodeMessage({ type: "terminal.exit", sessionId: state.id, exitCode: null }));
      socket.close(1000, "terminal closed");
    } catch {
      // Already disconnected.
    }
  }
  const stored = await storedTerminalByTarget(ctx, targetKey);
  const sessionId = stored?.sessionId ?? (state?.role === "terminal" ? state.id : undefined);
  if (sessionId) await destroyTerminalSession(ctx, sessionId);
  await scheduleWorkspaceAlarm(ctx);
  return sessionId !== undefined;
}

export {
  dropExecutor,
  forgetAllStoredTerminals,
  listTerminalSummaries,
  persistDetachedTerminal,
  resetExecutorTerminals,
  scheduleWorkspaceAlarm,
} from "./relay-do-terminal-sessions.js";
