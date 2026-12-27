import { z } from "zod";
import { RepositoryRef } from "./repository.js";
import { CHATGPT_ACTIONS, CHATGPT_VALUES } from "./workspace-chatgpt.js";
import { FILE_MUTATION_ACTIONS, FILE_READ_ACTIONS, FILE_VALUES } from "./workspace-files.js";
import { GIT_V2_MUTATION_ACTIONS, GIT_V2_READ_ACTIONS, GIT_V2_VALUES } from "./workspace-git-v2.js";
import { SEARCH_MUTATION_ACTIONS, SEARCH_READ_ACTIONS, SEARCH_VALUES } from "./workspace-search.js";

const path = z.string().min(1).max(4_096);
const paths = z.array(path).min(1).max(1_000);
const optionalRef = z.string().min(1).max(512).optional();

export const GitFileState = z.object({
  path,
  // Null is what every CLI up to 0.16.0 sends for a file that was not renamed.
  originalPath: path.nullish(),
  index: z.string().length(1),
  worktree: z.string().length(1),
  kind: z.enum(["tracked", "untracked", "conflict"]),
  submodule: z.boolean(),
});

export type GitFileState = z.infer<typeof GitFileState>;

export const GitBranch = z.object({
  name: z.string(),
  shortOid: z.string(),
  upstream: z.string().nullable(),
  /**
   * Commits this local branch has that its upstream does not. Null when there
   * is nothing to compare with: no upstream, an upstream the remote no longer
   * has, or a CLI from before this field. A remote branch never carries one.
   */
  ahead: z.number().int().min(0).nullable().default(null),
  remote: z.boolean(),
  current: z.boolean(),
});

export const GitWorkspaceCheckout = z.object({
  path: z.string(),
  branch: z.string().nullable(),
});

export type GitWorkspaceCheckout = z.infer<typeof GitWorkspaceCheckout>;

export const GitStatus = z.object({
  kind: z.literal("status"),
  repository: z.boolean(),
  head: z.string().nullable(),
  oid: z.string().nullable(),
  upstream: z.string().nullable(),
  ahead: z.number().int().min(0),
  behind: z.number().int().min(0),
  operation: z.enum(["merge", "rebase", "cherry-pick", "revert", "bisect"]).nullable(),
  files: z.array(GitFileState),
  branches: z.array(GitBranch),
  remotes: z.array(z.string()),
  /** Every Git workspace of this repository, including the project root. */
  gitWorkspaces: z.array(GitWorkspaceCheckout).default([]),
  /** Stash entries in the repository; zero from a CLI that predates the field. */
  stashes: z.number().int().min(0).default(0),
});

export type GitStatus = z.infer<typeof GitStatus>;

export const GitDiff = z.object({
  kind: z.literal("diff"),
  path,
  area: z.enum(["working", "staged"]),
  patch: z.string(),
  binary: z.boolean(),
  truncated: z.boolean(),
});

export type GitDiff = z.infer<typeof GitDiff>;

/** The v1 reads the dashboard has always had; `unpublished` is the gateway's. */
export const WORKSPACE_V1_READ_ACTIONS = [
  z.object({ action: z.literal("status") }),
  z.object({ action: z.literal("diff"), path, area: z.enum(["working", "staged"]) }),
] as const;

const WORKSPACE_V1_MUTATION_ACTIONS = [
  /**
   * What the remote does not have. Asked by the gateway before it destroys a
   * cloud machine, whose checkout is the only copy of anything unpublished;
   * answered with the remote's tips in hand rather than from tracking refs,
   * which say nothing about a branch or tag that was never pushed.
   */
  z.object({ action: z.literal("unpublished") }),
  z.object({ action: z.literal("stage"), paths }),
  z.object({ action: z.literal("unstage"), paths }),
  z.object({ action: z.literal("discard"), paths }),
  z.object({ action: z.literal("delete_untracked"), paths }),
  z.object({ action: z.literal("commit"), message: z.string().trim().min(1).max(10_000) }),
  z.object({ action: z.literal("fetch"), remote: optionalRef, all: z.boolean().default(false) }),
  z.object({ action: z.literal("pull"), remote: optionalRef, branch: optionalRef }),
  z.object({
    action: z.literal("push"),
    remote: optionalRef,
    setUpstream: z.boolean().default(false),
  }),
  z.object({
    action: z.literal("branch_create"),
    name: z.string().min(1).max(255),
    startPoint: optionalRef,
  }),
  z.object({ action: z.literal("branch_switch"), name: z.string().min(1).max(255) }),
  z.object({
    action: z.literal("branch_track"),
    name: z.string().min(1).max(255),
    remoteBranch: z.string().min(1).max(512),
  }),
  z.object({ action: z.literal("branch_delete"), name: z.string().min(1).max(255) }),
  z.object({
    action: z.literal("workspace_create"),
    branch: z.string().min(1).max(255),
    from: optionalRef,
    reuseExistingBranch: z.boolean().default(false),
    name: z.string().min(1).max(100).optional(),
    slug: z
      .string()
      .min(1)
      .max(60)
      .regex(/^[a-z0-9][a-z0-9-]*$/)
      .optional(),
  }),
  /**
   * Makes sure this machine holds a copy of the project: adopts a checkout of
   * the same repository that is already in the machine's projects folder, or
   * clones one there. Sent before the first workspace on a machine that was
   * chosen as a location and has no copy yet. Only to a CLI that announced
   * `PROJECT_CLONE_FEATURE`.
   */
  z.object({ action: z.literal("project_prepare"), repository: RepositoryRef }),
] as const;

/**
 * Every action a `workspace.call` can carry. Which CLI feature each one needs
 * is in `workspace-features.ts`; the source-control-v2, Explorer and search
 * parts are defined in their own files and assembled here.
 */
