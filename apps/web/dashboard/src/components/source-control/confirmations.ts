import type { Confirmation } from "../workspace/useWorkspaceActions.js";

/** What is asked before a file's changes are lost: deleted when untracked, discarded when not. */
export function confirmLoss(path: string, untracked: boolean): Confirmation {
  return untracked
    ? {
        action: { action: "delete_untracked", paths: [path] },
        title: "Delete untracked file?",
        body: `${path} will be permanently deleted from the machine that holds this workspace.`,
        label: "Delete file",
      }
    : {
        action: { action: "discard", paths: [path] },
        title: "Discard local changes?",
        body: `Uncommitted changes in ${path} cannot be recovered by Exeora.`,
        label: "Discard changes",
      };
}
