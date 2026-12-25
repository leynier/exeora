import { env } from "cloudflare:test";
import { eq } from "drizzle-orm";
import { beforeEach, describe, expect, it } from "vitest";
import { resolveTarget } from "../client-targets.js";
import { db, schema } from "../db/client.js";
import { grantStorage, resetStorage, storedFor, storeGrant } from "../oauth/storage-fixtures.js";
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

const blocked = async () =>
  (await resolveTarget(env, { userId: USER, projectId: "prj_one", clientId: "client_claude" }))
    ?.clientRevokedAt instanceof Date;

async function answer(path: string, bindings: Record<string, unknown>) {
  const response = await call(path, { method: "DELETE", bindings });
  return { status: response.status, body: (await response.json()) as Record<string, unknown> };
}

beforeEach(async () => {
  await resetStorage();
  await env.OAUTH_KV.put("client:client_claude", "{}");
  await storeGrant(USER, "a", "client_claude", { projectId: "prj_one" });
  await storeGrant(USER, "b", "client_claude", { projectId: "prj_one" });
  await storeGrant(USER, "c", "client_claude", { projectId: "prj_two" });
});

describe("revoking", () => {
  beforeEach(() => seed({ revoked: false }));

  it("says when it could not finish, blocks the client and finishes when asked again", async () => {
    const { state, bindings } = grantStorage();
    state.fails = (operation, key) => operation === "delete" && key === `token:${USER}:a:t`;

    const failed = await answer(REVOKE, bindings);
    expect(failed.status).toBe(503);
    expect(failed.body.error).toBe("revoke_incomplete");
    expect(failed.body.message).toMatch(/Try again$/);
    expect(await blocked()).toBe(true);
    // One that cannot be removed does not keep the next one.
    expect(await storedFor(USER)).toEqual({ grants: ["a", "c"], tokens: ["a", "c"] });

    state.fails = () => false;
    expect(await answer(REVOKE, bindings)).toEqual({ status: 200, body: { ok: true } });
    expect(await storedFor(USER)).toEqual({ grants: ["c"], tokens: ["c"] });
  });

  it("says the same when the grants cannot be listed or read", async () => {
    const { state, bindings } = grantStorage();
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
    const { bindings } = grantStorage();

    expect(await answer(DELETE, bindings)).toEqual({ status: 200, body: { ok: true } });

    expect((await surviving()).clients).toEqual([]);
    expect((await storedFor(USER)).tokens).not.toContain("a");
    expect((await storedFor(USER)).tokens).not.toContain("b");
  });

  it.each([
    ["list", `grant:${USER}:`],
    ["get", `grant:${USER}:b`],
    ["list", `token:${USER}:b:`],
    ["delete", `token:${USER}:b:t`],
    ["delete", `grant:${USER}:b`],
  ])("keeps the row when %s %s fails, and finishes when asked again", async (failing, name) => {
    const { state, bindings } = grantStorage();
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
    expect((await storedFor(USER)).grants).not.toContain("b");
    expect((await storedFor(USER)).tokens).not.toContain("b");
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

  it("counts as done when the same request is sent twice", async () => {
    const { bindings } = provider([{ id: "a", clientId: "client_claude", projectId: "prj_one" }]);
    // Both have read the row before either of them deletes it.
    let waiting = 0;
    let release = () => {};
    const both = new Promise<void>((resolve) => {
      release = resolve;
    });
    bindings.OAUTH_PROVIDER.revokeGrant = async () => {
      waiting += 1;
      if (waiting === 2) release();
      await both;
    };

    const answers = await Promise.all([answer(DELETE, bindings), answer(DELETE, bindings)]);

    expect(answers).toEqual([
      { status: 200, body: { ok: true } },
      { status: 200, body: { ok: true } },
    ]);
    expect((await surviving()).clients).toEqual([]);
  });

  it("does not depend on the grants for a client of the account URL", async () => {
    await db(env)
      .update(schema.projectClients)
      .set({ endpoint: "account" })
      .where(eq(schema.projectClients.id, "pcl_one"))
      .run();
    const { state, bindings } = grantStorage();
    state.fails = (operation) => operation === "list";

    expect((await answer(DELETE, bindings)).status).toBe(200);
    expect((await surviving()).clients).toEqual([]);
  });
});
