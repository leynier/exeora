import { env, runInDurableObject } from "cloudflare:test";
import { inspect } from "node:util";
import { count, eq, sql } from "drizzle-orm";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { payload, post } from "../mcp-fixtures.js";
import { db, schema } from "./client.js";
import { QueryError } from "./query-error.js";
import { call, storedUser } from "./query-error-fixtures.js";

/**
 * What an error of the database says, wherever it is caught: enough to find
 * the fault, and none of the values of the query.
 */

const USER = "usr_query_error";
const VALUES = {
  email: "someone@query-error.example",
  name: "name-of-the-machine",
  secret: "v1.ciphertext.of-a-secret",
  path: "/home/someone/project",
};
const SAID = new RegExp([USER, ...Object.values(VALUES)].join("|").replaceAll(".", "\\."));

const failure = (query: Promise<unknown>): Promise<Error> =>
  query.then(
    () => {
      throw new Error("expected the query to fail");
    },
    (error) => error as Error,
  );

/** All of an error that a log, a row or an answer could show. */
const everything = (error: unknown) =>
  [
    String(error),
    (error as Error).stack,
    inspect(error, { depth: null, showHidden: true }),
    JSON.stringify(error, Object.getOwnPropertyNames(error)),
  ].join("\n");

/** A database that refuses the queries that begin like this, as D1 does: when they are run. */
const refusing = (beginning: RegExp, reason = "D1_ERROR: not now: SQLITE_BUSY") =>
  new Proxy(env.DB, {
    get(target, name) {
      if (name !== "prepare") return Reflect.get(target, name).bind?.(target);
      return (query: string) => {
        const statement = target.prepare(query);
        if (!beginning.test(query)) return statement;
        const refuse = () => Promise.reject(new Error(reason));
        const refused = { run: refuse, all: refuse, raw: refuse };
        return { bind: () => refused, ...refused };
      };
    },
  });

beforeEach(() => storedUser(USER, VALUES.email));
afterEach(() => {
  vi.restoreAllMocks();
});

describe("a query that D1 refuses", () => {
  it("says what broke and where, and no value", async () => {
    const twice = await failure(
      db(env).insert(schema.users).values({ id: USER, email: VALUES.email }).run(),
    );
    expect(twice).toBeInstanceOf(QueryError);
    expect(twice.message).toMatch(/^Database insert on users failed: .*UNIQUE constraint failed/);
    expect(everything(twice)).not.toMatch(SAID);

    const orphan = await failure(
      db(env)
        .insert(schema.devices)
        .values({ id: "dev_q", userId: "usr_nobody", name: VALUES.name, platform: "linux" })
        .run(),
    );
    expect(orphan.message).toMatch(/^Database insert on devices failed: .*FOREIGN KEY/);
    expect(everything(orphan)).not.toMatch(SAID);
  });

  it.each([
    [
      "select",
      /^select/,
      () =>
        db(broken(/^select/))
          .select()
          .from(schema.users)
          .where(mine())
          .get(),
    ],
    [
      "select",
      /^select/,
      () =>
        db(broken(/^select/))
          .select({ n: count() })
          .from(schema.users)
          .where(mine())
          .all(),
    ],
    ["select", /^select/, () => db(broken(/^select/)).query.users.findFirst({ where: mine() })],
    [
      "update",
      /^update/,
      () =>
        db(broken(/^update/))
          .update(schema.users)
          .set({ email: VALUES.secret })
          .where(mine())
          .run(),
    ],
    [
      "delete",
      /^delete/,
      () =>
        db(broken(/^delete/))
          .delete(schema.users)
          .where(mine())
          .run(),
    ],
    [
      "insert",
      /^insert/,
      () =>
        db(broken(/^insert/))
          .insert(schema.users)
          .values({ id: USER, email: VALUES.email })
          .returning()
          .get(),
    ],
    [
      "update",
      /^update/,
      () =>
        db(broken(/^update/)).run(
          sql`update users set email = ${VALUES.secret} where id = ${USER}`,
        ),
    ],
  ])("names the kind and the table of a failed %s", async (kind, _beginning, query) => {
    const error = await failure(query());
    expect(error.message).toBe(`Database ${kind} on users failed: D1_ERROR: not now: SQLITE_BUSY`);
    expect(everything(error)).not.toMatch(SAID);
  });

  it("leaves out whatever the database quotes", async () => {
    const reason = `D1_TYPE_ERROR: Type 'object' not supported for value '${VALUES.secret}'`;
    const on = { DB: refusing(/^delete/, reason) };
    const error = await failure(db(on).delete(schema.users).where(mine()).run());
    expect(error.message).toBe(
      "Database delete on users failed: D1_TYPE_ERROR: Type … not supported for value …",
    );
  });

  it("leaves out a value that stands there without quotes", async () => {
    const reason = `D1_TYPE_ERROR: Type 'object' not supported for value ${VALUES.secret}, it's\n${VALUES.email}`;
    const on = { DB: refusing(/^delete/, reason) };
    const error = await failure(db(on).delete(schema.users).where(mine()).run());
    expect(error.message).toBe(
      "Database delete on users failed: D1_TYPE_ERROR: Type … not supported for value …",
    );
  });

  it("still tells where in the gateway it was asked", async () => {
    async function theCallerOfTheQuery() {
      return await db(broken(/^delete/))
        .delete(schema.users)
        .where(mine())
        .run();
    }
    expect((await failure(theCallerOfTheQuery())).stack).toContain("theCallerOfTheQuery");
  });

  it("changes nothing of a query that works", async () => {
    const row = await db(env).select().from(schema.users).where(mine()).get();
    expect(row).toMatchObject({ id: USER, email: VALUES.email });
    const { meta } = await db(env).delete(schema.users).where(mine()).run();
    expect(meta.changes).toBe(1);
  });
});

