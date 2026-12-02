/** Shared types and validation for detached Fleet jobs. */
import crypto from 'node:crypto';
import path from 'node:path';
import { isIrohAddr, isIrohRelay } from '../protocol/transport.js';
export const SUPERVISOR_PROTOCOL = 3;
/** Protocol versions this build can recognise and coexist with; only 3 accepts new work. */
export const SUPERVISOR_PROTOCOLS = new Set([1, 2, SUPERVISOR_PROTOCOL]);
export const JOB_RECORD_VERSION = 1;
export const JOB_RETENTION_MS = 7 * 24 * 60 * 60 * 1000;
export const HEARTBEAT_STALE_MS = 30_000;
export const RECONCILE_GRACE_MS = 10_000;
export const START_TIMEOUT_MS = 20_000;
export const MAX_ACTIVE_JOBS = 8;
export const DEFAULT_MAX_REPLICAS = 4;
export const DEFAULT_POLL_MS = 1_000;
export const TERMINAL_STATES = new Set([
    'succeeded',
    'failed',
    'cancelled',
    'interrupted',
    'unknown',
]);
/** Serialize a resolved host for the durable job record; the SSH JSON shape never changes. */
export function jobHostOf(host) {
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
export function transportOfJobHost(jobHost) {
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
export const JOB_ID = /^job-[a-f0-9]{16,64}$/;
export const INSTANCE_ID = /^[A-Za-z0-9._-]{1,128}$/;
export function newJobId() {
    return `job-${crypto.randomBytes(12).toString('hex')}`;
}
export function jobKey(workspace, host, jobId) {
    return `${workspace}\0${host}\0${jobId}`;
}
export function isTerminal(state) {
    return TERMINAL_STATES.has(state);
}
function isRecord(value) {
    return !!value && typeof value === 'object' && !Array.isArray(value);
}
function isNonEmptyString(value) {
    return typeof value === 'string' && value.length > 0;
}
function isInteger(value) {
    return typeof value === 'number' && Number.isInteger(value);
}
function isHost(value) {
    if (!isRecord(value))
        return false;
    if (!isNonEmptyString(value.alias) || !isNonEmptyString(value.root))
        return false;
    if (value.transport !== undefined) {
        // An iroh host must not carry the SSH endpoint fields.
        if (value.ssh !== undefined || value.port !== undefined)
            return false;
        const transport = value.transport;
        if (!isRecord(transport) || transport.kind !== 'iroh')
            return false;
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
function isSupervisor(value) {
    if (!isRecord(value))
        return false;
    return isInteger(value.pid)
        && value.pid > 0
        && isNonEmptyString(value.instance)
        && isInteger(value.startedAt)
        && isNonEmptyString(value.version);
}
function isStringArray(value) {
    return Array.isArray(value) && value.length > 0 && value.every((entry) => typeof entry === 'string' && entry.length > 0);
}
function isEnv(value) {
    if (!isRecord(value))
        return false;
    return Object.entries(value).every(([key, entry]) => key.length > 0 && typeof entry === 'string');
}
function isSyncPolicy(value) {
    if (!isRecord(value))
        return false;
    return Array.isArray(value.excludes) && value.excludes.every((entry) => typeof entry === 'string');
}
export function isJobRecord(value) {
    if (!isRecord(value))
        return false;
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
function isWaiting(value) {
    if (!isRecord(value))
        return false;
    return (value.reason === 'replica-capacity' || value.reason === 'pool-exhausted')
        && isInteger(value.since);
}
export function isStartRequest(value) {
    if (!isRecord(value))
        return false;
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
function isAbsolutePath(value) {
    return typeof value === 'string' && value.length > 0 && path.isAbsolute(value);
}
/** SSH keeps today's fields; an iroh request carries only the resolved helper and key paths. */
function isStartTransport(host, value) {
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
export function startTransportOptions(request) {
    return {
        ...(request.agentPath === undefined ? {} : { agentPath: request.agentPath }),
        ...(request.sshEnv === undefined ? {} : { env: request.sshEnv }),
        ...(request.sshPath === undefined ? {} : { sshPath: request.sshPath }),
        ...(request.helperPath === undefined ? {} : { helperPath: request.helperPath }),
        ...(request.keyPath === undefined ? {} : { keyPath: request.keyPath }),
    };
}
function supportedSupervisorProtocol(value) {
    // Protocols 1 and 2 are structurally readable so a live older supervisor can be recognised and
    // left alone (or drained). Only protocol 3 is admitted for new work.
    return typeof value === 'number' && SUPERVISOR_PROTOCOLS.has(value);
}
export function isSupervisorDiscovery(value) {
    if (!isRecord(value))
        return false;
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
export function isSupervisorDrain(value) {
    if (!isRecord(value))
        return false;
    return isNonEmptyString(value.instance) && isInteger(value.requestedAt);
}
export function isSupervisorLock(value) {
    if (!isRecord(value))
        return false;
    return supportedSupervisorProtocol(value.protocol)
        && isNonEmptyString(value.version)
        && isNonEmptyString(value.instance)
        && isInteger(value.pid) && value.pid > 0
        && isInteger(value.startedAt)
        && isInteger(value.bootTime);
}
export function isRuntimePointer(value) {
    if (!isRecord(value))
        return false;
    return value.version === 1
        && isNonEmptyString(value.stateRoot)
        && isInteger(value.servicePid)
        && isInteger(value.updatedAt);
}
export function isServiceHeartbeat(value) {
    if (!isRecord(value))
        return false;
    return isInteger(value.pid) && value.pid > 0 && isInteger(value.updatedAt);
}
//# sourceMappingURL=protocol.js.map