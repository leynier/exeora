import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

const script = resolve(import.meta.dirname, "only-cli-changed.sh");
const CLI = "crates/exeora-cli/src/main.rs";
const GATEWAY = "apps/gateway/src/index.ts";
let folder: string;
let repository: string;

function git(...args: string[]): string {
  const who = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
  return execFileSync("git", [...who, ...args], { cwd: repository, encoding: "utf8" }).trim();
}

/** Commits these files and answers with the commit. */
function push(files: Record<string, string>): string {
  for (const [path, text] of Object.entries(files)) {
    mkdirSync(dirname(join(repository, path)), { recursive: true });
    writeFileSync(join(repository, path), text);
  }
  git("add", "--all");
  git("commit", "--quiet", "--message", "a push");
  return git("rev-parse", "HEAD");
}

const deploys = (deployed: string, wanted: string, cwd = repository) =>
  spawnSync("sh", [script, deployed, wanted], { cwd }).status !== 0;

beforeEach(() => {
  folder = mkdtempSync(join(tmpdir(), "exeora-deploy-"));
  repository = join(folder, "repository");
  mkdirSync(repository);
  git("init", "--quiet", "--initial-branch=main");
});
afterEach(() => rmSync(folder, { recursive: true, force: true }));

describe("what is not deployed", () => {
  it("is a push that changes nothing but the CLI", () => {
    const deployed = push({ [CLI]: "1", [GATEWAY]: "1" });
    push({ [CLI]: "2" });
    const last = push({ "crates/exeora-cli/tests/new.rs": "1" });
    expect(deploys(deployed, last)).toBe(false);
    expect(deploys(deployed, deployed)).toBe(false);
  });

  it("is never a change of the gateway that an earlier push left behind", () => {
    const deployed = push({ [CLI]: "1", [GATEWAY]: "1" });
    const failed = push({ [GATEWAY]: "2" });
    const last = push({ [CLI]: "2" });
    expect(deploys(failed, last)).toBe(false);
    expect(deploys(deployed, last)).toBe(true);
    // Taken back, what is deployed is right again.
    expect(deploys(deployed, push({ [GATEWAY]: "1" }))).toBe(false);
  });

  it("is nothing outside the folder of the CLI, however close", () => {
    const deployed = push({ [CLI]: "1", [GATEWAY]: "1", "Cargo.lock": "1" });
    for (const path of [
      "crates/exeora-cli-next/main.rs",
      "crates/exeora-protocol-gen/src/main.rs",
      "apps/crates/exeora-cli/index.ts",
      "Cargo.lock",
      ".github/workflows/deploy.yml",
    ]) {
      git("reset", "--quiet", "--hard", deployed);
      expect(deploys(deployed, push({ [path]: "2", [CLI]: "2" })), path).toBe(true);
    }
  });

  it("is no file that moves into the folder or out of it", () => {
    const deployed = push({ [CLI]: "a long enough text", [GATEWAY]: "another long enough text" });
    renameSync(join(repository, GATEWAY), join(repository, "crates/exeora-cli/index.ts"));
    expect(deploys(deployed, push({}))).toBe(true);
    git("reset", "--quiet", "--hard", deployed);
    renameSync(join(repository, CLI), join(repository, "apps/gateway/main.rs"));
    expect(deploys(deployed, push({}))).toBe(true);
  });

  it("is nothing when the deployed commit is not known", () => {
    const last = push({ [CLI]: "1" });
    for (const deployed of ["", "null", "main", "--quiet", "0".repeat(40)]) {
      expect(deploys(deployed, last), deployed).toBe(true);
    }
    expect(deploys(last, "0".repeat(40))).toBe(true);
  });

  it("is found in a checkout that has only the newest commit", () => {
    const deployed = push({ [CLI]: "1", [GATEWAY]: "1" });
    push({ [CLI]: "2" });
    // GitHub allows this too.
    git("config", "uploadpack.allowAnySHA1InWant", "true");
    const clone = (name: string) => {
      git("clone", "--quiet", "--depth=1", `file://${repository}`, join(folder, name));
      return join(folder, name);
    };
    const only = clone("only-the-cli");
    expect(deploys(deployed, git("rev-parse", "HEAD"), only)).toBe(false);
    const last = push({ [GATEWAY]: "2" });
    expect(deploys(deployed, last, clone("the-gateway-too"))).toBe(true);
    // The commit is nowhere to be had any more.
    renameSync(repository, join(folder, "gone"));
    const alone = join(folder, "gone");
    expect(deploys("1".repeat(40), last, alone)).toBe(true);
  });
});
