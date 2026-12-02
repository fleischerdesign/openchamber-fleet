# ADR-0008: replica pool and immutable store

**Status:** accepted

## Context

Fleet's node side had one mutable workspace tree per workspace and one workspace-wide `flock` lease.
Every sync and every execution took that lease. Two sessions targeting the same host and workspace
therefore serialized: the second waited for the first's sync or run, and a crashed controller left a
journal that made the workspace `RECOVERY` until someone ran `fleet_recover`.

The product requirement is that multiple sessions can synchronize and execute concurrently without
`WORKSPACE_BUSY` and without one agent waiting for another agent's sync or run. This ADR replaces the
single shared tree and workspace-wide lease with:

1. an immutable, content-addressed **store** (blobs + published manifests) per workspace, and
2. a **pool of independent replicas** per (host, workspace), each with its own root, manifest,
   generation, journal, stat cache and exclusive claim.

This is one coherent design, not a v1/v2 staging: the store, the claim protocol and the derived
replica layout land together.

## Why a shared tree cannot be wait-free

A managed path in one tree can hold only one generation at a time. Suppose run R1 is reading
generation `g` from a path and another agent needs generation `g+1` at the same path. Only three
outcomes exist:

- the second apply waits for R1 (serialization, the old behavior);
- the second apply overlaps R1 (the tree mixes g and g+1, violating coherence);
- the second agent fails (`WORKSPACE_BUSY`, the old failure mode).

There is no fourth outcome because the path names one inode. RCU and MVCC make readers wait-free
only by publishing a new version beside the old one instead of mutating the old one. Therefore "no
agent waits for another agent" requires more than one version of the tree. The replica pool is that
set of published versions. `flock` remains the ownership primitive because the kernel releases it on
process death; the achievable goal is not "no lock primitive" but "no agent waits for another
agent". A contended replica is skipped, not queued.

## Decision

### Replicas

- **Replica 0** is the existing configured/adopted root. Its state stays in
  `<stateRoot>/<workspaceId>/{state.json,manifest.json,journal.json,lease.lock,lease.json,blobs/}`
  plus additive `stat.json` and `pool.json`. It is never evicted. Its claim lock is the existing
  `lease.lock`, so a replica claim and the recovery lock contend on the same primitive.
- **Replicas 1..N-1** are `<root>.fleet/replicas/<id>` (a sibling of the root, never inside it).
  Their state is `<stateRoot>/<workspaceId>/replicas/<id>/` with `state.json`, `manifest.json`,
  `journal.json`, `claim.lock`, `claim.json`, `stat.json` and `meta.json`. `<root>.fleet` must not
  be a symlink; a derived root must not collide with another workspace root or the workspace's own
  root.
- Replica ids are `0..maxReplicas-1`; creation picks the lowest free id `>=1`. `maxReplicas`
  defaults to 4, is capped at 16, and is persisted in `<state>/<ws>/pool.json` with
  `replicaIdleHours` (default 168). A claim may pass `maxReplicas`/`idleMs`; the last policy is
  stored so `list`/GC use it.
- New derived replicas start empty and are materialized from the store. They contain managed files
  only; excluded canonical paths are not copied.

### Store

- Blobs remain at `<state>/<ws>/blobs/<sha256>` and are shared by all replicas. A blob is created
  only by a verified temp + fsync + rename and is never modified.
- Published manifests are `<state>/<ws>/manifests/<digest>.json`. A manifest becomes visible only
  after every referenced blob exists. Publication is temp + fsync + rename + parent fsync. Loading
  re-verifies the stored digest and the digest over the entries; missing or corrupt is treated as
  unknown and the controller streams entries instead.
- Pins live in `<state>/<ws>/pins/<pinId>.json` with an expiry and survive an agent restart.
- `store.lock` is held `LOCK_SH` by a sync transaction from begin through commit; GC takes
  `LOCK_EX | LOCK_NB` and returns `skipped` when busy. References are every replica manifest, every
  journal (including stale), every pin and every transaction seeded from the store. Only
  unreferenced files older than the grace age (default 7 days) are deleted.
- Replica 0's legacy manifest is backfilled into the store when opened if every blob exists.

### Claims and liveness

- A claim is `flock(LOCK_EX | LOCK_NB)` on the replica's claim file, bound to the connection.
  Contention selects another free replica, creates one, or returns `REPLICA_POOL_EXHAUSTED` with
  the holders. It never waits.
- Before selection, every claim runs one bounded, best-effort idle sweep. It takes each derived
  replica's claim lock non-blocking, re-reads `lastUsedAt` under that lock, and never waits; a sweep
  failure is logged and does not fail the claim. Idle time counts from release (`lastUsedAt` is
  refreshed while the claim lock is still held). Replica 0 and held replicas are skipped.
- Selection order: `prefer`; `lastOwner == owner` affinity; matching manifest digest; most recently
  used; create below the cap; failure. A stale replica 0 is removed from the candidate list.
