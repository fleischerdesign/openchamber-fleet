# ADR-0014: controller scan cache

**Status:** accepted (0.16.4)

## Context

After one-scan-per-run (0.16.3), C2 overhead at 20k files is 4.5–8.7 s against a 3 s budget;
`scanHash` is 50–72 % of it and is per-file cost, not bytes.

## Decision

The controller keeps an advisory per-root digest cache in `<state root>/scan-cache/v1/`. A cached
digest is used only when this scan's `lstat` identity `(dev, ino, mode, size, mtimeMs, ctimeMs)`
equals the recorded one. An entry is recorded only if its ctime and mtime are older than scan start
minus 3 s and the opened descriptor is the same inode. The file is checksummed, owner-only, never
followed through symlinks and discarded whole on any validation failure. A cache failure never
fails or changes a run. `TUG_SCAN_CACHE=off|on|verify`; unset and unknown values are `off`, so the
cache is opt-in.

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

## Alternatives rejected

mtime/size keys; per-inode keys; nanosecond bigint stats (change manifest `mtimeMs` rounding);
project-keyed or repository-local caches; walk/directory caches; sampling verification; agent-side
or protocol-assisted caching.
