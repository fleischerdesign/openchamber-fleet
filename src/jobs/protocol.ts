/** Shared types and validation for detached Fleet jobs. */

import crypto from 'node:crypto';
import path from 'node:path';
import { isIrohAddr, isIrohRelay } from '../protocol/transport.js';
import type { HostTransport, IrohTransport } from '../protocol/transport.js';

export const SUPERVISOR_PROTOCOL = 3;
/** Protocol versions this build can recognise and coexist with; only 3 accepts new work. */
export const SUPERVISOR_PROTOCOLS: ReadonlySet<number> = new Set([1, 2, SUPERVISOR_PROTOCOL]);
export const JOB_RECORD_VERSION = 1;
export const JOB_RETENTION_MS = 7 * 24 * 60 * 60 * 1000;
export const HEARTBEAT_STALE_MS = 30_000;
export const RECONCILE_GRACE_MS = 10_000;
export const START_TIMEOUT_MS = 20_000;
export const MAX_ACTIVE_JOBS = 8;
export const DEFAULT_MAX_REPLICAS = 4;
export const DEFAULT_POLL_MS = 1_000;

export const TERMINAL_STATES: ReadonlySet<string> = new Set([
  'succeeded',
  'failed',
  'cancelled',
  'interrupted',
  'unknown',
]);

export type JobState =
  | 'queued'
  | 'starting'
  | 'running'
  | 'cancel-requested'
  | 'succeeded'
  | 'failed'
  | 'cancelled'
  | 'interrupted'
  | 'unknown';

export interface SshJobHost {
  readonly alias: string;
  readonly ssh: string;
  readonly port: number;
  readonly root: string;
}

/** An iroh record never carries `ssh`/`port`; a 0.14 reader rejects it structurally. */
export interface IrohJobHost {
  readonly alias: string;
  readonly root: string;
  readonly transport: IrohTransport;
}

export type JobHost = SshJobHost | IrohJobHost;

/** Serialize a resolved host for the durable job record; the SSH JSON shape never changes. */
export function jobHostOf(host: {
  readonly alias: string;
  readonly transport: HostTransport;
  readonly root: string;
}): JobHost {
  if (host.transport.kind === 'iroh') {
    return {
      alias: host.alias,
      root: host.root,
      transport: {
        kind: 'iroh',
        nodeId: host.transport.nodeId.toLowerCase(),
        ...(host.transport.relay === undefined ? {} : { relay: host.transport.relay }),
        ...(host.transport.addrs === undefined ? {} : { addrs: [...host.transport.addrs] }),
      },
    };
  }
  return { alias: host.alias, ssh: host.transport.ssh, port: host.transport.port, root: host.root };
}

/** Rebuild the live transport from a durable record. */
export function transportOfJobHost(jobHost: JobHost): HostTransport {
  if ('transport' in jobHost) {
    return {
      kind: 'iroh',
      nodeId: jobHost.transport.nodeId,
      ...(jobHost.transport.relay === undefined ? {} : { relay: jobHost.transport.relay }),
      ...(jobHost.transport.addrs === undefined ? {} : { addrs: [...jobHost.transport.addrs] }),
    };
  }
  return { kind: 'ssh', ssh: jobHost.ssh, port: jobHost.port };
}

export interface JobSupervisor {
  readonly pid: number;
  readonly instance: string;
  readonly startedAt: number;
  readonly version: string;
}

/** Why a queued job has not started yet; additive record data. */
export interface JobWaiting {
  readonly reason: 'replica-capacity' | 'pool-exhausted';
  readonly since: number;
  readonly holders?: unknown;
}

export interface JobRecord {
  readonly version: number;
  readonly jobId: string;
  readonly sessionID: string;
  readonly workspace: string;
  readonly directory: string;
  readonly target?: 'workspace' | 'scratch';
  readonly host: JobHost;
  readonly argv: string[];
  readonly cwd?: string;
  state: string;
  remoteJobId?: string;
  replicaId?: number;
  generation?: number;
  manifestDigest?: string;
  startedAt: number;
  updatedAt: number;
  endedAt?: number;
  exitCode?: number | null;
  signal?: number | null;
  stdoutBytes: number;
  stderrBytes: number;
  stdoutTail: string;
  stderrTail: string;
  error?: string;
  /** Manifest pin held by the preparing controller until the supervisor starts the job. */
  pinId?: string;
  pinExpiresAt?: number;
  /** Exhaustion retries while the job waits for a free replica. */
  requeueCount?: number;
  lastAttemptAt?: number;
  /** An additive admission/exhaustion wait; cleared when the job starts. */
  waiting?: JobWaiting;
  readonly supervisor: JobSupervisor;
}