- `lastOwner`, `lastUsedAt`, `operationId` and `claim.json` are advisory; the flock is authority.
- A claim covers sync and exec together; there is no handoff and no second lease. Release is
  idempotent and refused while the claim owns a transaction or a running job.
- Liveness is journal + claim: journal + free = `STALE` (replica 0: `RECOVERY`, manual recovery);
  journal + held = `SYNCING`; no journal = `FREE`/`HELD`. A journal alone is never RECOVERY.
- Replica 0 with a stale journal is skipped by pool selection, so derived replicas remain usable and
  can be created normally. An explicit `prefer:0`, a pool limited to replica 0, or no usable
  alternative after selection/creation/eviction returns `RECOVERY_REQUIRED` with
  `data:{replicaId:0}`. `workspace.lease` requires `recovery:true` and a `txnId`, claims replica 0
  only as the admin/recovery lock, returns `WORKSPACE_BUSY` while held, and is refused when there
  is no journal. Derived replicas heal under the new claim: discard a journal
  before `applying`, resume an `applying` journal forward, and wipe a never-committed
  materialization only when its root is absent or holds only `.fleet-tmp-*`/`.fleet-probe-*`;
  any other root is retained `ROOT_MISMATCH` `reason:"unrecorded"`.
  The stat cache is derived data: a corrupt or stale cache is kept (with untracked files) and
  rebuilt by verification, never a reason to wipe a committed replica. Unloadable authoritative
  `state.json`/`manifest.json`, a stored root that differs from the replica root, an unresumable
  journal, and a root missing or replaced since its recorded `rootIdentity` are retained, never
  wiped; selection moves past them. Replica 0 reports `STORE_CORRUPT` when selection reaches an
  unloadable state.
- Eviction runs only at claim time, not from a background timer. It renames the root to
  `<root>.fleet/trash/<id>-<timestamp>` before deleting. A claim checks state/root `(dev, ino)` and
  optional `state.json` content under the registry lock, skips a vanished candidate, re-enumerates
  once when content changed on the same state inode, and never claims a recreated empty tree. Only free, idle,
  Fleet-created replicas `k>=1` are candidates; a just-released replica is protected by the
  release-time `lastUsedAt`, and a held replica is never touched. Idle time counts from the last
  recorded claim or release: if the agent process is killed before it records the release, the claim
  time remains the last record, so the replica can become eligible for eviction sooner than a full
  idle period after the job ended. A dropped SSH connection ends in EOF, and the agent records the
  release normally. Eviction removes the replica tree including untracked files. Deletion stays
  synchronous inside the claim; measured cost is about 2.6 s per 100,000 files, bounded by the
  number of evicted replicas and any leftover trash. A very large deletion can exceed the controller
  request timeout; the slot is already renamed to trash, but the retry's claim-start sweep reclaims
  that trash synchronously and may spend the remaining deletion time. Leftover trash is reclaimed
  by later sweeps; a failed state rename undoes the root rename and continues with other candidates.

Replica/claim state:

```
FREE --claim--> HELD --sync.begin--> SYNCING --commit/abort--> HELD
  ^              |                     |
  |              | release/close       | crash (claim released)
  |              v                     v
  +------------- FREE <--------------- STALE (derived heals on next claim; c0 needs fleet_recover)
```

### Coherence and drift

- `exec.start` under a claim requires the claim, no journal, `manifestDigest ==
  expectedManifestDigest` when given, `generation == expectedGeneration` when given, and a clean
  verification unless a sync already committed under that claim.
- At apply time the agent records `stat.json` for every managed non-directory entry
  `{ino, size, mtimeNs, ctimeNs}` (and the link target for a symlink). Directories are not recorded:
  their mtime changes with children. A missing managed path is recorded explicitly as missing, not
  as a capture failure.
- Verification is O(managed paths) of `lstat` calls and never hashes on the normal trusted path. A
  trusted baseline detects changes via ino/size/mtime/ctime. A missing or stale baseline is
  re-verified by content hash against the committed manifest and its drift is repaired from the
  store before a new baseline is written; this is the only path that hashes whole files. Every
  commit with changes runs this verification over the whole desired tree before publishing, so a
  changed commit cannot bless an unchanged same-size rewrite either. A corrupt
  stat cache is derived-data corruption and rebuilds exactly like a missing one. Corrupt
  `state.json`, `manifest.json` or `journal.json` is `STORE_CORRUPT`. A missing blob is
  `BLOB_MISSING`/`STORE_CORRUPT`, never silently accepted.
- `replica.claim` verifies only when `verify:true`; the point of use (`exec.start` / noop
  `sync.begin`) verifies so a sync that follows does not pay twice.
- The agent never copies controller mtimes. File replacements move mtime forward per replica, even
  if the system clock steps backwards, so make-style freshness is not invalidated.
