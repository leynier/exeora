import { env } from "cloudflare:test";
import { and, eq } from "drizzle-orm";
import { beforeEach, describe, expect, it } from "vitest";
import { alsoOnSecondProject, seed, USER } from "../api/clients-fixtures.js";
import { db, schema } from "../db/client.js";
import { complete } from "./completion.js";
import { grantStorage, resetStorage, storedFor, storeGrant } from "./storage-fixtures.js";

/**
 * What an approval does with the grants that were stored before it.
 *
 * The provider replaces those of an open connection by itself. A connection
 * that was not open starts from nothing, and the approval waits for that.
 */

const CLIENT = "client_claude";
const CALLBACK = "https://client.example/callback";

const request = (resource: string) => ({
  responseType: "code",
  clientId: CLIENT,
  redirectUri: CALLBACK,
  scope: ["tools:read"],
  state: "s",
  codeChallenge: "c".repeat(43),
  codeChallengeMethod: "S256",
  resource,
});
const PROJECT = request("https://exeora.dev/p/prj_one/mcp");
const ACCOUNT = request("https://exeora.dev/mcp");

const approve = (
  bindings: Record<string, unknown>,
  what: ReturnType<typeof request>,
  projectIds?: string[],
) =>
  complete(
    { ...env, ...bindings } as unknown as Env,
    what as Parameters<typeof complete>[1],
    USER,
    projectIds && { projectIds, allProjects: false },
  );

/** Whether each row of the client is open, by project. */
async function open(endpoint: "project" | "account") {
  const rows = await db(env)
    .select()
    .from(schema.projectClients)
    .where(
      and(eq(schema.projectClients.clientId, CLIENT), eq(schema.projectClients.endpoint, endpoint)),
    )
    .all();
  return Object.fromEntries(rows.map((row) => [row.projectId, row.revokedAt === null]));
}

beforeEach(async () => {
  await resetStorage();
  await env.OAUTH_KV.put(
    `client:${CLIENT}`,
    JSON.stringify({
      clientId: CLIENT,
      clientName: "Claude",
      redirectUris: [CALLBACK],
      tokenEndpointAuthMethod: "none",
      grantTypes: ["authorization_code", "refresh_token"],
      responseTypes: ["code"],
    }),
  );
});

describe("approving a project", () => {
  beforeEach(async () => {
    await seed({ revoked: true });
    await storeGrant(USER, "old", CLIENT, { projectId: "prj_one" });
  });

  it("starts from nothing after a revocation", async () => {
    const { bindings } = grantStorage();

    const { redirectTo } = await approve(bindings, PROJECT);

    expect(new URL(redirectTo).searchParams.get("code")).toBeTruthy();
    expect(await open("project")).toEqual({ prj_one: true });
    const stored = await storedFor(USER);
    expect(stored.grants).toHaveLength(1);
    expect(stored.grants).not.toContain("old");
    expect(stored.tokens).toEqual([]);
  });

  it.each([
    ["list", `grant:${USER}:`],
    ["get", `grant:${USER}:old`],
    ["list", `token:${USER}:old:`],
    ["delete", `token:${USER}:old:t`],
    ["delete", `grant:${USER}:old`],
  ])("approves nothing when %s %s fails, and finishes when asked again", async (failing, name) => {
    const { state, bindings } = grantStorage();
    state.fails = (operation, key) => operation === failing && key === name;

    await expect(approve(bindings, PROJECT)).rejects.toThrow(/nothing was approved/);
    expect(await open("project")).toEqual({ prj_one: false });
    expect((await storedFor(USER)).grants).toEqual(["old"]);

    state.fails = () => false;
    await approve(bindings, PROJECT);
    expect(await open("project")).toEqual({ prj_one: true });
    expect((await storedFor(USER)).grants).not.toContain("old");
  });

  it("does the same for a client that holds no row", async () => {
    await db(env)
      .delete(schema.projectClients)
      .where(eq(schema.projectClients.id, "pcl_one"))
      .run();
    const { state, bindings } = grantStorage();
    state.fails = (operation) => operation === "delete";

    await expect(approve(bindings, PROJECT)).rejects.toThrow(/nothing was approved/);
    expect(await open("project")).toEqual({});
  });

  it("leaves an open connection to the provider, as before", async () => {
    await seed({ revoked: false });
    const { state, bindings } = grantStorage();
    state.fails = (operation) => operation === "delete";

    await approve(bindings, PROJECT);

    expect(await open("project")).toEqual({ prj_one: true });
    expect((await storedFor(USER)).grants).toHaveLength(2);
  });
});

describe("approving through the account URL", () => {
  beforeEach(async () => {
    await seed({ revoked: true });
    await db(env)
      .update(schema.projectClients)
      .set({ endpoint: "account" })
      .where(eq(schema.projectClients.id, "pcl_one"))
      .run();
    await storeGrant(USER, "old", CLIENT, { projectId: null, projectIds: ["prj_one"] });
  });

  it("starts from nothing once every project was taken away", async () => {
    const { state, bindings } = grantStorage();
    state.fails = (operation) => operation === "delete";
    await expect(approve(bindings, ACCOUNT, ["prj_one"])).rejects.toThrow(/nothing was approved/);
    expect(await open("account")).toEqual({ prj_one: false });

    state.fails = () => false;
    await approve(bindings, ACCOUNT, ["prj_one"]);
    expect(await open("account")).toEqual({ prj_one: true });
    expect((await storedFor(USER)).grants).not.toContain("old");
  });

  it.each([
    ["another project", () => alsoOnSecondProject()],
    [
      "every project, even with none",
      () =>
        db(env)
          .insert(schema.accountClients)
          .values({
            userId: USER,
            clientId: CLIENT,
            allProjects: true,
            authorizedAt: new Date(),
          })
          .run(),
    ],
  ])("leaves a connection that still has %s to the provider", async (_name, give) => {
    await give();
    await db(env)
      .update(schema.projectClients)
      .set({ endpoint: "account" })
      .where(eq(schema.projectClients.id, "pcl_two"))
      .run();
    const { state, bindings } = grantStorage();
    state.fails = (operation) => operation === "delete";

    await approve(bindings, ACCOUNT, ["prj_one"]);

    expect(await open("account")).toMatchObject({ prj_one: true });
  });
});
