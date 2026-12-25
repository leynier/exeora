import { env } from "cloudflare:test";
import { getOAuthApi } from "@cloudflare/workers-oauth-provider";
import { eq } from "drizzle-orm";
import { beforeEach, describe, expect, it } from "vitest";
import { resolveTarget } from "../client-targets.js";
import { db, schema } from "../db/client.js";
import { call, provider, seed, surviving, USER } from "./clients-fixtures.js";

/**
 * Revoking and deleting a client when the storage of its grants fails.
 *
 * Run on the provider's own revocation over real KV contents, with a namespace
 * that refuses the operations a test names, because the order in which the
 * provider removes tokens and grants is part of what is being relied on.
 */

const REVOKE = "/api/clients/pcl_one";
const DELETE = "/api/clients/pcl_one/permanently";

const unrouted = { fetch: () => new Response(null, { status: 404 }) };
const OPTIONS = {
  apiRoute: "/api/",
  apiHandler: unrouted,
  defaultHandler: unrouted,
  authorizeEndpoint: "/oauth/authorize",
  tokenEndpoint: "/oauth/token",
};

/** The real provider, over a namespace that fails while `fails` says so. */
function storage() {
  const state = { fails: (_operation: "get" | "list" | "delete", _key: string) => false };
  const OAUTH_KV = new Proxy(env.OAUTH_KV, {
    get(target, property) {
      const member = Reflect.get(target, property);
      if (typeof member !== "function") return member;
      if (property !== "get" && property !== "list" && property !== "delete") {
        return member.bind(target);
      }
      return async (first: unknown, ...rest: unknown[]) => {
        const key =
          typeof first === "string" ? first : String((first as { prefix?: string })?.prefix);
        if (state.fails(property, key)) throw new Error("storage unavailable");
        return member.call(target, first, ...rest);
      };
    },
  });
  const bindings = {
    OAUTH_KV,
    OAUTH_PROVIDER: getOAuthApi(OPTIONS as never, { OAUTH_KV } as never),
  };
  return { state, bindings };
}

async function grant(id: string, projectId: string, clientId = "client_claude") {
  await env.OAUTH_KV.put(
    `grant:${USER}:${id}`,
    JSON.stringify({ id, clientId, userId: USER, scope: [], metadata: { projectId } }),
  );
  await env.OAUTH_KV.put(`token:${USER}:${id}:t`, "{}");
}

/** What is still stored for the account, by the name of its grant. */
async function stored() {
  const names = async (kind: string) =>
    (await env.OAUTH_KV.list({ prefix: `${kind}:${USER}:` })).keys.map(
      (key) => key.name.split(":")[2],
    );
  return { grants: await names("grant"), tokens: await names("token") };
}

const blocked = async () =>
  (await resolveTarget(env, { userId: USER, projectId: "prj_one", clientId: "client_claude" }))
    ?.clientRevokedAt instanceof Date;

async function answer(path: string, bindings: Record<string, unknown>) {
  const response = await call(path, { method: "DELETE", bindings });
  return { status: response.status, body: (await response.json()) as Record<string, unknown> };
}

beforeEach(async () => {
  for (const { name } of (await env.OAUTH_KV.list()).keys) await env.OAUTH_KV.delete(name);
  await env.OAUTH_KV.put("cli_client_id", "first_party_cli");
  await env.OAUTH_KV.put("dashboard_client_id", "first_party_dashboard");
  await env.OAUTH_KV.put("client:client_claude", "{}");
  await grant("a", "prj_one");
  await grant("b", "prj_one");
  await grant("c", "prj_two");
});

describe("revoking", () => {
  beforeEach(() => seed({ revoked: false }));

  it("says when it could not finish, blocks the client and finishes when asked again", async () => {
    const { state, bindings } = storage();
    state.fails = (operation, key) => operation === "delete" && key === `token:${USER}:a:t`;

    const failed = await answer(REVOKE, bindings);
    expect(failed.status).toBe(503);
    expect(failed.body.error).toBe("revoke_incomplete");
    expect(failed.body.message).toMatch(/Try again$/);
    expect(await blocked()).toBe(true);
    // One that cannot be removed does not keep the next one.
    expect(await stored()).toEqual({ grants: ["a", "c"], tokens: ["a", "c"] });

    state.fails = () => false;
    expect(await answer(REVOKE, bindings)).toEqual({ status: 200, body: { ok: true } });
    expect(await stored()).toEqual({ grants: ["c"], tokens: ["c"] });
  });

  it("says the same when the grants cannot be listed or read", async () => {
    const { state, bindings } = storage();
    for (const failing of ["list", "get"]) {
      state.fails = (operation, key) => operation === failing && key.startsWith(`grant:${USER}:`);
      expect((await answer(REVOKE, bindings)).status, failing).toBe(503);
      expect(await blocked()).toBe(true);
    }
  });
});

describe("deleting permanently", () => {
  beforeEach(() => seed({ revoked: true }));

  it("removes the grants of the project before the row", async () => {
    const { bindings } = storage();

    expect(await answer(DELETE, bindings)).toEqual({ status: 200, body: { ok: true } });

    expect((await surviving()).clients).toEqual([]);
    expect((await stored()).tokens).not.toContain("a");
    expect((await stored()).tokens).not.toContain("b");
  });

  it.each([
    ["list", `grant:${USER}:`],
    ["get", `grant:${USER}:b`],
    ["list", `token:${USER}:b:`],
    ["delete", `token:${USER}:b:t`],
    ["delete", `grant:${USER}:b`],
  ])("keeps the row when %s %s fails, and finishes when asked again", async (failing, name) => {
    const { state, bindings } = storage();
    state.fails = (operation, key) => operation === failing && key === name;

    const failed = await answer(DELETE, bindings);
    expect(failed.status).toBe(503);
    expect(failed.body.error).toBe("revoke_incomplete");
    expect(failed.body.message).toMatch(/not deleted and stays blocked.*Try again$/);
    expect((await surviving()).clients).toEqual(["pcl_one"]);
    expect(await blocked()).toBe(true);
    expect(await env.OAUTH_KV.get("client:client_claude")).not.toBeNull();

    state.fails = () => false;
    expect((await answer(DELETE, bindings)).status).toBe(200);
    expect((await surviving()).clients).toEqual([]);
    expect((await stored()).grants).not.toContain("b");
    expect((await stored()).tokens).not.toContain("b");
  });

  it("keeps a client that was authorized again in the meantime", async () => {
    const { bindings } = provider([{ id: "a", clientId: "client_claude", projectId: "prj_one" }]);
    bindings.OAUTH_PROVIDER.revokeGrant = async () => {
      await db(env)
        .update(schema.projectClients)
        .set({ revokedAt: null })
        .where(eq(schema.projectClients.id, "pcl_one"))
        .run();
    };

    expect(await answer(DELETE, bindings)).toEqual({
      status: 409,
      body: { error: "not_revoked" },
    });
    expect((await surviving()).clients).toEqual(["pcl_one"]);
  });

  it("does not depend on the grants for a client of the account URL", async () => {
    await db(env)
      .update(schema.projectClients)
      .set({ endpoint: "account" })
      .where(eq(schema.projectClients.id, "pcl_one"))
      .run();
    const { state, bindings } = storage();
    state.fails = (operation) => operation === "list";

    expect((await answer(DELETE, bindings)).status).toBe(200);
    expect((await surviving()).clients).toEqual([]);
  });
});
