/** Agent-facing run: synchronize when needed, then execute in one operation. */

import type { HostConfig, WorkspaceConfig } from './config.js';
import { AgentError } from './protocol/errors.js';
import {
  compileAgentMatcher,
  compileMatcherDigest,
  execCommand,
  openWorkspace,
  openWorkspaceReadOnly,
  openWorkspaceUnmanaged,
  pinManifest,
  poolStatus,
  syncWorkspace,
} from './protocol/operations.js';
import type {
  ExecOptions,
  ExecProgress,
  ExecResult,
  PinInfo,
  SyncPolicy,
  SyncProgress,
  SyncSummary,
} from './protocol/operations.js';
import { acquireClaim } from './protocol/claim.js';
import { endpointIdentity } from './protocol/transport.js';
import { emptyScanStats, mergeScanStats, scanWorkspace } from './protocol/workspace.js';
import type { ScanOptions, ScanStats } from './protocol/workspace.js';
import type { ScanCacheStore } from './protocol/scan-cache.js';
import { compileMatcherAst } from './protocol/matcher.js';
import type { MatcherAst } from './protocol/matcher.js';
import type { PreparedScan } from './protocol/operations.js';
import type { ReplicaClaim } from './protocol/claim.js';
import type { AgentClient } from './protocol/client.js';
import { PhaseTimings } from './timing.js';
import type { RunTimings } from './timing.js';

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
  /** Pool policy for a self-owned claim. */
  readonly maxReplicas?: number;
  readonly idleMs?: number;
  /** Additive phase timings; when absent every measured operation is unchanged. */
  readonly timings?: PhaseTimings;
  /** Advisory digest cache for this run's one local scan. */
  readonly scanCache?: ScanCacheStore;
  /** Hash every file on a cache hit and emit the fresh digest; requires `scanCache`. */
  readonly scanVerify?: boolean;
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
  /** Work the sync's own scan did; absent when it reused the run's prepared scan. */
  readonly scanStats?: ScanStats;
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
  /** Additive phase timings for this call; every phase key is present. */
  readonly timings: RunTimings;
  /** Local scan counters for this call; `scans` is 1 for a normal run. */
  readonly scan: ScanStats;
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
    ...(result.scanStats === undefined ? {} : { scanStats: result.scanStats }),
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
  scan?: PreparedScan,
): Promise<SyncRunResult> {
  const requested = options.sync ?? 'auto';
  if (requested === 'never') return { sync: null, required: false };
  const mode = requested === 'plan' ? 'plan' : 'apply';
  const excludes = excludesOf(config, options.excludes);
  const attempts = 3;
  for (let attempt = 0; ; attempt += 1) {
    try {
      const result = await operations.sync(client, {
        workspaceId: config.name,
        source: config.dir,
        root: host.root,
        hostIdentity: endpointIdentity(host.transport),
        excludes,
        mode,
        ...(claim === undefined ? {} : { claim }),
        ...(options.owner === undefined ? {} : { owner: options.owner }),
        ...(options.unmanaged === undefined ? {} : { unmanaged: options.unmanaged }),
        ...(options.maxReplicas === undefined ? {} : { maxReplicas: options.maxReplicas }),
        ...(options.idleMs === undefined ? {} : { idleMs: options.idleMs }),
        signal: options.signal,
        onProgress: options.onSyncProgress,
        ...(options.timings === undefined ? {} : { timings: options.timings }),
        ...(options.scanCache === undefined ? {} : { scanCache: options.scanCache }),
        ...(options.scanVerify === true ? { scanVerify: true } : {}),
        ...(scan === undefined ? {} : { scan }),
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

/** The agent's default exec timeout, used when the caller names none. */
const DEFAULT_JOB_TIMEOUT_MS = 24 * 60 * 60 * 1000;
const MIN_PIN_TTL_MS = 24 * 60 * 60 * 1000;
const MAX_PIN_TTL_MS = 7 * 24 * 60 * 60 * 1000;

/**
 * A background job's manifest pin must outlive the job. It covers the effective exec timeout
 * plus one hour, never less than 24 hours, and is capped at seven days.
 */
export function backgroundPinTtlMs(timeoutMs?: number): number {
  const effective = timeoutMs === undefined || timeoutMs <= 0 ? DEFAULT_JOB_TIMEOUT_MS : timeoutMs;
  return Math.min(Math.max(MIN_PIN_TTL_MS, effective + 60 * 60 * 1000), MAX_PIN_TTL_MS);
}

export interface PreparedBackgroundRun {
  readonly sync: RunSyncSummary | null;
  readonly required: boolean;
  /** Present only for a pool agent whose prepared manifest was pinned. */
  readonly pin: PinInfo | null;
  /** Policy for materialization under the supervisor's claim; null when there is no sync. */
  readonly syncPolicy: SyncPolicy | null;
  /** Local scan counters the preparation paid for. */
  readonly scan: ScanStats;
}

/**
 * Scan the local tree once and keep everything the claim and the sync need from that walk.
 * The caller has already compiled the matcher, so one `policy.compile` precedes one `scanWorkspace`.
 */
async function prepareScan(
  client: AgentClient,
  config: WorkspaceConfig,
  options: RunOptions,
  matcher?: { ast: MatcherAst; matcherDigest: string },
): Promise<PreparedScan> {
  const excludes = excludesOf(config, options.excludes);
  const available = matcher ?? await compileAgentMatcher(client, excludes);
  const scanOptions: ScanOptions = {
    ...(options.scanCache === undefined ? {} : { cache: options.scanCache }),
    ...(options.scanVerify === true ? { verify: true } : {}),
  };
  const scanned = await scanWorkspace(
    config.dir,
    compileMatcherAst(available.ast),
    options.timings,
    options.scanCache === undefined && options.scanVerify !== true ? undefined : scanOptions,
  );
  return {
    source: config.dir,
    excludes,
    matcherDigest: available.matcherDigest,
    ast: available.ast,
    scanned,
  };
}

function summarizeSnapshot(summary: {
  replicaId: number;
  generation: number;
  manifestDigest: string;
}): RunSyncSummary {
  return {
    mode: 'noop',
    planDigest: '',
    planToken: null,
    changes: 0,
    changesTruncated: false,
    needed: 0,
    generation: summary.generation,
    manifestDigest: summary.manifestDigest,
    replicaId: summary.replicaId,
    items: [],
  };
}

async function pinCurrentSnapshot(
  client: AgentClient,
  config: WorkspaceConfig,
  host: HostConfig,
  options: RunOptions,
): Promise<PreparedBackgroundRun> {
  await openWorkspaceReadOnly(client, config.name, host.root, options.signal);
  const pool = await poolStatus(client, config.name, host.root, options.signal);
  if (pool === null || pool.replicas.length === 0) {
    throw new AgentError(
      'STORE_CORRUPT',
      'background sync=never needs an existing replica with a published manifest; run a sync once',
    );
  }
  const affinity = options.owner === undefined
    ? []
    : pool.replicas.filter((replica) => replica.lastOwner === options.owner);
  const candidates = affinity.length > 0 ? affinity : pool.replicas;
  const chosen = candidates.reduce((best, replica) =>
    replica.lastUsedAt > best.lastUsedAt ? replica : best);
  if (chosen.manifestDigest === '') {
    throw new AgentError(
      'STORE_CORRUPT',
      `replica ${chosen.replicaId} has no committed manifest; run a sync once`,
    );
  }
  let pin: PinInfo;
  try {
    pin = await pinManifest(client, {
      workspaceId: config.name,
      manifestDigest: chosen.manifestDigest,
      ttlMs: backgroundPinTtlMs(options.timeoutMs),
      ...(options.signal === undefined ? {} : { signal: options.signal }),
    });
  } catch (error) {
    if (error instanceof AgentError && error.code === 'MANIFEST_MISMATCH') {
      throw new AgentError(
        'STORE_CORRUPT',
        `manifest ${chosen.manifestDigest} is not published in the store; run a sync once before a background sync=never job`,
        false,
        { replicaId: chosen.replicaId, manifestDigest: chosen.manifestDigest },
      );
    }
    throw error;
  }
  return {
    sync: summarizeSnapshot(chosen),
    required: false,
    pin,
    // The pinned manifest is a committed tree snapshot, not a single replica. Whichever replica
    // the supervisor claims must end with exactly this managed set; under the one contract its
    // invariant sweep may remove untracked non-excluded files.
    syncPolicy: {
      excludes: excludesOf(config, options.excludes),
    },
    scan: emptyScanStats(),
  };
}

/**
 * Prepare a background run under one claim: scan once, sync, then pin the committed manifest, then
 * release. The pin closes the window between the preparing claim and the supervisor's own claim. A
 * plan never pins; it cannot start a job.
 */
export async function prepareBackgroundRun(
  client: AgentClient,
  config: WorkspaceConfig,
  host: HostConfig,
  options: RunOptions,
  operations: Pick<RunOperations, 'sync'> = defaultOperations,
): Promise<PreparedBackgroundRun> {
  const requested = options.sync ?? 'auto';
  if (requested === 'never') {
    return pinCurrentSnapshot(client, config, host, options);
  }
  if (requested === 'plan') {
    const { sync, required } = await syncForRun(client, config, host, options, operations);
    return { sync, required, pin: null, syncPolicy: null, scan: mergeScanStats(sync?.scanStats) };
  }

  const excludes = excludesOf(config, options.excludes);
  const timings = options.timings;
  const measured = <T>(phase: 'matcherCompile' | 'claimAcquire' | 'release', work: () => Promise<T>): Promise<T> =>
    timings === undefined ? work() : timings.measure(phase, work);
  const agentMatcher = await measured('matcherCompile', () => compileAgentMatcher(client, excludes));
  const prepared = await prepareScan(client, config, options, agentMatcher);
  const matcherDigest = prepared.matcherDigest;
  const desiredManifestDigest = prepared.scanned.digest;
  await openWorkspace(client, config.name, host.root, false, options.signal);
  let claim: ReplicaClaim | undefined;
  try {
    claim = await measured('claimAcquire', () => acquireClaim(client, {
      workspaceId: config.name,
      root: host.root,
      ...(options.owner === undefined ? {} : { owner: options.owner }),
      desiredManifestDigest,
      ...(options.maxReplicas === undefined ? {} : { maxReplicas: options.maxReplicas }),
      ...(options.idleMs === undefined ? {} : { idleMs: options.idleMs }),
      matcherDigest,
      excludes,
      signal: options.signal,
    }));
    const { sync, required } = await syncForRun(client, config, host, options, operations, claim, prepared);
    if (sync?.manifestDigest === null || sync?.manifestDigest === undefined) {
      throw new AgentError('INTERNAL', 'background preparation produced no manifest digest to pin');
    }
    const pin = await pinManifest(client, {
      workspaceId: config.name,
      manifestDigest: sync.manifestDigest,
      ttlMs: backgroundPinTtlMs(options.timeoutMs),
      ...(options.signal === undefined ? {} : { signal: options.signal }),
    });
    return {
      sync,
      required,
      pin,
      syncPolicy: { excludes },
      scan: mergeScanStats(prepared.scanned.stats, sync?.scanStats),
    };
  } finally {
    const held = claim;
    if (held !== undefined) await measured('release', () => held.release());
  }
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
  const timings = options.timings ?? new PhaseTimings();
  const result = (value: Omit<RunResult, 'timings' | 'scan'>, scan: ScanStats): RunResult => {
    timings.finish();
    return { ...value, scan, timings: timings.snapshot() };
  };

  if (options.unmanaged === true) {
    if (requested === 'plan' || requested === 'apply') {
      throw new AgentError('INVALID_REQUEST', 'scratch has no source tree; sync=plan/apply requires a managed workspace');
    }
    await openWorkspaceUnmanaged(client, config.name, host.root, options.signal);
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
      timings,
      unmanaged: true,
    });
    return result({
      state: exec.state,
      sync: null,
      exec,
      ...(exec.replicaId === undefined ? {} : { replicaId: exec.replicaId }),
    }, emptyScanStats());
  }

  if (requested === 'plan') {
    const { sync, required } = await syncForRun(client, config, host, options, operations);
    const syncOnly = syncOnlyState(requested, required);
    return result({ state: syncOnly ?? 'sync-planned', sync, exec: null, ...(sync?.replicaId === undefined ? {} : { replicaId: sync.replicaId }) }, mergeScanStats(sync?.scanStats));
  }

  // Pool agent: open once and hold one claim across sync and its execution. The desired digest is
  // computed from the same single scan the sync then reuses, so manifest matching and the commit
  // describe one snapshot of the tree.
  const excludes = excludesOf(config, options.excludes);
  const agentMatcher = requested === 'never'
    ? undefined
    : await timings.measure('matcherCompile', () => compileAgentMatcher(client, excludes));
  const prepared = agentMatcher === undefined
    ? undefined
    : await prepareScan(client, config, options, agentMatcher);
  const desiredManifestDigest = prepared?.scanned.digest;
  const matcherDigest = prepared?.matcherDigest
    ?? await timings.measure('matcherCompile', () => compileMatcherDigest(client, excludes));
  await openWorkspace(client, config.name, host.root, false, options.signal);
  let claim: ReplicaClaim | undefined;
  try {
    claim = await timings.measure('claimAcquire', () => acquireClaim(client, {
      workspaceId: config.name,
      root: host.root,
      ...(options.owner === undefined ? {} : { owner: options.owner }),
      ...(desiredManifestDigest === undefined ? {} : { desiredManifestDigest }),
      ...(requested === 'never' ? { createDerived: false } : {}),
      ...(options.maxReplicas === undefined ? {} : { maxReplicas: options.maxReplicas }),
      ...(options.idleMs === undefined ? {} : { idleMs: options.idleMs }),
      matcherDigest,
      excludes,
      signal: options.signal,
    }));
    let sync: RunSyncSummary | null = null;
    if (requested !== 'never') {
      const preparedSync = await syncForRun(client, config, host, options, operations, claim, prepared);
      sync = preparedSync.sync;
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
      ...(requested === 'never'
        ? { syncPolicy: { excludes: excludesOf(config, options.excludes) } }
        : {}),
      ...(options.signal === undefined ? {} : { signal: options.signal }),
      ...(options.onExecProgress === undefined ? {} : { onProgress: options.onExecProgress }),
      timings,
    });
    return result({
      state: exec.state,
      sync,
      exec,
      replicaId: claim.replicaId,
    }, mergeScanStats(prepared?.scanned.stats, sync?.scanStats));
  } finally {
    const held = claim;
    if (held !== undefined) await timings.measure('release', () => held.release());
  }
}