export interface StartRequest {
  readonly version: number;
  readonly jobId: string;
  readonly sessionID: string;
  readonly workspace: string;
  readonly directory: string;
  readonly target?: 'workspace' | 'scratch';
  readonly host: JobHost;
  readonly argv: string[];
  readonly cwd?: string;
  readonly env: Record<string, string>;
  readonly timeoutMs?: number;
  /** Replica generation the caller synchronized against. */
  readonly expectedGeneration?: number;
  /** Manifest the caller synchronized against; materialized from the store if needed. */
  readonly expectedManifestDigest?: string;
  /** Affinity key for claim selection. */
  readonly owner?: string;
  /** Replica the caller synchronized against. */
  readonly preferReplica?: number;
  /** Host pool policy for the executing claim. */
  readonly maxReplicas?: number;
  readonly idleMs?: number;
  /** Policy the preparing sync used; materialization must not delete excluded paths. */
  readonly syncPolicy?: {
    readonly excludes: readonly string[];
  };
  /** Manifest pin from the preparing claim; released after the job starts. */
  readonly pinId?: string;
  readonly pinExpiresAt?: number;
  /** SSH only. */
  readonly agentPath?: string;
  readonly sshPath?: string;
  readonly sshEnv?: Record<string, string>;
  /** iroh only: absolute helper and controller key paths, resolved by the plugin or CLI. */
  readonly helperPath?: string;
  readonly keyPath?: string;
  readonly requestedAt: number;
}

export interface SupervisorDiscovery {
  readonly protocol: number;
  readonly version: string;
  readonly instance: string;
  readonly pid: number;
  readonly startedAt: number;
  readonly bootTime: number;
  readonly updatedAt: number;
  readonly stateRoot: string;
  readonly activeJobs: number;
  /** The build understands a graceful drain request. */
  readonly drain?: boolean;
  /** The supervisor is finishing accepted work and refuses new requests. */
  readonly draining?: boolean;
}

export interface SupervisorDrain {
  readonly instance: string;
  readonly requestedAt: number;
}

export interface SupervisorLock {
  readonly protocol: number;
  readonly version: string;
  readonly instance: string;
  readonly pid: number;
  readonly startedAt: number;
  readonly bootTime: number;
}

export interface RuntimePointer {
  readonly version: number;
  readonly stateRoot: string;
  readonly servicePid: number;
  readonly updatedAt: number;
}

export interface ServiceHeartbeat {
  readonly pid: number;
  readonly updatedAt: number;
}

export const JOB_ID = /^job-[a-f0-9]{16,64}$/;
export const INSTANCE_ID = /^[A-Za-z0-9._-]{1,128}$/;

export function newJobId(): string {
  return `job-${crypto.randomBytes(12).toString('hex')}`;
}

export function jobKey(workspace: string, host: string, jobId: string): string {
  return `${workspace}\0${host}\0${jobId}`;
}

export function isTerminal(state: string): boolean {
  return TERMINAL_STATES.has(state);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === 'object' && !Array.isArray(value);
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0;
}

function isInteger(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value);
}

function isHost(value: unknown): value is JobHost {
  if (!isRecord(value)) return false;
  if (!isNonEmptyString(value.alias) || !isNonEmptyString(value.root)) return false;
  if (value.transport !== undefined) {
    // An iroh host must not carry the SSH endpoint fields.
    if (value.ssh !== undefined || value.port !== undefined) return false;
    const transport = value.transport;
    if (!isRecord(transport) || transport.kind !== 'iroh') return false;
    return typeof transport.nodeId === 'string'
      && /^[0-9a-f]{64}$/.test(transport.nodeId)
      && (transport.relay === undefined || isIrohRelay(transport.relay))
      && (transport.addrs === undefined
        || (Array.isArray(transport.addrs) && transport.addrs.every((addr) => isIrohAddr(addr))));
  }
  // An SSH host must not carry a transport.
  return isNonEmptyString(value.ssh)
    && isInteger(value.port)
    && value.port >= 1
    && value.port <= 65535;
}

