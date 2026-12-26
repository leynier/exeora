import { env } from "cloudflare:test";
import { beforeEach, describe, expect, it } from "vitest";
import { accountChoice, rememberAccountAuthorization } from "./account-access.js";
import {
  CLIENT,
  decide,
  type Request,
  random,
  someRequest,
  someWorld,
  type World,
} from "./account-access-model-fixtures.js";
import { call, provider, seed, USER } from "./api/clients-fixtures.js";
import { rememberAuthorization } from "./clients.js";

/**
 * Who reaches what after a consent or a dashboard edit, against a model.
 *
 * The rows are written by SQL that takes a whole list at once. The model
 * says the same rules one project at a time, in plain code, and both start from
 * the same random contents: whole tables are compared, so a row that should not
 * have moved counts as much as one that should.
 */

const DAY = 86_400_000;
/** A case costs a few round trips to D1, and a slow runner ten times a desktop. */
const SLOW_D1 = 60_000;
const CASES = 60;

const insert = (table: string, rows: object[]) => {
  const columns = Object.keys(rows[0] ?? {});
  return env.DB.prepare(
    `INSERT INTO ${table} (${columns.join()})
     SELECT ${columns.map((column) => `value ->> '${column}'`).join()} FROM json_each(?1)`,
  ).bind(JSON.stringify(rows));
};

async function write({ projects, access, standing }: World) {
  const rows = Object.entries(projects).map(([id, user_id]) => ({
    id,
    user_id,
    device_id: "dev_c",
    name: id,
    slug: id,
    local_path: "/work",
  }));
  await env.DB.batch([
    env.DB.prepare("DELETE FROM project_clients"),
    env.DB.prepare("DELETE FROM account_clients"),
    env.DB.prepare("DELETE FROM projects"),
    insert("projects", rows),
    ...(access.length > 0 ? [insert("project_clients", access)] : []),
    ...(standing.length > 0 ? [insert("account_clients", standing)] : []),
  ]);
}

/** Rows in one order, with what the change made up replaced by its marker. */
function comparable(rows: object[]) {
  return rows
    .map((row) =>
      Object.fromEntries(
        Object.entries(row)
          .map(([column, value]) => {
            if (column === "id" && /^pcl_[0-9a-z]{22}$/.test(value)) return [column, "new"];
            const recent = typeof value === "number" && Math.abs(Date.now() - value) < DAY;
            return [column, recent ? "now" : value];
          })
          .sort(([a], [b]) => (String(a) < String(b) ? -1 : 1)),
      ),
    )
    .map((row) => JSON.stringify(row))
    .sort();
}

const table = async (name: string) =>
  (await env.DB.prepare(`SELECT * FROM ${name}`).all<Record<string, unknown>>()).results;

/** The database, with something done to each batch on its way in. */
const batching = (batch: (statements: D1PreparedStatement[]) => Promise<unknown>) =>
  ({ prepare: (query: string) => env.DB.prepare(query), batch }) as unknown as D1Database;

const failing = batching((statements) =>
  env.DB.batch([...statements, env.DB.prepare("SELECT json('not json')")]),
);

/** Carries the request out the way its page does, and says how it was answered. */
async function carryOut(request: Request, DB = request.interrupted ? failing : env.DB) {
  if (request.by === "edit") {
    const { projectIds, allProjects } = request;
    const response = await call("/api/account-clients/projects", {
      method: "PUT",
      bindings: { ...provider([]).bindings, DB },
      body: { clientId: CLIENT, projectIds, allProjects },
    });
    return response.status;
  }
  const form = new FormData();
  if (request.allProjects) form.set("access", "all");
  for (const id of request.projectIds) form.append("project", id);
  const choice = await accountChoice({ DB }, USER, form);
  return rememberAccountAuthorization(
    { DB },
    { userId: USER, clientId: CLIENT, ...choice, ...request.identity },
  ).then(
    () => 200,
    () => 500,
  );
}

beforeEach(() => seed({ revoked: false }));

