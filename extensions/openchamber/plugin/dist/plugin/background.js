/** Routes background work to the detached supervisor when it is available. */
import { AgentError } from '../protocol/errors.js';
import { connectSsh, unpinManifest } from '../protocol/operations.js';
import { InProcessJobRegistry, connectOptionsOf, } from './in-process-jobs.js';
import { SupervisedJobRegistry } from './supervised.js';
export class BackgroundJobs {
    ctx;
    inProcess;
    supervised;
    connect;
    warn;
    deletion = new AbortController();
    constructor(ctx, agentPath, options = {}) {
        this.ctx = ctx;
        this.inProcess = options.inProcess ?? new InProcessJobRegistry(ctx, agentPath, options.executor);
        this.supervised = options.supervised ?? new SupervisedJobRegistry(ctx, options.supervisedOptions);
        this.connect = options.connect ?? connectSsh;
        this.warn = options.warn ?? ((message) => console.warn(message));
    }
    async start(input) {
        let detached;
        try {
            detached = await this.supervised.start(input);
        }
        catch (error) {
            // The pin belongs to the controller path that will not run now; the caller
            // still sees the original supervisor error.
            await this.releasePin(input);
            throw error;
        }
        if (detached)
            return detached;
        // The runtime-bound path claims immediately, so the preparatory pin is no
        // longer needed; an in-process job never waits in a detached queue.
        await this.releasePin(input);
        return this.inProcess.start(input);
    }
    async releasePin(input) {
        if (input.pinId === undefined)
            return;
        try {
            const client = await this.connect(input.host, connectOptionsOf(input));
            try {
                await unpinManifest(client, { workspaceId: input.config.name, pinId: input.pinId });
            }
            finally {
                client.close();
            }
        }
        catch (error) {
            // Best effort: the pin expires on its own and must not change the job outcome.
            const reason = error instanceof Error ? error.message : String(error);
            this.warn(`[openchamber-fleet] unpin ${input.pinId} failed for ${input.host.alias}: ${reason}`);
        }
    }
    async status(jobId, sessionID) {
        const detached = await this.supervised.status(jobId, sessionID);
        if (detached)
            return detached;
        return this.inProcess.status(jobId, sessionID).catch((error) => {
            if (error instanceof AgentError && error.code === 'OPERATION_UNKNOWN')
                return null;
            throw error;
        });
    }
    async list(sessionID) {
        const [detached, inProcess] = await Promise.all([
            this.supervised.list(sessionID),
            this.inProcess.list(sessionID),
        ]);
        const merged = new Map();
        for (const record of [...inProcess, ...detached])
            merged.set(record.key, record);
        return [...merged.values()].sort((left, right) => right.startedAt - left.startedAt).slice(0, 50);
    }
    async cancel(jobId, sessionID) {
        const detached = await this.supervised.status(jobId, sessionID);
        if (detached?.supervised === true) {
            const cancelled = await this.supervised.cancel(jobId, sessionID);
            if (cancelled)
                return cancelled;
        }
        return this.inProcess.cancel(jobId, sessionID);
    }
    async cancelSession(sessionID) {
        await this.supervised.cancelSession(sessionID);
        await this.inProcess.cancelSession(sessionID);
    }
    async recoverInterrupted() {
        await this.inProcess.recoverInterrupted();
        await this.supervised.recover();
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
    async cleanup() {
        this.deletion.abort();
        await this.inProcess.cleanup();
        this.supervised.cleanup();
    }
}
//# sourceMappingURL=background.js.map