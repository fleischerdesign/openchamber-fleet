/** High-level operations over a connected agent. */
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { AgentClient } from './client.js';
import { acquireClaim } from './claim.js';
import { AgentError } from './errors.js';
import { compileMatcherAst, parseMatcherAst } from './matcher.js';
import { scanWorkspace, sha256File } from './workspace.js';
import { openTransport, spawnTransport } from './transport.js';
const PAGE = 5000;
const CHANGE_PAGE = 50;
const MAX_ENTRY_BYTES = 700 * 1024;
/** Admin calls measure and delete trees synchronously; keep their request timeout above the default. */
const ADMIN_REQUEST_TIMEOUT_MS = 1_800_000;
const TERMINAL = new Set(['succeeded', 'failed', 'cancelled', 'unknown']);
const DEFAULT_EXEC_WAIT_MS = 24 * 60 * 60 * 1000;
/** Protocol 1.3: one connection, one managed-sync contract, no probe or fallback. */
const REQUIRED_CAPABILITIES = [
    'workspace.sync@1',
    'workspace.replicas@1',
    'workspace.policy@1',
    'workspace.invariant@1',
    'exec@1',
    'artifact@1',
    'transfer@1',
];
export async function connectHost(host, options = {}) {
    return AgentClient.connect(openTransport(host.transport, {
        ...(host.transport.kind === 'ssh' ? { agentPath: options.agentPath ?? 'tug-agent' } : {}),
        ...(options.env === undefined ? {} : { env: options.env }),
        ...(options.sshPath === undefined ? {} : { sshPath: options.sshPath }),
        ...(options.helperPath === undefined ? {} : { helperPath: options.helperPath }),
        ...(options.keyPath === undefined ? {} : { keyPath: options.keyPath }),
    }), { capabilities: [...REQUIRED_CAPABILITIES] });
}
/** The SSH adapter kept as a public alias; the seam itself is `connectHost`. */
export const connectSsh = connectHost;
/** Test/in-process transport: run the agent binary directly. */
export function connectProcess(command, args = ['stdio']) {
    return AgentClient.connect(spawnTransport(command, args), { capabilities: [...REQUIRED_CAPABILITIES] });
}
function requireCapability(client, name) {
    if (client.info.capabilities[name] !== 1) {
        throw new AgentError('UNSUPPORTED_CAPABILITY', `agent does not provide ${name}; update tug-agent`);
    }
}
/** Compile excludes through the agent and return the digest it verifies on every transaction. */
export async function compileMatcherDigest(client, excludes) {
    return (await compileAgentMatcher(client, excludes)).matcherDigest;
}
/** The agent is the only exclude compiler; the controller scans with the AST it returned. */
export async function compileAgentMatcher(client, excludes) {
    const compiled = (await client.request('policy.compile', { excludes }));
    if (typeof compiled.matcherDigest !== 'string' || compiled.matcherDigest.length === 0) {
        throw new AgentError('INVALID_REQUEST', 'policy.compile returned no matcher digest');
    }
    return { ast: parseMatcherAst(compiled.ast), matcherDigest: compiled.matcherDigest };
}
function operationId() {
    return crypto.randomBytes(6).toString('hex');
}
function isManifestDigest(value) {
    return /^sha256:[0-9a-f]{64}$/.test(value);
}
function throwIfAborted(signal) {
    if (signal?.aborted)
        throw new AgentError('CANCELLED', 'operation cancelled');
}
async function report(onProgress, progress) {
    if (!onProgress)
        return;
    try {
        await onProgress(progress);
    }
    catch {
        // Progress reporting is observational and must never change the operation's outcome.
    }
}
/** One request under a phase; a missing sink means no observable change at all. */
async function timed(timings, phase, work) {
    if (timings === undefined)
        return work();
    const started = performance.now();
    try {
        return await work();
    }
    finally {
        timings.add(phase, performance.now() - started);
    }
}
function delay(ms, signal) {
    return new Promise((resolve, reject) => {
        if (signal?.aborted) {
            reject(new AgentError('CANCELLED', 'operation cancelled'));
            return;
        }
        const timer = setTimeout(() => {
            signal?.removeEventListener('abort', onAbort);
            resolve();
        }, ms);
        const onAbort = () => {
            clearTimeout(timer);
            reject(new AgentError('CANCELLED', 'operation cancelled'));
        };
        signal?.addEventListener('abort', onAbort, { once: true });
    });
}
/** A scratch root below this many free bytes is refused before a transfer or job. */
export const MIN_SCRATCH_FREE_BYTES = 1024 ** 3;
const SCRATCH_FREE_WARN_RATIO = 0.05;
export async function openWorkspace(client, workspaceId, root, adopt = false, signal, expected) {
    throwIfAborted(signal);
    const result = (await client.request('workspace.open', {
        workspaceId,
        root,
        adopt,
        ...(expected?.root === undefined ? {} : { expectedRoot: expected.root }),
        ...(expected?.manifestDigest === undefined ? {} : { expectedManifestDigest: expected.manifestDigest }),
        ...(expected?.state === undefined ? {} : { expectedState: expected.state }),
    }));
    throwIfAborted(signal);
    return result;
}
/** Open a snapshot for reading. Never creates a root, state directory or manifest. */
export async function openWorkspaceReadOnly(client, workspaceId, root, signal) {
    throwIfAborted(signal);
    const result = (await client.request('workspace.open', { workspaceId, root, readOnly: true }));
    throwIfAborted(signal);
    return result;
}
/** Register a root as unmanaged scratch; the agent creates no state directory or manifest. */
export async function openWorkspaceUnmanaged(client, workspaceId, root, signal, idleMs, spaceOptions = {}) {
    throwIfAborted(signal);
    const result = (await client.request('workspace.open', {
        workspaceId,
        root,
        unmanaged: true,
        ...(idleMs === undefined ? {} : { idleMs }),
    }));
    throwIfAborted(signal);
    checkScratchSpace(result.space, spaceOptions);
    return result;
}
/**
 * Refuse an obviously full node before a job starts. The agent reports free/total from `statvfs`;
 * a host that omits the field is not refused here (the write itself still fails honestly).
 */
