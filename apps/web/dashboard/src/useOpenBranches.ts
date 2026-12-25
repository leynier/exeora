import type { TreeNode } from "@exeora/design/react";
import { useMemo, useState } from "react";

/** The id of every node that can be opened, parents first. */
export function branchIds<T>(nodes: readonly TreeNode<T>[]): string[] {
  return nodes.flatMap((node) =>
    node.leaf ? [] : [node.id, ...(node.children ? branchIds(node.children) : [])],
  );
}

/**
 * Which branches of a tree are open. All start open, and what is remembered is
 * the ones that were closed, so a branch that appears later is open too.
 */
export function useOpenBranches<T>(roots: readonly TreeNode<T>[]) {
  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set());
  const expanded = useMemo(
    () => new Set(branchIds(roots).filter((id) => !collapsed.has(id))),
    [roots, collapsed],
  );
  const onToggle = (id: string, open: boolean) =>
    setCollapsed((current) => {
      const next = new Set(current);
      if (open) next.delete(id);
      else next.add(id);
      return next;
    });
  return { expanded, onToggle };
}