const mine = () => eq(schema.users.id, USER);
const broken = (beginning: RegExp) => ({ DB: refusing(beginning) });

describe("a request that fails because of it", () => {
  it("logs and answers without the values", async () => {
    const logged: unknown[][] = [];
    for (const name of ["log", "info", "warn", "error", "debug"] as const) {
      vi.spyOn(console, name).mockImplementation((...args) => {
        logged.push(args);
      });
    }
    const on = { ...env, DB: refusing(/^\s*insert into devices/i) } as unknown as Env;
    const response = await call("/api/devices", USER, on, {
      name: VALUES.name,
      platform: "linux",
    });
    expect(response.status).toBe(500);
    expect(await response.text()).not.toMatch(SAID);
    const text = logged.flat().map(everything).join("\n");
    expect(text).toContain("Database insert on devices failed: D1_ERROR: not now");
    expect(text).not.toMatch(SAID);
  });

  it("answers a tool call without the values", async () => {
    const response = await post(
      {
        jsonrpc: "2.0",
        id: 1,
        method: "tools/call",
        params: { name: "read_file", arguments: { path: "a.txt" } },
      },
      {
        dispatch: () =>
          db(broken(/^update/))
            .update(schema.users)
            .set({ name: VALUES.name })
            .where(mine())
            .run(),
      },
    );
    const text = JSON.stringify(await payload(response));
    expect(text).toContain("Database update on users failed");
    expect(text).not.toMatch(SAID);
  });
});

describe("what does not go through Drizzle", () => {
  it("carries no value either: a statement, a batch and an object's storage", async () => {
    const insert = () =>
      env.DB.prepare("INSERT INTO users (id, email) VALUES (?1, ?2)").bind(USER, VALUES.email);
    const errors = [await failure(insert().run()), await failure(env.DB.batch([insert()]))];
    await runInDurableObject(
      env.DEVICE_RELAY.getByName("query-error"),
      async (_instance, { storage }) => {
        const large = VALUES.secret.repeat(200_000);
        errors.push(await failure((async () => storage.put("key", large))()));
        const strange = { secret: VALUES.secret, call: () => VALUES.path };
        errors.push(await failure((async () => storage.put("key", strange))()));
      },
    );
    for (const error of errors) {
      expect(error.message.length).toBeGreaterThan(5);
      expect(everything(error)).not.toMatch(SAID);
    }
  });
});
