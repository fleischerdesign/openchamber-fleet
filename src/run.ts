/** Agent-facing run: synchronize when needed, then execute in one operation. */

import { compileExcludes } from './config.js';
import type { HostConfig, WorkspaceConfig } from './config.js';
import { AgentError } from './v1/errors.js';
import {
  execCommand,
  openWorkspace,
  openWorkspaceUnmanaged,
  syncWorkspace,
} from './v1/operations.js';
import type {
  ExecOptions,
  ExecProgress,
  ExecResult,
  SyncProgress,
  SyncSummary,
} from './v1/operations.js';
import { acquireClaim, supportsReplicaPool } from './v1/claim.js';
import type { ReplicaClaim } from './v1/claim.js';
import type { AgentClient } from './v1/client.js';

export type RunSyncMode = 'auto' | 'never' | 'plan' | 'apply';

export interface RunOptions {
  readonly argv: string[];
  readonly cwd?: string;
  readonly env?: Record<string, string>;
  readonly timeoutMs?: number;
  readonly sync?: RunSyncMode;
  readonly excludes?: readonly string[];
  readonly signal?: AbortSignal;
  readonly onSyncProgress?: (progress: SyncProgress) => void | Promise<void>;
  readonly onExecProgress?: (progress: ExecProgress) => void | Promise<void>;
  readonly beforeExec?: () => void | Promise<void>;
  readonly retryDelayMs?: number;
  /** Affinity key for claim selection. */
  readonly owner?: string;
  /** Register the root as unmanaged scratch; no sync and no claim. */
  readonly unmanaged?: boolean;
}

export interface RunSyncSummary {
  /** Plan/apply for the request, or the agent transaction mode for an apply. */
  readonly mode: 'plan' | 'apply' | 'noop' | 'known' | 'entries';
  readonly planDigest: string;
  readonly planToken: string | null;
  readonly changes: number;
  readonly changesTruncated: boolean;
  readonly needed: number;
  readonly generation: number | null;
  readonly manifestDigest: string | null;
  readonly replicaId?: number;
  readonly items: Array<{ action: string; path: string }>;
}

export interface SyncRunResult {
  readonly sync: RunSyncSummary | null;
  readonly required: boolean;
}

export interface RunResult {
  readonly state: string;
  readonly sync: RunSyncSummary | null;
  readonly exec: ExecResult | null;
  readonly replicaId?: number;
}

export interface RunOperations {
  readonly sync: typeof syncWorkspace;
  readonly exec: typeof execCommand;
}

const defaultOperations: RunOperations = {
  sync: syncWorkspace,
  exec: execCommand,
};

function isBusy(error: unknown): boolean {
  const code = (error as { code?: unknown } | null)?.code;
  return code === 'WORKSPACE_BUSY' || code === 'lease-busy';
}

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (ms <= 0) {
      resolve();
      return;
    }
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', abort);
      resolve();
    }, ms);
    const abort = () => {
      clearTimeout(timer);
      reject(new AgentError('CANCELLED', 'operation cancelled'));
    };
    if (signal?.aborted) {
      abort();
      return;
    }
    signal?.addEventListener('abort', abort, { once: true });
  });
}

function summaryOf(mode: 'plan' | 'apply', result: SyncSummary): RunSyncSummary {
  const items = result.changes.slice(0, 200);
  return {
    mode: mode === 'plan' ? 'plan' : (result.mode ?? 'apply'),
    planDigest: result.planDigest,
    planToken: result.planToken ?? null,
    changes: result.changes.length,
    changesTruncated: result.changes.length > items.length,
    needed: result.needed.length,
    generation: result.generation ?? null,
    manifestDigest: result.manifestDigest ?? null,
    ...(result.replicaId === undefined ? {} : { replicaId: result.replicaId }),
    items,
  };
}

function excludesOf(config: WorkspaceConfig, extra: readonly string[] | undefined): string[] {
  return [...new Set([...config.excludes, ...(extra ?? [])])];
}

/**
 * Synchronize before a run. `auto` and `apply` apply changes; `plan` reports whether a run would
 * need a sync and leaves the replica untouched; `never` skips the scan entirely.
 */
export async function syncForRun(
  client: AgentClient,
  config: WorkspaceConfig,
  host: HostConfig,
  options: RunOptions,
  operations: Pick<RunOperations, 'sync'> = defaultOperations,
  claim?: ReplicaClaim,
): Promise<SyncRunResult> {
  const requested = options.sync ?? 'auto';
  if (requested === 'never') return { sync: null, required: false };
  const mode = requested === 'plan' ? 'plan' : 'apply';
  const excludes = excludesOf(config, options.excludes);
  const attempts = 3;
  for (let attempt = 0; ; attempt += 1) {
    try {
      const result = await operations.sync(client, compileExcludes(excludes), {
        workspaceId: config.name,
        source: config.dir,
        root: host.root,
        hostIdentity: `${host.ssh}:${host.port}`,
        excludes,
        mode,
        ...(claim === undefined ? {} : { claim }),
        ...(options.owner === undefined ? {} : { owner: options.owner }),
        ...(options.unmanaged === undefined ? {} : { unmanaged: options.unmanaged }),
        signal: options.signal,
        onProgress: options.onSyncProgress,
      });
      const sync = summaryOf(mode, result);
      return { sync, required: mode === 'plan' && sync.changes > 0 };
    } catch (error) {
      if (claim === undefined && attempt < attempts - 1 && isBusy(error)) {
        await sleep((options.retryDelayMs ?? 500) * 2 ** attempt, options.signal);
        continue;
      }
      throw error;
    }
  }
}

