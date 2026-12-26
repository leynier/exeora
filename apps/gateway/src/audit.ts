import { and, eq, isNull } from "drizzle-orm";
import {
  AUDIT_INCOMPLETE_AFTER_MS,
  AUDIT_INCOMPLETE_CODE,
  finishStreamIntent,
  tryStreamIntent,
} from "./audit-stream.js";
import type { CallerIdentity } from "./clients.js";
import { observePipeline } from "./cost-metrics.js";
import { db, schema } from "./db/client.js";
import "./env.js";
import { newId } from "./ids.js";

interface AuditEventBase extends Record<string, unknown> {
  id: string;
  user_id: string;
  project_id: string;
  tool: string;
  status: "ok" | "error";
  duration_ms: number;
  error_code?: string;
  client_id?: string;
  client_name?: string;
  endpoint: "project" | "account" | "dashboard";
  created_at: string;
}

/**
 * Versioned record written to the durable analytics stream.
 *
 * `worktree_*` are the Iceberg column names in `tool_calls_v2`, which predates
 * the workspace rename and cannot be renamed: a Pipelines stream schema is
 * read-only once created, the pipeline SQL (`INSERT INTO sink SELECT * FROM
 * stream`) is immutable and passes field names straight through, R2 SQL has no
 * `ALTER`, and a new sink cannot target an existing table. Reads map back to
 * workspace in `warehouse-calls.ts`; everything above this boundary says
 * workspace.
 */
export type AuditEvent =
  | (AuditEventBase & { schema_version: 1 })
  | (AuditEventBase & {
      schema_version: 2;
      worktree_id?: string;
      worktree_slug?: string;
    });

export interface AuditHandle {
  id: string;
  startedAt: number;
  /** Present only after the stream has durably acknowledged the intent. */
  intent?: AuditEvent;
}

type AuditEnv = Pick<Env, "DB"> & {
  AUDIT_STREAM?: Env["AUDIT_STREAM"];
  AUDIT_SCHEMA_VERSION?: string;
};

/**
 * Rows per `send`. An event is a few hundred bytes, but a registered client
 * name may fill a 64 KiB request: 50 of those still fit in the 5 MB a stream
 * takes at once, and 50 ids fit in the 100 parameters of a D1 statement.
 */
const DELIVERY_BATCH = 50;
const LEASE_MS = 60_000;
/** Refusals after which a row is suspected of being the reason for them. */
const SUSPECT_ATTEMPTS = 5;
/**
 * What one sweep may spend. The time keeps it clear of the next one, five
 * minutes later. The count keeps its three operations per batch well below the
 * 10,000 an invocation may make, which it shares with the rest of the cron.
 */
const SWEEP_MS = 2 * 60_000;
const SWEEP_BATCHES = 1_000;
/** Refusals after which a sweep stops: one after another, and in all. */
const REFUSALS_IN_A_ROW = 3;
const REFUSALS = 20;
/** Long enough that the sweep which refused a batch does not meet it again. */
const SHARED_RETRY_MS = SWEEP_MS;
/** How far a careful batch looks for the rows that were tried least. */
const CAREFUL_WINDOW = 200;
/** Acknowledged rows removed per statement, and statements per sweep. */
const PURGE_BATCH = 1_000;
const PURGE_BATCHES = 100;
const STALE_STARTED_MS = AUDIT_INCOMPLETE_AFTER_MS;
const ACCEPTED_GRACE_MS = 24 * 60 * 60_000;

/**
 * Persists an argument-free intent before a tool is allowed to execute.
 *
 * Prefer confirmed stream ingestion, avoiding D1 on the normal path. If the
 * stream is unavailable, the existing durable outbox is the fallback. Failure
 * of both stores is still fail-closed: dispatch never touches the executor.
 */
export async function beginAudit(
  env: AuditEnv,
  entry: {
    userId: string;
    projectId: string;
    workspaceId?: string;
    workspaceSlug?: string;
    tool: string;
    endpoint: "project" | "account" | "dashboard";
    caller: CallerIdentity;
  },
): Promise<AuditHandle> {
  const id = newId("call");
  const startedAt = Date.now();
  const clientName = entry.caller.clientName ?? entry.caller.mcp?.name;
  const intent: AuditEvent = {
    ...auditEvent(
      id,
      { ...entry, status: "error", durationMs: 0, errorCode: AUDIT_INCOMPLETE_CODE },
      auditSchemaVersion(env),
    ),
    created_at: new Date(startedAt).toISOString(),
  };

  if (await tryStreamIntent(env, intent)) return { id, startedAt, intent };

  await db(env)
    .insert(schema.auditOutbox)
    .values({
      id,
      userId: entry.userId,
      projectId: entry.projectId,
      workspaceId: entry.workspaceId,
      workspaceSlug: entry.workspaceSlug,
      tool: entry.tool,
      endpoint: entry.endpoint,
      clientId: entry.caller.clientId,
      clientName,
      nextAttemptAt: new Date(startedAt),
      createdAt: new Date(startedAt),
    })
    .run();

  return { id, startedAt };
}

