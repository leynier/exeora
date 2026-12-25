import { env } from "cloudflare:test";
import { vi } from "vitest";
import { reconcileAuditOutbox } from "./audit.js";

export type Event = Record<string, unknown> & { id: string };
export type Send = (events: Record<string, unknown>[]) => Promise<void>;

export const MINUTE = 60_000;
export const HOUR = 60 * MINUTE;
export const START = Date.UTC(2026, 0, 5, 12);

export interface Row {
  id: string;
  user_id: string;
  project_id: string;
  tool: string;
  status: "ok" | "error" | null;
  duration_ms: number;
  error_code: string | null;
  endpoint: "project" | "account" | "dashboard";
  client_name: string | null;
  created_at: number;
  attempts: number;
  accepted_at: number | null;
  next_attempt_at: number;
  lease_token: string | null;
  lease_until: number | null;
  last_error: string | null;
}

/** A stream that keeps what it accepted and refuses a batch `refuse` picks. */
export function stream(refuse: (ids: string[]) => boolean = () => false) {
  const batches: string[][] = [];
  const accepted: Event[] = [];
  const send = vi.fn<Send>(async (events) => {
    const ids = events.map((event) => String(event.id));
    batches.push(ids);
    if (refuse(ids)) throw new Error("refused");
    accepted.push(...(events as Event[]));
  });
  return { send, batches, accepted, ids: () => accepted.map((event) => event.id) };
}

/** D1 that counts, and that can fail the statement `fail` picks. */
export function countingDatabase(fail: (sql: string) => boolean = () => false) {
  const cost = { queries: 0, read: 0, written: 0 };
  const wrap = (sql: string, statement: D1PreparedStatement): D1PreparedStatement => {
    const run = async () => {
      if (fail(sql)) throw new Error("D1 is unavailable");
      cost.queries += 1;
      const result = await statement.run();
      cost.read += result.meta.rows_read ?? 0;
      cost.written += result.meta.rows_written ?? 0;
      return result;
    };
    return {
      bind: (...values: unknown[]) => wrap(sql, statement.bind(...values)),
      run,
      all: run,
    } as unknown as D1PreparedStatement;
  };
  const DB = {
    prepare: (sql: string) => wrap(sql, env.DB.prepare(sql)),
  } as unknown as D1Database;
  return { DB, cost };
}

export const sweep = (send: Send, DB: D1Database = env.DB) =>
  reconcileAuditOutbox({ DB, AUDIT_STREAM: { send } });

/** `count` finished calls that never reached the stream, `call_1` the oldest. */
export async function backlog(
  count: number,
  options: { sameTime?: boolean; attempts?: number; clientName?: string; prefix?: string } = {},
): Promise<void> {
  await env.DB.prepare(
    `WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
     INSERT INTO audit_outbox (id, user_id, project_id, tool, status, duration_ms, endpoint,
                               client_name, ready_at, next_attempt_at, created_at, attempts)
     SELECT ?5 || i, 'usr_' || (i % 3), 'prj_' || (i % 7), 'read_file', 'ok', 5, 'account',
            ?4, ?2 + i, ?2 + CASE WHEN ?3 THEN 0 ELSE i END, ?2 + i, ?6
       FROM n WHERE ?1 > 0`,
  )
    .bind(
      count,
      START - HOUR,
      options.sameTime ? 1 : 0,
      options.clientName ?? null,
      options.prefix ?? "call_",
      options.attempts ?? 0,
    )
    .run();
}

export async function rows(where = "1"): Promise<Row[]> {
  const { results } = await env.DB.prepare(
    `SELECT * FROM audit_outbox WHERE ${where} ORDER BY rowid`,
  ).all<Row>();
  return results;
}

/**
 * The flush as it was before the sweep learned to drain: 25 rows by age, for
 * the sweep and for every finished call alike. Kept to compare against.
 */
export async function previousFlush(send: Send, DB: D1Database = env.DB): Promise<number> {
  const now = Date.now();
  const token = crypto.randomUUID();
  const { results: claimed } = await DB.prepare(
    `UPDATE audit_outbox SET lease_token = ?1, lease_until = ?2, attempts = attempts + 1
      WHERE id IN (
        SELECT id FROM audit_outbox
         WHERE status IS NOT NULL AND accepted_at IS NULL AND next_attempt_at <= ?3
           AND (lease_until IS NULL OR lease_until <= ?3)
         ORDER BY ready_at, id LIMIT 25)
      RETURNING *`,
  )
    .bind(token, now + MINUTE, now)
    .all<Row>();
  if (claimed.length === 0) return 0;
  try {
    await send(
      claimed.map((row) => ({
        schema_version: 1,
        id: row.id,
        user_id: row.user_id,
        project_id: row.project_id,
        tool: row.tool,
        status: row.status,
        duration_ms: row.duration_ms,
        ...(row.error_code ? { error_code: row.error_code } : {}),
        ...(row.client_name ? { client_name: row.client_name } : {}),
        endpoint: row.endpoint,
        created_at: new Date(row.created_at).toISOString(),
      })),
    );
    await DB.prepare(
      `UPDATE audit_outbox SET accepted_at = ?1, lease_token = NULL, lease_until = NULL,
              last_error = NULL WHERE lease_token = ?2`,
    )
      .bind(Date.now(), token)
      .run();
    return claimed.length;
  } catch (error) {
    const attempts = Math.max(...claimed.map((row) => row.attempts));
    await DB.prepare(
      `UPDATE audit_outbox SET next_attempt_at = ?1, lease_token = NULL, lease_until = NULL,
              last_error = ?2 WHERE lease_token = ?3`,
    )
      .bind(
        Date.now() + Math.min(HOUR, 2 ** Math.min(attempts, 10) * 1000),
        String((error as Error).message),
        token,
      )
      .run();
    throw error;
  }
}

/** The sweep around `previousFlush`, as it was. */
export async function previousSweep(send: Send, DB: D1Database = env.DB): Promise<number> {
  const now = Date.now();
  await DB.prepare(
    `UPDATE audit_outbox SET status = 'error', duration_ms = max(0, ?1 - created_at),
            error_code = 'AUDIT_INCOMPLETE', ready_at = ?1, next_attempt_at = ?1,
            last_error = 'The Worker ended before the tool outcome was recorded.'
      WHERE status IS NULL AND created_at <= ?2`,
  )
    .bind(now, now - 15 * MINUTE)
    .run();
  const delivered = await previousFlush(send, DB);
  await DB.prepare("DELETE FROM audit_outbox WHERE accepted_at IS NOT NULL AND accepted_at < ?1")
    .bind(now - 24 * HOUR)
    .run();
  return delivered;
}
