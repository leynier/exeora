import { env } from "cloudflare:test";
import { and, eq } from "drizzle-orm";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { decryptSecret } from "../cloud/credentials.js";
import { db, schema } from "../db/client.js";
import type { AiProviderId } from "../db/schema-ai.js";
import { LEASE_MS } from "../renewal-lease.js";
import { current, forgetCredential, storeCredential } from "./credentials.js";
import { type Asked, aiOn, CREDENTIALS_KEY, fakeProvider, seedUser } from "./fixtures.js";
import { deleteLogin, storeLogin } from "./logins.js";
import { REQUEST_TIMEOUT_MS } from "./providers/http.js";
import { openai } from "./providers/openai.js";
import { xai } from "./providers/xai.js";

/** What becomes of a link when its token is renewed: by many at once, and when it goes wrong. */

const USER = "usr_ai_renewal";
const KEY = { credentialsKey: CREDENTIALS_KEY };
const HOUR = 3_600_000;

beforeEach(async () => {
  await seedUser(USER);
});
afterEach(() => {
  vi.resetModules();
});

const link = (provider: AiProviderId, now: number) =>
  storeCredential(env, KEY, USER, provider, "oauth", {
    access: "at_1",
    refresh: "rt_1",
    expiresAt: now + 60_000,
  });

async function kept(provider: AiProviderId) {
  const row = await db(env)
    .select()
    .from(schema.aiProviders)
    .where(and(eq(schema.aiProviders.userId, USER), eq(schema.aiProviders.provider, provider)))
    .get();
  if (!row) return null;
  return {
    access: await decryptSecret(CREDENTIALS_KEY, row.accessCiphertext),
    refresh: row.refreshCiphertext && (await decryptSecret(CREDENTIALS_KEY, row.refreshCiphertext)),
  };
}

const DISCOVERY = {
  issuer: "https://auth.x.ai",
  device_authorization_endpoint: "https://auth.x.ai/device",
  token_endpoint: "https://auth.x.ai/token",
};
const isToken = (asked: Asked) =>
  asked.url === "https://auth.openai.com/oauth/token" || asked.url === DISCOVERY.token_endpoint;

/** A provider whose refresh tokens are good once, and that takes a while to answer. */
function goodOnce() {
  let pair = 1;
  let uses = 0;
  const fake = fakeProvider(async (asked) => {
    if (asked.url.endsWith("/openid-configuration")) return Response.json(DISCOVERY);
    if (!isToken(asked)) return undefined;
    uses += 1;
    if (asked.form().get("refresh_token") !== `rt_${pair}`) {
      return Response.json({ error: "invalid_grant" }, { status: 400 });
    }
    pair += 1;
    await new Promise((resolve) => setTimeout(resolve, 150));
    return Response.json({
      access_token: `at_${pair}`,
      refresh_token: `rt_${pair}`,
      expires_in: 3600,
    });
  });
  return { ...fake, uses: () => uses };
}

