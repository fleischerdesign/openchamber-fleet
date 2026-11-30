# State machines

Normative companion to `SPEC.md`. Every transition names the crash outcome, because a state diagram
that ignores crashes is a drawing, not a specification.

## Session

```
NEW ──initialize──▶ ACTIVE ──shutdown──▶ CLOSED
 │                    │
 └──invalid frame────▶└──connection lost──▶ CLOSED
```

- Handshake failure closes the session after the error response.
- Every method except `session.initialize` is `NOT_INITIALIZED` before `ACTIVE`.
- Closing cancels jobs and releases every claim owned by the connection (§8).

Crash: a dead process leaves no session. Jobs are recorded; claims are reclaimed by the kernel when
the file descriptors close, and their advisory `claim.json`/`lease.json` may remain until the next
owner overwrites or removes them.

## Workspace

```
ABSENT ──open unmanaged──▶ UNMANAGED (root only; no state, journal or manifest)
UNMANAGED ──open/adopt──▶ READY
UNMANAGED ──open unmanaged──▶ UNMANAGED
ABSENT ──preview──▶ ABSENT (no state, no journal)
```

- Workspace-level states stay `ABSENT | UNMANAGED | READY`. `RECOVERY` is reported only for replica 0
  with a stale journal; a live transaction is `READY` with `recovery:false`.
- A workspace has no generation of its own. `workspace.open`, `workspace.status` and
  `workspace.probe` report replica 0 for compatibility; each replica carries its own generation and
  manifest.
- `workspace.open {unmanaged:true}` creates the root `0700` if absent but no state directory,
  `state.json`, manifest or journal. It returns `UNMANAGED`. Managed open of the same root is
  `WORKSPACE_UNMANAGED` unless adopted. A managed scratch id (`scratch-` prefix) with the same root
  and an idle state is converted once: the state directory is renamed to
  `<stateRoot>/<workspaceId>.managed-legacy` and its `state.json` marker is removed. Other ids stay
  `WORKSPACE_MANAGED`.
- Scratch (`UNMANAGED`) has no claim: `transfer.put` and `exec.start` without a claim work against
  it. `replica.claim`, `store.*` and sync refuse it.

## Ownership

```
created root        whole non-excluded area is owned
adopted root        previous manifest + missing paths are owned
foreign disk path   not in M_prev or M_new, not excluded/preserved, not an alias
                    created origin  -> sweep without a grant
                    adopted origin  -> OWNERSHIP_REQUIRED -> grant -> sweep
```

- `state.json` carries `origin`, `ownership`, `policy` and `rootIdentity`; a legacy state without
  them is `adopted` with no grant and no policy.
- A grant is durable per compiled matcher digest and valid only while the root identity matches.
  It is written with the generation in one state write.
- `adopt=true` consents to M0. The first sync removes M0 minus M_new as owned paths. Anything that
  appears after M0 is foreign.
- Removing an exclusion that would write over an existing path needs a grant on every origin. A
  missing `state.policy` with a changed or absent policy digest is conservative until one commit
  stores the policy.
- The ownership digest is SHA-256 over `action\0type\0path\n`, sorted by path bytes.
- Only an `invariant` transaction classifies and sweeps. A `claim` (the default, including a 0.12
  controller) and the legacy `lease` keep an empty ownership set: plan/commit report no foreign
  paths, never require a grant and apply only managed changes. An invariant sync sweeps at
  plan/commit, at a no-op `sync.begin`, and at `exec.start` only until the invariant was first
  established under that claim; after that the claim is marked `ever_synced` and later execs
  verify/repair only, so a second command keeps the first command's output.
- Classification never uses an inode for ownership. A disk name that folds to a managed sibling on
  the probed filesystem is an alias and is kept (a parent directory implied by a managed path
  counts as a sibling); a directory alias is entered under the managed spelling so its children
  match the managed names.
- A non-excluded foreign directory is deleted only when no retained content remains below it. A
  parent with excluded, preserved, aliased, mounted or still-managed content is reported as
  retained with reason `content` and is not a delete. A non-UTF-8 name or special file outside an
  excluded/preserved subtree is `UNSUPPORTED_METADATA` (`non-utf8`/`special-file`); a destination
  that rewrites names without folding is `UNSUPPORTED_METADATA` (`non-preserving`). Neither is
  silently kept or deleted.
- Names fold with full NFD, full default case folding and NFD again, using only the insensitivities
  the probe reported. The fold is at least as coarse as the common filesystems.
