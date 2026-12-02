/** Tug configuration: global host registry plus project-scoped workspace selection.
 *
 * The legacy workspace-file shape is still accepted, but `tug init` no longer writes it.
 * Host definitions are machine/user configuration. A project only selects aliases and
 * carries its own excludes and optional remote-root overrides.
 */

import crypto from 'node:crypto';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { TugError } from './errors.js';
import { LEGACY_ROOT_BASE, LEGACY_WORKSPACE_FILE, WORKSPACE_FILE, configDirOverride } from './migrate.js';
import { assertAlias, assertRemoteRoot, assertSshTarget, assertTag, assertWorkspaceName } from './paths.js';
import {
  endpointFields,
  endpointIdentity,
  normalizeIrohAddr,
  normalizeIrohNodeId,
  normalizeIrohRelay,
} from './protocol/transport.js';
import type { HostTransport, IrohTransport } from './protocol/transport.js';

const LEGACY_KEYS = new Set(['name', 'hosts', 'excludes', 'env', 'shell']);
const LEGACY_HOST_KEYS = new Set(['ssh', 'port', 'root', 'tags', 'maxReplicas', 'replicaIdleHours']);
const HOST_REGISTRY_KEYS = new Set(['version', 'hosts']);
const HOST_ENTRY_KEYS = new Set(['ssh', 'port', 'transport', 'tags', 'allow', 'maxReplicas', 'replicaIdleHours']);
const IROH_KEYS = new Set(['kind', 'nodeId', 'relay', 'addrs']);
const PROJECT_KEYS = new Set(['version', 'name', 'scope', 'hosts', 'requires', 'roots', 'rootBase', 'excludes', 'env', 'shell']);
const DEFAULTS_KEYS = new Set(['version', 'directory']);
const SHELLS = new Set(['bash', 'sh', 'dash', 'zsh']);
const CONFIG_VERSION = 1;
export const DEFAULT_MAX_REPLICAS = 4;
export const MAX_REPLICAS_CAP = 16;
export const DEFAULT_REPLICA_IDLE_HOURS = 168;
export const MAX_REPLICA_IDLE_HOURS = 8760;

export function workspaceLabel(config: Pick<WorkspaceConfig, 'name' | 'label'>): string {
  return config.label ?? config.name;
}

export interface HostConfig {
  readonly alias: string;
  readonly transport: HostTransport;
  readonly root: string;
  readonly tags: readonly string[];
  readonly allow?: readonly HostOperation[];
  /** Maximum pool size; `replica.claim` refuses to create beyond it. */
  readonly maxReplicas: number;
  /** Default eviction age for idle derived replicas. */
  readonly replicaIdleHours: number;
}

interface HostTargetEntry {
  readonly ssh?: string;
  readonly port?: number;
  readonly transport?: IrohTransport;
  readonly tags?: readonly string[];
  readonly allow?: readonly HostOperation[];
  readonly maxReplicas?: number;
  readonly replicaIdleHours?: number;
}

function resolveHost(alias: string, entry: HostTargetEntry, root: string): HostConfig {
  let transport: HostTransport;
  if (entry.transport !== undefined) {
    transport = entry.transport;
  } else {
    if (entry.ssh === undefined) throw new TugError('config-invalid', `host ${JSON.stringify(alias)} needs ssh or transport`);
    transport = { kind: 'ssh', ssh: entry.ssh, port: entry.port ?? 22 };
  }
  return {
    alias,
    transport,
    root,
    tags: entry.tags ?? [],
    ...(entry.allow === undefined ? {} : { allow: entry.allow }),
    maxReplicas: entry.maxReplicas ?? DEFAULT_MAX_REPLICAS,
    replicaIdleHours: entry.replicaIdleHours ?? DEFAULT_REPLICA_IDLE_HOURS,
  };
}

export function hostAllows(host: Pick<HostConfig, 'allow'>, operation: HostOperation): boolean {
  return host.allow === undefined || host.allow.includes(operation);
}

export interface ExcludeMatcher {
  matches(relPath: string, isDir: boolean): boolean;
}

export type Shell = 'bash' | 'sh' | 'dash' | 'zsh';
export type HostOperation = 'workspace' | 'scratch' | 'transfer';
const HOST_OPERATIONS: readonly HostOperation[] = ['workspace', 'scratch', 'transfer'];

export interface WorkspaceConfig {
  readonly name: string;
  readonly label?: string;
  readonly dir: string;
  readonly file: string;
  readonly hosts: Readonly<Record<string, HostConfig>>;
  readonly excludes: readonly string[];
  readonly env: Readonly<Record<string, string>>;
  readonly shell: Shell;
  readonly projectId?: string;
  /** Where this effective workspace came from; shown to the model and the panel. */
  readonly source?: 'legacy' | 'project' | 'default' | 'scratch';
}

export interface HostRegistryCommon {
  readonly tags?: string[];
  readonly allow?: HostOperation[];
  readonly maxReplicas?: number;
  readonly replicaIdleHours?: number;
}

export interface SshHostRegistryEntry extends HostRegistryCommon {
  readonly ssh: string;
  readonly port?: number;
}

export interface IrohHostRegistryEntry extends HostRegistryCommon {
  readonly transport: IrohTransport;
}

/** One registry entry is either SSH or iroh; the two shapes never mix. */
export type HostRegistryEntry = SshHostRegistryEntry | IrohHostRegistryEntry;

export interface HostRegistry {
  readonly version: number;
  readonly hosts: Record<string, HostRegistryEntry>;
}

export interface ProjectConfigFile {
  readonly version: number;
  readonly name: string;
  /** `checkout` keeps replica identity per working tree; `name` is the compatibility default. */
  readonly scope?: 'name' | 'checkout';
  /** Optional allowlist. Absent means every host in the global registry. */
  readonly hosts?: string[];
  /** Optional capability filter; a host must carry every tag. */
  readonly requires?: string[];
  readonly roots: Record<string, string>;
  /** Base for a host without an explicit root; set only by the one-time state migration. */
  readonly rootBase?: string;
  readonly excludes: string[];
  readonly env: Record<string, string>;
  readonly shell: Shell;
}

export interface ConfigDocuments {
  readonly projectId: string;
  readonly workspaceRoot: string;
  readonly hostsFile: string;
  readonly projectFile: string;
  readonly hosts: HostRegistry;
  readonly project: ProjectConfigFile;
  readonly legacy: boolean;
  /** file: an explicit project file; legacy: tug.json. */
  readonly configSource?: 'file' | 'legacy';
  /** The editor view has no project file yet; saving the form creates it. */
  readonly configMissing?: boolean;
  /** Content hash of both local documents; a save must present the revision it loaded. */
  readonly revision: string;
}

export interface ConfigPaths {
  readonly configDir: string;
  readonly hostsFile: string;
  readonly projectFile: string;
  readonly projectId: string;
  readonly workspaceRoot: string;
}

export interface LoadConfigOptions {
  readonly config?: string;
  readonly configDir?: string;
}

export interface InitProjectOptions extends LoadConfigOptions {
  readonly alias: string;
  /** SSH target; mutually exclusive with `node`. */
  readonly ssh?: string;
  readonly port?: number;
  /** iroh endpoint id; mutually exclusive with `ssh`/`port`. */
  readonly node?: string;
  readonly relay?: string;
  readonly addrs?: readonly string[];
  readonly root?: string;
  readonly name?: string;
  readonly tags?: readonly string[];
  readonly scope?: 'name' | 'checkout';
  readonly force?: boolean;
}

export interface CreateProjectFromRegistryOptions {
  /** Preferred capability filter; every selected host must carry every tag. */
  readonly requires?: readonly string[];
  /** Explicit registry aliases; omitted follows the whole registry. */
  readonly hosts?: readonly string[];
  /** A fresh project must name its excludes explicitly; `[]` is allowed. */
  readonly excludes?: readonly string[];
  /** A previous remote URL or a 32-hex project id whose settings are copied. */
  readonly from?: string;
  readonly configDir?: string;
  /** CLI-only: a name-scoped source may be copied with `--force`; the tool never allows it. */
  readonly allowNameScope?: boolean;
  /** Called after validation and before the exclusive create. A rejection writes nothing. */
  readonly authorize?: (descriptor: ProjectCreationDescriptor) => void | Promise<void>;
}

export interface ProjectCreationDescriptor {
  readonly projectId: string;
  readonly workspaceRoot: string;
  readonly projectFile: string;
  readonly source: 'fresh' | 'equivalent-remote' | 'from';
  readonly sourceId?: string;
  readonly scope: 'checkout';
  readonly followsRegistry: boolean;
  readonly hosts: Array<{ alias: string; endpointIdentity: string }>;
  readonly requires: string[];
  readonly excludes: string[];
  /** Environment variable names only; values never enter an approval descriptor. */
  readonly envKeys: string[];
  readonly rootBase: null;
}

