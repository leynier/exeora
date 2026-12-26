import { env } from "cloudflare:test";
import { and, eq } from "drizzle-orm";
import { beforeEach, describe, expect, it } from "vitest";
import { grantNewProject, rememberAccountAuthorization } from "./account-access.js";
import {
  call,
  countedDatabase,
  provider,
  seed,
  USER,
  whileAccountClientsRefuseWrites,
} from "./api/clients-fixtures.js";
import { accountProjects } from "./client-targets.js";
import { db, schema } from "./db/client.js";
import { accountConsentPage } from "./oauth/pages.js";

/**
 * "All of my projects, including the ones I add later."
 *
 * The rows stay the authority, so every case here ends by reading them, or by
 * asking what a call on the account URL would reach.
 */
describe("a client given every project", () => {
  const CLAUDE = { userId: USER, clientId: "client_claude" };
  const CHATGPT = { userId: USER, clientId: "client_chatgpt" };

  beforeEach(async () => {
    await seed({ revoked: false });
    await db(env).delete(schema.accountClients).run();
  });

  const authorize = (
    client: { userId: string; clientId: string },
    projectIds: string[],
    allProjects: boolean,
  ) =>
    rememberAccountAuthorization(env, {
      ...client,
      projectIds,
      allProjects,
      clientName: client.clientId,
      clientUri: undefined,
    });

  const reached = async (client: { userId: string; clientId: string }) =>
    (await accountProjects(env, client)).map((project) => project.id).sort();

  const flag = async (client: { userId: string; clientId: string }) =>
    (
      await db(env)
        .select()
        .from(schema.accountClients)
        .where(
          and(
            eq(schema.accountClients.userId, client.userId),
            eq(schema.accountClients.clientId, client.clientId),
          ),
        )
        .get()
    )?.allProjects;

  async function addProject(id: string) {
    await db(env)
      .insert(schema.projects)
      .values({
        id,
        userId: USER,
        deviceId: "dev_c",
        name: id,
        slug: id.replace("_", "-"),
        localPath: `/work/${id}`,
      })
      .run();
  }

  it("reaches a project created after it was authorized", async () => {
    await authorize(CLAUDE, ["prj_one", "prj_two"], true);
    await authorize(CHATGPT, ["prj_one"], false);

    await addProject("prj_new");
    await grantNewProject(env, { userId: USER, projectId: "prj_new" });

    expect(await reached(CLAUDE)).toEqual(["prj_new", "prj_one", "prj_two"]);
    // The one that chose its projects was not asked about this one.
    expect(await reached(CHATGPT)).toEqual(["prj_one"]);
  });

  it("gives a new project to the clients named while creating it", async () => {
    await authorize(CHATGPT, ["prj_one"], false);

    await addProject("prj_new");
    await grantNewProject(env, {
      userId: USER,
      projectId: "prj_new",
      clientIds: ["client_chatgpt", "client_nobody_authorized"],
    });

    expect(await reached(CHATGPT)).toEqual(["prj_new", "prj_one"]);
    expect(await reached({ userId: USER, clientId: "client_nobody_authorized" })).toEqual([]);
  });

  it("does not revive a client that was cut off by naming it", async () => {
    await authorize(CHATGPT, ["prj_one"], false);
    const { bindings } = provider([]);
    await call("/api/account-clients/projects", {
      method: "PUT",
      bindings,
      body: { clientId: "client_chatgpt", projectIds: [] },
    });

    await addProject("prj_new");
    await grantNewProject(env, {
      userId: USER,
      projectId: "prj_new",
      clientIds: ["client_chatgpt"],
    });

    expect(await reached(CHATGPT)).toEqual([]);
  });

  it("writes the grant when a project is registered through the API", async () => {
    await authorize(CLAUDE, ["prj_one", "prj_two"], true);

    const response = await call("/api/projects", {
      method: "POST",
      body: { deviceId: "dev_c", name: "fresh", slug: "fresh", localPath: "/work/fresh" },
    });
    expect(response.status).toBe(201);
    const { id } = (await response.json()) as { id: string };

    expect(await reached(CLAUDE)).toContain(id);
  });

  it("can be switched on from the dashboard, which grants what was missing", async () => {
    await authorize(CHATGPT, ["prj_one"], false);

    const response = await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "client_chatgpt", projectIds: [], allProjects: true },
    });

    expect(response.status).toBe(200);
    expect(await reached(CHATGPT)).toEqual(["prj_one", "prj_two"]);
    expect(await flag(CHATGPT)).toBe(true);

    const listed = (await (await call("/api/account-clients")).json()) as Array<{
      clientId: string;
      allProjects: boolean;
    }>;
    expect(listed.find((client) => client.clientId === "client_chatgpt")?.allProjects).toBe(true);
  });

  it("stops being everything once a list names the projects", async () => {
    await authorize(CLAUDE, ["prj_one", "prj_two"], true);

    await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "client_claude", projectIds: ["prj_one"] },
    });

    expect(await flag(CLAUDE)).toBe(false);
    await addProject("prj_new");
    await grantNewProject(env, { userId: USER, projectId: "prj_new" });
    expect(await reached(CLAUDE)).toEqual(["prj_one"]);
  });

  it("stops being everything once one project is taken away by hand", async () => {
    await authorize(CLAUDE, ["prj_one", "prj_two"], true);
    const row = await db(env)
      .select({ id: schema.projectClients.id })
      .from(schema.projectClients)
      .where(
        and(
          eq(schema.projectClients.clientId, "client_claude"),
          eq(schema.projectClients.projectId, "prj_two"),
          eq(schema.projectClients.endpoint, "account"),
        ),
      )
      .get();

    const { bindings } = provider([]);
    await call(`/api/clients/${row?.id}`, { method: "DELETE", bindings });

    expect(await flag(CLAUDE)).toBe(false);
    expect(await reached(CLAUDE)).toEqual(["prj_one"]);
  });

  it("is listed while the account has no project to give it", async () => {
    await db(env).delete(schema.projects).where(eq(schema.projects.userId, USER)).run();
    await authorize(CLAUDE, [], true);

    const listed = (await (await call("/api/account-clients")).json()) as Array<{
      clientId: string;
      allProjects: boolean;
      projects: unknown[];
    }>;

    expect(listed).toEqual([
      expect.objectContaining({ clientId: "client_claude", allProjects: true, projects: [] }),
    ]);

    await addProject("prj_first");
    await grantNewProject(env, { userId: USER, projectId: "prj_first" });
    expect(await reached(CLAUDE)).toEqual(["prj_first"]);
  });

  it("cannot be switched on for a client that was never connected", async () => {
    const response = await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "client_stranger", projectIds: [], allProjects: true },
    });

    expect(response.status).toBe(404);
    expect(await reached({ userId: USER, clientId: "client_stranger" })).toEqual([]);
  });
});

