/**
 * Additive phase timings for one controller run.
 *
 * Timings are observational: they never change an operation's outcome, they are not part of the
 * protocol, and they are only surfaced where a caller asked for them (CLI `--json`,
 * `TUG_TIMINGS=1`, and tool result metadata).
 */

import { performance } from 'node:perf_hooks';
import type { ScanStats } from './protocol/workspace.js';

/** Every phase a managed run can report. A phase that did not run stays `0`. */
export const RUN_PHASES = [
  /** Compiling excludes through `policy.compile`, locally and on the agent. */
  'matcherCompile',
  /** Reading directories and lstat-ing entries during the local source scan. */
  'scanWalk',
  /** Hashing regular files during the local source scan. */
  'scanHash',
  /** Loading the advisory scan cache before the walk. */
  'scanCacheLoad',
  /** Saving the scan cache after a successful walk. */
  'scanCacheSave',
  /** Acquiring the replica claim, including waiting for a free replica. */
  'claimAcquire',
  /** `sync.begin` (or the preview begin for a plan). */
  'syncBegin',
  /** Sending entries and uploading needed blobs. */
  'entriesUpload',
  /** `sync.plan` and its pages (or the preview plan and its pages). */
  'plan',
  /** `sync.commit`. */
  'commit',
  /** `exec.start`, including the agent's establish/verify pass. */
  'execStartRtt',
  /** From the accepted start to the terminal state, including stream collection. */
  'command',
  /** Releasing the claim. */
  'release',
  /** Wall-clock time of the whole call. */
  'total',
] as const;

export type RunPhase = (typeof RUN_PHASES)[number];

/** Every phase key, always present, in milliseconds. */
export type RunTimings = { readonly [K in RunPhase]: number };

/** A sink an operation reports its phases to; the controller passes one down from `runWorkspace`. */
export interface PhaseTimingSink {
  add(phase: RunPhase, ms: number): void;
}

/** Collect phase durations for one run. `now` is injectable so tests do not depend on the clock. */
export class PhaseTimings implements PhaseTimingSink {
  private readonly values = new Map<RunPhase, number>();
  private readonly startedAt: number;
  private finished = false;

  constructor(private readonly now: () => number = () => performance.now()) {
    this.startedAt = this.now();
  }

  add(phase: RunPhase, ms: number): void {
    if (!Number.isFinite(ms) || ms < 0) return;
    this.values.set(phase, (this.values.get(phase) ?? 0) + ms);
  }

  /** Measure one unit of work under a phase; repeated calls accumulate. */
  async measure<T>(phase: RunPhase, work: () => Promise<T> | T): Promise<T> {
    const started = this.now();
    try {
      return await work();
    } finally {
      this.add(phase, this.now() - started);
    }
  }

  /** Close the wall-clock span. Idempotent; the first call wins. */
  finish(): void {
    if (this.finished) return;
    this.finished = true;
    this.values.set('total', Math.max(0, this.now() - this.startedAt));
  }

  /** Every phase, rounded to whole milliseconds; absent phases are `0`. */
  snapshot(): RunTimings {
    const result = {} as Record<RunPhase, number>;
    for (const phase of RUN_PHASES) {
      result[phase] = Math.round(this.values.get(phase) ?? 0);
    }
    return result as RunTimings;
  }
}

/** One line for stderr; stable order and no environment or argv content. */
export function formatTimings(timings: RunTimings): string {
  return RUN_PHASES.map((phase) => `${phase}=${timings[phase]}ms`).join(' ');
}

/** The scan counters as one stable line; `scans` must read 1 for a run that walked once. */
export function formatScanStats(scan: ScanStats): string {
  return `scans=${scan.scans} files=${scan.files} hashed=${scan.hashed} `
    + `bytesHashed=${scan.bytesHashed} walkMs=${Math.round(scan.walkMs)} hashMs=${Math.round(scan.hashMs)} `
    + `hits=${scan.hits} racy=${scan.racy} unstable=${scan.unstable} `
    + `verifyMismatches=${scan.verifyMismatches} cache=${scan.cache} saved=${scan.saved} `
    + `loadMs=${Math.round(scan.loadMs)} saveMs=${Math.round(scan.saveMs)}`;
}

/** Emit the one-line forms when `TUG_TIMINGS=1`; never writes to stdout. */
export function emitTimings(
  timings: RunTimings,
  scan?: ScanStats,
  env: NodeJS.ProcessEnv = process.env,
  write: (line: string) => void = (line) => process.stderr.write(line),
): void {
  if (env.TUG_TIMINGS !== '1') return;
  write(`tug: timings: ${formatTimings(timings)}\n`);
  if (scan !== undefined) write(`tug: scan: ${formatScanStats(scan)}\n`);
}
