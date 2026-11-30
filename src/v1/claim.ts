/** Replica claims: one exclusive claim covers a sync and its execution. */

import crypto from 'node:crypto';
import os from 'node:os';
import type { AgentClient } from './client.js';
import { AgentError } from './errors.js';

export function supportsReplicaPool(client: AgentClient | null | undefined): boolean {
  const capabilities = client?.info?.capabilities ?? {};
  // The agent advertises capability names; accept the versioned spelling used by
  // controllers that inspect the requested capability list as well.
  return capabilities['workspace.replicas@1'] === 1 || capabilities['workspace.replicas'] === 1;
}

/** The agent implements the invariant claim contract and the ownership sweep. */
export function supportsInvariant(client: AgentClient | null | undefined): boolean {
  const capabilities = client?.info?.capabilities ?? {};
  return capabilities['workspace.invariant@1'] === 1 || capabilities['workspace.invariant'] === 1;
}

export type ClaimContract = 'lease' | 'claim' | 'invariant';

/** Stable affinity key for CLI and other non-plugin callers; operation ids distinguish runs. */
export function processOwner(prefix = 'cli'): string {
  return `${prefix}@${os.hostname()}`;
}

export interface ClaimOptions {
  readonly workspaceId: string;
  readonly root: string;
  readonly owner?: string;
  readonly operationId?: string;
  readonly prefer?: number;
  readonly desiredManifestDigest?: string;
  readonly maxReplicas?: number;
  readonly idleMs?: number;
  /** When false, never create a derived replica as a fallback. */
  readonly createDerived?: boolean;
  /** Verify drift during the claim (repair is part of the claim). */
  readonly verify?: boolean;
  /** `invariant` on a capable agent; absent or `claim` keeps today's behavior. */
  readonly contract?: Exclude<ClaimContract, 'lease'>;
  /** Required for `invariant`; the agent stores it for `sync.begin` and the exec sweep. */
  readonly matcherDigest?: string;
  /** The raw excludes behind `matcherDigest`, needed for an exec sweep. */
  readonly excludes?: readonly string[];
  readonly signal?: AbortSignal;
}

export interface ReplicaClaim {
  readonly id: string;
  readonly replicaId: number;
  readonly root: string;
  readonly generation: number;
  readonly manifestDigest: string;
  readonly created: boolean;
  readonly verified: boolean;
  readonly legacy: boolean;
  readonly contract: ClaimContract;
  readonly matcherDigest?: string;
  readonly synced: boolean;
  markSynced(generation: number, manifestDigest: string): void;
  /** Idempotent and never throws: the claim is bound to the connection as well. */
  release(): Promise<void>;
}

class Claim implements ReplicaClaim {
  readonly id: string;
  replicaId: number;
  root: string;
  generation: number;
  manifestDigest: string;
  readonly created: boolean;
  readonly verified: boolean;
  readonly legacy: boolean;
  readonly contract: ClaimContract;
  readonly matcherDigest?: string;
  synced = false;
  private released = false;
  private releasing: Promise<void> | undefined;

  constructor(
    private readonly client: AgentClient,
    value: {
      id: string;
      replicaId: number;
      root: string;
      generation: number;
      manifestDigest: string;
      created: boolean;
      verified: boolean;
      legacy: boolean;
      contract?: ClaimContract;
      matcherDigest?: string;
    },
  ) {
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

  markSynced(generation: number, manifestDigest: string): void {
    this.generation = generation;
    this.manifestDigest = manifestDigest;
    this.synced = true;
  }

  async release(): Promise<void> {
    if (this.released) return;
    if (this.releasing !== undefined) return this.releasing;
    this.releasing = (async () => {
      try {
        if (this.legacy) {
          await this.client.request('workspace.release', { leaseId: this.id });
        } else {
          await this.client.request('replica.release', { claimId: this.id });
        }
        this.released = true;
      } catch (error) {
        // A failed release is not a released claim. Leave it to connection close and make the
        // cause visible without masking the operation that was already in flight.
        const reason = error instanceof Error ? error.message : String(error);
        console.warn(`[openchamber-fleet] claim ${this.id} was not released: ${reason}`);
      } finally {
        this.releasing = undefined;
      }
    })();
    return this.releasing;
  }
}

function throwIfAborted(signal?: AbortSignal): void {
  if (signal?.aborted) throw new AgentError('CANCELLED', 'operation cancelled');
}

function poolExhausted(error: AgentError): AgentError {
  if (error.code !== 'REPLICA_POOL_EXHAUSTED') return error;
  const holders = error.details.holders;
  const text = Array.isArray(holders) && holders.length > 0 ? JSON.stringify(holders) : '[]';
  return new AgentError(
    error.code,
    `${error.message} (holders: ${text})`,
    error.retryable,
    error.details,
  );
}

/**
 * Acquire one replica claim. A pool-capable agent gets `replica.claim`; an old
 * agent keeps the legacy workspace lease (replica 0).
 */
export async function acquireClaim(client: AgentClient, options: ClaimOptions): Promise<ReplicaClaim> {
  throwIfAborted(options.signal);
  const operation = options.operationId ?? `claim-${crypto.randomBytes(6).toString('hex')}`;
  try {
    if (!supportsReplicaPool(client)) {
      const result = (await client.request('workspace.lease', {
        workspaceId: options.workspaceId,
        operationId: operation,
        ttlMs: 600_000,
      })) as { leaseId: string; generation: number };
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
    })) as {
      claimId: string;
      replicaId: number;
      root: string;
      generation: number;
      manifestDigest: string;
      created?: boolean;
      verified?: boolean;
      contract?: ClaimContract;
      matcherDigest?: string;
    };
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
  } catch (error) {
    if (error instanceof AgentError) throw poolExhausted(error);
    throw error;
  }
}
