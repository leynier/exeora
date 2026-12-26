import { env } from "cloudflare:test";
import { getOAuthApi } from "@cloudflare/workers-oauth-provider";
import { beforeEach, describe, expect, it } from "vitest";
import { forgetOAuthClient } from "../api/ops.js";
import { db, schema } from "../db/client.js";
import { deleteOAuthClient } from "./delete-client.js";

/**
 * Deleting a client must end where the provider's own deletion ends.
 *
 * So the provider is the expectation here rather than a list of keys: each
 * case runs both over the same namespace contents and compares what is left.
 * What may differ, and is the reason this exists, is how many operations it
 * took, because the provider spends one per grant on the whole gateway.
 */

const DOOMED = "doomed_client";
const REDIRECT = "https://client.example/callback";
/** A thousand grants take a second here and several on a busy CI machine. */
const SLOW_KV = { timeout: 30_000 };
const nowhere = { fetch: () => new Response() };

type Get = (...args: [never, never]) => Promise<unknown>;
/** What a test changes about the namespace, given the real method to fall back on. */
interface Faults {
  get?: (key: string | string[], read: () => Promise<unknown>) => Promise<unknown>;
  delete?: (key: string) => void;
  list?: (keys: string[]) => Promise<void>;
}

const providerOver = (kv: KVNamespace) =>
  getOAuthApi(
    {
      apiRoute: "/api/",
      apiHandler: nowhere,
      defaultHandler: nowhere,
      authorizeEndpoint: "/oauth/authorize",
      tokenEndpoint: "/oauth/token",
      allowImplicitFlow: true,
    },
    { OAUTH_KV: kv },
  );

/** The real namespace, with every operation written down and the faults applied. */
function recording(faults: Faults = {}, limit = Number.POSITIVE_INFINITY) {
  const ops: string[] = [];
  const spend = (op: string) => {
    if (ops.length >= limit) throw new Error("Too many subrequests.");
    ops.push(op);
  };
  const kv = {
    get: async (key: string | string[], options: unknown) => {
      spend(Array.isArray(key) ? "bulk" : "get");
      const read = () => (env.OAUTH_KV.get as Get)(key as never, options as never);
      return faults.get ? faults.get(key, read) : read();
    },
    list: async (options: KVNamespaceListOptions) => {
      spend("list");
      const page = await env.OAUTH_KV.list(options);
      await faults.list?.(page.keys.map((key) => key.name));
      return page;
    },
    delete: async (key: string) => {
      spend("delete");
      faults.delete?.(key);
      await env.OAUTH_KV.delete(key);
    },
  } as unknown as KVNamespace;
  return { kv, ops };
}

async function keys() {
  const names: string[] = [];
  let cursor: string | undefined;
  do {
    const page = await env.OAUTH_KV.list({ cursor: cursor ?? null });
    names.push(...page.keys.map((key) => key.name));
    cursor = page.list_complete ? undefined : page.cursor;
  } while (cursor);
  return names;
}

/** Writes or, for null, removes many keys, a hundred at a time. */
async function write(entries: Array<[string, string | null]>) {
  for (let start = 0; start < entries.length; start += 100) {
    await Promise.all(
      entries
        .slice(start, start + 100)
        .map(([key, value]) =>
          value === null ? env.OAUTH_KV.delete(key) : env.OAUTH_KV.put(key, value),
        ),
    );
  }
}

const grant = (userId: string, id: string, clientId: string): [string, string] => [
  `grant:${userId}:${id}`,
  JSON.stringify({ id, userId, clientId, scope: [], metadata: {} }),
];