export function checkScratchSpace(space, options = {}) {
    if (space === undefined)
        return;
    if (options.refuseLowSpace !== false && space.freeBytes < MIN_SCRATCH_FREE_BYTES) {
        const free = (space.freeBytes / 1024 ** 3).toFixed(2);
        throw new AgentError('DISK_FULL', `the scratch root has ${free} GiB free; at least 1 GiB is required`);
    }
    if (space.totalBytes > 0 && space.freeBytes / space.totalBytes < SCRATCH_FREE_WARN_RATIO) {
        process.stderr.write(`tug: warning: the scratch root is ${(100 * space.freeBytes / space.totalBytes).toFixed(1)}% free\n`);
    }
}
export async function listWorkspaces(client, options = {}) {
    return (await client.request('workspace.list', {
        ...(options.includeRetained === undefined ? {} : { includeRetained: options.includeRetained }),
        ...(options.sizes === true ? { sizes: true } : {}),
    }));
}
export async function removeWorkspace(client, workspaceId, root, dryRun = true, expectUnknown = false) {
    return (await client.request('workspace.remove', {
        workspaceId,
        ...(root === undefined ? {} : { root }),
        dryRun,
        ...(expectUnknown ? { expectUnknown: true } : {}),
    }, ADMIN_REQUEST_TIMEOUT_MS));
}
export async function evictReplica(client, workspaceId, root, replicaId, dryRun = true) {
    return (await client.request('replica.evict', {
        workspaceId,
        root,
        replicaId,
        dryRun,
    }, ADMIN_REQUEST_TIMEOUT_MS));
}
export async function probeWorkspace(client, workspaceId, root, signal) {
    throwIfAborted(signal);
    requireCapability(client, 'workspace.probe');
    const result = (await client.request('workspace.probe', { workspaceId, root }));
    throwIfAborted(signal);
    return result;
}
export async function status(client, workspaceId, root, signal) {
    const probe = await probeWorkspace(client, workspaceId, root, signal);
    if (probe.state === 'READY' || probe.state === 'RECOVERY') {
        return {
            generation: probe.generation,
            manifestDigest: probe.manifestDigest,
            recovery: probe.recovery,
            state: probe.state,
        };
    }
    return { generation: 0, manifestDigest: '', recovery: false, state: probe.state };
}
/**
 * Canonical ownership digest: SHA-256 over `action\0type\0path\n`, sorted by path bytes.
 * It is the value a grant binds and the agent recomputes before applying.
 */
export function ownershipDigest(entries) {
    const sorted = [...entries].sort((left, right) => Buffer.compare(Buffer.from(left.path), Buffer.from(right.path)));
    const hash = crypto.createHash('sha256');
    for (const entry of sorted) {
        hash.update(entry.action);
        hash.update('\0');
        hash.update(entry.type);
        hash.update('\0');
        hash.update(entry.path);
        hash.update('\n');
    }
    return `sha256:${hash.digest('hex')}`;
}
/** Order-insensitive exclude comparison; duplicates never make two sets different. */
function sameExcludes(left, right) {
    const a = new Set(left);
    const b = new Set(right);
    if (a.size !== b.size)
        return false;
    for (const value of a) {
        if (!b.has(value))
            return false;
    }
    return true;
}
/**
 * Bind an apply to the desired state, not to a base replica. The desired manifest digest covers
 * source content and policy, so the same approval is valid on any replica that can reach it.
 */
export function syncPlanToken(input) {
    const value = JSON.stringify({
        workspaceId: input.workspaceId,
        hostIdentity: input.hostIdentity ?? '',
        root: input.root,
        excludes: [...new Set(input.excludes)].sort(),
        matcherDigest: input.matcherDigest ?? '',
        foreignDigest: input.foreignDigest ?? '',
        desiredManifestDigest: input.desiredManifestDigest,
    });
    return `tug-plan-v2:${crypto.createHash('sha256').update(value).digest('hex')}`;
}
async function fetchPlanPages(client, txnId, kind, signal, claimParams = {}) {
    const items = [];
    let offset = 0;
    for (;;) {
        throwIfAborted(signal);
        const page = (await client.request('sync.planPage', {
            txnId,
            kind,
            offset,
            limit: kind === 'changes' ? CHANGE_PAGE : PAGE,
            ...claimParams,
        }));
        items.push(...page.items);
        if (!page.more)
            break;
        offset += page.items.length;
    }
    return items;
}
async function fetchPreviewPages(client, txnId, kind, signal) {
    const items = [];
    let offset = 0;
    for (;;) {
        throwIfAborted(signal);
        const page = (await client.request('sync.previewPage', {
            txnId,
            kind,
            offset,
            limit: kind === 'changes' ? CHANGE_PAGE : PAGE,
        }));
        items.push(...page.items);
        if (offset + page.items.length >= page.total)
            break;
        offset += page.items.length;
    }
    return items;
}
function entryBatches(entries) {
    const batches = [];
    let current = [];
    let bytes = 0;
    for (const entry of entries) {
        const size = Buffer.byteLength(JSON.stringify(entry)) + 2;
        if (current.length > 0 && bytes + size > MAX_ENTRY_BYTES) {
            batches.push({ entries: current, bytes });
            current = [];
            bytes = 0;
        }
        current.push(entry);
        bytes += size;
    }
    if (current.length > 0)
        batches.push({ entries: current, bytes });
    return batches;
}
function claimTransactionParams(claim) {
    return { claimId: claim.id };
}
function claimTokenParams(claim) {
    return { claimId: claim.id };
}
function byLastUsed(left, right) {
    return right.lastUsedAt - left.lastUsedAt;
}
async function previewReplicaId(client, options, desiredManifestDigest) {
    try {
        // `replica.list` is scoped to an opened workspace. A read-only open loads the
        // snapshot without provisioning, so a plan can see affinity replicas.
        try {
            await openWorkspaceReadOnly(client, options.workspaceId, options.root, options.signal);
        }
        catch (error) {
            if (error instanceof AgentError && error.code === 'CANCELLED')
                throw error;
            // An absent/unmanaged/corrupt workspace may still be previewable as replica 0.
        }
        const pool = await poolStatus(client, options.workspaceId, options.root, options.signal);
        if (!pool)
            return 0;
        const free = pool.replicas.filter((replica) => replica.state === 'FREE').sort(byLastUsed);
        if (options.owner !== undefined) {
            const affinity = free.find((replica) => replica.lastOwner === options.owner);
            if (affinity)
                return affinity.replicaId;
        }
        const matching = free.find((replica) => replica.manifestDigest === desiredManifestDigest);
        if (matching)
            return matching.replicaId;
        if (free.length > 0 && free[0] !== undefined)
            return free[0].replicaId;
        return 0;
    }
    catch {
        // An absent/unopened workspace has no replica list; replica 0 is still a valid
        // read-only preview target (the agent treats an absent replica as empty).
        return 0;
    }
}
/**
 * Synchronize a source tree to a replica.
 *
 * The agent is the only exclude compiler: `policy.compile` returns the AST the controller scans
 * with (`src/protocol/matcher.ts`) and the digest the agent verifies on every transaction.
 */
