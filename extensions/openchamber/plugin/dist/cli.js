/** Command line interface on top of tug.agent.v1. */
import fs from 'node:fs';
import path from 'node:path';
import { configPaths, createProjectFromRegistry, defaultWorkspaceName, initProjectConfig, loadDefaults, loadHostsOnlyConfig, loadSessionConfig, saveDefaults, hostAllows, workspaceLabel, } from './config.js';
import { parseDurationMs } from './duration.js';
import { poolSummary } from './status.js';
import { TugError, friendlyErrorMessage } from './errors.js';
import { WORKSPACE_FILE, agentPathOverride, migrateControllerState } from './migrate.js';
import { TUG_VERSION } from './version.js';
import { hostViews, selectHost } from './hosts.js';
import { runWorkspace } from './run.js';
import { processOwner } from './protocol/claim.js';
import { inspectProcesses, unavailableProcessReport } from './processes.js';
import { scratchConfig } from './scratch.js';
import { configuredStateRoot } from './jobs/paths.js';
import { createFileScanCacheStore } from './protocol/scan-cache.js';
import { emptyScanStats } from './protocol/workspace.js';
import { PhaseTimings, emitTimings } from './timing.js';
import { AgentError, exitCodeFor } from './protocol/errors.js';
import { connectionOptionsFor, endpointIdentity } from './protocol/transport.js';
import { connectSsh, downloadFile, evictReplica, execCommand, listWorkspaces, openWorkspaceReadOnly, poolStatus, recoverWorkspace, removeWorkspace, status, storeGc, syncWorkspace, uploadFile, } from './protocol/operations.js';
const BOOLEAN_FLAGS = new Set(['json', 'plan', 'apply', 'overwrite', 'force', 'adopt', 'abort', 'help', 'workspace-file', 'clear', 'scratch', 'yes', 'sizes', 'processes']);
const REPEATABLE_FLAGS = new Set(['addr']);
export async function main(argv) {
    try {
        if (argv.length === 1 && (argv[0] === '--version' || argv[0] === '-V')) {
            process.stdout.write(`tug ${TUG_VERSION}\n`);
            return;
        }
        const parsed = parse(argv);
        if (parsed.command === '' || parsed.command === 'help' || flagSet(parsed.flags, 'help')) {
            printHelp();
            return;
        }
        migrateControllerState();
        switch (parsed.command) {
            case 'init': return await cmdInit(parsed);
            case 'default': return cmdDefault(parsed);
            case 'doctor': return await cmdDoctor(parsed);
            case 'status': return await cmdStatus(parsed);
            case 'recover': return await cmdRecover(parsed);
            case 'gc': return await cmdGc(parsed);
            case 'sync': return await cmdSync(parsed);
            case 'run': return await cmdRun(parsed);
            case 'exec': return await cmdExec(parsed);
            case 'fetch': return await cmdFetch(parsed);
            case 'upload': return await cmdUpload(parsed);
            case 'download': return await cmdDownload(parsed);
            case 'hosts': return cmdHosts(parsed);
            case 'workspaces': return await cmdWorkspaces(parsed);
            default: throw new TugError('usage', `unknown command ${parsed.command}`);
        }
    }
    catch (error) {
        if (error instanceof AgentError) {
            process.stderr.write(`${error.code}: ${friendlyErrorMessage(error)}${error.retryable ? ' (retryable)' : ''}\n`);
            if (error.code === 'OWNERSHIP_REQUIRED' && Array.isArray(error.details.paths)) {
                for (const entry of error.details.paths) {
                    process.stderr.write(`  ${String(entry.action ?? 'delete').padEnd(9)} ${String(entry.path ?? '')}\n`);
                }
                if (error.details.truncated === true)
                    process.stderr.write('  …\n');
                if (error.details.grantable === false) {
                    process.stderr.write('run `tug run` (or `tug sync --plan`) to review; a run without synchronization cannot grant\n');
                }
                else {
                    process.stderr.write('run `tug workspaces own --yes` to review and grant the full list\n');
                }
            }
            process.exitCode = exitCodeFor(error.code);
        }
        else if (error instanceof TugError) {
            process.stderr.write(`${error.code}: ${friendlyErrorMessage(error)}\n`);
            process.exitCode = error.exitCode;
        }
        else {
            const message = error instanceof Error ? error.message : String(error);
            process.stderr.write(`internal: ${message}\n`);
            process.exitCode = 6;
        }
    }
}
function flagSet(flags, name) {
    return flags.get(name) === true;
}
function hostPolicy(host) {
    return { maxReplicas: host.maxReplicas, idleMs: host.replicaIdleHours * 3_600_000 };
}
/**
 * The adapter policy for the advisory scan cache. This is one of the only two places that read
 * `TUG_SCAN_CACHE`; the scan itself never sees an environment variable.
 *
 * The cache is on by default since 0.16.5: only `off` disables it, `verify` additionally hashes
 * every file, and any other value (unset included) uses the cache.
 */
