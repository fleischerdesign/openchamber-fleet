/** Human-readable replica state shared by the plugin card and the status section. */

export interface ReplicaStateInput {
  readonly generation?: number;
  readonly recovery?: boolean;
  readonly state?: 'ABSENT' | 'UNMANAGED' | 'READY' | 'RECOVERY';
}

export type ReplicaTone = 'success' | 'warning' | 'error';

export interface ReplicaState {
  readonly label: 'Ready' | 'Not synced' | 'Recovery needed' | 'Unmanaged';
  readonly tone: ReplicaTone;
  readonly nextStep: string;
  readonly tooltip: string;
}

export interface PoolReplicaSummary {
  readonly replicaId: number;
  readonly root: string;
  readonly state: 'FREE' | 'HELD' | 'SYNCING' | 'STALE';
  readonly generation: number;
  readonly manifestDigest: string;
  readonly owner?: string;
  readonly lastOwner?: string;
  readonly lastUsedAt: number;
  readonly journalPhase?: string;
  readonly entries: number;
}

export interface PoolStoreSummary {
  readonly blobs: number;
  readonly bytes: number;
  readonly manifests: number;
}

export interface PoolSummaryInput {
  readonly supported: boolean;
  readonly pool: {
    readonly replicas: readonly PoolReplicaSummary[];
    readonly store: PoolStoreSummary;
    readonly maxReplicas: number;
    readonly idleMs: number;
  } | null;
}

export interface PoolSummary {
  readonly supported: boolean;
  readonly total: number;
  readonly held: number;
  /** One-line detail for a host row; empty when the agent has no replica pool. */
  readonly label: string;
  readonly maxReplicas: number | null;
  readonly idleMs: number | null;
  readonly replicas: readonly PoolReplicaSummary[];
  readonly store: PoolStoreSummary | null;
}

function formatPoolBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  const units: ReadonlyArray<[string, number]> = [
    ['TB', 1024 ** 4],
    ['GB', 1024 ** 3],
    ['MB', 1024 ** 2],
    ['KB', 1024],
  ];
  for (const [unit, size] of units) {
    if (bytes >= size) {
      const value = bytes / size;
      return `${value.toFixed(1).replace(/\.0$/, '')} ${unit}`;
    }
  }
  return `${bytes} B`;
}

/** Summarize a replica list for status lines; an unsupported agent keeps every pool field empty. */
export function poolSummary(input: PoolSummaryInput): PoolSummary {
  if (!input.supported || input.pool === null) {
    return {
      supported: false,
      total: 0,
      held: 0,
      label: '',
      maxReplicas: null,
      idleMs: null,
      replicas: [],
      store: null,
    };
  }
  const replicas = input.pool.replicas.map((replica) => ({ ...replica }));
  const held = replicas.filter((replica) => replica.state === 'HELD' || replica.state === 'SYNCING').length;
  const store = { ...input.pool.store };
  return {
    supported: true,
    total: replicas.length,
    held,
    label: `${replicas.length} replica${replicas.length === 1 ? '' : 's'} · ${held} held · ${formatPoolBytes(store.bytes)} store`,
    maxReplicas: input.pool.maxReplicas,
    idleMs: input.pool.idleMs,
    replicas,
    store,
  };
}

export function replicaState(input: ReplicaStateInput): ReplicaState {
  if (input.recovery === true) {
    return {
      label: 'Recovery needed',
      tone: 'error',
      nextStep: 'Run fleet_recover before the next sync.',
      tooltip: 'The last sync was interrupted; open Fleet recovery before syncing again.',
    };
  }
  if (input.state === 'UNMANAGED') {
    return {
      label: 'Unmanaged',
      tone: 'warning',
      nextStep: 'Adopt the existing root explicitly, or choose a different root.',
      tooltip: 'The remote root exists but is not managed by Fleet; a normal sync refuses to overwrite it.',
    };
  }
  if (!input.generation || input.generation <= 0) {
    return {
      label: 'Not synced',
      tone: 'warning',
      nextStep: 'Run fleet_sync plan, then apply.',
      tooltip: 'No replica has been synced yet.',
    };
  }
  return {
    label: 'Ready',
    tone: 'success',
    nextStep: 'No action needed.',
    tooltip: 'Workspace replica is ready. Local changes may still need a sync.',
  };
}