export interface CreatedProject {
  readonly created: boolean;
  readonly projectId: string;
  readonly projectFile: string;
  readonly workspaceRoot: string;
  readonly config: WorkspaceConfig;
  readonly project: ProjectConfigFile;
  readonly followsRegistry: boolean;
  readonly hosts: Array<{ alias: string; endpointIdentity: string }>;
  readonly requires: string[];
  readonly descriptor?: ProjectCreationDescriptor;
}

export interface SaveConfigOptions extends LoadConfigOptions {
  readonly expectedRevision?: string;
}

export interface TugDefaults {
  readonly version: number;
  readonly directory?: string;
}

export interface SessionWorkspace {
  readonly config: WorkspaceConfig;
  readonly fallback: boolean;
}

export function defaultRemoteRoot(name: string, rootBase = '~/.cache/tug'): string {
  return `${rootBase.replace(/\/+$/, '')}/${name}`;
}

export function configDirOf(options: LoadConfigOptions = {}): string {
  if (options.configDir) return path.resolve(options.configDir);
  const override = configDirOverride();
  if (override) return path.resolve(override);
  const base = process.env.XDG_CONFIG_HOME
    ? path.resolve(process.env.XDG_CONFIG_HOME)
    : path.join(os.homedir(), '.config');
  return path.join(base, 'tug');
}

export function configPaths(cwd: string = process.cwd(), options: LoadConfigOptions = {}): ConfigPaths {
  const root = workspaceRoot(cwd);
  const projectId = projectIdFor(root);
  const configDir = configDirOf(options);
  return {
    configDir,
    hostsFile: path.join(configDir, 'hosts.json'),
    projectFile: path.join(configDir, 'workspaces', `${projectId}.json`),
    projectId,
    workspaceRoot: root,
  };
}

export function defaultsPath(options: LoadConfigOptions = {}): string {
  return path.join(configDirOf(options), 'defaults.json');
}

export function loadDefaults(options: LoadConfigOptions = {}): TugDefaults {
  const file = defaultsPath(options);
  if (!fs.existsSync(file)) return { version: CONFIG_VERSION };
  const top = asRecord(readJson(file), 'defaults.json');
  rejectUnknown(top, DEFAULTS_KEYS, 'defaults.json');
  const version = top.version === undefined ? CONFIG_VERSION : requireConfigVersion(top.version, 'defaults.json.version');
  if (top.directory === undefined) return { version };
  const directory = requireString(top, 'directory', 'defaults.json');
  if (directory.includes('\0') || !path.isAbsolute(directory)) {
    throw new TugError('config-invalid', 'defaults.json.directory must be an absolute directory', { file });
  }
  return { version, directory: path.resolve(directory) };
}

export function saveDefaults(directory: string | null, options: LoadConfigOptions = {}): TugDefaults {
  const file = defaultsPath(options);
  if (directory === null) {
    fs.rmSync(file, { force: true });
    return { version: CONFIG_VERSION };
  }
  if (directory.includes('\0')) throw new TugError('config-invalid', 'the default workspace must not contain NUL');
  let resolved: string;
  let stat: fs.Stats;
  try {
    resolved = fs.realpathSync(path.resolve(directory));
    stat = fs.statSync(resolved);
  } catch {
    throw new TugError('config-invalid', `default workspace ${directory} does not exist`);
  }
  if (!stat.isDirectory()) throw new TugError('config-invalid', `default workspace ${resolved} is not a directory`);
  if (isOpenChamberInternalDirectory(resolved)) {
    throw new TugError('config-invalid', 'an internal OpenChamber chat directory cannot be the default workspace');
  }
  const defaults: TugDefaults = { version: CONFIG_VERSION, directory: resolved };
  writeJson(file, defaults);
  return defaults;
}

/** OpenChamber uses its own chat-data directory as a session location without a project. */
export function isOpenChamberInternalDirectory(directory: string): boolean {
  const parts = path.resolve(directory).split(path.sep);
  for (let index = 0; index < parts.length - 1; index += 1) {
    if (parts[index] === 'openchamber' && (parts[index + 1] === 'chats' || parts[index + 1] === 'guest-data')) {
      return true;
    }
  }
  return false;
}

/**
 * Resolve the workspace for a session. A projectless OpenChamber chat falls back to the
 * configured default project; an ordinary project without Tug configuration still fails.
 */
export function loadSessionConfig(
  directory: string = process.cwd(),
  options: LoadConfigOptions = {},
): SessionWorkspace {
  try {
    return { config: loadConfig(directory, options), fallback: false };
  } catch (error) {
    if (!(error instanceof TugError) || error.code !== 'config-missing') throw error;
    if (!isOpenChamberInternalDirectory(directory)) throw error;
    const defaults = loadDefaults(options);
    if (!defaults.directory) {
      throw new TugError('config-missing', 'no Tug project is selected and no default workspace is configured', {
        hint: 'run `tug default <project-directory>` once, or open a project',
      });
    }
    try {
      const resolved = loadConfig(defaults.directory, options);
      return { config: { ...resolved, source: 'default' }, fallback: true };
    } catch (failure) {
      if (failure instanceof TugError) {
        throw new TugError(failure.code, `default workspace ${defaults.directory}: ${failure.message}`, {
          ...failure.details,
          default: true,
        });
      }
      throw failure;
    }
  }
}

/** Host registry without a project; enough for `tug_hosts` in a projectless chat. */
export function loadHostsOnlyConfig(directory: string = process.cwd(), options: LoadConfigOptions = {}): WorkspaceConfig {
  const paths = configPaths(directory, options);
  const registry = readHostRegistry(paths.hostsFile, false);
  const hosts: Record<string, HostConfig> = {};
  for (const [alias, entry] of Object.entries(registry.hosts)) {
    hosts[alias] = resolveHost(alias, entry, defaultRemoteRoot(alias));
  }
  return {
    name: 'no project',
    label: 'no project',
    dir: paths.workspaceRoot,
    file: paths.hostsFile,
    hosts,
    excludes: [],
    env: {},
    shell: 'bash',
    projectId: paths.projectId,
  };
}

/** Resolve the project identity. A git remote makes the identity stable across clones
 * and worktrees; a plain directory falls back to its canonical path.
 */
function workspaceRoot(cwd: string): string {
  const absolute = path.resolve(cwd);
  try {
    const root = execFileSync('git', ['-C', absolute, 'rev-parse', '--show-toplevel'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    }).trim();
    if (root) return fs.realpathSync(root);
  } catch {
    // Not a git checkout, or git is unavailable.
  }
  try {
    return fs.realpathSync(absolute);
  } catch {
    return absolute;
  }
}

function projectIdFor(root: string): string {
  const remote = originRemote(root);
  if (remote) return projectIdForRemote(remote);
  return crypto.createHash('sha256').update(root).digest('hex').slice(0, 32);
}

function projectIdForRemote(remote: string): string {
  return hashProjectIdentity(remote.trim());
}

function hashProjectIdentity(identity: string): string {
  return crypto.createHash('sha256').update(identity.replace(/\.git$/, '')).digest('hex').slice(0, 32);
}

function originRemote(root: string): string | undefined {
  try {
    const remote = execFileSync('git', ['-C', root, 'config', '--get', 'remote.origin.url'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    }).trim();
    return remote.length === 0 ? undefined : remote;
  } catch {
    return undefined;
  }
}

interface RemoteIdentity {
  readonly host: string;
  readonly path: string;
  readonly port?: number;
}

function remoteIdentity(remote: string): RemoteIdentity | undefined {
  const trimmed = remote.trim();
  if (trimmed.length === 0) return undefined;
  if (trimmed.includes('://')) {
    let url: URL;
    try {
      url = new URL(trimmed);
    } catch {
      return undefined;
    }
    // A local file remote has no host/path split that a network spelling can express.
    if (url.protocol === 'file:') return undefined;
    const pathname = url.pathname.replace(/^\/+/, '').replace(/\/+$/, '');
    if (url.hostname.length === 0 || pathname.length === 0) return undefined;
    const port = url.port.length === 0 ? undefined : Number(url.port);
    if (port !== undefined && !Number.isInteger(port)) return undefined;
    return { host: url.hostname, path: pathname, ...(port === undefined ? {} : { port }) };
  }
  const scp = /^(?:[^@/]+@)?([^:/]+):(.+)$/.exec(trimmed);
  if (!scp) return undefined;
  const host = scp[1];
  const pathname = scp[2]?.replace(/^\/+/, '').replace(/\/+$/, '');
  if (!host || !pathname) return undefined;
  return { host, path: pathname };
}