- A pure sweep does not bump the generation. A manifest change does.
- Sweep conflicts are reported, not fatal: `changed`, `enotempty`, `eacces`, `mount`, `content`. A
  mount point and a directory with retained content are retained. The sweep never enters an
  excluded directory. A replaced ownership `overwrite` is different: the commit fails with
  `PLAN_MISMATCH` and does not write over the replacement.

Crash windows:

| Crash after | On resume |
|---|---|
| grant checked, before the `applying` record | journal `planned`; commit can be retried or aborted |
| part of the delete pass | journal `applying`; resume repeats the planned deletes (missing paths are done) |
| a sweep target was replaced by another process | identity differs: a delete entry is skipped as `changed` and reported; an overwrite fails the commit as `PLAN_MISMATCH` |
| state written, before journal clear | resume repeats the idempotent finish |
| root replaced | `ROOT_MISMATCH`; state and journal are not wiped |

## Preview

`sync.previewBegin` reads one replica's committed snapshot and writes nothing. With `adopt:true` it
also scans an unmanaged root read-only and returns M0 with state `UNMANAGED`; no state directory is
created:

```
previewBegin(replicaId=0) ──▶ c0 manifest (ABSENT/READY), stale journal => RECOVERY_REQUIRED
previewBegin(replicaId=k) ──▶ ck committed manifest (empty if never committed)
                                  missing replica => REPLICA_UNKNOWN
                                  stale journal  => RECOVERY_REQUIRED
                                  held journal   => last committed manifest
```

- `sync.previewEntries`, `sync.previewPlan` and `sync.previewPage` compute against the selected
  replica. `previewEnd` discards the in-memory transaction. A preview that carries the compiled
  matcher digest reports the ownership set and checks name pairs; one without it keeps the
  additive fields empty. The preview probe uses a cached result or treats names as exact; a
  preview collision is a hint and the probe under the claim is authoritative.
- A held sync does not block the last committed manifest; a free journal is stale.
- No root, state directory, journal, manifest or generation is created by a preview.

## Replica

```
          claim, no journal                    sync.begin            journal
FREE ─────────────────────────▶ HELD ───────────────────────▶ SYNCING
  ▲                               │                                │
  │                               │ release/connection lost        │ commit/abort
  └───────────────────────────────┴────────────────────────────────┘
  │
  │ journal + free claim
  └────────────────────────────▶ STALE (replica 0: RECOVERY, needs fleet_recover)
```

- `FREE`: claim probe succeeds and no journal exists.
- `HELD`: claim probe fails and no journal exists.
- `SYNCING`: claim probe fails and a journal exists. This is a live transaction, never a recovery
  instruction.
- `STALE`: claim probe succeeds and a journal exists. Pool selection skips a stale replica 0;
  explicit replica 0 or no usable alternative returns `RECOVERY_REQUIRED`, while a derived replica
  heals on its next claim.

Derived healing under a fresh claim:

| Found | Action |
|---|---|
| no committed `state.json`/`manifest.json` | wipe the tree and start empty |
| journal before `applying` | discard the journal, keep the committed generation |
| journal `applying` | resume forward; on failure wipe and start empty |
| committed state, no journal | use the replica as-is |
| corrupt/stale stat cache | keep committed state and untracked files; rebuild by verification |

Crash windows:

| Crash after | On next claim |
|---|---|
| replica directory created, before meta | orphan directory is reused or ignored; creation is idempotent |
| materialization started, before state/manifest | wipe and start empty |
| apply journal written, before apply | discard the journal |
| apply started | resume forward |
| state/manifest written, before journal clear | resume forward (idempotent) |
| journal cleared | committed; a later verify uses the recorded stat cache |
| stat cache belongs to another generation | discard, compare against the manifest and hash regular files, repair, recapture |
| stat cache JSON corrupt | derived data: hash-verify against the manifest, repair, rebuild |

## Claim

```
FREE ──flock(LOCK_EX|LOCK_NB)──▶ HELD ──release/connection lost──▶ FREE
  │                                 │
  └──held by another ───────────────┴──▶ select another replica / create /
                                          REPLICA_POOL_EXHAUSTED / RECOVERY_REQUIRED
```

