/** Who may inspect and cancel a background job: its owner and the sessions above it. */
/**
 * A session tree is shallow in practice. The cap keeps a corrupt chain, a cycle or a broken
 * parent lookup from turning one tool call into an unbounded walk.
 */
const MAX_ANCESTOR_DEPTH = 16;
/**
 * OpenChamber `ownWork` children carry no OpenCode `parentID`; their parent is recorded under
 * `metadata.openchamber`. Mirror the host's `sessionParentId` resolution: a direct `parentID`
 * wins, then only the two known ownWork kinds may supply the metadata parent.
 */
export function sessionParentId(info) {
    if (!info)
        return undefined;
    if (typeof info.parentID === 'string' && info.parentID.length > 0)
        return info.parentID;
    const metadata = info.metadata;
    if (metadata === null || typeof metadata !== 'object' || Array.isArray(metadata))
        return undefined;
    const openchamber = metadata.openchamber;
    if (openchamber === null || typeof openchamber !== 'object' || Array.isArray(openchamber))
        return undefined;
    const record = openchamber;
    if (record.kind !== 'operator-child' && record.kind !== 'workflow-agent')
        return undefined;
    return typeof record.parentID === 'string' && record.parentID.length > 0 ? record.parentID : undefined;
}
async function lookupParent(ctx, sessionID) {
    try {
        const info = await ctx.session?.get({ sessionID });
        return sessionParentId(info);
    }
    catch {
        return undefined;
    }
}
/**
 * True when `caller` owns the job or sits above the owner in the session tree. A failed lookup
 * denies access: a permission is never guessed from the server directory or from a partial chain.
 */
export async function mayAccessSession(ctx, caller, owner, parentOf = (sessionID) => lookupParent(ctx, sessionID)) {
    if (caller === owner)
        return true;
    const seen = new Set([owner]);
    let current = owner;
    for (let depth = 0; depth < MAX_ANCESTOR_DEPTH; depth += 1) {
        const parent = await parentOf(current);
        if (typeof parent !== 'string' || parent.length === 0)
            return false;
        if (parent === caller)
            return true;
        if (seen.has(parent))
            return false;
        seen.add(parent);
        current = parent;
    }
    return false;
}
/**
 * One cache per list call. Decisions are keyed on caller and owner; parent lookups are shared
 * across owners, so a page of sibling jobs resolves a common ancestor once.
 */
export function sessionAccessCache(ctx) {
    const parents = new Map();
    const parentOf = (sessionID) => {
        let parent = parents.get(sessionID);
        if (parent === undefined) {
            parent = lookupParent(ctx, sessionID);
            parents.set(sessionID, parent);
        }
        return parent;
    };
    const decisions = new Map();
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
//# sourceMappingURL=session-access.js.map