/** Spellings of the same repository that `projectIdFor` hashes to another id. */
function equivalentRemotes(remote: string): string[] {
  const parts = remoteIdentity(remote);
  if (!parts) return [];
  const repository = parts.path.replace(/\.git$/, '');
  if (repository.length === 0) return [];
  const spellings = new Set<string>();
  spellings.add(`https://${parts.host}/${repository}`);
  spellings.add(`https://${parts.host}/${repository}.git`);
  spellings.add(`git@${parts.host}:${repository}`);
  spellings.add(`git@${parts.host}:${repository}.git`);
  const ports = new Set<number | undefined>([undefined, 22]);
  if (parts.port !== undefined) ports.add(parts.port);
  for (const port of ports) {
    const suffix = port === undefined ? '' : `:${port}`;
    spellings.add(`ssh://git@${parts.host}${suffix}/${repository}`);
    spellings.add(`ssh://git@${parts.host}${suffix}/${repository}.git`);
  }
  return [...spellings];
}

function workspacesDir(configDir: string): string {
  return path.join(configDir, 'workspaces');
}

function matchingProjectIds(configDir: string, remotes: readonly string[]): string[] {
  const ids = new Set(remotes.map((remote) => projectIdForRemote(remote)));
  return [...ids].filter((id) => fs.existsSync(path.join(workspacesDir(configDir), `${id}.json`)));
}

function resolveSourceProject(configDir: string, from: string): { readonly id: string; readonly file: string } {
  const trimmed = from.trim();
  if (trimmed.length === 0) {
    throw new TugError('config-invalid', 'from must name a previous remote URL or a 32-hex project id');
  }
  if (/^[0-9a-fA-F]{32}$/.test(trimmed)) {
    const id = trimmed.toLowerCase();
    const file = path.join(workspacesDir(configDir), `${id}.json`);
    if (!fs.existsSync(file)) {
      throw new TugError('config-invalid', `unknown source project ${JSON.stringify(trimmed)}`, {
        hint: 'pass the previous remote URL or an existing 32-hex project id',
      });
    }
    return { id, file };
  }
  const direct = projectIdForRemote(trimmed);
  const directFile = path.join(workspacesDir(configDir), `${direct}.json`);
  if (fs.existsSync(directFile)) return { id: direct, file: directFile };
  const ids = matchingProjectIds(configDir, [trimmed, ...equivalentRemotes(trimmed)]);
  if (ids.length === 1) return { id: ids[0]!, file: path.join(workspacesDir(configDir), `${ids[0]}.json`) };
  if (ids.length > 1) {
    throw new TugError('config-invalid', `from ${JSON.stringify(trimmed)} matches more than one project: ${ids.join(', ')}`, {
      hint: 'pass the exact 32-hex project id',
    });
  }
  throw new TugError('config-invalid', `unknown source project ${JSON.stringify(trimmed)}`, {
    hint: 'pass the previous remote URL or an existing 32-hex project id',
  });
}

export function defaultWorkspaceName(cwd: string = process.cwd()): string {
  const base = path.basename(workspaceRoot(cwd));
  const normalized = base
    .toLowerCase()
    .replace(/[^a-z0-9._-]+/g, '-')
    .replace(/^[^a-z0-9]+/, '')
    .replace(/[^a-z0-9]+$/, '');
  return normalized || 'workspace';
}

export function loadConfig(cwd: string = process.cwd(), options: LoadConfigOptions = {}): WorkspaceConfig {
  const explicit = options.config ?? process.env.TUG_CONFIG;
  if (explicit) return loadLegacyConfig(path.resolve(cwd, explicit), options);

  const paths = configPaths(cwd, options);
  if (!fs.existsSync(paths.projectFile)) {
    const legacy = legacyWorkspacePath(workspaceRoot(cwd));
    if (legacy) return loadLegacyConfig(legacy, options);
    throw new TugError('config-missing', `no Tug project configuration at ${paths.projectFile}`, {
      file: paths.projectFile,
      hint: 'run `tug init` in the project or call the `tug_init` tool to create it',
    });
  }
  return loadSplitConfig(paths);
}

export function loadConfigDocuments(
  cwd: string = process.cwd(),
  options: LoadConfigOptions = {},
): ConfigDocuments {
  const paths = configPaths(cwd, options);
  const name = defaultWorkspaceName(paths.workspaceRoot);
  const explicit = explicitConfigPath(options);
  if (explicit) {
    const file = path.resolve(cwd, explicit);
    return documentsFromConfig(loadLegacyConfig(file), paths, file);
  }

  const legacy = legacyWorkspacePath(paths.workspaceRoot);
  if (legacy && !fs.existsSync(paths.projectFile)) {
    return documentsFromConfig(loadLegacyConfig(legacy), paths, legacy);
  }

  // An editor view: each file is validated on its own so a project can be repaired while the
  // host registry is missing, and a missing project file gets a default form that saves into a
  // new project without discarding the shared registry.
  const hosts = fs.existsSync(paths.hostsFile)
    ? readHostRegistry(paths.hostsFile, false)
    : emptyHostRegistry();
  const hasProject = fs.existsSync(paths.projectFile);
  const project = hasProject
    ? readProjectConfig(paths.projectFile, false, name)
    : defaultProjectConfig(name);
  return {
    ...paths,
    hosts,
    project,
    legacy: false,
    configMissing: !hasProject,
    configSource: 'file',
    revision: configRevision(paths),
  };
}

export function saveConfigDocuments(
  cwd: string,
  hosts: unknown,
  project: unknown,
  options: SaveConfigOptions = {},
): ConfigDocuments {
  const paths = configPaths(cwd, options);
  if (options.expectedRevision !== undefined && options.expectedRevision !== configRevision(paths)) {
    throw new TugError('config-invalid', 'the local Tug configuration changed since it was loaded', {
      hint: 'reload the panel and apply your changes again',
    });
  }
  const hadProject = fs.existsSync(paths.projectFile);
  const registry = parseHostRegistry(hosts, paths.hostsFile);
  const parsedProject = parseProjectConfig(project, paths.projectFile, defaultWorkspaceName(cwd));
  const projectConfig: ProjectConfigFile = !hadProject
    && Object.keys(registry.hosts).length > 0
    && !isOpenChamberInternalDirectory(paths.workspaceRoot)
    && parsedProject.scope === undefined
    ? { ...parsedProject, scope: 'checkout' }
    : parsedProject;
  validateProjectSelection(projectConfig, registry, paths);
  compileExcludes(projectConfig.excludes);
  assertNoCrossProjectRemoval(paths, registry);
  writeJson(paths.hostsFile, registry);
  writeJson(paths.projectFile, projectConfig);
  return {
    ...paths,
    hosts: registry,
    project: projectConfig,
    legacy: false,
    configMissing: false,
    configSource: 'file',
    revision: configRevision(paths),
  };
}