function isSupervisor(value: unknown): value is JobSupervisor {
  if (!isRecord(value)) return false;
  return isInteger(value.pid)
    && value.pid > 0
    && isNonEmptyString(value.instance)
    && isInteger(value.startedAt)
    && isNonEmptyString(value.version);
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.length > 0 && value.every((entry) => typeof entry === 'string' && entry.length > 0);
}

function isEnv(value: unknown): value is Record<string, string> {
  if (!isRecord(value)) return false;
  return Object.entries(value).every(([key, entry]) => key.length > 0 && typeof entry === 'string');
}

function isSyncPolicy(value: unknown): value is StartRequest['syncPolicy'] {
  if (!isRecord(value)) return false;
  return Array.isArray(value.excludes) && value.excludes.every((entry) => typeof entry === 'string');
}

export function isJobRecord(value: unknown): value is JobRecord {
  if (!isRecord(value)) return false;
  return value.version === JOB_RECORD_VERSION
    && typeof value.jobId === 'string' && JOB_ID.test(value.jobId)
    && isNonEmptyString(value.sessionID)
    && isNonEmptyString(value.workspace)
    && isNonEmptyString(value.directory)
    && (value.target === undefined || value.target === 'workspace' || value.target === 'scratch')
    && isHost(value.host)
    && isStringArray(value.argv)
    && typeof value.state === 'string'
    && isInteger(value.startedAt)
    && isInteger(value.updatedAt)
    && isInteger(value.stdoutBytes)
    && isInteger(value.stderrBytes)
    && typeof value.stdoutTail === 'string'
    && typeof value.stderrTail === 'string'
    && isSupervisor(value.supervisor)
    && (value.cwd === undefined || typeof value.cwd === 'string')
    && (value.remoteJobId === undefined || typeof value.remoteJobId === 'string')
    && (value.replicaId === undefined || (isInteger(value.replicaId) && value.replicaId >= 0))
    && (value.generation === undefined || isInteger(value.generation))
    && (value.manifestDigest === undefined || isNonEmptyString(value.manifestDigest))
    && (value.endedAt === undefined || isInteger(value.endedAt))
    && (value.exitCode === undefined || value.exitCode === null || isInteger(value.exitCode))
    && (value.signal === undefined || value.signal === null || isInteger(value.signal))
    && (value.error === undefined || typeof value.error === 'string')
    && (value.pinId === undefined || isNonEmptyString(value.pinId))
    && (value.pinExpiresAt === undefined || isInteger(value.pinExpiresAt))
    && (value.requeueCount === undefined || (isInteger(value.requeueCount) && value.requeueCount >= 0))
    && (value.lastAttemptAt === undefined || isInteger(value.lastAttemptAt))
    && (value.waiting === undefined || isWaiting(value.waiting));
}

function isWaiting(value: unknown): value is JobWaiting {
  if (!isRecord(value)) return false;
  return (value.reason === 'replica-capacity' || value.reason === 'pool-exhausted')
    && isInteger(value.since);
}

export function isStartRequest(value: unknown): value is StartRequest {
  if (!isRecord(value)) return false;
  return value.version === JOB_RECORD_VERSION
    && typeof value.jobId === 'string' && JOB_ID.test(value.jobId)
    && isNonEmptyString(value.sessionID)
    && isNonEmptyString(value.workspace)
    && isNonEmptyString(value.directory)
    && (value.target === undefined || value.target === 'workspace' || value.target === 'scratch')
    && isHost(value.host)
    && isStringArray(value.argv)
    && (value.cwd === undefined || typeof value.cwd === 'string')
    && isEnv(value.env)
    && (value.timeoutMs === undefined || (isInteger(value.timeoutMs) && value.timeoutMs > 0))
    && (value.expectedGeneration === undefined || isInteger(value.expectedGeneration))
    && (value.expectedManifestDigest === undefined || isNonEmptyString(value.expectedManifestDigest))
    && (value.owner === undefined || isNonEmptyString(value.owner))
    && (value.preferReplica === undefined || (isInteger(value.preferReplica) && value.preferReplica >= 0))
    && (value.maxReplicas === undefined || (isInteger(value.maxReplicas) && value.maxReplicas >= 1 && value.maxReplicas <= 16))
    && (value.idleMs === undefined || (isInteger(value.idleMs) && value.idleMs > 0))
    && (value.syncPolicy === undefined || isSyncPolicy(value.syncPolicy))
    && (value.pinId === undefined || isNonEmptyString(value.pinId))
    && (value.pinExpiresAt === undefined || isInteger(value.pinExpiresAt))
    && isStartTransport(value.host, value)
    && isInteger(value.requestedAt);
}

