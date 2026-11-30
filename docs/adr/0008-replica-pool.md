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
  `lease.lock`, so an old controller and a new controller contend on the same primitive.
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
  `data:{replicaId:0}`. The legacy `workspace.lease` is unchanged and still claims replica 0,
  returning the same error while stale. Derived replicas heal under the new claim: discard a journal
  before `applying`, resume an `applying` journal forward, wipe a never-committed materialization.
  The stat cache is derived data: a corrupt or stale cache is kept (with untracked files) and
  rebuilt by verification, never a reason to wipe a committed replica. A corrupt authoritative
  `state.json`/`manifest.json` or an unresumable journal still wipes a derived replica; replica 0
  reports `STORE_CORRUPT` when selection reaches it.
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
A legacy state without those fields is adopted: an unknown root is never treated as wholly owned.

- Classification is by byte-exact relative path. An adopted replica owns its previous manifest plus
  paths that do not exist; an existing path outside both manifests that is not excluded, preserved
  or an alias is foreign. A created replica owns its whole non-excluded area. Inodes are a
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
  (including the empty-plan branch) and from an invariant no-op/`verifyOnly` begin (a no-op is only
  allowed when the ownership set is empty), and from `exec.start` under an invariant claim that has
  not established the invariant under that claim yet. `ever_synced` is set by a commit, a no-op or
  an exec-start establish and is never cleared by an exec or abort; a later exec after a command
  verifies/repairs without sweeping, so it keeps the command's output. A plain claim and the legacy
  lease keep today's verify/repair without a sweep and never require a grant.
- Apply runs one delete pass first — managed deletes, sweep entries and type-changing updates,
  deepest path first — then directories parents-first, then files and symlinks. File→directory,
  directory→file and file/symlink transitions therefore complete instead of returning
  `UNSUPPORTED_METADATA` or writing into a stale type. A pure sweep keeps the generation; a
  manifest change bumps it. Per-entry sweep conflicts (`changed`, `enotempty`, `eacces`, `mount`)
  are reported as `sweepSkipped`, never an abort. A foreign directory is a delete only when no
  excluded, preserved, aliased, mounted or still-managed content remains below it; otherwise it is
  retained with reason `content`. A replaced ownership `overwrite` fails the commit with
  `PLAN_MISMATCH` instead of writing over the replacement; a replaced `delete` is skipped. The
  sweep never enters an excluded directory and retains a mount point.
- A non-UTF-8 name or special file outside an excluded/preserved subtree is `UNSUPPORTED_METADATA`
  with `{path, reason}`. A destination that rewrites names without folding is
  `UNSUPPORTED_METADATA` with `{reason:"non-preserving"}` before the plan, because the invariant
  cannot be established.
- Before a plan under a claim the agent probes the destination once per `(dev, ino)` per process
  for case folding, Unicode normalization folding and byte-preserving `readdir`. A read-only
  preview uses a cached result or treats names as exact; its collision is a hint and the claim-time
  probe is authoritative. Two new names in one directory that fold together are `NAME_COLLISION`
  before any journal is written; a disk name that folds to a managed sibling is an alias and is
  kept, and a directory alias is entered under the managed spelling so its children are compared
  with the managed names. Folding uses full NFD, full default case folding and NFD again, using
  only the insensitivities the probe reported.
- A recorded root identity that no longer matches the current root is `ROOT_MISMATCH` before
  `applying`; the state and journal are kept, never wiped.

### Protocol (additive, minor 1.2, capability `workspace.replicas@1`)

- `replica.claim`, `replica.release`, `replica.list`.
- `store.pin`, `store.unpin` (`workspaceId` and `pinId`), `store.gc`; none requires
  `workspace.open` on the calling connection, and a pin requires a published manifest.
- `sync.begin` returns `noop` / `known` / `entries`; `claimId` aliases `leaseId` on all transaction
  operations and `exec.start`.
- `exec.start` and no-op sync verify; legacy lease keeps the old behavior.
- `artifact.open`, `transfer.get` and `sync.previewBegin` accept optional `replicaId`; preview
  results carry the selected `replicaId` additively.
- `workspace.open {unmanaged:true}` registers a scratch root with no managed state; managed open of
  it still reports `WORKSPACE_UNMANAGED`, and unmanaged open of a managed workspace reports
  `WORKSPACE_MANAGED`.
- `workspace.lease` is a claim of replica 0 on `lease.lock`, returning `leaseId` and `claimId` with
  the same value; `workspace.release` and `workspace.sync` keep working.
- `workspace.invariant@1` is advertised. It is not in a required handshake list: a controller
  reads the capabilities and chooses `replica.claim {contract:"invariant", matcherDigest, excludes}`
  when present, otherwise the default `claim` or the legacy lease. A 0.12 controller that sends no
  contract gets `claim`.
- `sync.plan`/`sync.previewPlan` return `foreign`, `ownershipRequired` and `foreignDigest`;
  `sync.planPage`/`sync.previewPage` accept `kind:"foreign"`. `sync.previewBegin {adopt:true}`
  scans an unmanaged root read-only for an adopt plan. `sync.commit` accepts the optional
  `ownership` grant and returns `sweepSkipped`.