export function initProjectConfig(cwd: string, options: InitProjectOptions): ConfigDocuments {
  const paths = configPaths(cwd, options);
  const alias = assertAlias(options.alias);
  const hasSsh = options.ssh !== undefined || options.port !== undefined;
  const hasNode = options.node !== undefined || options.relay !== undefined || options.addrs !== undefined;
  if (hasSsh && hasNode) {
    throw new TugError('usage', 'init needs either --ssh/--port or --node/--relay/--addr, not both');
  }
  if (!hasSsh && !hasNode) {
    throw new TugError('usage', 'init needs --ssh <user@host> or --node <hex64>');
  }
  if (hasSsh && options.ssh === undefined) {
    throw new TugError('usage', '--port needs --ssh');
  }
  if (hasNode && options.node === undefined) {
    throw new TugError('usage', '--relay and --addr need --node');
  }
  const ssh = options.ssh === undefined ? undefined : assertSshTarget(options.ssh);
  const port = options.port === undefined ? 22 : requirePort(options.port, 'port');
  const node = options.node === undefined ? undefined : normalizeIrohNodeId(options.node);
  const relay = options.relay === undefined ? undefined : normalizeIrohRelay(options.relay);
  const addrs = options.addrs === undefined ? undefined : options.addrs.map((addr) => normalizeIrohAddr(addr));
  const root = options.root === undefined ? undefined : assertRemoteRoot(options.root);
  const name = options.name === undefined ? defaultWorkspaceName(cwd) : assertWorkspaceName(options.name);
  const tags = options.tags === undefined ? undefined : readTags(options.tags, 'tags');

  const registry = readHostRegistry(paths.hostsFile, true);
  const registryHosts = { ...registry.hosts };
  let project: ProjectConfigFile;

  if (fs.existsSync(paths.projectFile)) {
    project = readProjectConfig(paths.projectFile, false, name);
    // Adding or selecting hosts is always allowed. Changing the identity the project file records
    // is not: a second `tug init` must not silently retarget an existing workspace.
    const identityChanges = [
      options.name !== undefined && options.name !== project.name ? 'name' : null,
      options.scope !== undefined && options.scope !== (project.scope ?? 'name') ? 'scope' : null,
    ].filter((field): field is string => field !== null);
    if (identityChanges.length > 0 && !options.force) {
      throw new TugError(
        'config-invalid',
        `project ${JSON.stringify(project.name)} already records ${identityChanges.join(' and ')}; refusing to change it`,
        {
          file: paths.projectFile,
          hint: `pass --force to change the project ${identityChanges.join(' and ')}`,
        },
      );
    }
  } else {
    const legacy = legacyWorkspacePath(paths.workspaceRoot);
    if (legacy) {
      // Migrating rather than replacing: a legacy file keeps its name, hosts,
      // roots, excludes, environment and shell until the user changes them.
      const legacyConfig = loadLegacyConfig(legacy, options, options.force === true);
      project = {
        version: CONFIG_VERSION,
        name: legacyConfig.name,
        hosts: Object.keys(legacyConfig.hosts),
        roots: Object.fromEntries(Object.entries(legacyConfig.hosts)
          .filter(([, host]) => host.root !== defaultRemoteRoot(legacyConfig.name))
          .map(([legacyAlias, host]) => [legacyAlias, host.root])),
        excludes: [...legacyConfig.excludes],
        env: { ...legacyConfig.env },
        shell: legacyConfig.shell,
      };
      for (const [legacyAlias, legacyHost] of Object.entries(legacyConfig.hosts)) {
        const entry = registryHosts[legacyAlias];
        const legacyEndpoint = endpointFields(legacyHost.transport);
        if (!('ssh' in legacyEndpoint)) {
          throw new TugError('config-invalid', 'a legacy tug.json host must be an SSH target');
        }
        const legacyPort = legacyEndpoint.port === 22 ? undefined : legacyEndpoint.port;
        const merged = {
          ssh: legacyEndpoint.ssh,
          ...(legacyPort === undefined ? {} : { port: legacyPort }),
          ...(legacyHost.tags.length === 0 ? {} : { tags: [...legacyHost.tags] }),
          // A legacy file has no policy. Reusing an existing alias keeps the
          // shared allowlist instead of silently widening it.
          ...(entry?.allow === undefined ? {} : { allow: [...entry.allow] }),
          ...(entry?.maxReplicas === undefined && legacyHost.maxReplicas === DEFAULT_MAX_REPLICAS
            ? {}
            : { maxReplicas: entry?.maxReplicas ?? legacyHost.maxReplicas }),
          ...(entry?.replicaIdleHours === undefined && legacyHost.replicaIdleHours === DEFAULT_REPLICA_IDLE_HOURS
            ? {}
            : { replicaIdleHours: entry?.replicaIdleHours ?? legacyHost.replicaIdleHours }),
        };
        if (!entry) {
          registryHosts[legacyAlias] = merged;
        } else if (
          !('ssh' in entry)
          || entry.ssh !== legacyEndpoint.ssh
          || (entry.port ?? 22) !== legacyEndpoint.port
        ) {
          if (!options.force) {
            throw new TugError('config-invalid', `legacy host ${JSON.stringify(legacyAlias)} conflicts with the shared registry`, {
              file: paths.hostsFile,
              hint: 'pass --force to rebind the shared host or resolve the registry entry first',
            });
          }
          registryHosts[legacyAlias] = merged;
        }
      }
    } else if (
      options.scope !== 'name'
      && !isOpenChamberInternalDirectory(paths.workspaceRoot)
      && (options.scope === 'checkout' || Object.keys(registryHosts).length > 0)
    ) {
      // A project without a project file but with an existing host registry used the old
      // implicit checkout identity.
      project = { ...defaultProjectConfig(name), scope: 'checkout' };
    } else {
      project = defaultProjectConfig(name);
    }
  }
  if (options.scope !== undefined) project = { ...project, scope: options.scope };

  const existing = registryHosts[alias];
  const tagFields = tags === undefined || tags.length === 0 ? {} : { tags: [...tags] };
  // There is no `init --allow`; changing tags, a target or --force must not
  // erase a deliberate host policy.
  const allowFields = existing?.allow === undefined ? {} : { allow: [...existing.allow] };
  const requested: HostRegistryEntry = node !== undefined
    ? {
      transport: {
        kind: 'iroh',
        nodeId: node,
        ...(relay === undefined ? {} : { relay }),
        ...(addrs === undefined ? {} : { addrs }),
      },
      ...tagFields,
      ...allowFields,
    }
    : {
      ssh: ssh as string,
      ...(port === 22 ? {} : { port }),
      ...tagFields,
      ...allowFields,
    };
  const sameTarget = existing !== undefined && (
    node !== undefined
      ? 'transport' in existing && existing.transport.nodeId === node
      : 'ssh' in existing && existing.ssh === ssh && (existing.port ?? 22) === port
  );
  if (existing && !sameTarget && !options.force) {
    const target = node === undefined ? 'SSH target' : 'iroh node';
    throw new TugError('config-invalid', `host ${JSON.stringify(alias)} already exists with a different ${target}`, {
      file: paths.hostsFile,
      hint: `pass --force to replace the shared ${target}`,
    });
  }
  if (!sameTarget || options.force || tags !== undefined) {
    registryHosts[alias] = requested;
  } else if (node !== undefined && existing !== undefined && 'transport' in existing && 'transport' in requested) {
    // Relay and direct addresses are routing hints, not identity: refresh them
    // without resetting the pool policy the registry already carries.
    const changed = JSON.stringify(existing.transport) !== JSON.stringify(requested.transport);
    if (changed) registryHosts[alias] = { ...existing, transport: requested.transport };
  }

  const hosts: HostRegistry = { version: CONFIG_VERSION, hosts: registryHosts };
  // Keep an existing allowlist explicit and extend it; a project that follows
  // the whole registry stays implicit. A legacy migration keeps its host list.
  const explicit = project.hosts !== undefined && project.hosts.length > 0 ? new Set(project.hosts) : null;
  explicit?.add(alias);
  const { hosts: _previousHosts, ...projectBase } = project;
  const roots = { ...project.roots };
  if (root !== undefined) roots[alias] = root;
  const projectConfig: ProjectConfigFile = {
    ...projectBase,
    name: options.name === undefined ? project.name || name : name,
    ...(explicit === null ? {} : { hosts: [...explicit] }),
    roots,
    excludes: [...project.excludes],
    env: { ...project.env },
    shell: project.shell,
  };

  validateProjectSelection(projectConfig, hosts, paths);
  compileExcludes(projectConfig.excludes);
  writeJson(paths.hostsFile, hosts);
  writeJson(paths.projectFile, projectConfig);
  return {
    ...paths,
    hosts,
    project: projectConfig,
    legacy: false,
    configSource: 'file',
    revision: configRevision(paths),
  };
}

/**
 * Create the project file for this checkout from the shared host registry, without writing into
 * the repository or changing the registry. A missing project is recovered from an equivalent
 * remote spelling or an explicit source, never by silently adopting another project's settings.
 */