describe.each([openai, xai])("a $label token that several requests need renewed", (provider) => {
  it("is renewed by one of two isolates, and the link stays", async () => {
    const now = Date.now();
    await link(provider.id, now);
    const fake = goodOnce();
    vi.resetModules();
    const other = await import("./credentials.js");
    const theirs = (await import(`./providers/${provider.id}.ts`))[provider.id];
    expect(other.current).not.toBe(current);

    const answers = await Promise.all([
      current(aiOn(), KEY, USER, provider, fake.fetcher, now),
      other.current(aiOn(), KEY, USER, theirs, fake.fetcher, now),
      current(aiOn(), KEY, USER, provider, fake.fetcher, now),
    ]);
    expect(answers.map(({ access }) => access)).toEqual(["at_2", "at_2", "at_2"]);
    expect(fake.uses()).toBe(1);
    expect(await kept(provider.id)).toEqual({ access: "at_2", refresh: "rt_2" });
  });

  it("ends the link once the refresh token is refused, for all of them", async () => {
    const now = Date.now();
    await link(provider.id, now);
    const fake = fakeProvider(async (asked) => {
      if (asked.url.endsWith("/openid-configuration")) return Response.json(DISCOVERY);
      await new Promise((resolve) => setTimeout(resolve, 100));
      return Response.json({ error: "invalid_grant" }, { status: 400 });
    });
    const kinds = await Promise.all(
      [1, 2, 3].map(() =>
        current(aiOn(), KEY, USER, provider, fake.fetcher, now).catch((error) => error.kind),
      ),
    );
    expect(kinds).toEqual(["reconnect", "reconnect", "reconnect"]);
    expect(fake.asked.filter(isToken)).toHaveLength(1);
    expect(await kept(provider.id)).toBeNull();
  });

  it.each([
    ["a refusal of the way there", 403, { error: "blocked" }],
    ["a refusal that does not name the token", 401, {}],
    ["an error of its own", 500, {}],
    ["a limit", 429, {}],
    ["a request it did not understand", 400, { error: "invalid_request" }],
    ["something that is no token", 200, {}],
  ])("keeps the link after %s", async (_name, status, body) => {
    const now = Date.now();
    await link(provider.id, now);
    const fake = fakeProvider((asked) =>
      asked.url.endsWith("/openid-configuration")
        ? Response.json(DISCOVERY)
        : Response.json(body, { status }),
    );
    await expect(current(aiOn(), KEY, USER, provider, fake.fetcher, now)).rejects.toMatchObject({
      kind: "unavailable",
    });
    expect(await kept(provider.id)).toEqual({ access: "at_1", refresh: "rt_1" });

    // The lease is given back, so the next request renews at once.
    expect(await current(aiOn(), KEY, USER, provider, goodOnce().fetcher, now)).toMatchObject({
      access: "at_2",
    });
  });

  it("keeps the refresh token when no new one comes with the renewal", async () => {
    const now = Date.now();
    await link(provider.id, now);
    const fake = fakeProvider((asked) =>
      Response.json(isToken(asked) ? { access_token: "at_2", expires_in: 3600 } : DISCOVERY),
    );
    await current(aiOn(), KEY, USER, provider, fake.fetcher, now);
    expect(await kept(provider.id)).toEqual({ access: "at_2", refresh: "rt_1" });
  });
});

describe("what a provider says of a refresh token", () => {
  const refreshed = async (provider: typeof openai, status: number, body: unknown) => {
    const fake = fakeProvider((asked) =>
      asked.url.endsWith("/openid-configuration")
        ? Response.json(DISCOVERY)
        : Response.json(body, { status }),
    );
    return provider
      .refresh(fake.fetcher, aiOn(), "rt_1")
      .then((granted) => (granted === null ? "ended" : "granted"))
      .catch((error) => error.kind);
  };

  it.each([
    [400, { error: "invalid_grant" }, "ended"],
    [401, { error: { code: "refresh_token_reused" } }, "ended"],
    [401, { code: "Refresh_Token_Invalidated" }, "ended"],
    [401, { error: { message: "who are you" } }, "unavailable"],
    [401, {}, "unavailable"],
    [400, { error: { code: "refresh_token_expired" } }, "ended"],
    [403, { error: { code: "refresh_token_invalidated" } }, "ended"],
    [403, "<html>", "unavailable"],
  ])("OpenAI: %i %j is %s", async (status, body, expected) => {
    expect(await refreshed(openai, status, body)).toBe(expected);
  });

  it.each([
    [400, { error: "invalid_grant" }, "ended"],
    [401, { error: "invalid_client" }, "unavailable"],
    [403, {}, "unavailable"],
  ])("xAI: %i %j is %s", async (status, body, expected) => {
    expect(await refreshed(xai, status, body)).toBe(expected);
  });
});

it("keeps an xAI link when its provider's public document is refused", async () => {
  const now = Date.now();
  await link("xai", now);
  const fake = fakeProvider(() => new Response("blocked", { status: 403 }));
  await expect(current(aiOn(), KEY, USER, xai, fake.fetcher, now)).rejects.toMatchObject({
    kind: "unavailable",
  });
  expect(await kept("xai")).toEqual({ access: "at_1", refresh: "rt_1" });
});

