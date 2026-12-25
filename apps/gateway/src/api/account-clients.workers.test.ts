import { env } from "cloudflare:test";
import { and, eq } from "drizzle-orm";
import { describe, expect, it } from "vitest";
import { db, schema } from "../db/client.js";
import {
  call,
  countedDatabase,
  OTHER,
  provider,
  seed,
  USER,
  whileAccountClientsRefuseWrites,
} from "./clients-fixtures.js";

/**
 * The account URL, where one client reaches several projects.
 *
 * The rows are the same table, which is what makes the dashboard's per-project
 * revoke work here too, but `endpoint` keeps the two consents apart: an
 * application authorized both ways holds two grants, and taking one away must
 * leave the other standing.
 */
describe("clients on the account URL", () => {
  async function seedAccount(projectIds: string[]) {
    await seed({ revoked: false });

    await db(env)
      .insert(schema.projectClients)
      .values(
        projectIds.map((projectId, index) => ({
          id: `pcl_acct_${index}`,
          userId: USER,
          projectId,
          clientId: "client_claude",
          endpoint: "account" as const,
          clientName: "Claude",
          authorizedAt: new Date(),
        })),
      )
      .run();
  }

  const accountRows = async () =>
    db(env)
      .select()
      .from(schema.projectClients)
      .where(
        and(eq(schema.projectClients.userId, USER), eq(schema.projectClients.endpoint, "account")),
      )
      .all();

  it("groups one entry per client rather than one per project", async () => {
    await seedAccount(["prj_one", "prj_two"]);

    const body = (await (await call("/api/account-clients")).json()) as Array<
      Record<string, unknown>
    >;

    expect(body).toHaveLength(1);
    expect(body[0]).toMatchObject({ clientId: "client_claude" });
    expect(body[0]).not.toHaveProperty("activeProjectId");

    const reached = (body[0]?.projects ?? []) as Array<{ projectId: string }>;
    expect(reached.map((entry) => entry.projectId).sort()).toEqual(["prj_one", "prj_two"]);
  });

  it("has no active-project API or persistence left", async () => {
    await seedAccount(["prj_one"]);

    const response = await call("/api/account-clients/active-project", {
      method: "PUT",
      body: { clientId: "client_claude", projectId: "prj_one" },
    });
    const table = await env.DB.prepare(
      "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'active_projects'",
    ).first();

    expect(response.status).toBe(404);
    expect(table).toBeNull();
  });

  /**
   * A call resolves to one project and marks only that project's row, while one
   * consent writes every row with the same `authorizedAt`. Summarising the
   * client from whichever row sorts first would report a connection used minutes
   * ago as never used, whenever the project it works in is not the newest.
   */
  it("reports the most recent use across every project, not the newest row's", async () => {
    await seedAccount(["prj_one", "prj_two"]);

    const used = new Date();
    await db(env)
      .update(schema.projectClients)
      .set({ lastUsedAt: used, mcpName: "claude-code", mcpVersion: "2.0.0" })
      .where(eq(schema.projectClients.projectId, "prj_two"))
      .run();

    const body = (await (await call("/api/account-clients")).json()) as Array<
      Record<string, unknown>
    >;

    expect(body[0]).toMatchObject({
      lastUsedAt: used.getTime(),
      mcpName: "claude-code",
      mcpVersion: "2.0.0",
    });
  });

  it("leaves the per-project list showing only its own rows", async () => {
    await seedAccount(["prj_two"]);

    const body = (await (await call("/api/clients")).json()) as Array<Record<string, unknown>>;

    expect(body.map((row) => row.endpoint).sort()).toEqual(["account", "project"]);
  });

  it("treats the submitted list as the whole access list", async () => {
    await seedAccount(["prj_one", "prj_two"]);

    const response = await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "client_claude", projectIds: ["prj_two"] },
    });

    expect(response.status).toBe(200);

    const rows = await accountRows();
    expect(Object.fromEntries(rows.map((row) => [row.projectId, row.revokedAt === null]))).toEqual({
      prj_one: false,
      prj_two: true,
    });
  });

  it("restores a project that comes back, rather than adding a second row", async () => {
    await seedAccount(["prj_one"]);

    await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "client_claude", projectIds: [] },
    });
    await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "client_claude", projectIds: ["prj_one"] },
    });

    const rows = await accountRows();
    expect(rows).toHaveLength(1);
    expect(rows[0]?.revokedAt).toBeNull();
  });

  /**
   * Emptying the list is how this page cuts a connection off, and the dashboard
   * asks first. A list that arrives non-empty and narrows to nothing is a stale
   * tab, not that decision, and must not take the token away on its behalf.
   */
  it("refuses a non-empty list whose every project is stale", async () => {
    await seedAccount(["prj_one"]);

    const { recorded, bindings } = provider([
      { id: "grant_acct", clientId: "client_claude", projectId: null, projectIds: ["prj_one"] },
    ]);

    const response = await call("/api/account-clients/projects", {
      method: "PUT",
      bindings,
      body: { clientId: "client_claude", projectIds: ["prj_gone", "prj_someone_else"] },
    });

    expect(response.status).toBe(404);
    expect(recorded.revoked).toEqual([]);

    const rows = await accountRows();
    expect(rows.map((row) => row.revokedAt)).toEqual([null]);
  });

  it("drops a project that is not the caller's", async () => {
    await seedAccount(["prj_one"]);

    await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "client_claude", projectIds: ["prj_one", "prj_someone_else"] },
    });

    const rows = await accountRows();
    expect(rows.map((row) => row.projectId)).toEqual(["prj_one"]);
  });

  it("keeps the consent date of what it leaves alone", async () => {
    await seedAccount(["prj_one"]);
    await env.DB.prepare(
      "UPDATE project_clients SET authorized_at = 1 WHERE id = 'pcl_acct_0'",
    ).run();

    for (const body of [
      { projectIds: ["prj_one", "prj_two"] },
      { projectIds: [], allProjects: true },
    ]) {
      await env.DB.prepare("DELETE FROM project_clients WHERE project_id = 'prj_two'").run();
      const response = await call("/api/account-clients/projects", {
        method: "PUT",
        body: { clientId: "client_claude", ...body },
      });
      expect(response.status).toBe(200);

      const dates = Object.fromEntries(
        (await accountRows()).map((row) => [row.projectId, row.authorizedAt.getTime()]),
      );
      expect(dates.prj_one).toBe(1);
      expect(dates.prj_two).toBeGreaterThan(1);
    }
  });

  it("costs the same round trips for one new project as for many", async () => {
    const ids = Array.from({ length: 60 }, (_, index) => `prj_many_${index}`);
    const edits = [
      (projectIds: string[]) => ({ projectIds }),
      () => ({ projectIds: [], allProjects: true }),
    ];

    for (const edit of edits) {
      const trips: number[] = [];
      for (const added of [["prj_two"], ids]) {
        await seedAccount(["prj_one"]);
        await env.DB.prepare(
          `INSERT INTO projects (id, user_id, device_id, name, slug, local_path)
           SELECT value, ?2, 'dev_c', value, value, '/work' FROM json_each(?1)
           WHERE value <> 'prj_two'`,
        )
          .bind(JSON.stringify(added), USER)
          .run();

        const counted = countedDatabase();
        const response = await call("/api/account-clients/projects", {
          method: "PUT",
          bindings: { DB: counted.DB },
          body: { clientId: "client_claude", ...edit(["prj_one", ...added]) },
        });
        expect(response.status).toBe(200);
        trips.push(counted.trips.count);
      }
      expect(trips[1]).toBe(trips[0]);
    }
  });

  it("leaves the list as it was when a write fails halfway", async () => {
    await seedAccount(["prj_one"]);
    await env.DB.prepare(
      "INSERT INTO account_clients (user_id, client_id, all_projects, authorized_at) VALUES (?1, 'client_claude', 0, 1)",
    )
      .bind(USER)
      .run();
    const before = await accountRows();

    await whileAccountClientsRefuseWrites(async () => {
      for (const body of [{ projectIds: ["prj_two"] }, { projectIds: [], allProjects: true }]) {
        const response = await call("/api/account-clients/projects", {
          method: "PUT",
          body: { clientId: "client_claude", ...body },
        });
        expect(response.status).toBe(500);
      }
    });

    expect(await accountRows()).toEqual(before);
  });

  it("does not revive a client whose token was cut off by asking for everything", async () => {
    await seedAccount(["prj_one"]);
    await env.DB.prepare("UPDATE project_clients SET revoked_at = 1 WHERE id = 'pcl_acct_0'").run();

    const response = await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "client_claude", projectIds: [], allProjects: true },
    });

    expect(response.status).toBe(409);
    expect((await accountRows()).map((row) => row.revokedAt?.getTime())).toEqual([1]);
  });

  it("never touches the row granted through the project's own URL", async () => {
    await seedAccount(["prj_one"]);

    await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "client_claude", projectIds: [] },
    });

    const perProject = await db(env)
      .select({ revokedAt: schema.projectClients.revokedAt })
      .from(schema.projectClients)
      .where(eq(schema.projectClients.id, "pcl_one"))
      .get();

    expect(perProject?.revokedAt).toBeNull();
  });

  /**
   * An account grant is one token for `/mcp`, shared by every project on the
   * connection. Revoking one project must leave it alone, or removing a
   * repository from a client would cut off every other at the same time.
   */
  it("keeps the grant while any project is left, and drops it with the last", async () => {
    await seedAccount(["prj_one", "prj_two"]);

    const first = provider([
      { id: "grant_acct", clientId: "client_claude", projectId: null, projectIds: ["prj_one"] },
    ]);
    await call("/api/clients/pcl_acct_0", { method: "DELETE", bindings: first.bindings });
    expect(first.recorded.revoked).toEqual([]);

    const second = provider([
      { id: "grant_acct", clientId: "client_claude", projectId: null, projectIds: ["prj_one"] },
    ]);
    await call("/api/clients/pcl_acct_1", { method: "DELETE", bindings: second.bindings });
    expect(second.recorded.revoked).toEqual(["grant_acct"]);
  });

  it("takes the token too when the list is emptied from the dashboard", async () => {
    await seedAccount(["prj_one"]);

    const { recorded, bindings } = provider([
      { id: "grant_acct", clientId: "client_claude", projectId: null, projectIds: ["prj_one"] },
      // A grant for the same client on its own project URL, which this must not
      // touch: that is a different consent and nobody asked to end it.
      { id: "grant_project", clientId: "client_claude", projectId: "prj_one" },
    ]);

    await call("/api/account-clients/projects", {
      method: "PUT",
      bindings,
      body: { clientId: "client_claude", projectIds: [] },
    });

    expect(recorded.revoked).toEqual(["grant_acct"]);
  });

  it("shows one account nothing of another's", async () => {
    await seedAccount(["prj_one"]);

    expect(await (await call("/api/account-clients", { userId: OTHER })).json()).toEqual([]);
    expect(
      (
        await call("/api/account-clients/projects", {
          method: "PUT",
          userId: OTHER,
          body: { clientId: "client_claude", projectIds: ["prj_one"] },
        })
      ).status,
    ).toBe(404);
  });

  it("chunks account access edits before building the project query", async () => {
    await seedAccount(["prj_one"]);

    // The local SQLite runtime can accept more binds than production D1.
    // Enforce D1's 100-parameter ceiling while still executing real queries.
    const limitedDatabase = new Proxy(env.DB, {
      get(target, key) {
        if (key === "prepare") {
          return (query: string) => {
            const statement = target.prepare(query);
            return new Proxy(statement, {
              get(prepared, property) {
                if (property === "bind") {
                  return (...values: unknown[]) => {
                    if (values.length > 100) throw new Error("D1 bind parameter limit exceeded");
                    return prepared.bind(...values);
                  };
                }
                const value = Reflect.get(prepared, property, prepared);
                return typeof value === "function" ? value.bind(prepared) : value;
              },
            });
          };
        }
        const value = Reflect.get(target, key, target);
        return typeof value === "function" ? value.bind(target) : value;
      },
    });

    const overD1Limit = await call("/api/account-clients/projects", {
      method: "PUT",
      bindings: { DB: limitedDatabase },
      body: {
        clientId: "client_claude",
        projectIds: Array.from({ length: 130 }, (_, i) => `p${i}`),
      },
    });
    expect(overD1Limit.status).toBe(404);

    const tooMany = await call("/api/account-clients/projects", {
      method: "PUT",
      body: {
        clientId: "client_claude",
        projectIds: Array.from({ length: 501 }, (_, i) => `p${i}`),
      },
    });
    expect(tooMany.status).toBe(400);

    const tooLong = await call("/api/account-clients/projects", {
      method: "PUT",
      body: { clientId: "x".repeat(2001), projectIds: [] },
    });
    expect(tooLong.status).toBe(400);
  });
});