/** `count` grants of other clients, and the doomed one's at the given places among them. */
function gateway(count: number, doomedAt: number[]): Array<[string, string]> {
  const entries: Array<[string, string]> = [
    [`client:${DOOMED}`, JSON.stringify({ clientId: DOOMED })],
    ["client:kept", JSON.stringify({ clientId: "kept" })],
  ];
  for (let index = 0; index < count; index += 1) {
    const user = `u${String(index).padStart(5, "0")}`;
    const doomed = doomedAt.includes(index);
    entries.push(grant(user, "g", doomed ? DOOMED : "kept"));
    if (doomed) entries.push([`token:${user}:g:one`, "{}"], [`token:${user}:g:two`, "{}"]);
  }
  entries.push(["token:u00001:g:kept", "{}"]);
  return entries;
}

type Deletion = (kv: KVNamespace) => Promise<void>;
const byProvider: Deletion = (kv) => providerOver(kv).deleteClient(DOOMED);
const byGateway: Deletion = (kv) => deleteOAuthClient({ OAUTH_KV: kv }, DOOMED);

/** Runs one deletion over these contents and says how it ended. */
async function outcome(
  deletion: Deletion,
  entries: Array<[string, string]>,
  faults?: Faults,
  limit?: number,
) {
  await write(entries);
  const { kv, ops } = recording(faults, limit);
  const failed = await deletion(kv).then(
    () => false,
    () => true,
  );
  return { left: await keys(), failed, ops };
}

/** Both deletions over the same contents, having checked that they agree. */
async function compare(entries: Array<[string, string]>, faults?: Faults) {
  const expected = await outcome(byProvider, entries, faults);
  const actual = await outcome(byGateway, entries, faults);
  expect(actual.left).toEqual(expected.left);
  expect(actual.failed).toBe(expected.failed);
  return { ...actual, before: expected.ops };
}

