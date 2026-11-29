/** Agent-facing run: synchronize when needed, then execute in one operation. */
import { compileExcludes } from './config.js';
import { AgentError } from './v1/errors.js';
import { execCommand, openWorkspace, openWorkspaceUnmanaged, pinManifest, syncWorkspace, } from './v1/operations.js';
import { acquireClaim, supportsReplicaPool } from './v1/claim.js';
const defaultOperations = {
    sync: syncWorkspace,
    exec: execCommand,
};
function isBusy(error) {
    const code = error?.code;
    return code === 'WORKSPACE_BUSY' || code === 'lease-busy';
}
function sleep(ms, signal) {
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
function summaryOf(mode, result) {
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
function excludesOf(config, extra) {
    return [...new Set([...config.excludes, ...(extra ?? [])])];
}
/**
 * Synchronize before a run. `auto` and `apply` apply changes; `plan` reports whether a run would
 * need a sync and leaves the replica untouched; `never` skips the scan entirely.
 */
export async function syncForRun(client, config, host, options, operations = defaultOperations, claim) {
    const requested = options.sync ?? 'auto';
    if (requested === 'never')
        return { sync: null, required: false };
    const mode = requested === 'plan' ? 'plan' : 'apply';
    const excludes = excludesOf(config, options.excludes);
    const attempts = 3;
    for (let attempt = 0;; attempt += 1) {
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
                ...(options.maxReplicas === undefined ? {} : { maxReplicas: options.maxReplicas }),
                ...(options.idleMs === undefined ? {} : { idleMs: options.idleMs }),
                signal: options.signal,
                onProgress: options.onSyncProgress,
            });
            const sync = summaryOf(mode, result);
            return { sync, required: mode === 'plan' && sync.changes > 0 };
        }
        catch (error) {
            if (claim === undefined && attempt < attempts - 1 && isBusy(error)) {
                await sleep((options.retryDelayMs ?? 500) * 2 ** attempt, options.signal);
                continue;
            }
            throw error;
        }
    }
}
/** A plan or a required apply never continues into an execution path. */
export function syncOnlyState(mode, required) {
    if (required)
        return 'sync-required';
    if (mode === 'plan')
        return 'sync-planned';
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
export function backgroundPinTtlMs(timeoutMs) {
    const effective = timeoutMs === undefined || timeoutMs <= 0 ? DEFAULT_JOB_TIMEOUT_MS : timeoutMs;
    return Math.min(Math.max(MIN_PIN_TTL_MS, effective + 60 * 60 * 1000), MAX_PIN_TTL_MS);
}
/**
 * Prepare a background run under one claim: sync, then pin the committed manifest, then release.
 * The pin closes the window between the preparing claim and the supervisor's own claim. A plan
 * never pins; it cannot start a job.
 */
export async function prepareBackgroundRun(client, config, host, options, operations = defaultOperations) {
    const requested = options.sync ?? 'auto';
    if (requested === 'never')
        return { sync: null, required: false, pin: null };
    if (requested === 'plan' || !supportsReplicaPool(client)) {
        const { sync, required } = await syncForRun(client, config, host, options, operations);
        return { sync, required, pin: null };
    }
    await openWorkspace(client, config.name, host.root, false, options.signal);
    let claim;
    try {
        claim = await acquireClaim(client, {
            workspaceId: config.name,
            root: host.root,
            ...(options.owner === undefined ? {} : { owner: options.owner }),
            ...(options.maxReplicas === undefined ? {} : { maxReplicas: options.maxReplicas }),
            ...(options.idleMs === undefined ? {} : { idleMs: options.idleMs }),
            signal: options.signal,
        });
        const { sync, required } = await syncForRun(client, config, host, options, operations, claim);
        if (sync?.manifestDigest === null || sync?.manifestDigest === undefined) {
            throw new AgentError('INTERNAL', 'background preparation produced no manifest digest to pin');
        }
        const pin = await pinManifest(client, {
            workspaceId: config.name,
            manifestDigest: sync.manifestDigest,
            ttlMs: backgroundPinTtlMs(options.timeoutMs),
            ...(options.signal === undefined ? {} : { signal: options.signal }),
        });
        return { sync, required, pin };
    }
    finally {
        await claim?.release();
    }
}
/**
 * The agent's normal execution path: synchronize the workspace (unless the caller explicitly says
 * no), then run the command. The agent never has to call a separate sync tool for routine work.
 */
export async function runWorkspace(client, config, host, options, operations = defaultOperations) {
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
        if (syncOnly !== null)
            return { state: syncOnly, sync, exec: null };
        await options.beforeExec?.();
        const execOptions = {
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
        for (let attempt = 0;; attempt += 1) {
            try {
                const exec = await operations.exec(client, execOptions);
                return {
                    state: exec.state,
                    sync,
                    exec,
                    ...(exec.replicaId === undefined ? {} : { replicaId: exec.replicaId }),
                };
            }
            catch (error) {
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
    let claim;
    try {
        claim = await acquireClaim(client, {
            workspaceId: config.name,
            root: host.root,
            ...(options.owner === undefined ? {} : { owner: options.owner }),
            ...(options.maxReplicas === undefined ? {} : { maxReplicas: options.maxReplicas }),
            ...(options.idleMs === undefined ? {} : { idleMs: options.idleMs }),
            signal: options.signal,
        });
        let sync = null;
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
    }
    finally {
        await claim?.release();
    }
}
//# sourceMappingURL=run.js.map