/** Completes the durable intent without changing the command result. */
export async function finishAudit(
  env: AuditEnv,
  handle: AuditHandle,
  outcome: { status: "ok" | "error"; errorCode?: string },
): Promise<void> {
  if (handle.intent) {
    await finishStreamIntent(env, handle.intent, handle.startedAt, outcome);
    return;
  }

  const now = Date.now();
  await db(env)
    .update(schema.auditOutbox)
    .set({
      status: outcome.status,
      durationMs: Math.max(0, now - handle.startedAt),
      errorCode: outcome.errorCode,
      readyAt: new Date(now),
      nextAttemptAt: new Date(now),
      lastError: null,
    })
    .where(and(eq(schema.auditOutbox.id, handle.id), isNull(schema.auditOutbox.acceptedAt)))
    .run();

  // Keep the low-latency path the old direct Pipeline write provided. Failure
  // is safe now: the row remains ready for the scheduled retry. Only this
  // call's own row: the backlog of an outage belongs to the sweep.
  try {
    await deliver(env, await claim(env, OWN_ROW, handle.id));
  } catch (error) {
    console.error("audit outbox flush failed", error);
  }
}

/** Rows whose outcome is known, that are due, and that nobody else holds. */
const DELIVERABLE = `status IS NOT NULL
          AND accepted_at IS NULL
          AND next_attempt_at <= ?3
          AND (lease_until IS NULL OR lease_until <= ?3)`;

/** The one row whose id is `?4`. */
const OWN_ROW = `id = ?4 AND ${DELIVERABLE}`;

/**
 * The `?4` rows due for longest, in the order of `audit_outbox_delivery`, so
 * that a claim reads what it takes and not the backlog. A refused row moves
 * behind everything already due; equal times fall back to order of insertion.
 */
const DUE_LONGEST = `rowid IN (
       SELECT rowid FROM audit_outbox
        WHERE ${DELIVERABLE}
        ORDER BY next_attempt_at, rowid
        LIMIT ?4
     )`;

/**
 * The `?4` least tried of the rows due for longest. A row that is refused for
 * ever is tried more than any other, so a good one is not hidden behind it.
 * After an outage all were tried alike, and refused ones may be next to each
 * other: chance then finds a good one sooner than any order.
 */
const LEAST_TRIED = `rowid IN (
       SELECT id_of_row FROM (
         SELECT rowid AS id_of_row, attempts FROM audit_outbox
          WHERE ${DELIVERABLE}
          ORDER BY next_attempt_at, rowid
          LIMIT ${CAREFUL_WINDOW}
       )
        ORDER BY attempts, random()
        LIMIT ?4
     )`;

/** The stream did not take a batch, as opposed to D1 failing around it. */
class Refusal extends Error {}

interface Claim {
  schemaVersion: 1 | 2;
  token: string;
  rows: OutboxRow[];
}

/** Claims and delivers one batch of the backlog. */
export async function flushAuditOutbox(env: AuditEnv): Promise<number> {
  return deliver(env, await claim(env, DUE_LONGEST, DELIVERY_BATCH));
}

/**
 * Delivers the backlog, one batch after another, until none is due or the
 * budget of the sweep is spent.
 *
 * The stream does not say whether it is down or refuses one row, and rows
 * refused together come back together. So a sweep that starts on rows refused
 * often sends one row and doubles from there, and a row refused alone does not
 * end it: the next one tells. If that is taken, the stream is up and only the
 * refused row waits. After a few refusals in a row, or when the first batch is
 * refused whole, the stream counts as down and the sweep throws.
 */