export function scanCacheOptionsFor(env = process.env) {
    const value = env.TUG_SCAN_CACHE;
    if (value === 'off')
        return {};
    return {
        scanCache: createFileScanCacheStore(path.join(configuredStateRoot(env), 'scan-cache', 'v1')),
        ...(value === 'verify' ? { scanVerify: true } : {}),
    };
}
function parse(argv) {
    const positional = [];
    const flags = new Map();
    const seen = new Set();
    const rest = [];
    let command = '';
    let index = 0;
    for (; index < argv.length; index += 1) {
        const token = argv[index];
        if (token === '--') {
            rest.push(...argv.slice(index + 1));
            break;
        }
        if (!token.startsWith('--')) {
            if (command === '')
                command = token;
            else
                positional.push(token);
            continue;
        }
        const equals = token.indexOf('=');
        const name = (equals === -1 ? token.slice(2) : token.slice(2, equals));
        const inline = equals === -1 ? undefined : token.slice(equals + 1);
        if (REPEATABLE_FLAGS.has(name)) {
            const value = inline ?? argv[index + 1];
            if (value === undefined || value.length === 0 || (inline === undefined && value.startsWith('--'))) {
                throw new TugError('usage', `--${name} needs a value`);
            }
            if (inline === undefined)
                index += 1;
            const previous = flags.get(name);
            // These values are comma-free (ip:port literals), so the list can stay a flat flag.
            flags.set(name, typeof previous === 'string' ? `${previous},${value}` : value);
            continue;
        }
        if (seen.has(name))
            throw new TugError('usage', `--${name} is given more than once`);
        seen.add(name);
        if (inline !== undefined) {
            if (BOOLEAN_FLAGS.has(name)) {
                if (inline === 'true')
                    flags.set(name, true);
                else if (inline === 'false')
                    flags.set(name, false);
                else
                    throw new TugError('usage', `--${name} accepts only true or false`);
            }
            else {
                flags.set(name, inline);
            }
            continue;
        }
        const next = argv[index + 1];
        if (next !== undefined && !next.startsWith('--') && !BOOLEAN_FLAGS.has(name)) {
            flags.set(name, next);
            index += 1;
        }
        else {
            flags.set(name, true);
        }
    }
    return { command, positional, flags, rest };
}
function configOf(flags, hostsOnly = false) {
    const config = flags.get('config');
    const configDir = flags.get('config-dir');
    const options = {
        ...(typeof config === 'string' ? { config } : {}),
        ...(typeof configDir === 'string' ? { configDir } : {}),
    };
    try {
        return loadSessionConfig(process.cwd(), options).config;
    }
    catch (error) {
        if (hostsOnly && error instanceof TugError && error.code === 'config-missing') {
            try {
                return loadHostsOnlyConfig(process.cwd(), options);
            }
            catch {
                // Fall through to the original project message.
            }
        }
        throw error;
    }
}
/** Project config by default; `--scratch` gives a remote-only session space. */
function executionConfigOf(flags) {
    if (!flagSet(flags, 'scratch'))
        return configOf(flags);
    const configDir = flags.get('config-dir');
    return scratchConfig({
        seed: process.cwd(),
        directory: process.cwd(),
        ...(typeof configDir === 'string' ? { configDir } : {}),
    });
}
function cmdDefault(parsed) {
    const configDir = parsed.flags.get('config-dir');
    const options = typeof configDir === 'string' ? { configDir } : {};
    if (flagSet(parsed.flags, 'clear')) {
        const value = saveDefaults(null, options);
        if (flagSet(parsed.flags, 'json'))
            process.stdout.write(`${JSON.stringify(value)}\n`);
        else
            process.stdout.write('default workspace cleared\n');
        return;
    }
    const directory = parsed.positional[0];
    if (directory === undefined) {
        const value = loadDefaults(options);
        if (flagSet(parsed.flags, 'json'))
            process.stdout.write(`${JSON.stringify(value)}\n`);
        else if (value.directory)
            process.stdout.write(`${value.directory}\n`);
        return;
    }
    const value = saveDefaults(directory, options);
    if (flagSet(parsed.flags, 'json'))
        process.stdout.write(`${JSON.stringify(value)}\n`);
    else
        process.stdout.write(`default workspace ${value.directory}\n`);
}
function hostOf(config, flags, operation) {
    const alias = flags.get('host');
    if (typeof alias !== 'string')
        throw new TugError('usage', '--host <alias> is required');
    const host = config.hosts[alias];
    if (!host) {
        throw new TugError('usage', `unknown host ${JSON.stringify(alias)}`, { known: Object.keys(config.hosts).join(', ') });
    }
    if (operation !== undefined && !hostAllows(host, operation)) {
        throw new TugError('usage', `host ${JSON.stringify(alias)} is not allowed for ${operation}`);
    }
    return host;
}
function agentPath(flags) {
    const value = flags.get('agent-path') ?? agentPathOverride() ?? 'tug-agent';
    return String(value);
}
function connectOptions(host, flags) {
    return connectionOptionsFor(host.transport, agentPath(flags));
}
function tagsOf(flags) {
    const value = flags.get('tag');
    if (typeof value !== 'string')
        return [];
    return [...new Set(value.split(',').map((tag) => tag.trim()).filter(Boolean))];
}
async function cmdInit(parsed) {
    const host = parsed.flags.get('host');
    const ssh = parsed.flags.get('ssh');
    const node = parsed.flags.get('node');
    const configDir = parsed.flags.get('config-dir');
    const fromValue = parsed.flags.get('from');
    const requiresValue = parsed.flags.get('requires');
    const excludesValue = parsed.flags.get('excludes');
    const selfInit = fromValue !== undefined || requiresValue !== undefined || excludesValue !== undefined;
    if (host !== undefined && (typeof host !== 'string' || host.length === 0)) {
        throw new TugError('usage', '--host needs an alias');
    }
    if (fromValue !== undefined && (typeof fromValue !== 'string' || fromValue.length === 0)) {
        throw new TugError('usage', '--from needs a previous remote URL or a 32-hex project id');
    }
    if (requiresValue !== undefined && typeof requiresValue !== 'string') {
        throw new TugError('usage', '--requires needs a comma-separated tag list');
    }
    if (excludesValue !== undefined && typeof excludesValue !== 'string') {
        throw new TugError('usage', '--excludes needs a comma-separated pattern list; use --excludes "" for an empty list');
    }
    const requires = typeof requiresValue === 'string'
        ? [...new Set(requiresValue.split(',').map((value) => value.trim()).filter(Boolean))]
        : undefined;
    const excludes = typeof excludesValue === 'string'
        ? excludesValue.split(',').map((value) => value.trim()).filter(Boolean)
        : undefined;
    // The self-init form needs no target: it selects an existing registry host or follows the
    // registry. Registering or retargeting a host keeps the original --ssh/--node forms.
    if (!(ssh !== undefined || node !== undefined) || selfInit) {
        if (ssh !== undefined || node !== undefined) {
            throw new TugError('usage', '--from, --requires and --excludes create the project from the existing registry; they cannot be combined with --ssh or --node');
        }
        if (flagSet(parsed.flags, 'workspace-file')) {
            throw new TugError('usage', '--workspace-file is the legacy SSH-only form; it needs --ssh');
        }
        const unsupported = ['port', 'root', 'name', 'scope', 'tag', 'relay', 'addr'].filter((flag) => parsed.flags.has(flag));
        if (unsupported.length > 0) {
            throw new TugError('usage', `--${unsupported[0]} belongs to the host-registration form; use --host/--requires/--from/--excludes for self-init`);
        }
        if (typeof host !== 'string' && !selfInit) {
            throw new TugError('usage', 'init needs --host <alias>; add --ssh/--node to register a host, or --from/--requires/--excludes to create the project from the existing registry');
        }
        const documents = await createProjectFromRegistry(process.cwd(), {
            ...(typeof host === 'string' ? { hosts: [host] } : {}),
            ...(requires === undefined ? {} : { requires }),
            ...(excludes === undefined ? {} : { excludes }),
            ...(typeof fromValue === 'string' ? { from: fromValue } : {}),
            allowNameScope: flagSet(parsed.flags, 'force'),
            ...(typeof configDir === 'string' ? { configDir } : {}),
        });
        process.stdout.write(documents.created
            ? `wrote ${documents.projectFile}\n`
            : `${documents.projectFile} already exists\n`);
        return;
    }
    if (typeof host !== 'string' || host.length === 0) {
        throw new TugError('usage', 'init needs --host <alias>');
    }
    if (ssh !== undefined && node !== undefined) {
        throw new TugError('usage', 'init accepts either --ssh or --node, not both');
    }
    if (ssh === undefined && node === undefined) {
        throw new TugError('usage', 'init needs --host <alias> and --ssh <user@host> or --node <hex64>');
    }
    if (ssh !== undefined && typeof ssh !== 'string') {
        throw new TugError('usage', '--ssh needs a user@host value');
    }
    if (node !== undefined && typeof node !== 'string') {
        throw new TugError('usage', '--node needs a 64-character hex endpoint id');
    }
    const portValue = parsed.flags.get('port');
    const root = parsed.flags.get('root');
    const name = parsed.flags.get('name');
    const scopeValue = parsed.flags.get('scope');
    if (scopeValue !== undefined && scopeValue !== 'name' && scopeValue !== 'checkout') {
        throw new TugError('usage', '--scope must be name or checkout');
    }
    const relayValue = parsed.flags.get('relay');
    if (node !== undefined && portValue !== undefined) {
        throw new TugError('usage', '--port is only valid with --ssh; an iroh endpoint uses QUIC');
    }
    if (node === undefined && relayValue !== undefined) {
        throw new TugError('usage', '--relay needs --node');
    }
    if (relayValue !== undefined && typeof relayValue !== 'string') {
        throw new TugError('usage', '--relay needs n0, disabled or an http(s) URL');
    }
    const addrs = typeof parsed.flags.get('addr') === 'string'
        ? String(parsed.flags.get('addr')).split(',')
        : [];
    if (node === undefined && addrs.length > 0) {
        throw new TugError('usage', '--addr needs --node');
    }
    const tags = tagsOf(parsed.flags);
    if (flagSet(parsed.flags, 'workspace-file')) {
        if (typeof ssh !== 'string') {
            throw new TugError('usage', '--workspace-file is the legacy SSH-only form; it needs --ssh');
        }
        const file = path.join(configPaths(process.cwd()).workspaceRoot, WORKSPACE_FILE);
        if (fs.existsSync(file) && !flagSet(parsed.flags, 'force')) {
            throw new TugError('config-invalid', `${WORKSPACE_FILE} already exists`, { hint: 'pass --force to replace it' });
        }
        const workspaceName = typeof name === 'string' ? name : defaultWorkspaceName(process.cwd());
        const entry = { ssh };
        if (typeof portValue === 'string')
            entry.port = Number(portValue);
        if (typeof root === 'string')
            entry.root = root;
        if (tags.length > 0)
            entry.tags = tags;
        const config = { name: workspaceName, hosts: { [host]: entry }, excludes: [], env: {} };
        fs.writeFileSync(file, JSON.stringify(config, null, 2) + '\n', { mode: 0o600 });
        process.stdout.write(`wrote ${file}\n`);
        return;
    }
    const documents = initProjectConfig(process.cwd(), {
        alias: host,
        ...(typeof ssh === 'string' ? { ssh } : {}),
        ...(node !== undefined ? { node } : {}),
        ...(typeof relayValue === 'string' ? { relay: relayValue } : {}),
        ...(addrs.length > 0 ? { addrs } : {}),
        ...(typeof portValue === 'string' ? { port: Number(portValue) } : {}),
        ...(typeof root === 'string' ? { root } : {}),
        ...(typeof name === 'string' ? { name } : {}),
        ...(tags.length > 0 ? { tags } : {}),
        ...(typeof configDir === 'string' ? { configDir } : {}),
        ...(scopeValue === 'name' || scopeValue === 'checkout' ? { scope: scopeValue } : {}),
        force: flagSet(parsed.flags, 'force'),
    });
    process.stdout.write(`wrote ${documents.hostsFile}\n`);
    process.stdout.write(`wrote ${documents.projectFile}\n`);
}
async function cmdDoctor(parsed) {
    const config = configOf(parsed.flags);
    const alias = typeof parsed.flags.get('host') === 'string' ? String(parsed.flags.get('host')) : undefined;
    const aliases = alias ? [alias] : Object.keys(config.hosts);
    process.stdout.write(`node ${process.version}\n`);
    for (const name of aliases) {
        const host = config.hosts[name];
        if (!host)
            throw new TugError('usage', `unknown host ${name}`);
        const client = await connectSsh(host, connectOptions(host, parsed.flags));
        try {
            const info = (await client.request('doctor', {}));
            const agent = info.agent;
            process.stdout.write(`${name}: protocol ${info.protocol.major}, agent ${agent?.version}, state ${String(info.stateDir)}\n`);
        }
        finally {
            client.close();
        }
    }
}
async function cmdStatus(parsed) {
    const config = executionConfigOf(parsed.flags);
    const scratchTarget = flagSet(parsed.flags, 'scratch');
    const host = hostOf(config, parsed.flags, scratchTarget ? 'scratch' : 'workspace');
    const wantProcesses = flagSet(parsed.flags, 'processes');
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        const info = await status(client, config.name, host.root);
        let pool = null;
        let openedRoot;
        {
            try {
                const opened = await openWorkspaceReadOnly(client, config.name, host.root);
                openedRoot = opened.root;
            }
            catch {
                // Pool detail is optional; the status itself is still valid.
            }
            try {
                pool = await poolStatus(client, config.name, host.root);
            }
            catch {
                // Never fail status because replica.list failed.
            }
        }
        const summary = poolSummary({ supported: true, pool });
        let processes = null;
        if (wantProcesses) {
            if (scratchTarget) {
                processes = unavailableProcessReport('scratch has no replica pool');
            }
            else if (openedRoot === undefined) {
                processes = unavailableProcessReport('the workspace root is not readable');
            }
            else {
                processes = await inspectProcesses(client, {
                    workspaceId: config.name,
                    host,
                    root: openedRoot,
                    seed: process.cwd(),
                });
            }
        }
        if (flagSet(parsed.flags, 'json')) {
            process.stdout.write(JSON.stringify({
                ...info,
                poolSupported: summary.supported,
                maxReplicas: summary.maxReplicas,
                idleMs: summary.idleMs,
                replicas: summary.replicas,
                store: summary.store,
                ...(processes === null ? {} : { processes }),
            }, null, 2) + '\n');
        }
        else {
            process.stdout.write(`${workspaceLabel(config)}: generation ${info.generation} ${info.manifestDigest}${info.recovery ? ' RECOVERY' : ''}\n`);
            if (summary.supported && summary.label !== '')
                process.stdout.write(`pool: ${summary.label}\n`);
            if (processes !== null)
                printProcessReport(processes);
        }
    }
    finally {
        client.close();
    }
}
function printProcessReport(report) {
    if (!report.available) {
        process.stdout.write(`processes: unavailable (${report.reason ?? 'unknown'})\n`);
        return;
    }
    process.stdout.write(`processes: ${report.unclaimed.length} unclaimed, ${report.claimed.length} claimed, `
        + `${report.stale.length} stale, ${report.unknown.length} unknown`
        + `${report.truncated ? ' (truncated)' : ''}\n`);
    for (const row of report.unclaimed) {
        process.stdout.write(`  unclaimed pid ${row.pid} replica ${row.replicaId} ${row.path}\n`);
    }
}
async function cmdGc(parsed) {
    if (parsed.positional.length > 0) {
        throw new TugError('usage', `tug gc does not take positional arguments: ${parsed.positional.join(' ')}`);
    }
    const applyFlag = parsed.flags.get('apply');
    if (applyFlag !== undefined && applyFlag !== true) {
        throw new TugError('usage', '--apply is a boolean flag; it is never a fallback to dry-run');
    }
    const dryRun = applyFlag !== true;
    const minAgeFlag = parsed.flags.get('min-age');
    let minAgeMs;
    if (minAgeFlag !== undefined) {
        if (typeof minAgeFlag !== 'string' || minAgeFlag.length === 0) {
            throw new TugError('usage', '--min-age needs a duration value such as 30m, 1h or 7d');
        }
        try {
            minAgeMs = parseDurationMs(minAgeFlag);
        }
        catch (error) {
            throw new TugError('usage', error instanceof Error ? error.message : String(error));
        }
    }
    const config = configOf(parsed.flags);
    const host = hostOf(config, parsed.flags, 'workspace');
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        const result = await storeGc(client, {
            workspaceId: config.name,
            dryRun,
            ...(minAgeMs === undefined ? {} : { minAgeMs }),
        });
        if (flagSet(parsed.flags, 'json')) {
            process.stdout.write(JSON.stringify({ dryRun, minAgeMs: minAgeMs ?? null, ...result }, null, 2) + '\n');
            return;
        }
        const label = dryRun ? 'would delete' : 'deleted';
        process.stdout.write(`${workspaceLabel(config)}@${host.alias}: ${label} ${result.deletedBlobs} blob(s), ${result.deletedBytes} byte(s), ${result.deletedManifests} manifest(s)\n`);
        if (result.skipped)
            process.stdout.write(`skipped: ${result.reason ?? 'the store is locked'}\n`);
    }
    finally {
        client.close();
    }
}
async function cmdRecover(parsed) {
    const config = configOf(parsed.flags);
    const host = hostOf(config, parsed.flags, 'workspace');
    const acceptRoot = acceptRootDigestOf(parsed.flags);
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        let result;
        try {
            result = await recoverWorkspace(client, config.name, host.root, flagSet(parsed.flags, 'abort') ? 'abort' : 'recover', undefined, acceptRoot);
        }
        catch (error) {
            if (error instanceof AgentError && error.code === 'ROOT_MISMATCH') {
                const data = error.details;
                if (data.reaccept === true && typeof data.consentDigest === 'string') {
                    process.stderr.write(`  consent: tug recover --host ${host.alias} --accept-root ${data.consentDigest}\n`);
                }
            }
            throw error;
        }
        if (flagSet(parsed.flags, 'json')) {
            process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
            return;
        }
        const blocked = result.blocked ?? [];
        if (result.recovered) {
            process.stdout.write(`${workspaceLabel(config)}@${host.alias}: recovered generation ${result.generation ?? 'unknown'} ${result.manifestDigest ?? ''}\n`);
        }
        else if (result.state === 'READY' && blocked.length === 0) {
            process.stdout.write(`${workspaceLabel(config)}@${host.alias}: READY\n`);
            return;
        }
        else {
            process.stdout.write(`${workspaceLabel(config)}@${host.alias}: RECOVERY\n`);
        }
        for (const replica of blocked) {
            process.stdout.write(`  replica ${replica.replicaId}: ${replica.code}: ${replica.message}\n`);
            const digest = replica.data?.consentDigest;
            if (typeof digest === 'string') {
                const command = replica.replicaId === 0 && result.txnId !== undefined
                    ? `tug recover --host ${host.alias} --accept-root ${digest}`
                    : `tug sync --host ${host.alias} --apply --accept-root ${replica.replicaId}:${digest}`;
                process.stdout.write(`  consent: ${command}\n`);
            }
        }
    }
    finally {
        client.close();
    }
}
function excludesOf(config, flags) {
    const extra = flags.get('exclude');
    const additions = typeof extra === 'string'
        ? extra.split(',').map((value) => value.trim()).filter(Boolean)
        : [];
    return [...new Set([...config.excludes, ...additions])];
}
async function cmdSync(parsed) {
    const planFlag = parsed.flags.get('plan');
    const applyFlag = parsed.flags.get('apply');
    if ((planFlag !== undefined && planFlag !== true) || (applyFlag !== undefined && applyFlag !== true)) {
        throw new TugError('usage', '--plan and --apply are boolean flags');
    }
    const plan = planFlag === true;
    const apply = applyFlag === true;
    if (plan === apply) {
        throw new TugError('usage', 'sync needs exactly one of --plan or --apply');
    }
    const tokenFlag = parsed.flags.get('plan-token');
    if (tokenFlag !== undefined && (typeof tokenFlag !== 'string' || tokenFlag.length === 0)) {
        throw new TugError('usage', '--plan-token requires a token value');
    }
    if (plan && tokenFlag !== undefined) {
        throw new TugError('usage', '--plan-token is only valid with sync --apply');
    }
    if (parsed.flags.has('sync')) {
        throw new TugError('usage', 'tug sync uses --plan or --apply, not --sync');
    }
    if (parsed.positional.length > 0) {
        throw new TugError('usage', `tug sync does not take positional arguments: ${parsed.positional.join(' ')}`);
    }
    const config = configOf(parsed.flags);
    const host = hostOf(config, parsed.flags, 'workspace');
    const excludes = excludesOf(config, parsed.flags);
    const replica = replicaIdOf(parsed.flags);
    const acceptRoot = acceptRootOf(parsed.flags);
    if (acceptRoot !== undefined && replica !== undefined && replica !== acceptRoot.replicaId) {
        throw new TugError('usage', '--accept-root and --replica name different replicas');
    }
    if (acceptRoot !== undefined && (plan || typeof tokenFlag === 'string')) {
        throw new TugError('usage', 're-accept the root first, then plan and apply; --accept-root cannot be combined with --plan or --plan-token');
    }
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    const scanOptions = scanCacheOptionsFor();
    try {
        const result = await syncWorkspace(client, {
            workspaceId: config.name,
            source: config.dir,
            root: host.root,
            hostIdentity: endpointIdentity(host.transport),
            excludes,
            mode: plan ? 'plan' : 'apply',
            adopt: flagSet(parsed.flags, 'adopt'),
            owner: processOwner(),
            ...(replica === undefined ? {} : { preferReplica: replica }),
            ...(acceptRoot === undefined ? {} : { acceptRoot }),
            ...hostPolicy(host),
            ...(typeof tokenFlag === 'string' ? { planToken: tokenFlag } : {}),
            ...scanOptions,
        });
        process.stdout.write(`plan ${result.changes.length} change(s) ${result.planDigest}\n`);
        if (result.planToken)
            process.stdout.write(`plan-token ${result.planToken}\n`);
        for (const change of result.changes.slice(0, 50)) {
            process.stdout.write(`  ${change.action.padEnd(7)} ${change.path}\n`);
        }
        if (result.ownershipRequired) {
            process.stdout.write(`ownership required: ${result.foreign.length} foreign path(s)\n`);
        }
        for (const entry of result.foreign.slice(0, 50)) {
            process.stdout.write(`  ${entry.action.padEnd(9)} ${entry.path}\n`);
        }
        for (const skipped of result.sweepSkipped ?? []) {
            process.stdout.write(`  skipped   ${skipped.path} (${skipped.reason})\n`);
        }
        printSourceReport(result.source);
        if (result.generation !== undefined) {
            process.stdout.write(`generation ${result.generation} ${result.manifestDigest}\n`);
        }
    }
    finally {
        client.close();
    }
}
function printSourceReport(source) {
    if (source.specialModeBits.count > 0) {
        const sample = source.specialModeBits.sample.join(', ');
        process.stdout.write(`warning: ${source.specialModeBits.count} source path(s) carry special mode bits and are replicated without them${sample ? `: ${sample}` : ''}\n`);
    }
    if (source.unrepresentable.count > 0) {
        const sample = source.unrepresentable.sample.map((entry) => `${entry.path} (${entry.kind})`).join(', ');
        process.stdout.write(`warning: ${source.unrepresentable.count} source path(s) cannot be represented and are not replicated${sample ? `: ${sample}` : ''}\n`);
    }
}
function envOf(flags) {
    const env = {};
    const envFlag = flags.get('env');
    if (typeof envFlag === 'string') {
        for (const pair of envFlag.split(',')) {
            const [key, ...rest] = pair.split('=');
            if (key)
                env[key] = rest.join('=');
        }
    }
    return env;
}
function timeoutMsOf(flags) {
    const timeout = flags.get('timeout');
    return typeof timeout === 'string' ? Number(timeout) * 1000 : undefined;
}
function replicaIdOf(flags) {
    const value = flags.get('replica');
    if (value === undefined)
        return undefined;
    if (typeof value !== 'string' || !/^\d+$/.test(value)) {
        throw new TugError('usage', '--replica needs a non-negative integer');
    }
    return Number(value);
}
const CONSENT_DIGEST = /^sha256:[0-9a-f]{64}$/;
function acceptRootOf(flags) {
    const value = flags.get('accept-root');
    if (value === undefined)
        return undefined;
    if (typeof value !== 'string') {
        throw new TugError('usage', '--accept-root needs <replicaId>:sha256:<hex>');
    }
    const separator = value.indexOf(':');
    const replica = separator < 0 ? '' : value.slice(0, separator);
    const digest = separator < 0 ? '' : value.slice(separator + 1);
    if (!/^\d+$/.test(replica) || !CONSENT_DIGEST.test(digest)) {
        throw new TugError('usage', '--accept-root needs <replicaId>:sha256:<hex>');
    }
    return { replicaId: Number(replica), consentDigest: digest };
}
function acceptRootDigestOf(flags) {
    const value = flags.get('accept-root');
    if (value === undefined)
        return undefined;
    if (typeof value !== 'string' || !CONSENT_DIGEST.test(value)) {
        throw new TugError('usage', '--accept-root needs sha256:<hex>');
    }
    return value;
}
async function cmdRun(parsed) {
    const planFlag = parsed.flags.get('plan');
    const applyFlag = parsed.flags.get('apply');
    if ((planFlag !== undefined && planFlag !== true) || (applyFlag !== undefined && applyFlag !== true)) {
        throw new TugError('usage', '--plan and --apply are boolean flags');
    }
    if (planFlag && applyFlag) {
        throw new TugError('usage', '--plan and --apply are mutually exclusive');
    }
    if (parsed.flags.has('plan-token')) {
        throw new TugError('usage', '--plan-token is only valid for tug sync --apply');
    }
    const syncFlag = parsed.flags.get('sync');
    if (syncFlag !== undefined && syncFlag !== 'auto' && syncFlag !== 'never' && syncFlag !== 'plan' && syncFlag !== 'apply') {
        throw new TugError('usage', '--sync must be one of auto, never, plan or apply');
    }
    if (syncFlag !== undefined && (planFlag === true || applyFlag === true)) {
        throw new TugError('usage', 'use either --sync or --plan/--apply, not both');
    }
    const config = executionConfigOf(parsed.flags);
    const host = selectHost(config, {
        ...(typeof parsed.flags.get('host') === 'string' ? { host: String(parsed.flags.get('host')) } : {}),
        tags: tagsOf(parsed.flags),
        operation: flagSet(parsed.flags, 'scratch') ? 'scratch' : 'workspace',
    });
    const argv = parsed.rest.length > 0 ? parsed.rest : parsed.positional;
    if (argv.length === 0)
        throw new TugError('usage', 'run needs a command after --');
    const sync = syncFlag === 'never' || syncFlag === 'plan' || syncFlag === 'apply'
        ? syncFlag
        : planFlag === true
            ? 'plan'
            : applyFlag === true
                ? 'apply'
                : 'auto';
    if (flagSet(parsed.flags, 'scratch') && (sync === 'plan' || sync === 'apply')) {
        throw new TugError('usage', '--scratch has no source tree; sync=plan/apply requires a project workspace');
    }
    if (flagSet(parsed.flags, 'adopt')) {
        throw new TugError('usage', '--adopt is only valid for tug sync --apply');
    }
    const additions = flagSet(parsed.flags, 'scratch')
        ? []
        : excludesOf(config, parsed.flags).filter((pattern) => !config.excludes.includes(pattern));
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    const timings = new PhaseTimings();
    const scanOptions = flagSet(parsed.flags, 'scratch') || sync === 'never' ? {} : scanCacheOptionsFor();
    try {
        const result = flagSet(parsed.flags, 'scratch')
            ? await execCommand(client, {
                workspaceId: config.name,
                root: host.root,
                argv,
                cwd: typeof parsed.flags.get('cwd') === 'string' ? String(parsed.flags.get('cwd')) : undefined,
                env: envOf(parsed.flags),
                timeoutMs: timeoutMsOf(parsed.flags),
                owner: processOwner(),
                ...hostPolicy(host),
                timings,
                unmanaged: true,
            }).then((exec) => ({ state: exec.state, sync: null, exec, replicaId: exec.replicaId }))
            : await runWorkspace(client, config, host, {
                argv,
                cwd: typeof parsed.flags.get('cwd') === 'string' ? String(parsed.flags.get('cwd')) : undefined,
                env: envOf(parsed.flags),
                timeoutMs: timeoutMsOf(parsed.flags),
                sync,
                excludes: additions,
                owner: processOwner(),
                ...hostPolicy(host),
                timings,
                ...scanOptions,
            });
        timings.finish();
        const phaseTimings = timings.snapshot();
        const scanStats = 'scan' in result ? result.scan : emptyScanStats();
        if (flagSet(parsed.flags, 'json')) {
            process.stdout.write(`${JSON.stringify({
                host: host.alias,
                state: result.state,
                sync: result.sync,
                jobId: result.exec?.jobId ?? null,
                replicaId: result.replicaId ?? result.exec?.replicaId ?? null,
                exitCode: result.exec?.exitCode ?? null,
                signal: result.exec?.signal ?? null,
                timings: phaseTimings,
                scan: scanStats,
            }, null, 2)}\n`);
        }
        else if (result.state === 'sync-required' || result.state === 'sync-planned') {
            process.stdout.write(`${result.state === 'sync-required' ? 'sync required' : 'plan'}: ${result.sync?.changes ?? 0} change(s)\n`);
            if (result.sync?.planToken)
                process.stdout.write(`plan-token ${result.sync.planToken}\n`);
            for (const change of result.sync?.items.slice(0, 50) ?? []) {
                process.stdout.write(`  ${change.action.padEnd(7)} ${change.path}\n`);
            }
        }
        else if (result.exec) {
            process.stdout.write(result.exec.stdout);
            process.stderr.write(result.exec.stderr);
            if (result.replicaId !== undefined)
                process.stderr.write(`replica ${result.replicaId}\n`);
        }
        emitTimings(phaseTimings, scanStats);
        if (result.state === 'sync-required') {
            process.exitCode = 6;
        }
        else if (result.exec) {
            process.exitCode = result.exec.exitCode ?? 1;
        }
    }
    finally {
        client.close();
    }
}
function cmdHosts(parsed) {
    const config = flagSet(parsed.flags, 'scratch') ? executionConfigOf(parsed.flags) : configOf(parsed.flags, true);
    const tags = tagsOf(parsed.flags);
    const views = hostViews(config);
    let selected = null;
    if (tags.length > 0) {
        try {
            selected = selectHost(config, {
                tags,
                operation: flagSet(parsed.flags, 'scratch') ? 'scratch' : 'workspace',
            }).alias;
        }
        catch {
            selected = null;
        }
    }
    if (flagSet(parsed.flags, 'json')) {
        process.stdout.write(`${JSON.stringify({ workspace: workspaceLabel(config), hosts: views, selected }, null, 2)}\n`);
        return;
    }
    for (const view of views) {
        process.stdout.write(`${view.alias}\t${view.tagsLabel}\n`);
    }
    if (selected)
        process.stdout.write(`selected\t${selected}\n`);
    if (tags.length > 0 && !selected)
        process.exitCode = 2;
}
async function cmdExec(parsed) {
    const config = executionConfigOf(parsed.flags);
    const host = hostOf(config, parsed.flags, flagSet(parsed.flags, 'scratch') ? 'scratch' : 'workspace');
    const argv = parsed.rest.length > 0 ? parsed.rest : parsed.positional;
    if (argv.length === 0)
        throw new TugError('usage', 'exec needs a command after --');
    const env = envOf(parsed.flags);
    const timeoutMs = timeoutMsOf(parsed.flags);
    const cwd = typeof parsed.flags.get('cwd') === 'string' ? String(parsed.flags.get('cwd')) : undefined;
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        const result = flagSet(parsed.flags, 'scratch')
            ? await execCommand(client, {
                workspaceId: config.name,
                root: host.root,
                argv,
                cwd,
                env,
                timeoutMs,
                owner: processOwner(),
                ...hostPolicy(host),
                unmanaged: true,
            })
            : (await runWorkspace(client, config, host, {
                argv,
                cwd,
                env,
                timeoutMs,
                sync: 'never',
                owner: processOwner(),
                ...hostPolicy(host),
            })).exec;
        process.stdout.write(result.stdout);
        process.stderr.write(result.stderr);
        if (result.replicaId !== undefined)
            process.stderr.write(`replica ${result.replicaId}\n`);
        if (flagSet(parsed.flags, 'json')) {
            process.stdout.write(JSON.stringify({
                jobId: result.jobId,
                replicaId: result.replicaId ?? null,
                generation: result.generation ?? null,
                manifestDigest: result.manifestDigest ?? null,
                state: result.state,
                exitCode: result.exitCode,
            }, null, 2) + '\n');
        }
        process.exitCode = result.exitCode ?? 1;
    }
    finally {
        client.close();
    }
}
async function cmdFetch(parsed) {
    const config = executionConfigOf(parsed.flags);
    const host = hostOf(config, parsed.flags, 'transfer');
    const dest = parsed.flags.get('dest');
    if (typeof dest !== 'string')
        throw new TugError('usage', '--dest <dir> is required');
    const artifact = parsed.rest[0] ?? parsed.positional[0];
    if (!artifact)
        throw new TugError('usage', 'fetch needs an artifact path');
    const replicaId = replicaIdOf(parsed.flags);
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        const result = await downloadFile(client, {
            workspaceId: config.name,
            root: host.root,
            path: artifact,
            dest: path.join(dest, path.basename(artifact)),
            overwrite: flagSet(parsed.flags, 'overwrite'),
            unmanaged: flagSet(parsed.flags, 'scratch'),
            ...(replicaId === undefined ? {} : { replicaId }),
        });
        process.stdout.write(`fetched ${result.file} (${result.bytes} bytes) ${result.digest}${result.replicaId === undefined ? '' : ` from replica ${result.replicaId}`}\n`);
    }
    finally {
        client.close();
    }
}
async function cmdUpload(parsed) {
    const source = parsed.positional[0] ?? parsed.rest[0];
    const remote = parsed.flags.get('to');
    if (!source || typeof remote !== 'string') {
        throw new TugError('usage', 'upload needs <local-path> and --to <remote-path>');
    }
    // Uploads always land in the private scratch space, never in a replica root.
    const configDir = parsed.flags.get('config-dir');
    const config = scratchConfig({
        seed: process.cwd(),
        directory: process.cwd(),
        ...(typeof configDir === 'string' ? { configDir } : {}),
    });
    const host = hostOf(config, parsed.flags, 'transfer');
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        const result = await uploadFile(client, {
            workspaceId: config.name,
            root: host.root,
            path: remote,
            source: path.resolve(source),
            overwrite: flagSet(parsed.flags, 'overwrite'),
            unmanaged: true,
        });
        process.stdout.write(`uploaded ${source} -> ${remote} (${result.bytes} bytes) ${result.digest}\n`);
    }
    finally {
        client.close();
    }
}
async function cmdDownload(parsed) {
    const remote = parsed.positional[0] ?? parsed.rest[0];
    const dest = parsed.flags.get('dest');
    if (!remote || typeof dest !== 'string') {
        throw new TugError('usage', 'download needs <remote-path> and --dest <local-path>');
    }
    const replicaId = replicaIdOf(parsed.flags);
    const config = executionConfigOf(parsed.flags);
    const host = hostOf(config, parsed.flags, 'transfer');
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        const result = await downloadFile(client, {
            workspaceId: config.name,
            root: host.root,
            path: remote,
            dest: path.resolve(dest),
            overwrite: flagSet(parsed.flags, 'overwrite'),
            unmanaged: flagSet(parsed.flags, 'scratch'),
            ...(replicaId === undefined ? {} : { replicaId }),
        });
        process.stdout.write(`downloaded ${remote} -> ${result.file} (${result.bytes} bytes) ${result.digest}${result.replicaId === undefined ? '' : ` from replica ${result.replicaId}`}\n`);
    }
    finally {
        client.close();
    }
}
function printWorkspaceEntry(entry, sizes) {
    const root = entry.root ?? '-';
    process.stdout.write(`${entry.workspaceId}\t${entry.kind}\t${entry.state}\t${entry.origin ?? '-'}\t${entry.replicas.length}\t${root}\n`);
    if (entry.retained)
        process.stdout.write(`  retained: ${entry.retained.code}: ${entry.retained.message}\n`);
    if (entry.error)
        process.stdout.write(`  error: ${entry.error}\n`);
    if (sizes && entry.size) {
        process.stdout.write(`  size: ${entry.size.bytes} bytes in ${entry.size.entries} entries${entry.size.complete ? '' : ' (partial)'}\n`);
        for (const replica of entry.replicas) {
            if (replica.size) {
                process.stdout.write(`  replica ${replica.replicaId} size: ${replica.size.bytes} bytes in ${replica.size.entries} entries${replica.size.complete ? '' : ' (partial)'}\n`);
            }
        }
    }
}
async function cmdWorkspacesList(parsed) {
    if (parsed.positional.length > 1) {
        throw new TugError('usage', `tug workspaces list does not take positionals: ${parsed.positional.slice(1).join(' ')}`);
    }
    const config = configOf(parsed.flags, true);
    const host = hostOf(config, parsed.flags, 'workspace');
    const sizes = flagSet(parsed.flags, 'sizes');
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        const result = await listWorkspaces(client, { sizes });
        if (flagSet(parsed.flags, 'json')) {
            process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
            return;
        }
        if (result.workspaces.length === 0) {
            process.stdout.write('no workspaces\n');
            return;
        }
        process.stdout.write('workspace\tkind\tstate\torigin\treplicas\troot\n');
        for (const entry of result.workspaces)
            printWorkspaceEntry(entry, sizes);
    }
    finally {
        client.close();
    }
}
function printRemovePlan(plan, host) {
    process.stdout.write(`workspace ${plan.workspaceId} on ${host}: ${plan.dryRun ? 'plan' : 'removal'}\n`);
    if (plan.stateDir)
        process.stdout.write(`  state dir ${plan.stateDir}\n`);
    for (const replica of plan.replicas ?? []) {
        process.stdout.write(`  replica ${replica.replicaId}: ${replica.state} ${replica.root}${replica.reason ? ` (${replica.reason})` : ''}\n`);
    }
    if (plan.rootKept !== undefined)
        process.stdout.write(`  root ${plan.rootKept ? 'kept' : 'deleted'}\n`);
    if (plan.rootIdentity)
        process.stdout.write(`  root identity: ${plan.rootIdentity}\n`);
    for (const retained of plan.retained ?? []) {
        process.stdout.write(`  retained replica ${retained.replicaId}: ${retained.reason} ${retained.root}\n`);
    }
    if (plan.deletedBytes !== undefined)
        process.stdout.write(`  ${plan.dryRun ? 'planned' : 'deleted'} bytes: ${plan.deletedBytes}\n`);
    for (const remain of plan.remains ?? [])
        process.stdout.write(`  remains: ${remain.path} (${remain.error})\n`);
}
async function cmdWorkspacesRemove(parsed) {
    if (parsed.positional.length !== 2) {
        throw new TugError('usage', 'tug workspaces remove needs exactly one workspace id: tug workspaces remove <workspaceId> --host <alias>');
    }
    if (parsed.flags.has('dry-run')) {
        throw new TugError('usage', 'tug workspaces remove plans by default; --yes is the only execution switch');
    }
    const id = parsed.positional[1];
    if (id === undefined) {
        throw new TugError('usage', 'tug workspaces remove needs exactly one workspace id: tug workspaces remove <workspaceId> --host <alias>');
    }
    const config = configOf(parsed.flags, true);
    const host = hostOf(config, parsed.flags, 'workspace');
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        const listed = await listWorkspaces(client);
        const target = listed.workspaces.find((entry) => entry.workspaceId === id);
        const root = target?.root ?? undefined;
        const expectUnknown = target === undefined;
        // Always call the agent: an unregistered id may still have a crash tombstone to collect. The
        // precondition refuses a registration that appeared after the list.
        const plan = await removeWorkspace(client, id, root, true, expectUnknown);
        const planUnknown = plan.removed === false && plan.reason === 'unknown';
        if (flagSet(parsed.flags, 'json') && !flagSet(parsed.flags, 'yes')) {
            process.stdout.write(`${JSON.stringify(plan, null, 2)}\n`);
            return;
        }
        if (!flagSet(parsed.flags, 'json') && !planUnknown)
            printRemovePlan(plan, host.alias);
        if (!flagSet(parsed.flags, 'yes')) {
            if (!flagSet(parsed.flags, 'json')) {
                process.stdout.write(planUnknown
                    ? `workspace ${id}: unknown\n`
                    : 'not removed; run again with --yes to delete exactly this plan\n');
            }
            return;
        }
        const applied = await removeWorkspace(client, id, root, false, expectUnknown);
        if (flagSet(parsed.flags, 'json')) {
            process.stdout.write(`${JSON.stringify(applied, null, 2)}\n`);
        }
        else if (applied.removed === false && applied.reason === 'unknown') {
            process.stdout.write(`workspace ${id}: unknown\n`);
        }
        else {
            printRemovePlan(applied, host.alias);
            process.stdout.write(`workspace ${id}: ${applied.removed ? 'removed' : 'not fully removed'}${applied.rootKept ? '; root kept' : '; root deleted'}\n`);
        }
    }
    finally {
        client.close();
    }
}
/**
 * `tug workspaces evict` plans one derived replica's removal and only executes with --yes. The
 * root comes from the live list, so the agent compares its stored root with the same value the
 * operator saw. A plan that reports nothing to evict is still a plan; --yes turns that into a
 * non-zero exit because the replica was not removed.
 */