- A read-only preview targets an explicit replica. Replica 0 keeps the existing preview behavior;
  `replicaId >= 1` requires an existing derived replica and reads its committed manifest. A stale
  journal is `RECOVERY_REQUIRED`; a held sync does not block the last committed manifest. A preview
  never creates a root, state directory, journal or manifest.
- Scratch is registered with `workspace.open {unmanaged:true}`: the root exists (created private if
  absent) but there is no state directory, manifest or journal. It is `UNMANAGED`, runs
  `transfer.put` and a claim-less `exec.start`, and refuses `replica.claim`, `store.*` and sync.
  `unmanaged` never strips an existing managed workspace (`WORKSPACE_MANAGED`).

### Ownership and the invariant (A1)

A replica is either **created** by Fleet or **adopted** with `adopt=true`. The state records the
origin, a durable ownership grant, the policy that produced the manifest and the root `(dev, ino)`.
A state file without those fields is adopted: an unknown root is never treated as wholly owned.

- Classification is by byte-exact relative path. An adopted replica owns its previous manifest plus
  paths that do not exist; an existing path outside both manifests that is not excluded or an alias
  is foreign. A created replica owns its whole non-excluded area. Inodes are a
  time-of-check/time-of-use guard for a planned delete and the root identity, never an ownership
  key: a recycled inode, a rename or a hardlink cannot make a foreign path managed.
- `adopt=true` consents to M0. The first sync removes M0 minus M_new as owned paths. A path that
  appears after M0 needs a grant. Removing an exclusion that would write over an existing path
  needs a grant on every origin; the stored previous policy makes that detectable.
- The ownership set is the sorted list of foreign paths the plan would delete or overwrite. Its
  canonical digest is SHA-256 over `action\0type\0path\n`. `sync.commit` accepts
  `ownership:{matcherDigest,foreignDigest}`, recomputes the set, verifies the matcher and digest,
  and writes the grant in the same state write as the generation. A missing or stale grant is
  `OWNERSHIP_REQUIRED` while the transaction is still `planned`; the list is paged through
  `sync.planPage kind:"foreign"`. A grant is durable per matcher digest.
- One **establish invariant** path verifies, repairs and sweeps. It runs from commit/finish
  (including the empty-plan branch) and from a no-op/`verifyOnly` begin (a no-op is only allowed
  when the ownership set is empty), and from `exec.start` while the claim has not established the
  invariant yet. `ever_synced` is set by a commit, a no-op or an exec-start establish and is never
  cleared by an exec or abort; a later exec after a command verifies/repairs without sweeping, so
  it keeps the command's output. Every protocol 1.3 claim uses this one contract; verify/repair
  and capture filter the committed manifest by the claim's excludes.
- The scan derives transitions (a desired path whose disk type differs) and applies them in the
  same delete set as managed deletes and ownership entries. Transitions are not a content change
  and never bump the generation. Type-transition refusals happen before `applying` and are
  rechecked in `commit`: a non-directory/symlink ancestor outside the delete set, a desired
  non-directory over a directory with retained content, or a type change on a mount point is
  `UNSUPPORTED_METADATA` with `{path, reason:"type-conflict", retained}`.
- Apply runs one delete set first — managed deletes, transitions and ownership entries, deepest
  path first — then directories parents-first, then files and symlinks. File→directory,
  directory→file and file/symlink transitions therefore complete instead of writing into a stale
  type. A pure sweep keeps the generation; a manifest change bumps it. Optional sweep conflicts
  (`changed`, `enotempty`, `eacces`, `mount`, `content`) are reported as `sweepSkipped`, never an
  abort. A foreign directory is a delete only when no excluded, aliased, mounted or still-managed
  content remains below it; otherwise it is retained with reason `content`. A replaced ownership
  `overwrite` is refused (recoverable `PLAN_MISMATCH` after `applying`; `PLAN_MISMATCH` at commit);
  a replaced `delete` is skipped. The sweep never enters an excluded directory and retains a mount
  point. Resume is an idempotent convergence pass and never resolves a grant or raises
  `OWNERSHIP_REQUIRED`.
- A non-UTF-8 name or special file outside an excluded subtree is `UNSUPPORTED_METADATA`
  with `{path, reason}`. A destination that rewrites names without folding is
  `UNSUPPORTED_METADATA` with `{reason:"non-preserving"}` before the plan, because the invariant
  cannot be established.
- Before a plan under a claim the agent probes the destination once per `(dev, ino)` per process
  for case folding, Unicode normalization folding and byte-preserving `readdir`. A read-only
  preview uses a cached result or treats names as exact; its collision is a hint and the claim-time
  probe is authoritative. Two new names in one directory that fold together are `NAME_COLLISION`
  before any journal is written. Alias detection is a read-only per-pair check independent of the
  probe: disk name `N` aliases managed sibling `M` when `M ≠ N`, `M` is not listed by `readdir`,
  and `lstat(M)` has the same `(dev, ino)` as `N`. A directory alias is entered under the managed
  spelling so its children are compared with the managed names and is never deleted; a
  desired-only sibling with no exact disk entry becomes an `overwrite` needing a grant. Folding uses full NFD, full default case folding and NFD again, using
  only the insensitivities the probe reported.
