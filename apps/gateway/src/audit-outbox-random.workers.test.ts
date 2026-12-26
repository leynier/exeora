import { env } from "cloudflare:test";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { finishAudit } from "./audit.js";
import {
  type Event,
  HOUR,
  MINUTE,
  previousFlush,
  previousSweep,
  type Row,
  rows,
  START,
  stream,
  sweep,
} from "./audit-outbox-fixtures.js";

/** Enough to meet every kind of step. Each costs a few round trips to D1. */
const STEPS = 36;
/** A slow runner takes ten times what a desktop does, about 2 s for one case. */
const SLOW_D1 = 30_000;

/** Mulberry32: the same scenario for both versions, and on every run. */
function random(seed: number) {
  let state = seed;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

type Outcome = {
  payloads: Map<string, Event>;
  sends: Map<string, number>;
  started: Set<string>;
  deleted: Set<string>;
  left: Row[];
};

/**
 * Half a day of calls against a stream that comes and goes: calls start,
 * finish or never do, sweeps die holding a lease, projects are deleted, and
 * `bad` rows are refused whenever they are in a batch.
 */
async function play(seed: number, version: "previous" | "current", bad: number): Promise<Outcome> {
  await env.DB.prepare("DELETE FROM audit_outbox").run();
  vi.setSystemTime(START);
  const next = random(seed);
  const started = new Set<string>();
  const deleted = new Set<string>();
  const refused = new Set<string>();
  const open: { id: string; startedAt: number }[] = [];
  let up = true;
  const { send, batches, accepted } = stream((ids) => {
    expect(ids.filter((id) => deleted.has(id))).toEqual([]);
    return !up || ids.some((id) => refused.has(id));
  });
  const runSweep = () => (version === "current" ? sweep(send) : previousSweep(send));

  const step = async () => {
    const roll = next();
    const pick = next();
    if (roll < 0.45) {
      // A burst, so that many rows share a millisecond.
      const burst = Array.from({ length: 1 + Math.floor(pick * 12) }, () => {
        const id = `call_${started.size}`;
        started.add(id);
        if (refused.size < bad && next() < 0.1) refused.add(id);
        open.push({ id, startedAt: Date.now() });
        return { id, user: `usr_${started.size % 3}`, project: `prj_${started.size % 9}` };
      });
      await env.DB.prepare(
        `INSERT INTO audit_outbox (id, user_id, project_id, tool, endpoint, next_attempt_at, created_at)
         SELECT value ->> 'id', value ->> 'user', value ->> 'project', 'grep', 'project', ?2, ?2
           FROM json_each(?1)`,
      )
        .bind(JSON.stringify(burst), Date.now())
        .run();
    } else if (roll < 0.8) {
      for (const handle of open.splice(0, Math.ceil(pick * 10))) {
        const outcome = pick < 0.5 ? { status: "ok" as const } : { status: "error" as const };
        if (version === "current") {
          await finishAudit({ DB: env.DB, AUDIT_STREAM: { send } }, handle, outcome);
          continue;
        }
        await env.DB.prepare(
          `UPDATE audit_outbox SET status = ?1, duration_ms = ?2, ready_at = ?3,
                  next_attempt_at = ?3, last_error = NULL WHERE id = ?4 AND accepted_at IS NULL`,
        )
          .bind(outcome.status, Date.now() - handle.startedAt, Date.now(), handle.id)
          .run();
        await previousFlush(send).catch(() => undefined);
      }
    } else if (roll < 0.86) {
      up = !up;
    } else if (roll < 0.9) {
      const project = `prj_${Math.floor(pick * 9)}`;
      for (const row of await rows(`project_id = '${project}'`)) deleted.add(row.id);
      await env.DB.prepare("DELETE FROM audit_outbox WHERE project_id = ?1").bind(project).run();
    } else if (roll < 0.94) {
      // A sweep that died after its claim.
      await env.DB.prepare(
        `UPDATE audit_outbox SET lease_token = 'died', lease_until = ?1
          WHERE accepted_at IS NULL AND status IS NOT NULL AND lease_token IS NULL AND rowid % 4 = 0`,
      )
        .bind(Date.now() + MINUTE)
        .run();
    } else {
      open.splice(0, 2);
    }
    vi.setSystemTime(Date.now() + Math.floor(next() * 3 * MINUTE));
  };

  for (let index = 0; index < STEPS; index += 1) {
    await step();
    if (index % 3 === 0) await runSweep().catch(() => undefined);
  }

  // The stream is back for good. Two rounds more than it takes, so that a row
  // delivered again would show, or until nothing arrived for over an hour, the
  // longest a row backs off.
  up = true;
  for (let round = 0, done = 0, quiet = 0; round < 90 && done < 2 && quiet < 14; round += 1) {
    vi.setSystemTime(Date.now() + 5 * MINUTE);
    const arrived = accepted.length;
    await runSweep().catch(() => undefined);
    quiet = accepted.length > arrived ? 0 : quiet + 1;
    const waiting = await rows("accepted_at IS NULL");
    done = waiting.every((row) => refused.has(row.id)) ? done + 1 : 0;
  }

  const sends = new Map<string, number>();
  for (const id of batches.flat()) sends.set(id, (sends.get(id) ?? 0) + 1);
  const left = await rows();
  // Every row in the outbox was tried exactly as often as it says.
  for (const row of left) expect([row.id, row.attempts]).toEqual([row.id, sends.get(row.id) ?? 0]);
  for (const id of refused)
    deleted.has(id) || expect(accepted.some((e) => e.id === id)).toBe(false);
  return {
    payloads: new Map(accepted.map((event) => [event.id, event])),
    sends,
    started,
    deleted,
    left,
  };
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["Date"], now: START });
  // Refusals are the point here, and each one is logged.
  vi.spyOn(console, "error").mockImplementation(() => undefined);
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const survivors = ({ started, deleted }: Outcome) => [...started].filter((id) => !deleted.has(id));

