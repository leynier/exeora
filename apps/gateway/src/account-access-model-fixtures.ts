import { OTHER, USER } from "./api/clients-fixtures.js";

/**
 * The rules of account access as a model: what the tables should hold after a
 * request, one project at a time and in plain code, and random contents and
 * requests to try it on. `account-access-model.workers.test.ts` compares it
 * with what the SQL writes.
 */

export const CLIENT = "client_model";

/** What the tables hold. A date the change itself wrote reads "now", a new id "new". */
type When = number | "now";
interface Access {
  id: string;
  user_id: string;
  project_id: string;
  endpoint: string;
  client_id: string;
  client_name: string | null;
  client_uri: string | null;
  mcp_name: string | null;
  mcp_version: string | null;
  authorized_at: When;
  last_used_at: When | null;
  revoked_at: When | null;
  created_at: When;
}
interface Standing {
  user_id: string;
  client_id: string;
  all_projects: number;
  client_name: string | null;
  client_uri: string | null;
  authorized_at: When;
  created_at: When;
}
export interface World {
  /** Every project, with its owner. */
  projects: Record<string, string>;
  access: Access[];
  standing: Standing[];
}
interface Identity {
  clientName: string | undefined;
  clientUri: string | undefined;
}

/** One request: what was asked for, and whether its last write is made to fail. */
export interface Request {
  by: "consent" | "edit";
  projectIds: string[];
  allProjects: boolean;
  identity: Identity;
  interrupted: boolean;
}

// ---- The rules ----

const held = (world: World) =>
  world.access.filter(
    (row) => row.user_id === USER && row.client_id === CLIENT && row.endpoint === "account",
  );
const live = (world: World) => held(world).filter((row) => row.revoked_at === null);
const owned = (world: World) =>
  Object.keys(world.projects).filter((id) => world.projects[id] === USER);

function grant(world: World, projectId: string, { clientName, clientUri }: Identity) {
  let row = held(world).find((candidate) => candidate.project_id === projectId);
  if (!row) {
    row = {
      id: "new",
      user_id: USER,
      project_id: projectId,
      endpoint: "account",
      client_id: CLIENT,
      client_name: null,
      client_uri: null,
      mcp_name: null,
      mcp_version: null,
      authorized_at: "now",
      last_used_at: null,
      revoked_at: null,
      created_at: "now",
    };
    world.access.push(row);
  }
  row.client_name = clientName ?? null;
  row.client_uri = clientUri ?? null;
  row.authorized_at = "now";
  row.revoked_at = null;
}

function revokeExcept(world: World, keep: string[]) {
  for (const row of live(world)) if (!keep.includes(row.project_id)) row.revoked_at = "now";
}

function stand(world: World, all: boolean, identity: Identity, consented: boolean) {
  let row = world.standing.find((each) => each.user_id === USER && each.client_id === CLIENT);
  if (!row) {
    row = {
      user_id: USER,
      client_id: CLIENT,
      all_projects: 0,
      client_name: null,
      client_uri: null,
      authorized_at: "now",
      created_at: "now",
    };
    world.standing.push(row);
  }
  row.all_projects = all ? 1 : 0;
  // A name it already had outlives a client that no longer gives one.
  row.client_name = identity.clientName ?? row.client_name;
  row.client_uri = identity.clientUri ?? row.client_uri;
  if (consented) row.authorized_at = "now";
}