describe("when the database fails", () => {
  /** A database that refuses every write of one table, as D1 does: when it is run. */
  const refusing = (table: string) =>
    new Proxy(env.DB, {
      get(target, name) {
        if (name !== "prepare") return Reflect.get(target, name).bind?.(target);
        return (query: string) => {
          const statement = target.prepare(query);
          if (!new RegExp(`^(insert into|update|delete from) "${table}"`).test(query)) {
            return statement;
          }
          const refused = { run: () => Promise.reject(new Error("D1_ERROR: not now")) };
          return { bind: () => refused, ...refused };
        };
      },
    });
  const start = {
    deviceId: "device code",
    userCode: "AB-12",
    verificationUrl: "https://x.ai",
    interval: 5,
    expiresAt: 1,
  };

  it.each(["renews", "forgets", "links", "unlinks", "starts a login", "ends a login"])(
    "says only that it could not be done while it %s",
    async (what) => {
      const now = Date.now();
      await link("openai", now);
      const on = aiOn({ DB: refusing("ai_providers") });
      const logins = aiOn({ DB: refusing("ai_device_logins") });
      const refused = fakeProvider(() =>
        Response.json({ error: "invalid_grant" }, { status: 400 }),
      );
      const logged = (["log", "info", "warn", "error"] as const).map((name) =>
        vi.spyOn(console, name).mockImplementation(() => {}),
      );
      const error: Error = await {
        renews: () => current(on, KEY, USER, openai, goodOnce().fetcher, now),
        forgets: () => current(on, KEY, USER, openai, refused.fetcher, now),
        links: () => storeCredential(on, KEY, USER, "openai", "api_key", { access: "sk-9" }),
        unlinks: () => forgetCredential(on, USER, "openai"),
        "starts a login": () => storeLogin(logins, KEY, USER, "xai", start),
        "ends a login": () => deleteLogin(logins, USER, "xai"),
      }
        [what as "renews"]()
        .then(
          () => null,
          (thrown) => thrown,
        );
      expect(error).toMatchObject({ name: "AiError", kind: "unavailable" });
      expect(error.cause).toBeUndefined();
      expect(`${error.message}${error.stack}`).not.toMatch(/v1\.|Failed query|usr_/);
      for (const spy of logged) {
        expect(spy).not.toHaveBeenCalled();
        spy.mockRestore();
      }
      expect(await kept("openai")).toEqual({ access: "at_1", refresh: "rt_1" });
    },
  );
});

describe("the time and the cost", () => {
  it("leaves time to store what was granted before the lease ends", async () => {
    for (const provider of [openai, xai]) {
      const allowed: number[] = [];
      const timer = vi.spyOn(globalThis, "setTimeout");
      const fake = fakeProvider((asked) => Response.json(isToken(asked) ? {} : DISCOVERY));
      await provider.refresh(fake.fetcher, aiOn(), "rt_1").catch(() => undefined);
      for (const [, ms] of timer.mock.calls) if (ms && ms >= 1_000) allowed.push(ms);
      timer.mockRestore();
      expect(allowed.length).toBe(provider === xai ? 2 : 1);
      const longest = allowed.reduce((sum, ms) => sum + ms, 0);
      expect(longest).toBeGreaterThanOrEqual(REQUEST_TIMEOUT_MS);
      expect(longest).toBeLessThanOrEqual(LEASE_MS - 10_000);
    }
  });

  it("asks the database once for a token that is still good", async () => {
    await storeCredential(env, KEY, USER, "openai", "oauth", {
      access: "at_1",
      refresh: "rt_1",
      expiresAt: Date.now() + HOUR,
    });
    const asked: string[] = [];
    const counting = {
      prepare(query: string) {
        asked.push(query);
        return env.DB.prepare(query);
      },
    } as D1Database;
    const fake = fakeProvider(() => undefined);
    const credential = await current(aiOn({ DB: counting }), KEY, USER, openai, fake.fetcher);
    expect(credential.access).toBe("at_1");
    expect(asked).toHaveLength(1);
    expect(asked[0]).toMatch(/^select /);
    expect(fake.asked).toHaveLength(0);
  });
});