- A recorded root identity compares as `Same`, `Renumbered`, `Unverifiable` or `Replaced` before
  `applying`. `Same` and `Renumbered` proceed; `Unverifiable` is `ROOT_MISMATCH` with an explicit
  consent digest; `Replaced`/`Missing` are `ROOT_MISMATCH` and are never re-accepted. The state and
  journal are kept, never wiped.

### Protocol (clean break, minor 1.3)

- `replica.claim`, `replica.release`, `replica.list`. Every claim requires `matcherDigest` and
  `excludes`; there is no `contract` parameter and no default/plain claim.
- `store.pin`, `store.unpin`, `store.gc`; none requires `workspace.open` on the calling connection,
  and a pin requires a published manifest.
- `sync.begin` returns `noop` / `known` / `entries` and requires `claimId` and `matcherDigest`;
  `leaseId` is `INVALID_REQUEST`. `exec.start` requires `claimId`.
- `workspace.lease` is only the admin/recovery lock (`recovery:true`, `txnId`) used by
  `sync.recover`/`sync.abort`; it is not a sync or exec path.
- `sync.plan`/`sync.previewPlan` return `foreign`, `ownershipRequired` and `foreignDigest`;
  `sync.planPage`/`sync.previewPage` accept `kind:"foreign"`. `sync.previewBegin {adopt:true}`
  scans an unmanaged root read-only for an adopt plan. `sync.commit` accepts the optional
  `ownership` grant and returns `sweepSkipped`.
- Codes `REPLICA_POOL_EXHAUSTED`, `REPLICA_UNKNOWN`, `MANIFEST_MISMATCH`, `STORE_CORRUPT`,
  `WORKSPACE_MANAGED`, `OWNERSHIP_REQUIRED`, `NAME_COLLISION`, `ROOT_MISMATCH` and
  `STATE_TOO_OLD`; errors may carry structured `data`.

## Controller lifecycle

- **Claim ownership.** The controller opens a managed workspace, then acquires one `replica.claim`.
  The owner is the affinity key: `session:<sessionID>` for the plugin, `cli@<hostname>` for the CLI
  (stable across invocations; the random operation id distinguishes runs), and
  `supervisor:<instance>` as a fallback for supervisor-originated work. A failed release leaves the
  claim unreleased, logs a warning and does not mask the operation; connection close remains the
  authority.
- **One claim across sync and exec.** `runWorkspace` opens once, acquires one claim and passes the
  same claim to `syncWorkspace` and `startExecCommand`. The claim is released after the job reaches
  terminal, or when sync, `beforeExec` or exec throws. A supplied claim is owned by the caller;
  sync/exec never open, acquire or release it. `syncWorkspace` without a claim is the standalone
  path: it opens, claims and releases in `finally`.
- **Plan token.** The token is `fleet-plan-v2:` + SHA-256 of canonical
  `{workspaceId, hostIdentity, root, excludes: sorted unique, matcherDigest, desiredManifestDigest}`.
  `matcherDigest` is the agent-compiled exclude AST digest (empty only on the deprecated 0.12
  fallback). The desired digest is the controller's sorted-path manifest digest, not the agent base. The token is
  replica-independent and survives a different change list; a changed local source, policy,
  workspace, host or root invalidates it. An apply rescans and compares it before opening or
  claiming. Preview target selection uses `replica.list`: free affinity (`lastOwner`), free desired
  digest, most recently used free, else replica 0. Preview never claims.
- **Exec without a claim.** A pool-capable agent gets a self-owned claim for a managed workspace
  (open, claim, optional `ensureReplica`, exec, release after terminal). `ensureReplica` uses
  `sync.begin` with `claimId`, the desired digest and `verifyOnly:true`: `noop` is done even when
  the store is incomplete, because an adopted replica's tree already is the desired content;
  `known` plans/commits from the store; `entries` is `SYNC_REQUIRED` because no source is available
  to stream a filtered or unpublished manifest. Verification drift whose needed blob is missing is
  `STORE_CORRUPT`; one full sync repairs it. A supplied claim skips open and release but still runs
  `ensureReplica` when it is not synced and the expected manifest differs. Scratch is registered
  with `workspace.open {unmanaged:true}` and executed without a claim.
- **Legacy fallback (superseded by ADR-0009).** 0.12 had a fallback for an agent without
  `workspace.replicas`. Protocol 1.3 removes it: a mixed pair is refused at handshake, and scratch
  always uses the unmanaged open.
