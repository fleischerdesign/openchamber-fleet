/** The job state machine: claims requests, owns SSH handles, writes durable records. */

import { AgentError } from '../v1/errors.js';
import { connectHost, startExecCommand, unpinManifest } from '../v1/operations.js';
import type { AgentClient } from '../v1/client.js';
import type { ExecHandle, ExecOptions, ExecProgress, ExecResult } from '../v1/operations.js';
import { JobStore } from '../jobs/store.js';
import {
  DEFAULT_MAX_REPLICAS,
  MAX_ACTIVE_JOBS,
  isStartRequest,
  isTerminal,
  transportOfJobHost,
  type JobHost,
  type JobRecord,
  type StartRequest,
} from '../jobs/protocol.js';
import { endpointIdentity } from '../v1/transport.js';

export interface SupervisorExecutor {
  connect: (
    host: JobHost,
    options: { agentPath: string; env?: Record<string, string>; sshPath?: string },
  ) => Promise<AgentClient>;
  start: (client: AgentClient, options: ExecOptions) => Promise<ExecHandle>;
}

export interface SupervisorCoreOptions {
  readonly store: JobStore;
  readonly instance: string;
  readonly startedAt: number;
  readonly version: string;
  readonly executor?: SupervisorExecutor;
  readonly now?: () => number;
  readonly log?: (message: string) => void;
  readonly maxActive?: number;
  /** Production supervisors own the lock; tests exercise the core without it. */
  readonly requireLock?: boolean;
}

interface ActiveJob {
  record: JobRecord;
  handle: ExecHandle;
  closed: boolean;
}

const RETRY_WINDOW_MS = 10 * 60 * 1000;
const RETRY_BASE_MS = 1_000;
const RETRY_MAX_MS = 30_000;

interface RequeueState {
  attempts: number;
  nextAt: number;
  lastAttemptAt: number;
  lastError: string;
}

const defaultExecutor: SupervisorExecutor = {
  connect: (host, options) => connectHost({ transport: transportOfJobHost(host), root: host.root }, options),
  start: startExecCommand,
};

function messageOf(error: unknown): string {
  if (error instanceof Error) return error.message;
  return String(error);
}

