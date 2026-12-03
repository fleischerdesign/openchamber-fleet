import { hostAllows } from './config.js';
import type { HostConfig } from './config.js';
import { execCommand, poolStatus } from './protocol/operations.js';
import type { AgentClient } from './protocol/client.js';
import { scratchIdentity } from './scratch.js';

/**
 * Controller-side drift diagnostic for processes that hold a replica root.
 *
 * Protocol 1.3 has no agent RPC for this, so it runs one fixed script through the existing
 * unmanaged `exec.start` on a private scratch workspace. The scan is observational: it reads
 * `/proc`, resolves real paths and prints NUL-separated records. The controller joins the result
 * with `replica.list`: a process in a FREE replica is an unclaimed process.
 */

/** One process path the scan reported and the controller matched to a replica. */
export interface ProcessMatch {
  readonly pid: number;
  /** Replica the path belongs to; `null` when the path is outside every known replica layout. */
  readonly replicaId: number | null;
  /** Pool state at the time of the report; `null` when the replica is not listed. */
  readonly state: string | null;
  readonly path: string;
}

/** The additive `processes` report attached to a status answer. */
export interface ProcessReport {
  readonly available: boolean;
  readonly reason: string | null;
  /** Distinct pids whose paths matched the root namespace. */
  readonly scanned: number;
  readonly truncated: boolean;
  /** A process in a replica whose claim is free. */
  readonly unclaimed: ProcessMatch[];
  /** A process in a replica that is HELD or SYNCING. */
  readonly claimed: ProcessMatch[];
  /** A process in a STALE replica; the journal is free, so it is reported separately. */
  readonly stale: ProcessMatch[];
  /** A path in the namespace that names no listed replica. */
  readonly unknown: ProcessMatch[];
}

export interface ProcessScan {
  readonly available: boolean;
  readonly reason: string | null;
  readonly truncated: boolean;
  readonly records: readonly { pid: number; path: string }[];
}

export interface ReplicaStateRow {
  readonly replicaId: number;
  readonly state: string;
}

/**
 * Fixed scan script. `$1` is the absolute replica-0 root, `$2` defaults to `/proc` (tests pass a
 * fake tree). Output: repeated `pid\0path\0`, then `truncated\0\0` when the record cap was hit, or
 * `unavailable\0reason\0` when `/proc` cannot be read. `realpath` resolves symlinked components;
 * when it is missing the raw target is used, which only narrows the match.
 */
export const PROCESS_SCAN_SCRIPT = [
  'root=$1',
  'proc=${2:-/proc}',
  `emit() { printf '%s\\000%s\\000' "$1" "$2"; }`,
  'if [ ! -d "$proc" ]; then emit unavailable no-proc; exit 0; fi',
  'count=0',
  'for entry in "$proc"/[0-9]*; do',
  '  [ -d "$entry" ] || continue',
  '  pid=${entry##*/}',
  '  [ "$pid" = "$$" ] && continue',
  '  target=$(readlink "$entry/cwd" 2>/dev/null) || target=',
  '  if [ -n "$target" ]; then',
  '    resolved=$(realpath -- "$target" 2>/dev/null) || resolved=$target',
  '    case "$resolved" in',
  '      "$root"|"$root"/*|"$root".tug/replicas/*)',
  '        emit "$pid" "$resolved"',
  '        count=$((count + 1))',
  '        ;;',
  '    esac',
  '  fi',
  '  for fd in "$entry"/fd/*; do',
  '    target=$(readlink "$fd" 2>/dev/null) || continue',
  '    [ -n "$target" ] || continue',
  '    case "$target" in /*) ;; *) continue ;; esac',
  '    resolved=$(realpath -- "$target" 2>/dev/null) || resolved=$target',
  '    case "$resolved" in',
  '      "$root"|"$root"/*|"$root".tug/replicas/*)',
  '        emit "$pid" "$resolved"',
  '        count=$((count + 1))',
  '        if [ "$count" -ge 20000 ]; then emit truncated ""; exit 0; fi',
  '        ;;',
  '    esac',
  '  done',
  'done',
].join('\n');

/** The argv handed to the unmanaged exec; never interpolated by a shell. */
export function processScanArgv(root: string, procRoot = '/proc'): string[] {
  return ['sh', '-c', PROCESS_SCAN_SCRIPT, 'tug-process-scan', root, procRoot];
}

/** Parse the NUL-separated scan output. Malformed pairs are ignored, never guessed. */
export function parseProcessScan(stdout: string): ProcessScan {
  const tokens = stdout.split('\0');
  if (tokens.length > 0 && tokens[tokens.length - 1] === '') tokens.pop();
  const records: { pid: number; path: string }[] = [];
  let available = true;
  let reason: string | null = null;
  let truncated = false;
  for (let index = 0; index + 1 < tokens.length; index += 2) {
    const key = tokens[index] as string;
    const value = tokens[index + 1] as string;
    if (key === 'unavailable') {
      available = false;
      reason = value.length > 0 ? value : 'unavailable';
      continue;
    }
    if (key === 'truncated') {
      truncated = true;
      continue;
    }
    if (!/^\d+$/.test(key)) continue;
    if (value.length === 0) continue;
    records.push({ pid: Number(key), path: value });
  }
  return { available, reason, truncated, records };
}