async function cmdWorkspacesEvict(parsed) {
    if (parsed.positional.length !== 2) {
        throw new TugError('usage', 'tug workspaces evict needs exactly one workspace id: tug workspaces evict <workspaceId> --replica <k> --host <alias>');
    }
    if (parsed.flags.has('dry-run')) {
        throw new TugError('usage', 'tug workspaces evict plans by default; --yes is the only execution switch');
    }
    const id = parsed.positional[1];
    if (id === undefined) {
        throw new TugError('usage', 'tug workspaces evict needs exactly one workspace id: tug workspaces evict <workspaceId> --replica <k> --host <alias>');
    }
    const replicaId = replicaIdOf(parsed.flags);
    if (replicaId === undefined || replicaId === 0) {
        throw new TugError('usage', 'tug workspaces evict needs --replica <k> with k >= 1; replica 0 is never evicted');
    }
    const config = configOf(parsed.flags, true);
    const host = hostOf(config, parsed.flags, 'workspace');
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    try {
        const listed = await listWorkspaces(client);
        const target = listed.workspaces.find((entry) => entry.workspaceId === id);
        if (!target?.root) {
            throw new TugError('replica-missing', `workspace ${id} is not registered on ${host.alias}`);
        }
        const root = target.root;
        const plan = await evictReplica(client, id, root, replicaId, true);
        if (flagSet(parsed.flags, 'json') && !flagSet(parsed.flags, 'yes')) {
            process.stdout.write(`${JSON.stringify(plan, null, 2)}\n`);
            return;
        }
        if (!flagSet(parsed.flags, 'json')) {
            process.stdout.write(`replica ${replicaId} of ${id} on ${host.alias}: ${plan.wouldEvict ? 'would evict' : 'not evicted'}\n`);
            process.stdout.write(`  root ${plan.root}\n`);
            if (plan.reason)
                process.stdout.write(`  reason: ${plan.reason}\n`);
            if (plan.deletedBytes !== undefined)
                process.stdout.write(`  planned bytes: ${plan.deletedBytes}\n`);
        }
        if (!flagSet(parsed.flags, 'yes')) {
            if (!flagSet(parsed.flags, 'json')) {
                process.stdout.write(plan.wouldEvict
                    ? 'nothing evicted yet; run again with --yes to delete exactly this replica\n'
                    : 'nothing was evicted\n');
            }
            return;
        }
        const applied = await evictReplica(client, id, root, replicaId, false);
        if (flagSet(parsed.flags, 'json')) {
            process.stdout.write(`${JSON.stringify(applied, null, 2)}\n`);
        }
        else {
            process.stdout.write(`replica ${replicaId} of ${id} on ${host.alias}: ${applied.evicted ? 'evicted' : 'not evicted'}\n`);
            process.stdout.write(`  root ${applied.root}\n`);
            if (applied.reason)
                process.stdout.write(`  reason: ${applied.reason}\n`);
            if (applied.deletedBytes !== undefined)
                process.stdout.write(`  deleted bytes: ${applied.deletedBytes}\n`);
            for (const remain of applied.remains ?? [])
                process.stdout.write(`  remains: ${remain.path} (${remain.error})\n`);
        }
        if (!applied.evicted) {
            throw new TugError('replica-stale', `replica ${replicaId} of ${id} was not evicted${applied.reason ? `: ${applied.reason}` : ''}`);
        }
    }
    finally {
        client.close();
    }
}
/**
 * `tug workspaces own` plans, shows the foreign paths, and only then — with `--yes` — commits
 * the grant. The list is never skipped: a grant is consent to the exact set the plan reported.
 */
