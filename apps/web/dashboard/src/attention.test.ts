import { describe, expect, it } from "vitest";
import type { Project } from "./api.js";
import type { Machine } from "./api-projects.js";
import { attentionItems, olderThan } from "./attention.js";
import { client } from "./test-fixtures.js";

const project = {
  id: "prj_widgets",
  name: "Widgets",
  locations: [
    { id: "loc_a", kind: "local", name: "laptop", status: "ready", error: null },
    {
      id: "loc_b",
      kind: "local",
      name: "desktop",
      status: "error",
      error: "The repository refused access. Check the credentials on desktop.",
    },
  ],
  github: { fullName: "example/widgets", private: true, lostAccess: true },
} as unknown as Project;

const failed = {
  deviceId: "dev_failed",
  kind: "cloud",
  state: "failed",
  project: { id: "prj_widgets", slug: "widgets", name: "Widgets" },
  workspace: { id: "wsp_1", slug: "fix-login", branch: "fix/login" },
  error: "The machine could not be set up.",
} as unknown as Machine;

describe("attentionItems", () => {
  it("says nothing when nothing is wrong", () => {
    expect(attentionItems({ projects: [], machines: [], accountClients: [] })).toEqual([]);
  });

  it("lists each problem with the page that fixes it", () => {
    const items = attentionItems({
      projects: [project],
      machines: [failed, { ...failed, deviceId: "dev_ok", state: "online" } as Machine],
      accountClients: [
        client({ clientId: "client_a", projects: [] }),
        client({ clientId: "client_all", allProjects: true, projects: [] }),
        client({
          clientId: "client_some",
          projects: [{ id: "pcl_1", projectId: "prj_widgets", revokedAt: null }],
        }),
      ],
    });

    expect(items.map((item) => [item.key, item.to])).toEqual([
      ["instance:dev_failed", "/machines?view=cloud&state=failed"],
      ["location:loc_b", "/projects/prj_widgets"],
      ["github:prj_widgets", "/settings"],
      ["client:client_a", "/clients"],
    ]);
    expect(items[0]?.title).toBe("The instance for fix/login of Widgets failed.");
    expect(items[1]?.action).toContain("refused access");
  });

  it("names each project that lives nowhere, and sends the person to it", () => {
    const stray = (patch: Partial<Project>) =>
      ({
        id: "prj_stray",
        name: "Stray",
        nowhere: true,
        locations: [],
        github: null,
        ...patch,
      }) as Project;
    const record = {
      id: "loc_gone",
      kind: "local",
      name: "laptop",
      status: "ready",
      state: "removed",
    };
    const resting = { id: "loc_cloud", kind: "cloud", name: "Exeora Cloud", state: "no instance" };

    const items = attentionItems({
      projects: [
        stray({}),
        // The record of a removed machine is not somewhere it lives.
        stray({ id: "prj_record", name: "Record", locations: [record] } as Partial<Project>),
        // Exeora Cloud with no instance is a place at rest, not a problem.
        stray({ id: "prj_resting", name: "Resting", locations: [resting] } as Partial<Project>),
        stray({ id: "prj_home", name: "Home", nowhere: false }),
      ],
      machines: [],
      accountClients: [],
    });

    expect(items).toEqual([
      {
        key: "nowhere:prj_stray",
        title: "Stray lives nowhere.",
        action: "Add a location.",
        to: "/projects/prj_stray",
        linkLabel: "Open project",
      },
      {
        key: "nowhere:prj_record",
        title: "Record lives nowhere.",
        action: "Add a location.",
        to: "/projects/prj_record",
        linkLabel: "Open project",
      },
    ]);
  });

  it("names the root instance by its branch and the default mark", () => {
    const [item] = attentionItems({
      projects: [],
      machines: [{ ...failed, workspace: { id: null, slug: "main", branch: "master" } } as Machine],
      accountClients: [],
    });
    expect(item?.title).toBe("The instance for master · default branch of Widgets failed.");
  });
});