- **Pool exhaustion.** Foreground paths never retry `REPLICA_POOL_EXHAUSTED`; the error retains
  `retryable` and `details.holders`, and the controller message includes the holder list. Only a
  detached background job retries it, inside a bounded window (below). The legacy `WORKSPACE_BUSY`
  path keeps its existing retry.
- **Host pool policy.** `hosts.json` and a legacy `fleet.json` may set `maxReplicas` (1–16, default
  4) and `replicaIdleHours` (1–8760, default 168). The resolved values live on `HostConfig`; every
  self-owned claim carries `maxReplicas` and `idleMs = replicaIdleHours * 3_600_000`. Out-of-range
  values are configuration errors, never clamped. A supplied claim already carries the policy that
  created it.
- **Background pin, materialize, requeue.** Foreground background preparation opens once, acquires
  one claim with the host policy, syncs under it, pins the committed/current manifest and only then
  releases the claim, in the order commit → pin → release. It never uses a second claim or a second
  apply path. A plan pins nothing. A `sync:"never"` job is different: there is no
  source scan or upload. Preparation reads the current replica list, chooses owner affinity then MRU,
  and pins that committed snapshot without a claim or any mutation. The snapshot is a tree, not a
  specific replica: whichever replica the supervisor claims is materialized under the run's
  excludes. Excluded entries are removed from the materialized manifest before planning and are
  never written or deleted, so the run manifest is the pin minus excludes and an excluded local
  value survives. A created replica's non-excluded untracked paths are swept by the invariant;
  excluded and mount paths remain. The policy
  applies even when the job lands on the pinned replica itself, and foreground `sync:"never"` passes
  the same policy before exec. The job's pin still names the pinned manifest; `ensureReplica` returns the materialized pair and
  `exec.start` expects that materialized digest, while the exec result and finished job record
  carry it. If the manifest is not published, preparation fails with
  `STORE_CORRUPT` telling the caller to sync once; it never starts an unmaterializable job. A pin
  failure fails preparation and no job starts.
  Foreground `never` on an old-agent adopted workspace uses a no-source `verifyOnly` materialization:
  the claimed tree is the desired content, so an incomplete store does not force `entries`. If the
  current policy excludes a path whose remaining manifest cannot be published, the controller
  reports `SYNC_REQUIRED` and never substitutes the unfiltered manifest. The pin TTL is
  `min(7d, max(24h, effectiveTimeout + 1h))`, where an absent timeout means the
  agent's 24 h default. The pin id and expiry travel in `StartRequest` and the `JobRecord`
  additively. The supervisor materializes `expectedManifestDigest` through `ensureReplica` under its
  own claim, then unpins on the same connection once `exec.start` has resolved; it also unpins on
  start failure, a queued cancellation, shutdown, and the retry deadline. Unpin is best-effort and
  never changes the job outcome; if the supervisor dies, the pin expires on its own.
  Only `REPLICA_POOL_EXHAUSTED` is retried. The job stays `queued`/pending with its request and pin,
  with backoff 1 s, 2 s, 4 s … capped at 30 s. After 10 minutes from `requestedAt` it becomes
  `failed` with `endedAt` and the agent message (including `holders`). Other errors fail at once.
  Cancellation during backoff becomes `cancelled` and unpins; shutdown marks pending jobs
  `interrupted` and unpins. `requeueCount` and `lastAttemptAt` are additive record fields.
- **Metadata-only adoption.** `same_entry` compares directories by mode, symlinks by mode and link
  target, files with digests by digest and mode, and legacy files without digests by size, mtime and
  mode. Source mtimes therefore do not create a file change. An empty plan verifies the tree,
  repairs real drift from the store, then publishes the desired manifest and refreshes the stat
  cache at the same generation without rewriting matching files. The generation counts applied
  content changes; a metadata-only manifest adoption changes the manifest digest but not the
  generation. Snapshot consumers compare the pair `(generation, manifestDigest)`; a caller holding
  the old manifest fails its precondition. A real content, mode, type or link difference is a
  non-empty plan and bumps the generation normally.
- **Materialization.** A replica file is filled from the store blob through `FICLONE` on Linux when
  the filesystem supports it, otherwise a byte copy. The temp-file, mode, `sync_all`, mtime
  watermark, rename and parent fsync sequence is unchanged. A replica never hardlinks a store blob,
  and changing the replica leaves the blob intact. Deletes run deepest-first so a managed directory
  whose last child is removed disappears instead of remaining empty. A type change is resolved by
  the delete pass when the old path is managed or the plan carries a grant for a foreign path; a
  non-empty unmanaged directory outside the ownership set is `OWNERSHIP_REQUIRED`, never a silent
  recursive replacement.