export async function syncWorkspace(client, options) {
    if (options.mode === 'plan' && options.grantOwnership === true) {
        throw new AgentError('INVALID_REQUEST', 'grantOwnership is only valid with mode=apply');
    }
    if (options.acceptRoot !== undefined
        && (options.mode !== 'apply' || options.planToken !== undefined)) {
        throw new AgentError('INVALID_REQUEST', 're-accept the root first, then plan and apply; acceptRoot cannot be combined with a plan or planToken');
    }
    if (options.acceptRoot !== undefined
        && options.preferReplica !== undefined
        && options.preferReplica !== options.acceptRoot.replicaId) {
        throw new AgentError('INVALID_REQUEST', 'acceptRoot and preferReplica name different replicas');
    }
    if (options.unmanaged === true) {
        throw new AgentError('INVALID_REQUEST', 'scratch has no source tree; sync requires a managed workspace');
    }
    throwIfAborted(options.signal);
    // One walk per run: a caller that prepared a scan for this exact source and policy hands it in,
    // so the sync does not compile and hash the whole tree a second time.
    const prepared = options.scan !== undefined
        && options.scan.source === options.source
        && sameExcludes(options.scan.excludes, options.excludes)
        ? options.scan
        : undefined;
    await report(options.onProgress, { phase: 'scanning' });
    let matcherDigest;
    let scanned;
    let scanStats;
    if (prepared !== undefined) {
        matcherDigest = prepared.matcherDigest;
        scanned = prepared.scanned;
    }
    else {
        const agentMatcher = await compileAgentMatcher(client, options.excludes);
        matcherDigest = agentMatcher.matcherDigest;
        const scanOptions = {
            ...(options.scanCache === undefined ? {} : { cache: options.scanCache }),
            ...(options.scanVerify === true ? { verify: true } : {}),
        };
        scanned = await scanWorkspace(options.source, compileMatcherAst(agentMatcher.ast), options.timings, options.scanCache === undefined && options.scanVerify !== true ? undefined : scanOptions);
        scanStats = scanned.stats;
    }
    throwIfAborted(options.signal);
    await report(options.onProgress, { phase: 'scanning', entries: scanned.entries.length });
    const blobs = new Map();
    for (const entry of scanned.entries) {
        if (entry.type === 'file' && entry.digest) {
            blobs.set(entry.digest, { file: path.join(options.source, entry.path), size: entry.size });
        }
    }
    const policy = { excludes: options.excludes };
    const desiredManifestDigest = scanned.digest;
    const tokenInput = (foreignDigest) => ({
        workspaceId: options.workspaceId,
        ...(options.hostIdentity === undefined ? {} : { hostIdentity: options.hostIdentity }),
        root: options.root,
        excludes: options.excludes,
        matcherDigest,
        ...(foreignDigest === undefined ? {} : { foreignDigest }),
        desiredManifestDigest,
    });
    const basePlanToken = syncPlanToken(tokenInput(undefined));
    // A plan is a read-only preview of the affinity replica. It may inspect an
    // absent replica, never creates state or a journal, and cannot be turned into
    // an apply by a background caller. An adopt preview scans an unmanaged root
    // read-only so the plan shows M0 minus M_new.
    const preview = async () => {
        requireCapability(client, 'workspace.preview');
        const replicaId = await previewReplicaId(client, options, desiredManifestDigest);
        let txnId;
        try {
            const begin = (await timed(options.timings, 'syncBegin', () => client.request('sync.previewBegin', {
                workspaceId: options.workspaceId,
                root: options.root,
                policy,
                matcherDigest,
                ...(replicaId === undefined ? {} : { replicaId }),
                ...(options.adopt === true ? { adopt: true } : {}),
            })));
            txnId = begin.txnId;
            const txn = begin.txnId;
            const batches = entryBatches(scanned.entries);
            for (const [index, batch] of batches.entries()) {
                throwIfAborted(options.signal);
                await timed(options.timings, 'entriesUpload', () => client.request('sync.previewEntries', {
                    txnId: txn,
                    entries: batch.entries,
                    more: index + 1 < batches.length,
                }));
            }
            const plan = (await timed(options.timings, 'plan', () => client.request('sync.previewPlan', { txnId: txn })));
            const changes = (await timed(options.timings, 'plan', () => fetchPreviewPages(client, txn, 'changes', options.signal)));
            const needed = (await timed(options.timings, 'plan', () => fetchPreviewPages(client, txn, 'needed', options.signal)));
            const foreign = (await timed(options.timings, 'plan', () => fetchPreviewPages(client, txn, 'foreign', options.signal)));
            return {
                planDigest: plan.planDigest,
                changes,
                needed,
                foreign,
                ...(plan.foreignDigest === undefined ? {} : { foreignDigest: plan.foreignDigest }),
                ownershipRequired: plan.ownershipRequired === true,
                ...(plan.metrics === undefined ? {} : { metrics: plan.metrics }),
                replicaId: begin.replicaId ?? replicaId ?? 0,
            };
        }
        finally {
            if (txnId) {
                try {
                    await client.request('sync.previewEnd', { txnId });
                }
                catch { /* connection gone */ }
            }
        }
    };
    if (options.mode === 'plan') {
        const result = await preview();
        const planToken = syncPlanToken(tokenInput(result.foreignDigest));
        await report(options.onProgress, {
            phase: 'done',
            changes: result.changes.length,
            digest: result.planDigest,
        });
        return {
            planDigest: result.planDigest,
            planToken,
            changes: result.changes,
            needed: result.needed,
            foreign: result.foreign,
            ...(result.foreignDigest === undefined ? {} : { foreignDigest: result.foreignDigest }),
            ownershipRequired: result.ownershipRequired,
            ...(result.metrics === undefined ? {} : { metrics: result.metrics }),
            ...(result.replicaId === undefined ? {} : { replicaId: result.replicaId }),
            source: scanned.source,
            ...(scanStats === undefined ? {} : { scanStats }),
        };
    }
    // A stale approval is rejected before any workspace.open or claim can provision
    // or adopt anything. An invariant plan token also binds the foreign ownership
    // set, which needs a read-only preview to learn.
    let approvedToken = basePlanToken;
    let approvedForeignDigest;
    if (options.planToken !== undefined) {
        const previewed = await preview();
        approvedForeignDigest = previewed.foreignDigest;
        approvedToken = syncPlanToken(tokenInput(approvedForeignDigest));
        if (options.planToken !== approvedToken) {
            throw new AgentError('PLAN_STALE', 'the local source or policy changed since it was approved; plan again');
        }
    }
    let claim = options.claim;
    let ownClaim = false;
    if (claim === undefined) {
        await report(options.onProgress, { phase: 'opening' });
        await openWorkspace(client, options.workspaceId, options.root, options.adopt === true, options.signal);
        throwIfAborted(options.signal);
        claim = await acquireClaim(client, {
            workspaceId: options.workspaceId,
            root: options.root,
            ...(options.owner === undefined ? {} : { owner: options.owner }),
            ...(options.acceptRoot === undefined
                ? options.preferReplica === undefined
                    ? {}
                    : { prefer: options.preferReplica }
                : { prefer: options.acceptRoot.replicaId }),
            ...(options.acceptRoot === undefined ? {} : { acceptRoot: options.acceptRoot }),
            operationId: operationId(),
            desiredManifestDigest,
            ...(options.maxReplicas === undefined ? {} : { maxReplicas: options.maxReplicas }),
            ...(options.idleMs === undefined ? {} : { idleMs: options.idleMs }),
            matcherDigest,
            excludes: options.excludes,
            signal: options.signal,
        });
        ownClaim = true;
    }
    const activeClaim = claim;
    let txnId;
    let beginPromise;
    const abort = async () => {
        if (beginPromise !== undefined && txnId === undefined) {
            try {
                const begun = await beginPromise;
                txnId ??= begun.txnId;
            }
            catch {
                // The agent may have accepted begin before the response was lost.
            }
        }
        if (txnId) {
            try {
                await client.request('sync.abort', { txnId, ...claimTokenParams(activeClaim) });
            }
            catch {
                // applying, committed or connection gone
            }
            txnId = undefined;
        }
        if (ownClaim) {
            await activeClaim.release();
        }
    };
    const onAbort = () => {
        void abort().finally(() => {
            if (ownClaim)
                client.close();
        });
    };
    options.signal?.addEventListener('abort', onAbort, { once: true });
    try {
        throwIfAborted(options.signal);
        const begin = await timed(options.timings, 'syncBegin', async () => {
            const promise = client.request('sync.begin', {
                workspaceId: options.workspaceId,
                claimId: activeClaim.id,
                baseGeneration: activeClaim.generation,
                policy: { excludes: options.excludes },
                matcherDigest,
                desiredManifestDigest,
            });
            beginPromise = promise;
            const value = await promise;
            beginPromise = undefined;
            return value;
        });
        const mode = begin.mode ?? 'entries';
        if (mode === 'noop') {
            const generation = begin.generation ?? activeClaim.generation;
            const manifestDigest = begin.manifestDigest ?? activeClaim.manifestDigest;
            activeClaim.markSynced(generation, manifestDigest);
            return {
                planDigest: '',
                planToken: options.planToken ?? approvedToken,
                changes: [],
                needed: [],
                foreign: [],
                ownershipRequired: false,
                generation,
                manifestDigest,
                replicaId: activeClaim.replicaId,
                mode: 'noop',
                source: scanned.source,
                ...(scanStats === undefined ? {} : { scanStats }),
            };
        }
        if (begin.txnId === undefined) {
            throw new AgentError('INTERNAL', 'sync.begin returned no transaction id');
        }
        txnId = begin.txnId;
        const txn = begin.txnId;
        throwIfAborted(options.signal);
        if (mode !== 'known') {
            let sent = 0;
            const batches = entryBatches(scanned.entries);
            for (const [index, batch] of batches.entries()) {
                throwIfAborted(options.signal);
                await timed(options.timings, 'entriesUpload', () => client.request('sync.entries', {
                    txnId: txn,
                    entries: batch.entries,
                    more: index + 1 < batches.length,
                    ...claimTransactionParams(activeClaim),
                }));
                sent += batch.entries.length;
                await report(options.onProgress, { phase: 'planning', entries: sent });
            }
        }
        const plan = (await timed(options.timings, 'plan', () => client.request('sync.plan', {
            txnId: txn,
            ...claimTransactionParams(activeClaim),
        })));
        const transactionClaim = claimTransactionParams(activeClaim);
        const changes = (await timed(options.timings, 'plan', () => fetchPlanPages(client, txn, 'changes', options.signal, transactionClaim)));
        const needed = (await timed(options.timings, 'plan', () => fetchPlanPages(client, txn, 'needed', options.signal, transactionClaim)));
        const foreign = (await timed(options.timings, 'plan', () => fetchPlanPages(client, txn, 'foreign', options.signal, transactionClaim)));
        const planToken = syncPlanToken(tokenInput(plan.foreignDigest));
        if (options.planToken !== undefined) {
            // The preview and the claimed replica may differ. A changed foreign set invalidates the
            // approval before any blob is uploaded.
            if (plan.foreignDigest !== approvedForeignDigest || planToken !== options.planToken) {
                throw new AgentError('PLAN_STALE', 'the ownership set changed since it was approved; plan again');
            }
        }
        await report(options.onProgress, {
            phase: 'planning',
            changes: changes.length,
            needed: needed.length,
            digest: plan.planDigest,
        });
        let uploaded = 0;
        for (const digest of needed) {
            throwIfAborted(options.signal);
            const blob = blobs.get(digest);
            if (!blob)
                throw new AgentError('BLOB_MISSING', `no local file for ${digest}`);
            const put = (await timed(options.timings, 'entriesUpload', () => client.request('blob.put', {
                txnId: txn,
                digest,
                size: blob.size,
                ...claimTransactionParams(activeClaim),
            })));
            const bytes = await fs.promises.readFile(blob.file);
            if (`sha256:${crypto.createHash('sha256').update(bytes).digest('hex')}` !== digest) {
                throw new AgentError('BLOB_CORRUPT', `local file ${blob.file} changed during upload`);
            }
            await timed(options.timings, 'entriesUpload', () => client.upload(put.streamId, bytes));
            uploaded += bytes.length;
            await report(options.onProgress, {
                phase: 'uploading',
                bytes: uploaded,
                needed: needed.length,
                digest,
            });
        }
        await report(options.onProgress, { phase: 'committing', digest: plan.planDigest });
        const grant = options.grantOwnership === true && plan.foreignDigest !== undefined
            ? { matcherDigest, foreignDigest: plan.foreignDigest }
            : undefined;
        const committed = (await timed(options.timings, 'commit', () => client.request('sync.commit', {
            txnId: txn,
            ...claimTokenParams(activeClaim),
            planDigest: plan.planDigest,
            ...(grant === undefined ? {} : { ownership: grant }),
        }, 1_800_000)));
        txnId = undefined;
        activeClaim.markSynced(committed.generation, committed.manifestDigest);
        await report(options.onProgress, {
            phase: 'done',
            changes: changes.length,
            bytes: uploaded,
            digest: committed.manifestDigest,
        });
        return {
            planDigest: plan.planDigest,
            planToken,
            changes,
            needed,
            foreign,
            ...(plan.foreignDigest === undefined ? {} : { foreignDigest: plan.foreignDigest }),
            ownershipRequired: plan.ownershipRequired === true,
            ...(plan.metrics === undefined ? {} : { metrics: plan.metrics }),
            ...(committed.sweepSkipped === undefined ? {} : { sweepSkipped: committed.sweepSkipped }),
            generation: committed.generation,
            manifestDigest: committed.manifestDigest,
            replicaId: activeClaim.replicaId,
            mode: mode === 'known' ? 'known' : 'entries',
            source: scanned.source,
            ...(scanStats === undefined ? {} : { scanStats }),
        };
    }
    finally {
        options.signal?.removeEventListener('abort', onAbort);
        if (txnId) {
            try {
                await client.request('sync.abort', { txnId, ...claimTokenParams(activeClaim) });
            }
            catch {
                // committed or already aborted
            }
        }
        if (ownClaim) {
            await activeClaim.release();
        }
    }
}
/**
 * Materialize a claim's desired manifest from the agent's store without a source tree.
 * This is the same plan/commit engine used by sync, not a second apply path.
 */
