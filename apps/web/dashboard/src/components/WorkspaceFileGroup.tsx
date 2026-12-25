import type { GitFileState, WorkspaceAction } from "../api.js";

export type WorkspaceSelection = { path: string; area: "working" | "staged" };

export function workspaceActionLabel(action: WorkspaceAction): string {
  return `${action.action.replaceAll("_", " ")} completed.`;
}

export function fileStatusCode(file: GitFileState, area: WorkspaceSelection["area"]): string {
  if (file.kind === "untracked") return "U";
  if (file.kind === "conflict") return "!";
  const letter = area === "staged" ? file.index : file.worktree;
  return letter === "." ? "M" : letter;
}

export function fileStatusClass(code: string, kind: GitFileState["kind"]): string {
  if (kind === "conflict" || code === "!") return "text-error";
  if (code === "D") return "text-error";
  if (code === "A" || code === "U" || code === "?") return "text-success";
  if (code === "M") return "text-warning";
  if (code === "R" || code === "C") return "text-brand";
  return "text-foreground-muted";
}