function tailOf(buffer: Buffer): string {
  return buffer.subarray(Math.max(0, buffer.length - 4096)).toString('utf8');
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export class SupervisorCore {
  private readonly store: JobStore;
  private readonly executor: SupervisorExecutor;
  private readonly now: () => number;
  private readonly log: (message: string) => void;
  private readonly maxActive: number;
  private readonly requireLock: boolean;
  private readonly supervisor: JobRecord['supervisor'];
  private readonly active = new Map<string, ActiveJob>();
  private readonly starting = new Set<string>();
  private readonly pending = new Map<string, StartRequest>();
  private readonly requeue = new Map<string, RequeueState>();
  private readonly requeueAttempts = new Map<string, number>();
  /** First start attempt per job; the retry window is measured from here, not `requestedAt`. */
  private readonly firstAttemptAt = new Map<string, number>();
  private queued: string[] = [];
  private ticking = false;
  private stopping = false;
  private draining = false;

  constructor(options: SupervisorCoreOptions) {
    this.store = options.store;
    this.executor = options.executor ?? defaultExecutor;
    this.now = options.now ?? (() => Date.now());
    this.log = options.log ?? (() => {});
    this.maxActive = options.maxActive ?? MAX_ACTIVE_JOBS;
    this.requireLock = options.requireLock === true;
    this.supervisor = {
      pid: process.pid,
      instance: options.instance,
      startedAt: options.startedAt,
      version: options.version,
    };
  }

  /** Mark every non-terminal record from an older supervisor instance as interrupted. */
  async recover(): Promise<void> {
    this.store.ensure();
    const now = this.now();
    for (const record of this.store.listJobs()) {
      if (isTerminal(record.state)) continue;
      this.write({
        ...record,
        state: 'interrupted',
        updatedAt: now,
        endedAt: now,
        error: 'The supervisor stopped before the job finished.',
      });
    }
    for (const jobId of this.store.listClaimedIds()) {
      const value = this.store.readClaimedRequest(jobId);
      this.failPending(jobId, value, 'The supervisor restarted before the job started.');
      this.store.deleteClaimed(jobId);
      if (isStartRequest(value)) await this.releasePin(value);
    }
    // Unclaimed requests are safe to process: no client was told they started.
    // A draining supervisor leaves exactly this state for its successor.
    for (const jobId of this.store.listCancelIds()) this.store.deleteCancel(jobId);
    this.store.prune(now);
  }

  /** Stop accepting new spool requests; accepted work still finishes. */
  beginDrain(): void {
    if (this.draining || this.stopping) return;
    this.draining = true;
    this.log('drain requested: refusing new jobs until accepted work is finished');
  }

  isDraining(): boolean {
    return this.draining;
  }

  /** Process cancellations and start requests, then fill free execution slots. */
  async tick(): Promise<void> {
    if (this.ticking || this.stopping) return;
    if (this.requireLock && !this.store.ownsLock(this.supervisor.instance)) {
      this.stopping = true;
      this.log('lock lost; refusing every new claim');
      return;
    }
    this.ticking = true;
    try {
      await this.processCancels();
      if (this.requireLock && !this.store.ownsLock(this.supervisor.instance)) {
        this.stopping = true;
        this.log('lock lost while processing cancellations; refusing every new claim');
        return;
      }
      if (!this.draining) this.processRequests();
      this.pump();
    } catch (error) {
      this.log(`tick failed: ${messageOf(error)}`);
    } finally {
      this.ticking = false;
    }
  }

  /** Persist the output tails of running jobs without changing their state. */
  persistActive(): void {
    const now = this.now();
    for (const active of this.active.values()) {
      if (active.closed) continue;
      active.record.updatedAt = now;
      this.write(active.record);
    }
  }

  activeCount(): number {
    return this.active.size;
  }

  pendingCount(): number {
    return this.active.size + this.starting.size + this.queued.length;
  }

  idle(): boolean {
    return this.active.size === 0
      && this.starting.size === 0
      && this.queued.length === 0
      && this.pending.size === 0
      && this.requeue.size === 0;
  }

  /** Cancel active jobs, give them a grace period, then mark what remains interrupted. */
  async shutdown(graceMs = 2000): Promise<void> {
    this.stopping = true;
    const now = this.now();
    for (const active of this.active.values()) {
      if (active.closed) continue;
      active.record.state = 'cancel-requested';
      active.record.updatedAt = now;
      this.write(active.record);
      try {
        await active.handle.cancel(graceMs);
      } catch (error) {
        this.log(`cancel ${active.record.jobId} failed: ${messageOf(error)}`);
      }
    }
    const deadline = now + graceMs + 2000;
    while ((this.active.size > 0 || this.starting.size > 0) && this.now() < deadline) {
      await delay(100);
    }
    for (const active of this.active.values()) {
      if (active.closed) continue;
      active.closed = true;
      this.write({
        ...active.record,
        state: 'interrupted',
        updatedAt: this.now(),
        endedAt: this.now(),
        error: 'The supervisor stopped before the job finished.',
      });
      active.handle.close();
    }
    for (const jobId of new Set([...this.queued, ...this.requeue.keys(), ...this.pending.keys()])) {
      const record = this.store.readJob(jobId);
      const request = this.pending.get(jobId);
      if (!record || isTerminal(record.state)) {
        if (request) await this.releasePin(request);
        continue;
      }
      this.write({
        ...record,
        state: 'interrupted',
        updatedAt: this.now(),
        endedAt: this.now(),
        error: 'The supervisor stopped before the job started.',
      });
      if (request) await this.releasePin(request);
    }
    this.active.clear();
    this.starting.clear();
    this.queued = [];
    this.requeue.clear();
    this.requeueAttempts.clear();
    this.firstAttemptAt.clear();
    this.pending.clear();
  }

  private processRequests(): void {
    if (this.requireLock && !this.store.ownsLock(this.supervisor.instance)) {
      this.stopping = true;
      return;
    }
    for (const jobId of this.store.listRequestIds()) {
      if (this.requireLock && !this.store.ownsLock(this.supervisor.instance)) {
        this.stopping = true;
        return;
      }
      if (this.active.has(jobId) || this.starting.has(jobId) || this.pending.has(jobId) || this.store.readJob(jobId)) {
        this.store.deleteRequest(jobId);
        continue;
      }
      const claim = this.store.claimRequest(jobId);
      if (!claim.claimed) continue;
      if (!isStartRequest(claim.value) || claim.value.jobId !== jobId) {
        this.store.deleteClaimed(jobId);
        this.log(`discarded invalid start request ${jobId}`);
        continue;
      }
      const record = this.recordFor(claim.value, 'queued');
      try {
        this.store.writeJob(record);
      } catch (error) {
        const restored = this.store.restoreClaimed(jobId);
        if (!restored) {
          this.store.deleteClaimed(jobId);
          this.log(
            `could not persist request ${jobId}: ${messageOf(error)}; claim dropped so it cannot start after a reported failure`,
          );
        } else {
          this.log(`could not persist request ${jobId}: ${messageOf(error)}; restored for retry`);
        }
        continue;
      }
      this.store.deleteClaimed(jobId);
      this.pending.set(jobId, claim.value);
      this.queued.push(jobId);
    }
  }

  private pump(): void {
    this.promoteRequeues();
    // A blocked key must not block later keys: scan each queued job at most once per pump and put
    // a capacity-blocked job back at the end of the queue.
    let scanned = 0;
    const total = this.queued.length;
    while (
      !this.stopping
      && this.active.size + this.starting.size < this.maxActive
      && scanned < total
    ) {
      const jobId = this.queued.shift();
      if (!jobId) break;
      scanned += 1;
      const request = this.pending.get(jobId);
      const record = this.store.readJob(jobId);
      if (!request || !record || record.state !== 'queued') {
        this.pending.delete(jobId);
        continue;
      }
      if (this.admissionBlocked(record, request)) {
        const latest = this.store.readJob(jobId);
        if (latest === null || !isTerminal(latest.state)) this.queued.push(jobId);
        continue;
      }
      this.starting.add(jobId);
      void this.startJob(record, request)
        .catch((error: unknown) => this.log(`start ${jobId} failed: ${messageOf(error)}`))
        .finally(() => {
          this.starting.delete(jobId);
          this.pump();
        });
    }
  }

  private jobKey(record: Pick<JobRecord, 'host' | 'workspace'>): string {
    return `${endpointIdentity(transportOfJobHost(record.host))}\0${record.workspace}`;
  }

  /** `starting + active` for one host/workspace key. Scratch jobs never consume a replica slot. */
  private keyLoad(key: string): number {
    let load = 0;
    for (const active of this.active.values()) {
      if (this.jobKey(active.record) === key) load += 1;
    }
    for (const jobId of this.starting) {
      const record = this.store.readJob(jobId);
      if (record && this.jobKey(record) === key) load += 1;
    }
    return load;
  }

  /**
   * Keep a managed job queued while its host/workspace key already has `maxReplicas` starting or
   * active jobs. The agent's `REPLICA_POOL_EXHAUSTED` remains the authoritative backstop for the
   * actual pool. An admission wait cannot outlive the pin protection window.
   */
  private admissionBlocked(record: JobRecord, request: StartRequest): boolean {
    if (record.target === 'scratch') return false;
    const limit = request.maxReplicas ?? DEFAULT_MAX_REPLICAS;
    const key = this.jobKey(record);
    if (this.keyLoad(key) < limit) {
      if (record.waiting !== undefined) {
        const { waiting: _waiting, ...rest } = record;
        this.write({ ...rest, updatedAt: this.now() });
      }
      return false;
    }
    const now = this.now();
    // A reason change must not restart the wait: use the earliest recorded start, whether it came
    // from an exhaustion retry or the first start attempt. A job that has never been attempted
    // starts here: time queued behind the global process cap is not admission waiting.
    const since = record.waiting?.since
      ?? this.firstAttemptAt.get(record.jobId)
      ?? now;
    const expiresAt = request.pinExpiresAt;
    const expired = expiresAt !== undefined
      ? now >= expiresAt - 3_600_000
      : now - since >= RETRY_WINDOW_MS;
    if (expired) {
      void this.failAdmission(record, request);
      return true;
    }
    if (record.waiting?.reason !== 'replica-capacity' || record.waiting.since !== since) {
      this.write({
        ...record,
        updatedAt: now,
        waiting: { reason: 'replica-capacity', since },
      });
    }
    return true;
  }

  private async failAdmission(record: JobRecord, request: StartRequest): Promise<void> {
    this.pending.delete(record.jobId);
    this.queued = this.queued.filter((entry) => entry !== record.jobId);
    this.requeue.delete(record.jobId);
    this.requeueAttempts.delete(record.jobId);
    this.firstAttemptAt.delete(record.jobId);
    const now = this.now();
    const current = this.store.readJob(record.jobId);
    if (current !== null && !isTerminal(current.state)) {
      this.write({
        ...current,
        state: 'failed',
        updatedAt: now,
        endedAt: now,
        waiting: undefined,
        error: request.pinExpiresAt !== undefined
          ? 'No replica capacity became available before the manifest pin was within one hour of expiring. Start the job again after a slot frees.'
          : 'No replica capacity became available within the retry window. Start the job again after a slot frees.',
      });
    }
    await this.releasePin(request);
    this.log(`job ${record.jobId} waited too long for replica capacity`);
  }

  private async startJob(record: JobRecord, request: StartRequest): Promise<void> {
    if (this.requireLock && !this.store.ownsLock(this.supervisor.instance)) {
      this.stopping = true;
      return;
    }
    if (this.cancelRequested(record.jobId, record.state)) {
      await this.cancelRequeued(record.jobId, request);
      return;
    }
    const now = this.now();
    if (!this.firstAttemptAt.has(record.jobId)) {
      this.firstAttemptAt.set(record.jobId, now);
    }
    this.write({ ...record, state: 'starting', updatedAt: now, waiting: undefined });
    let client: AgentClient | undefined;
    let handle: ExecHandle | undefined;
    try {
      client = await this.executor.connect(record.host, {
        agentPath: request.agentPath,
        ...(request.sshEnv === undefined ? {} : { env: request.sshEnv }),
        ...(request.sshPath === undefined ? {} : { sshPath: request.sshPath }),
      });
      if (this.stopping || (this.requireLock && !this.store.ownsLock(this.supervisor.instance))) {
        await this.releasePin(request, client);
        client.close();
        return;
      }
      const progress = (update: ExecProgress): void => {
        const current = this.active.get(record.jobId)?.record;
        if (!current) return;
        current.stdoutBytes = update.stdoutBytes;
        current.stderrBytes = update.stderrBytes;
        current.stdoutTail = update.stdoutTail;
        current.stderrTail = update.stderrTail;
      };
      handle = await this.executor.start(client, {
        workspaceId: record.workspace,
        root: record.host.root,
        argv: record.argv,
        ...(record.cwd === undefined ? {} : { cwd: record.cwd }),
        env: request.env,
        ...(request.timeoutMs === undefined ? {} : { timeoutMs: request.timeoutMs }),
        ...(request.expectedGeneration === undefined ? {} : { expectedGeneration: request.expectedGeneration }),
        ...(request.expectedManifestDigest === undefined ? {} : { expectedManifestDigest: request.expectedManifestDigest }),
        owner: request.owner ?? `supervisor:${this.supervisor.instance}`,
        ...(request.preferReplica === undefined ? {} : { preferReplica: request.preferReplica }),
        ...(request.maxReplicas === undefined ? {} : { maxReplicas: request.maxReplicas }),
        ...(request.idleMs === undefined ? {} : { idleMs: request.idleMs }),
        ...(request.syncPolicy === undefined ? {} : { syncPolicy: request.syncPolicy }),
        ...(record.target === 'scratch' ? { unmanaged: true } : {}),
        assertOwnership: () => !this.requireLock || this.store.ownsLock(this.supervisor.instance),
        onProgress: progress,
      });
      // The job now holds its own claim; the preparatory pin has done its job.
      this.requeueAttempts.delete(record.jobId);
      this.firstAttemptAt.delete(record.jobId);
      await this.releasePin(request, client);
      if (this.requireLock && !this.store.ownsLock(this.supervisor.instance)) {
        await handle.cancel(2_000).catch(() => {});
        handle.close();
        return;
      }
      const current = this.store.readJob(record.jobId) ?? record;
      if (this.stopping || isTerminal(current.state)) {
        await handle.cancel(2000).catch(() => {});
        handle.close();
        return;
      }
      if (current.state === 'cancel-requested') {
        void handle.cancel(2000).catch((error: unknown) => this.log(`cancel ${record.jobId} failed: ${messageOf(error)}`));
      }
      const runningAt = this.now();
      const running: JobRecord = {
        ...current,
        state: current.state === 'cancel-requested' ? 'cancel-requested' : 'running',
        remoteJobId: handle.jobId,
        ...(handle.replicaId === undefined ? {} : { replicaId: handle.replicaId }),
        startedAt: runningAt,
        updatedAt: runningAt,
      };
      this.write(running);
      const active: ActiveJob = { record: running, handle, closed: false };
      this.active.set(record.jobId, active);
      this.pending.delete(record.jobId);
      void handle.result.then(
        (result) => this.finish(active, result),
        (error: unknown) => this.fail(active, error),
      );
    } catch (error) {
      this.pending.delete(record.jobId);
      if (handle) handle.close();
      const current = this.store.readJob(record.jobId);
      const attemptAt = this.now();
      const exhausted = error instanceof AgentError && error.code === 'REPLICA_POOL_EXHAUSTED';
      if (this.cancelRequested(record.jobId, current?.state)) {
        await this.cancelRequeued(record.jobId, request);
        if (client) client.close();
        return;
      }
      if (
        exhausted
        && !this.stopping
        && current !== null
        && !isTerminal(current.state)
        && attemptAt - (this.firstAttemptAt.get(record.jobId) ?? request.requestedAt) < RETRY_WINDOW_MS
      ) {
        const attempts = (this.requeueAttempts.get(record.jobId) ?? 0) + 1;
        this.requeueAttempts.set(record.jobId, attempts);
        this.requeue.set(record.jobId, {
          attempts,
          nextAt: attemptAt + Math.min(RETRY_BASE_MS * 2 ** (attempts - 1), RETRY_MAX_MS),
          lastAttemptAt: attemptAt,
          lastError: messageOf(error),
        });
        this.write({
          ...current,
          state: 'queued',
          updatedAt: attemptAt,
          requeueCount: attempts,
          lastAttemptAt: attemptAt,
          waiting: {
            reason: 'pool-exhausted',
            since: this.firstAttemptAt.get(record.jobId) ?? request.requestedAt,
            ...(error instanceof AgentError && error.details.holders !== undefined
              ? { holders: error.details.holders }
              : {}),
          },
        });
        // Keep the request and its pin: the job is still pending, not failed.
        this.pending.set(record.jobId, request);
        if (client) client.close();
        this.log(`job ${record.jobId} waits for a replica (attempt ${attempts}): ${messageOf(error)}`);
        return;
      }
      this.requeueAttempts.delete(record.jobId);
      this.firstAttemptAt.delete(record.jobId);
      if (current !== null && !isTerminal(current.state)) {
        this.write({
          ...current,
          state: 'failed',
          updatedAt: attemptAt,
          endedAt: attemptAt,
          waiting: undefined,
          error: messageOf(error),
        });
      }
      await this.releasePin(request, client);
      if (client) client.close();
      this.log(`job ${record.jobId} failed to start: ${messageOf(error)}`);
    }
  }

  private finish(active: ActiveJob, result: ExecResult): void {
    if (active.closed) return;
    active.closed = true;
    const now = this.now();
    this.write({
      ...active.record,
      state: result.state,
      ...(result.replicaId === undefined ? {} : { replicaId: result.replicaId }),
      ...(result.generation === undefined ? {} : { generation: result.generation }),
      ...(result.manifestDigest === undefined ? {} : { manifestDigest: result.manifestDigest }),
      exitCode: result.exitCode,
      signal: result.signal,
      endedAt: now,
      updatedAt: now,
      stdoutBytes: result.stdout.length,
      stderrBytes: result.stderr.length,
      stdoutTail: tailOf(result.stdout),
      stderrTail: tailOf(result.stderr),
      error: undefined,
    });
    active.handle.close();
    this.active.delete(active.record.jobId);
    this.pump();
  }

  private fail(active: ActiveJob, error: unknown): void {
    if (active.closed) return;
    active.closed = true;
    const state = error instanceof AgentError && error.code === 'OPERATION_UNKNOWN' ? 'unknown' : 'failed';
    this.write({
      ...active.record,
      state,
      updatedAt: this.now(),
      endedAt: this.now(),
      error: messageOf(error),
    });
    active.handle.close();
    this.active.delete(active.record.jobId);
    this.pump();
  }

  private async processCancels(): Promise<void> {
    for (const jobId of this.store.listCancelIds()) {
      try {
        const record = this.store.readJob(jobId);
        if (!record || isTerminal(record.state)) {
          this.store.deleteCancel(jobId);
          continue;
        }
        if (record.state === 'queued') {
          const request = this.pending.get(jobId);
          this.queued = this.queued.filter((entry) => entry !== jobId);
          this.requeue.delete(jobId);
          this.requeueAttempts.delete(jobId);
          this.firstAttemptAt.delete(jobId);
          this.pending.delete(jobId);
          const now = this.now();
          this.write({ ...record, state: 'cancelled', updatedAt: now, endedAt: now, waiting: undefined });
          if (request) await this.releasePin(request);
          this.store.deleteCancel(jobId);
          continue;
        }
        const active = this.active.get(jobId);
        if (active?.closed) {
          this.store.deleteCancel(jobId);
          continue;
        }
        const now = this.now();
        this.write({ ...record, state: 'cancel-requested', updatedAt: now });
        if (active) {
          await active.handle.cancel(2000).catch((error: unknown) => this.log(`cancel ${jobId} failed: ${messageOf(error)}`));
        }
        this.store.deleteCancel(jobId);
      } catch (error) {
        this.log(`cancel request ${jobId} failed: ${messageOf(error)}`);
        this.store.deleteCancel(jobId);
      }
    }
  }

  private cancelRequested(jobId: string, state?: string): boolean {
    return state === 'cancel-requested' || this.store.listCancelIds().includes(jobId);
  }

  private async cancelRequeued(jobId: string, request: StartRequest): Promise<void> {
    this.pending.delete(jobId);
    this.requeue.delete(jobId);
    this.requeueAttempts.delete(jobId);
    this.firstAttemptAt.delete(jobId);
    this.queued = this.queued.filter((entry) => entry !== jobId);
    const record = this.store.readJob(jobId);
    if (record !== null && !isTerminal(record.state)) {
      this.write({
        ...record,
        state: 'cancelled',
        updatedAt: this.now(),
        endedAt: this.now(),
        waiting: undefined,
      });
    }
    this.store.deleteCancel(jobId);
    await this.releasePin(request);
  }

  /** Move due exhaustion retries back into the start queue; expire the retry window here too. */
  private promoteRequeues(): void {
    if (this.requeue.size === 0) return;
    const now = this.now();
    for (const [jobId, state] of [...this.requeue]) {
      if (now < state.nextAt) continue;
      this.requeue.delete(jobId);
      const request = this.pending.get(jobId);
      if (!request) continue;
      if (this.cancelRequested(jobId)) {
        void this.cancelRequeued(jobId, request);
        continue;
      }
      if (now - (this.firstAttemptAt.get(jobId) ?? request.requestedAt) >= RETRY_WINDOW_MS) {
        void this.failRequeued(jobId, request, state.lastError);
        continue;
      }
      if (!this.queued.includes(jobId)) this.queued.push(jobId);
    }
  }

  private async failRequeued(jobId: string, request: StartRequest, error: string): Promise<void> {
    this.pending.delete(jobId);
    this.requeueAttempts.delete(jobId);
    this.firstAttemptAt.delete(jobId);
    const record = this.store.readJob(jobId);
    if (record !== null && !isTerminal(record.state)) {
      this.write({
        ...record,
        state: 'failed',
        updatedAt: this.now(),
        endedAt: this.now(),
        waiting: undefined,
        error,
      });
    }
    await this.releasePin(request);
    this.log(`job ${jobId} exhausted its ${RETRY_WINDOW_MS / 60_000}-minute retry window: ${error}`);
  }

  /** Best effort and never part of the job outcome; the pin expires on its own if this fails. */
  private async releasePin(
    request: Pick<StartRequest, 'pinId' | 'workspace' | 'host' | 'agentPath' | 'sshEnv' | 'sshPath'>,
    client?: AgentClient,
  ): Promise<void> {
    if (request.pinId === undefined) return;
    let owned: AgentClient | undefined;
    try {
      owned = client ?? await this.executor.connect(request.host, {
        agentPath: request.agentPath,
        ...(request.sshEnv === undefined ? {} : { env: request.sshEnv }),
        ...(request.sshPath === undefined ? {} : { sshPath: request.sshPath }),
      });
      await unpinManifest(owned, { workspaceId: request.workspace, pinId: request.pinId });
    } catch (error) {
      this.log(`unpin ${request.pinId} failed: ${messageOf(error)}`);
    } finally {
      if (client === undefined) owned?.close();
    }
  }

  private failPending(jobId: string, value: unknown, error: string): void {
    if (this.store.readJob(jobId)) return;
    if (!isStartRequest(value) || value.jobId !== jobId) {
      this.log(`discarded invalid pending request ${jobId}`);
      return;
    }
    const now = this.now();
    this.write({
      ...this.recordFor(value, 'interrupted'),
      updatedAt: now,
      endedAt: now,
      error,
    });
  }

  private recordFor(request: StartRequest, state: string): JobRecord {
    return {
      version: 1,
      jobId: request.jobId,
      sessionID: request.sessionID,
      workspace: request.workspace,
      directory: request.directory,
      ...(request.target === undefined ? {} : { target: request.target }),
      host: request.host,
      argv: [...request.argv],
      ...(request.cwd === undefined ? {} : { cwd: request.cwd }),
      ...(request.pinId === undefined ? {} : { pinId: request.pinId }),
      ...(request.pinExpiresAt === undefined ? {} : { pinExpiresAt: request.pinExpiresAt }),
      state,
      startedAt: request.requestedAt,
      updatedAt: this.now(),
      stdoutBytes: 0,
      stderrBytes: 0,
      stdoutTail: '',
      stderrTail: '',
      supervisor: this.supervisor,
    };
  }

  private write(record: JobRecord): void {
    try {
      this.store.writeJob(record);
    } catch (error) {
      this.log(`could not persist job ${record.jobId}: ${messageOf(error)}`);
    }
  }
}