export async function ensureReplica(client, claim, desiredManifestDigest, policy) {
    let txnId;
    try {
        const begin = (await client.request('sync.begin', {
            claimId: claim.id,
            baseGeneration: claim.generation,
            desiredManifestDigest,
            policy,
            verifyOnly: true,
            matcherDigest: claim.matcherDigest,
        }));
        const mode = begin.mode ?? 'entries';
        if (mode === 'noop') {
            const generation = begin.generation ?? claim.generation;
            const manifestDigest = begin.manifestDigest ?? claim.manifestDigest;
            claim.markSynced(generation, manifestDigest);
            return { generation, manifestDigest };
        }
        if (begin.txnId === undefined) {
            throw new AgentError('INTERNAL', 'sync.begin returned no transaction id');
        }
        txnId = begin.txnId;
        if (mode === 'entries') {
            throw new AgentError('SYNC_REQUIRED', `replica ${claim.replicaId} cannot materialize ${desiredManifestDigest} without a source; run a full sync once so the manifest is published`, false, { replicaId: claim.replicaId, desiredManifestDigest });
        }
        const plan = (await client.request('sync.plan', {
            txnId,
            claimId: claim.id,
        }));
        const committed = (await client.request('sync.commit', {
            txnId,
            claimId: claim.id,
            planDigest: plan.planDigest,
        }, 1_800_000));
        txnId = undefined;
        claim.markSynced(committed.generation, committed.manifestDigest);
        return { generation: committed.generation, manifestDigest: committed.manifestDigest };
    }
    finally {
        if (txnId !== undefined) {
            try {
                await client.request('sync.abort', { txnId, claimId: claim.id });
            }
            catch { /* applying or committed */ }
        }
    }
}
/** Read the replica pool. */
export async function poolStatus(client, workspaceId, root, signal) {
    throwIfAborted(signal);
    const result = (await client.request('replica.list', {
        workspaceId,
        ...(root === undefined ? {} : { root }),
    }));
    throwIfAborted(signal);
    return result;
}
export async function storeGc(client, options) {
    throwIfAborted(options.signal);
    const result = (await client.request('store.gc', {
        workspaceId: options.workspaceId,
        ...(options.dryRun === undefined ? {} : { dryRun: options.dryRun }),
        ...(options.minAgeMs === undefined ? {} : { minAgeMs: options.minAgeMs }),
    }));
    throwIfAborted(options.signal);
    return result;
}
export async function pinManifest(client, options) {
    throwIfAborted(options.signal);
    const result = (await client.request('store.pin', {
        workspaceId: options.workspaceId,
        manifestDigest: options.manifestDigest,
        ...(options.ttlMs === undefined ? {} : { ttlMs: options.ttlMs }),
    }));
    throwIfAborted(options.signal);
    return result;
}
export async function unpinManifest(client, options) {
    throwIfAborted(options.signal);
    const result = (await client.request('store.unpin', {
        workspaceId: options.workspaceId,
        pinId: options.pinId,
    }));
    throwIfAborted(options.signal);
    return result.released === true;
}
/** Read the pool's human-blocked replicas. A pool read is advisory here and never fails recovery. */
async function blockedReplicas(client, workspaceId, root, signal) {
    try {
        const pool = await poolStatus(client, workspaceId, root, signal);
        return (pool?.replicas ?? [])
            .filter((replica) => replica.recovery !== undefined)
            .map((replica) => ({
            replicaId: replica.replicaId,
            root: replica.root,
            code: replica.recovery?.code ?? 'RECOVERY_REQUIRED',
            message: replica.recovery?.message ?? 'the replica needs recovery',
            ...(replica.recovery?.data === undefined ? {} : { data: replica.recovery.data }),
        }));
    }
    catch {
        // An older agent or an absent workspace has no pool to report; the replica-0 status stands.
        return [];
    }
}
export async function inspectRecovery(client, workspaceId, root, signal) {
    // The agent reads the journal for this root directly; a read must never
    // provision a missing state directory.
    const result = (await client.request('sync.inspect', { workspaceId, root }));
    const blocked = await blockedReplicas(client, workspaceId, root, signal);
    throwIfAborted(signal);
    return {
        ...result,
        state: result.state === 'READY' && blocked.length > 0 ? 'RECOVERY' : result.state,
        blocked,
    };
}
export async function recoverWorkspace(client, workspaceId, root, mode = 'recover', signal, acceptRoot) {
    const inspected = await inspectRecovery(client, workspaceId, root, signal);
    if (inspected.state === 'READY')
        return inspected;
    if (!inspected.txnId) {
        if (acceptRoot !== undefined) {
            throw new AgentError('INVALID_REQUEST', `replica 0 has no journal to recover; re-accept the root with tug sync --apply --accept-root 0:${acceptRoot}`);
        }
        // A derived replica can be blocked while replica 0 has no orphan journal. There is nothing
        // for `tug recover` to resume, but the workspace is not READY and the cause is reported.
        if ((inspected.blocked?.length ?? 0) > 0)
            return inspected;
        throw new AgentError('OPERATION_UNKNOWN', 'recovery state has no transaction id');
    }
    throwIfAborted(signal);
    await openWorkspace(client, workspaceId, root, false, signal);
    const operation = operationId();
    const leaseInfo = (await client.request('workspace.lease', {
        workspaceId,
        operationId: operation,
        ttlMs: 600_000,
        recovery: true,
        txnId: inspected.txnId,
        ...(acceptRoot === undefined ? {} : { acceptRoot: { consentDigest: acceptRoot } }),
    }));
    const lease = leaseInfo.leaseId;
    try {
        if (mode === 'abort') {
            await client.request('sync.abort', { txnId: inspected.txnId, leaseId: lease });
            const after = await inspectRecovery(client, workspaceId, root, signal);
            return { ...after, recovered: true };
        }
        const resumed = (await client.request('sync.recover', { txnId: inspected.txnId, leaseId: lease }, 1_800_000));
        throwIfAborted(signal);
        const after = await inspectRecovery(client, workspaceId, root, signal);
        return {
            ...after,
            recovered: true,
            generation: resumed.generation,
            manifestDigest: resumed.manifestDigest,
        };
    }
    finally {
        try {
            await client.request('workspace.release', { leaseId: lease });
        }
        catch { /* connection gone */ }
    }
}
function appendTail(current, chunk) {
    return (current + chunk.toString('utf8')).slice(-4096);
}
export async function startExecCommand(client, options) {
    throwIfAborted(options.signal);
    await report(options.onProgress, {
        phase: 'starting', stdoutBytes: 0, stderrBytes: 0, stdoutTail: '', stderrTail: '',
    });
    const suppliedClaim = options.claim !== undefined;
    let claim = options.claim;
    let ownClaim = false;
    let unmanaged = false;
    let materialized;
    try {
        if (claim === undefined) {
            if (options.unmanaged === true) {
                await openWorkspaceUnmanaged(client, options.workspaceId, options.root, options.signal);
                unmanaged = true;
            }
            else {
                if (options.syncPolicy === undefined) {
                    throw new AgentError('INVALID_REQUEST', 'a managed exec without a supplied claim needs the project sync policy; use runWorkspace with sync "never"');
                }
                await openWorkspace(client, options.workspaceId, options.root, false, options.signal);
                // Every claim carries one compiled matcher and excludes only.
                const excludes = options.syncPolicy.excludes;
                const matcherDigest = await compileMatcherDigest(client, excludes);
                claim = await acquireClaim(client, {
                    workspaceId: options.workspaceId,
                    root: options.root,
                    ...(options.owner === undefined ? {} : { owner: options.owner }),
                    ...(options.preferReplica === undefined ? {} : { prefer: options.preferReplica }),
                    ...(options.expectedManifestDigest === undefined ? {} : { desiredManifestDigest: options.expectedManifestDigest }),
                    ...(options.maxReplicas === undefined ? {} : { maxReplicas: options.maxReplicas }),
                    ...(options.idleMs === undefined ? {} : { idleMs: options.idleMs }),
                    matcherDigest,
                    excludes,
                    // Without a prepared manifest a new derived replica would be an empty tree, never the
                    // caller's workspace. Only a prepared expected manifest may create one.
                    createDerived: options.createDerived ?? options.expectedManifestDigest !== undefined,
                    operationId: operationId(),
                    signal: options.signal,
                });
                ownClaim = true;
            }
        }
        const activeClaim = claim;
        const desiredDigest = options.expectedManifestDigest ?? activeClaim?.manifestDigest ?? '';
        const mustMaterialize = activeClaim !== undefined
            && (options.syncPolicy !== undefined
                // A supplied policy applies on every materialization, even when this is the same
                // replica and the digests already match. An empty manifest cannot be sent to
                // sync.begin; a never-synced workspace must still execute on its empty root.
                ? isManifestDigest(desiredDigest)
                : (!activeClaim.synced
                    && options.expectedManifestDigest !== undefined
                    && options.expectedManifestDigest !== activeClaim.manifestDigest));
        if (mustMaterialize) {
            if (options.syncPolicy === undefined) {
                throw new AgentError('INTERNAL', 'a supplied-claim exec cannot materialize without the project sync policy; pass the preparing sync policy');
            }
            materialized = await ensureReplica(client, activeClaim, desiredDigest, options.syncPolicy);
        }
        if (options.assertOwnership !== undefined && !options.assertOwnership()) {
            throw new AgentError('CANCELLED', 'the owner lost its lock before the remote start');
        }
        throwIfAborted(options.signal);
        const startParams = {
            workspaceId: options.workspaceId,
            argv: options.argv,
            cwd: options.cwd,
            env: options.env ?? {},
            timeoutMs: options.timeoutMs,
        };
        if (activeClaim !== undefined) {
            startParams.claimId = activeClaim.id;
            const expectedManifest = materialized?.manifestDigest ?? options.expectedManifestDigest ?? activeClaim.manifestDigest;
            if (expectedManifest !== '')
                startParams.expectedManifestDigest = expectedManifest;
            // A self-owned claim may have materialized a different replica; the claim's
            // generation is the one exec.start must compare against.
            startParams.expectedGeneration = suppliedClaim
                ? materialized?.generation ?? options.expectedGeneration ?? activeClaim.generation
                : materialized?.generation ?? activeClaim.generation;
        }
        else if (!unmanaged && options.expectedGeneration !== undefined) {
            startParams.expectedGeneration = options.expectedGeneration;
        }
        const start = (await timed(options.timings, 'execStartRtt', () => client.request('exec.start', startParams)));
        if (options.signal?.aborted) {
            try {
                await client.request('exec.cancel', { jobId: start.jobId, graceMs: 2000 });
            }
            catch { /* connection gone */ }
            if (ownClaim && activeClaim !== undefined)
                await activeClaim.release();
            throw new AgentError('CANCELLED', 'operation cancelled');
        }
        const commandStartedAt = performance.now();
        let stdoutBytes = 0;
        let stderrBytes = 0;
        let stdoutTail = '';
        let stderrTail = '';
        let lastProgress = 0;
        const progress = (phase, state) => {
            const now = Date.now();
            if (phase !== 'done' && now - lastProgress < 200)
                return;
            lastProgress = now;
            void report(options.onProgress, {
                phase,
                jobId: start.jobId,
                state,
                stdoutBytes,
                stderrBytes,
                stdoutTail,
                stderrTail,
            });
        };
        const waitMs = options.timeoutMs ?? DEFAULT_EXEC_WAIT_MS;
        const stdout = client.collect(start.stdoutStream, {
            initialCredit: 8 * 1024 * 1024,
            timeoutMs: waitMs + 30_000,
            onData: (chunk) => {
                stdoutBytes += chunk.length;
                stdoutTail = appendTail(stdoutTail, chunk);
                progress('streaming');
            },
        });
        const stderr = client.collect(start.stderrStream, {
            initialCredit: 8 * 1024 * 1024,
            timeoutMs: waitMs + 30_000,
            onData: (chunk) => {
                stderrBytes += chunk.length;
                stderrTail = appendTail(stderrTail, chunk);
                progress('streaming');
            },
        });
        const onAbort = () => {
            void client.request('exec.cancel', { jobId: start.jobId, graceMs: 2000 }).catch(() => { });
        };
        options.signal?.addEventListener('abort', onAbort, { once: true });
        const result = (async () => {
            try {
                const [out, err] = await Promise.all([stdout, stderr]);
                let record = (await client.request('exec.status', { jobId: start.jobId }));
                const deadline = Date.now() + waitMs + 60_000;
                while (!TERMINAL.has(record.state) && Date.now() < deadline) {
                    progress('waiting', record.state);
                    await delay(100, options.signal);
                    record = (await client.request('exec.status', { jobId: start.jobId }));
                }
                if (!TERMINAL.has(record.state)) {
                    throw new AgentError('OPERATION_UNKNOWN', `job ${start.jobId} did not reach a terminal state`, true);
                }
                progress('done', record.state);
                return {
                    jobId: start.jobId,
                    state: record.state,
                    exitCode: record.exitCode,
                    signal: record.signal,
                    stdout: out,
                    stderr: err,
                    startedAt: record.startedAt,
                    endedAt: record.endedAt,
                    ...(activeClaim === undefined ? {} : { replicaId: activeClaim.replicaId }),
                    ...(activeClaim === undefined ? {} : { generation: activeClaim.generation }),
                    ...(activeClaim === undefined || activeClaim.manifestDigest === ''
                        ? {}
                        : { manifestDigest: activeClaim.manifestDigest }),
                };
            }
            catch (error) {
                try {
                    await client.request('exec.cancel', { jobId: start.jobId, graceMs: 2000 }, 5000);
                }
                catch { /* connection gone or job already terminal */ }
                throw error;
            }
            finally {
                options.timings?.add('command', performance.now() - commandStartedAt);
                options.signal?.removeEventListener('abort', onAbort);
                if (ownClaim && activeClaim !== undefined)
                    await activeClaim.release();
            }
        })();
        void result.catch(() => { });
        return {
            jobId: start.jobId,
            ...(activeClaim === undefined ? {} : { replicaId: activeClaim.replicaId }),
            repaired: start.repaired ?? 0,
            ...(start.sweepSkipped === undefined ? {} : { sweepSkipped: start.sweepSkipped }),
            result,
            async cancel(graceMs = 2000) {
                await client.request('exec.cancel', { jobId: start.jobId, graceMs });
            },
            close() {
                client.close();
            },
        };
    }
    catch (error) {
        if (ownClaim)
            await claim?.release();
        if (error instanceof AgentError && error.code === 'OWNERSHIP_REQUIRED')
            throw execOwnershipError(error);
        throw error;
    }
}
/** A run without synchronization cannot grant ownership, so its refusal must not invite one. */
function execOwnershipError(error) {
    const count = typeof error.details.count === 'number' ? error.details.count : 'Some';
    const replica = error.details.replicaId ?? '?';
    return new AgentError('OWNERSHIP_REQUIRED', `${count} path(s) in replica ${replica} are not managed by Tug, and a run without synchronization `
        + `(tug_run sync=never or a background job start) never grants ownership. `
        + `Run tug_run with sync=auto (CLI: tug run) to review them in a plan. Do not delete them by hand `
        + `and do not switch to target="scratch" to work around this.`, false, { ...error.details, grantable: false, operation: 'exec' });
}
export async function execCommand(client, options) {
    const handle = await startExecCommand(client, options);
    const result = await handle.result;
    throwIfAborted(options.signal);
    return result;
}
/**
 * Reject symlinks in every existing component of a local path and return the
 * path the I/O will actually open. This is deliberately stricter than
 * realpath: a symlink may never redirect a transfer outside the approved path.
 */