/** Changes the world as the request should, and says how it is answered. */
export function decide(world: World, request: Request): number {
  // An id that is not this user's is dropped, never refused.
  const chosen = owned(world).filter(
    (id) => request.allProjects || request.projectIds.includes(id),
  );

  if (request.by === "consent") {
    for (const id of chosen) grant(world, id, request.identity);
    revokeExcept(world, chosen);
    stand(world, request.allProjects, request.identity, true);
    return 200;
  }

  const everything = world.standing.find(
    (row) => row.user_id === USER && row.client_id === CLIENT && row.all_projects === 1,
  );
  const rows = held(world);
  if (rows.length === 0 && !everything) return 404;

  // An edit is not a consent: the client keeps the name it is known by, and a
  // project it already reaches keeps its date.
  const known = rows.find((row) => row.client_name !== null) ?? rows[0] ?? everything;
  const identity = {
    clientName: known?.client_name ?? undefined,
    clientUri: known?.client_uri ?? undefined,
  };
  const reached = live(world).map((row) => row.project_id);
  const missing = chosen.filter((id) => !reached.includes(id));

  if (request.allProjects) {
    // A client that was cut off does not come back by asking for everything.
    if (reached.length === 0 && !everything) return 409;
    for (const id of missing) grant(world, id, identity);
    stand(world, true, identity, false);
    return 200;
  }

  // A list that names only strangers is a stale page, not "take it all away".
  if (request.projectIds.length > 0 && chosen.length === 0) return 404;
  for (const id of missing) grant(world, id, identity);
  revokeExcept(world, chosen);
  if (everything) everything.all_projects = 0;
  return 200;
}

// ---- Random worlds ----

/** Mulberry32: the same cases on every run. */
export function random(seed: number) {
  let state = seed;
  const next = () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const chance = (odds: number) => next() < odds;
  const pick = <T>(from: readonly T[]) => from[Math.floor(next() * from.length)] as T;
  return { chance, pick };
}
type Random = ReturnType<typeof random>;

const NAMED = { client_name: `Old "é" 'x'`, client_uri: "https://old.example" };
const NAMELESS = { client_name: null, client_uri: null };

export function someWorld({ chance, pick }: Random): World {
  const world: World = { projects: {}, access: [], standing: [] };
  // Now and then more than the hundred parameters D1 takes in one statement.
  const count = chance(0.1) ? pick([90, 91, 130]) : pick([0, 1, 2, 3, 5, 8]);
  for (let index = 0; index < count; index += 1) world.projects[`prj_"é'${index}`] = USER;
  world.projects.prj_foreign = OTHER;

  const add = (user: string, project: string, client: string, endpoint: string) =>
    world.access.push({
      id: `pcl_${world.access.length}`,
      user_id: user,
      project_id: project,
      endpoint,
      client_id: client,
      ...(chance(0.7) ? NAMED : NAMELESS),
      mcp_name: chance(0.5) ? "mcp" : null,
      mcp_version: chance(0.5) ? "1.0" : null,
      authorized_at: pick([1, 2, 3]),
      last_used_at: chance(0.5) ? 4 : null,
      revoked_at: chance(0.4) ? pick([5, 6]) : null,
      created_at: 1,
    });
  const connected = chance(0.85);
  for (const id of Object.keys(world.projects)) {
    if (world.projects[id] !== USER) add(OTHER, id, CLIENT, "account");
    else if (connected && chance(0.6)) add(USER, id, CLIENT, "account");
    if (chance(0.3)) add(world.projects[id] as string, id, CLIENT, "project");
    if (chance(0.3)) add(world.projects[id] as string, id, "client_other", "account");
  }

  for (const [user, client, odds] of [
    [USER, CLIENT, 0.6],
    [USER, "client_other", 0.5],
    [OTHER, CLIENT, 0.5],
  ] as const) {
    if (!chance(odds)) continue;
    world.standing.push({
      user_id: user,
      client_id: client,
      all_projects: chance(0.5) ? 1 : 0,
      ...(chance(0.7) ? NAMED : NAMELESS),
      authorized_at: 2,
      created_at: 1,
    });
  }
  return world;
}

export function someRequest(world: World, { chance, pick }: Random): Request {
  const share = pick([0, 0.3, 0.7, 1]);
  const projectIds = owned(world).filter(() => chance(share));
  if (chance(0.3)) projectIds.push(...projectIds.slice(0, 2));
  if (chance(0.3)) projectIds.push("prj_foreign", "prj_unknown");
  return {
    by: pick(["consent", "edit"]),
    projectIds,
    allProjects: chance(0.3),
    identity: chance(0.7)
      ? { clientName: `New "é" 'y'`, clientUri: "https://new.example" }
      : { clientName: undefined, clientUri: undefined },
    interrupted: chance(0.15),
  };
}
