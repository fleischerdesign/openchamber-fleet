# ADR-0014: controller scan cache

**Status:** accepted (0.16.4); amended 0.16.5 (default on)

## Context

After one-scan-per-run (0.16.3), C2 overhead at 20k files is 4.5–8.7 s against a 3 s budget;
`scanHash` is 50–72 % of it and is per-file cost, not bytes.

## Decision

The controller keeps an advisory per-root digest cache in `<state root>/scan-cache/v1/`. A cached
digest is used only when this scan's `lstat` identity `(dev, ino, mode, size, mtimeMs, ctimeMs)`
equals the recorded one. An entry is recorded only if its ctime and mtime are older than scan start
minus 3 s and the opened descriptor is the same inode. The file is checksummed, owner-only, never
followed through symlinks and discarded whole on any validation failure. A cache failure never
fails or changes a run. `TUG_SCAN_CACHE` selects the mode: `off` disables the cache, `verify`
additionally hashes every file, and unset (or any other value) uses it. The cache is on by default
since 0.16.5; 0.16.4 shipped it opt-in while C1–C7 ran.

The cache file is one per scan-root real path, keyed by the SHA-256 of the real-path bytes. It is
not in the repository, is not keyed by the project id or workspace name, and is not shared between
different worktrees. Every file's `lstat` still happens on every scan; only the content read and
hash can be skipped.

## Consequences

No protocol, agent or manifest change. Same assumption as the agent stat cache (ctime advances on
every change, clock monotonic, filesystem clock within ~1 s of the controller). Residual risk on
skewed network filesystems and mmap writers; `off` and `verify` mitigate. No walk cache: per-file
`lstat` remains; walk cost is addressed separately if it dominates. `verify` hashes every file on
every scan, reports `verifyMismatches`, and always emits the fresh digest; a clean tree must report
zero mismatches. The cache directory is safe to delete at any time and is rebuilt by the next scan.

## Amendment (0.16.5): on by default

0.16.4 shipped the cache opt-in so C1–C7 could run before it became the default path. The
measurement on the real topology (controller `hom-srv-01`, release agent `hom-wrk-01`) passed every
counter and changed the default: `off` is now the revert, no longer the default.

Warm no-op C2, O p95 against budget: S 0.51 s / 1.5 s, M-small 1.73 s / 3 s, M-heavy 1.63 s / 3 s,
L 7.59 s / 10 s. The same warm pass against `off`: M-heavy 8.38 s, L 21.94 s.

C7 (retouch every mtime, wait past the margin, one all-miss scan) on/off p50 and p95: M-small
1.028× / 1.063×, M-heavy 0.870× / 0.908×, S 1.056× / 0.925×. S is 74 ms absolute at p50, of which
54 ms are the cache's own load and save; its hash pass is faster with the cache (266 ms vs 292 ms)
and S `off` alone spans 1.28–1.70 s, so the 0.6-point excess carries no measurable regression.
The first C7 run found an 11 % surcharge at M-small in the miss path (a fresh 64 KiB read buffer per
file); one buffer per scan removed it, and M-heavy now scans faster than `off` because the owned-fd
read loop beats `createReadStream` on 64 KiB files.

`off` remains the single-value revert and is documented in the config and CLI references; `verify`
stays the trust check for a rollout. No protocol, agent or manifest change.

## Alternatives rejected

mtime/size keys; per-inode keys; nanosecond bigint stats (change manifest `mtimeMs` rounding);
project-keyed or repository-local caches; walk/directory caches; sampling verification; agent-side
or protocol-assisted caching.