function assertNoSymlinkComponents(absolute) {
    const parsed = path.parse(absolute);
    const relative = absolute.slice(parsed.root.length);
    let current = parsed.root;
    for (const component of relative.split(path.sep)) {
        if (component === '')
            continue;
        current = path.join(current, component);
        let metadata;
        try {
            metadata = fs.lstatSync(current);
        }
        catch (error) {
            if (error.code === 'ENOENT')
                return;
            throw error;
        }
        if (metadata.isSymbolicLink()) {
            throw new AgentError('PATH_UNSAFE', `${absolute} contains a symlink at ${current}`);
        }
        if (current !== absolute && !metadata.isDirectory()) {
            throw new AgentError('PATH_UNSAFE', `${absolute} has a non-directory parent at ${current}`);
        }
    }
}
/** Canonical local source for an upload; the returned path is the one opened. */
export function canonicalTransferSource(file) {
    const absolute = path.resolve(file);
    assertNoSymlinkComponents(absolute);
    const metadata = fs.lstatSync(absolute);
    if (!metadata.isFile()) {
        throw new AgentError('PATH_UNSAFE', `local file ${absolute} must be a regular file`);
    }
    return absolute;
}
/** Identity of the exact source object that was approved and will be opened. */
export function transferSourceIdentity(file) {
    const source = canonicalTransferSource(file);
    const metadata = fs.lstatSync(source);
    return { path: source, dev: metadata.dev, ino: metadata.ino };
}
/** Identity of the destination parent that was approved. */
export function transferTargetIdentity(file) {
    const target = canonicalTransferTarget(file, false);
    try {
        const metadata = fs.lstatSync(path.dirname(target));
        return { path: target, dev: metadata.dev, ino: metadata.ino };
    }
    catch {
        return { path: target, dev: null, ino: null };
    }
}
/** Resolve a local write target without following any symlink component. */
export function canonicalTransferTarget(file, createParent = true) {
    const absolute = path.resolve(file);
    assertNoSymlinkComponents(absolute);
    let metadata;
    try {
        metadata = fs.lstatSync(absolute);
    }
    catch (error) {
        if (error.code !== 'ENOENT')
            throw error;
    }
    if (metadata?.isSymbolicLink()) {
        throw new AgentError('PATH_UNSAFE', `destination ${absolute} is a symlink`);
    }
    if (metadata && !metadata.isFile()) {
        throw new AgentError('PATH_UNSAFE', `destination ${absolute} is not a regular file`);
    }
    if (createParent)
        fs.mkdirSync(path.dirname(absolute), { recursive: true });
    // Re-check after mkdir: a concurrently introduced symlink must not slip in.
    assertNoSymlinkComponents(path.dirname(absolute));
    return absolute;
}
async function sha256Fd(fd) {
    const hash = crypto.createHash('sha256');
    const buffer = Buffer.allocUnsafe(1024 * 1024);
    let position = 0;
    for (;;) {
        const bytesRead = fs.readSync(fd, buffer, 0, buffer.length, position);
        if (bytesRead === 0)
            break;
        hash.update(buffer.subarray(0, bytesRead));
        position += bytesRead;
    }
    return `sha256:${hash.digest('hex')}`;
}
export async function uploadFile(client, options) {
    throwIfAborted(options.signal);
    requireCapability(client, 'transfer');
    let source;
    try {
        source = canonicalTransferSource(options.source);
    }
    catch (error) {
        if (error instanceof AgentError)
            throw error;
        throw new AgentError('NOT_FOUND', `local file ${options.source} does not exist`);
    }
    const noFollow = fs.constants.O_NOFOLLOW ?? 0;
    const fd = fs.openSync(source, fs.constants.O_RDONLY | noFollow);
    try {
        const metadata = fs.fstatSync(fd);
        if (!metadata.isFile()) {
            throw new AgentError('PATH_UNSAFE', `local file ${source} must be a regular file`);
        }
        if (options.expectedDev !== undefined && options.expectedDev !== metadata.dev) {
            throw new AgentError('PATH_UNSAFE', `local file ${source} changed after permission check (device)`);
        }
        if (options.expectedIno !== undefined && options.expectedIno !== metadata.ino) {
            throw new AgentError('PATH_UNSAFE', `local file ${source} changed after permission check (inode)`);
        }
        const digest = await sha256Fd(fd);
        throwIfAborted(options.signal);
        await report(options.onProgress, { phase: 'opening', bytes: 0 });
        // An upload is a write: scratch has no sync lifecycle and no managed state.
        if (options.unmanaged === true) {
            await openWorkspaceUnmanaged(client, options.workspaceId, options.root, options.signal);
        }
        else {
            await openWorkspace(client, options.workspaceId, options.root, false, options.signal);
        }
        const put = (await client.request('transfer.put', {
            workspaceId: options.workspaceId,
            path: options.path,
            size: metadata.size,
            digest,
            overwrite: options.overwrite === true,
        }));
        await report(options.onProgress, { phase: 'uploading', bytes: 0, digest });
        await client.uploadFd(put.streamId, fd, options.signal);
        const after = fs.fstatSync(fd);
        if (after.size !== metadata.size || after.mtimeMs !== metadata.mtimeMs) {
            throw new AgentError('BLOB_CORRUPT', `local file ${source} changed during upload`);
        }
        await report(options.onProgress, { phase: 'done', bytes: metadata.size, digest });
        return { bytes: metadata.size, digest, file: options.path };
    }
    finally {
        fs.closeSync(fd);
    }
}
/**
 * Resolve which replica a read addresses. An explicit id wins. Without one, a pool agent reads
 * only when exactly one replica exists; more than one is `REPLICA_REQUIRED` with the list. An old
 * agent has only replica 0.
 */
