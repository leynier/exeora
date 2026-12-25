import { env } from "cloudflare:test";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { beginAudit, finishAudit, flushAuditOutbox } from "./audit.js";
import {
  backlog,
  countingDatabase,
  HOUR,
  MINUTE,
  previousSweep,
  rows,
  START,
  stream,
  sweep,
} from "./audit-outbox-fixtures.js";

const wait = (ms: number) => vi.setSystemTime(Date.now() + ms);
const down = () => stream(() => true);
/** A slow runner takes ten times what a desktop does. */
const SLOW_D1 = 30_000;

const call = {
  userId: "usr_1",
  projectId: "prj_1",
  tool: "read_file",
  endpoint: "account" as const,
  caller: { clientId: undefined, clientName: undefined, mcp: undefined },
};

beforeEach(async () => {
  vi.useFakeTimers({ toFake: ["Date"], now: START });
  await env.DB.prepare("DELETE FROM audit_outbox").run();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("what draining the outbox costs", () => {
  it("costs no more than before when there is nothing to deliver", async () => {
    // Acknowledged and unfinished rows are there on a normal day too.
    await backlog(40);
    await env.DB.prepare(
      `UPDATE audit_outbox SET accepted_at = ?1, created_at = ?1, next_attempt_at = ?1,
              status = CASE WHEN rowid % 2 THEN 'ok' END`,
    )
      .bind(START)
      .run();
    await env.DB.prepare("UPDATE audit_outbox SET accepted_at = NULL WHERE status IS NULL").run();
    const { send } = stream();
    const before = countingDatabase();
    expect(await previousSweep(send, before.DB)).toBe(0);
    const after = countingDatabase();
    expect(await sweep(send, after.DB)).toBe(0);
    expect(after.cost.queries).toBe(before.cost.queries);
    expect(after.cost.read).toBeLessThanOrEqual(before.cost.read);
    expect(after.cost.written).toBe(0);
    expect(send).not.toHaveBeenCalled();
  });

  it("reads per row delivered, not per row waiting", async () => {
    const { DB, cost } = countingDatabase();
    await backlog(3_000);
    expect(await sweep(down().send, DB).catch(() => "refused")).toBe("refused");
    const refused = cost.read;
    expect(refused).toBeLessThan(500);

    wait(HOUR);
    cost.read = 0;
    const { ids, send } = stream();
    expect(await sweep(send, DB)).toBe(3_000);
    expect(new Set(ids()).size).toBe(3_000);
    expect(ids()).toHaveLength(3_000);
    expect(cost.read).toBeLessThan(3_000 * 10);
  });

  it("costs a call that finishes during an outage the same with any backlog", async () => {
    const costs = [];
    for (const waiting of [0, 2_000]) {
      await env.DB.prepare("DELETE FROM audit_outbox").run();
      await backlog(waiting);
      const { batches, send } = down();
      const handle = await beginAudit({ DB: env.DB }, call);
      const { DB, cost } = countingDatabase();
      await finishAudit({ DB, AUDIT_STREAM: { send } }, handle, { status: "ok" });
      expect(batches).toEqual([[handle.id]]);
      costs.push(cost);
    }
    expect(costs[1]).toEqual(costs[0]);
    expect(costs[0]?.queries).toBe(3);
    expect(costs[0]?.read).toBeLessThan(10);
  });

  it("keeps the largest batch within what a stream and a statement take", async () => {
    await backlog(120, { clientName: "n".repeat(64 * 1024) });
    const { send, batches } = stream();
    expect(await sweep(send)).toBe(120);
    expect(Math.max(...batches.map((batch) => batch.length))).toBe(50);
    for (const [events] of send.mock.calls) {
      expect(JSON.stringify(events).length).toBeLessThan(5_000_000);
    }
  });

  it("removes acknowledged rows after a day, in pieces, and nothing else", async () => {
    await backlog(2_500, { prefix: "old_" });
    await backlog(3, { prefix: "recent_" });
    await backlog(2, { prefix: "waiting_" });
    await env.DB.prepare(
      `UPDATE audit_outbox SET accepted_at = ?1 - CASE WHEN id LIKE 'old%' THEN ?2 ELSE ?3 END
        WHERE id NOT LIKE 'waiting%'`,
    )
      .bind(START, 25 * HOUR, 23 * HOUR)
      .run();
    await env.DB.prepare(
      "UPDATE audit_outbox SET next_attempt_at = ?1, created_at = 0 WHERE id LIKE 'waiting%'",
    )
      .bind(START + HOUR)
      .run();
    const { DB, cost } = countingDatabase();
    await sweep(stream().send, DB);
    expect((await rows()).map((row) => row.id)).toEqual([
      "recent_1",
      "recent_2",
      "recent_3",
      "waiting_1",
      "waiting_2",
    ]);
    expect(cost.queries).toBe(2 + 3);
  });
});

describe("refusals", () => {
  it("sends once and stops while the stream is down", async () => {
    await backlog(200);
    const { send, batches } = down();
    await expect(sweep(send)).rejects.toThrow("refused");
    expect(batches).toHaveLength(1);

    const tried = await rows("attempts > 0");
    expect(tried.map((row) => row.id).sort()).toEqual([...(batches[0] ?? [])].sort());
    for (const row of tried) {
      expect(row).toMatchObject({
        attempts: 1,
        accepted_at: null,
        next_attempt_at: START + 2_000,
        lease_token: null,
        lease_until: null,
        last_error: "refused",
      });
    }
    // Backed off, so an immediate sweep takes the ones behind them.
    await expect(sweep(send)).rejects.toThrow("refused");
    expect(batches[1]?.some((id) => batches[0]?.includes(id))).toBe(false);
  });

  it("keeps what was delivered and stops soon when the stream fails halfway", async () => {
    await backlog(200);
    let up = true;
    const { send, batches, ids } = stream(() => !up);
    const answer = send.getMockImplementation();
    send.mockImplementation(async (events) => {
      if (batches.length === 2) up = false;
      await answer?.(events);
    });
    await expect(sweep(send)).rejects.toThrow("refused");
    expect(batches.map((batch) => batch.length)).toEqual([50, 50, 50, 1, 1]);
    expect(await rows("accepted_at IS NOT NULL")).toHaveLength(100);
    expect(await rows("accepted_at IS NULL AND attempts = 1")).toHaveLength(52);
    expect(await rows("accepted_at IS NULL AND attempts = 0")).toHaveLength(48);

    send.mockImplementation(answer as typeof send);
    up = true;
    wait(5 * MINUTE);
    expect(await sweep(send)).toBe(100);
    expect(ids()).toHaveLength(200);
    expect(new Set(ids()).size).toBe(200);
  });

  it("sends a few single rows and stops while the stream stays down", async () => {
    await backlog(200, { attempts: 12 });
    const { send, batches } = down();
    for (let round = 1; round <= 12; round += 1) {
      await expect(sweep(send)).rejects.toThrow("refused");
      expect(batches).toHaveLength(3 * round);
      wait(5 * MINUTE);
    }
    expect(new Set(batches.map((batch) => batch.length))).toEqual(new Set([1]));
    // Every attempt that is counted was a send.
    const tried = (await rows()).reduce((sum, row) => sum + row.attempts - 12, 0);
    expect(tried).toBe(batches.length);
  });

  it.each([1, 12, 40])(
    "lets good rows pass %i that are refused for ever",
    async (bad) => {
      await backlog(bad, { prefix: "bad_", attempts: 12 });
      await env.DB.prepare(
        "UPDATE audit_outbox SET next_attempt_at = ?1 + (rowid * 7919 % 3600) * 1000",
      )
        .bind(START)
        .run();
      // One that was acknowledged long ago: cleaning up goes on as well.
      await backlog(1, { prefix: "old_" });
      await env.DB.prepare("UPDATE audit_outbox SET accepted_at = 0 WHERE id = 'old_1'").run();

      const { send, batches, ids } = stream((batch) => batch.some((id) => id.startsWith("bad_")));
      for (let round = 0; round < 24; round += 1) {
        await env.DB.prepare(
          `INSERT INTO audit_outbox (id, user_id, project_id, tool, status, duration_ms, endpoint,
                                   ready_at, next_attempt_at, created_at)
         SELECT 'good_' || ?1 || '_' || value, 'usr_1', 'prj_1', 'grep', 'ok', 1, 'project', ?2, ?2, ?2
           FROM json_each('[1,2,3,4,5]')`,
        )
          .bind(round, Date.now())
          .run();
        const had = batches.length;
        await sweep(send).catch(() => undefined);
        expect(batches.length - had).toBeLessThanOrEqual(40);
        // Nothing waits for more than the next sweep.
        const late = await rows(
          `id LIKE 'good%' AND accepted_at IS NULL AND created_at <= ${Date.now() - 10 * MINUTE}`,
        );
        expect(late).toEqual([]);
        wait(5 * MINUTE);
      }
      expect(new Set(ids()).size).toBe(ids().length);
      expect(await rows("id = 'old_1'")).toEqual([]);
      const refused = await rows("id LIKE 'bad%'");
      expect(refused).toHaveLength(bad);
      // Each is still tried, about once an hour.
      for (const row of refused) {
        expect(row.accepted_at).toBeNull();
        expect(row.attempts).toBeGreaterThan(12);
        expect(row.attempts).toBeLessThan(12 + 18);
      }
    },
    SLOW_D1,
  );

  it.each([1, 12, 40])(
    "finds %i refused rows among those of an outage",
    async (bad) => {
      await backlog(bad, { prefix: "bad_", attempts: 12, sameTime: true });
      await backlog(500, { prefix: "good_", attempts: 12, sameTime: true });
      const { send, ids } = stream((batch) => batch.some((id) => id.startsWith("bad_")));
      // One hour, the longest a refused row backs off.
      for (let round = 0; round < 12; round += 1) {
        await sweep(send).catch(() => undefined);
        wait(5 * MINUTE);
      }
      // Which rows arrive first is left to chance, so with many refused ones this
      // keeps well below what is usual, and the rest still waits for its turn.
      expect(ids().length).toBeGreaterThan(bad === 40 ? 300 : 450);
      expect(new Set(ids()).size).toBe(ids().length);
      const waiting = await rows("id LIKE 'good%' AND accepted_at IS NULL");
      expect(ids().length + waiting.length).toBe(500);
    },
    SLOW_D1,
  );

  it.each([1, 7, 25, 60])("delivers every other row when row %i is refused", async (bad) => {
    await backlog(60, { sameTime: true });
    const { send, batches, ids } = stream((batch) => batch.includes(`call_${bad}`));
    let sweeps = 0;
    while (ids().length < 59 && sweeps < 60) {
      await sweep(send).catch(() => undefined);
      sweeps += 1;
      wait(5 * MINUTE);
    }
    expect(new Set(ids()).size).toBe(59);
    expect(ids()).toHaveLength(59);

    // It is still retried, and later rows it takes along are free of it as
    // soon as its longest delay has passed.
    await backlog(10, { prefix: "later_" });
    wait(2 * HOUR);
    for (let round = 0; round < 14; round += 1) {
      await sweep(send).catch(() => undefined);
      wait(5 * MINUTE);
    }
    expect(ids().filter((id) => id.startsWith("later_"))).toHaveLength(10);
    const [left] = await rows("accepted_at IS NULL");
    expect(left?.id).toBe(`call_${bad}`);
    expect(left?.attempts).toBe(batches.filter((batch) => batch.includes(`call_${bad}`)).length);
  });

  it("leaves the rows alone when the configured schema version is wrong", async () => {
    await backlog(3);
    const { send } = stream();
    const wrong = { DB: env.DB, AUDIT_STREAM: { send }, AUDIT_SCHEMA_VERSION: "3" };
    await expect(flushAuditOutbox(wrong)).rejects.toThrow("AUDIT_SCHEMA_VERSION");
    expect(send).not.toHaveBeenCalled();
    expect(await rows("attempts = 0 AND lease_token IS NULL")).toHaveLength(3);
  });

  it("drains rows an outage refused many times at full size", async () => {
    await backlog(1_000, { attempts: 12 });
    const { send, batches } = stream();
    expect(await sweep(send)).toBe(1_000);
    expect(batches.map((batch) => batch.length).slice(0, 8)).toEqual([1, 2, 4, 8, 16, 32, 50, 50]);
  });
});

describe("overlap and interruption", () => {
  it("never delivers a row twice when sweeps and calls overlap", async () => {
    await backlog(700);
    const handles = await Promise.all([1, 2, 3].map(() => beginAudit({ DB: env.DB }, call)));
    const { send, ids } = stream();
    await Promise.all([
      sweep(send),
      sweep(send),
      ...handles.map((handle) =>
        finishAudit({ DB: env.DB, AUDIT_STREAM: { send } }, handle, { status: "ok" }),
      ),
    ]);
    expect(ids()).toHaveLength(703);
    expect(new Set(ids()).size).toBe(703);
    expect(await rows("accepted_at IS NULL OR attempts <> 1")).toEqual([]);
  });

  it("retries a batch whose sweep died, once its lease has expired", async () => {
    await backlog(80);
    // Dies between the claim and the answer of the stream: nothing is settled.
    const died = stream();
    died.send.mockImplementationOnce(() => new Promise(() => undefined));
    void sweep(died.send);
    await vi.waitFor(() => expect(died.send).toHaveBeenCalled());
    const held = await rows("lease_token IS NOT NULL");
    expect(held).toHaveLength(50);

    const { send, ids } = stream();
    vi.setSystemTime((held[0]?.lease_until ?? 0) - 1);
    expect(await sweep(send)).toBe(30);
    wait(1);
    expect(await sweep(send)).toBe(50);
    expect(new Set(ids()).size).toBe(80);
    expect(await rows("attempts = 2 AND accepted_at IS NOT NULL")).toHaveLength(50);
  });

  it("retries a batch that was sent but never acknowledged in D1", async () => {
    await backlog(60);
    const { send, ids } = stream();
    const { DB } = countingDatabase((sql) => /SET (accepted_at|next_attempt_at)/.test(sql));
    await expect(sweep(send, DB)).rejects.toThrow("D1 is unavailable");
    expect(ids()).toHaveLength(50);
    expect(await rows("accepted_at IS NOT NULL")).toEqual([]);

    wait(MINUTE);
    expect(await sweep(send)).toBe(60);
    expect(ids()).toHaveLength(110);
    expect(new Set(ids()).size).toBe(60);
  });

  it("leaves a row alone after another sweep took over its lease", async () => {
    await backlog(10);
    let answer: (error: Error) => void = () => undefined;
    const slow = stream();
    slow.send.mockImplementationOnce(
      () =>
        new Promise((_, reject) => {
          answer = reject;
        }),
    );
    const first = sweep(slow.send);
    await vi.waitFor(() => expect(slow.send).toHaveBeenCalled());

    wait(MINUTE);
    expect(await sweep(stream().send)).toBe(10);
    answer(new Error("too late"));
    await expect(first).rejects.toThrow("too late");
    expect(await rows("accepted_at IS NOT NULL AND last_error IS NULL")).toHaveLength(10);
  });

  it("does not deliver rows of an account or a project deleted meanwhile", async () => {
    await backlog(300);
    const { send, accepted } = stream();
    let deletedAt = 0;
    send.mockImplementation(async (events) => {
      accepted.push(...(events as typeof accepted));
      if (deletedAt > 0) return;
      deletedAt = accepted.length;
      await env.DB.prepare(
        "DELETE FROM audit_outbox WHERE user_id = 'usr_1' OR project_id = 'prj_2'",
      ).run();
    });
    await sweep(send);
    const late = accepted.slice(deletedAt);
    expect(late.length).toBeGreaterThan(0);
    expect(late.filter((e) => e.user_id === "usr_1" || e.project_id === "prj_2")).toEqual([]);
    expect(await rows("accepted_at IS NULL")).toEqual([]);
    expect(await rows("user_id = 'usr_1' OR project_id = 'prj_2'")).toEqual([]);
  });

  it("stops claiming when its time is spent", async () => {
    await backlog(500);
    const { send, batches } = stream();
    const answer = send.getMockImplementation();
    send.mockImplementation(async (events) => {
      wait(50_000);
      await answer?.(events);
    });
    expect(await sweep(send)).toBe(150);
    expect(batches).toHaveLength(3);
    expect(await rows("accepted_at IS NULL AND attempts = 0")).toHaveLength(350);
    expect(await rows("lease_token IS NOT NULL")).toEqual([]);
  });
});