describe("a change of account access", () => {
  it.each([1, 2, 3, 4, 5])(
    "leaves the rows the rules ask for, seed %i",
    async (seedNumber) => {
      const dice = random(seedNumber);
      const answers = new Set<string>();

      for (let index = 0; index < CASES; index += 1) {
        const world = someWorld(dice);
        const request = someRequest(world, dice);
        await write(world);

        const expected = structuredClone(world);
        let answer = decide(expected, request);
        // All of it or nothing: a failure in the last write leaves the old access.
        if (request.interrupted && answer === 200) answer = 500;
        const after = answer === 200 ? expected : world;

        const label = `case ${index}: ${JSON.stringify(request).slice(0, 300)}`;
        expect(await carryOut(request), label).toBe(answer);
        expect(comparable(await table("project_clients")), label).toEqual(comparable(after.access));
        expect(comparable(await table("account_clients")), label).toEqual(
          comparable(after.standing),
        );
        answers.add(`${request.by} ${answer}`);
      }

      // A model that never met a refusal or a failure would prove little.
      expect([...answers].sort()).toEqual([
        "consent 200",
        "consent 500",
        "edit 200",
        "edit 404",
        "edit 409",
        "edit 500",
      ]);
    },
    SLOW_D1,
  );

  // Two statements write this row: this one, and the one for a single project.
  // A column added to one of them only would show here.
  it("writes the row that authorizing a single project writes", async () => {
    const single = { userId: USER, projectId: "prj_one", endpoint: "account" as const };
    const identity = { clientName: "Claude", clientUri: "https://claude.example" };
    const written = async (clientId: string) => {
      const row = (await table("project_clients")).find((each) => each.client_id === clientId);
      const { client_id, ...rest } = row ?? {};
      expect(client_id).toBe(clientId);
      return comparable([rest]);
    };

    for (const earlier of ["none", "live", "revoked"]) {
      await env.DB.prepare("DELETE FROM project_clients").run();
      if (earlier !== "none") {
        for (const clientId of ["client_single", CLIENT]) {
          await rememberAuthorization(env, {
            ...single,
            clientId,
            clientName: "Old",
            clientUri: undefined,
          });
        }
        await env.DB.prepare(
          "UPDATE project_clients SET authorized_at = 1, last_used_at = 2, mcp_name = 'mcp', mcp_version = '1', revoked_at = ?1",
        )
          .bind(earlier === "revoked" ? 3 : null)
          .run();
      }
      await rememberAuthorization(env, { ...single, clientId: "client_single", ...identity });
      await rememberAccountAuthorization(env, {
        userId: USER,
        clientId: CLIENT,
        projectIds: ["prj_one"],
        allProjects: false,
        ...identity,
      });
      expect(await written(CLIENT), earlier).toEqual(await written("client_single"));
    }
  });
});

describe("a change of account access while something else happens", () => {
  const edit = (projectIds: string[]): Request => ({
    by: "edit",
    projectIds,
    allProjects: false,
    identity: { clientName: undefined, clientUri: undefined },
    interrupted: false,
  });
  const consent = (projectIds: string[], allProjects = false): Request => ({
    ...edit(projectIds),
    by: "consent",
    allProjects,
  });
  const reached = async () =>
    (await table("project_clients"))
      .filter((row) => row.client_id === CLIENT && row.revoked_at === null)
      .map((row) => row.project_id)
      .sort();
  /** The database, where `event` falls between what a request reads and what it writes. */
  const afterReading = (event: () => Promise<unknown>) =>
    batching(async (statements) => {
      await event();
      return env.DB.batch(statements);
    });

  it("ends as one of two consents given at once, never as a mixture", async () => {
    const many = Array.from({ length: 6 }, (_, index) => `prj_${index}`);
    const projects = Object.fromEntries(many.map((id) => [id, USER]));
    const everything = consent([], true);
    const some = consent(many.slice(0, 2));

    for (const pair of [
      [everything, some],
      [some, everything],
      [some, consent(many.slice(3))],
    ]) {
      await write({ projects, access: [], standing: [] });
      expect(await Promise.all(pair.map((request) => carryOut(request)))).toEqual([200, 200]);

      const [standing] = await table("account_clients");
      const ended = { projects: await reached(), all: standing?.all_projects };
      expect(
        pair.map(({ projectIds, allProjects }) => ({
          projects: allProjects ? many : projectIds,
          all: allProjects ? 1 : 0,
        })),
      ).toContainEqual(ended);
    }
  });

  it("does not bring back a project taken away while the edit was being prepared", async () => {
    await carryOut(consent(["prj_one"]));
    const DB = afterReading(() =>
      env.DB.prepare("UPDATE project_clients SET revoked_at = 1 WHERE client_id = ?1")
        .bind(CLIENT)
        .run(),
    );
    expect(await carryOut(edit(["prj_one", "prj_two"]), DB)).toBe(200);
    expect(await reached()).toEqual(["prj_two"]);
  });

  it("takes away what was given while the edit was being prepared, if it is not on the list", async () => {
    await carryOut(consent(["prj_one"]));
    const DB = afterReading(() => carryOut(consent(["prj_one", "prj_two"], true)));
    expect(await carryOut(edit(["prj_one"]), DB)).toBe(200);
    expect(await reached()).toEqual(["prj_one"]);
    expect((await table("account_clients"))[0]?.all_projects).toBe(0);
  });

  it("changes nothing when a project it adds is deleted at that moment", async () => {
    await carryOut(consent(["prj_one"]));
    const before = await table("project_clients");
    const DB = afterReading(() =>
      env.DB.prepare("DELETE FROM projects WHERE id = 'prj_two'").run(),
    );
    for (const request of [edit(["prj_two"]), { ...edit([]), allProjects: true }]) {
      await seed({ revoked: false });
      await env.DB.prepare("DELETE FROM project_clients").run();
      await insert("project_clients", before).run();
      expect(await carryOut(request, DB)).toBe(500);
      expect(await table("project_clients")).toEqual(before);
    }
  });
});
