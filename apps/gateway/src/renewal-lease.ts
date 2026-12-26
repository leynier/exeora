import { waitUntil } from "cloudflare:workers";
import { and, eq, exists, gt, lte, type SQL, sql } from "drizzle-orm";
import { db, schema } from "./db/client.js";

/**
 * One renewal of a person's token at a time, across every isolate.
 *
 * A refresh token that is good once can be presented by one request only, and
 * what it was traded for exists nowhere else until it is stored. So whoever
 * renews takes a lease in D1 first, and everybody else waits for what it
 * stores. The lease has an end, for a holder that dies with it.
 */

/** Longer than a provider is given to answer, and time to store the answer. */
export const LEASE_MS = 30_000;
/** How long a request waits for the renewal of another one. `git` and `gh` give up at 15 s. */
export const WAIT_MS = 12_000;
const FIRST_LOOK_MS = 50;
const LAST_LOOK_MS = 500;

export interface Renewal<T> {
  /** What is stored, when it needs no renewal. Null when it does. */
  stored: () => Promise<T | null>;
  /**
   * Renews and stores, with the lease in hand. `leased` holds in a write for
   * as long as the lease does, for the one that gives the token up.
   */
  renew: (leased: SQL) => Promise<T>;
  /** Said to a request that waited for as long as it could. */
  late: () => Error;
}

/** What is stored once nobody is renewing it, by this request or by another. */
export async function renewedOnce<T>(
  env: Pick<Env, "DB">,
  userId: string,
  provider: string,
  renewal: Renewal<T>,
): Promise<T> {
  const until = Date.now() + WAIT_MS;
  for (let pause = FIRST_LOOK_MS; ; pause = Math.min(pause * 2, LAST_LOOK_MS)) {
    const owner = await take(env, userId, provider);
    if (owner !== null) {
      const work = underLease(env, owner, renewal);
      // The person may leave while the provider answers, and what it answers
      // is good once: it is stored whoever is still there to be told.
      waitUntil(work.catch(() => undefined));
      return work;
    }
    await new Promise((resolve) => setTimeout(resolve, pause));
    const stored = await renewal.stored();
    if (stored !== null) return stored;
    if (Date.now() >= until) throw renewal.late();
  }
}

async function underLease<T>(env: Pick<Env, "DB">, owner: string, renewal: Renewal<T>): Promise<T> {
  try {
    // Somebody may have renewed it between the last look and the lease.
    return (await renewal.stored()) ?? (await renewal.renew(leasedTo(env, owner)));
  } finally {
    await db(env)
      .delete(schema.tokenRenewals)
      .where(eq(schema.tokenRenewals.owner, owner))
      .run()
      // It ends by itself.
      .catch(() => undefined);
  }
}

/** The lease, or null while somebody else has it. One statement, so one winner. */
async function take(env: Pick<Env, "DB">, userId: string, provider: string) {
  const now = Date.now();
  const owner = crypto.randomUUID();
  const values = { owner, expiresAt: new Date(now + LEASE_MS) };
  const taken = await db(env)
    .insert(schema.tokenRenewals)
    .values({ userId, provider, ...values })
    .onConflictDoUpdate({
      target: [schema.tokenRenewals.userId, schema.tokenRenewals.provider],
      set: values,
      setWhere: lte(schema.tokenRenewals.expiresAt, new Date(now)),
    })
    .returning({ owner: schema.tokenRenewals.owner })
    .get();
  return taken ? owner : null;
}

function leasedTo(env: Pick<Env, "DB">, owner: string): SQL {
  return exists(
    db(env)
      .select({ one: sql`1` })
      .from(schema.tokenRenewals)
      .where(
        and(
          eq(schema.tokenRenewals.owner, owner),
          gt(schema.tokenRenewals.expiresAt, sql`(unixepoch('subsec') * 1000)`),
        ),
      ),
  );
}