async function drainAuditOutbox(env: AuditEnv): Promise<number> {
  const deadline = Date.now() + SWEEP_MS;
  let delivered = 0;
  let refusals = 0;
  let inARow = 0;
  let size = DELIVERY_BATCH;

  for (let batch = 0; batch < SWEEP_BATCHES && Date.now() < deadline; batch += 1) {
    let next = await claim(env, size < DELIVERY_BATCH ? LEAST_TRIED : DUE_LONGEST, size);
    // `attempts` already counts this claim.
    if (batch === 0 && next.rows.some((row) => row.attempts > SUSPECT_ATTEMPTS)) {
      next = await keepLeastTried(env, next);
      size = 1;
    }
    if (next.rows.length === 0) break;
    try {
      delivered += await deliver(env, next, delivered > 0);
      inARow = 0;
      if (next.rows.length < size) break;
      size = Math.min(DELIVERY_BATCH, size * 2);
    } catch (error) {
      refusals += 1;
      inARow += 1;
      const down = inARow >= REFUSALS_IN_A_ROW || (delivered === 0 && next.rows.length > 1);
      if (!(error instanceof Refusal) || down || refusals >= REFUSALS) throw error;
      console.error("audit outbox batch refused", next.rows.length, error);
      size = 1;
    }
  }
  return delivered;
}

/** Leases the rows `which` selects through `?4`, and counts the attempt. */
async function claim(env: AuditEnv, which: string, selector: string | number): Promise<Claim> {
  // First, so that a wrong configuration leaves every row as it is.
  const schemaVersion = auditSchemaVersion(env);
  const now = Date.now();
  const token = newId("lsh");
  const { results } = await env.DB.prepare(
    `UPDATE audit_outbox
       SET lease_token = ?1,
           lease_until = ?2,
           attempts = attempts + 1
     WHERE ${which}
     RETURNING id, user_id, project_id, workspace_id, workspace_slug, tool, status, duration_ms, error_code,
               client_id, client_name, endpoint, created_at, attempts`,
  )
    .bind(token, now + LEASE_MS, now, selector)
    .all<OutboxRow>();
  return { schemaVersion, token, rows: results };
}

/** Hands back all but one row of a claim, as if they had not been claimed. */
async function keepLeastTried(env: AuditEnv, claimed: Claim): Promise<Claim> {
  const rows = claimed.rows.toSorted((a, b) => a.attempts - b.attempts);
  const rest = { ...claimed, rows: rows.slice(1) };
  if (rest.rows.length > 0) await settle(env, rest, "attempts = attempts - 1");
  return { ...claimed, rows: rows.slice(0, 1) };
}

/**
 * Ends the lease of a claim. By id, because nothing indexes the token. The
 * token still decides: a row whose lease expired and was taken over is no
 * longer ours to settle.
 */
async function settle(
  env: AuditEnv,
  { token, rows }: Claim,
  outcome: string,
  ...values: (string | number)[]
): Promise<void> {
  await env.DB.prepare(
    `UPDATE audit_outbox
        SET ${outcome}, lease_token = NULL, lease_until = NULL
      WHERE id IN (${rows.map(() => "?").join(", ")}) AND lease_token = ?`,
  )
    .bind(...values, ...rows.map((row) => row.id), token)
    .run();
}

/**
 * Pipeline delivery is at-least-once: a crash after `send` but before the D1
 * acknowledgement can retry the same stable id, and warehouse reads
 * deduplicate that id.
 *
 * A refused batch waits as long as its most tried row asks for. When the stream
 * is known to be `up`, though, only some row in it is to blame, and the others
 * are due again for the next sweep.
 */
async function deliver(env: AuditEnv, claimed: Claim, up = false): Promise<number> {
  if (claimed.rows.length === 0) return 0;

  const events = claimed.rows.map((row) => eventFromOutbox(row, claimed.schemaVersion));
  const stream = env.AUDIT_STREAM;
  try {
    if (!stream) throw new Error("AUDIT_STREAM is not configured");
    await stream.send(events).catch((error) => {
      throw new Refusal(describe(error), { cause: error });
    });
    for (const event of events) observePipeline(event.id, "accepted");

    await settle(env, claimed, "accepted_at = ?, last_error = NULL", Date.now());
    return events.length;
  } catch (error) {
    for (const event of events) observePipeline(event.id, "failed");
    const attempts = Math.max(...claimed.rows.map((row) => row.attempts));
    const shared = up && error instanceof Refusal && events.length > 1;
    const retryAt = Date.now() + (shared ? SHARED_RETRY_MS : retryDelay(attempts));
    await settle(env, claimed, "next_attempt_at = ?, last_error = ?", retryAt, describe(error));
    throw error;
  }
}