- The flock is the authority; `claim.json` is advisory metadata. A leftover file is never ownership.
- Contract: `claim` is the default a 0.12 controller gets when it sends none; `lease` is the
  legacy `workspace.lease` on replica 0; `invariant` binds the claim to one compiled matcher and the
  raw excludes behind it. An invariant claim's `sync.begin` must repeat the matcher and may not add
  `preserve` paths or disable `deleteManaged`. Only an invariant claim sweeps: at plan/commit, at a
  no-op `sync.begin`, and at `exec.start` when no invariant was established under the claim yet
  (`ever_synced` is false). A plain claim and the legacy lease keep verify/repair and never require
  a grant. If an invariant was established and a command then clears `synced`, a later exec
  verifies/repairs without sweeping; `ever_synced` is never cleared by an exec or abort.
- Candidate enumeration captures state `(dev, ino)` (required), optional root `(dev, ino)`
  (absent when the root is missing), and optional content `(generation, state.json manifestDigest)`
  (absent when an existing `state.json` cannot be read or parsed; a derived replica without one
  carries `(0, empty digest)`).
- Under the registry lock, before taking the claim lock, the claim checks state and root identity
  and compares content when present. A state or root identity mismatch is skipped; content that
  changed on the same state inode is `Changed`. After taking the claim lock it rechecks only state
  and root `(dev, ino)`.
- A swept or recreated replica is therefore skipped, never claimed empty. A slot that still exists
  remains a candidate even when it fails to load: a damaged derived replica is wiped and claimed (a
  load failure wipes directly, never resuming its journal), and when selection reaches a corrupt
  replica 0, the claim returns `STORE_CORRUPT` and does not continue to the next candidate. `Changed` makes the
  claim re-enumerate the candidates once and retry.
- A contended replica is skipped, never waited for.
- Selection: `prefer` → `lastOwner` affinity → manifest digest → most recently used → create (only
  when `createDerived` is true, the default) → `REPLICA_POOL_EXHAUSTED`. Before selection one
  best-effort idle sweep runs; it never waits, skips replica 0 and held replicas, and refreshes
  `lastUsedAt` at release.
  `createDerived:false` never creates an empty derived fallback.
- Replica 0 is removed from the candidate list while STALE. An explicit `prefer:0`, a pool limited
  to replica 0, or no usable alternative after selection/creation/eviction returns
  `RECOVERY_REQUIRED` with `data:{replicaId:0}`. `workspace.lease` still claims replica 0 and
  returns the same error while it is stale.
- Replica 0 uses `lease.lock`, so `workspace.lease` and `replica.claim` contend on the same
  primitive. `workspace.lease` maps to replica 0.
- A claim covers sync and exec. Release is refused while the claim owns a transaction or a running
  job; connection death releases it through the kernel.

## Store and GC

```
blob:     absent ──verified temp+fsync+rename──▶ present (immutable, never modified)
manifest: absent ──all blobs present──▶ temp+fsync+rename──▶ published (immutable, verified on load)
pin:      absent ──pin──▶ present ──unpin/expiry──▶ absent
```

- A sync transaction holds `store.lock` `LOCK_SH` from `sync.begin` through commit/abort. A no-op
  `sync.begin` takes no store lock and creates no transaction; normally it is only eligible when
  every referenced store blob exists. `verifyOnly` may accept the current policy-filtered tree
  without a complete store (the tree is the desired content); drift with a missing blob is
  `STORE_CORRUPT`, and a filtered manifest that is not published requires a full sync
  (`SYNC_REQUIRED`).
- `store.pin`, `store.unpin` and `store.gc` address the workspace by id and do not require
  `workspace.open` on the connection. They require `state.json` (otherwise `WORKSPACE_UNKNOWN`).
- A pin requires a published manifest. Unpin is `{workspaceId, pinId}` and removes real pin state.
- GC takes `LOCK_EX | LOCK_NB`: if any transaction holds the shared lock, GC returns
  `skipped:true, reason`. It never waits.
- References are every replica manifest, every journal (including stale), every pin and every
  journal `sourceManifest`. Only unreferenced manifests/blobs older than the grace age are deleted.
- Crash windows:
  - crash while writing a blob/manifest temporary: the `.tmp-*` file is unreferenced and pruned by GC;
  - crash after rename before parent fsync: the rename is replayed or absent; a published manifest
    never points at a missing blob because blobs are published first;
  - crash during GC after deleting a manifest but before its blobs: the blobs are unreferenced and
    removed by a later GC; the reverse order never leaves a manifest pointing at a deleted blob.

## Sync transaction

```
BEGIN ──entries│known──▶ PLANNED ──blobs──▶ TRANSFERRING ──commit──▶ APPLYING ──▶ COMMITTED
   │                              │                                   │
   └──abort/error──────────────────┴──abort───────────────────────────┘
                                                                      │
                                          crash / error ──▶ journal remains
```