describe("writing an account consent", () => {
  const CLIENT = "client_consent";

  beforeEach(async () => {
    await seed({ revoked: false });
    await db(env).delete(schema.accountClients).run();
  });

  const consent = (
    projectIds: string[],
    options: { clientName?: string; allProjects?: boolean; DB?: D1Database } = {},
  ) =>
    rememberAccountAuthorization(
      { DB: options.DB ?? env.DB },
      {
        userId: USER,
        clientId: CLIENT,
        projectIds,
        allProjects: options.allProjects ?? false,
        clientName: options.clientName,
        clientUri: undefined,
      },
    );

  const rows = () =>
    db(env)
      .select()
      .from(schema.projectClients)
      .where(eq(schema.projectClients.clientId, CLIENT))
      .orderBy(schema.projectClients.projectId)
      .all();

  const standing = () =>
    db(env)
      .select()
      .from(schema.accountClients)
      .where(eq(schema.accountClients.clientId, CLIENT))
      .get();

  /** Moves every date to the past, so what a later consent writes stands out. */
  async function age() {
    await env.DB.prepare(
      "UPDATE project_clients SET authorized_at = 1, revoked_at = min(revoked_at, 2), last_used_at = 3, mcp_name = 'mcp' WHERE client_id = ?1",
    )
      .bind(CLIENT)
      .run();
    await env.DB.prepare("UPDATE account_clients SET authorized_at = 1 WHERE client_id = ?1")
      .bind(CLIENT)
      .run();
  }

  it("takes one round trip however many projects it names", async () => {
    const ids = Array.from({ length: 150 }, (_, index) => `prj_many_${index}`);
    await env.DB.prepare(
      `INSERT INTO projects (id, user_id, device_id, name, slug, local_path)
       SELECT value, ?2, 'dev_c', value, value, '/work' FROM json_each(?1)`,
    )
      .bind(JSON.stringify(ids), USER)
      .run();

    for (const projectIds of [["prj_one"], ids, ids.slice(1)]) {
      const { DB, trips } = countedDatabase();
      await consent(projectIds, { DB });
      expect(trips.count).toBe(1);

      const live = (await rows()).filter((row) => row.revokedAt === null);
      expect(live.map((row) => row.projectId)).toEqual([...projectIds].sort());
    }
  });

  it("writes one full row per project, whatever repeats in the list", async () => {
    const before = Date.now();
    await consent(["prj_two", "prj_one", "prj_two"], { clientName: 'Claude "é"' });

    const written = await rows();
    expect(written.map((row) => row.projectId)).toEqual(["prj_one", "prj_two"]);
    expect(new Set(written.map((row) => row.id)).size).toBe(2);
    for (const row of written) {
      expect(row).toMatchObject({
        id: expect.stringMatching(/^pcl_[0-9a-z]{22}$/),
        userId: USER,
        endpoint: "account",
        clientName: 'Claude "é"',
        clientUri: null,
        mcpName: null,
        lastUsedAt: null,
        revokedAt: null,
      });
      expect(row.authorizedAt.getTime()).toBeGreaterThanOrEqual(before);
    }
    expect(await standing()).toMatchObject({ allProjects: false, clientName: 'Claude "é"' });
  });

  it("revives, renews and revokes in one answer, keeping each row's identity", async () => {
    await consent(["prj_one", "prj_two"], { clientName: "Claude" });
    await consent(["prj_one"], { clientName: "Claude" });
    await age();
    const [one, two] = await rows();
    expect(two?.revokedAt).not.toBeNull();

    await consent(["prj_two"], { allProjects: true });

    const [oneAfter, twoAfter] = await rows();
    expect(oneAfter).toEqual({ ...one, revokedAt: expect.any(Date) });
    expect(twoAfter).toEqual({
      ...two,
      clientName: null,
      revokedAt: null,
      authorizedAt: expect.any(Date),
    });
    expect(twoAfter?.authorizedAt.getTime()).toBeGreaterThan(1);
    // The standing row keeps a name it already had; the project rows do not.
    expect(await standing()).toMatchObject({ allProjects: true, clientName: "Claude" });
    expect((await standing())?.authorizedAt.getTime()).toBeGreaterThan(1);
  });

  it("revokes everything for an empty list, and dates a revocation only once", async () => {
    await consent(["prj_one", "prj_two"]);
    await consent(["prj_one"]);
    await age();

    await consent([]);

    const [one, two] = await rows();
    expect(one?.revokedAt?.getTime()).toBeGreaterThan(2);
    expect(two?.revokedAt?.getTime()).toBe(2);
  });

  it("leaves the project's own URL and other clients alone", async () => {
    await rememberAccountAuthorization(env, {
      userId: USER,
      clientId: "client_other",
      projectIds: ["prj_one"],
      allProjects: true,
      clientName: "Other",
      clientUri: undefined,
    });
    const others = () =>
      env.DB.prepare("SELECT * FROM project_clients WHERE client_id <> ?1 ORDER BY id")
        .bind(CLIENT)
        .all();
    const { results } = await others();
    expect(results).toHaveLength(2);

    await consent(["prj_two"]);
    await consent([]);

    expect((await others()).results).toEqual(results);
  });

  it("changes nothing when a project is gone or a later write fails", async () => {
    await consent(["prj_one"], { clientName: "Claude", allProjects: true });
    await age();
    const before = [await rows(), await standing()];

    await expect(consent(["prj_two", "prj_deleted"])).rejects.toThrow(/FOREIGN KEY/);
    expect([await rows(), await standing()]).toEqual(before);

    await whileAccountClientsRefuseWrites(async () => {
      await expect(consent(["prj_two"])).rejects.toThrow(/refused by the test/);
    });
    expect([await rows(), await standing()]).toEqual(before);
  });
});

