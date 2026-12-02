/** Who may inspect and cancel a background job: its owner and the sessions above it. */

import type { PluginContext } from './types.js';

/** A parent chain deeper than this is treated as unresolvable; real session trees are shallow. */
export const MAX_SESSION_DEPTH = 16;

/**
 * True when `caller` is `owner` or a session above it in the parent chain. The walk starts at the
 * owner and follows `parentID` upward, so siblings, children and unrelated sessions are denied.
 * A failed lookup, a cycle or a chain longer than the cap denies; it never widens the check.
 */
export async function mayAccessSession(ctx: PluginContext, caller: string, owner: string): Promise<boolean> {
  if (caller === owner) return true;
  const seen = new Set<string>([owner]);
  let current = owner;
  for (let depth = 0; depth < MAX_SESSION_DEPTH; depth += 1) {
    let info;
    try {
      info = await ctx.session?.get({ sessionID: current });
    } catch {
      return false;
    }
    const parent = info?.parentID;
    if (typeof parent !== 'string' || parent.length === 0) return false;
    if (parent === caller) return true;
    if (seen.has(parent)) return false;
    seen.add(parent);
    current = parent;
  }
  return false;
}

/** Per-call cache so a list walk resolves each job owner once. */
export function sessionAccessCache(
  ctx: PluginContext,
): (caller: string, owner: string) => Promise<boolean> {
  const decisions = new Map<string, Promise<boolean>>();
  return (caller, owner) => {
    const key = `${caller}\0${owner}`;
    let decision = decisions.get(key);
    if (decision === undefined) {
      decision = mayAccessSession(ctx, caller, owner);
      decisions.set(key, decision);
    }
    return decision;
  };
}