- `BEGIN` records the journal header with `baseGeneration`, owning claim, replica and whether the
  transaction sweeps (only an invariant claim) **before** any file is touched. A transaction on one
  replica never blocks a transaction on another.
- Modes: `noop` returns without a journal when the store has every referenced blob and
  verification is clean; `verifyOnly` may take the same noop path without a complete store when
  the current tree is the desired policy-filtered content. `known` seeds entries from the store and
  skips `sync.entries`; `entries` streams as before.
- `sync.plan.needed` includes every desired file blob missing from the store, even for an unchanged
  path, so a legacy/adopted tree completes the store without a content change. The controller
  uploads `needed` even when `changes` is empty.
- `commit` requires the owning claim and the exact `planDigest`; a mismatch is `PLAN_MISMATCH` and
  leaves the transaction open for inspection. The plan digest covers the changes and the ownership
  set. Under an invariant claim the agent recomputes the ownership set before `applying` and
  validates a grant (a durable one for the same matcher, or the request's digest); a missing or
  stale grant is `OWNERSHIP_REQUIRED` and leaves the transaction `planned`. A `claim` or `lease`
  has an empty ownership set and no grant. The root identity is checked for every contract. A
  commit with changes verifies the whole desired tree before publishing (stat for unchanged paths
  with a trusted cache; content hash without one) and repairs drift. An empty-change commit adopts
  a metadata-only desired manifest at the same generation after verification, refreshes the stat
  cache, runs the planned sweep, and does not rewrite matching files. A verification failure clears
  the journal instead of wedging the replica.
- The apply order is one delete pass first (managed deletes, sweep entries and type-changing
  updates, deepest first), then directories parents-first, then files and symlinks. A file that
  becomes a directory, a directory that becomes a file, and a file/symlink swap therefore all
  complete without `UNSUPPORTED_METADATA` or a lost journal.
- `ABORTED` removes the journal; content-addressed blobs already received are retained for a later
  transaction (GC handles them).
- A commit publishes the store manifest, then writes `manifest.json`, `stat.json` and `state.json`,
  then clears the journal. A crash before the clear is an idempotent forward recovery. Delete
  actions run deepest-first so an empty managed directory is removed; directory/non-directory
  conflicts remain `UNSUPPORTED_METADATA` (no recursive replacement).

Crash windows:

| Crash after | Startup finds | Recovery |
|---|---|---|
| journal header | STALE/RECOVERY, no staged tree | abort → previous generation |
| some blobs | STALE/RECOVERY | abort; orphan blobs pruned by GC |
| apply, before commit record | journal `applying` | complete forward; abort refused |
| commit record, before manifest/state write | journal `applying` | finish: publish, write state, verify, READY |
| stat/state write, before journal clear | journal `applying` | finish again (idempotent) |

## Lease (legacy)

```
FREE ──workspace.lease──▶ HELD(replica 0) ──workspace.release/connection lost──▶ FREE
```

- `leaseId` and `claimId` are the same value; `operationId` is correlation metadata.
- `ttlMs`/`expiresAt` are advisory. The kernel lock and connection own the lease.
- A second acquisition reports `WORKSPACE_BUSY` and the holder. A recovery lease is explicit,
  accepted only while replica 0 has a journal, and bound to its `txnId`.
- An old controller sees the previous behavior; only the internal owner changed from a workspace
  lease to a replica-0 claim.

## Job

```
STARTING ──spawned──▶ RUNNING ──exit──▶ SUCCEEDED | FAILED
    │                    │
    │                    ├──cancel──▶ CANCEL_REQUESTED ──signal──▶ CANCELLED
    │                    └──connection lost──▶ CANCEL_REQUESTED (agent-initiated)
    └──spawn failed──▶ FAILED (with cause)
agent crash ──▶ UNKNOWN (recorded, never rewritten)
```

- `UNKNOWN` is terminal for the agent instance; `exec.status` after restart reports `unknown` with
  the last known timestamp.
- A job record is written before the process is spawned (`STARTING`); a crash after spawn but
  before `RUNNING` yields `UNKNOWN`, which is honest.
- A claim runs at most one job at a time; another replica runs concurrently.

## Stream

```
OPEN ──credit──▶ FLOWING ──end──▶ ENDED
  │                 │
  └────close────────┴──────────▶ CLOSED
```

- Data is sent only within credits.
- `stream.end` carries the final `seq` and total bytes; a mismatch is a protocol violation.
- Closing a stream early asks the agent to stop producing; the job may continue writing to its
  spool up to the limit.
