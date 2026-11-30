/** Replica claims: one exclusive claim covers a sync and its execution. */
import crypto from 'node:crypto';
import os from 'node:os';
import { AgentError } from './errors.js';
export function supportsReplicaPool(client) {
    const capabilities = client?.info?.capabilities ?? {};
    // The agent advertises capability names; accept the versioned spelling used by
    // controllers that inspect the requested capability list as well.
    return capabilities['workspace.replicas@1'] === 1 || capabilities['workspace.replicas'] === 1;
}
/** The agent implements the invariant claim contract and the ownership sweep. */
export function supportsInvariant(client) {
    const capabilities = client?.info?.capabilities ?? {};
    return capabilities['workspace.invariant@1'] === 1 || capabilities['workspace.invariant'] === 1;
}
/** Stable affinity key for CLI and other non-plugin callers; operation ids distinguish runs. */
export function processOwner(prefix = 'cli') {
    return `${prefix}@${os.hostname()}`;
}
class Claim {
    client;
    id;
    replicaId;
    root;
    generation;
    manifestDigest;
    created;
    verified;
    legacy;
    contract;
    matcherDigest;
    synced = false;
    released = false;
    releasing;
    constructor(client, value) {
        this.client = client;
        this.id = value.id;
        this.replicaId = value.replicaId;
        this.root = value.root;
        this.generation = value.generation;
        this.manifestDigest = value.manifestDigest;
        this.created = value.created;
        this.verified = value.verified;
        this.legacy = value.legacy;
        this.contract = value.contract ?? (value.legacy ? 'lease' : 'claim');
        this.matcherDigest = value.matcherDigest;
    }
    markSynced(generation, manifestDigest) {
        this.generation = generation;
        this.manifestDigest = manifestDigest;
        this.synced = true;
    }
    async release() {
        if (this.released)
            return;
        if (this.releasing !== undefined)
            return this.releasing;
        this.releasing = (async () => {
            try {
                if (this.legacy) {
                    await this.client.request('workspace.release', { leaseId: this.id });
                }
                else {
                    await this.client.request('replica.release', { claimId: this.id });
                }
                this.released = true;
            }
            catch (error) {
                // A failed release is not a released claim. Leave it to connection close and make the
                // cause visible without masking the operation that was already in flight.
                const reason = error instanceof Error ? error.message : String(error);
                console.warn(`[openchamber-fleet] claim ${this.id} was not released: ${reason}`);
            }
            finally {
                this.releasing = undefined;
            }
        })();
        return this.releasing;
    }
}
function throwIfAborted(signal) {
    if (signal?.aborted)
        throw new AgentError('CANCELLED', 'operation cancelled');
}
function poolExhausted(error) {
    if (error.code !== 'REPLICA_POOL_EXHAUSTED')
        return error;
    const holders = error.details.holders;
    const text = Array.isArray(holders) && holders.length > 0 ? JSON.stringify(holders) : '[]';
    return new AgentError(error.code, `${error.message} (holders: ${text})`, error.retryable, error.details);
}
/**
 * Acquire one replica claim. A pool-capable agent gets `replica.claim`; an old
 * agent keeps the legacy workspace lease (replica 0).
 */
export async function acquireClaim(client, options) {
    throwIfAborted(options.signal);
    const operation = options.operationId ?? `claim-${crypto.randomBytes(6).toString('hex')}`;
    try {
        if (!supportsReplicaPool(client)) {
            const result = (await client.request('workspace.lease', {
                workspaceId: options.workspaceId,
                operationId: operation,
                ttlMs: 600_000,
            }));
            const claim = new Claim(client, {
                id: result.leaseId,
                replicaId: 0,
                root: options.root,
                generation: result.generation,
                manifestDigest: '',
                created: false,
                verified: false,
                legacy: true,
                contract: 'lease',
            });
            if (options.signal?.aborted) {
                await claim.release();
                throw new AgentError('CANCELLED', 'operation cancelled');
            }
            return claim;
        }
        // A 0.13 controller asks for the invariant contract only when the agent advertises it. A
        // 0.12 agent therefore keeps the default claim and its exact wire shape.
        const contract = options.contract === 'invariant' && supportsInvariant(client)
            ? 'invariant'
            : 'claim';
        if (contract === 'invariant' && options.matcherDigest === undefined) {
            throw new AgentError('INVALID_REQUEST', 'the invariant contract requires matcherDigest');
        }
        const result = (await client.request('replica.claim', {
            workspaceId: options.workspaceId,
            operationId: operation,
            ...(options.owner === undefined ? {} : { owner: options.owner }),
            ...(options.prefer === undefined ? {} : { prefer: options.prefer }),
            ...(options.desiredManifestDigest === undefined ? {} : { desiredManifestDigest: options.desiredManifestDigest }),
            ...(options.maxReplicas === undefined ? {} : { maxReplicas: options.maxReplicas }),
            ...(options.idleMs === undefined ? {} : { idleMs: options.idleMs }),
            ...(options.createDerived === undefined ? {} : { createDerived: options.createDerived }),
            ...(options.verify === undefined ? {} : { verify: options.verify }),
            ...(contract === 'invariant' ? { contract, matcherDigest: options.matcherDigest } : {}),
            ...(contract === 'invariant' && options.excludes !== undefined ? { excludes: options.excludes } : {}),
        }));
        const claim = new Claim(client, {
            id: result.claimId,
            replicaId: result.replicaId,
            root: result.root,
            generation: result.generation,
            manifestDigest: result.manifestDigest,
            created: result.created === true,
            verified: result.verified === true,
            legacy: false,
            contract: result.contract ?? contract,
            ...(result.matcherDigest === undefined ? {} : { matcherDigest: result.matcherDigest }),
        });
        if (options.signal?.aborted) {
            await claim.release();
            throw new AgentError('CANCELLED', 'operation cancelled');
        }
        return claim;
    }
    catch (error) {
        if (error instanceof AgentError)
            throw poolExhausted(error);
        throw error;
    }
}
//# sourceMappingURL=claim.js.map