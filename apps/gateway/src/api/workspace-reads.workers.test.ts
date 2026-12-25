import { env } from "cloudflare:test";
import type { WorkspaceValue } from "@exeora/protocol";
import { eq } from "drizzle-orm";
import { beforeEach, describe, expect, it } from "vitest";
import { attachMachine } from "../ai/fixtures.js";
import { db, schema } from "../db/client.js";
import { call as request } from "./clients-fixtures.js";

const OWNER = "usr_reads_owner";
const OTHER = "usr_reads_other";
const DEVICE = "dev_reads";
const PROJECT = "prj_reads";

const call = (path: string, body: unknown, userId = OWNER) =>
  request(path, { userId, method: "POST", body });

/** A CLI on the project's relay that answers every workspace call with `value`. */
const connectExecutor = (features: string[], value: (action: unknown) => unknown) =>
  attachMachine(OWNER, DEVICE, PROJECT, value as (action: unknown) => WorkspaceValue, features);

beforeEach(async () => {
  const database = db(env);
  for (const userId of [OWNER, OTHER]) {
    await database.delete(schema.users).where(eq(schema.users.id, userId)).run();
  }
  await database
    .insert(schema.users)
    .values([
      { id: OWNER, email: "reads-owner@example.com" },
      { id: OTHER, email: "reads-other@example.com" },
    ])
    .run();
  await database
    .insert(schema.devices)
    .values({ id: DEVICE, userId: OWNER, name: "reads machine", platform: "linux" })
    .run();
  await database
    .insert(schema.projects)
    .values({
      id: PROJECT,
      userId: OWNER,
      deviceId: DEVICE,
      name: "reads",
      slug: "reads",
      localPath: "/work/reads",
    })
    .run();
});

describe("workspace reads", () => {
  it("dispatches a read to the machine and answers with its value", async () => {
    const executor = await connectExecutor(
      ["source-control-v1", "source-control-v2", "workspace-v2"],
      (action) => ({
        kind: "tree",
        path: (action as { path: string }).path,
        entries: [{ name: "src", path: "src", type: "directory", ignored: false }],
        truncated: false,
      }),
    );
    const response = await call(`/api/projects/${PROJECT}/workspace/reads`, {
      action: "tree",
      path: "src",
    });
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({ kind: "tree", path: "src" });
    expect(executor.seen).toEqual([{ action: "tree", path: "src", showIgnored: false }]);
    executor.socket.close(1000, "done");
  });

  it("refuses a mutation, an unknown action and another owner", async () => {
    const mutation = await call(`/api/projects/${PROJECT}/workspace/reads`, {
      action: "file_write",
      path: "a.txt",
      content: "x",
    });
    expect(mutation.status).toBe(400);
    const unknown = await call(`/api/projects/${PROJECT}/workspace/reads`, { action: "nope" });
    expect(unknown.status).toBe(400);
    const other = await call(
      `/api/projects/${PROJECT}/workspace/reads`,
      { action: "status" },
      OTHER,
    );
    expect(other.status).toBe(404);
  });

  it("fails at once while the machine is offline", async () => {
    const response = await call(`/api/projects/${PROJECT}/workspace/reads`, { action: "log" });
    expect(response.status).toBe(409);
    expect(await response.json()).toMatchObject({ error: "LOCAL_EXECUTOR_OFFLINE" });
  });

  it("tells the actions route to send reads here", async () => {
    for (const action of [{ action: "log" }, { action: "search", query: "x" }]) {
      const response = await call(`/api/projects/${PROJECT}/workspace/actions`, action);
      expect(response.status).toBe(400);
      expect(await response.json()).toEqual({ error: "use_read_endpoint" });
    }
  });

  it("reports each tab's feature in the capabilities", async () => {
    const executor = await connectExecutor(["source-control-v1", "terminal-v1"], () => null);
    const response = await request(`/api/projects/${PROJECT}/workspace/capabilities`, {
      userId: OWNER,
    });
    expect(await response.json()).toEqual({
      online: true,
      sourceControl: true,
      sourceControlV2: false,
      files: false,
      search: false,
      terminal: true,
      workspaceRouting: true,
    });
    executor.socket.close(1000, "done");
  });
});