export async function createProjectFromRegistry(
  cwd: string = process.cwd(),
  options: CreateProjectFromRegistryOptions = {},
): Promise<CreatedProject> {
  const loadOptions: LoadConfigOptions = options.configDir === undefined ? {} : { configDir: options.configDir };
  const paths = configPaths(cwd, loadOptions);

  if (fs.existsSync(paths.projectFile)) {
    const project = readProjectConfig(paths.projectFile, false, defaultWorkspaceName(paths.workspaceRoot));
    const registry = readHostRegistry(paths.hostsFile, false);
    validateProjectSelection(project, registry, paths);
    return {
      created: false,
      projectId: paths.projectId,
      projectFile: paths.projectFile,
      workspaceRoot: paths.workspaceRoot,
      config: loadSplitConfig(paths),
      project,
      followsRegistry: project.hosts === undefined,
      hosts: selectedHostDetails(project, registry),
      requires: [...(project.requires ?? [])],
    };
  }

  if (isOpenChamberInternalDirectory(paths.workspaceRoot)) {
    throw new TugError(
      'config-invalid',
      'an OpenChamber internal chat directory cannot be a Tug project',
      { hint: 'use target="scratch" for scratch work, or open a project directory' },
    );
  }
  const legacy = legacyWorkspacePath(paths.workspaceRoot);
  if (legacy) {
    throw new TugError(
      'config-invalid',
      `${path.basename(legacy)} is a legacy workspace file and is not migrated by tug_init`,
      { file: legacy, hint: 'run `tug init --host <alias> --ssh <user@host>` in the project to migrate it' },
    );
  }

  const registry = readHostRegistry(paths.hostsFile, false);
  const name = defaultWorkspaceName(paths.workspaceRoot);

  let source: ProjectCreationDescriptor['source'] = 'fresh';
  let sourceId: string | undefined;
  let sourceProject: ProjectConfigFile | undefined;
  if (options.from !== undefined) {
    const resolved = resolveSourceProject(paths.configDir, options.from);
    source = 'from';
    sourceId = resolved.id;
    sourceProject = readProjectConfig(resolved.file, false, name);
  } else {
    const remote = originRemote(paths.workspaceRoot);
    if (remote) {
      const ids = matchingProjectIds(paths.configDir, [remote, ...equivalentRemotes(remote)]);
      if (ids.length > 1) {
        throw new TugError(
          'config-invalid',
          `the current remote matches more than one project: ${ids.join(', ')}`,
          { hint: 'pass `from` with the 32-hex project id whose settings should be copied' },
        );
      }
      if (ids.length === 1) {
        source = 'equivalent-remote';
        sourceId = ids[0];
        sourceProject = readProjectConfig(
          path.join(workspacesDir(paths.configDir), `${sourceId}.json`),
          false,
          name,
        );
      }
    }
  }

  if (sourceProject?.scope === 'name' && options.allowNameScope !== true) {
    throw new TugError(
      'config-invalid',
      `source project ${JSON.stringify(sourceId)} is name-scoped and cannot be copied by tug_init`,
      { hint: 'run `tug init --from <source> --force` in the CLI to copy a name-scoped project' },
    );
  }

  const hosts = options.hosts === undefined ? sourceProject?.hosts : [...options.hosts];
  const requires = options.requires === undefined
    ? [...(sourceProject?.requires ?? [])]
    : [...options.requires];
  const excludes = options.excludes === undefined
    ? sourceProject === undefined ? undefined : [...sourceProject.excludes]
    : [...options.excludes];
  if (excludes === undefined) {
    throw new TugError(
      'config-invalid',
      'tug_init needs an explicit excludes list for a new project',
      { hint: 'pass excludes (an empty array is allowed); Tug never invents a default exclude set' },
    );
  }
  // Refuse an invalid pattern before the permission question and before any file exists.
  compileExcludes(excludes);

  const draft = {
    version: CONFIG_VERSION,
    name,
    scope: 'checkout',
    ...(hosts === undefined ? {} : { hosts }),
    ...(requires.length === 0 ? {} : { requires }),
    excludes,
    env: { ...(sourceProject?.env ?? {}) },
    shell: sourceProject?.shell ?? 'bash',
  };
  const project = parseProjectConfig(draft, paths.projectFile, name);
  const knownTags = new Set(
    Object.values(registry.hosts).flatMap((entry) => entry.tags ?? []),
  );
  const unknownTags = (project.requires ?? []).filter((tag) => !knownTags.has(tag));
  if (unknownTags.length > 0) {
    throw new TugError('config-invalid', `unknown host tag(s): ${unknownTags.join(', ')}`, {
      file: paths.hostsFile,
      hint: 'add the tag to a registry host or remove it from requires',
    });
  }
  validateProjectSelection(project, registry, paths);
  compileExcludes(project.excludes);

  const followsRegistry = project.hosts === undefined;
  const hostDetails = selectedHostDetails(project, registry);
  const descriptor: ProjectCreationDescriptor = {
    projectId: paths.projectId,
    workspaceRoot: paths.workspaceRoot,
    projectFile: paths.projectFile,
    source,
    ...(sourceId === undefined ? {} : { sourceId }),
    scope: 'checkout',
    followsRegistry,
    hosts: hostDetails,
    requires: [...(project.requires ?? [])],
    excludes: [...project.excludes],
    envKeys: Object.keys(project.env).sort(),
    rootBase: null,
  };
  if (options.authorize) await options.authorize(descriptor);

  // `roots` is deliberately absent: a copied project carries requirements and excludes, not
  // another checkout's replica roots. The exclusive create makes a concurrent second call lose.
  const { roots: _roots, ...fileProject } = project;
  if (!writeProjectExclusive(paths.projectFile, fileProject)) {
    const existing = readProjectConfig(paths.projectFile, false, name);
    return {
      created: false,
      projectId: paths.projectId,
      projectFile: paths.projectFile,
      workspaceRoot: paths.workspaceRoot,
      config: loadSplitConfig(paths),
      project: existing,
      followsRegistry: existing.hosts === undefined,
      hosts: selectedHostDetails(existing, registry),
      requires: [...(existing.requires ?? [])],
    };
  }
  return {
    created: true,
    projectId: paths.projectId,
    projectFile: paths.projectFile,
    workspaceRoot: paths.workspaceRoot,
    config: loadSplitConfig(paths),
    project,
    followsRegistry,
    hosts: hostDetails,
    requires: [...(project.requires ?? [])],
    descriptor,
  };
}

function selectedHostDetails(
  project: ProjectConfigFile,
  registry: HostRegistry,
): Array<{ alias: string; endpointIdentity: string }> {
  return selectedAliases(project, registry)
    .sort()
    .map((alias) => {
      const entry = registry.hosts[alias]!;
      const transport = resolveHost(alias, entry, defaultRemoteRoot(alias)).transport;
      return { alias, endpointIdentity: endpointIdentity(transport) };
    });
}

function writeProjectExclusive(file: string, value: unknown): boolean {
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  const temporary = `${file}.tmp-${process.pid}-${crypto.randomBytes(6).toString('hex')}`;
  fs.writeFileSync(temporary, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600, flag: 'wx' });
  try {
    fs.linkSync(temporary, file);
    fs.chmodSync(file, 0o600);
    return true;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'EEXIST') return false;
    throw error;
  } finally {
    fs.rmSync(temporary, { force: true });
  }
}

function configRevision(paths: ConfigPaths): string {
  const files = [paths.hostsFile, paths.projectFile];
  // While a legacy file is still the active view, its contents are part of the
  // revision too; otherwise a stale panel could overwrite a changed legacy file.
  if (!fs.existsSync(paths.projectFile)) {
    const legacy = legacyWorkspacePath(paths.workspaceRoot);
    if (legacy) files.push(legacy);
  }
  const hash = crypto.createHash('sha256');
  for (const file of files) {
    hash.update(path.basename(file)).update('\0');
    try {
      hash.update(fs.readFileSync(file));
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
      hash.update('missing');
    }
    hash.update('\0');
  }
  return hash.digest('hex');
}

function assertNoCrossProjectRemoval(paths: ConfigPaths, next: HostRegistry): void {
  let previous: HostRegistry;
  try {
    previous = readHostRegistry(paths.hostsFile, false);
  } catch {
    return;
  }
  const removed = Object.keys(previous.hosts).filter((alias) => !next.hosts[alias]);
  if (removed.length === 0) return;

  const directory = path.dirname(paths.projectFile);
  let entries: string[];
  try {
    entries = fs.readdirSync(directory);
  } catch {
    return;
  }
  for (const name of entries) {
    if (!name.endsWith('.json') || path.join(directory, name) === paths.projectFile) continue;
    try {
      const other = JSON.parse(fs.readFileSync(path.join(directory, name), 'utf8')) as {
        hosts?: unknown;
        roots?: unknown;
      };
      // An implicit allowlist follows the registry by design; only an explicit
      // alias or a root override is a reference that removal would break.
      const selected: unknown[] = Array.isArray(other.hosts) ? other.hosts : [];
      const roots: unknown[] = other.roots !== null && typeof other.roots === 'object' && !Array.isArray(other.roots)
        ? Object.keys(other.roots)
        : [];
      const used = removed.find((alias) => selected.includes(alias) || roots.includes(alias));
      if (used) {
        throw new TugError('config-invalid', `host ${JSON.stringify(used)} is still referenced by another project`, {
          hint: 'remove the alias and its root override from that project before deleting it from the shared registry',
        });
      }
    } catch (error) {
      if (error instanceof TugError) throw error;
      // A different project's malformed file does not block this project's edit.
    }
  }
}

export function loadHostRegistry(file: string): HostRegistry {
  return readHostRegistry(file, false);
}

export function loadProjectConfig(file: string, nameFallback = 'workspace'): ProjectConfigFile {
  return readProjectConfig(file, false, nameFallback);
}

function selectedAliases(project: ProjectConfigFile, registry: HostRegistry): string[] {
  const candidates = project.hosts ?? Object.keys(registry.hosts);
  const requires = project.requires ?? [];
  return candidates.filter((alias) => {
    const entry = registry.hosts[alias];
    if (!entry) return false;
    return requires.every((tag) => (entry.tags ?? []).includes(tag));
  });
}

function checkoutWorkspaceName(paths: ConfigPaths): string {
  const base = defaultWorkspaceName(paths.workspaceRoot).slice(0, 48);
  const digest = crypto
    .createHash('sha256')
    .update(`${paths.projectId}\0${path.resolve(paths.workspaceRoot)}`)
    .digest('hex')
    .slice(0, 10);
  return `${base}-${digest}`;
}

