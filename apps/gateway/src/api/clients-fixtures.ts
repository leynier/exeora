import { createExecutionContext, env } from "cloudflare:test";
import { eq } from "drizzle-orm";
import { db, schema } from "../db/client.js";
import { api } from "./index.js";

/**
 * The world the client tests run against, and the stub that stands in for the
 * OAuth provider.
 *
 * Shared by the per-project and account-URL suites because they are two halves
 * of the same table and must be seeded identically: a difference in the fixture
 * would look like a difference in behaviour.
 *
 * Not a `.test.ts` file, so vitest does not collect it as a suite of its own.
 */

export const USER = "usr_clients_test";
export const OTHER = "usr_someone_else";

export const CLI_CLIENT = "first_party_cli";
export const DASHBOARD_CLIENT = "first_party_dashboard";

export interface Recorded {
  revoked: string[];
  deleted: string[];
}

/** Stands in for `@cloudflare/workers-oauth-provider` and its KV namespace. */
export function provider(
  grants: Array<{
    id: string;
    clientId: string;
    projectId: string | null;
    /** Present instead of `projectId` on a grant made through the account URL. */
    projectIds?: string[];
  }>,
) {
  const recorded: Recorded = { revoked: [], deleted: [] };

  const bindings = {
    OAUTH_PROVIDER: {
      listUserGrants: async (userId: string) => ({
        items: grants.map((grant) => ({
          id: grant.id,
          clientId: grant.clientId,
          userId,
          scope: [],
          metadata: {
            projectId: grant.projectId,
            ...(grant.projectIds ? { projectIds: grant.projectIds } : {}),
          },
          createdAt: 0,
        })),
      }),
      revokeGrant: async (grantId: string) => {
        recorded.revoked.push(grantId);
      },
      lookupClient: async (clientId: string) => ({ clientId }),
    },
    // The two first-party ids are already registered, so asking for them is a
    // read and never registers anything.
    OAUTH_KV: {
      get: async (key: string) =>
        key === "cli_client_id"
          ? CLI_CLIENT
          : key === "dashboard_client_id"
            ? DASHBOARD_CLIENT
            : null,
      put: async () => undefined,
      // Unregistering a client goes through the real provider, which looks for
      // its grants here and then removes its record.
      list: async () => ({ keys: [], list_complete: true }),
      delete: async (key: string) => {
        recorded.deleted.push(key.replace(/^client:/, ""));
      },
    },
  };

  return { recorded, bindings };
}

export function call(
  path: string,
  options: {
    method?: string;
    userId?: string;
    bindings?: Record<string, unknown>;
    body?: unknown;
  } = {},
) {
  const request = new Request(`https://exeora.dev${path}`, {
    method: options.method ?? "GET",
    ...(options.body === undefined
      ? {}
      : {
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(options.body),
        }),
  });
  const ctx = createExecutionContext();
  // What the OAuth provider attaches once it has validated the bearer token.
  (ctx as { props?: { userId: string; scopes: string[] } }).props = {
    userId: options.userId ?? USER,
    scopes: ["dashboard:manage"],
  };

  return api.fetch(request, { ...env, ...options.bindings } as typeof env, ctx);
}

/**
 * Two projects, and a client authorized against both, so "revoke here" and
 * "delete here" can be shown not to reach the other one.
 */
export async function seed({ revoked }: { revoked: boolean }) {
  const database = db(env);

  for (const id of [USER, OTHER]) {
    await database.delete(schema.users).where(eq(schema.users.id, id)).run();
  }

  await database
    .insert(schema.users)
    .values([
      { id: USER, email: "you@example.com" },
      { id: OTHER, email: "someone@example.com" },
    ])
    .run();

  await database
    .insert(schema.devices)
    .values({ id: "dev_c", userId: USER, name: "minipc", platform: "linux" })
    .run();

  await database
    .insert(schema.projects)
    .values([
      {
        id: "prj_one",
        userId: USER,
        deviceId: "dev_c",
        name: "api",
        slug: "api-c",
        localPath: "/work/api",
      },
      {
        id: "prj_two",
        userId: USER,
        deviceId: "dev_c",
        name: "web",
        slug: "web-c",
        localPath: "/work/web",
      },
    ])
    .run();

  await database
    .insert(schema.projectClients)
    .values({
      id: "pcl_one",
      userId: USER,
      projectId: "prj_one",
      clientId: "client_claude",
      clientName: "Claude",
      authorizedAt: new Date(),
      revokedAt: revoked ? new Date() : null,
    })
    .run();
}

/** Authorizes the same client against the second project too. */
export async function alsoOnSecondProject(clientId = "client_claude") {
  await db(env)
    .insert(schema.projectClients)
    .values({
      id: "pcl_two",
      userId: USER,
      projectId: "prj_two",
      clientId,
      clientName: "Claude",
      authorizedAt: new Date(),
    })
    .run();
}

export const surviving = async () => {
  const clients = await db(env)
    .select()
    .from(schema.projectClients)
    .where(eq(schema.projectClients.userId, USER))
    .all();
  return { clients: clients.map((row) => row.id) };
};

/** The real database, counting round trips: a batch is one, whatever it holds. */
export function countedDatabase() {
  const trips = { count: 0 };
  const originals = new WeakMap<object, D1PreparedStatement>();

  const counted = (statement: D1PreparedStatement): D1PreparedStatement => {
    const proxy = new Proxy(statement, {
      get(target, key) {
        const value = Reflect.get(target, key, target);
        if (typeof value !== "function") return value;
        return (...args: unknown[]) => {
          if (key === "bind") return counted(value.apply(target, args));
          trips.count += 1;
          return value.apply(target, args);
        };
      },
    });
    originals.set(proxy, statement);
    return proxy;
  };

  const DB = {
    prepare: (query: string) => counted(env.DB.prepare(query)),
    batch: (statements: D1PreparedStatement[]) => {
      trips.count += 1;
      return env.DB.batch(statements.map((statement) => originals.get(statement) ?? statement));
    },
  } as unknown as D1Database;

  return { DB, trips };
}

/** Makes the last write of an access change fail, after the project rows were written. */
export async function whileAccountClientsRefuseWrites(run: () => Promise<void>) {
  for (const event of ["INSERT", "UPDATE"]) {
    await env.DB.prepare(
      `CREATE TRIGGER refuse_${event} BEFORE ${event} ON account_clients
       BEGIN SELECT RAISE(ABORT, 'refused by the test'); END`,
    ).run();
  }
  try {
    await run();
  } finally {
    await env.DB.prepare("DROP TRIGGER refuse_INSERT").run();
    await env.DB.prepare("DROP TRIGGER refuse_UPDATE").run();
  }
}
