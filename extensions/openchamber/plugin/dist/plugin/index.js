/** Official OpenCode V2 plugin surface over tug.agent.v1. */
import { createHash } from 'node:crypto';
import path from 'node:path';
import { hostAllows, createProjectFromRegistry, loadHostsOnlyConfig, loadSessionConfig, workspaceLabel } from '../config.js';
import { parseDurationMs } from '../duration.js';
import { agentPathOverride, migrateControllerState } from '../migrate.js';
import { TugError, friendlyErrorMessage } from '../errors.js';
import { hostViews, selectHost } from '../hosts.js';
import { assertRelativePath } from '../paths.js';
import { commandLabelOf, exitLabelOf, stateLabelOf } from '../labels.js';
import { prepareBackgroundRun, runWorkspace, syncOnlyState } from '../run.js';
import { scratchConfig } from '../scratch.js';
import { poolSummary, replicaState } from '../status.js';
import { AgentError } from '../protocol/errors.js';
import { transferSourceIdentity, transferTargetIdentity, compileMatcherDigest, connectHost, downloadFile, openWorkspaceReadOnly, execCommand, recoverWorkspace, poolStatus, status, storeGc, syncWorkspace, uploadFile, } from '../protocol/operations.js';
import { endpointFields, endpointIdentity, connectionOptionsFor } from '../protocol/transport.js';
import { BackgroundJobs } from './background.js';
const string = { type: 'string' };
const boolean = { type: 'boolean' };
const stringArray = { type: 'array', items: string };
const target = { type: 'string', enum: ['workspace', 'scratch'] };
function schema(properties, required = []) {
    return { type: 'object', properties, required, additionalProperties: false };
}
function output(properties, required = []) {
    return schema(properties, required);
}
function jsonResult(value, metadata) {
    return { content: JSON.stringify(value), output: value, metadata };
}
function truncated(value, max = 64 * 1024) {
    return value.length <= max ? value : `${value.slice(0, max)}\n…[truncated]`;
}
function shellQuote(value) {
    if (/^[A-Za-z0-9_@%+=:,./-]+$/.test(value))
        return value;
    return `'${value.replaceAll("'", `'"'"'`)}'`;
}
function commandText(argv) {
    return argv.map(shellQuote).join(' ');
}
function agentPath() {
    return agentPathOverride() ?? 'tug-agent';
}
async function sessionDirectoryOf(ctx, context) {
    const sessionID = context?.sessionID;
    // Without a session there is nothing to resolve: CLI runs and direct tests carry no session.
    if (!sessionID)
        return ctx.location?.directory ?? process.cwd();
    if (!ctx.session) {
        throw new AgentError('SESSION_UNRESOLVED', `cannot resolve the workspace of session ${sessionID}: the plugin context has no session API`);
    }
    let info;
    try {
        info = await ctx.session.get({ sessionID });
    }
    catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        throw new AgentError('SESSION_UNRESOLVED', `cannot resolve the workspace of session ${sessionID}: ${message}`);
    }
    const directory = info?.location?.directory;
    if (typeof directory !== 'string' || !directory.startsWith('/')) {
        throw new AgentError('SESSION_UNRESOLVED', `cannot resolve the workspace of session ${sessionID}: the session has no absolute directory`);
    }
    return directory;
}
function configErrorOf(error) {
    if (error instanceof TugError) {
        return new AgentError(error.code === 'config-missing' ? 'CONFIG_MISSING' : 'CONFIG_INVALID', [
            error.message,
            error.details?.hint,
        ].filter(Boolean).join(' '));
    }
    return error;
}
async function workspaceOf(ctx, context) {
    const directory = await sessionDirectoryOf(ctx, context);
    try {
        return loadSessionConfig(directory).config;
    }
    catch (error) {
        throw configErrorOf(error);
    }
}
/** `tug_hosts` remains useful in a projectless chat without a default workspace. */
async function hostsWorkspaceOf(ctx, context) {
    const directory = await sessionDirectoryOf(ctx, context);
    try {
        return loadSessionConfig(directory).config;
    }
    catch (error) {
        if (error instanceof TugError && error.code === 'config-missing') {
            try {
                return loadHostsOnlyConfig(directory);
            }
            catch {
                // Fall through to the original missing-project message.
            }
        }
        throw configErrorOf(error);
    }
}
function targetOf(input) {
    if (input.target === 'scratch')
        return 'scratch';
    if (input.target === 'workspace')
        return 'workspace';
    return undefined;
}
/** Resolve the explicit target; absent target means the session's project. */
async function workspaceOfTarget(ctx, context, target) {
    if (target === 'scratch') {
        const directory = await sessionDirectoryOf(ctx, context);
        try {
            return scratchConfig({
                seed: context?.sessionID ?? directory,
                directory,
            });
        }
        catch (error) {
            throw configErrorOf(error);
        }
    }
    try {
        return await workspaceOf(ctx, context);
    }
    catch (error) {
        if (error instanceof AgentError && error.code === 'CONFIG_MISSING' && target === undefined) {
            throw new AgentError('TARGET_REQUIRED', 'This chat has no project workspace. Run `tug init` or call `tug_init` in the project, pass target="scratch" for remote-only execution, or open a project / set a default workspace.');
        }
        throw error;
    }
}
function hostOf(config, input, operation) {
    const alias = input.host;
    if (typeof alias !== 'string' || alias.length === 0)
        throw new AgentError('INVALID_REQUEST', 'host is required');
    const host = config.hosts[alias];
    if (!host) {
        throw new AgentError('INVALID_REQUEST', `unknown host ${JSON.stringify(alias)}; known: ${Object.keys(config.hosts).join(', ')}`);
    }
    if (operation !== undefined && !hostAllows(host, operation)) {
        throw new AgentError('HOST_NOT_ALLOWED', `host ${JSON.stringify(alias)} is not allowed for ${operation}`);
    }
    return host;
}
function hostPolicy(host) {
    return { maxReplicas: host.maxReplicas, idleMs: host.replicaIdleHours * 3_600_000 };
}
function sessionIDOf(context) {
    if (!context?.sessionID)
        throw new AgentError('INVALID_REQUEST', 'this operation requires an OpenCode session');
    return context.sessionID;
}
/** Stable affinity key for a tool invocation. */
function ownerOf(context) {
    return `session:${sessionIDOf(context)}`;
}
async function assertPermission(ctx, context, action, resources, metadata, save) {
    if (!ctx.permission)
        return;
    const input = {
        sessionID: sessionIDOf(context),
        agent: context?.agent,
        source: { type: 'tool', messageID: context?.messageID, id: context?.id },
        action,
        resources,
        metadata,
    };
    // The permission schema validates a present save field as an array; an
    // explicit undefined is rejected by the runtime.
    if (save !== undefined)
        input.save = save;
    await ctx.permission.assert(input);
}
function progressReporter(context) {
    let last = 0;
    return async (update) => {
        const now = Date.now();
        if (now - last < 200 && update.phase !== 'done')
            return;
        last = now;
        await context?.progress?.(update);
    };
}
async function withClient(host, context, run, options = {}) {
    const client = await connectHost(host, connectionOptionsFor(host.transport, agentPath()));
    if (context?.signal?.aborted) {
        client.close();
        throw new AgentError('CANCELLED', 'operation cancelled');
    }
    const onAbort = () => client.close();
    if (options.closeOnAbort !== false)
        context?.signal?.addEventListener('abort', onAbort, { once: true });
    try {
        return await run(client);
    }
    catch (error) {
        if (error instanceof AgentError) {
            throw new AgentError(error.code, friendlyErrorMessage(error), error.retryable, error.details);
        }
        throw error;
    }
    finally {
        context?.signal?.removeEventListener('abort', onAbort);
        client.close();
    }
}
function syncOutput(config, host, mode, result) {
    const items = result.changes.slice(0, 200);
    return {
        workspace: workspaceLabel(config),
        workspaceId: config.name,
        workspaceSource: config.source ?? 'file',
        host: host.alias,
        mode,
        modeLabel: mode === 'apply' ? 'Applied' : 'Planned',
        planDigest: result.planDigest,
        planToken: result.planToken ?? null,
        generation: result.generation ?? null,
        manifestDigest: result.manifestDigest ?? null,
        changes: result.changes.length,
        changesTruncated: result.changes.length > items.length,
        needed: result.needed.length,
        foreign: result.foreign.length,
        foreignDigest: result.foreignDigest ?? null,
        ownershipRequired: result.ownershipRequired,
        foreignItems: result.foreign.slice(0, 200),
        sweepSkipped: result.sweepSkipped ?? [],
        source: result.source,
        items,
    };
}
function validateExec(config, host, input) {
    if (!Array.isArray(input.argv) || input.argv.length === 0) {
        throw new AgentError('INVALID_REQUEST', 'argv must contain at least one command');
    }
    const argv = input.argv.map(String);
    const timeoutMs = typeof input.timeoutSeconds === 'number' && Number.isFinite(input.timeoutSeconds)
        ? input.timeoutSeconds * 1000
        : undefined;
    const inputEnv = input.env && typeof input.env === 'object'
        ? Object.fromEntries(Object.entries(input.env).map(([key, value]) => [key, String(value)]))
        : {};
    const unsafeEnv = Object.keys(inputEnv).filter((key) => /^(PATH|LD_.*|DYLD_.*|NODE_OPTIONS|PYTHONPATH|BASH_ENV|ENV|GIT_SSH_COMMAND|GIT_ASKPASS|SSH_ASKPASS|NODE_EXTRA_CA_CERTS|SSL_CERT_FILE|PERL5OPT|RUBYOPT|PYTHONSTARTUP)$/.test(key));
    if (unsafeEnv.length > 0) {
        throw new AgentError('INVALID_REQUEST', `execution-sensitive environment variables must be declared in the project config: ${unsafeEnv.join(', ')}`);
    }
    const env = { ...config.env, ...inputEnv };
    let cwd;
    if (typeof input.cwd === 'string') {
        try {
            cwd = assertRelativePath(input.cwd);
        }
        catch (error) {
            throw new AgentError('INVALID_REQUEST', friendlyErrorMessage(error));
        }
    }
    const command = commandText(argv);
    const envDigest = createHash('sha256').update(JSON.stringify(Object.entries(env).sort(([left], [right]) => left.localeCompare(right)))).digest('hex');
    const descriptor = JSON.stringify({
        workspace: workspaceLabel(config),
        host: host.alias,
        cwd: cwd ?? '.',
        envKeys: Object.keys(env).sort(),
        envDigest,
        argv,
    });
    return {
        argv,
        ...(cwd === undefined ? {} : { cwd }),
        env,
        ...(timeoutMs === undefined ? {} : { timeoutMs }),
        command,
        descriptor,
        metadata: {
            workspace: workspaceLabel(config),
            host: host.alias,
            argv,
            cwd: cwd ?? '.',
            envKeys: Object.keys(env).sort(),
        },
    };
}
async function assertShellPermission(ctx, context, exec, extra = {}) {
    const metadata = { ...exec.metadata, ...extra };
    await assertPermission(ctx, context, 'shell', [exec.command], metadata, [exec.command]);
}
function syncLabelOf(sync) {
    if (!sync)
        return 'Not synced';
    return sync.changes === 0 ? 'Up to date' : `${sync.changes} change${sync.changes === 1 ? '' : 's'}`;
}
export function runOutput(config, host, argv, background, state, sync, exec, jobId, supervised = false, target = 'workspace', replicaId) {
    const exitCode = exec?.exitCode ?? null;
    const signal = exec?.signal ?? null;
    const nextStep = state === 'sync-required'
        ? 'Review the changes, then run tug_run with sync=apply or tug_sync apply.'
        : state === 'sync-planned'
            ? 'Plan only: no command ran. Apply the sync when you are ready.'
            : background
                ? supervised
                    ? 'The session resumes when the job finishes.'
                    : 'The job is bound to this OpenCode runtime; a restart reports it as interrupted.'
                : state === 'succeeded'
                    ? 'No action needed.'
                    : state === 'cancelled'
                        ? 'The job was cancelled.'
                        : 'Inspect stderr or call tug_job_status for a background job.';
    return {
        workspace: workspaceLabel(config),
        workspaceId: config.name,
        workspaceSource: config.source ?? 'file',
        target,
        host: host.alias,
        argv,
        commandLabel: commandLabelOf(argv),
        background,
        modeLabel: background ? (supervised ? 'Background job · detached' : 'Background job') : 'Foreground',
        state,
        stateLabel: stateLabelOf(state),
        exitCode,
        exitLabel: exitLabelOf(exitCode, signal, state),
        signal,
        jobId,
        supervised,
        replicaId: background
            ? replicaId ?? exec?.replicaId ?? null
            : exec?.replicaId ?? sync?.replicaId ?? null,
        syncLabel: target === 'scratch' ? 'Remote-only' : syncLabelOf(sync),
        syncChanges: sync?.changes ?? 0,
        syncGeneration: sync?.generation ?? null,
        syncPlanDigest: sync?.planDigest ?? null,
        syncPlanToken: sync?.planToken ?? null,
        syncItems: sync?.items ?? [],
        syncTruncated: sync?.changesTruncated ?? false,
        stdout: exec ? truncated(exec.stdout.toString('utf8')) : '',
        stderr: exec ? truncated(exec.stderr.toString('utf8')) : '',
        nextStep,
    };
}
export function execOutput(config, host, argv, background, result, supervised = false, target = 'workspace') {
    return {
        workspace: workspaceLabel(config),
        workspaceId: config.name,
        workspaceSource: config.source ?? 'file',
        target,
        host: host.alias,
        argv,
        commandLabel: commandLabelOf(argv),
        background,
        modeLabel: background ? (supervised ? 'Background job · detached' : 'Background job') : 'Foreground',
        supervised,
        jobId: result.jobId,
        replicaId: result.replicaId ?? null,
        generation: result.generation ?? null,
        manifestDigest: result.manifestDigest ?? null,
        state: result.state,
        stateLabel: stateLabelOf(result.state),
        exitCode: result.exitCode,
        exitLabel: exitLabelOf(result.exitCode, result.signal, result.state),
        signal: result.signal,
        stdout: truncated(result.stdout.toString('utf8')),
        stderr: truncated(result.stderr.toString('utf8')),
    };
}
export function backgroundExecOutput(config, host, argv, record) {
    return {
        workspace: workspaceLabel(config),
        target: record.target ?? 'workspace',
        host: host.alias,
        argv,
        commandLabel: commandLabelOf(argv),
        background: true,
        supervised: record.supervised === true,
        modeLabel: record.supervised === true ? 'Background job · detached' : 'Background job',
        jobId: record.jobId,
        replicaId: record.replicaId ?? null,
        generation: record.generation ?? null,
        manifestDigest: record.manifestDigest ?? null,
        state: record.state,
        stateLabel: stateLabelOf(record.state),
        exitCode: null,
        exitLabel: exitLabelOf(null, null, record.state),
        signal: null,
        stdout: '',
        stderr: '',
    };
}
export function storedJobOutput(record) {
    return {
        workspace: record.workspace,
        target: record.target ?? 'workspace',
        host: record.host,
        jobId: record.jobId,
        argv: record.argv,
        commandLabel: commandLabelOf(record.argv),
        state: record.state,
        stateLabel: stateLabelOf(record.state),
        runLabel: record.supervised === true ? 'Detached supervisor' : 'OpenCode runtime',
        supervised: record.supervised === true,
        replicaId: record.replicaId ?? null,
        generation: record.generation ?? null,
        manifestDigest: record.manifestDigest ?? null,
        exitCode: record.exitCode ?? null,
        exitLabel: exitLabelOf(record.exitCode ?? null, record.signal ?? null, record.state),
        signal: record.signal ?? null,
        startedAt: record.startedAt,
        endedAt: record.endedAt ?? null,
        stdoutBytes: record.stdoutBytes,
        stderrBytes: record.stderrBytes,
        stdoutTail: record.stdoutTail,
        stderrTail: record.stderrTail,
        error: record.error ?? null,
    };
}
export default {
    id: 'tug',
    async setup(ctx) {
        migrateControllerState();
        const registry = new BackgroundJobs(ctx, agentPath());
        await registry.recoverInterrupted();
        registry.watchSessionDeletion();
        await ctx.tool.transform((tools) => {
            tools.add({
                name: 'tug_status',
                description: 'Show the effective workspace and whether a host replica is ready, synchronized, or needs recovery. Read-only: it never creates a workspace.',
                options: { codemode: false },
                input: schema({ host: string, target }, ['host']),
                output: output({
                    workspace: string,
                    workspaceId: string,
                    workspaceSource: string,
                    target: string,
                    host: string,
                    generation: { type: 'number' },
                    manifestDigest: string,
                    recovery: boolean,
                    statusLabel: string,
                    nextStep: string,
                    poolSupported: boolean,
                    maxReplicas: { type: ['number', 'null'] },
                    idleMs: { type: ['number', 'null'] },
                    replicas: { type: 'array', items: schema({
                            replicaId: { type: 'number' },
                            root: string,
                            state: string,
                            generation: { type: 'number' },
                            manifestDigest: string,
                            owner: string,
                            lastOwner: string,
                            lastUsedAt: { type: 'number' },
                            journalPhase: string,
                            entries: { type: 'number' },
                        }, ['replicaId', 'root', 'state', 'generation', 'manifestDigest', 'lastUsedAt', 'entries']) },
                    store: { type: ['object', 'null'], additionalProperties: { type: 'number' } },
                }, ['workspace', 'target', 'host', 'generation', 'manifestDigest', 'recovery', 'statusLabel', 'nextStep', 'poolSupported', 'maxReplicas', 'idleMs', 'replicas', 'store']),
                async execute(input, context) {
                    const selected = targetOf(input) ?? 'workspace';
                    const config = await workspaceOfTarget(ctx, context, targetOf(input));
                    const host = hostOf(config, input, selected === 'scratch' ? 'scratch' : 'workspace');
                    const { info, summary } = await withClient(host, context, async (client) => {
                        const info = await status(client, config.name, host.root, context?.signal);
                        let pool = null;
                        {
                            try {
                                await openWorkspaceReadOnly(client, config.name, host.root, context?.signal);
                            }
                            catch {
                                // An absent or unopened workspace still has a status; only the
                                // pool detail is unavailable.
                            }
                            try {
                                pool = await poolStatus(client, config.name, host.root, context?.signal);
                            }
                            catch {
                                // A replica.list failure must never turn status into an error.
                            }
                        }
                        return { info, summary: poolSummary({ supported: true, pool }) };
                    });
                    const state = selected === 'scratch'
                        && info.generation === 0
                        && info.recovery !== true
                        && info.state !== 'UNMANAGED'
                        ? { label: 'Remote-only', nextStep: 'Upload files into scratch or run a command with tug_exec.' }
                        : replicaState(info);
                    return jsonResult({
                        workspace: workspaceLabel(config),
                        workspaceId: config.name,
                        workspaceSource: config.source ?? 'file',
                        target: selected,
                        host: host.alias,
                        generation: info.generation,
                        manifestDigest: info.manifestDigest,
                        recovery: info.recovery === true,
                        statusLabel: state.label,
                        nextStep: state.nextStep,
                        poolSupported: summary.supported,
                        maxReplicas: summary.maxReplicas,
                        idleMs: summary.idleMs,
                        replicas: summary.replicas,
                        store: summary.store,
                    });
                },
            });
            tools.add({
                name: 'tug_init',
                description: 'Create the local project configuration for this session directory from the existing shared host registry. It never writes into the repository, never changes the host registry and never adopts another checkout. It also recovers settings from an equivalent remote spelling or from a previous remote URL / 32-hex project id. A fresh project must name its excludes explicitly.',
                options: { codemode: false },
                input: schema({
                    requires: stringArray,
                    hosts: stringArray,
                    excludes: stringArray,
                    from: string,
                }),
                output: output({
                    workspace: string,
                    label: string,
                    workspaceId: string,
                    projectId: string,
                    created: boolean,
                    projectFile: string,
                    source: string,
                    followsRegistry: boolean,
                    hosts: stringArray,
                    requires: stringArray,
                    excludes: stringArray,
                    nextStep: string,
                }, ['workspace', 'label', 'workspaceId', 'projectId', 'created', 'projectFile', 'source', 'followsRegistry', 'hosts', 'requires', 'excludes', 'nextStep']),
                async execute(input, context) {
                    const directory = await sessionDirectoryOf(ctx, context);
                    const strings = (value, name) => {
                        if (value === undefined)
                            return undefined;
                        if (!Array.isArray(value) || value.some((entry) => typeof entry !== 'string' || entry.length === 0)) {
                            throw new AgentError('INVALID_REQUEST', `${name} must be an array of non-empty strings`);
                        }
                        return value.map(String);
                    };
                    const requires = strings(input.requires, 'requires');
                    const hosts = strings(input.hosts, 'hosts');
                    const excludes = strings(input.excludes, 'excludes');
                    let from;
                    if (input.from !== undefined) {
                        if (typeof input.from !== 'string' || input.from.length === 0) {
                            throw new AgentError('INVALID_REQUEST', 'from must be a previous remote URL or a 32-hex project id');
                        }
                        from = input.from;
                    }
                    try {
                        const result = await createProjectFromRegistry(directory, {
                            ...(requires === undefined ? {} : { requires }),
                            ...(hosts === undefined ? {} : { hosts }),
                            ...(excludes === undefined ? {} : { excludes }),
                            ...(from === undefined ? {} : { from }),
                            authorize: async (descriptor) => {
                                const text = JSON.stringify(descriptor);
                                await assertPermission(ctx, context, 'tug.init', [text], {
                                    projectId: descriptor.projectId,
                                    workspaceRoot: descriptor.workspaceRoot,
                                    projectFile: descriptor.projectFile,
                                    source: descriptor.source,
                                    ...(descriptor.sourceId === undefined ? {} : { sourceId: descriptor.sourceId }),
                                    scope: descriptor.scope,
                                    followsRegistry: descriptor.followsRegistry,
                                    hosts: descriptor.hosts.map((entry) => entry.alias),
                                    requires: descriptor.requires,
                                    excludes: descriptor.excludes,
                                    envKeys: descriptor.envKeys,
                                    rootBase: descriptor.rootBase,
                                }, [text]);
                            },
                        });
                        const config = result.config;
                        return jsonResult({
                            workspace: workspaceLabel(config),
                            label: workspaceLabel(config),
                            workspaceId: config.name,
                            projectId: result.projectId,
                            created: result.created,
                            projectFile: result.projectFile,
                            source: result.descriptor?.source ?? 'existing',
                            followsRegistry: result.followsRegistry,
                            hosts: result.hosts.map((entry) => entry.alias),
                            requires: [...result.requires],
                            excludes: [...config.excludes],
                            nextStep: result.created
                                ? 'Review the project configuration, then run tug_sync with mode=plan.'
                                : 'The project already exists; run tug_sync with mode=plan.',
                        }, { projectId: result.projectId, projectFile: result.projectFile, created: result.created });
                    }
                    catch (error) {
                        throw configErrorOf(error);
                    }
                },
            });
            tools.add({
                name: 'tug_sync',
                description: 'Plan or apply workspace replication to a configured Tug host. Use mode=plan before apply when changes need review. grantOwnership consents to the foreign paths the plan lists.',
                options: { codemode: false },
                input: schema({
                    host: string,
                    mode: { type: 'string', enum: ['plan', 'apply'] },
                    excludes: stringArray,
                    planToken: string,
                    grantOwnership: boolean,
                }, ['host', 'mode']),
                output: output({
                    workspace: string,
                    workspaceId: string,
                    workspaceSource: string,
                    host: string,
                    mode: string,
                    modeLabel: string,
                    planDigest: string,
                    planToken: { type: ['string', 'null'] },
                    generation: { type: ['number', 'null'] },
                    manifestDigest: { type: ['string', 'null'] },
                    changes: { type: 'number' },
                    changesTruncated: boolean,
                    needed: { type: 'number' },
                    foreign: { type: 'number' },
                    foreignDigest: { type: ['string', 'null'] },
                    ownershipRequired: boolean,
                    foreignItems: { type: 'array', items: schema({ path: string, type: string, action: string }, ['path', 'type', 'action']) },
                    sweepSkipped: { type: 'array', items: schema({ path: string, reason: string }, ['path', 'reason']) },
                    source: {
                        type: 'object',
                        properties: {
                            entries: { type: 'number' },
                            specialModeBits: {
                                type: 'object',
                                properties: { count: { type: 'number' }, sample: { type: 'array', items: string } },
                                required: ['count', 'sample'],
                            },
                            unrepresentable: {
                                type: 'object',
                                properties: {
                                    count: { type: 'number' },
                                    sample: { type: 'array', items: schema({ path: string, kind: string }, ['path', 'kind']) },
                                },
                                required: ['count', 'sample'],
                            },
                        },
                        required: ['entries', 'specialModeBits', 'unrepresentable'],
                    },
                    items: { type: 'array', items: schema({ action: string, path: string }, ['action', 'path']) },
                }, ['workspace', 'host', 'mode', 'modeLabel', 'planDigest', 'planToken', 'changes', 'needed', 'foreign', 'ownershipRequired', 'foreignItems', 'items']),
                async execute(input, context) {
                    const config = await workspaceOf(ctx, context);
                    const host = hostOf(config, input, 'workspace');
                    if (input.mode !== 'plan' && input.mode !== 'apply') {
                        throw new AgentError('INVALID_REQUEST', 'mode must be plan or apply');
                    }
                    if (input.planToken !== undefined && (typeof input.planToken !== 'string' || input.planToken.length === 0)) {
                        throw new AgentError('INVALID_REQUEST', 'planToken must be a non-empty string');
                    }
                    if (input.grantOwnership !== undefined && typeof input.grantOwnership !== 'boolean') {
                        throw new AgentError('INVALID_REQUEST', 'grantOwnership must be a boolean');
                    }
                    if (input.mode === 'plan' && input.grantOwnership === true) {
                        throw new AgentError('INVALID_REQUEST', 'grantOwnership is only valid with mode=apply');
                    }
                    const mode = input.mode;
                    const extra = Array.isArray(input.excludes) ? input.excludes.map(String) : [];
                    const excludes = [...new Set([...config.excludes, ...extra])];
                    if (mode === 'apply') {
                        const descriptor = JSON.stringify({
                            workspaceId: config.name,
                            host: host.alias,
                            ...endpointFields(host.transport),
                            root: host.root,
                            mode,
                            excludes,
                            planToken: typeof input.planToken === 'string' ? input.planToken : null,
                            grantOwnership: input.grantOwnership === true,
                        });
                        await assertPermission(ctx, context, 'tug.sync', [descriptor], {
                            workspace: workspaceLabel(config),
                            host: host.alias,
                            mode,
                            excludes,
                        }, [descriptor]);
                    }
                    const progress = progressReporter(context);
                    const requestedPlanToken = typeof input.planToken === 'string' ? input.planToken : undefined;
                    const result = await withClient(host, context, async (client) => {
                        let approvedPlanToken = requestedPlanToken;
                        if (mode === 'apply' && input.grantOwnership === true) {
                            // A grant is its own consent. Preview first so the approval binds the exact matcher,
                            // ownership digest and sample paths, and reuse the preview token for the apply.
                            const preview = await syncWorkspace(client, {
                                workspaceId: config.name,
                                source: config.dir,
                                root: host.root,
                                hostIdentity: endpointIdentity(host.transport),
                                excludes,
                                mode: 'plan',
                                owner: ownerOf(context),
                                ...hostPolicy(host),
                                signal: context?.signal,
                                onProgress: (update) => progress({ ...update, workspace: workspaceLabel(config), host: host.alias }),
                            });
                            if (requestedPlanToken !== undefined
                                && preview.planToken !== undefined
                                && requestedPlanToken !== preview.planToken) {
                                throw new AgentError('PLAN_STALE', 'the local source, policy or ownership set changed since it was approved; plan again');
                            }
                            const matcherDigest = await compileMatcherDigest(client, excludes);
                            const samplePaths = preview.foreign.slice(0, 20).map((entry) => entry.path);
                            const descriptor = JSON.stringify({
                                workspaceId: config.name,
                                host: host.alias,
                                ...endpointFields(host.transport),
                                endpointIdentity: endpointIdentity(host.transport),
                                root: host.root,
                                ...(preview.replicaId === undefined ? {} : { replicaId: preview.replicaId }),
                                matcherDigest,
                                ...(preview.foreignDigest === undefined ? {} : { foreignDigest: preview.foreignDigest }),
                                foreign: preview.foreign.length,
                                paths: samplePaths,
                                planToken: preview.planToken ?? null,
                            });
                            await assertPermission(ctx, context, 'tug.own', [descriptor], {
                                workspace: workspaceLabel(config),
                                host: host.alias,
                                ...(preview.replicaId === undefined ? {} : { replicaId: preview.replicaId }),
                                matcherDigest,
                                foreignDigest: preview.foreignDigest ?? null,
                                foreign: preview.foreign.length,
                                paths: samplePaths,
                                planToken: preview.planToken ?? null,
                            }, [descriptor]);
                            approvedPlanToken = preview.planToken ?? requestedPlanToken;
                        }
                        return syncWorkspace(client, {
                            workspaceId: config.name,
                            source: config.dir,
                            root: host.root,
                            hostIdentity: endpointIdentity(host.transport),
                            excludes,
                            mode,
                            owner: ownerOf(context),
                            ...hostPolicy(host),
                            ...(approvedPlanToken === undefined ? {} : { planToken: approvedPlanToken }),
                            ...(input.grantOwnership === true ? { grantOwnership: true } : {}),
                            signal: context?.signal,
                            onProgress: (update) => progress({ ...update, workspace: workspaceLabel(config), host: host.alias }),
                        });
                    }, { closeOnAbort: false });
                    return jsonResult(syncOutput(config, host, mode, result), { host: host.alias, mode, planDigest: result.planDigest });
                },
            });
            tools.add({
                name: 'tug_exec',
                description: 'Low-level remote execution without syncing. Use target="scratch" in a projectless chat. Prefer tug_run for normal work; use this only when the replica is intentionally current. background=true returns a jobId, ends the turn, and resumes this session automatically.',
                options: { codemode: false, permission: 'shell' },
                input: schema({
                    host: string,
                    target,
                    argv: { type: 'array', items: string, minItems: 1 },
                    cwd: string,
                    env: { type: 'object', additionalProperties: string },
                    timeoutSeconds: { type: 'number', minimum: 1 },
                    background: boolean,
                }, ['host', 'argv']),
                output: output({
                    workspace: string,
                    workspaceId: string,
                    workspaceSource: string,
                    target: string,
                    host: string,
                    argv: stringArray,
                    commandLabel: string,
                    background: boolean,
                    supervised: boolean,
                    modeLabel: string,
                    jobId: string,
                    replicaId: { type: ['number', 'null'] },
                    generation: { type: ['number', 'null'] },
                    manifestDigest: { type: ['string', 'null'] },
                    state: string,
                    stateLabel: string,
                    exitCode: { type: ['number', 'null'] },
                    exitLabel: string,
                    signal: { type: ['number', 'null'] },
                    stdout: string,
                    stderr: string,
                }, ['workspace', 'target', 'host', 'argv', 'commandLabel', 'background', 'supervised', 'modeLabel', 'jobId', 'replicaId', 'state', 'stateLabel', 'exitLabel']),
                async execute(input, context) {
                    const selected = targetOf(input) ?? 'workspace';
                    const config = await workspaceOfTarget(ctx, context, targetOf(input));
                    const host = hostOf(config, input, selected === 'scratch' ? 'scratch' : 'workspace');
                    const exec = validateExec(config, host, input);
                    const metadata = { ...exec.metadata, target: selected, background: input.background === true };
                    const descriptor = JSON.stringify({
                        ...JSON.parse(exec.descriptor),
                        workspaceId: config.name,
                        ...endpointFields(host.transport),
                        root: host.root,
                        target: selected,
                    });
                    await assertPermission(ctx, context, 'tug.exec', [descriptor], metadata, [descriptor]);
                    await assertShellPermission(ctx, context, exec, { target: selected, background: input.background === true });
                    if (input.background === true) {
                        const record = await registry.start({
                            config,
                            host,
                            sessionID: sessionIDOf(context),
                            argv: exec.argv,
                            cwd: exec.cwd,
                            env: exec.env,
                            timeoutMs: exec.timeoutMs,
                            target: selected,
                            owner: ownerOf(context),
                            ...hostPolicy(host),
                            startupSignal: context?.signal,
                            ...connectionOptionsFor(host.transport, agentPath()),
                        });
                        return jsonResult(backgroundExecOutput(config, host, exec.argv, record), {
                            host: host.alias,
                            jobId: record.jobId,
                            background: true,
                            supervised: record.supervised === true,
                        });
                    }
                    const progress = progressReporter(context);
                    const result = await withClient(host, context, (client) => execCommand(client, {
                        workspaceId: config.name,
                        root: host.root,
                        argv: exec.argv,
                        cwd: exec.cwd,
                        env: exec.env,
                        timeoutMs: exec.timeoutMs,
                        owner: ownerOf(context),
                        ...hostPolicy(host),
                        createDerived: false,
                        unmanaged: selected === 'scratch',
                        signal: context?.signal,
                        onProgress: (update) => progress({ ...update, workspace: workspaceLabel(config), host: host.alias }),
                    }), { closeOnAbort: false });
                    return jsonResult({ ...execOutput(config, host, exec.argv, false, result), target: selected }, {
                        host: host.alias,
                        jobId: result.jobId,
                        exitCode: result.exitCode,
                        state: result.state,
                    });
                },
            });
            tools.add({
                name: 'tug_run',
                description: 'Run argv on a host. With target="workspace" (the default in a project chat) it synchronizes the workspace first when needed. With target="scratch" it runs in a private per-session remote scratch directory without any sync; in a projectless chat without a default, target is required. background=true returns a jobId and resumes this session when the job finishes.',
                options: { codemode: false, permission: 'shell' },
                input: schema({
                    host: string,
                    target,
                    tags: stringArray,
                    argv: { type: 'array', items: string, minItems: 1 },
                    cwd: string,
                    env: { type: 'object', additionalProperties: string },
                    timeoutSeconds: { type: 'number', minimum: 1 },
                    background: boolean,
                    sync: { type: 'string', enum: ['auto', 'never', 'plan', 'apply'] },
                    excludes: stringArray,
                }, ['argv']),
                output: output({
                    workspace: string,
                    workspaceId: string,
                    workspaceSource: string,
                    target: string,
                    host: string,
                    argv: stringArray,
                    commandLabel: string,
                    background: boolean,
                    supervised: boolean,
                    modeLabel: string,
                    state: string,
                    stateLabel: string,
                    exitCode: { type: ['number', 'null'] },
                    exitLabel: string,
                    signal: { type: ['number', 'null'] },
                    jobId: string,
                    replicaId: { type: ['number', 'null'] },
                    syncLabel: string,
                    syncChanges: { type: 'number' },
                    syncGeneration: { type: ['number', 'null'] },
                    syncPlanDigest: { type: ['string', 'null'] },
                    syncPlanToken: { type: ['string', 'null'] },
                    syncItems: { type: 'array', items: schema({ action: string, path: string }, ['action', 'path']) },
                    syncTruncated: boolean,
                    stdout: string,
                    stderr: string,
                    nextStep: string,
                }, ['workspace', 'target', 'host', 'argv', 'commandLabel', 'background', 'supervised', 'modeLabel', 'state', 'stateLabel', 'exitCode', 'exitLabel', 'jobId', 'replicaId', 'syncLabel', 'syncChanges', 'syncGeneration', 'syncPlanDigest', 'syncItems', 'syncTruncated', 'stdout', 'stderr', 'nextStep']),
                async execute(input, context) {
                    const selected = targetOf(input) ?? 'workspace';
                    const config = await workspaceOfTarget(ctx, context, targetOf(input));
                    const host = selectHost(config, {
                        ...(typeof input.host === 'string' ? { host: input.host } : {}),
                        ...(Array.isArray(input.tags) ? { tags: input.tags.map(String) } : {}),
                        operation: selected === 'scratch' ? 'scratch' : 'workspace',
                    });
                    const exec = validateExec(config, host, input);
                    const extra = Array.isArray(input.excludes) ? input.excludes.map(String) : [];
                    const excludes = selected === 'scratch' ? [] : [...new Set([...config.excludes, ...extra])];
                    if (input.sync !== undefined && input.sync !== 'auto' && input.sync !== 'never' && input.sync !== 'plan' && input.sync !== 'apply') {
                        throw new AgentError('INVALID_REQUEST', 'sync must be one of auto, never, plan or apply');
                    }
                    const syncMode = input.sync === 'never' || input.sync === 'plan' || input.sync === 'apply'
                        ? input.sync
                        : 'auto';
                    if (selected === 'scratch' && (syncMode === 'plan' || syncMode === 'apply')) {
                        throw new AgentError('INVALID_REQUEST', 'scratch has no source tree; sync=plan/apply requires target="workspace"');
                    }
                    const background = input.background === true;
                    const metadata = {
                        ...exec.metadata,
                        target: selected,
                        sync: syncMode,
                        excludes,
                        background,
                    };
                    const descriptor = JSON.stringify({
                        ...JSON.parse(exec.descriptor),
                        workspaceId: config.name,
                        ...endpointFields(host.transport),
                        root: host.root,
                        target: selected,
                        sync: syncMode,
                        excludes,
                    });
                    await assertPermission(ctx, context, 'tug.run', [descriptor], metadata, [descriptor]);
                    const progress = progressReporter(context);
                    const common = {
                        ...(exec.cwd === undefined ? {} : { cwd: exec.cwd }),
                        env: exec.env,
                        ...(exec.timeoutMs === undefined ? {} : { timeoutMs: exec.timeoutMs }),
                        sync: syncMode,
                        excludes: extra,
                        owner: ownerOf(context),
                        ...hostPolicy(host),
                        signal: context?.signal,
                        onSyncProgress: (update) => progress({ ...update, workspace: workspaceLabel(config), host: host.alias }),
                    };
                    if (background) {
                        await assertShellPermission(ctx, context, exec, { target: selected, background: true, sync: syncMode, excludes });
                        const prepared = selected === 'scratch'
                            ? { sync: null, required: false, pin: null, syncPolicy: null }
                            : await withClient(host, context, (client) => prepareBackgroundRun(client, config, host, {
                                ...common,
                                argv: exec.argv,
                            }), { closeOnAbort: false });
                        const syncOnly = syncOnlyState(syncMode, prepared.required);
                        if (syncOnly !== null) {
                            return jsonResult(runOutput(config, host, exec.argv, true, syncOnly, prepared.sync, null, '', false, selected));
                        }
                        const record = await registry.start({
                            config,
                            host,
                            sessionID: sessionIDOf(context),
                            argv: exec.argv,
                            cwd: exec.cwd,
                            env: exec.env,
                            timeoutMs: exec.timeoutMs,
                            ...(typeof prepared.sync?.generation === 'number' ? { expectedGeneration: prepared.sync.generation } : {}),
                            ...(typeof prepared.sync?.manifestDigest === 'string'
                                ? { expectedManifestDigest: prepared.sync.manifestDigest }
                                : {}),
                            ...(typeof prepared.sync?.replicaId === 'number' ? { preferReplica: prepared.sync.replicaId } : {}),
                            ...(prepared.pin === null ? {} : { pinId: prepared.pin.pinId, pinExpiresAt: prepared.pin.expiresAt }),
                            ...(prepared.syncPolicy === null ? {} : { syncPolicy: prepared.syncPolicy }),
                            owner: ownerOf(context),
                            ...hostPolicy(host),
                            target: selected,
                            startupSignal: context?.signal,
                            ...connectionOptionsFor(host.transport, agentPath()),
                        });
                        return jsonResult(runOutput(config, host, exec.argv, true, record.state, prepared.sync, null, record.jobId, record.supervised === true, selected, record.replicaId), {
                            host: host.alias,
                            target: selected,
                            jobId: record.jobId,
                            background: true,
                            supervised: record.supervised === true,
                            state: record.state,
                        });
                    }
                    await assertShellPermission(ctx, context, exec, { target: selected, background: false, sync: syncMode, excludes });
                    const result = selected === 'scratch'
                        ? await withClient(host, context, (client) => execCommand(client, {
                            workspaceId: config.name,
                            root: host.root,
                            argv: exec.argv,
                            cwd: exec.cwd,
                            env: exec.env,
                            timeoutMs: exec.timeoutMs,
                            owner: ownerOf(context),
                            ...hostPolicy(host),
                            unmanaged: true,
                            signal: context?.signal,
                            onProgress: (update) => progress({ ...update, workspace: workspaceLabel(config), host: host.alias }),
                        }), { closeOnAbort: false }).then((exec) => ({ state: exec.state, sync: null, exec }))
                        : await withClient(host, context, (client) => runWorkspace(client, config, host, {
                            ...common,
                            argv: exec.argv,
                            unmanaged: false,
                            onExecProgress: (update) => progress({ ...update, workspace: workspaceLabel(config), host: host.alias }),
                        }), { closeOnAbort: false });
                    return jsonResult(runOutput(config, host, exec.argv, false, result.state, result.sync, result.exec, result.exec?.jobId ?? '', false, selected), {
                        host: host.alias,
                        target: selected,
                        state: result.state,
                        changes: result.sync?.changes ?? 0,
                    });
                },
            });
            tools.add({
                name: 'tug_hosts',
                description: 'List configured hosts and their tags. Use it to choose a host or pass tags to tug_run/host=auto. In a projectless chat this also works without a workspace; target="scratch" lists only hosts allowed for scratch and defaults operation to scratch.',
                options: { codemode: false },
                input: schema({
                    tags: stringArray,
                    target,
                    operation: { type: 'string', enum: ['workspace', 'scratch', 'transfer'] },
                }),
                output: output({
                    workspace: string,
                    target: string,
                    hosts: { type: 'array', items: schema({ alias: string, tags: stringArray, tagsLabel: string, operations: stringArray, operationsLabel: string }, ['alias', 'tags', 'tagsLabel', 'operations', 'operationsLabel']) },
                    items: { type: 'array', items: schema({ alias: string, tags: stringArray, tagsLabel: string, operations: stringArray, operationsLabel: string }, ['alias', 'tags', 'tagsLabel', 'operations', 'operationsLabel']) },
                    selected: { type: ['string', 'null'] },
                }, ['workspace', 'target', 'hosts', 'items', 'selected']),
                async execute(input, context) {
                    const selectedTarget = targetOf(input);
                    const config = selectedTarget === 'scratch'
                        ? await workspaceOfTarget(ctx, context, 'scratch')
                        : await hostsWorkspaceOf(ctx, context);
                    const operation = input.operation === 'workspace' || input.operation === 'scratch' || input.operation === 'transfer'
                        ? input.operation
                        : selectedTarget === 'scratch'
                            ? 'scratch'
                            : selectedTarget === 'workspace'
                                ? 'workspace'
                                : undefined;
                    const views = hostViews(config).filter((view) => operation === undefined || view.operations.includes(operation));
                    let selected = null;
                    if (Array.isArray(input.tags) && input.tags.length > 0) {
                        try {
                            selected = selectHost(config, {
                                tags: input.tags.map(String),
                                ...(operation === undefined ? {} : { operation }),
                            }).alias;
                        }
                        catch {
                            selected = null;
                        }
                    }
                    return jsonResult({ workspace: workspaceLabel(config), target: selectedTarget ?? 'workspace', hosts: views, items: views, selected });
                },
            });
            tools.add({
                name: 'tug_jobs',
                description: 'List background jobs of this session and its child sessions, newest first.',
                options: { codemode: false },
                input: schema({}),
                output: output({
                    jobs: { type: 'array', items: schema({
                            jobId: string,
                            owner: string,
                            target: string,
                            host: string,
                            commandLabel: string,
                            replicaId: { type: ['number', 'null'] },
                            state: string,
                            stateLabel: string,
                            runLabel: string,
                            exitLabel: string,
                        }, ['jobId', 'owner', 'target', 'host', 'commandLabel', 'state', 'stateLabel', 'runLabel', 'exitLabel']) },
                    items: { type: 'array', items: schema({
                            jobId: string,
                            owner: string,
                            target: string,
                            host: string,
                            commandLabel: string,
                            replicaId: { type: ['number', 'null'] },
                            state: string,
                            stateLabel: string,
                            runLabel: string,
                            exitLabel: string,
                        }, ['jobId', 'owner', 'target', 'host', 'commandLabel', 'state', 'stateLabel', 'runLabel', 'exitLabel']) },
                }, ['jobs', 'items']),
                async execute(_input, context) {
                    const jobs = await registry.list(sessionIDOf(context));
                    const rows = jobs.map((record) => ({
                        jobId: record.jobId,
                        owner: record.sessionID,
                        target: record.target ?? 'workspace',
                        host: record.host,
                        commandLabel: commandLabelOf(record.argv),
                        replicaId: record.replicaId ?? null,
                        state: record.state,
                        stateLabel: stateLabelOf(record.state),
                        runLabel: record.supervised === true ? 'Detached' : 'Runtime',
                        exitLabel: exitLabelOf(record.exitCode ?? null, record.signal ?? null, record.state),
                    }));
                    return jsonResult({ jobs: rows, items: rows });
                },
            });
            tools.add({
                name: 'tug_fetch',
                description: 'Copy one artifact from the selected workspace or scratch space to a local directory, verifying its digest before writing. For arbitrary single files use tug_download.',
                options: { codemode: false, permission: 'edit' },
                input: schema({
                    host: string,
                    target,
                    artifact: string,
                    dest: string,
                    replicaId: { type: 'number', minimum: 0 },
                    overwrite: boolean,
                }, ['host', 'artifact', 'dest']),
                output: output({
                    workspace: string,
                    target: string,
                    host: string,
                    artifact: string,
                    replicaId: { type: ['number', 'null'] },
                    file: string,
                    bytes: { type: 'number' },
                    digest: string,
                    statusLabel: string,
                }, ['workspace', 'target', 'host', 'artifact', 'file', 'bytes', 'digest', 'statusLabel']),
                async execute(input, context) {
                    const selected = targetOf(input) ?? 'workspace';
                    const config = await workspaceOfTarget(ctx, context, targetOf(input));
                    const host = hostOf(config, input, 'transfer');
                    if (typeof input.artifact !== 'string' || typeof input.dest !== 'string') {
                        throw new AgentError('INVALID_REQUEST', 'artifact and dest are required');
                    }
                    const artifact = input.artifact;
                    const dest = path.resolve(config.dir, input.dest);
                    let targetIdentity;
                    try {
                        targetIdentity = transferTargetIdentity(path.join(dest, path.basename(artifact)));
                    }
                    catch (error) {
                        throw new AgentError('PATH_UNSAFE', friendlyErrorMessage(error));
                    }
                    if (targetIdentity.dev === null || targetIdentity.ino === null) {
                        throw new AgentError('INVALID_REQUEST', `destination parent for ${targetIdentity.path} does not exist`);
                    }
                    const target = targetIdentity.path;
                    await assertPermission(ctx, context, 'edit', [target], {
                        workspace: workspaceLabel(config),
                        target: selected,
                        host: host.alias,
                        artifact,
                        destination: target,
                        replicaId: typeof input.replicaId === 'number' ? input.replicaId : null,
                    }, [`${path.dirname(target)}/*`]);
                    const endpoint = endpointIdentity(host.transport);
                    await assertPermission(ctx, context, 'tug.download', [`${host.alias}@${endpoint}:${host.root}:${artifact}->${target}:replica:${typeof input.replicaId === 'number' ? input.replicaId : 'auto'}`], {
                        workspace: workspaceLabel(config),
                        target: selected,
                        host: host.alias,
                        artifact,
                        destination: target,
                        replicaId: typeof input.replicaId === 'number' ? input.replicaId : null,
                    });
                    const relative = path.relative(config.dir, target);
                    if (relative.startsWith('..') || path.isAbsolute(relative)) {
                        await assertPermission(ctx, context, 'external_directory', [`${path.dirname(target)}/*`], {
                            workspace: workspaceLabel(config),
                            target: selected,
                            host: host.alias,
                            destination: target,
                        }, [`${path.dirname(target)}/*`]);
                    }
                    const progress = progressReporter(context);
                    const result = await withClient(host, context, (client) => downloadFile(client, {
                        workspaceId: config.name,
                        root: host.root,
                        path: artifact,
                        dest: target,
                        unmanaged: selected === 'scratch',
                        ...(typeof input.replicaId === 'number' ? { replicaId: input.replicaId } : {}),
                        expectedTarget: target,
                        ...(targetIdentity.dev === null ? {} : { expectedParentDev: targetIdentity.dev }),
                        ...(targetIdentity.ino === null ? {} : { expectedParentIno: targetIdentity.ino }),
                        overwrite: input.overwrite === true,
                        signal: context?.signal,
                        onProgress: (update) => progress({ ...update, workspace: workspaceLabel(config), host: host.alias }),
                    }));
                    return jsonResult({
                        workspace: workspaceLabel(config),
                        target: selected,
                        host: host.alias,
                        artifact,
                        replicaId: result.replicaId ?? null,
                        statusLabel: 'Verified',
                        ...result,
                    });
                },
            });
            tools.add({
                name: 'tug_upload',
                description: 'Upload one local regular file into the session scratch space on a host. Use this for files outside the workspace, such as /tmp artifacts. It never needs a project config and never syncs a workspace.',
                options: { codemode: false, permission: 'tug.upload' },
                input: schema({
                    host: string,
                    localPath: string,
                    remotePath: string,
                    overwrite: boolean,
                }, ['host', 'localPath', 'remotePath']),
                output: output({
                    workspace: string,
                    target: string,
                    host: string,
                    source: string,
                    destination: string,
                    bytes: { type: 'number' },
                    digest: string,
                    statusLabel: string,
                }, ['workspace', 'target', 'host', 'source', 'destination', 'bytes', 'digest', 'statusLabel']),
                async execute(input, context) {
                    if (typeof input.localPath !== 'string' || typeof input.remotePath !== 'string') {
                        throw new AgentError('INVALID_REQUEST', 'localPath and remotePath are required');
                    }
                    const config = await workspaceOfTarget(ctx, context, 'scratch');
                    const host = hostOf(config, input, 'transfer');
                    let sourceIdentity;
                    try {
                        sourceIdentity = transferSourceIdentity(path.resolve(config.dir, input.localPath));
                    }
                    catch (error) {
                        throw new AgentError('PATH_UNSAFE', friendlyErrorMessage(error));
                    }
                    const source = sourceIdentity.path;
                    let remotePath;
                    try {
                        remotePath = assertRelativePath(input.remotePath);
                    }
                    catch (error) {
                        throw new AgentError('INVALID_REQUEST', friendlyErrorMessage(error));
                    }
                    await assertPermission(ctx, context, 'read', [source], {
                        workspace: workspaceLabel(config),
                        target: 'scratch',
                        host: host.alias,
                        source,
                        destination: remotePath,
                    });
                    const endpoint = endpointIdentity(host.transport);
                    await assertPermission(ctx, context, 'tug.upload', [`${host.alias}@${endpoint}:${host.root}:${source}->${remotePath}`], {
                        workspace: workspaceLabel(config),
                        target: 'scratch',
                        host: host.alias,
                        source,
                        destination: remotePath,
                    });
                    const relative = path.relative(config.dir, source);
                    if (relative.startsWith('..') || path.isAbsolute(relative)) {
                        await assertPermission(ctx, context, 'external_directory', [`${path.dirname(source)}/*`], {
                            workspace: workspaceLabel(config),
                            target: 'scratch',
                            host: host.alias,
                            source,
                        });
                    }
                    const progress = progressReporter(context);
                    const result = await withClient(host, context, (client) => uploadFile(client, {
                        workspaceId: config.name,
                        root: host.root,
                        path: remotePath,
                        source,
                        unmanaged: true,
                        expectedDev: sourceIdentity.dev,
                        expectedIno: sourceIdentity.ino,
                        overwrite: input.overwrite === true,
                        signal: context?.signal,
                        onProgress: (update) => progress({ ...update, workspace: workspaceLabel(config), host: host.alias }),
                    }));
                    return jsonResult({
                        workspace: workspaceLabel(config),
                        target: 'scratch',
                        host: host.alias,
                        source,
                        destination: remotePath,
                        bytes: result.bytes,
                        digest: result.digest,
                        statusLabel: 'Verified',
                    }, { host: host.alias, bytes: result.bytes, digest: result.digest });
                },
            });
            tools.add({
                name: 'tug_download',
                description: 'Download one regular file from the selected workspace or session scratch space to a local path. The remote path must stay below that workspace root or scratch root; use an absolute remote path only through the workspace that owns it.',
                options: { codemode: false, permission: 'edit' },
                input: schema({
                    host: string,
                    target,
                    remotePath: string,
                    localPath: string,
                    replicaId: { type: 'number', minimum: 0 },
                    overwrite: boolean,
                }, ['host', 'remotePath', 'localPath']),
                output: output({
                    workspace: string,
                    target: string,
                    host: string,
                    source: string,
                    replicaId: { type: ['number', 'null'] },
                    file: string,
                    bytes: { type: 'number' },
                    digest: string,
                    statusLabel: string,
                }, ['workspace', 'target', 'host', 'source', 'file', 'bytes', 'digest', 'statusLabel']),
                async execute(input, context) {
                    if (typeof input.remotePath !== 'string' || typeof input.localPath !== 'string') {
                        throw new AgentError('INVALID_REQUEST', 'remotePath and localPath are required');
                    }
                    const selected = targetOf(input) ?? 'workspace';
                    const config = await workspaceOfTarget(ctx, context, targetOf(input));
                    const host = hostOf(config, input, 'transfer');
                    let remotePath;
                    try {
                        remotePath = assertRelativePath(input.remotePath);
                    }
                    catch (error) {
                        throw new AgentError('INVALID_REQUEST', friendlyErrorMessage(error));
                    }
                    let targetIdentity;
                    try {
                        targetIdentity = transferTargetIdentity(path.resolve(config.dir, input.localPath));
                    }
                    catch (error) {
                        throw new AgentError('PATH_UNSAFE', friendlyErrorMessage(error));
                    }
                    if (targetIdentity.dev === null || targetIdentity.ino === null) {
                        throw new AgentError('INVALID_REQUEST', `destination parent for ${targetIdentity.path} does not exist`);
                    }
                    const destination = targetIdentity.path;
                    await assertPermission(ctx, context, 'edit', [destination], {
                        workspace: workspaceLabel(config),
                        target: selected,
                        host: host.alias,
                        source: remotePath,
                        destination,
                        replicaId: typeof input.replicaId === 'number' ? input.replicaId : null,
                    }, [`${path.dirname(destination)}/*`]);
                    const endpoint = endpointIdentity(host.transport);
                    await assertPermission(ctx, context, 'tug.download', [`${host.alias}@${endpoint}:${host.root}:${remotePath}->${destination}:replica:${typeof input.replicaId === 'number' ? input.replicaId : 'auto'}`], {
                        workspace: workspaceLabel(config),
                        target: selected,
                        host: host.alias,
                        source: remotePath,
                        destination,
                        replicaId: typeof input.replicaId === 'number' ? input.replicaId : null,
                    });
                    const relative = path.relative(config.dir, destination);
                    if (relative.startsWith('..') || path.isAbsolute(relative)) {
                        await assertPermission(ctx, context, 'external_directory', [`${path.dirname(destination)}/*`], {
                            workspace: workspaceLabel(config),
                            target: selected,
                            host: host.alias,
                            destination,
                        });
                    }
                    const progress = progressReporter(context);
                    const result = await withClient(host, context, (client) => downloadFile(client, {
                        workspaceId: config.name,
                        root: host.root,
                        path: remotePath,
                        dest: destination,
                        unmanaged: selected === 'scratch',
                        ...(typeof input.replicaId === 'number' ? { replicaId: input.replicaId } : {}),
                        expectedTarget: destination,
                        ...(targetIdentity.dev === null ? {} : { expectedParentDev: targetIdentity.dev }),
                        ...(targetIdentity.ino === null ? {} : { expectedParentIno: targetIdentity.ino }),
                        overwrite: input.overwrite === true,
                        signal: context?.signal,
                        onProgress: (update) => progress({ ...update, workspace: workspaceLabel(config), host: host.alias }),
                    }));
                    return jsonResult({
                        workspace: workspaceLabel(config),
                        target: selected,
                        host: host.alias,
                        source: remotePath,
                        replicaId: result.replicaId ?? null,
                        file: result.file,
                        bytes: result.bytes,
                        digest: result.digest,
                        statusLabel: 'Verified',
                    }, { host: host.alias, bytes: result.bytes, digest: result.digest });
                },
            });
            tools.add({
                name: 'tug_job_status',
                description: 'Show the state and bounded output tail of a background Tug job. The job must belong to this session or to a session below it.',
                options: { codemode: false },
                input: schema({ jobId: string }, ['jobId']),
                output: output({
                    workspace: string, target: string, host: string, jobId: string,
                    argv: stringArray, commandLabel: string,
                    replicaId: { type: ['number', 'null'] }, generation: { type: ['number', 'null'] }, manifestDigest: { type: ['string', 'null'] },
                    state: string, stateLabel: string,
                    runLabel: string, supervised: boolean,
                    exitCode: { type: ['number', 'null'] }, exitLabel: string, signal: { type: ['number', 'null'] },
                    startedAt: { type: 'number' }, endedAt: { type: ['number', 'null'] },
                    stdoutBytes: { type: 'number' }, stderrBytes: { type: 'number' },
                    stdoutTail: string, stderrTail: string, error: { type: ['string', 'null'] },
                }, ['workspace', 'target', 'host', 'jobId', 'argv', 'commandLabel', 'replicaId', 'state', 'stateLabel', 'runLabel', 'supervised', 'exitLabel', 'startedAt', 'stdoutBytes', 'stderrBytes']),
                async execute(input, context) {
                    if (typeof input.jobId !== 'string')
                        throw new AgentError('INVALID_REQUEST', 'jobId is required');
                    const job = await registry.status(input.jobId, sessionIDOf(context));
                    if (!job)
                        throw new AgentError('JOB_NOT_FOUND', `unknown job ${input.jobId}`);
                    return jsonResult(storedJobOutput(job));
                },
            });
            tools.add({
                name: 'tug_job_cancel',
                description: 'Request cancellation of a background Tug job by id. The job must belong to this session or to a session below it.',
                options: { codemode: false, permission: 'tug.job.cancel' },
                input: schema({ jobId: string }, ['jobId']),
                output: output({
                    workspace: string, target: string, host: string, jobId: string,
                    argv: stringArray, commandLabel: string,
                    replicaId: { type: ['number', 'null'] }, generation: { type: ['number', 'null'] }, manifestDigest: { type: ['string', 'null'] },
                    state: string, stateLabel: string,
                    runLabel: string, supervised: boolean,
                    exitCode: { type: ['number', 'null'] }, exitLabel: string, signal: { type: ['number', 'null'] },
                    startedAt: { type: 'number' }, endedAt: { type: ['number', 'null'] },
                    stdoutBytes: { type: 'number' }, stderrBytes: { type: 'number' },
                    stdoutTail: string, stderrTail: string, error: { type: ['string', 'null'] },
                }, ['workspace', 'target', 'host', 'jobId', 'argv', 'commandLabel', 'replicaId', 'state', 'stateLabel', 'runLabel', 'supervised', 'exitLabel', 'startedAt', 'stdoutBytes', 'stderrBytes']),
                async execute(input, context) {
                    if (typeof input.jobId !== 'string')
                        throw new AgentError('INVALID_REQUEST', 'jobId is required');
                    const job = await registry.status(input.jobId, sessionIDOf(context));
                    if (!job)
                        throw new AgentError('JOB_NOT_FOUND', `unknown job ${input.jobId}`);
                    await assertPermission(ctx, context, 'tug.job.cancel', [`${job.workspace}@${job.host}:${input.jobId}`], {
                        workspace: job.workspace,
                        host: job.host,
                        jobId: input.jobId,
                    });
                    const cancelled = await registry.cancel(input.jobId, sessionIDOf(context));
                    if (!cancelled)
                        throw new AgentError('JOB_NOT_FOUND', `unknown job ${input.jobId}`);
                    return jsonResult(storedJobOutput(cancelled));
                },
            });
            tools.add({
                name: 'tug_recover',
                description: 'Inspect and resolve a Tug workspace left in RECOVERY. Default mode=recover completes an interrupted apply; mode=abort only works before apply.',
                options: { codemode: false, permission: 'tug.recover' },
                input: schema({ host: string, mode: { type: 'string', enum: ['recover', 'abort'] } }, ['host']),
                output: output({
                    workspace: string,
                    host: string,
                    state: string,
                    txnId: { type: ['string', 'null'] },
                    phase: { type: ['string', 'null'] },
                    generation: { type: ['number', 'null'] },
                    manifestDigest: { type: ['string', 'null'] },
                    recovered: boolean,
                    resultLabel: string,
                    nextStep: string,
                }, ['workspace', 'host', 'state', 'recovered', 'resultLabel', 'nextStep']),
                async execute(input, context) {
                    const config = await workspaceOf(ctx, context);
                    const host = hostOf(config, input, 'workspace');
                    if (input.mode !== undefined && input.mode !== 'abort' && input.mode !== 'recover') {
                        throw new AgentError('INVALID_REQUEST', 'mode must be recover or abort');
                    }
                    const mode = input.mode === 'abort' ? 'abort' : 'recover';
                    const descriptor = JSON.stringify({
                        workspaceId: config.name,
                        host: host.alias,
                        ...endpointFields(host.transport),
                        root: host.root,
                        mode,
                    });
                    await assertPermission(ctx, context, 'tug.recover', [descriptor], {
                        workspace: workspaceLabel(config),
                        host: host.alias,
                        mode,
                    }, [descriptor]);
                    const result = await withClient(host, context, (client) => recoverWorkspace(client, config.name, host.root, mode, context?.signal), { closeOnAbort: false });
                    const recovered = result.recovered === true;
                    const ready = result.state === 'READY';
                    const resultLabel = ready
                        ? recovered
                            ? mode === 'abort' ? 'Recovery aborted' : 'Recovered'
                            : 'Nothing to recover'
                        : 'Recovery still needed';
                    return jsonResult({
                        workspace: workspaceLabel(config),
                        host: host.alias,
                        state: result.state,
                        txnId: result.txnId ?? null,
                        phase: result.phase ?? null,
                        generation: result.generation ?? null,
                        manifestDigest: result.manifestDigest ?? null,
                        recovered,
                        resultLabel,
                        nextStep: ready
                            ? recovered ? 'The replica is ready; continue with tug_sync.' : 'No action needed.'
                            : 'Inspect the workspace and retry tug_recover.',
                    });
                },
            });
            tools.add({
                name: 'tug_gc',
                description: 'Collect unreferenced blobs and manifests from the project store on one host. Dry-run by default: it reports what would be deleted unless dryRun=false. minAge accepts a duration such as 30m, 1h or 7d; the agent default is seven days.',
                options: { codemode: false, permission: 'tug.gc' },
                input: schema({
                    host: string,
                    dryRun: boolean,
                    minAge: string,
                }, ['host']),
                output: output({
                    workspace: string,
                    host: string,
                    dryRun: boolean,
                    minAgeMs: { type: ['number', 'null'] },
                    deletedBlobs: { type: 'number' },
                    deletedBytes: { type: 'number' },
                    deletedManifests: { type: 'number' },
                    skipped: boolean,
                    reason: { type: ['string', 'null'] },
                    nextStep: string,
                }, ['workspace', 'host', 'dryRun', 'deletedBlobs', 'deletedBytes', 'deletedManifests', 'skipped', 'reason', 'nextStep']),
                async execute(input, context) {
                    const config = await workspaceOf(ctx, context);
                    const host = hostOf(config, input, 'workspace');
                    const dryRun = input.dryRun !== false;
                    let minAgeMs;
                    if (input.minAge !== undefined) {
                        if (typeof input.minAge !== 'string' || input.minAge.length === 0) {
                            throw new AgentError('INVALID_REQUEST', 'minAge must be a duration string such as 30m, 1h or 7d');
                        }
                        try {
                            minAgeMs = parseDurationMs(input.minAge);
                        }
                        catch (error) {
                            throw new AgentError('INVALID_REQUEST', error instanceof Error ? error.message : String(error));
                        }
                    }
                    const descriptor = JSON.stringify({
                        workspaceId: config.name,
                        host: host.alias,
                        ...endpointFields(host.transport),
                        root: host.root,
                        dryRun,
                        minAgeMs: minAgeMs ?? null,
                    });
                    await assertPermission(ctx, context, 'tug.gc', [descriptor], {
                        workspace: workspaceLabel(config),
                        host: host.alias,
                        dryRun,
                        ...(minAgeMs === undefined ? {} : { minAgeMs }),
                    }, [descriptor]);
                    const result = await withClient(host, context, (client) => storeGc(client, {
                        workspaceId: config.name,
                        dryRun,
                        ...(minAgeMs === undefined ? {} : { minAgeMs }),
                        ...(context?.signal === undefined ? {} : { signal: context.signal }),
                    }));
                    return jsonResult({
                        workspace: workspaceLabel(config),
                        host: host.alias,
                        dryRun,
                        minAgeMs: minAgeMs ?? null,
                        deletedBlobs: result.deletedBlobs,
                        deletedBytes: result.deletedBytes,
                        deletedManifests: result.deletedManifests,
                        skipped: result.skipped === true,
                        reason: result.reason ?? null,
                        nextStep: result.skipped === true
                            ? 'A sync holds the store lock; retry later.'
                            : dryRun
                                ? 'Review the counts; rerun with dryRun=false to delete.'
                                : 'No action needed.',
                    });
                },
            });
        });
        return () => registry.cleanup();
    },
};
//# sourceMappingURL=index.js.map