// These seeds were picked because each one alone notices the faults that were
// planted in the sweep to test this test.
it.each([5, 8, 9, 17, 20, 21])(
  "delivers what the previous flush did, seed %i",
  async (seed) => {
    const before = await play(seed, "previous", 0);
    const after = await play(seed, "current", 0);
    expect(after.started).toEqual(before.started);

    for (const outcome of [before, after]) {
      // Nothing lost: what was not deleted while waiting arrived, and stayed on
      // record until its grace ended.
      expect(survivors(outcome).filter((id) => !outcome.payloads.has(id))).toEqual([]);
      expect(outcome.left.filter((row) => row.accepted_at === null)).toEqual([]);
      expect(outcome.left.map((row) => row.id).sort()).toEqual(survivors(outcome).sort());
    }
    for (const id of survivors(after)) {
      const [was, is] = [before.payloads.get(id), after.payloads.get(id)];
      // A call still open after 15 minutes is delivered as incomplete, and what
      // it reports later only counts while that row waits. It waits less now.
      if (is?.error_code === "AUDIT_INCOMPLETE") {
        expect(was).toMatchObject({
          id,
          error_code: "AUDIT_INCOMPLETE",
          created_at: is.created_at,
        });
      } else {
        expect(is).toEqual(was);
      }
    }
  },
  SLOW_D1,
);

it.each([11, 12, 13])(
  "holds back only the refused rows, seed %i",
  async (seed) => {
    const before = await play(seed, "previous", 3);
    const after = await play(seed, "current", 3);
    const missing = survivors(after).filter((id) => !after.payloads.has(id));
    expect(after.left.filter((row) => row.accepted_at === null).map((row) => row.id)).toEqual(
      missing,
    );
    expect(missing.length).toBeLessThanOrEqual(3);
    const missed = survivors(before).filter((id) => !before.payloads.has(id));
    expect(missed.length).toBeGreaterThanOrEqual(missing.length);
    for (const row of after.left) {
      if (row.accepted_at !== null) continue;
      expect(row.next_attempt_at).toBeLessThanOrEqual(Date.now() + HOUR);
    }
  },
  SLOW_D1,
);