- **Replica addressing.** A read names a replica. `ExecResult`/`RunResult`, job records and tool/CLI
  output carry `replicaId`; `fleet_download`, `fleet_fetch` and the CLI accept `--replica`. A pool
  agent resolves an explicit id, otherwise the only replica; `replica.list` shows every existing
  replica even above a lowered cap (the cap governs creation/eviction); more than one is controller-side
  `REPLICA_REQUIRED` with the list. A read never gates on replica 0
  being `READY` when a named healthy replica exists. The agent serves the replica's live tree: each
  file is opened once and its transferred bytes are SHA-256-verified, so a read concurrent with an
  applying sync or a running command can see an old or a new version of a file (atomic rename, never
  a torn file). There is no multi-file snapshot across calls and no read gate.
- **Scratch transfers.** `fleet_upload`/`fleet_download` pass `unmanaged: true` for scratch. A
  replica-pool agent registers the root with `workspace.open {unmanaged:true}` and then uses
  `transfer.put`/`transfer.get`; old managed scratch state is migrated once as above. Scratch still has no state directory, manifest or journal.
- **Store GC.** `fleet_gc` and `fleet gc` default to a dry run and accept a duration grace age. The
  agent's references are every replica manifest, every journal (any phase), every pin and every
  transaction seeded from the store; GC takes the exclusive store lock non-blocking and reports
  `skipped` while a sync holds it. `store.pin`, `store.unpin` and `store.gc` resolve the workspace
  by id on a fresh connection, which is what lets a job connection release its pin. A
  `replica.list` failure never turns status into an error.
- **Supervisor coexistence.** A protocol-1 supervisor is structurally valid but is never sent new
  work. A live protocol-1 lock is left in place; a dead one is cleared by instance and replaced by
  protocol 2. The plugin asks a live protocol-1 supervisor to drain once (the existing
  `supervisor.drain.json` handover), runs new jobs in-process until it exits, releases any
  preparation pin, and never grace-interrupts a live foreign supervisor's jobs.
- **SSH diagnostics.** While `session.initialize` is in flight the client keeps at most 1 KiB of
  transport stderr and strips control characters. If the transport ends, the `INVALID_FRAME`
  message carries that text, for example `agent connection failed: ssh: connect to host …:
  Connection timed out`. After a successful initialize, stderr handling is unchanged.

## Lock graph

```
registry.lock  (EX, milliseconds: root reservation, state/meta writes, eviction)
      │
      ├── pool claim lock (EX|NB, per replica, held for sync+exec; kernel-released)
      │        └── store.lock (SH from sync.begin through commit; EX|NB in GC)
      │
      └── store.lock (SH for pin/unpin; EX|NB for GC; same order store → registry)
```

- No operation takes the registry lock while waiting for a claim lock held by another process.
- Store lock is always acquired before the registry lock; GC never waits for a transaction.
- A claim lock is never acquired while holding the store lock or the registry lock for longer than
  the creation/eviction critical section.

### Workspace identity and leftovers

A checkout-scoped project (`scope: checkout`) derives the workspace id from the project identity
(the git remote) plus the resolved real path of the checkout root. It yields
`<basename>-<hash>`. Hosts, excludes and roots are shared project settings; stores, pins, replica
roots and claims are never shared between checkouts. Moving or renaming a checkout creates a new
workspace.

A worktree that is deleted or moved therefore leaves a workspace that no session directory can
reach again. Cleanup stays explicit in this cut: `fleet workspaces list --sizes` shows the roots,
`fleet workspaces remove <id> --host <alias>` plans and then removes one. A later `workspaces prune`
must limit itself to `origin: created`, require every replica to be idle (`lastUsedAt`) for more
than the configured age, require no unexpired pin, no journal and no live claim under the same
locks as `remove`, default to a dry run, and run only when the user or a scheduled task starts it.
Nothing deletes a workspace root automatically. That prune is S3 work.

### Capacity (non-goal)

This cut has no quota across a whole host. The enforced bounds are `maxReplicas` (default 4) per
(endpoint, workspace) and `MAX_ACTIVE_JOBS` (8) per supervisor; both count admitted work, not
disk. Each checkout brings its own store, and blobs are not shared between workspaces, so disk is
the dimension that grows with worktrees. That is a cost, not a correctness rule: a full disk makes
an operation fail, and the temp-file, rename and fsync steps above keep the store and replicas
intact.

Revisit the non-goal only on `ENOSPC` during sync or materialization, or when
`fleet workspaces list --sizes` crosses a set share of the filesystem. A host-wide replica counter
would be a new global concept and needs that evidence first.

## Compatibility

0.13 is a clean break; see ADR-0009. Controller and agent speak protocol 1.3 only. A mismatch is
`UNSUPPORTED_PROTOCOL` after exactly one connection, a pre-0.13 journal is `STATE_TOO_OLD` and is
never resumed or wiped, and old state data loads as adopted. `FLEET_AGENT_BIN=<new binary>
node --test 'test/**/*.test.js'` remains a hard gate; `FLEET_AGENT_PREV_BIN=<v0.12 binary>` gates
the migration suite, which proves the refusals rather than compatibility.

