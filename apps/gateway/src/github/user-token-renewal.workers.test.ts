import { env } from "cloudflare:test";
import { eq } from "drizzle-orm";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { decryptSecret } from "../cloud/credentials.js";
import { db, schema } from "../db/client.js";
import { LEASE_MS } from "../renewal-lease.js";
import {
  type Asked,
  authorize,
  CLOUD_CREDENTIALS_KEY,
  call,
  envOn,
  fakeGitHub,
  tokenOf,
} from "./fixtures.js";
import { replaceOutbound } from "./outbound.js";
import {
  LINKED,
  github as repository,
  restoreGitHub,
  seed,
  testEnv,
  USER as VIEWER,
} from "./pull-requests/routes-fixtures.js";
import { currentUserToken, hasUserToken, storeUserTokens, userFetch } from "./user-token.js";

/** Several requests of one person whose token has to be renewed. */

const USER = "usr_github_renewal";
const TOKENS = "https://github.com/login/oauth/access_token";
const ANYTHING = "https://api.github.com/user";

beforeEach(async () => {
  await db(env).delete(schema.users).where(eq(schema.users.id, USER)).run();
  await db(env).insert(schema.users).values({ id: USER, email: "renewal@example.com" }).run();
});
afterEach(() => {
  restoreGitHub();
  vi.restoreAllMocks();
});

const connect = (expiresIn = 60, userId = USER) =>
  authorize(userId, { accessToken: "access 1", expiresIn, refreshToken: "refresh 1" });

async function kept(userId = USER) {
  const row = await db(env)
    .select()
    .from(schema.githubUserTokens)
    .where(eq(schema.githubUserTokens.userId, userId))
    .get();
  const open = (text: string | null | undefined) =>
    text ? decryptSecret(CLOUD_CREDENTIALS_KEY, text) : null;
  return [await open(row?.accessCiphertext), await open(row?.refreshCiphertext)];
}

const leases = () => db(env).select().from(schema.tokenRenewals).all();

/** How a promise ended: its value, or the name of what it threw. */
const ended = <T>(promise: Promise<T>) =>
  promise.then(
    (value) => value,
    (error: Error) => error.name,
  );

/**
 * GitHub's tokens as its documentation has them: a refresh token is good once,
 * and using it ends the access token that came with it at once. `granting`
 * holds the answer back, for what happens meanwhile.
 */
function tokens(granting: () => Promise<unknown> = async () => undefined) {
  let pair = 1;
  let renewals = 0;
  const fake = fakeGitHub(async (asked: Asked) => {
    if (asked.url !== TOKENS) {
      const good = asked.headers.get("Authorization") === `Bearer access ${pair}`;
      return Response.json({ login: "octocat", body: asked.body }, { status: good ? 200 : 401 });
    }
    renewals += 1;
    if ((asked.body as { refresh_token: string }).refresh_token !== `refresh ${pair}`) {
      return Response.json({ error: "bad_refresh_token" });
    }
    pair += 1;
    const granted = pair;
    await granting();
    return Response.json({
      access_token: `access ${granted}`,
      refresh_token: `refresh ${granted}`,
      expires_in: 28_800,
    });
  });
  return { ...fake, renewals: () => renewals };
}

/** Lets time pass for whoever waits, until the test says it is enough. */
function held() {
  let release = () => {};
  const until = new Promise<void>((resolve) => {
    release = resolve;
  });
  return { until: () => until, release };
}

const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

