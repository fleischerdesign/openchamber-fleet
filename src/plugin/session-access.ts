/** Who may inspect and cancel a background job: its owner and the sessions above it. */

import type { PluginContext, SessionInfo } from './types.js';

/**
 * A session tree is shallow in practice. The cap keeps a corrupt chain, a cycle or a broken
 * parent lookup from turning one tool call into an unbounded walk.
 */
const MAX_ANCESTOR_DEPTH = 16;

type ParentLookup = (sessionID: string) => Promise<string | undefined>;

async function lookupParent(ctx: PluginContext, sessionID: string): Promise<string | undefined> {
  try {
    const info: SessionInfo | undefined = await ctx.session?.get({ sessionID });
    return info?.parentID ?? undefined;
  } catch {
    return undefined;
  }
}

/**
 * True when `caller` owns the job or sits above the owner in the session tree. A failed lookup
 * denies access: a permission is never guessed from the server directory or from a partial chain.
 */
export async function mayAccessSession(
  ctx: PluginContext,
  caller: string,
  owner: string,
  parentOf: ParentLookup = (sessionID) => lookupParent(ctx, sessionID),
): Promise<boolean> {
  if (caller === owner) return true;
  const seen = new Set<string>([owner]);
  let current = owner;
  for (let depth = 0; depth < MAX_ANCESTOR_DEPTH; depth += 1) {
    const parent = await parentOf(current);
    if (typeof parent !== 'string' || parent.length === 0) return false;
    if (parent === caller) return true;
    if (seen.has(parent)) return false;
    seen.add(parent);
    current = parent;
  }
  return false;
}

/**
 * One cache per list call. Decisions are keyed on caller and owner; parent lookups are shared
 * across owners, so a page of sibling jobs resolves a common ancestor once.
 */
export function sessionAccessCache(
  ctx: PluginContext,
): (caller: string, owner: string) => Promise<boolean> {
  const parents = new Map<string, Promise<string | undefined>>();
  const parentOf: ParentLookup = (sessionID) => {
    let parent = parents.get(sessionID);
    if (parent === undefined) {
      parent = lookupParent(ctx, sessionID);
      parents.set(sessionID, parent);
    }
    return parent;
  };
  const decisions = new Map<string, Promise<boolean>>();
  return (caller, owner) => {
    const key = `${caller}\0${owner}`;
    let decision = decisions.get(key);
    if (decision === undefined) {
      decision = mayAccessSession(ctx, caller, owner, parentOf);
      decisions.set(key, decision);
    }
    return decision;
  };
}