## Alternatives rejected

- **A queue in front of the workspace lease:** still waits. The requirement is no waiting between
  agents, not fair waiting.
- **Copy-on-write snapshots of one tree with a global registry:** the apply still writes into one
  namespace; a reader can be given a snapshot only if the writer publishes a new root. Once the
  writer publishes roots, that *is* the replica pool, with more hidden mechanism.
- **Per-workspace RW locks with reader counting:** readers are wait-free only while no writer needs
  the same path. A second writer still blocks, and mixed generations reappear.
- **rsync or overlayfs per connection:** a second contract for file semantics (excludes, ownership,
  crash recovery) and no agent-side generation/manifest. The agent already owns both.
- **A remote daemon or listener:** the agent stays a per-connection process. Claims are filesystem
  flocks, not credentials.

## Consequences

- Disk use grows with the pool: N roots plus the shared blobs. Bounded by `maxReplicas` and idle
  eviction; derived replicas contain managed files only.
- A stale replica 0 does not block derived replicas: pool selection skips it, and a new claim can
  create or reuse a derived replica. Only an explicit `prefer:0`, a pool limited to replica 0, or a
  selection with no usable alternative returns `RECOVERY_REQUIRED`. The admin/recovery lock is
  `workspace.lease` with `recovery:true` and a `txnId`, only for an orphan journal; it returns
  `WORKSPACE_BUSY` while held and is refused when there is no journal. A mixed-version pair is
  refused at handshake under ADR-0009.
- New replicas pay a first materialization: the store manifest is read locally, its blobs are
  applied to the new root, and a commit publishes the generation. Each file is reflinked with
  `FICLONE` when the filesystem supports it and byte-copied otherwise; both paths keep the same
  temp/mode/fsync/rename and monotonic-mtime rules. A replica never hardlinks a blob, so writing the
  replica cannot alter the store.
- Store GC is explicitly triggered (`fleet_gc`/`fleet gc`/`store.gc`), not automatic. It works on a
  fresh connection by workspace id. The default grace age keeps a useful warm cache; tests override
  `minAgeMs`.
- `stat.json` is another file per replica. A missing or stale baseline is compared against the
  committed manifest with a content hash for regular files, real drift is repaired, and a missing
  managed path is recorded as missing rather than turning capture into an error. Hashing is never
  part of the normal trusted claim/exec path.
- The workspace-level `state_label` vocabulary stays `ABSENT/UNMANAGED/READY` for compatibility;
  per-replica `SYNCING/STALE` live in `replica.list` rather than the old status fields.

## Testing

- Rust: claim contention and affinity, exhaustion holders, stale c0 skipped for derived replicas,
  explicit `prefer:0`/`maxReplicas:1` recovery, recovery lock, stale derived heal, eviction, recovery
  lock mapping, read-only list, liveness labels, noop/known/entries, store
  publish/load/corrupt fallback, GC references and lock skipping, backfill, drift repair, stat cache,
  replica-targeted read-only preview, and unmanaged scratch registration/exec without a claim.
- Controller compatibility: the unchanged `node --test` suite against the new binary, including
  two-controller lease contention, crash/recovery, concurrent root reservation and the full sync and
  exec round trips.
- Controller lifecycle: `test/v1/pool.test.js` exercises true concurrency, affinity, one claim
  across sync+exec, exhaustion holders, desired-state plan tokens, noop generation, scratch
  claim-less execution and the old-agent lease fallback. `test/unit/operations.test.js` covers
  supplied-claim no-open/no-release and `ensureReplica` noop/known/entries.
- Pool policy: `test/unit/config.test.js` covers defaults, the 16/168 caps, rejection of 17/0/
  floats and legacy/registry resolution; `test/unit/operations.test.js` proves the values reach
  `replica.claim`; `test/unit/supervisor.test.js` proves they reach `exec.start`.
- Background lifecycle: `test/unit/background.test.js` covers claim → sync → pin → release, pin
  failure, plan/no-pin, TTL, supervisor fallback unpin and supervisor-error unpin.
  `test/unit/supervisor.test.js` covers exhaustion backoff, deadline failure with holders, cancel
  during backoff, non-retryable errors and unpin after a successful start.
- Reflink/materialization: `agent/src/sync.rs` tests assert identical bytes and mode, distinct
  inodes from the blob, that writing the replica leaves the blob intact, and monotonic mtime through
  both the clone and copy paths.
- GC, status and scratch transfers: `test/unit/status.test.js`, `test/unit/cli.test.js`,
  `test/unit/plugin.test.js` and `test/v1/pool.test.js` cover duration parsing, dry-run defaults,
  pool summaries, status shape, and claim-less scratch upload/download.