describe("a token that several requests need renewed", () => {
  it("is renewed by one of them, and all of them get the new one", async () => {
    await connect();
    const answer = held();
    const { fetcher, renewals } = tokens(answer.until);
    const on = await envOn();
    const requests = Array.from({ length: 4 }, () => currentUserToken(on, USER, fetcher));
    await vi.waitFor(() => expect(renewals()).toBe(1));
    await pause(200);
    answer.release();
    const got = await Promise.all(requests);
    expect(got.map(({ token }) => token)).toEqual(Array(4).fill("access 2"));
    expect(renewals()).toBe(1);
    expect(await kept()).toEqual(["access 2", "refresh 2"]);
    expect(await leases()).toEqual([]);
  });

  it("is renewed by one of two isolates", async () => {
    await connect();
    vi.resetModules();
    const elsewhere = await import("./user-token.js");
    expect(elsewhere.currentUserToken).not.toBe(currentUserToken);
    const answer = held();
    const { fetcher, renewals } = tokens(answer.until);
    const on = await envOn();
    const here = ended(currentUserToken(on, USER, fetcher));
    await vi.waitFor(() => expect(renewals()).toBe(1));
    const there = ended(elsewhere.currentUserToken(on, USER, fetcher));
    await pause(200);
    answer.release();
    expect(await here).toMatchObject({ token: "access 2" });
    expect(await there).toMatchObject({ token: "access 2" });
    expect(renewals()).toBe(1);
  });

  it("is renewed once by a page that asks GitHub for several things", async () => {
    await seed();
    for (const path of [`${LINKED}?branch=feature`, `${LINKED}/7/conversation`]) {
      await connect(60, VIEWER);
      const { fetcher, renewals } = tokens(() => pause(100));
      const page = repository();
      replaceOutbound(async (input, init) => {
        const request = new Request(input, init);
        if (request.url === TOKENS) return fetcher(request);
        // This GitHub answers one token only, which the new one stands for.
        if (request.headers.get("Authorization") === "Bearer access 2") {
          request.headers.set("Authorization", `Bearer ${tokenOf(VIEWER)}`);
        }
        return page.fetcher(request);
      });
      const response = await call(path, { userId: VIEWER, env: await testEnv() });
      expect(response.status).toBe(200);
      expect(renewals()).toBe(1);
      expect(await kept(VIEWER)).toEqual(["access 2", "refresh 2"]);
    }
  });

  it("is not taken away by a request that GitHub refused meanwhile", async () => {
    // Ends in an hour, so the first request sends it as it is.
    await connect(3_600);
    const answer = held();
    const { fetcher, renewals } = tokens(answer.until);
    const on = await envOn();
    // Another request renews it, for a reason of its own.
    const renewing = currentUserToken(on, USER, fetcher, Date.now() + 3_600_000);
    await vi.waitFor(() => expect(renewals()).toBe(1));
    const body = JSON.stringify({ title: "sent again" });
    const asking = userFetch(on, USER, ANYTHING, fetcher, { method: "PATCH", body });
    await pause(200);
    expect(await hasUserToken(env, USER)).toBe(true);
    answer.release();
    const response = await asking;
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({ body: { title: "sent again" } });
    expect((await renewing).token).toBe("access 2");
    expect(renewals()).toBe(1);
  });
});