describe("the account consent screen", () => {
  const page = (options: { allProjects: boolean; projects: number }) =>
    accountConsentPage({
      client: null,
      userEmail: "you@example.com",
      state: "state",
      scopes: [],
      redirectUri: "https://claude.example/api/mcp/callback",
      allProjects: options.allProjects,
      projects: Array.from({ length: options.projects }, (_, index) => ({
        id: `prj_${index}`,
        project: `project ${index}`,
        machine: "minipc",
        localPath: "/work",
        repository: null,
        locations: ["minipc"],
        granted: false,
      })),
    }).toString();

  it("offers everything and a chosen list, with one of them selected", async () => {
    const all = await page({ allProjects: true, projects: 2 });
    expect(all).toMatch(/value="all"\s+checked/);
    expect(all).not.toMatch(/value="chosen"\s+checked/);
    expect(all).toContain('name="project"');

    const chosen = await page({ allProjects: false, projects: 2 });
    expect(chosen).toMatch(/value="chosen"\s+checked/);
    expect(chosen).not.toMatch(/value="all"\s+checked/);
  });

  it("can be approved by an account that has no project yet", async () => {
    const empty = await page({ allProjects: false, projects: 0 });
    expect(empty).toMatch(/value="all"\s+checked/);
    expect(empty).toContain('value="approve"');
    expect(empty).not.toContain('name="project"');
  });
});