- New codes `REPLICA_POOL_EXHAUSTED`, `REPLICA_UNKNOWN`, `MANIFEST_MISMATCH`, `STORE_CORRUPT`,
  `WORKSPACE_MANAGED`, `OWNERSHIP_REQUIRED`, `NAME_COLLISION`, `ROOT_MISMATCH`; errors may carry
  structured `data` (holders, replicaId, expected/actual, the sorted ownership path list).
  Old clients ignore extra fields.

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
- **Legacy fallback.** `workspace.replicas` absent means `workspace.lease`, replica 0, an empty
  claim manifest, no `claimId`/`desiredManifestDigest` fields and the old lease-per-operation
  lifecycle. `runWorkspace` keeps the legacy sync-then-exec lease flow; scratch follows the same
  legacy path because an old agent has no unmanaged open.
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
  apply path. A plan or an old agent pins nothing. A `sync:"never"` job is different: there is no
  source scan or upload. Preparation reads the current replica list, chooses owner affinity then MRU,
  and pins that committed snapshot without a claim or any mutation. The snapshot is a tree, not a
  specific replica: whichever replica the supervisor claims is materialized under the current
  policy with `deleteManaged:true` and the run's excludes. Excluded entries are removed from the
  materialized manifest before planning and are never written or deleted, so the run manifest is
  the pin minus excludes and an excluded local value survives. A created replica's non-excluded
  untracked paths are swept by the invariant; excluded, preserved and mount paths remain. The policy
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
  `REPLICA_REQUIRED` with the list. An old agent is replica 0. A read never gates on replica 0
  being `READY` when a named healthy replica exists. The agent serves the replica's live tree: each
  file is opened once and its transferred bytes are SHA-256-verified, so a read concurrent with an
  applying sync or a running command can see an old or a new version of a file (atomic rename, never
  a torn file). There is no multi-file snapshot across calls and no read gate.
- **Scratch transfers.** `fleet_upload`/`fleet_download` pass `unmanaged: true` for scratch. A
  replica-pool agent registers the root with `workspace.open {unmanaged:true}` and then uses
  `transfer.put`/`transfer.get`; an old agent keeps the managed open, and old managed scratch state
  is migrated once as above. Scratch still has no state directory, manifest or journal.
- **Store GC.** `fleet_gc` and `fleet gc` default to a dry run and accept a duration grace age. The
  agent's references are every replica manifest, every journal (any phase), every pin and every
  transaction seeded from the store; GC takes the exclusive store lock non-blocking and reports
  `skipped` while a sync holds it. `store.pin`, `store.unpin` and `store.gc` resolve the workspace
  by id on a fresh connection, which is what lets a job connection release its pin. A
  `replica.list` failure never turns status into an error, and an old agent reports no pool.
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

## Compatibility

The phase-2 controller uses `replica.claim` and carries `claimId` through sync and exec. The agent
contract stays additive: an old controller that sends neither `claimId` nor
`desiredManifestDigest` still gets the legacy replica-0 lease, `entries` sync and
`leaseId`/`expectedGeneration` exec. A controller that sends no claim contract gets `claim`, which
keeps today's verify/repair without a sweep or an ownership grant; `workspace.invariant@1` is
advertised and read by the controller, never required. The controller likewise keeps a legacy
branch for an old agent:
`workspace.replicas` absent means `workspace.lease`, replica 0, empty claim manifest and no new
fields. `FLEET_AGENT_BIN=<new binary> node --test 'test/**/*.test.js'`,
`FLEET_AGENT_PREV_BIN=<v0.12 binary>` and the old-agent pool test remain hard acceptance gates.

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
  selection with no usable alternative returns `RECOVERY_REQUIRED`; the legacy `workspace.lease`
  still claims replica 0 and reports recovery. The old controller therefore keeps its actionable
  signal without making the whole workspace unavailable.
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
  explicit `prefer:0`/`maxReplicas:1` recovery, legacy lease recovery, stale derived heal, eviction,
  legacy lease mapping, read-only list, liveness labels, noop/known/entries, store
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
  stale c0, `REPLICA_REQUIRED`, old-agent reads, a background job's replica id, no empty derived
  replica, CLI affinity and the claim-probe race.
- Legacy state and store repair: `test/v1/legacy-state.test.js` uses the old agent binary for
  deleted-file repair, stale stat baselines, adopt, old adopted workspace, unpublished background
  snapshot and managed-scratch migration.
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
  100-path error truncation. `agent/src/session.rs` covers the invariant claim contract, a foreign
  no-op taking the known path, exec sweeping only under invariant and only before `ever_synced`,
  the legacy lease/claim no-sweep flow, preview collisions on an exact vs insensitive probe, and
  the adopt preview. `test/v1/invariant.test.js` covers the controller's
  plan/ungranted/granted/noop/never flow and the raw legacy lease flow;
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