- Replica addressing and never-idle execution: `test/v1/pool.test.js` covers two replicas with a
  stale c0, `REPLICA_REQUIRED`, replica-addressed reads, a background job's replica id, no empty derived
  replica, CLI affinity and the claim-probe race.
- Old state data and store repair: `test/v1/legacy-state.test.js` covers deleted-file repair, stale
  stat baselines, adopt, an old adopted workspace, an unpublished background snapshot and
  managed-scratch migration; `test/v1/migration.test.js` uses the old binary as a refusal fixture.
- Fresh store connections: `test/v1/pin-lifecycle.test.js` covers fresh GC/unpin and real pin removal
  on queued cancel, shutdown, retry deadline and a sync=never requeue.
- Supervisor compatibility: `test/unit/health.test.js`, `test/unit/supervisor.test.js` and
  `test/unit/supervised.test.js` cover protocol-1 locks/discovery, live foreign jobs and cancel
  during a start attempt. `agent/src/stat.rs` and `agent/src/sync.rs` cover baseline/store repair.
- Never snapshots and read caps: `test/v1/pin-lifecycle.test.js` materializes a pinned `{common,
  only-A}` snapshot onto a `{common, only-B}` replica with untracked and excluded files and proves
  managed ghosts and the created replica's untracked path are removed while the excluded path
  survives. `test/v1/legacy-state.test.js` hashes a poisoned same-size file under a stale baseline
  and repairs it. `test/v1/pool.test.js` covers a lowered cap still listing every replica,
  old-agent explicit-replica refusal and a running job's actual replica. `test/unit/plugin.test.js`
  validates foreground/background output shapes; `test/unit/background.test.js` logs failed unpins.
- Ownership and the invariant: `agent/src/ownership.rs` and `agent/src/sync.rs` cover adopt M0
  consent, a post-adopt foreign path, the durable grant, policy-removal overwrites, conservative
  missing policy, inode-independent classification, hardlinks, renames, aliases, alias children,
  the name probe, name collisions, full NFD/case folding, one-pass type transitions, the pure
  sweep, resume idempotency, a replaced delete vs a replaced overwrite, excluded directories,
  retained-directory content, mount retention, non-UTF-8/special/non-preserving refusals and the
  100-path error truncation. `agent/src/session.rs` covers the one-contract establish flow, a foreign
  no-op taking the known path, exec establishing only before `ever_synced`,
  the one-contract establish flow, preview collisions on an exact vs insensitive probe, the adopt
  preview, and the per-pair alias rule. `test/v1/invariant.test.js` covers the controller's
  plan/ungranted/granted/noop/never flow and the `workspace.lease` refusal;
  `test/v1/protocol.test.js` covers a case-exact plan and apply of `Makefile` + `makefile`;
  `test/unit/cli.test.js` covers `fleet workspaces own` without and with `--yes`.
- Same-replica exclusion and derived heal: `test/v1/pin-lifecycle.test.js` covers a same-replica
  `never` job and foreground `sync:"never"` with an excluded local file, plus a never-synced empty
  workspace. `agent/src/pool.rs` and `test/v1/pool.test.js` cover a corrupt stat cache keeping a
  derived replica's untracked files while a subsequent verify rebuilds the cache.
- Claim-time eviction: `agent/src/pool.rs` and `test/v1/pool.test.js` cover idle derived eviction at
  claim start, held-replica survival, replica 0 permanence, release-refreshed idleness and removal
  of untracked files with an evicted tree.
- Claim identity and adopted never: `agent/src/pool.rs` covers a swept candidate identity being
  rejected without recreating state/root and a recreated same-id replica being rejected under the
  old enumeration. `test/v1/pool.test.js` races claims against a sweep over a large materialized manifest.
  `test/v1/legacy-state.test.js` covers an old-agent adopted workspace under foreground `never`
  through `verifyOnly`, and `SYNC_REQUIRED` for an unpublished filtered manifest without touching
  the excluded file.
- Changed-sync hashing and metadata adoption: `test/v1/legacy-state.test.js` runs a changed sync
  after old-agent state with no baseline, after a stale generation bump, and with a same-size
  rewrite; `agent/src/sync.rs` covers corrupt stat rebuild, corrupt manifest refusal, equal-content
  mtime adoption, symlink target updates, directory mtime no-ops, legacy-entry comparison and
  deepest-first directory deletion. `test/v1/pin-lifecycle.test.js` covers a real supervisor's
  metadata-only adoption and excluded-path materialization; `test/unit/supervised.test.js` covers a
  retried failed drain write.
- Transport diagnostics: `test/unit/client.test.js` fails initialize with stderr and asserts the
  sanitized text in `INVALID_FRAME`.
- Manual/phase-2 gate: two connections claim different replicas of one workspace and sync/exec
  concurrently without either blocking; `replica.list` shows FREE/HELD/SYNCING/STALE; GC returns
  `skipped` while a transaction is open.