function loadSplitConfig(paths: ConfigPaths): WorkspaceConfig {
  const registry = readHostRegistry(paths.hostsFile, false);
  const project = readProjectConfig(paths.projectFile, false, defaultWorkspaceName(paths.workspaceRoot));
  validateProjectSelection(project, registry, paths);

  const scoped = project.scope === 'checkout';
  const workspaceName = scoped ? checkoutWorkspaceName(paths) : project.name;
  const hosts: Record<string, HostConfig> = {};
  for (const alias of selectedAliases(project, registry)) {
    const entry = registry.hosts[alias]!;
    const configuredRoot = project.roots[alias];
    const root = configuredRoot === undefined
      ? defaultRemoteRoot(workspaceName, project.rootBase)
      : scoped
        // A checkout-scoped project shares settings, never a replica root.
        // An explicit root is a base directory; the checkout identity is
        // appended so two clones cannot claim the same tree.
        ? `${configuredRoot.replace(/\/+$/, '')}/${workspaceName}`
        : configuredRoot;
    hosts[alias] = resolveHost(alias, entry, root);
  }

  return {
    name: workspaceName,
    label: scoped ? defaultWorkspaceName(paths.workspaceRoot) : project.name,
    dir: paths.workspaceRoot,
    file: paths.projectFile,
    hosts,
    excludes: project.excludes,
    env: project.env,
    shell: project.shell,
    projectId: paths.projectId,
    source: 'project',
  };
}

function loadLegacyConfig(file: string, options: LoadConfigOptions = {}, allowConflict = false): WorkspaceConfig {
  let raw: unknown;
  try {
    raw = JSON.parse(fs.readFileSync(file, 'utf8'));
  } catch (error) {
    const reason = error instanceof Error ? error.message : String(error);
    throw new TugError('config-invalid', `${path.basename(file)} is not valid JSON: ${reason}`, { file });
  }
  const top = asRecord(raw, path.basename(file));
  rejectUnknown(top, LEGACY_KEYS, 'top-level');

  const name = assertWorkspaceName(requireString(top, 'name', 'top-level'));
  const dir = path.dirname(file);

  const hostsRaw = asRecord(top.hosts, 'hosts');
  const aliases = Object.keys(hostsRaw);
  if (aliases.length === 0) throw new TugError('config-invalid', 'hosts must declare at least one host');

  // A legacy workspace file does not carry an allowlist. When a shared
  // registry exists, its policy still applies to aliases it knows about.
  const registryFile = path.join(configDirOf(options), 'hosts.json');
  const registry = fs.existsSync(registryFile)
    ? readHostRegistry(registryFile, false)
    : emptyHostRegistry();

  const hosts: Record<string, HostConfig> = {};
  for (const alias of aliases) {
    assertAlias(alias);
    const entry = asRecord(hostsRaw[alias], `hosts.${alias}`);
    rejectUnknown(entry, LEGACY_HOST_KEYS, `hosts.${alias}`);
    const ssh = assertSshTarget(requireString(entry, 'ssh', `hosts.${alias}`));
    const port = entry.port === undefined ? 22 : requirePort(entry.port, `hosts.${alias}.port`);
    const rootBase = path.basename(file) === LEGACY_WORKSPACE_FILE ? LEGACY_ROOT_BASE : undefined;
    const root = entry.root === undefined
      ? defaultRemoteRoot(name, rootBase)
      : assertRemoteRoot(requireString(entry, 'root', `hosts.${alias}`));
    const tags = readTags(entry.tags, `hosts.${alias}.tags`);
    const registered = registry.hosts[alias];
    if (
      registered
      && (!('ssh' in registered) || registered.ssh !== ssh || (registered.port ?? 22) !== port)
      && !allowConflict
    ) {
      throw new TugError('config-invalid', `legacy host ${JSON.stringify(alias)} conflicts with the shared registry target`, {
        file,
        hint: 'run `tug init --force` to migrate the legacy target, or align the shared registry entry first',
      });
    }
    const allow = registered?.allow;
    const maxReplicas = entry.maxReplicas === undefined
      ? registered?.maxReplicas ?? DEFAULT_MAX_REPLICAS
      : requireMaxReplicas(entry.maxReplicas, `hosts.${alias}.maxReplicas`);
    const replicaIdleHours = entry.replicaIdleHours === undefined
      ? registered?.replicaIdleHours ?? DEFAULT_REPLICA_IDLE_HOURS
      : requireReplicaIdleHours(entry.replicaIdleHours, `hosts.${alias}.replicaIdleHours`);
    hosts[alias] = resolveHost(alias, {
      ssh,
      port,
      tags,
      ...(allow === undefined ? {} : { allow: [...allow] }),
      maxReplicas,
      replicaIdleHours,
    }, root);
  }

  return {
    name,
    label: name,
    dir,
    file,
    hosts,
    excludes: readExcludes(top),
    env: readEnv(top),
    shell: readShell(top),
    source: 'legacy',
  };
}

function readHostRegistry(file: string, missingEmpty: boolean): HostRegistry {
  if (!fs.existsSync(file)) {
    if (missingEmpty) return emptyHostRegistry();
    throw new TugError('config-missing', `no Tug host registry at ${file}`, {
      file,
      hint: 'run `tug init --host <alias> --ssh <user@host>` in the project to create it',
    });
  }
  return parseHostRegistry(readJson(file), file);
}

function readProjectConfig(file: string, missingEmpty: boolean, nameFallback: string): ProjectConfigFile {
  if (!fs.existsSync(file)) {
    if (missingEmpty) return defaultProjectConfig(nameFallback);
    throw new TugError('config-missing', `no Tug project configuration at ${file}`, {
      file,
      hint: 'run `tug init` in the project or call the `tug_init` tool to create it',
    });
  }
  return parseProjectConfig(readJson(file), file, nameFallback);
}

function parseHostRegistry(value: unknown, file: string): HostRegistry {
  const top = asRecord(value, 'hosts.json');
  rejectUnknown(top, HOST_REGISTRY_KEYS, 'hosts.json');
  const version = top.version === undefined ? CONFIG_VERSION : requireConfigVersion(top.version, 'hosts.json.version');
  const hostsRaw = asRecord(top.hosts, 'hosts');
  const hosts: Record<string, HostRegistryEntry> = {};
  for (const alias of Object.keys(hostsRaw)) {
    assertAlias(alias);
    const entry = asRecord(hostsRaw[alias], `hosts.${alias}`);
    rejectUnknown(entry, HOST_ENTRY_KEYS, `hosts.${alias}`);
    const common = resolveRegistryCommon(entry, `hosts.${alias}`);
    const hasTransport = entry.transport !== undefined;
    const hasSsh = entry.ssh !== undefined || entry.port !== undefined;
    if (hasTransport && hasSsh) {
      throw new TugError('config-invalid', `hosts.${alias} must have either ssh/port or transport, never both`);
    }
    if (hasTransport) {
      hosts[alias] = { transport: readIrohTransport(entry.transport, `hosts.${alias}.transport`), ...common };
      continue;
    }
    const ssh = assertSshTarget(requireString(entry, 'ssh', `hosts.${alias}`));
    const port = entry.port === undefined ? undefined : requirePort(entry.port, `hosts.${alias}.port`);
    hosts[alias] = {
      ssh,
      ...(port === undefined ? {} : { port }),
      ...common,
    };
  }
  if (Object.keys(hosts).length === 0) {
    throw new TugError('config-invalid', `${file} must declare at least one host`);
  }
  return { version, hosts };
}

function resolveRegistryCommon(
  entry: Record<string, unknown>,
  where: string,
): Pick<HostRegistryCommon, 'tags' | 'allow' | 'maxReplicas' | 'replicaIdleHours'> {
  const tags = readTags(entry.tags, `${where}.tags`);
  const allow = readAllow(entry.allow, `${where}.allow`);
  const maxReplicas = entry.maxReplicas === undefined
    ? undefined
    : requireMaxReplicas(entry.maxReplicas, `${where}.maxReplicas`);
  const replicaIdleHours = entry.replicaIdleHours === undefined
    ? undefined
    : requireReplicaIdleHours(entry.replicaIdleHours, `${where}.replicaIdleHours`);
  return {
    ...(tags.length === 0 ? {} : { tags }),
    // An explicit empty array denies every operation; an absent key keeps the
    // compatibility default of allowing all operations.
    ...(allow === undefined ? {} : { allow }),
    ...(maxReplicas === undefined ? {} : { maxReplicas }),
    ...(replicaIdleHours === undefined ? {} : { replicaIdleHours }),
  };
}