/** A plan or a required apply never continues into an execution path. */
export function syncOnlyState(
  mode: RunSyncMode,
  required: boolean,
): 'sync-required' | 'sync-planned' | null {
  if (required) return 'sync-required';
  if (mode === 'plan') return 'sync-planned';
  return null;
}

/**
 * The agent's normal execution path: synchronize the workspace (unless the caller explicitly says
 * no), then run the command. The agent never has to call a separate sync tool for routine work.
 */
export async function runWorkspace(
  client: AgentClient,
  config: WorkspaceConfig,
  host: HostConfig,
  options: RunOptions,
  operations: RunOperations = defaultOperations,
): Promise<RunResult> {
  const requested = options.sync ?? 'auto';
  const poolAgent = supportsReplicaPool(client);

  if (options.unmanaged === true) {
    if (requested === 'plan' || requested === 'apply') {
      throw new AgentError('INVALID_REQUEST', 'scratch has no source tree; sync=plan/apply requires a managed workspace');
    }
    if (poolAgent) {
      await openWorkspaceUnmanaged(client, config.name, host.root, options.signal);
    }
    await options.beforeExec?.();
    const exec = await operations.exec(client, {
      workspaceId: config.name,
      root: host.root,
      argv: options.argv,
      ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
      ...(options.env === undefined ? {} : { env: options.env }),
      ...(options.timeoutMs === undefined ? {} : { timeoutMs: options.timeoutMs }),
      ...(options.owner === undefined ? {} : { owner: options.owner }),
      ...(options.signal === undefined ? {} : { signal: options.signal }),
      ...(options.onExecProgress === undefined ? {} : { onProgress: options.onExecProgress }),
      unmanaged: true,
    });
    return {
      state: exec.state,
      sync: null,
      exec,
      ...(exec.replicaId === undefined ? {} : { replicaId: exec.replicaId }),
    };
  }

  if (requested === 'plan') {
    const { sync, required } = await syncForRun(client, config, host, options, operations);
    const syncOnly = syncOnlyState(requested, required);
    return { state: syncOnly ?? 'sync-planned', sync, exec: null, ...(sync?.replicaId === undefined ? {} : { replicaId: sync.replicaId }) };
  }

  if (!poolAgent) {
    // Old agents keep the original lease-per-operation flow.
    const { sync, required } = await syncForRun(client, config, host, options, operations);
    const syncOnly = syncOnlyState(requested, required);
    if (syncOnly !== null) return { state: syncOnly, sync, exec: null };
    await options.beforeExec?.();

    const execOptions: ExecOptions = {
      workspaceId: config.name,
      root: host.root,
      argv: options.argv,
      ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
      ...(options.env === undefined ? {} : { env: options.env }),
      ...(options.timeoutMs === undefined ? {} : { timeoutMs: options.timeoutMs }),
      ...(options.owner === undefined ? {} : { owner: options.owner }),
      ...(sync?.generation === null || sync?.generation === undefined ? {} : { expectedGeneration: sync.generation }),
      ...(sync?.manifestDigest === null || sync?.manifestDigest === undefined ? {} : { expectedManifestDigest: sync.manifestDigest }),
      ...(options.signal === undefined ? {} : { signal: options.signal }),
      ...(options.onExecProgress === undefined ? {} : { onProgress: options.onExecProgress }),
    };

    const attempts = 3;
    for (let attempt = 0; ; attempt += 1) {
      try {
        const exec = await operations.exec(client, execOptions);
        return {
          state: exec.state,
          sync,
          exec,
          ...(exec.replicaId === undefined ? {} : { replicaId: exec.replicaId }),
        };
      } catch (error) {
        if (attempt < attempts - 1 && isBusy(error)) {
          await sleep((options.retryDelayMs ?? 500) * 2 ** attempt, options.signal);
          continue;
        }
        throw error;
      }
    }
  }

  // Pool agent: open once and hold one claim across sync and its execution.
  await openWorkspace(client, config.name, host.root, false, options.signal);
  let claim: ReplicaClaim | undefined;
  try {
    claim = await acquireClaim(client, {
      workspaceId: config.name,
      root: host.root,
      ...(options.owner === undefined ? {} : { owner: options.owner }),
      signal: options.signal,
    });
    let sync: RunSyncSummary | null = null;
    if (requested !== 'never') {
      const prepared = await syncForRun(client, config, host, options, operations, claim);
      sync = prepared.sync;
    }
    await options.beforeExec?.();
    const exec = await operations.exec(client, {
      workspaceId: config.name,
      root: host.root,
      argv: options.argv,
      ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
      ...(options.env === undefined ? {} : { env: options.env }),
      ...(options.timeoutMs === undefined ? {} : { timeoutMs: options.timeoutMs }),
      claim,
      ...(options.owner === undefined ? {} : { owner: options.owner }),
      ...(sync?.generation === null || sync?.generation === undefined ? {} : { expectedGeneration: sync.generation }),
      ...(sync?.manifestDigest === null || sync?.manifestDigest === undefined ? {} : { expectedManifestDigest: sync.manifestDigest }),
      ...(options.signal === undefined ? {} : { signal: options.signal }),
      ...(options.onExecProgress === undefined ? {} : { onProgress: options.onExecProgress }),
    });
    return {
      state: exec.state,
      sync,
      exec,
      replicaId: claim.replicaId,
    };
  } finally {
    await claim?.release();
  }
}
