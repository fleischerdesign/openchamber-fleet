/** Background Fleet jobs owned by one OpenCode plugin runtime. */
import path from 'node:path';
import { jobKey } from '../jobs/protocol.js';
import { AgentError } from '../protocol/errors.js';
import { connectSsh, startExecCommand } from '../protocol/operations.js';
import { STORAGE_PREFIX, isStoredJob, notificationID, notifyJob, storageKey } from './notify.js';
import { mayAccessSession, sessionAccessCache } from './session-access.js';
const RETENTION_MS = 7 * 24 * 60 * 60 * 1000;
const TERMINAL = new Set(['succeeded', 'failed', 'cancelled', 'unknown', 'interrupted']);
const defaultExecutor = { connect: connectSsh, start: startExecCommand };
function requireAbsolute(value, name) {
    if (value === undefined || value.length === 0 || !path.isAbsolute(value)) {
        throw new AgentError('INVALID_REQUEST', `an iroh background job needs an absolute ${name}`);
    }
    return value;
}
/** Connection options for an in-process job; the supervisor uses the same request fields. */
export function connectOptionsOf(input) {
    if (input.host.transport.kind === 'ssh') {
        if (input.agentPath === undefined || input.agentPath.length === 0) {
            throw new AgentError('INVALID_REQUEST', 'an SSH background job needs an agent path');
        }
        return { agentPath: input.agentPath };
    }
    return {
        helperPath: requireAbsolute(input.helperPath, 'helperPath'),
        keyPath: requireAbsolute(input.keyPath, 'keyPath'),
    };
}
/** The transport fields a StartRequest carries; SSH and iroh never mix. */
export function requestTransportFields(input) {
    if (input.host.transport.kind === 'ssh') {
        if (input.agentPath === undefined || input.agentPath.length === 0) {
            throw new AgentError('INVALID_REQUEST', 'an SSH background job needs an agent path');
        }
        return { agentPath: input.agentPath };
    }
    return {
        helperPath: requireAbsolute(input.helperPath, 'helperPath'),
        keyPath: requireAbsolute(input.keyPath, 'keyPath'),
    };
}
export class InProcessJobRegistry {
    ctx;
    agentPath;
    executor;
    jobs = new Map();
    deletion = new AbortController();
    constructor(ctx, agentPath, executor = defaultExecutor) {
        this.ctx = ctx;
        this.agentPath = agentPath;
        this.executor = executor;
    }
    async recoverInterrupted() {
        if (!this.ctx.storage)
            return;
        const location = this.ctx.location?.directory;
        let after;
        do {
            const page = await this.ctx.storage.scan({ prefix: STORAGE_PREFIX, limit: 1000, after });
            for (const entry of page.entries) {
                if (!isStoredJob(entry.value))
                    continue;
                const record = entry.value;
                if (record.supervised === true)
                    continue;
                if (location && record.directory !== location)
                    continue;
                if (record.startedAt + RETENTION_MS < Date.now()) {
                    await this.ctx.storage.remove(entry.key).catch(() => { });
                    continue;
                }
                if (TERMINAL.has(record.state)) {
                    if (record.notified !== true)
                        await notifyJob(this.ctx, record, true);
                    continue;
                }
                record.state = 'interrupted';
                record.endedAt = Date.now();
                record.notified = false;
                record.error = 'OpenCode restarted or the plugin was unloaded before the job finished.';
                await this.ctx.storage.set(entry.key, record).catch(() => { });
                await notifyJob(this.ctx, record, false);
            }
            after = page.next;
        } while (after);
    }
    watchSessionDeletion() {
        if (!this.ctx.event)
            return;
        void (async () => {
            try {
                for await (const event of this.ctx.event.subscribe({ types: ['session.deleted'], signal: this.deletion.signal })) {
                    const sessionID = event.data?.sessionID;
                    if (typeof sessionID === 'string')
                        await this.cancelSession(sessionID);
                }
            }
            catch {
                // Normal plugin cleanup aborts the subscription.
            }
        })();
    }
    async start(input) {
        if (!input.sessionID)
            throw new AgentError('INVALID_REQUEST', 'a session is required for background jobs');
        const startup = new AbortController();
        const onAbort = () => startup.abort();
        input.startupSignal?.addEventListener('abort', onAbort, { once: true });
        if (input.startupSignal?.aborted)
            startup.abort();
        const client = await this.executor.connect(input.host, connectOptionsOf(input));
        let handle;
        try {
            handle = await this.executor.start(client, {
                workspaceId: input.config.name,
                root: input.host.root,
                argv: input.argv,
                cwd: input.cwd,
                env: input.env,
                timeoutMs: input.timeoutMs,
                ...(input.expectedGeneration === undefined ? {} : { expectedGeneration: input.expectedGeneration }),
                ...(input.expectedManifestDigest === undefined ? {} : { expectedManifestDigest: input.expectedManifestDigest }),
                ...(input.owner === undefined ? {} : { owner: input.owner }),
                ...(input.preferReplica === undefined ? {} : { preferReplica: input.preferReplica }),
                ...(input.maxReplicas === undefined ? {} : { maxReplicas: input.maxReplicas }),
                ...(input.idleMs === undefined ? {} : { idleMs: input.idleMs }),
                ...(input.syncPolicy === undefined ? {} : { syncPolicy: input.syncPolicy }),
                ...(input.target === 'scratch' ? { unmanaged: true } : {}),
                signal: startup.signal,
                onProgress: input.onProgress,
            });
        }
        catch (error) {
            input.startupSignal?.removeEventListener('abort', onAbort);
            client.close();
            throw error;
        }
        input.startupSignal?.removeEventListener('abort', onAbort);
        const key = jobKey(input.config.name, input.host.alias, handle.jobId);
        const record = {
            key,
            jobId: handle.jobId,
            ...(handle.replicaId === undefined ? {} : { replicaId: handle.replicaId }),
            sessionID: input.sessionID,
            workspace: input.config.name,
            directory: this.ctx.location?.directory ?? input.config.dir,
            ...(input.target === undefined ? {} : { target: input.target }),
            host: input.host.alias,
            argv: [...input.argv],
            state: 'running',
            supervised: false,
            notified: false,
            notificationID: notificationID(key),
            startedAt: Date.now(),
            stdoutBytes: 0,
            stderrBytes: 0,
            stdoutTail: '',
            stderrTail: '',
        };
        const active = { record, handle, finished: false };
        this.jobs.set(key, active);
        if (this.ctx.storage) {
            try {
                await this.ctx.storage.set(storageKey(key), record);
            }
            catch (error) {
                active.finished = true;
                this.jobs.delete(key);
                await handle.cancel(2000).catch(() => { });
                handle.close();
                throw error;
            }
        }
        void handle.result.then((result) => this.finish(active, result), (error) => this.fail(active, error));
        return record;
    }
    async status(jobId, sessionID) {
        for (const active of this.jobs.values()) {
            if (active.record.jobId !== jobId)
                continue;
            if (!(await mayAccessSession(this.ctx, sessionID, active.record.sessionID))) {
                throw new AgentError('PERMISSION_DENIED', 'job belongs to another session');
            }
            return active.record;
        }
        if (this.ctx.storage) {
            let after;
            do {
                const page = await this.ctx.storage.scan({ prefix: STORAGE_PREFIX, limit: 1000, after });
                for (const entry of page.entries) {
                    if (!isStoredJob(entry.value) || entry.value.jobId !== jobId)
                        continue;
                    if (!(await mayAccessSession(this.ctx, sessionID, entry.value.sessionID))) {
                        throw new AgentError('PERMISSION_DENIED', 'job belongs to another session');
                    }
                    return entry.value;
                }
                after = page.next;
            } while (after);
        }
        throw new AgentError('OPERATION_UNKNOWN', `unknown job ${jobId}`);
    }
    async list(sessionID) {
        const records = new Map();
        if (this.ctx.storage) {
            let after;
            do {
                const page = await this.ctx.storage.scan({ prefix: STORAGE_PREFIX, limit: 1000, after });
                for (const entry of page.entries) {
                    if (!isStoredJob(entry.value))
                        continue;
                    const record = entry.value;
                    if (record.startedAt + RETENTION_MS < Date.now())
                        continue;
                    records.set(record.key, record);
                }
                after = page.next;
            } while (after);
        }
        for (const active of this.jobs.values())
            records.set(active.record.key, active.record);
        const mayAccess = sessionAccessCache(this.ctx);
        const visible = [];
        for (const record of records.values()) {
            if (await mayAccess(sessionID, record.sessionID))
                visible.push(record);
        }
        return visible.sort((left, right) => right.startedAt - left.startedAt).slice(0, 50);
    }
    async cancel(jobId, sessionID) {
        const record = await this.status(jobId, sessionID);
        if (TERMINAL.has(record.state))
            return record;
        const active = this.jobs.get(record.key);
        if (!active)
            return record;
        record.state = 'cancel-requested';
        await active.handle.cancel(2000);
        if (this.ctx.storage)
            await this.ctx.storage.set(storageKey(record.key), record).catch((error) => {
                console.warn('[openchamber-fleet] cancellation succeeded but job state could not be persisted:', error instanceof Error ? error.message : String(error));
            });
        return record;
    }
    async cancelSession(sessionID) {
        for (const active of this.jobs.values()) {
            if (active.record.sessionID !== sessionID || active.finished || TERMINAL.has(active.record.state))
                continue;
            active.record.state = 'cancel-requested';
            if (this.ctx.storage)
                await this.ctx.storage.set(storageKey(active.record.key), active.record).catch(() => { });
            await active.handle.cancel(2000).catch(() => { });
        }
    }
    async cleanup() {
        this.deletion.abort();
        const active = [...this.jobs.values()];
        this.jobs.clear();
        for (const job of active) {
            if (job.finished || TERMINAL.has(job.record.state)) {
                job.handle.close();
                await this.persist(job.record);
                continue;
            }
            job.finished = true;
            job.record.state = 'interrupted';
            job.record.endedAt = Date.now();
            job.record.error = 'The Fleet plugin stopped before the job finished.';
            job.record.notified = false;
            if (this.ctx.storage)
                await this.ctx.storage.set(storageKey(job.record.key), job.record).catch(() => { });
            await job.handle.cancel(2000).catch(() => { });
            job.handle.close();
            await notifyJob(this.ctx, job.record, false);
        }
    }
    async finish(active, result) {
        if (active.finished)
            return;
        active.finished = true;
        active.record.state = result.state;
        if (result.replicaId !== undefined)
            active.record.replicaId = result.replicaId;
        if (result.generation !== undefined)
            active.record.generation = result.generation;
        if (result.manifestDigest !== undefined)
            active.record.manifestDigest = result.manifestDigest;
        active.record.exitCode = result.exitCode;
        active.record.signal = result.signal;
        active.record.endedAt = result.endedAt ?? Date.now();
        active.record.stdoutBytes = result.stdout.length;
        active.record.stderrBytes = result.stderr.length;
        active.record.stdoutTail = result.stdout.toString('utf8').slice(-4096);
        active.record.stderrTail = result.stderr.toString('utf8').slice(-4096);
        active.record.notified = false;
        active.handle.close();
        if (await this.persist(active.record))
            this.jobs.delete(active.record.key);
        await notifyJob(this.ctx, active.record, true);
    }
    async fail(active, error) {
        if (active.finished)
            return;
        active.finished = true;
        active.record.state = error instanceof AgentError && error.code === 'OPERATION_UNKNOWN' ? 'unknown' : 'failed';
        active.record.endedAt = Date.now();
        active.record.error = error instanceof Error ? error.message : String(error);
        active.record.notified = false;
        active.handle.close();
        if (await this.persist(active.record))
            this.jobs.delete(active.record.key);
        await notifyJob(this.ctx, active.record, true);
    }
    async persist(record) {
        if (!this.ctx.storage)
            return true;
        for (let attempt = 0; attempt < 3; attempt += 1) {
            try {
                await this.ctx.storage.set(storageKey(record.key), record);
                return true;
            }
            catch (error) {
                if (attempt < 2)
                    await new Promise((resolve) => setTimeout(resolve, 100 * 2 ** attempt));
            }
        }
        console.warn('[openchamber-fleet] could not persist terminal job state:', record.jobId);
        return false;
    }
}
//# sourceMappingURL=in-process-jobs.js.map