function readIrohTransport(value: unknown, where: string): IrohTransport {
  const entry = asRecord(value, where);
  rejectUnknown(entry, IROH_KEYS, where);
  if (entry.kind !== 'iroh') {
    throw new TugError('config-invalid', `${where}.kind must be "iroh"`);
  }
  let nodeId: string;
  try {
    nodeId = normalizeIrohNodeId(requireString(entry, 'nodeId', where));
  } catch (error) {
    throw new TugError('config-invalid', `${where}.nodeId must be exactly 64 hexadecimal characters`, {
      detail: error instanceof Error ? error.message : String(error),
    });
  }
  let relay: string | undefined;
  if (entry.relay !== undefined) {
    try {
      relay = normalizeIrohRelay(requireString(entry, 'relay', where));
    } catch (error) {
      throw new TugError('config-invalid', `${where}.relay must be n0, disabled or an http(s) URL`, {
        detail: error instanceof Error ? error.message : String(error),
      });
    }
  }
  let addrs: string[] | undefined;
  if (entry.addrs !== undefined) {
    if (!Array.isArray(entry.addrs)) {
      throw new TugError('config-invalid', `${where}.addrs must be an array`);
    }
    addrs = entry.addrs.map((addr, index) => {
      if (typeof addr !== 'string') {
        throw new TugError('config-invalid', `${where}.addrs[${index}] must be a string`);
      }
      return normalizeIrohAddr(addr);
    });
  }
  return {
    kind: 'iroh',
    nodeId,
    ...(relay === undefined ? {} : { relay }),
    ...(addrs === undefined ? {} : { addrs }),
  };
}

function parseProjectConfig(value: unknown, file: string, nameFallback: string): ProjectConfigFile {
  const top = asRecord(value, 'workspaces.json');
  rejectUnknown(top, PROJECT_KEYS, 'project configuration');
  const version = top.version === undefined ? CONFIG_VERSION : requireConfigVersion(top.version, 'project.version');
  const name = top.name === undefined
    ? nameFallback
    : assertWorkspaceName(requireString(top, 'name', 'project'));
  if (top.scope !== undefined && top.scope !== 'name' && top.scope !== 'checkout') {
    throw new TugError('config-invalid', `${file} has an invalid project.scope`);
  }
  // Preserve an explicit `name` scope so a later panel save cannot silently
  // turn a shared workspace into a per-checkout one.
  const scope = top.scope === 'checkout' || top.scope === 'name' ? top.scope : undefined;
  const hosts = top.hosts === undefined
    ? undefined
    : requireStringArray(top.hosts, 'project.hosts');
  for (const alias of hosts ?? []) assertAlias(alias);
  const requires = top.requires === undefined
    ? []
    : requireStringArray(top.requires, 'project.requires');
  for (const tag of requires) assertTag(tag);
  const rootBase = top.rootBase === undefined
    ? undefined
    : assertRemoteRoot(requireString(top, 'rootBase', 'project'));
  const roots: Record<string, string> = {};
  if (top.roots !== undefined) {
    const raw = asRecord(top.roots, 'project.roots');
    for (const [alias, root] of Object.entries(raw)) {
      assertAlias(alias);
      roots[alias] = assertRemoteRoot(requireString({ root }, 'root', 'project.roots'));
    }
  }
  return {
    version,
    name,
    ...(scope === undefined ? {} : { scope }),
    ...(hosts === undefined ? {} : { hosts }),
    ...(requires.length === 0 ? {} : { requires }),
    ...(rootBase === undefined ? {} : { rootBase }),
    roots,
    excludes: readExcludes(top),
    env: readEnv(top),
    shell: readShell(top),
  };
}

function validateProjectSelection(project: ProjectConfigFile, registry: HostRegistry, paths: ConfigPaths): void {
  const requires = project.requires ?? [];
  const explicit = project.hosts;
  if (explicit !== undefined && explicit.length === 0) {
    throw new TugError('config-invalid', 'project.hosts is an empty allowlist', {
      file: paths.projectFile,
      hint: 'omit project.hosts to use every host in the global registry',
    });
  }
  if (explicit !== undefined && new Set(explicit).size !== explicit.length) {
    throw new TugError('config-invalid', 'project.hosts contains duplicate aliases', {
      file: paths.projectFile,
    });
  }
  if (new Set(requires).size !== requires.length) {
    throw new TugError('config-invalid', 'project.requires contains duplicate tags', {
      file: paths.projectFile,
    });
  }
  const missing = (explicit ?? []).filter((alias) => !registry.hosts[alias]);
  if (missing.length > 0) {
    throw new TugError('config-invalid', `unknown host alias(es): ${missing.join(', ')}`, {
      file: paths.hostsFile,
      hint: 'define the host in the global registry or remove it from the project',
    });
  }
  const mismatched = (explicit ?? []).flatMap((alias) => {
    const tags = registry.hosts[alias]?.tags ?? [];
    const unsatisfied = requires.filter((tag) => !tags.includes(tag));
    return unsatisfied.length === 0 ? [] : [{ alias, unsatisfied }];
  });
  if (mismatched.length > 0) {
    const detail = mismatched
      .map(({ alias, unsatisfied }) => `${alias} lacks ${unsatisfied.join(', ')}`)
      .join('; ');
    throw new TugError('config-invalid', `selected host(s) do not satisfy project.requires: ${detail}`, {
      file: paths.hostsFile,
      hint: 'fix the host tags or remove the host from project.hosts',
    });
  }
  const unknownRoots = Object.keys(project.roots).filter((alias) => !registry.hosts[alias]);
  if (unknownRoots.length > 0) {
    throw new TugError('config-invalid', `project.roots names unknown host(s): ${unknownRoots.join(', ')}`, {
      file: paths.hostsFile,
      hint: 'remove the root override or define the host in the global registry',
    });
  }
  const selected = selectedAliases(project, registry);
  const extraRoots = Object.keys(project.roots).filter((alias) => !selected.includes(alias));
  if (extraRoots.length > 0) {
    throw new TugError('config-invalid', `roots for unselected host(s): ${extraRoots.join(', ')}`, {
      file: paths.projectFile,
      hint: 'remove the root override or select the host explicitly',
    });
  }
  if (selected.length === 0) {
    throw new TugError(
      'config-invalid',
      requires.length > 0
        ? `no configured host satisfies requires: ${requires.join(', ')}`
        : 'the host registry has no selectable hosts',
      {
        file: paths.hostsFile,
        hint: requires.length > 0
          ? 'add a host with these tags or relax project.requires'
          : 'add a host to the global registry',
      },
    );
  }
}

function documentsFromConfig(config: WorkspaceConfig, paths: ConfigPaths, sourceFile: string | null): ConfigDocuments {
  const hosts: Record<string, HostRegistryEntry> = {};
  const roots: Record<string, string> = {};
  for (const [alias, host] of Object.entries(config.hosts)) {
    const endpoint = endpointFields(host.transport);
    const common = {
      ...(host.tags.length === 0 ? {} : { tags: [...host.tags] }),
      ...(host.allow === undefined ? {} : { allow: [...host.allow] }),
      ...(host.maxReplicas === DEFAULT_MAX_REPLICAS ? {} : { maxReplicas: host.maxReplicas }),
      ...(host.replicaIdleHours === DEFAULT_REPLICA_IDLE_HOURS ? {} : { replicaIdleHours: host.replicaIdleHours }),
    };
    hosts[alias] = 'ssh' in endpoint
      ? {
        ssh: endpoint.ssh,
        ...(endpoint.port === 22 ? {} : { port: endpoint.port }),
        ...common,
      }
      : { transport: endpoint.transport, ...common };
    if (host.root !== defaultRemoteRoot(config.name)) roots[alias] = host.root;
  }
  return {
    ...paths,
    hosts: { version: CONFIG_VERSION, hosts },
    project: {
      version: CONFIG_VERSION,
      name: config.name,
      hosts: Object.keys(config.hosts),
      roots,
      excludes: [...config.excludes],
      env: { ...config.env },
      shell: config.shell,
    },
    legacy: config.source === 'legacy'
      || (sourceFile !== null
        && (path.basename(sourceFile) === WORKSPACE_FILE || path.basename(sourceFile) === LEGACY_WORKSPACE_FILE)),
    configSource: config.source === 'legacy' ? 'legacy' : 'file',
    revision: configRevision(paths),
  };
}

function emptyHostRegistry(): HostRegistry {
  return { version: CONFIG_VERSION, hosts: {} };
}

function defaultProjectConfig(name: string): ProjectConfigFile {
  return {
    version: CONFIG_VERSION,
    name,
    roots: {},
    excludes: [],
    env: {},
    shell: 'bash',
  };
}

function explicitConfigPath(options: LoadConfigOptions): string | null {
  return options.config ?? process.env.TUG_CONFIG ?? null;
}