export const WorkspaceAction = z.discriminatedUnion("action", [
  ...WORKSPACE_V1_READ_ACTIONS,
  ...WORKSPACE_V1_MUTATION_ACTIONS,
  ...GIT_V2_READ_ACTIONS,
  ...GIT_V2_MUTATION_ACTIONS,
  ...FILE_READ_ACTIONS,
  ...FILE_MUTATION_ACTIONS,
  ...SEARCH_READ_ACTIONS,
  ...SEARCH_MUTATION_ACTIONS,
  ...CHATGPT_ACTIONS,
]);

export type WorkspaceAction = z.infer<typeof WorkspaceAction>;

export const CreatedWorkspace = z.object({
  id: z.string().min(1),
  slug: z.string().min(1),
  name: z.string().min(1),
  branch: z.string().nullable(),
  localPath: z.string().min(1),
});

export type CreatedWorkspace = z.infer<typeof CreatedWorkspace>;

export const WorkspaceMutationResult = z.object({
  kind: z.literal("mutation"),
  stdout: z.string(),
  stderr: z.string(),
  status: GitStatus,
  workspace: CreatedWorkspace.optional(),
});

export type WorkspaceMutationResult = z.infer<typeof WorkspaceMutationResult>;

export const WorkspaceUnpublished = z.object({
  kind: z.literal("unpublished"),
  /** Nothing in the checkout that the remote lacks. */
  clean: z.boolean(),
  /** What would be lost, one line each, for a refusal to name. */
  reasons: z.array(z.string().max(512)).max(200),
});

export type WorkspaceUnpublished = z.infer<typeof WorkspaceUnpublished>;

export const ProjectPrepared = z.object({
  kind: z.literal("prepared"),
  /** Where the copy is on the machine. */
  localPath: z.string().min(1),
  /** True when a checkout that was already there was taken, false when it was cloned. */
  adopted: z.boolean(),
  /** The branch the copy has checked out. */
  branch: z.string().nullable(),
});

export type ProjectPrepared = z.infer<typeof ProjectPrepared>;

/** Every result a `workspace.result` can carry; the relay discards anything else. */
export const WorkspaceValue = z.discriminatedUnion("kind", [
  GitStatus,
  GitDiff,
  WorkspaceMutationResult,
  WorkspaceUnpublished,
  ProjectPrepared,
  ...GIT_V2_VALUES,
  ...FILE_VALUES,
  ...SEARCH_VALUES,
  ...CHATGPT_VALUES,
]);
export type WorkspaceValue = z.infer<typeof WorkspaceValue>;

const sessionId = z.string().min(1).max(128);

/**
 * An executor that paces a terminal by what its viewer has shown. The gateway
 * asks for it in `terminal.open`, and only for a viewer that answers.
 */
export const TERMINAL_FLOW_FEATURE = "terminal-flow-v1";

export const TerminalOpenMessage = z.object({
  type: z.literal("terminal.open"),
  sessionId,
  projectId: z.string(),
  workspaceId: z.string().optional(),
  workspaceSlug: z.string().optional(),
  cols: z.number().int().min(20).max(500),
  rows: z.number().int().min(5).max(300),
  /** Number the output and wait for `terminal.shown`. Absent means neither. */
  flow: z.boolean().optional(),
});

/**
 * The viewer has shown the output up to `position`, a number it read in a
 * `terminal.output`. Without one, which only the gateway sends, the viewer is
 * gone and is not waited for until somebody watches again.
 *
 * `hidden`, which only a viewer sends, says that nobody sees it from now on, or
 * that somebody does again. It draws very slowly meanwhile, so the gateway then
 * answers in its place, with what it has taken in.
 */
export const TerminalShownMessage = z.object({
  type: z.literal("terminal.shown"),
  sessionId,
  position: z.number().int().min(0).optional(),
  hidden: z.boolean().optional(),
});

export const TerminalInputMessage = z.object({
  type: z.literal("terminal.input"),
  sessionId,
  data: z.string().max(128_000),
});

export const TerminalResizeMessage = z.object({
  type: z.literal("terminal.resize"),
  sessionId,
  cols: z.number().int().min(20).max(500),
  rows: z.number().int().min(5).max(300),
});

export const TerminalCloseMessage = z.object({
  type: z.literal("terminal.close"),
  sessionId,
});

export const TerminalOpenedMessage = z.object({
  type: z.literal("terminal.opened"),
  sessionId,
});

export const TerminalOutputMessage = z.object({
  type: z.literal("terminal.output"),
  sessionId,
  data: z.string().max(128_000),
  /** Where this output ends, counted by the executor since the shell began. */
  position: z.number().int().min(0).optional(),
});

export const TerminalExitMessage = z.object({
  type: z.literal("terminal.exit"),
  sessionId,
  exitCode: z.number().int().nullable(),
});

export const TerminalErrorMessage = z.object({
  type: z.literal("terminal.error"),
  sessionId,
  message: z.string().max(2_048),
});

export type TerminalOpenMessage = z.infer<typeof TerminalOpenMessage>;
export type TerminalShownMessage = z.infer<typeof TerminalShownMessage>;
export type TerminalInputMessage = z.infer<typeof TerminalInputMessage>;
export type TerminalResizeMessage = z.infer<typeof TerminalResizeMessage>;
export type TerminalCloseMessage = z.infer<typeof TerminalCloseMessage>;
export type TerminalOpenedMessage = z.infer<typeof TerminalOpenedMessage>;
export type TerminalOutputMessage = z.infer<typeof TerminalOutputMessage>;
export type TerminalExitMessage = z.infer<typeof TerminalExitMessage>;
export type TerminalErrorMessage = z.infer<typeof TerminalErrorMessage>;