/** Mulberry32: the same cases on every run. */
function random(seed: number) {
  let state = seed;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const ofDoomed = (left: string[], ...users: string[]) =>
  left.filter((key) => users.some((user) => key.includes(`:${user}:`)));

beforeEach(async () => {
  await write((await keys()).map((key) => [key, null]));
}, SLOW_KV.timeout);

describe("deleting an OAuth client", () => {
  it("ends the grants and tokens the provider really issued, for every user", async () => {
    const provider = providerOver(env.OAUTH_KV);
    const register = () =>
      provider.createClient({
        redirectUris: [REDIRECT],
        tokenEndpointAuthMethod: "none",
        grantTypes: ["implicit"],
        responseTypes: ["token"],
      });
    const authorize = async (clientId: string, userId: string) => {
      const { redirectTo } = await provider.completeAuthorization({
        request: {
          responseType: "token",
          clientId,
          redirectUri: REDIRECT,
          scope: ["tools:read"],
          state: "state",
        },
        userId,
        metadata: {},
        scope: ["tools:read"],
        props: { userId },
      });
      const token = new URLSearchParams(new URL(redirectTo).hash.slice(1)).get("access_token");
      if (!token) throw new Error("the provider issued no token");
      return token;
    };

    const { clientId } = await register();
    const { clientId: neighbour } = await register();
    const doomed = [await authorize(clientId, "usr_a"), await authorize(clientId, "usr_b")];
    const kept = await authorize(neighbour, "usr_a");
    for (const token of [...doomed, kept]) expect(await provider.unwrapToken(token)).not.toBeNull();

    const { kv, ops } = recording();
    await deleteOAuthClient({ OAUTH_KV: kv }, clientId);

    for (const token of doomed) expect(await provider.unwrapToken(token)).toBeNull();
    expect(await provider.unwrapToken(kept)).not.toBeNull();
    expect(await provider.lookupClient(clientId)).toBeNull();
    expect(await provider.lookupClient(neighbour)).not.toBeNull();
    expect((await provider.listUserGrants("usr_a")).items).toHaveLength(1);
    expect((await provider.listUserGrants("usr_b")).items).toHaveLength(0);
    // An upgrade that no longer lists and then reads would still be right,
    // only slow again. This is what says so.
    expect(ops.filter((op) => op === "bulk")).toHaveLength(1);
    expect(ops.filter((op) => op === "get")).toHaveLength(doomed.length);
  });

  it("covers several pages with a handful of operations", SLOW_KV, async () => {
    const { left, failed, ops, before } = await compare(
      gateway(1_203, [0, 100, 999, 1_000, 1_202]),
    );

    expect(failed).toBe(false);
    expect(ofDoomed(left, "u00000", "u00100", "u00999", "u01000", "u01202")).toEqual([]);
    expect(left).not.toContain(`client:${DOOMED}`);
    expect(left).toContain("token:u00001:g:kept");
    expect(left.filter((key) => key.startsWith("grant:"))).toHaveLength(1_198);

    // Two pages, thirteen batches; per grant of the client a read of its own, a
    // list and three deletes.
    const revoking = 5 * 4 + 1;
    expect(before).toHaveLength(2 + 1_203 + revoking);
    expect(ops).toHaveLength(2 + 13 + 5 + revoking);
    expect(ops.at(-1)).toBe("delete");
  });

  it.each([0, 1, 2, 3, 10, 100, 101])(
    "never takes more operations than the provider, with %i other grants",
    async (others) => {
      const { left, ops, before } = await compare(gateway(others + 1, [0]));
      expect(ofDoomed(left, "u00000")).toEqual([]);
      expect(ops.length).toBeLessThanOrEqual(before.length);
    },
  );

  it("removes a client that holds no grants, on a gateway with some and with none", async () => {
    expect((await compare(gateway(3, []))).left).not.toContain(`client:${DOOMED}`);
    await write((await keys()).map((key) => [key, null]));
    expect((await compare([[`client:${DOOMED}`, "{}"]])).left).toEqual([]);
  });

  it("passes over a grant that goes away after it was listed", async () => {
    const list = async (names: string[]) => {
      if (names.includes("grant:u00001:g")) await env.OAUTH_KV.delete("grant:u00001:g");
    };
    const { left, failed } = await compare(gateway(4, [1, 2]), { list });
    expect(failed).toBe(false);
    expect(ofDoomed(left, "u00002")).toEqual([]);
    expect(left).not.toContain(`client:${DOOMED}`);
  });

  it("stops where the provider stops at a value that is not JSON", async () => {
    const { left, failed } = await compare([...gateway(6, [1, 4]), ["grant:u00002:g", "{not"]]);
    expect(failed).toBe(true);
    expect(ofDoomed(left, "u00001")).toEqual([]);
    expect(ofDoomed(left, "u00004")).toHaveLength(3);
    expect(left).toContain(`client:${DOOMED}`);
  });

  it.each(["", "null", "[]", "7"])("passes over a grant whose value is %j", async (value) => {
    const { left, failed } = await compare([...gateway(6, [1, 4]), ["grant:u00002:g", value]]);
    expect(failed).toBe(false);
    expect(ofDoomed(left, "u00001", "u00004")).toEqual([]);
    expect(left).toContain("grant:u00002:g");
  });

  it("reads one by one what is too large to read in bulk", SLOW_KV, async () => {
    const entries = gateway(3, [0, 2]);
    // Under KV's 25 MiB for one value, over it for the batch they share.
    const padding = "x".repeat(13 * 1024 * 1024);
    for (const user of ["u00001", "u00002"]) {
      const clientId = user === "u00002" ? DOOMED : "kept";
      entries.push([
        `grant:${user}:g`,
        JSON.stringify({ id: "g", userId: user, clientId, metadata: { padding } }),
      ]);
    }
    const { left, failed, ops } = await compare(entries);
    expect(failed).toBe(false);
    expect(ofDoomed(left, "u00000", "u00002")).toEqual([]);
    expect(ops.filter((op) => op === "get")).toHaveLength(3);
  });

  it("survives a bulk read that fails, and never skips what it could not read", async () => {
    const get: Faults["get"] = async (key, read) => {
      if (Array.isArray(key)) throw new Error("KV bulk GET failed: 500");
      return read();
    };
    const { left, failed } = await compare(gateway(150, [3, 120]), { get });
    expect(failed).toBe(false);
    expect(ofDoomed(left, "u00003", "u00120")).toEqual([]);
  });

  it.each([
    ["answers nothing", () => undefined],
    ["has no value", () => null],
    ["is not JSON", () => "{not"],
    ["names no client", () => JSON.stringify({ id: "g", owner: "kept" })],
    ["names it in another form", () => JSON.stringify({ clientId: ["kept"] })],
  ])("reads a grant on its own when its bulk read %s", async (_, answer) => {
    const get: Faults["get"] = async (key, read) => {
      if (!Array.isArray(key)) return read();
      const values = new Map<string, string | null>();
      for (const name of key) {
        const value = answer();
        if (value !== undefined) values.set(name, value);
      }
      return values;
    };
    const { left, failed } = await compare(gateway(6, [1, 4]), { get });
    expect(failed).toBe(false);
    expect(ofDoomed(left, "u00001", "u00004")).toEqual([]);
    expect(left.filter((key) => key.startsWith("grant:"))).toHaveLength(4);
  });

  it("revokes a grant on what it says at that moment, not on the bulk read", async () => {
    const get: Faults["get"] = async (key, read) => {
      const value = await read();
      if (Array.isArray(key)) await write([grant("u00002", "g", "kept")]);
      return value;
    };
    const { left, failed } = await outcome(byGateway, gateway(6, [1, 2]), { get });
    expect(failed).toBe(false);
    expect(ofDoomed(left, "u00001")).toEqual([]);
    expect(ofDoomed(left, "u00002")).toHaveLength(3);
  });

  it("agrees with the provider on random contents and failures", SLOW_KV, async () => {
    const next = random(1);
    const endings = new Set<boolean>();
    for (let round = 0; round < 24; round += 1) {
      const entries = gateway(
        Math.floor(next() * 130),
        Array.from({ length: Math.floor(next() * 5) }, () => Math.floor(next() * 130)),
      );
      const names = entries.map(([key]) => key).filter((key) => !key.startsWith("client:"));
      const some = () => names[Math.floor(next() * names.length)] as string;
      const odd = ["", "null", "[]", "7", '{"clientId":7}', "{not"];
      if (next() < 0.5) entries.push([some(), odd[Math.floor(next() * odd.length)] as string]);
      const [unread, stuck, noBulk] = [next() < 0.2, next() < 0.2, next() < 0.2];
      const [unreadKey, stuckKey] = [some(), some()];

      const { failed } = await compare(entries, {
        get: async (key, read) => {
          if (
            Array.isArray(key)
              ? noBulk || (unread && key.includes(unreadKey))
              : unread && key === unreadKey
          ) {
            throw new Error("KV GET failed: 500");
          }
          return read();
        },
        delete: (key) => {
          if (stuck && key === stuckKey) throw new Error("KV DELETE failed: 500");
        },
      });
      endings.add(failed);
      await write((await keys()).map((key) => [key, null]));
    }
    expect(endings).toEqual(new Set([true, false]));
  });

  it("ends the same when clients are deleted at the same time, or one twice", async () => {
    const entries = gateway(130, [1, 2, 120]);
    entries.push(["client:second", "{}"], grant("u00003", "g", "second"), [
      "token:u00003:g:t",
      "{}",
    ]);
    await write(entries);

    await Promise.all(
      [DOOMED, DOOMED, "second"].map((clientId) =>
        deleteOAuthClient({ OAUTH_KV: env.OAUTH_KV }, clientId),
      ),
    );

    const left = await keys();
    expect(ofDoomed(left, "u00001", "u00002", "u00120", "u00003")).toEqual([]);
    expect(left.filter((key) => key.startsWith("client:"))).toEqual(["client:kept"]);
    expect(left.filter((key) => key.startsWith("grant:"))).toHaveLength(126);
  });

  // The gateway's provider is configured in `index.ts` and this one is not. It
  // makes no difference while a deletion reads no option, which this checks.
  it("does not depend on how the provider is configured", async () => {
    await write(gateway(3, [1]));
    const helpers = providerOver(env.OAUTH_KV);
    expect(helpers).toHaveProperty("provider.options.tokenEndpoint");
    Object.defineProperty(helpers, "provider", {
      get: () => {
        throw new Error("the deletion looked at the provider's configuration");
      },
    });
    await helpers.deleteClient(DOOMED);
    expect(ofDoomed(await keys(), "u00001")).toEqual([]);
  });

  it("keeps the client when a grant cannot be read at all", async () => {
    const get: Faults["get"] = async (key, read) => {
      if (key === "grant:u00003:g" || Array.isArray(key)) throw new Error("KV GET failed: 500");
      return read();
    };
    const { left, failed } = await compare(gateway(6, [1, 3, 4]), { get });
    expect(failed).toBe(true);
    expect(ofDoomed(left, "u00001")).toEqual([]);
    expect(left).toContain(`client:${DOOMED}`);
  });

  it.each(["grant:u00003:g", "token:u00003:g:two"])(
    "keeps the client when %s cannot be deleted",
    async (stuck) => {
      const faults: Faults = {
        delete: (key) => {
          if (key === stuck) throw new Error("KV DELETE failed: 500");
        },
      };
      const { left, failed } = await compare(gateway(6, [1, 3, 4]), faults);
      expect(failed).toBe(true);
      expect(ofDoomed(left, "u00001")).toEqual([]);
      expect(left).toEqual(expect.arrayContaining([stuck, `client:${DOOMED}`]));
      // Asking again finishes it.
      await byGateway(env.OAUTH_KV);
      expect(ofDoomed(await keys(), "u00003", "u00004")).toEqual([]);
    },
  );

  it("finishes within a budget of operations the provider alone runs out of", SLOW_KV, async () => {
    const entries = gateway(1_050, [1_049]);
    const before = await outcome(byProvider, entries, undefined, 1_000);
    expect(before.failed).toBe(true);
    expect(before.left).toEqual(expect.arrayContaining(["grant:u01049:g", `client:${DOOMED}`]));

    const after = await outcome(byGateway, entries, undefined, 1_000);
    expect(after.failed).toBe(false);
    expect(ofDoomed(after.left, "u01049")).toEqual([]);
  });
});

describe("what forgetting a client refuses", () => {
  const forget = async (clientId: string) => {
    const { kv, ops } = recording();
    await forgetOAuthClient({ ...env, OAUTH_KV: kv } as unknown as Env, clientId);
    return ops;
  };

  it("leaves a metadata document and a client still authorized before touching KV", async () => {
    await db(env).insert(schema.users).values({ id: "usr_forget", email: "forget@example.com" });
    await db(env)
      .insert(schema.devices)
      .values({ id: "dev_forget", userId: "usr_forget", name: "pc", platform: "linux" });
    await db(env).insert(schema.projects).values({
      id: "prj_forget",
      userId: "usr_forget",
      deviceId: "dev_forget",
      name: "api",
      slug: "api-forget",
      localPath: "/work/api",
    });
    await db(env).insert(schema.projectClients).values({
      id: "pcl_forget",
      userId: "usr_forget",
      projectId: "prj_forget",
      clientId: DOOMED,
      authorizedAt: new Date(),
    });
    await write(gateway(3, [1]));

    expect(await forget("https://claude.ai/.well-known/oauth-client")).toEqual([]);
    expect(await forget(DOOMED)).toEqual([]);
    expect(await keys()).toEqual(expect.arrayContaining(["grant:u00001:g", `client:${DOOMED}`]));
  });

  it.each(["cli_client_id", "dashboard_client_id", "extension_client_id", "sideapp_client_id"])(
    "leaves the client stored as %s before listing any grant",
    async (pointer) => {
      await write([...gateway(3, [1]), [pointer, "own_client"], ["client:own_client", "{}"]]);
      const ops = await forget("own_client");
      expect(new Set(ops)).toEqual(new Set(["get"]));
      expect(await keys()).toContain("client:own_client");
    },
  );
});