/** Strip trailing slashes so a configured root compares like the agent's normalized root. */
function normalizeRoot(root: string): string {
  const trimmed = root.replace(/\/+$/, '');
  return trimmed.length === 0 ? root : trimmed;
}

/**
 * Map one absolute path to a replica.
 *
 * Replica 0 is the configured root itself; a derived replica lives below
 * `<root>.tug/replicas/<id>`. The prefix must end at a path boundary, so `/srv/app-old` never
 * matches `/srv/app`.
 */
export function replicaIdForPath(root: string, path: string): number | null {
  const base = normalizeRoot(root);
  if (path === base || path.startsWith(`${base}/`)) return 0;
  const derived = `${base}.tug/replicas/`;
  if (!path.startsWith(derived)) return null;
  const match = /^(\d+)(?:\/|$)/.exec(path.slice(derived.length));
  return match === null ? null : Number(match[1]);
}

/**
 * Join scan records with the replica pool. One row per (pid, replica) keeps the first path, which
 * is the process cwd when it had one.
 */
export function joinProcessScan(
  root: string,
  scan: ProcessScan,
  replicas: readonly ReplicaStateRow[],
): ProcessReport {
  const stateById = new Map(replicas.map((replica) => [replica.replicaId, replica.state]));
  const seen = new Set<string>();
  const pids = new Set<number>();
  const matches: ProcessMatch[] = [];
  for (const record of scan.records) {
    pids.add(record.pid);
    const replicaId = replicaIdForPath(root, record.path);
    const key = `${record.pid}\0${replicaId ?? 'none'}`;
    if (seen.has(key)) continue;
    seen.add(key);
    matches.push({
      pid: record.pid,
      replicaId,
      state: replicaId === null ? null : stateById.get(replicaId) ?? null,
      path: record.path,
    });
  }
  matches.sort((left, right) => left.pid - right.pid || (left.replicaId ?? -1) - (right.replicaId ?? -1));
  const unclaimed: ProcessMatch[] = [];
  const claimed: ProcessMatch[] = [];
  const stale: ProcessMatch[] = [];
  const unknown: ProcessMatch[] = [];
  for (const match of matches) {
    if (match.replicaId === null || match.state === null) unknown.push(match);
    else if (match.state === 'FREE') unclaimed.push(match);
    else if (match.state === 'HELD' || match.state === 'SYNCING') claimed.push(match);
    else if (match.state === 'STALE') stale.push(match);
    else unknown.push(match);
  }
  return {
    available: scan.available,
    reason: scan.reason,
    scanned: pids.size,
    truncated: scan.truncated,
    unclaimed,
    claimed,
    stale,
    unknown,
  };
}

/** A report for a host or scan that cannot answer; status never fails because of it. */
export function unavailableProcessReport(reason: string): ProcessReport {
  return {
    available: false,
    reason,
    scanned: 0,
    truncated: false,
    unclaimed: [],
    claimed: [],
    stale: [],
    unknown: [],
  };
}

export interface InspectProcessesOptions {
  readonly workspaceId: string;
  readonly host: HostConfig;
  /** Absolute replica-0 root, as the agent resolved it. */
  readonly root: string;
  /** Seed for the scratch workspace; the session id where one exists. */
  readonly seed: string;
  readonly signal?: AbortSignal;
}

const PROCESS_SCAN_TIMEOUT_MS = 30_000;

/**
 * Run the fixed scan through a private scratch workspace and join it with the pool.
 * Never throws: a host that forbids scratch, a full disk, an unreadable `/proc` or a scan that is
 * killed all report `available:false` with a reason.
 */
export async function inspectProcesses(
  client: AgentClient,
  options: InspectProcessesOptions,
): Promise<ProcessReport> {
  if (!hostAllows(options.host, 'scratch')) {
    return unavailableProcessReport(`host ${options.host.alias} does not allow scratch`);
  }
  // The private scratch window needs no registry: a stable id and root are enough, and the
  // selected host keeps its endpoint and policy.
  const scratch = scratchIdentity(options.seed);
  let scan: ProcessScan;
  try {
    const result = await execCommand(client, {
      workspaceId: scratch.workspaceId,
      root: scratch.root,
      argv: processScanArgv(options.root),
      timeoutMs: PROCESS_SCAN_TIMEOUT_MS,
      unmanaged: true,
      ...(options.signal === undefined ? {} : { signal: options.signal }),
    });
    if (result.state !== 'succeeded' || result.exitCode !== 0) {
      return unavailableProcessReport(`scan ${result.state}${result.exitCode === null ? '' : ` (exit ${result.exitCode})`}`);
    }
    scan = parseProcessScan(result.stdout.toString('utf8'));
  } catch (error) {
    return unavailableProcessReport(error instanceof Error ? error.message : String(error));
  }
  let replicas: ReplicaStateRow[] = [];
  try {
    const pool = await poolStatus(client, options.workspaceId, options.host.root, options.signal);
    replicas = (pool?.replicas ?? []).map((replica) => ({ replicaId: replica.replicaId, state: replica.state }));
  } catch {
    // A replica list that cannot be read leaves every matched path unclassified rather than
    // failing the diagnostic.
  }
  return joinProcessScan(options.root, scan, replicas);
}
