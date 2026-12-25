import type { AccountClient } from "./api.js";
import type { ProjectLocation, Workspace } from "./api-types.js";

/** Records the tests of the dashboard's models share. Not a `.test.ts` file, so vitest does not collect it. */

export const location = (patch: Partial<ProjectLocation>): ProjectLocation => ({
  id: "loc_laptop",
  kind: "local",
  deviceId: "dev_laptop",
  name: "laptop",
  slug: "laptop",
  localPath: "/work/widgets",
  status: "ready",
  error: null,
  errorCode: null,
  default: true,
  online: true,
  state: "online",
  createdAt: 1,
  ...patch,
});

export const workspace = (patch: Partial<Workspace>): Workspace => ({
  id: "wsp_login",
  projectId: "prj_widgets",
  slug: "fix-login",
  name: "fix/login",
  branch: "fix/login",
  localPath: "/work/widgets/.worktrees/fix-login",
  managed: true,
  deviceId: "dev_laptop",
  cloud: false,
  machine: "laptop",
  createdAt: 1,
  updatedAt: 1,
  ...patch,
});

export const client = (patch: Partial<AccountClient>): AccountClient => ({
  clientId: "client_chatgpt",
  clientName: "ChatGPT",
  clientUri: null,
  mcpName: null,
  mcpVersion: null,
  authorizedAt: 1,
  lastUsedAt: null,
  allProjects: false,
  projects: [{ id: "pcl_1", projectId: "prj_1", revokedAt: null }],
  ...patch,
});