describe("a renewal that does not go well", () => {
  it.each([
    ["500", () => Response.json({}, { status: 500 })],
    ["429", () => Response.json({}, { status: 429 })],
    ["403", () => Response.json({}, { status: 403 })],
    ["an error it did not name before", () => Response.json({ error: "try_later" })],
    ["a body that is not a grant", () => Response.json({})],
    [
      "nothing",
      () => {
        throw new TypeError("connection lost");
      },
    ],
  ])("keeps the connection when GitHub answers %s", async (_name, answer) => {
    await connect();
    const { fetcher } = fakeGitHub(answer);
    const on = await envOn();
    const both = [currentUserToken(on, USER, fetcher), currentUserToken(on, USER, fetcher)];
    expect(await Promise.all(both.map(ended))).toEqual(["GitHubError", "GitHubError"]);
    expect(await kept()).toEqual(["access 1", "refresh 1"]);
    expect((await currentUserToken(on, USER, tokens().fetcher)).token).toBe("access 2");
  });

  it("ends the connection of a person who revoked it, and asks GitHub once", async () => {
    await connect(3_600);
    const { fetcher, asked } = fakeGitHub(({ url }) =>
      url === TOKENS
        ? Response.json({ error: "bad_refresh_token" })
        : Response.json({}, { status: 401 }),
    );
    const on = await envOn();
    const all = Array.from({ length: 3 }, () => ended(userFetch(on, USER, ANYTHING, fetcher)));
    expect(await Promise.all(all)).toEqual(Array(3).fill("GitHubReconnectError"));
    expect(asked.filter(({ url }) => url === TOKENS)).toHaveLength(1);
    expect(await kept()).toEqual([null, null]);
  });

  it("is taken over from a holder that died, once its lease has ended", async () => {
    await connect();
    const lease = (ms: number) => ({
      userId: USER,
      provider: "github",
      owner: "somebody",
      expiresAt: new Date(Date.now() + ms),
    });
    await db(env).insert(schema.tokenRenewals).values(lease(400)).run();
    const { fetcher, renewals } = tokens();
    const waiting = currentUserToken(await envOn(), USER, fetcher);
    await pause(150);
    expect(renewals()).toBe(0);
    expect((await waiting).token).toBe("access 2");
    expect(await leases()).toEqual([]);
  });

  it("is waited for only so long, and the connection stays", async () => {
    await connect();
    const expiresAt = new Date(Date.now() + 100 * LEASE_MS);
    await db(env)
      .insert(schema.tokenRenewals)
      .values({ userId: USER, provider: "github", owner: "somebody", expiresAt })
      .run();
    const real = Date.now.bind(Date);
    let later = 0;
    vi.spyOn(Date, "now").mockImplementation(() => {
      later += 3_000;
      return real() + later;
    });
    const { fetcher, asked } = tokens();
    expect(await ended(currentUserToken(await envOn(), USER, fetcher))).toBe("GitHubError");
    expect(asked).toEqual([]);
    expect(await kept()).toEqual(["access 1", "refresh 1"]);
  });

  it("does not end the connection when its lease ran out before GitHub refused", async () => {
    await connect();
    const { fetcher } = fakeGitHub(async () => {
      await db(env).update(schema.tokenRenewals).set({ owner: "somebody else" }).run();
      return Response.json({ error: "bad_refresh_token" });
    });
    expect(await ended(currentUserToken(await envOn(), USER, fetcher))).toBe("GitHubError");
    expect(await kept()).toEqual(["access 1", "refresh 1"]);
    await db(env).delete(schema.tokenRenewals).run();
  });

  it("stores what GitHub granted although the database failed twice", async () => {
    await connect();
    const on = await envOn();
    let failures = 2;
    const failing = new Proxy(env.DB, {
      get(target, name) {
        if (name !== "prepare") return Reflect.get(target, name).bind?.(target);
        return (query: string) => {
          if (query.startsWith('update "github_user_tokens"') && failures > 0) {
            failures -= 1;
            throw new Error("D1 is not there");
          }
          return target.prepare(query);
        };
      },
    });
    const { fetcher } = tokens();
    const got = await currentUserToken({ ...on, DB: failing }, USER, fetcher);
    expect(got.token).toBe("access 2");
    expect(failures).toBe(0);
    expect(await kept()).toEqual(["access 2", "refresh 2"]);
  });

  it.each(["renews", "forgets", "connects"])(
    "says only that it could not be done when the database fails while it %s",
    async (what) => {
      await connect();
      const on = { ...(await envOn()), DB: failingWrites() };
      const refusing = fakeGitHub(() => Response.json({ error: "bad_refresh_token" }));
      const asked = {
        renews: () => currentUserToken(on, USER, tokens().fetcher),
        forgets: () => currentUserToken(on, USER, refusing.fetcher),
        connects: () =>
          storeUserTokens(
            on,
            { credentialsKey: CLOUD_CREDENTIALS_KEY },
            USER,
            { login: "octocat", id: 1 },
            { accessToken: "access 9", expiresIn: 60, refreshToken: "refresh 9" },
          ),
      }[what as "renews"];
      const error = await asked().then(
        () => null,
        (thrown: Error) => thrown,
      );
      expect(error).toMatchObject({ name: "GitHubError", status: 502 });
      expect(error?.cause).toBeUndefined();
      expect(`${error?.message}${error?.stack}`).not.toMatch(/v1\.|Failed query/);
      expect(await kept()).toEqual(["access 1", "refresh 1"]);
    },
  );
});

/** A database that refuses every write of a person's tokens, as D1 does: when it is run. */
function failingWrites(): D1Database {
  return new Proxy(env.DB, {
    get(target, name) {
      if (name !== "prepare") return Reflect.get(target, name).bind?.(target);
      return (query: string) => {
        const statement = target.prepare(query);
        if (!/^(insert into|update) "github_user_tokens"/.test(query)) return statement;
        const refused = { run: () => Promise.reject(new Error("D1_ERROR: not now")) };
        return { bind: () => refused, ...refused };
      };
    },
  });
}
