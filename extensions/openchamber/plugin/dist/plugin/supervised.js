/** The plugin half of detached jobs: write requests, read records, notify, cancel. */
import { JobStore } from '../jobs/store.js';
import { readHealthySupervisor, readLiveSupervisor } from '../jobs/health.js';
import { readRuntimePointer, resolveStateRoot } from '../jobs/paths.js';
import { sshPathOverride, stateDirOverride } from '../migrate.js';
import { DEFAULT_POLL_MS, RECONCILE_GRACE_MS, SUPERVISOR_PROTOCOL, isTerminal, jobHostOf, jobKey, newJobId, } from '../jobs/protocol.js';
import { AgentError } from '../protocol/errors.js';
import { requestTransportFields } from './in-process-jobs.js';
import { isStoredJob, markNotified, notificationID, notifyJob, storageKey } from './notify.js';
import { mayAccessSession, sessionAccessCache } from './session-access.js';
function delay(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
}
function messageOf(error) {
    return error instanceof Error ? error.message : String(error);
}
function isMissingSession(error) {
    return /not found|404|unknown session|no such session/i.test(messageOf(error));
}
function disabled() {
    const value = process.env.TUG_SUPERVISOR;
    return value === 'off' || value === '0' || value === 'false';
}
export class SupervisedJobRegistry {
    ctx;
    store;
    now;
    pollMs;
    graceMs;
    startupWaitMs;
    startTimeoutMs;
    watching = new Set();
    unhealthySince = new Map();
    backoffUntil = new Map();
    checkedSessions = new Set();
    drainRequested = new Set();
    timer = null;
    ticking = false;
    stopped = false;
    constructor(ctx, options = {}) {
        this.ctx = ctx;
        this.store = options.store ?? new JobStore(resolveStateRoot());
        this.now = options.now ?? (() => Date.now());
        this.pollMs = options.pollMs ?? DEFAULT_POLL_MS;
        this.graceMs = options.graceMs ?? RECONCILE_GRACE_MS;
        this.startupWaitMs = options.startupWaitMs ?? 6000;
        this.startTimeoutMs = options.startTimeoutMs ?? 20_000;
    }
    /** Wait briefly for a supervisor; the service starts one at OpenChamber startup. */
    async available(waitMs = 0) {
        if (disabled())
            return false;
        const deadline = this.now() + waitMs;
        for (;;) {
            if (this.healthy())
                return true;
            if (this.now() >= deadline)
                return false;
            await delay(100);
        }
    }
    async start(input) {
        if (!input.sessionID)
            throw new AgentError('INVALID_REQUEST', 'a session is required for background jobs');
        const live = this.live();
        if (live !== null && live.protocol !== SUPERVISOR_PROTOCOL) {
            this.requestForeignDrain(live);
            return null;
        }
        if (!(await this.available(this.startupWait())))
            return null;
        const jobId = newJobId();
        const requestedAt = this.now();
        const sshEnv = {};
        if (process.env.SSH_AUTH_SOCK)
            sshEnv.SSH_AUTH_SOCK = process.env.SSH_AUTH_SOCK;
        if (process.env.SSH_AGENT_PID)
            sshEnv.SSH_AGENT_PID = process.env.SSH_AGENT_PID;
        const request = {
            version: 1,
            jobId,
            sessionID: input.sessionID,
            workspace: input.config.name,
            directory: this.ctx.location?.directory ?? input.config.dir,
            ...(input.target === undefined ? {} : { target: input.target }),
            host: jobHostOf(input.host),
            argv: [...input.argv],
            ...(input.cwd === undefined ? {} : { cwd: input.cwd }),
            env: input.env ?? {},
            ...(input.timeoutMs === undefined ? {} : { timeoutMs: input.timeoutMs }),
            ...(input.expectedGeneration === undefined ? {} : { expectedGeneration: input.expectedGeneration }),
            ...(input.expectedManifestDigest === undefined ? {} : { expectedManifestDigest: input.expectedManifestDigest }),
            ...(input.owner === undefined ? {} : { owner: input.owner }),
            ...(input.preferReplica === undefined ? {} : { preferReplica: input.preferReplica }),
            ...(input.maxReplicas === undefined ? {} : { maxReplicas: input.maxReplicas }),
            ...(input.idleMs === undefined ? {} : { idleMs: input.idleMs }),
            ...(input.syncPolicy === undefined ? {} : { syncPolicy: input.syncPolicy }),
            ...(input.pinId === undefined ? {} : { pinId: input.pinId }),
            ...(input.pinExpiresAt === undefined ? {} : { pinExpiresAt: input.pinExpiresAt }),
            ...requestTransportFields(input),
            ...(input.host.transport.kind === 'ssh' && sshPathOverride() ? { sshPath: sshPathOverride() } : {}),
            ...(input.host.transport.kind === 'ssh' && Object.keys(sshEnv).length !== 0 ? { sshEnv } : {}),
            requestedAt,
        };
        try {
            this.store.ensure();
            this.store.createRequest(request);
        }
        catch {
            // A broken spool is a reason to use the runtime-bound path, not to fail the job.
            return null;
        }
        const deadline = this.now() + this.startTimeoutMs;
        for (;;) {
            const record = this.store.readJob(jobId);
            if (record) {
                if (isTerminal(record.state)) {
                    const stored = this.stored(record);
                    // The tool result carries this failure; do not wake the session a second time.
                    await markNotified(this.ctx, stored);
                    return stored;
                }
                // Watch even while queued or starting: the supervisor may finish before the next poll.
                this.watch(jobId);
                if (record.state === 'running')
                    return this.stored(record);
            }
            if (input.startupSignal?.aborted) {
                if (this.store.abortRequest(jobId))
                    throw new AgentError('CANCELLED', 'operation cancelled');
            }
            if (this.now() >= deadline)
                break;
            await delay(100);
        }
        const current = this.store.readJob(jobId);
        if (current) {
            this.watch(jobId);
            return this.stored(current);
        }
        if (this.store.abortRequest(jobId)) {
            // The request never reached a supervisor; the caller can still run it in-process.
            return null;
        }
        // The supervisor claimed the request. Its record write is immediate; wait for it rather
        // than starting a second, runtime-bound job.
        for (let attempt = 0; attempt < 20; attempt += 1) {
            const record = this.store.readJob(jobId);
            if (record) {
                this.watch(jobId);
                return this.stored(record);
            }
            await delay(100);
        }
        throw new AgentError('SUPERVISOR_UNAVAILABLE', 'the detached supervisor claimed the job but wrote no record');
    }
    async status(jobId, sessionID) {
        const record = this.store.readJob(jobId);
        if (!record)
            return null;
        if (!(await mayAccessSession(this.ctx, sessionID, record.sessionID))) {
            throw new AgentError('PERMISSION_DENIED', 'job belongs to another session');
        }
        if (!isTerminal(record.state))
            this.watch(jobId);
        return this.stored(record);
    }
    async list(sessionID) {
        let jobs;
        try {
            jobs = this.store.listJobs();
        }
        catch {
            return [];
        }
        const allowed = sessionAccessCache(this.ctx);
        const visible = [];
        for (const record of jobs) {
            if (await allowed(sessionID, record.sessionID))
                visible.push(this.stored(record));
        }
        return visible.slice(0, 50);
    }
    async cancel(jobId, sessionID) {
        const record = this.store.readJob(jobId);
        if (!record)
            return null;
        if (!(await mayAccessSession(this.ctx, sessionID, record.sessionID))) {
            throw new AgentError('PERMISSION_DENIED', 'job belongs to another session');
        }
        if (isTerminal(record.state))
            return this.stored(record);
        if (!this.present()) {
            const now = this.now();
            const interrupted = {
                ...record,
                state: 'interrupted',
                updatedAt: now,
                endedAt: now,
                error: 'The detached supervisor is not running; the remote job could not be cancelled.',
            };
            try {
                this.store.writeJob(interrupted);
            }
            catch {
                // The in-memory view is still the honest one.
            }
            this.watch(jobId);
            return this.stored(interrupted);
        }
        try {
            this.store.writeCancel(jobId);
        }
        catch (error) {
            throw new AgentError('SUPERVISOR_UNAVAILABLE', `could not write the cancellation request: ${messageOf(error)}`);
        }
        const deadline = this.now() + 3000;
        for (;;) {
            const current = this.store.readJob(jobId);
            if (current && (current.state === 'cancel-requested' || isTerminal(current.state)))
                return this.stored(current);
            if (this.now() >= deadline)
                break;
            await delay(100);
        }
        const current = this.store.readJob(jobId) ?? record;
        return this.stored(isTerminal(current.state) ? current : { ...current, state: 'cancel-requested' });
    }
    async cancelSession(sessionID) {
        let jobs;
        try {
            jobs = this.store.listJobs();
        }
        catch {
            return;
        }
        const healthy = this.present();
        for (const record of jobs) {
            if (record.sessionID !== sessionID || isTerminal(record.state))
                continue;
            if (healthy) {
                try {
                    this.store.writeCancel(record.jobId);
                }
                catch {
                    // Best effort during session deletion.
                }
                continue;
            }
            const now = this.now();
            try {
                this.store.writeJob({
                    ...record,
                    state: 'interrupted',
                    updatedAt: now,
                    endedAt: now,
                    error: 'The session was deleted while its detached supervisor was unavailable.',
                });
            }
            catch {
                // Best effort during session deletion.
            }
        }
    }
    /** Start watching records; terminal, undelivered results are notified immediately. */
    async recover() {
        this.stopped = false;
        try {
            this.store.prune(this.now());
        }
        catch {
            // A missing spool has nothing to reconcile.
        }
        this.ensureTimer();
        await this.tick();
    }
    /** Stop watching. Detached jobs are deliberately not cancelled. */
    cleanup() {
        this.stopped = true;
        this.stopTimer();
        this.watching.clear();
        this.unhealthySince.clear();
        this.backoffUntil.clear();
        this.checkedSessions.clear();
        this.drainRequested.clear();
    }
    requestForeignDrain(record) {
        if (record.protocol === SUPERVISOR_PROTOCOL)
            return;
        if (this.drainRequested.has(record.instance))
            return;
        try {
            this.store.requestDrain(record.instance);
            this.drainRequested.add(record.instance);
            console.warn(`[openchamber-tug] requested protocol-${record.protocol} supervisor ${record.pid} to drain; jobs run in-process until the handover`);
        }
        catch (error) {
            // Do not mark it requested: the next tick retries a failed write.
            console.warn(`[openchamber-tug] could not request supervisor ${record.pid} to drain: ${messageOf(error)}`);
        }
    }
    async tick() {
        if (this.ticking || this.stopped)
            return;
        this.ticking = true;
        try {
            const live = this.live();
            const healthy = live !== null
                && live.protocol === SUPERVISOR_PROTOCOL
                && live.draining !== true;
            let jobs;
            try {
                jobs = this.store.listJobs();
            }
            catch {
                jobs = [];
            }
            const directory = this.ctx.location?.directory;
            const seen = new Set();
            for (const record of jobs) {
                if (directory && record.directory !== directory)
                    continue;
                seen.add(record.jobId);
                if (!isTerminal(record.state) && directory && this.ctx.session?.get && !this.checkedSessions.has(record.sessionID)) {
                    try {
                        await this.ctx.session.get({ sessionID: record.sessionID });
                        this.checkedSessions.add(record.sessionID);
                    }
                    catch (error) {
                        this.checkedSessions.add(record.sessionID);
                        if (isMissingSession(error)) {
                            if (live !== null) {
                                try {
                                    this.store.writeCancel(record.jobId);
                                }
                                catch {
                                    // The grace path below handles an unavailable supervisor.
                                }
                            }
                            else {
                                const now = this.now();
                                try {
                                    this.store.writeJob({
                                        ...record,
                                        state: 'interrupted',
                                        updatedAt: now,
                                        endedAt: now,
                                        error: 'The session was deleted while its detached job was running.',
                                    });
                                }
                                catch {
                                    // The normal grace path reports it as interrupted.
                                }
                            }
                            this.watching.add(record.jobId);
                            continue;
                        }
                    }
                }
                if (isTerminal(record.state)) {
                    this.unhealthySince.delete(record.jobId);
                    const stored = this.stored(record);
                    if (await this.ledgerNotified(stored)) {
                        this.watching.delete(record.jobId);
                        this.backoffUntil.delete(record.jobId);
                        continue;
                    }
                    if (this.now() < (this.backoffUntil.get(record.jobId) ?? 0)) {
                        this.watching.add(record.jobId);
                        continue;
                    }
                    const delivered = await notifyJob(this.ctx, stored, record.state !== 'interrupted');
                    if (delivered) {
                        this.watching.delete(record.jobId);
                        this.backoffUntil.delete(record.jobId);
                    }
                    else {
                        this.watching.add(record.jobId);
                        this.backoffUntil.set(record.jobId, this.now() + 5000);
                    }
                    continue;
                }
                this.watching.add(record.jobId);
                if (healthy || live !== null) {
                    // A live foreign supervisor owns its jobs; never grace-interrupt them. Ask it to drain
                    // so the service can start this build's supervisor after the handover.
                    if (live !== null && live.protocol !== SUPERVISOR_PROTOCOL)
                        this.requestForeignDrain(live);
                    this.unhealthySince.delete(record.jobId);
                    continue;
                }
                const since = this.unhealthySince.get(record.jobId) ?? this.now();
                this.unhealthySince.set(record.jobId, since);
                if (this.now() - since < this.graceMs)
                    continue;
                const now = this.now();
                const interrupted = {
                    ...record,
                    state: 'interrupted',
                    updatedAt: now,
                    endedAt: now,
                    error: 'The detached supervisor is not running; the job cannot continue.',
                };
                try {
                    this.store.writeJob(interrupted);
                }
                catch (error) {
                    console.warn('[openchamber-tug] could not persist interrupted job:', messageOf(error));
                    continue;
                }
                const stored = this.stored(interrupted);
                const delivered = await notifyJob(this.ctx, stored, false);
                this.watching.delete(record.jobId);
                this.unhealthySince.delete(record.jobId);
                if (!delivered) {
                    this.watching.add(record.jobId);
                    this.backoffUntil.set(record.jobId, this.now() + 5000);
                }
            }
            for (const jobId of [...this.watching]) {
                if (!seen.has(jobId))
                    this.watching.delete(jobId);
            }
            for (const jobId of [...this.unhealthySince.keys()]) {
                if (!seen.has(jobId))
                    this.unhealthySince.delete(jobId);
            }
            for (const jobId of [...this.backoffUntil.keys()]) {
                if (!seen.has(jobId))
                    this.backoffUntil.delete(jobId);
            }
        }
        finally {
            this.ticking = false;
            if (this.watching.size === 0 && this.backoffUntil.size === 0)
                this.stopTimer();
        }
    }
    watch(jobId) {
        this.watching.add(jobId);
        this.ensureTimer();
    }
    ensureTimer() {
        if (this.stopped || this.timer)
            return;
        this.timer = setInterval(() => {
            void this.tick();
        }, this.pollMs);
        this.timer.unref?.();
    }
    stopTimer() {
        if (!this.timer)
            return;
        clearInterval(this.timer);
        this.timer = null;
    }
    /** Wait only when a service pointer suggests a supervisor is starting; npm-only users fall through. */
    startupWait() {
        if (stateDirOverride() !== undefined)
            return this.startupWaitMs;
        try {
            if (readRuntimePointer())
                return this.startupWaitMs;
        }
        catch {
            // No pointer: no extension service to wait for.
        }
        return 0;
    }
    present() {
        try {
            return readLiveSupervisor(this.store, this.now()) !== null;
        }
        catch {
            return false;
        }
    }
    live() {
        try {
            return readLiveSupervisor(this.store, this.now());
        }
        catch {
            return null;
        }
    }
    /** A draining supervisor accepts no new jobs, even though it is alive. */
    healthy() {
        try {
            const record = readHealthySupervisor(this.store, this.now());
            return record !== null && record.draining !== true;
        }
        catch {
            return false;
        }
    }
    async ledgerNotified(record) {
        if (!this.ctx.storage)
            return false;
        try {
            const value = await this.ctx.storage.get(storageKey(record.key));
            return isStoredJob(value) && value.notified === true;
        }
        catch {
            return false;
        }
    }
    stored(record) {
        const key = jobKey(record.workspace, record.host.alias, record.jobId);
        return {
            key,
            jobId: record.jobId,
            sessionID: record.sessionID,
            workspace: record.workspace,
            directory: record.directory,
            ...(record.target === undefined ? {} : { target: record.target }),
            host: record.host.alias,
            argv: [...record.argv],
            state: record.state,
            supervised: true,
            ...(record.remoteJobId === undefined ? {} : { remoteJobId: record.remoteJobId }),
            ...(record.replicaId === undefined ? {} : { replicaId: record.replicaId }),
            ...(record.generation === undefined ? {} : { generation: record.generation }),
            ...(record.manifestDigest === undefined ? {} : { manifestDigest: record.manifestDigest }),
            exitCode: record.exitCode ?? null,
            signal: record.signal ?? null,
            notificationID: notificationID(key),
            startedAt: record.startedAt,
            updatedAt: record.updatedAt,
            ...(record.endedAt === undefined ? {} : { endedAt: record.endedAt }),
            stdoutBytes: record.stdoutBytes,
            stderrBytes: record.stderrBytes,
            stdoutTail: record.stdoutTail,
            stderrTail: record.stderrTail,
            ...(record.error === undefined ? {} : { error: record.error }),
            notified: false,
        };
    }
}
//# sourceMappingURL=supervised.js.map