/** Recovers interrupted rows, retries delivery and bounds acknowledged storage. */
export async function reconcileAuditOutbox(env: AuditEnv): Promise<number> {
  const now = Date.now();
  await env.DB.prepare(
    `UPDATE audit_outbox
        SET status = 'error',
            duration_ms = max(0, ?1 - created_at),
            error_code = 'AUDIT_INCOMPLETE',
            ready_at = ?1,
            next_attempt_at = ?1,
            last_error = 'The Worker ended before the tool outcome was recorded.'
      WHERE status IS NULL AND created_at <= ?2`,
  )
    .bind(now, now - STALE_STARTED_MS)
    .run();

  try {
    return await drainAuditOutbox(env);
  } finally {
    // Also when it stopped early, or rows refused for ever would keep the rest.
    await purgeAccepted(env, now - ACCEPTED_GRACE_MS);
  }
}

/** In pieces: a drained backlog also reaches the end of its grace all at once. */
async function purgeAccepted(env: AuditEnv, before: number): Promise<void> {
  for (let batch = 0; batch < PURGE_BATCHES; batch += 1) {
    const { meta } = await env.DB.prepare(
      `DELETE FROM audit_outbox WHERE rowid IN (
         SELECT rowid FROM audit_outbox
          WHERE accepted_at IS NOT NULL AND accepted_at < ?1
          LIMIT ${PURGE_BATCH}
       )`,
    )
      .bind(before)
      .run();
    if (meta.changes < PURGE_BATCH) return;
  }
}

export function auditEvent(
  id: string,
  entry: {
    userId: string;
    projectId: string;
    workspaceId?: string;
    workspaceSlug?: string;
    tool: string;
    status: "ok" | "error";
    durationMs: number;
    errorCode?: string;
    endpoint?: "project" | "account" | "dashboard";
    caller: CallerIdentity;
  },
  schemaVersion: 1 | 2 = 1,
): AuditEvent {
  const clientName = entry.caller.clientName ?? entry.caller.mcp?.name;
  return {
    schema_version: schemaVersion,
    id,
    user_id: entry.userId,
    project_id: entry.projectId,
    ...(schemaVersion === 2 && entry.workspaceId ? { worktree_id: entry.workspaceId } : {}),
    ...(schemaVersion === 2 && entry.workspaceSlug ? { worktree_slug: entry.workspaceSlug } : {}),
    tool: entry.tool,
    status: entry.status,
    duration_ms: entry.durationMs,
    ...(entry.errorCode ? { error_code: entry.errorCode } : {}),
    ...(entry.caller.clientId ? { client_id: entry.caller.clientId } : {}),
    ...(clientName ? { client_name: clientName } : {}),
    endpoint: entry.endpoint ?? "project",
    created_at: new Date().toISOString(),
  };
}

interface OutboxRow {
  id: string;
  user_id: string;
  project_id: string;
  workspace_id: string | null;
  workspace_slug: string | null;
  tool: string;
  status: "ok" | "error";
  duration_ms: number;
  error_code: string | null;
  client_id: string | null;
  client_name: string | null;
  endpoint: "project" | "account" | "dashboard";
  created_at: number;
  attempts: number;
}

function eventFromOutbox(row: OutboxRow, schemaVersion: 1 | 2): AuditEvent {
  return {
    schema_version: schemaVersion,
    id: row.id,
    user_id: row.user_id,
    project_id: row.project_id,
    ...(schemaVersion === 2 && row.workspace_id ? { worktree_id: row.workspace_id } : {}),
    ...(schemaVersion === 2 && row.workspace_slug ? { worktree_slug: row.workspace_slug } : {}),
    tool: row.tool,
    status: row.status,
    duration_ms: row.duration_ms,
    ...(row.error_code ? { error_code: row.error_code } : {}),
    ...(row.client_id ? { client_id: row.client_id } : {}),
    ...(row.client_name ? { client_name: row.client_name } : {}),
    endpoint: row.endpoint,
    created_at: new Date(row.created_at).toISOString(),
  };
}

function auditSchemaVersion(env: Pick<AuditEnv, "AUDIT_SCHEMA_VERSION">): 1 | 2 {
  const configured = env.AUDIT_SCHEMA_VERSION ?? "1";
  if (configured === "1" || configured === "2") return Number(configured) as 1 | 2;
  throw new Error("AUDIT_SCHEMA_VERSION must be 1 or 2");
}

function retryDelay(attempts: number): number {
  return Math.min(60 * 60_000, 2 ** Math.min(attempts, 10) * 1000);
}

function describe(error: unknown): string {
  return (error instanceof Error ? error.message : String(error)).slice(0, 500);
}
