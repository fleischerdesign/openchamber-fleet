/**
 * Additive phase timings for one controller run.
 *
 * Timings are observational: they never change an operation's outcome, they are not part of the
 * protocol, and they are only surfaced where a caller asked for them (CLI `--json`,
 * `TUG_TIMINGS=1`, and tool result metadata).
 */
import { performance } from 'node:perf_hooks';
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
];
/** Collect phase durations for one run. `now` is injectable so tests do not depend on the clock. */
export class PhaseTimings {
    now;
    values = new Map();
    startedAt;
    finished = false;
    constructor(now = () => performance.now()) {
        this.now = now;
        this.startedAt = this.now();
    }
    add(phase, ms) {
        if (!Number.isFinite(ms) || ms < 0)
            return;
        this.values.set(phase, (this.values.get(phase) ?? 0) + ms);
    }
    /** Measure one unit of work under a phase; repeated calls accumulate. */
    async measure(phase, work) {
        const started = this.now();
        try {
            return await work();
        }
        finally {
            this.add(phase, this.now() - started);
        }
    }
    /** Close the wall-clock span. Idempotent; the first call wins. */
    finish() {
        if (this.finished)
            return;
        this.finished = true;
        this.values.set('total', Math.max(0, this.now() - this.startedAt));
    }
    /** Every phase, rounded to whole milliseconds; absent phases are `0`. */
    snapshot() {
        const result = {};
        for (const phase of RUN_PHASES) {
            result[phase] = Math.round(this.values.get(phase) ?? 0);
        }
        return result;
    }
}
/** One line for stderr; stable order and no environment or argv content. */
export function formatTimings(timings) {
    return RUN_PHASES.map((phase) => `${phase}=${timings[phase]}ms`).join(' ');
}
/** The scan counters as one stable line; `scans` must read 1 for a run that walked once. */
export function formatScanStats(scan) {
    return `scans=${scan.scans} files=${scan.files} hashed=${scan.hashed} `
        + `bytesHashed=${scan.bytesHashed} walkMs=${Math.round(scan.walkMs)} hashMs=${Math.round(scan.hashMs)} `
        + `hits=${scan.hits} racy=${scan.racy} unstable=${scan.unstable} `
        + `verifyMismatches=${scan.verifyMismatches} cache=${scan.cache} saved=${scan.saved} `
        + `loadMs=${Math.round(scan.loadMs)} saveMs=${Math.round(scan.saveMs)}`;
}
/** Emit the one-line forms when `TUG_TIMINGS=1`; never writes to stdout. */
export function emitTimings(timings, scan, env = process.env, write = (line) => process.stderr.write(line)) {
    if (env.TUG_TIMINGS !== '1')
        return;
    write(`tug: timings: ${formatTimings(timings)}\n`);
    if (scan !== undefined)
        write(`tug: scan: ${formatScanStats(scan)}\n`);
}
//# sourceMappingURL=timing.js.map