async function cmdWorkspaces(parsed) {
    const subcommand = parsed.positional[0];
    if (subcommand === 'list') {
        await cmdWorkspacesList(parsed);
        return;
    }
    if (subcommand === 'remove') {
        await cmdWorkspacesRemove(parsed);
        return;
    }
    if (subcommand === 'evict') {
        await cmdWorkspacesEvict(parsed);
        return;
    }
    if (subcommand !== 'own') {
        throw new TugError('usage', 'workspaces supports the list, remove, evict and own subcommands');
    }
    if (parsed.positional.length > 1) {
        throw new TugError('usage', `tug workspaces own does not take positionals: ${parsed.positional.slice(1).join(' ')}`);
    }
    const config = configOf(parsed.flags);
    const host = hostOf(config, parsed.flags, 'workspace');
    const excludes = excludesOf(config, parsed.flags);
    const replica = replicaIdOf(parsed.flags);
    const client = await connectSsh(host, connectOptions(host, parsed.flags));
    const scanOptions = scanCacheOptionsFor();
    try {
        const plan = await syncWorkspace(client, {
            workspaceId: config.name,
            source: config.dir,
            root: host.root,
            hostIdentity: endpointIdentity(host.transport),
            excludes,
            mode: 'plan',
            owner: processOwner(),
            ...hostPolicy(host),
            ...(replica === undefined ? {} : { preferReplica: replica }),
            ...scanOptions,
        });
        const granted = flagSet(parsed.flags, 'yes');
        if (flagSet(parsed.flags, 'json')) {
            process.stdout.write(`${JSON.stringify({
                workspace: workspaceLabel(config),
                host: host.alias,
                foreign: plan.foreign,
                foreignDigest: plan.foreignDigest ?? null,
                ownershipRequired: plan.ownershipRequired,
                granted: granted && plan.ownershipRequired && plan.foreign.length > 0,
            }, null, 2)}\n`);
        }
        else {
            process.stdout.write(`foreign ${plan.foreign.length} path(s)${plan.ownershipRequired ? ' need a grant' : ' (no grant required)'}\n`);
            for (const entry of plan.foreign.slice(0, 200)) {
                process.stdout.write(`  ${entry.action.padEnd(9)} ${entry.path}\n`);
            }
            if (plan.foreign.length > 200)
                process.stdout.write(`  … ${plan.foreign.length - 200} more\n`);
        }
        if (!plan.ownershipRequired || plan.foreign.length === 0) {
            return;
        }
        if (!granted) {
            if (!flagSet(parsed.flags, 'json')) {
                process.stdout.write('not granted; run again with --yes to grant exactly this list\n');
            }
            return;
        }
        const applied = await syncWorkspace(client, {
            workspaceId: config.name,
            source: config.dir,
            root: host.root,
            hostIdentity: endpointIdentity(host.transport),
            excludes,
            mode: 'apply',
            owner: processOwner(),
            grantOwnership: true,
            ...hostPolicy(host),
            ...(plan.planToken === undefined ? {} : { planToken: plan.planToken }),
            ...(replica === undefined ? {} : { preferReplica: replica }),
            ...scanOptions,
        });
        if (!flagSet(parsed.flags, 'json')) {
            for (const skipped of applied.sweepSkipped ?? []) {
                process.stdout.write(`  skipped   ${skipped.path} (${skipped.reason})\n`);
            }
            process.stdout.write(`granted; generation ${applied.generation} ${applied.manifestDigest}\n`);
        }
    }
    finally {
        client.close();
    }
}
function printHelp() {
    process.stdout.write([
        'tug — run work on a machine that has the cores',
        '',
        'usage:',
        '  tug init --host <alias> --ssh <user@host> [--port N] [--root PATH] [--name NAME] [--scope name|checkout] [--tag a,b] [--force]',
        '  tug init --host <alias> --node <hex64> [--relay n0|disabled|https://...] [--addr ip:port]...',
        '             [--root PATH] [--name NAME] [--scope name|checkout] [--tag a,b] [--force]',
        '  tug init [--host <existing alias>] [--requires a,b] [--from URL|project-id] [--excludes pat,pat] [--force]',
        '               selects from the existing host registry; a fresh project needs --excludes (or --from)',
        '               writes $XDG_CONFIG_HOME/tug/ (use --workspace-file for a repository workspace file)',
        '  tug default [<project-dir>] [--clear] [--json]',
        '               set/show the workspace used by projectless chats',
        '  tug doctor [--host <alias>] [--agent-path PATH]',
        '  tug hosts [--tag a,b] [--json]',
        '  tug status --host <alias> [--processes] [--json]',
        '               --processes scans /proc and reports processes in replicas without a held claim',
        '  tug recover --host <alias> [--abort] [--accept-root sha256:...] [--json]',
        '               accept an unverifiable replica-0 root explicitly; the digest comes from status/recover output',
        '  tug gc --host <alias> [--apply] [--min-age <duration>] [--json]',
        '  tug workspaces list --host <alias> [--sizes] [--json]',
        '               lists managed and scratch workspaces on the host',
        '  tug workspaces remove <workspaceId> --host <alias> [--yes] [--json]',
        '               plans the removal; --yes re-plans on the agent, whose execution plan is authoritative',
        '  tug workspaces evict <workspaceId> --replica <k> --host <alias> [--yes] [--json]',
        '               plans one derived replica eviction; --yes re-checks and evicts it',
        '  tug workspaces own --host <alias> [--replica N] [--exclude pat,pat] [--yes] [--json]',
        '               plans, lists the foreign paths, and grants them only with --yes',
        '  tug sync --host <alias> (--plan | --apply) [--exclude pat,pat] [--adopt] [--replica N] [--accept-root N:sha256:...]',
        '               --accept-root accepts an unverifiable root for the preferred replica',
        '  tug run [--host <alias|auto>] [--tag a,b] [--cwd P] [--env K=V,...] [--timeout SEC]',
        '            [--sync auto|never|plan|apply] [--exclude pat,pat] [--scratch] [--json] -- <command…>',
        '  tug exec --host <alias> [--cwd P] [--env K=V,...] [--timeout SEC] [--scratch] [--json] -- <command…>',
        '  tug fetch --host <alias> --dest <dir> [--replica N] [--overwrite] [--scratch] -- <path>',
        '  tug upload <local-path> --host <alias> --to <remote-path> [--scratch] [--overwrite]',
        '  tug download <remote-path> --host <alias> --dest <local-path> [--replica N] [--scratch] [--overwrite]',
        '  all commands accept --config-dir <dir>; --scratch uses a private remote-only session space',
        '',
    ].join('\n'));
}
//# sourceMappingURL=cli.js.map