describe("machines behind the current release", () => {
  const machine = (patch: Partial<Machine>) =>
    ({
      deviceId: "dev_laptop",
      kind: "local",
      name: "Laptop",
      state: "online",
      cliVersion: "0.17.0",
      projects: [],
      ...patch,
    }) as unknown as Machine;

  it("names a machine of the person's own that is on an older release", () => {
    const items = attentionItems({
      projects: [],
      machines: [
        machine({}),
        machine({ deviceId: "dev_current", cliVersion: "0.18.0" }),
        machine({ deviceId: "dev_gone", state: "removed" }),
        machine({ deviceId: "dev_cloud", kind: "cloud" }),
      ],
      accountClients: [],
      latestCliVersion: "0.18.0",
    });

    expect(items.map((item) => item.key)).toEqual(["cli:dev_laptop"]);
    expect(items[0]?.action).toContain("exeora upgrade");
  });

  it("gives a Mac with 0.21.0 the installer, since that release cannot upgrade itself there", () => {
    const action = (patch: Partial<Machine>) =>
      attentionItems({
        projects: [],
        machines: [machine(patch)],
        accountClients: [],
        latestCliVersion: "0.22.0",
      })[0]?.action;
    const upgrade = "Run `exeora upgrade` on it, then `exeora connect` again.";

    expect(action({ platform: "darwin", cliVersion: "0.21.0" })).toBe(
      "Run `curl -fsSL https://exeora.dev/macos/install.sh | sh` on it, then `exeora connect` again.",
    );
    expect(action({ platform: "darwin", cliVersion: "0.20.0" })).toBe(upgrade);
    expect(action({ platform: "linux", cliVersion: "0.21.0" })).toBe(upgrade);
    expect(action({ platform: "win32", cliVersion: "0.21.0" })).toBe(upgrade);
    expect(action({ platform: "darwin", cliVersion: "0.22.0" })).toBeUndefined();
  });

  it("compares releases by their numbers, and says nothing of what it cannot read", () => {
    expect(olderThan("0.9.0", "0.10.0")).toBe(true);
    expect(olderThan("0.18.0", "0.18.0")).toBe(false);
    expect(olderThan("1.0.0", "0.18.0")).toBe(false);
    expect(olderThan("0.18.0-beta.1", "0.18.0")).toBe(false);
    expect(olderThan(null, "0.18.0")).toBe(false);
    expect(olderThan("dev", "0.18.0")).toBe(false);
  });
});

describe("scripts that ended badly", () => {
  const run = (patch: Record<string, unknown> = {}) => ({
    runId: "run_1",
    status: "failed",
    source: "dashboard",
    trigger: "setup",
    scriptSha256: null,
    exitCode: 3,
    startedAt: 1,
    finishedAt: 2,
    truncated: false,
    ...patch,
  });
  const ready = (patch: Record<string, unknown>) =>
    ({ ...failed, state: "online", error: null, ...patch }) as unknown as Machine;
  const items = (machines: Machine[]) =>
    attentionItems({ projects: [], machines, accountClients: [] });

  it("lists an instance whose script failed, and sends the person to its project", () => {
    expect(items([ready({ hooks: { supported: true, install: run(), resume: null } })])).toEqual([
      {
        key: "hooks:dev_failed",
        title: "The install script failed on the instance for fix/login of Widgets.",
        action: "The instance is ready. Read what the script printed, then run it again.",
        to: "/projects/prj_widgets",
        linkLabel: "Open project",
      },
    ]);
  });

  it("says a script that ran out of time did", () => {
    const [item] = items([
      ready({
        state: "asleep",
        hooks: { supported: true, install: null, resume: run({ status: "timed_out" }) },
      }),
    ]);
    expect(item?.title).toBe(
      "The resume script ran out of time on the instance for fix/login of Widgets.",
    );
  });

  it("lists an instance once when both of its scripts ended badly", () => {
    const listed = items([
      ready({
        hooks: { supported: true, install: run(), resume: run({ status: "timed_out" }) },
      }),
    ]);
    expect(listed.map((item) => item.key)).toEqual(["hooks:dev_failed"]);
    expect(listed[0]?.title).toBe(
      "The install and resume scripts failed on the instance for fix/login of Widgets.",
    );
  });

  it("says nothing of a script that went well, has no script, or is running", () => {
    expect(
      items([
        ready({
          hooks: {
            supported: true,
            install: run({ status: "ok" }),
            resume: run({ status: "skipped", source: "none" }),
          },
        }),
        ready({
          deviceId: "dev_running",
          hooks: { supported: true, install: run({ status: "running" }), resume: null },
        }),
        ready({ deviceId: "dev_old", hooks: { supported: false, install: null, resume: null } }),
        ready({ deviceId: "dev_silent" }),
      ]),
    ).toEqual([]);
  });

  it("says nothing of tools that are merely missing", () => {
    expect(
      items([
        ready({
          hooks: { supported: true, install: null, resume: null },
          tools: {
            tools: [
              { name: "jq", state: "failed", version: null, required: false, reason: "no apt" },
            ],
            environment: {
              os: "linux",
              arch: "x86_64",
              sudo: false,
              apt: false,
              memoryDisk: false,
            },
          },
        }),
      ]),
    ).toEqual([]);
  });

  it("lists an instance that failed as the instance it is, and not for its scripts", () => {
    const listed = items([
      { ...failed, hooks: { supported: true, install: run(), resume: null } } as unknown as Machine,
    ]);
    expect(listed.map((item) => item.key)).toEqual(["instance:dev_failed"]);
  });
});