export async function resolveReadReplica(client, workspaceId, root, replicaId, signal) {
    if (replicaId !== undefined && (!Number.isInteger(replicaId) || replicaId < 0)) {
        throw new AgentError('INVALID_REQUEST', `replicaId must be a non-negative integer, got ${String(replicaId)}`);
    }
    // An explicit id still needs the workspace registered on this connection; open read-only is
    // non-provisioning and does not gate on replica 0 being READY.
    const probe = await probeWorkspace(client, workspaceId, root, signal);
    if (probe.state === 'ABSENT' || probe.state === 'UNMANAGED') {
        throw new AgentError('WORKSPACE_ABSENT', 'the source workspace does not exist on this host yet', false, {
            state: probe.state,
        });
    }
    await openWorkspaceReadOnly(client, workspaceId, root, signal);
    if (replicaId !== undefined)
        return replicaId;
    const pool = await poolStatus(client, workspaceId, root, signal);
    if (pool === null || pool.replicas.length === 1)
        return pool?.replicas[0]?.replicaId ?? 0;
    const summaries = pool.replicas.map((replica) => ({
        replicaId: replica.replicaId,
        state: replica.state,
        lastUsedAt: replica.lastUsedAt,
        manifestDigest: replica.manifestDigest,
    }));
    throw new AgentError('REPLICA_REQUIRED', `workspace ${workspaceId} has ${pool.replicas.length} replicas; pass a replica id (${summaries
        .map((replica) => replica.replicaId)
        .join(', ')})`, false, { replicas: summaries });
}
export async function downloadFile(client, options) {
    throwIfAborted(options.signal);
    requireCapability(client, 'transfer');
    const target = canonicalTransferTarget(options.dest, false);
    if (options.expectedTarget !== undefined && target !== options.expectedTarget) {
        throw new AgentError('PATH_UNSAFE', `download target changed after permission check: expected ${options.expectedTarget}, got ${target}`);
    }
    const parentPath = path.dirname(target);
    let parentIdentity;
    try {
        parentIdentity = fs.lstatSync(parentPath);
    }
    catch {
        throw new AgentError('INVALID_REQUEST', `destination parent ${parentPath} does not exist`);
    }
    if (!parentIdentity.isDirectory() || parentIdentity.isSymbolicLink()) {
        throw new AgentError('PATH_UNSAFE', `destination parent ${parentPath} is not a real directory`);
    }
    if (fs.existsSync(target) && options.overwrite !== true) {
        throw new AgentError('DEST_EXISTS', `${target} exists; pass overwrite`);
    }
    const unmanaged = options.unmanaged === true;
    let replicaId;
    if (!unmanaged) {
        // Never gate a pool read on replica 0 being READY: a stale c0 may sit beside a healthy c1.
        replicaId = await resolveReadReplica(client, options.workspaceId, options.root, options.replicaId, options.signal);
    }
    if (options.expectedParentDev !== undefined
        && (parentIdentity.dev !== options.expectedParentDev || parentIdentity.ino !== options.expectedParentIno)) {
        throw new AgentError('PATH_UNSAFE', `download parent changed after permission check: ${parentPath}`);
    }
    if (unmanaged) {
        // A full node must still be able to deliver results; keep the warning, skip the refusal.
        await openWorkspaceUnmanaged(client, options.workspaceId, options.root, options.signal, undefined, {
            refuseLowSpace: false,
        });
    }
    const parent = path.dirname(target);
    const temporary = path.join(parent, `.tug-download-${process.pid}-${crypto.randomBytes(8).toString('hex')}`);
    await report(options.onProgress, { phase: 'opening', bytes: 0 });
    const opened = (await client.request('transfer.get', {
        workspaceId: options.workspaceId,
        path: options.path,
        ...(replicaId === undefined ? {} : { replicaId }),
    }));
    throwIfAborted(options.signal);
    await report(options.onProgress, { phase: 'downloading', bytes: 0, digest: opened.digest });
    const currentParent = fs.lstatSync(parent);
    if (currentParent.dev !== parentIdentity.dev || currentParent.ino !== parentIdentity.ino) {
        throw new AgentError('PATH_UNSAFE', `download parent changed before writing: ${parent}`);
    }
    try {
        await client.collectToFile(opened.streamId, temporary, {
            initialCredit: 8 * 1024 * 1024,
            timeoutMs: 1_800_000,
            ...(options.signal === undefined ? {} : { signal: options.signal }),
        });
        throwIfAborted(options.signal);
        const digest = await sha256File(temporary);
        const size = fs.statSync(temporary).size;
        if (size !== opened.size || digest !== opened.digest) {
            throw new AgentError('BLOB_CORRUPT', `download verification failed for ${options.path}`);
        }
        await report(options.onProgress, { phase: 'writing', bytes: size, digest });
        // The approved path and its parent may not change while the bytes are in flight.
        if (options.expectedParentDev !== undefined) {
            const parent = fs.lstatSync(path.dirname(target));
            if (parent.dev !== options.expectedParentDev || parent.ino !== options.expectedParentIno) {
                throw new AgentError('PATH_UNSAFE', `download parent changed while writing: ${path.dirname(target)}`);
            }
        }
        const finalTarget = canonicalTransferTarget(target, false);
        if (finalTarget !== target) {
            throw new AgentError('PATH_UNSAFE', `download target changed while writing: expected ${target}, got ${finalTarget}`);
        }
        if (options.overwrite === true) {
            fs.renameSync(temporary, target);
        }
        else {
            try {
                fs.linkSync(temporary, target);
            }
            catch (error) {
                if (error.code === 'EEXIST') {
                    throw new AgentError('DEST_EXISTS', `${target} exists; pass overwrite`);
                }
                throw error;
            }
            fs.unlinkSync(temporary);
        }
        await report(options.onProgress, { phase: 'done', bytes: size, digest });
        return { bytes: size, digest, file: target, ...(replicaId === undefined ? {} : { replicaId }) };
    }
    finally {
        try {
            fs.rmSync(temporary, { force: true });
        }
        catch { /* already published */ }
    }
}
export function artifactTarget(dest, artifact) {
    return path.resolve(dest, path.basename(artifact));
}
/** Resolve existing symlinks and reject dangling links before a local artifact write. */
export function canonicalArtifactTarget(dest, artifact) {
    const target = artifactTarget(dest, artifact);
    let current = target;
    const missing = [];
    for (;;) {
        try {
            fs.lstatSync(current);
            break;
        }
        catch (error) {
            if (error.code !== 'ENOENT')
                throw error;
            const parent = path.dirname(current);
            if (parent === current)
                throw new AgentError('PATH_UNSAFE', `cannot resolve ${target}`);
            missing.unshift(path.basename(current));
            current = parent;
        }
    }
    let real;
    try {
        real = fs.realpathSync(current);
    }
    catch {
        throw new AgentError('PATH_UNSAFE', `artifact target contains a dangling symlink: ${current}`);
    }
    return path.join(real, ...missing);
}
export async function fetchArtifact(client, options) {
    throwIfAborted(options.signal);
    const target = canonicalTransferTarget(path.join(options.dest, path.basename(options.artifact)), false);
    let parent;
    try {
        parent = fs.lstatSync(path.dirname(target));
    }
    catch {
        throw new AgentError('INVALID_REQUEST', `artifact destination parent ${path.dirname(target)} does not exist`);
    }
    if (!parent.isDirectory() || parent.isSymbolicLink()) {
        throw new AgentError('PATH_UNSAFE', `artifact destination parent ${path.dirname(target)} is not a real directory`);
    }
    if (options.expectedTarget !== undefined && target !== options.expectedTarget) {
        throw new AgentError('PATH_UNSAFE', `artifact target changed after permission check: expected ${options.expectedTarget}, got ${target}`);
    }
    const result = await downloadFile(client, {
        workspaceId: options.workspaceId,
        root: options.root,
        path: options.artifact,
        dest: target,
        expectedTarget: target,
        overwrite: options.overwrite === true,
        ...(options.replicaId === undefined ? {} : { replicaId: options.replicaId }),
        ...(options.unmanaged === undefined ? {} : { unmanaged: options.unmanaged }),
        ...(options.signal === undefined ? {} : { signal: options.signal }),
        ...(options.onProgress === undefined
            ? {}
            : {
                onProgress: (progress) => {
                    const phase = progress.phase === 'downloading' || progress.phase === 'uploading'
                        ? 'streaming'
                        : progress.phase;
                    return options.onProgress?.({
                        phase,
                        bytes: progress.bytes,
                        ...(progress.digest === undefined ? {} : { digest: progress.digest }),
                    });
                },
            }),
    });
    return {
        file: result.file,
        bytes: result.bytes,
        digest: result.digest,
        ...(result.replicaId === undefined ? {} : { replicaId: result.replicaId }),
    };
}
export async function localDigest(file) {
    return sha256File(file);
}
//# sourceMappingURL=operations.js.map