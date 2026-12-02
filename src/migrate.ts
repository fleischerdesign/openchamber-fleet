/** One-time migration from the product's Fleet names to Tug. */

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { TugError } from './errors.js';

/** The repository-local workspace file `--workspace-file` writes. */
export const WORKSPACE_FILE = 'tug.json';
/** The pre-0.16 workspace file, still accepted as input. */
export const LEGACY_WORKSPACE_FILE = 'fleet.json';

const CONFIG_DIR = 'openchamber-tug';
const LEGACY_CONFIG_DIR = 'openchamber-fleet';
const STATE_DIR = 'openchamber-tug';
const LEGACY_STATE_DIR = 'openchamber-fleet';
/** Existing projects keep the roots 0.15 computed for them. */
export const LEGACY_ROOT_BASE = '~/.cache/openchamber-fleet';

const LEGACY_ENV = {
  configDir: 'FLEET_CONFIG_DIR',
  stateDir: 'FLEET_STATE_DIR',
  agentPath: 'FLEET_AGENT_PATH',
  sshPath: 'FLEET_SSH_PATH',
  irohBin: 'FLEET_IROH_BIN',
} as const;

const warned = new Set<string>();

/** Test seam: a warning is emitted once per process, not once per call site. */
export function resetMigrationWarningsForTest(): void {
  warned.clear();
}

/**
 * Read a renamed environment variable. The new name always wins; the old name is a one-release
 * fallback with a single warning. Test hooks are deliberately not listed here.
 */
export function compatEnv(
  name: string,
  legacy: string,
  env: NodeJS.ProcessEnv = process.env,
): string | undefined {
  const current = env[name];
  if (typeof current === 'string' && current.length > 0) return current;
  const old = env[legacy];
  if (typeof old !== 'string' || old.length === 0) return undefined;
  if (!warned.has(legacy)) {
    warned.add(legacy);
    console.warn(`tug: ${legacy} is deprecated and will be removed in a later release; use ${name}`);
  }
  return old;
}

/** Fleet-era environment overrides, one function per variable so the old spelling lives only here. */
export function configDirOverride(env: NodeJS.ProcessEnv = process.env): string | undefined {
  return compatEnv('TUG_CONFIG_DIR', LEGACY_ENV.configDir, env);
}

export function stateDirOverride(env: NodeJS.ProcessEnv = process.env): string | undefined {
  return compatEnv('TUG_STATE_DIR', LEGACY_ENV.stateDir, env);
}

export function agentPathOverride(env: NodeJS.ProcessEnv = process.env): string | undefined {
  return compatEnv('TUG_AGENT_PATH', LEGACY_ENV.agentPath, env);
}

export function sshPathOverride(env: NodeJS.ProcessEnv = process.env): string | undefined {
  return compatEnv('TUG_SSH_PATH', LEGACY_ENV.sshPath, env);
}

export function irohBinOverride(env: NodeJS.ProcessEnv = process.env): string | undefined {
  return compatEnv('TUG_IROH_BIN', LEGACY_ENV.irohBin, env);
}

function homeOf(env: NodeJS.ProcessEnv): string {
  const home = env.HOME ?? env.USERPROFILE;
  if (home && path.isAbsolute(home)) return home;
  return os.homedir();
}

function configBase(env: NodeJS.ProcessEnv): string {
  const xdg = env.XDG_CONFIG_HOME;
  return xdg ? path.resolve(xdg) : path.join(homeOf(env), '.config');
}

function stateBase(env: NodeJS.ProcessEnv): string {
  return path.join(homeOf(env), '.local', 'state');
}

/** The default config directory for the current environment, before overrides. */
export function defaultConfigDir(env: NodeJS.ProcessEnv = process.env): string {
  return path.join(configBase(env), CONFIG_DIR);
}

/** The default state directory for the current environment, before overrides. */
export function defaultStateDir(env: NodeJS.ProcessEnv = process.env): string {
  return path.join(stateBase(env), STATE_DIR);
}

function migrateDir(oldDir: string, newDir: string): boolean {
  if (!fs.existsSync(oldDir)) return false;
  if (fs.existsSync(newDir)) {
    throw new TugError(
      'migration-conflict',
      `MIGRATION_CONFLICT both ${oldDir} and ${newDir} exist; move one aside before starting Tug`,
      { old: oldDir, new: newDir },
    );
  }
  fs.renameSync(oldDir, newDir);
  return true;
}

/**
 * Existing split projects have no explicit root when they used the old default. Record the old
 * base in the project file so a migrated project keeps its remote root; a project created after
 * the migration has no `rootBase` and uses the new default.
 */
function keepLegacyRootBase(configDir: string): void {
  const directory = path.join(configDir, 'workspaces');
  let entries: fs.Dirent[];
  try {
    entries = fs.readdirSync(directory, { withFileTypes: true });
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return;
    throw error;
  }
  for (const entry of entries) {
    if (!entry.isFile() || !entry.name.endsWith('.json')) continue;
    const file = path.join(directory, entry.name);
    let value: unknown;
    try {
      value = JSON.parse(fs.readFileSync(file, 'utf8'));
    } catch {
      continue;
    }
    if (value === null || typeof value !== 'object' || Array.isArray(value)) continue;
    const project = value as Record<string, unknown>;
    if (project.rootBase !== undefined) continue;
    project.rootBase = LEGACY_ROOT_BASE;
    const temporary = `${file}.tmp-${process.pid}`;
    fs.writeFileSync(temporary, `${JSON.stringify(project, null, 2)}\n`, { mode: 0o600 });
    fs.renameSync(temporary, file);
  }
}

/**
 * Move the default controller directories once, before configuration or state is read.
 *
 * An explicit TUG_CONFIG_DIR/TUG_STATE_DIR (or its Fleet-era fallback) opts out of the default
 * move: the caller already chose the directory. Renaming the state directory keeps `iroh.key`,
 * the job spool and supervisor.json byte-identical.
 */
export function migrateControllerState(env: NodeJS.ProcessEnv = process.env): void {
  const configOverride = configDirOverride(env);
  if (configOverride === undefined) {
    const configDir = path.join(configBase(env), CONFIG_DIR);
    if (migrateDir(path.join(configBase(env), LEGACY_CONFIG_DIR), configDir)) {
      keepLegacyRootBase(configDir);
    }
  }
  const stateOverride = stateDirOverride(env);
  if (stateOverride === undefined) {
    migrateDir(
      path.join(stateBase(env), LEGACY_STATE_DIR),
      path.join(stateBase(env), STATE_DIR),
    );
  }
}