function isAbsolutePath(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0 && path.isAbsolute(value);
}

/** SSH keeps today's fields; an iroh request carries only the resolved helper and key paths. */
function isStartTransport(host: JobHost, value: Record<string, unknown>): boolean {
  if ('transport' in host) {
    return value.agentPath === undefined
      && value.sshPath === undefined
      && value.sshEnv === undefined
      && isAbsolutePath(value.helperPath)
      && isAbsolutePath(value.keyPath);
  }
  return isNonEmptyString(value.agentPath)
    && (value.sshPath === undefined || isNonEmptyString(value.sshPath))
    && (value.sshEnv === undefined || isEnv(value.sshEnv))
    && value.helperPath === undefined
    && value.keyPath === undefined;
}

/** The connection options a start request carries; it never synthesizes missing fields. */
export function startTransportOptions(
  request: Pick<StartRequest, 'agentPath' | 'sshPath' | 'sshEnv' | 'helperPath' | 'keyPath'>,
): {
  agentPath?: string;
  env?: Record<string, string>;
  sshPath?: string;
  helperPath?: string;
  keyPath?: string;
} {
  return {
    ...(request.agentPath === undefined ? {} : { agentPath: request.agentPath }),
    ...(request.sshEnv === undefined ? {} : { env: request.sshEnv }),
    ...(request.sshPath === undefined ? {} : { sshPath: request.sshPath }),
    ...(request.helperPath === undefined ? {} : { helperPath: request.helperPath }),
    ...(request.keyPath === undefined ? {} : { keyPath: request.keyPath }),
  };
}

function supportedSupervisorProtocol(value: unknown): boolean {
  // Protocols 1 and 2 are structurally readable so a live older supervisor can be recognised and
  // left alone (or drained). Only protocol 3 is admitted for new work.
  return typeof value === 'number' && SUPERVISOR_PROTOCOLS.has(value);
}

export function isSupervisorDiscovery(value: unknown): value is SupervisorDiscovery {
  if (!isRecord(value)) return false;
  return supportedSupervisorProtocol(value.protocol)
    && isNonEmptyString(value.version)
    && isNonEmptyString(value.instance)
    && isInteger(value.pid) && value.pid > 0
    && isInteger(value.startedAt)
    && isInteger(value.bootTime)
    && isInteger(value.updatedAt)
    && isNonEmptyString(value.stateRoot)
    && isInteger(value.activeJobs)
    && (value.drain === undefined || typeof value.drain === 'boolean')
    && (value.draining === undefined || typeof value.draining === 'boolean');
}

export function isSupervisorDrain(value: unknown): value is SupervisorDrain {
  if (!isRecord(value)) return false;
  return isNonEmptyString(value.instance) && isInteger(value.requestedAt);
}

export function isSupervisorLock(value: unknown): value is SupervisorLock {
  if (!isRecord(value)) return false;
  return supportedSupervisorProtocol(value.protocol)
    && isNonEmptyString(value.version)
    && isNonEmptyString(value.instance)
    && isInteger(value.pid) && value.pid > 0
    && isInteger(value.startedAt)
    && isInteger(value.bootTime);
}

export function isRuntimePointer(value: unknown): value is RuntimePointer {
  if (!isRecord(value)) return false;
  return value.version === 1
    && isNonEmptyString(value.stateRoot)
    && isInteger(value.servicePid)
    && isInteger(value.updatedAt);
}

export function isServiceHeartbeat(value: unknown): value is ServiceHeartbeat {
  if (!isRecord(value)) return false;
  return isInteger(value.pid) && value.pid > 0 && isInteger(value.updatedAt);
}