function legacyWorkspacePath(root: string): string | null {
  for (const name of [WORKSPACE_FILE, LEGACY_WORKSPACE_FILE]) {
    const file = path.join(root, name);
    if (fs.existsSync(file)) return file;
  }
  return null;
}

function readJson(file: string): unknown {
  try {
    return JSON.parse(fs.readFileSync(file, 'utf8'));
  } catch (error) {
    const reason = error instanceof Error ? error.message : String(error);
    throw new TugError('config-invalid', `${file} is not valid JSON: ${reason}`, { file });
  }
}

function writeJson(file: string, value: unknown): void {
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  const temporary = `${file}.tmp-${process.pid}`;
  fs.writeFileSync(temporary, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600 });
  fs.renameSync(temporary, file);
  fs.chmodSync(file, 0o600);
}

function readExcludes(top: Record<string, unknown>): string[] {
  return top.excludes === undefined ? [] : requireStringArray(top.excludes, 'excludes');
}

function readAllow(value: unknown, where: string): HostOperation[] | undefined {
  if (value === undefined) return undefined;
  if (!Array.isArray(value)) throw new TugError('config-invalid', `${where} must be an array`);
  const allow = value.map((entry) => {
    if (typeof entry !== 'string' || !HOST_OPERATIONS.includes(entry as HostOperation)) {
      throw new TugError('config-invalid', `${where} entries must be one of ${HOST_OPERATIONS.join(', ')}`);
    }
    return entry as HostOperation;
  });
  if (new Set(allow).size !== allow.length) {
    throw new TugError('config-invalid', `${where} must not contain duplicates`);
  }
  return allow;
}

function readTags(value: unknown, where: string): string[] {
  if (value === undefined) return [];
  if (!Array.isArray(value)) throw new TugError('config-invalid', `${where} must be an array`);
  if (value.length > 20) throw new TugError('config-invalid', `${where} must contain at most 20 tags`);
  const tags = value.map((entry) => {
    if (typeof entry !== 'string') throw new TugError('config-invalid', `${where} entries must be strings`);
    return assertTag(entry);
  });
  if (new Set(tags).size !== tags.length) throw new TugError('config-invalid', `${where} must not contain duplicates`);
  return tags;
}

function readEnv(top: Record<string, unknown>): Record<string, string> {
  const env: Record<string, string> = {};
  if (top.env !== undefined) {
    const rawEnv = asRecord(top.env, 'env');
    for (const [key, value] of Object.entries(rawEnv)) {
      if (typeof value !== 'string') throw new TugError('config-invalid', `env.${key} must be a string`);
      if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(key)) {
        throw new TugError('config-invalid', `env.${key} is not a valid variable name`);
      }
      env[key] = value;
    }
  }
  return env;
}

function readShell(top: Record<string, unknown>): Shell {
  const shellValue = top.shell === undefined ? 'bash' : requireString(top, 'shell', 'top-level');
  if (!SHELLS.has(shellValue)) {
    throw new TugError('config-invalid', `shell ${JSON.stringify(shellValue)} must be one of ${[...SHELLS].join(', ')}`);
  }
  return shellValue as Shell;
}

function requireConfigVersion(value: unknown, where: string): number {
  if (value !== CONFIG_VERSION) {
    throw new TugError('config-invalid', `${where} must be ${CONFIG_VERSION}`);
  }
  return CONFIG_VERSION;
}

function asRecord(value: unknown, where: string): Record<string, unknown> {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) {
    throw new TugError('config-invalid', `${where} must be an object`);
  }
  return value as Record<string, unknown>;
}

function rejectUnknown(value: Record<string, unknown>, allowed: Set<string>, where: string): void {
  const unknown = Object.keys(value).filter((key) => !allowed.has(key));
  if (unknown.length > 0) {
    throw new TugError('config-invalid', `${where} has unknown key(s): ${unknown.join(', ')}`);
  }
}

function requireString(value: Record<string, unknown>, key: string, where: string): string {
  const entry = value[key];
  if (typeof entry !== 'string' || entry.length === 0) {
    throw new TugError('config-invalid', `${where}.${key} must be a non-empty string`);
  }
  return entry;
}

function requirePort(value: unknown, where: string): number {
  if (!Number.isInteger(value) || (value as number) < 1 || (value as number) > 65535) {
    throw new TugError('config-invalid', `${where} must be an integer between 1 and 65535`);
  }
  return value as number;
}

function requireMaxReplicas(value: unknown, where: string): number {
  if (!Number.isInteger(value) || (value as number) < 1 || (value as number) > MAX_REPLICAS_CAP) {
    throw new TugError('config-invalid', `${where} must be an integer between 1 and ${MAX_REPLICAS_CAP}`);
  }
  return value as number;
}

function requireReplicaIdleHours(value: unknown, where: string): number {
  if (!Number.isInteger(value) || (value as number) < 1 || (value as number) > MAX_REPLICA_IDLE_HOURS) {
    throw new TugError('config-invalid', `${where} must be an integer between 1 and ${MAX_REPLICA_IDLE_HOURS}`);
  }
  return value as number;
}

function requireStringArray(value: unknown, where: string): string[] {
  if (!Array.isArray(value)) throw new TugError('config-invalid', `${where} must be an array`);
  return value.map((entry, index) => {
    if (typeof entry !== 'string' || entry.length === 0) {
      throw new TugError('config-invalid', `${where}[${index}] must be a non-empty string`);
    }
    return entry;
  });
}

interface ExcludeRule {
  readonly pattern: string;
  matches(relPath: string, isDir: boolean): boolean;
}

/**
 * Compile the supported rsync exclude subset.
 *
 * @deprecated Legacy fallback only. A `workspace.policy` agent compiles the patterns and the
 * controller evaluates the returned AST (`src/protocol/matcher.ts`); the two matchers are not identical
 * (`build/**` matches the directory `build` only in the agent). Keep this for 0.12 agents; do not
 * use it for a new sync when `policy.compile` is available.
 *
 * - `name` matches that basename at any depth;
 * - `name/` matches directories of that name at any depth;
 * - `/name` is anchored to the workspace root;
 * - `dir/**` matches everything below a root-level `dir`;
 * - `**\/name/` matches that directory at any depth.
 *
 * A directory match also excludes everything below it, which is how rsync behaves.
 */
export function compileExcludes(patterns: readonly string[]): ExcludeMatcher {
  const rules = patterns.map(compilePattern);
  return {
    matches(relPath: string, isDir: boolean): boolean {
      const clean = relPath.replace(/\/+$/, '');
      if (clean === '' || clean === '.') return false;
      const segments = clean.split('/');
      for (let index = 1; index <= segments.length; index += 1) {
        const prefix = segments.slice(0, index).join('/');
        const prefixIsDir = index < segments.length ? true : isDir;
        for (const rule of rules) {
          if (rule.matches(prefix, prefixIsDir)) return true;
        }
      }
      return false;
    },
  };
}

function compilePattern(pattern: string): ExcludeRule {
  if (typeof pattern !== 'string' || pattern.length === 0) {
    throw new TugError('config-invalid', 'exclude patterns must be non-empty strings');
  }
  if (pattern.includes('\0')) throw new TugError('config-invalid', 'exclude patterns must not contain NUL');
  const segments = pattern.split('/');
  if (segments.includes('..')) {
    throw new TugError('config-invalid', `exclude ${JSON.stringify(pattern)} must not contain ".."`);
  }
  const anchored = pattern.startsWith('/');
  const dirOnly = pattern.endsWith('/');
  const body = pattern.replace(/^\/+/, '').replace(/\/+$/, '');
  if (body.length === 0) throw new TugError('config-invalid', `exclude ${JSON.stringify(pattern)} is empty`);
  const normalized = body.replace(/^(\*\*\/)+/, '');
  const hasSlash = normalized.includes('/');
  const expression = globToRegExp(normalized);
  const matcher = anchored
    ? new RegExp(`^${expression}$`)
    : new RegExp(hasSlash ? `(^|.*/)${expression}$` : `^${expression}$`);

  return {
    pattern,
    matches(relPath: string, isDir: boolean): boolean {
      if (dirOnly && !isDir) return false;
      const subject = anchored || hasSlash ? relPath : relPath.split('/').pop() ?? relPath;
      return matcher.test(subject);
    },
  };
}

function globToRegExp(glob: string): string {
  let out = '';
  for (let index = 0; index < glob.length; index += 1) {
    const char = glob[index];
    if (char === '*') {
      if (glob[index + 1] === '*') {
        out += '.*';
        index += 1;
      } else {
        out += '[^/]*';
      }
    } else if (char === '?') {
      out += '[^/]';
    } else if ('\\^$.|+()[]{}'.includes(char ?? '')) {
      out += `\\${String(char)}`;
    } else {
      out += String(char);
    }
  }
  return out;
}
