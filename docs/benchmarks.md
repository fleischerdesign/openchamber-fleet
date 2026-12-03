# Benchmarks

Measured on `cld-ops-01` (4 vCPU, 15 GB, disk-backed /tmp) with the debug agent binary on the same
host, so controller and agent share CPU and disk. This is a pessimistic bound, not a tuned number.

Command: `TUG_AGENT_BIN=agent/target/debug/tug-agent node bench/workspace.mjs --files 200000`

| Phase | 20k files | 50k files | 200k files |
|---|---|---|---|
| scan (controller, SHA-256) | 2.3 s | 6.6 s | 30.3 s |
| apply (entries + plan + commit) | 16.0 s | 37.7 s | 157.7 s |
| verify (empty plan) | 5.1 s | 11.2 s | 56.8 s |
| controller RSS | 535 MiB | 274 MiB | 438 MiB |

The 200k tree uses empty files, so all entries share one blob; this measures manifest handling and
commit file creation (with per-file fsync), not blob throughput. Two scalability defects were found
and fixed while producing these numbers: quadratic duplicate detection in `sync.entries` and
rewriting the whole journal after every page.

Known limits: apply is dominated by per-file fsync; a future batch-commit mode can trade durability
window for speed. Blob upload is one request per unique blob, so a tree of 200k *unique* files would
be limited by round trips.

## Controller scan cache (0.16.4, on by default since 0.16.5)

The cache is measured on the real topology — controller on `hom-srv-01`, release agent on
`hom-wrk-01`, C2 warm no-op — with `O = total − command` (the controller-side overhead). The cache
shipped opt-in in 0.16.4 for the C1–C7 acceptance run; since 0.16.5 it is **on by default**.
`TUG_SCAN_CACHE=off` is the 0.16.3 path, `on` and `verify` are the cache modes. Report every
sample; do not filter slow `syncBegin` samples.

### 0.16.3 baseline (measured before the cache)

| Size | Files / bytes | O p50 / p95 | scanWalk | scanHash |
|---|---|---|---|---|
| S | 2,148 | O p95 1.03 s | — | — |
| M-small | 20k / 82 MB | O p95 4.51 s | 0.80 s | 2.24 s |
| M-heavy | 20k / 1.27 GB | O p50 8.7 s | — | 6.3 s (72 %) |

Per-file cost is ~112 µs at 82 MB and ~315 µs at 1.27 GB; a cache hit removes it. Projected after
the cache: M-small ≈ 2.33 s and M-heavy ≈ 2.46 s (`O − scanHash` + ~60 ms). The flip condition: if
post-deploy M p95 of `O − scanHash` exceeds ≈ 2.9 s, the cache is required but not sufficient
(R2′); do not drop it.

### 0.16.4 acceptance run (10 samples per size)

Warm no-op (C2), `O` in seconds; `hash` is the uncached `scanHash` median:

| Size | Files / bytes | `on` p50 / p95 | `off` p50 / p95 | `off` hash |
|---|---|---|---|---|
| S | 2,149 / 2.2 MB | 0.47 / 0.51 | 0.73 / 0.77 | 0.29 |
| M-small | 20,001 / 86 MB | 1.68 / 1.73 | 3.79 / 3.94 | 2.18 |
| M-heavy | 20,001 / 1.33 GB | 1.55 / 1.63 | 8.06 / 8.38 | 6.25 |
| L | 117,001 / 480 MB | 7.20 / 7.59 | 21.32 / 21.94 | 13.39 |

The L pass is walk-bound: 2.92 s walk, 0.52 s cache load, 0 hashing. Every budget (1.5 / 3 / 3 /
10 s) is met. C1, C3, C4a/b, C5, C6 and all `verify` passes reported the required counters and zero
`verifyMismatches`; `on` and `off` produced identical `manifestDigest`s.

C7 all-miss worst case (every mtime retouched, waited past the margin), `O` in seconds:

| Size | `on` p50 / p95 | `off` p50 / p95 | ratio p50 / p95 |
|---|---|---|---|
| S | 1.40 / 1.57 | 1.33 / 1.70 | 1.056 / 0.925 |
| M-small | 6.08 / 6.78 | 5.91 / 6.37 | 1.028 / 1.063 |
| M-heavy | 9.84 / 10.87 | 11.31 / 11.97 | 0.870 / 0.908 |

S p50 is 74 ms above the 5 % bound, 54 ms of it the cache's own load and save; its hash pass is
faster with the cache and `off` alone spans 1.33–1.70 s. The first C7 run measured an 11 % surcharge
at M-small; it came from a fresh 64 KiB read buffer per file in the miss path, fixed before 0.16.5
by one buffer per scan. M-heavy is faster with the cache because the owned-fd read loop beats
`createReadStream` on 64 KiB files.

### Acceptance matrix

| Scenario | Required counters (`on`) | Required timing |
|---|---|---|
| C1 cold (no cache file) | `cache=absent`, `hashed=files`, `saved=written` | none |
| C2 warm no-op | `hits=files`, `hashed=0`, `bytesHashed=0`, `saved=unchanged`, `scans=1` | O p95 ≤ 1.5 s at S, ≤ 3 s at M-small and M-heavy; L reported |
| C3 one edit (run < 3 s after edit) | `hashed=1`, `racy=1`; next run `hashed=1`, `racy=0`, `saved=written` | — |
| C4a / C4b 1 % / 10 % changed | `hashed` ≈ 1 % / 10 % of files | — |
| C5 another owner's digest | counters as C2 | — |
| C6 `sync=never` | `scans=0` | — |
| C7 worst case: retouch all mtimes, wait > 3 s, run once; repeat per sample | `hashed=files`, `racy=0`, `unstable=0`, `saved=written` | `on` p50 ≤ `off` p50 × 1.05 and p95 ≤ `off` p95 × 1.10, at S and M |
| C7 racy (run immediately after touch), informational | `racy=files`, nothing new stored | — |
| every scenario, `verify` | `verifyMismatches=0` | — |
| every scenario, `on` vs `off` | identical `manifestDigest` | — |

### How to run

Use the release agent on the real topology and 10 samples per size. For each scenario run once with
`TUG_SCAN_CACHE=off`, once with `on` (or unset, the default), and once with `verify`; sizes are S,
M-small, M-heavy and L. Read the counters from `tug run --json` (`scan.*`) or `tug_run` metadata,
and record controller RSS, `loadMs`, `saveMs`, the agent's `repaired`/`sweepSkipped`, and for L the
full phase breakdown to decide on a bounded-concurrency walk (R3). The numbers above are the 0.16.4
acceptance run; re-measure after a change to the scan or cache path.
