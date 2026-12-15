// stackOrder.ts — the order and the shape of a project's branch list.
//
// The backend resolves which branches are stacked on which and where each
// comes in the list (`Branch.stack`, from `stack.rs`). These are the pure
// rules the project view applies to that answer: the order to list the
// branches in, how far each row is indented under its parent, and the
// connector drawn in the gutter of an indented row.

import type { Branch } from '../../types';

type StackedBranch = Pick<Branch, 'id' | 'createdAt' | 'stack'>;

/** How many steps a row is indented at most; deeper rows keep the last step. */
export const STACK_INDENT_CAP = 3;
/** The cap where the list is narrow (the mobile layout). */
export const STACK_INDENT_CAP_NARROW = 1;

/** Newest first, then by id, so the order is total. */
function newestFirst(a: StackedBranch, b: StackedBranch): number {
  return b.createdAt - a.createdAt || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
}

/**
 * `branches` in the order the project view lists them: by the position the
 * backend gave each one. That order keeps a stack in one block with a parent
 * above its children, and runs the blocks newest first, so a project with no
 * stacks is listed newest first.
 *
 * A branch with no `stack` was not read as part of the project's list: a row
 * put in before the list is read again. It goes first, as the newest branch
 * did before there were stacks. Such rows run newest first among themselves,
 * which is also the order of a list read from an app that sends no `stack`.
 */
export function branchesInStackOrder<B extends StackedBranch>(branches: readonly B[]): B[] {
  return [...branches].sort((a, b) => {
    if (!a.stack || !b.stack) {
      if (a.stack) return 1;
      if (b.stack) return -1;
      return newestFirst(a, b);
    }
    return a.stack.position - b.stack.position || newestFirst(a, b);
  });
}

/**
 * One column of a row's connector, left to right:
 *
 * - `none`: nothing passes through this column on this row.
 * - `through`: the rail of a branch further up passes this row on its way to
 *   a later child.
 * - `elbow`: the rail ends here and turns into this row's card.
 * - `tee`: the rail turns into this row's card and carries on to a later row.
 */
export type StackRail = 'none' | 'through' | 'elbow' | 'tee';

/** A branch as one row of the project's list. */
export interface StackRow<B> {
  branch: B;
  /** The project branch this one is stacked on, when the list has it. */
  parent: B | null;
  /**
   * The connector's columns, one per indent step: empty for a row that is
   * not indented. The last column is always the `elbow` or `tee` into the
   * row's card.
   */
  rails: StackRail[];
}

/**
 * The rows of a branch list that is already in display order (see
 * `branchesInStackOrder`), each with its parent and its connector.
 *
 * A row is indented under its parent only while the parent is one of the
 * rows open above it, as the backend's order has it. A row whose parent is
 * missing from the list, or is listed somewhere else for the moment (a row
 * with no `stack` sorts first), is not indented, so a connector never leads
 * to a card that is not the parent's.
 *
 * A row is indented one step per level, up to `maxIndent` steps. Deeper rows
 * stay at the last step and share its rail, so past the cap a chain reads as
 * a run of rows under one rail.
 */
export function stackRows<B extends StackedBranch>(
  ordered: readonly B[],
  maxIndent: number = STACK_INDENT_CAP
): StackRow<B>[] {
  const byId = new Map(ordered.map((branch) => [branch.id, branch]));
  const cap = Math.max(0, Math.floor(maxIndent));

  // The indent of each row: the ids of the rows it is under, root first, are
  // the path. A row's parent must be on the path of the row above it.
  const path: string[] = [];
  const indents = ordered.map((branch) => {
    const parentId = branch.stack?.parentBranchId ?? null;
    path.length = parentId === null ? 0 : path.lastIndexOf(parentId) + 1;
    path.push(branch.id);
    return Math.min(path.length - 1, cap);
  });

  // Walked from the last row up. `below[step]` says whether the rail of that
  // step is still wanted under the row being read: the next row at that step
  // or a shallower one is at that step.
  const below: boolean[] = new Array<boolean>(cap + 1).fill(false);
  const rails: StackRail[][] = new Array<StackRail[]>(ordered.length);
  for (let i = ordered.length - 1; i >= 0; i--) {
    const indent = indents[i];
    const row: StackRail[] = [];
    for (let step = 1; step <= indent; step++) {
      if (step < indent) row.push(below[step] ? 'through' : 'none');
      else row.push(below[step] ? 'tee' : 'elbow');
    }
    rails[i] = row;
    below[indent] = true;
    for (let step = indent + 1; step <= cap; step++) below[step] = false;
  }

  return ordered.map((branch, i) => {
    const parentId = branch.stack?.parentBranchId ?? null;
    return {
      branch,
      parent: parentId === null ? null : (byId.get(parentId) ?? null),
      rails: rails[i],
    };
  });
}

/**
 * `next`, with the stack link `existing` holds for each branch that comes
 * without one. Returns `next` itself when no branch needed one.
 *
 * Only the project's branch list carries `stack`. A branch a command
 * returned on its own (a rename, a worktree set up) has none, and put into
 * the list as it came it would be listed first until the list is read again.
 */
export function keepStackLinks<B extends Pick<Branch, 'id' | 'stack'>>(
  existing: readonly B[],
  next: B[]
): B[] {
  if (next.every((branch) => branch.stack)) return next;
  const shown = new Map(existing.map((branch) => [branch.id, branch.stack]));
  let kept = false;
  const withLinks = next.map((branch) => {
    const stack = branch.stack ?? shown.get(branch.id);
    if (branch.stack || !stack) return branch;
    kept = true;
    return { ...branch, stack };
  });
  return kept ? withLinks : next;
}
