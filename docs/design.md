# Design

The normative wire contract is [`protocol/SPEC.md`](../protocol/SPEC.md); the state machines,
including every crash window, are in [`protocol/STATE.md`](../protocol/STATE.md). This document
explains why the components are split the way they are.

## 1. Problem

An agent session executes its tools where its runtime lives. That is right until one command needs
more CPU, memory or a device than the session host has. Moving the session breaks continuity;
starting a second runtime fragments state. What remains is to move **the work**: replicate the
workspace, run one command, bring back what it produced.

## 2. Model

```
canonical workspace (controller)
        │ sync (desired manifest + blobs)
        ▼
node store: blobs/<sha256>, manifests/<digest>       (immutable, content-addressed)
        │ materialize / update
        ▼
replica pool:  c0 (configured root)   c1 .. cN (<root>.tug/replicas/<id>)
        │ claim + exec
        ▼
artifacts
```

- The canonical tree is the only writer; every replica is derived state.
- The node owns the truth about its replicas: claim, generation, manifest, journal and the shared
  content-addressed store.
- The controller owns planning, the manifest it wants, and the local artifacts.
- Multiple connections can sync and execute concurrently on different replicas of the same
  workspace. There is no workspace-wide lease and no queue behind another agent's sync or run.

This split is the central decision. A controller-side lease cannot fence a second controller; a
node-side generation cannot be forged by a stale controller. A single shared tree cannot be
wait-free: one path can hold only one version at a time. Readers are wait-free only when a new
version is published beside the old one (RCU/MVCC), so the node publishes per-replica roots and
lets `flock` choose one.

Controller configuration is explicit. `tug init` writes the host registry and the project
configuration outside the repository; a project without that file is `CONFIG_MISSING`. There is no
derived configuration view and no default `result*` exclusion. A checkout-scoped project derives
its workspace id from `projectId + root` so existing checkout state remains addressable, but the
scope itself is stored in the project file.

## 3. Invariants

| # | Invariant | Where it is enforced |
|---|---|---|
| I1 | One writer, canonical → replica | no reverse path exists |
| I2 | Work runs only at the expected generation | `exec.start.expectedGeneration`, per replica |
| S1 | Immutable store | blob created by verified rename, never modified; manifest published after every blob; GC only unreferenced and old |
| S2 | One claim per replica | `flock(LOCK_EX \| LOCK_NB)` on the replica claim; contention selects, never waits |
| S3 | Coherent runs | `exec.start` needs the claim, no journal, matching manifest and a clean verify |
| S4 | No foreign writes | Tug writes to replica r only under claim(r) |
| S5 | One canonical writer | no reverse path exists |
| S6 | Bounded eviction | opportunistic at claim time; Tug-created, free, idle replicas `k>=1` only; release refreshes idleness; replica 0 never evicted |
| S7 | State from liveness | journal+free = STALE, journal+held = SYNCING; a journal alone is not RECOVERY |
| S8 | Apply-time mtimes | the agent never copies controller mtimes; mtimes only increase per replica |
| I4 | Excluded paths are never deleted or repaired | compiled policy at plan, commit and point of use; the sweep never enters an excluded directory |
| I5 | Foreign files are deleted only with consent | created-root ownership, adopted M0 consent, or a durable per-matcher grant |
| I6 | A crash leaves the previous generation or a journaled apply | journal written before apply |
| I7 | Commands do not inherit the caller's environment | `env_clear` + fixed base + declared vars |
| I8 | Streams are bounded and credit-controlled | 8 MiB spool, credit accounting |
| I9 | Unknown outcomes are reported, never guessed | `JobState::Unknown`, `OPERATION_UNKNOWN` |
| I10 | A replica establishes its invariant before a command runs | one verify/repair/sweep path shared by commit, invariant no-op and exec |
| I11 | Ownership is a name, not an inode | byte-exact managed path; inode only guards a planned delete and the root |

## 4. Components

### Agent (Rust, `agent/`)

- `frame`: length-prefixed framing, size limits, seq validation.
- `session`: handshake, dispatch, claim/txn binding, stream pump, stdio loop.
- `workspace`: workspace registry, replica layout, root guard, liveness classification.
- `pool`: replica selection, `flock` claims, healing, eviction, pool policy.
- `store`: blobs, published manifests, pins, store lock, GC, backfill.
- `stat`: per-replica stat cache and O(managed paths) drift comparison.
- `sync`: manifest diff, journal, apply, commit, abort, verification, repair and the invariant.
- `ownership`: byte-exact ownership classification, the canonical foreign digest and the sweep scan.
- `probe`: the per-`(dev, ino)` filesystem name probe and name folding.
- `exec`: argv spawn in a new session, process-group termination, buffered streams.
- `model`: entries, digest, policy matcher, job states.

A process, not a service: it is spawned over SSH stdio or by the iroh connector, serves one
connection and exits. The agent has no listener, no credential store, no upgrade daemon.

### Controller (TypeScript, `src/`)

- `protocol/frame` and `protocol/client`: framing, JSON-RPC, streams, credits, structured error
  details.
- `protocol/workspace`: local scan, SHA-256 per file, manifest digest sorted by path bytes exactly
  like the agent; an optional advisory digest cache may replace a file's content read when this
  scan's `lstat` identity matches the recorded one.
- `protocol/scan-cache`: the advisory per-root digest cache and its private file store (format,
  identity rule, implementation of the load/save policy).
- `protocol/claim`: `replica.claim` and the admin/recovery `workspace.lease`, affinity keys and
  release.
- `protocol/operations`: sync, exec, fetch, status, replica-pool, store GC and pin helpers.
- `run`: one-claim lifecycle across sync and execution, plan-only previews, scratch, and the
  background prepare/pin path.
- `status` and `duration`: pure pool summaries and duration parsing shared by the plugin, CLI and
  service.
- `cli`, `plugin`, `in-process-jobs` and `supervisor`: thin adapters carrying owner, host pool
  policy, expected manifest, preferred replica, manifest pin and the `TUG_SCAN_CACHE` policy through
  the lifecycle.

No transport logic outside `protocol/transport.ts`; no agent logic in the plugin. Plan tokens and
supervisor admission bind the endpoint identity (`ssh:port` for SSH, `iroh:<nodeId>` for iroh).
Endpoint-bound approvals always carry the endpoint and never identify a machine by the alias alone;
where the approval pattern includes the alias, it is an additional discriminator. Relay URLs and
direct UDP addresses are routing hints; they are not part of identity. An iroh session is one
`tug-iroh` helper process bridging one QUIC stream to the agent's stdio, with no SSH fallback.

## 5. Why not rsync/bash

Both are excellent at what they do, and both create a second contract:

- a bash wrapper cannot stream with backpressure, cannot report structured progress, and needs
  quoted-script tricks for cancellation;
- rsync excludes must stay byte-for-byte compatible with the manifest matcher, or the plan and the
  transfer disagree — a class of bug we had to test around. This is why the agent is the single
  exclude compiler: the controller evaluates the agent's AST instead of maintaining a second
  matcher.

The agent owns both the file semantics and the process semantics in one place. This costs an
installed binary per node. That is the trade: one contract instead of three.

## 6. Synchronization

`claim → begin → (entries|known|noop) → plan → blob.put → commit` on one replica, with a separate
in-memory preview for `mode=plan`.

- The controller claims a replica, then sends its desired manifest. The agent diffs it against the
  replica's last committed manifest. A different replica runs the same flow in parallel.
- `begin` has three modes: `noop` when the replica already carries the desired digest and policy,
  verifies clean and the ownership set is empty; `known` when the store has the desired manifest
  (seeded, no entries streamed); `entries` otherwise. Protocol 1.3 has one claim contract; there is
  no old-controller shape.
- Missing blobs are content-addressed, verified on receipt and published by rename. A transaction
  holds the store shared lock from begin through commit so GC cannot remove what it references.
- Commit applies a journal in place under the claim, publishes the manifest, records the stat cache
  and only then writes generation + manifest. A crash during apply leaves `applying`; completing
  forward is the recovery. `sync.inspect` classifies by journal + claim, not by journal alone.
- Replica 0 uses its original state paths and `lease.lock`; derived replicas use
  `<root>.tug/replicas/<id>` and `<state>/<ws>/replicas/<id>`. New replicas start empty and
  materialize from the store. `workspace.lease` is only the admin/recovery lock.
- Entry-level atomicity (temp file, fsync, rename) is guaranteed; whole-tree atomicity is not. The
  per-replica generation precondition is how a caller asks for a coherent snapshot.
- Drift verification lstats managed paths against `stat.json` before a no-op sync or an exec under a
  claim and repairs from the store. It never hashes file content on the normal trusted path; that
  path uses ino/size/mtime/ctime. A missing path is recorded as missing; a missing or stale baseline
  is re-verified by content hash against the manifest, repaired, and only then recaptured. A
  corrupt stat cache is derived-data corruption and rebuilds the same way; corrupt state, manifest
  or journal files are `STORE_CORRUPT`. A valid cache survives agent restarts: only a legacy
  `fleet` migration (or a cache whose `schema` is missing or not the current one) discards it, so a
  warm no-op verifies by lstat alone instead of hashing the managed tree again on every start.
- The controller's local scan has its own advisory digest cache (0.16.4, on by default since
  0.16.5, `TUG_SCAN_CACHE`). It is keyed by the scan root's real path and by each file's
  `dev/ino/mode/size/mtimeMs/ctimeMs`; only `digest` can come from it, and every other manifest
  field still comes from this scan's `lstat`. A miss is stored only when both timestamps are older
  than scan start minus 3 s and the opened descriptor is still the walked object; a hit never reads
  the file. The file is checksummed, owner-only, never followed through a symlink and discarded
  whole on any validation failure. `TUG_SCAN_CACHE=off` disables the cache; `verify` additionally
  hashes every file and reports mismatches; a cache failure never fails or changes a run. There is
  no walk cache: per-file `lstat` remains.
- `sync.plan` adds every desired file blob missing from the store to `needed`, even for unchanged
  paths. The controller uploads `needed` even when `changes` is empty. That is how an adopted or
  old-agent workspace completes the store, and why a no-op `sync.begin` requires every blob to be
  present before taking its shortcut. A commit with changes verifies the whole desired tree before
  publishing: a trusted cache uses stat for unchanged paths, no trusted cache hashes them, and
  drift is repaired from the store. An empty plan adopts a metadata-only desired manifest at the
  same generation without rewriting matching files; the generation counts content changes, while
  the manifest digest changes. Consumers compare `(generation, manifestDigest)`.
- `sync.previewBegin` accepts an optional `replicaId` (default 0) and previews that replica's
  committed manifest. A missing derived replica is `REPLICA_UNKNOWN`; a stale journal is
  `RECOVERY_REQUIRED`; a held sync does not block the last committed manifest. Preview is read-only
  and never creates a root, state directory, journal or manifest. `adopt:true` scans an unmanaged
  root read-only for an adopt plan and returns M0 with `state:"UNMANAGED"`.
- Ownership is classified by byte-exact managed path in every transaction. An adopted replica owns
  its previous manifest and missing paths; a created replica owns its non-excluded area. Anything
  else that exists is foreign. `sync.plan` returns the foreign set and a canonical digest; an
  apply commits only with a durable per-matcher grant when the set needs one. The grant is written
  with the generation, so a crash cannot leave a generation whose ownership is unrecorded.
- The scan also derives transitions: a desired path whose disk type differs. They share the delete
  pass with managed deletes and ownership entries, are not content changes and never bump the
  generation. Reserved type refusals (an ancestor outside the delete set, a desired non-directory
  over a directory with retained content, or a type change on a mount point) are
  `UNSUPPORTED_METADATA` `type-conflict` before `applying` and are rechecked in `commit`.
- Apply is one delete set first (managed deletes, transitions, ownership entries; deepest first),
  then directories, then files and symlinks. A pure sweep keeps the generation; a manifest change
  bumps it. Optional conflicts are reported as `sweepSkipped`; a mount point or a directory with
  retained content is retained. A replaced ownership overwrite is a recoverable `PLAN_MISMATCH`
  after `applying` (or at commit, while still abortable) instead of a write over the replacement.
  Resume converges from disk and never re-asks for a grant.
- The destination is probed once per `(dev, ino)` for case, normalization and byte preservation; a
  folding pair is `NAME_COLLISION` before a journal. Alias detection is a read-only per-pair check:
  disk `N` aliases managed `M` when `M` is not listed and `lstat(M)` has the same `(dev, ino)` as
  `N`, so preview and claim agree on any filesystem. A directory alias is entered under the managed
  spelling and never deleted; a desired-only sibling with no exact disk entry is an overwrite
  needing a grant. Non-UTF-8 names, special files and a non-preserving non-folding destination are
  `UNSUPPORTED_METADATA`; names fold with full NFD and full case folding.
- A root identity that compares `Same` or `Renumbered` is accepted; `Unverifiable` is
  `ROOT_MISMATCH` before apply with `reaccept:true` and an opaque `consentDigest` that re-accepts
  the root on claim or recovery lease; `Replaced` or `Missing` is `ROOT_MISMATCH` with
  `reaccept:false`. The state, journal and root are kept, never repaired by deletion.

Run flow:

```
workspace.open ──▶ replica.claim ──▶ sync.begin ──▶ plan/blob.put/commit (or noop)
                                             │
                                             └──▶ exec.start(claimId) ──▶ artifact.open/transfer.get(replicaId)
                                                                       │
                                                                       └──▶ replica.release
```

The claim is held across sync and execution, so no second agent can enter the same replica. Another
agent claims a different replica and runs the same flow concurrently. A managed transfer or
artifact read takes the same claim file shared for its lifetime: an exclusive claim refuses it with
`WORKSPACE_BUSY`, and a claim cannot start while the read holds it.

### Controller flow

1. **Plan.** The controller scans the source and computes `desiredManifestDigest` from entries sorted
   by path bytes. It asks the agent for `replica.list`, chooses a free affinity replica
   (`lastOwner === owner`), then a free replica with the desired digest, then the most recently used
   free replica, else replica 0. `sync.previewBegin` targets that `replicaId`; the preview never
   claims or provisions.
2. **Approve.** The plan token is
   `tug-plan-v2:` + SHA-256 of canonical
   `{workspaceId, hostIdentity, root, excludes: sorted-unique, matcherDigest, foreignDigest,
   desiredManifestDigest}`. `matcherDigest` is the agent-compiled AST digest. `foreignDigest` is the
   plan's ownership set. An apply rescans and compares it, re-previews the ownership set before
   claiming and refuses a different set after the real plan.
3. **Claim.** A standalone sync opens the workspace, acquires one claim and releases it in
   `finally`. A run opens once, acquires one claim, and passes the same claim through sync and
   execution; the claim is released after the job reaches terminal or on any failure. Every claim
   carries the compiled matcher and its raw excludes; there is no contract switch.
4. **Sync.** `sync.begin` sends `claimId`, `desiredManifestDigest`, `matcherDigest` and the same
   excludes. `noop` returns no transaction only when the ownership set is empty,
   `known` skips entries and plans/commits from the store, and `entries` streams the manifest.
   `sync.plan` returns `foreign`, `ownershipRequired` and `foreignDigest`. An apply without a grant
   stops with `OWNERSHIP_REQUIRED` and the list; `grantOwnership` sends the digest that the plan
   showed. On the plugin path the tool previews the plan first and asks the separate `tug.own`
   permission with that digest, count and sample paths; the apply reuses the preview token, so the
   grant is bound to what the user approved. `sync.commit` returns the actual manifest digest,
   which updates the claim, plus `sweepSkipped`.
5. **Exec.** `exec.start` sends the same `claimId`, `expectedManifestDigest` and generation. If the
   claim is not yet marked synced and the expected manifest differs, the controller calls
   `ensureReplica`: `known` plans/commits from the store, `noop` does nothing, and `entries` is
   `SYNC_REQUIRED` because the controller has no source at that point. The agent establishes the invariant (verify, repair, sweep) before an exec only while no invariant
   was established under that claim yet (`ever_synced`); after a commit, no-op or first exec, a
   later exec verifies/repairs without sweeping and keeps the previous command's output. Verify,
   repair and capture filter the committed manifest by the claim's excludes. `exec.start` returns
   the number of restored paths as `repaired` and any retained sweep paths as `sweepSkipped`. The
   `sync.begin` is
   `verifyOnly:true` for the no-source
   path: a clean adopted tree may noop without a complete store, drift with a missing blob is
   `STORE_CORRUPT`, and a filtered manifest that was never published needs one full sync.
6. **Scratch.** An unmanaged root is opened with `workspace.open {unmanaged:true}` and executed
   without a claim.

Pool exhaustion is never retried; the error carries `details.holders`. A pre-1.3 agent is refused
at handshake; there is no fallback to `workspace.lease`.

## 7. Execution

- Execution runs under a claim on one replica; a second replica runs the same command in parallel
  without waiting for a workspace-wide lease.
- Scratch is registered with `workspace.open {unmanaged:true}`: the root is created private if
  absent but no state directory, manifest or journal exists. `transfer.put`, `transfer.get` and a
  claim-less `exec.start` work there; managed workspaces always require a claim. Scratch upload and
  download use the same unmanaged registration. A running job or transfer holds `scratch.lock`
  shared, so removal and TTL are `WORKSPACE_BUSY` rather than pulling the root away. Entries expire
  after 168 h idle (`lastUsedAt`, falling back to `createdAt`) on a later unmanaged open; an
  `origin:created` root with a recorded birth time and a matching identity is staged to
  `<root>.tug/trash`, while an adopted or legacy root is only unregistered. The open reports
  `statvfs` space and the controller refuses below 1 GiB free. Old managed scratch state with the
  same root and an idle state is migrated once by renaming the state
  directory to `<id>.managed-legacy` and removing its `state.json` marker; non-scratch ids stay
  managed.
- A read names a replica. `tug_download`/`tug_fetch` and the CLI resolve an explicit id, or the
  only replica; more than one is `REPLICA_REQUIRED` with the list. Job and run results carry
  `replicaId`. A pool read never gates on replica 0 being `READY`. The agent serves the replica's
  live tree under that replica's shared claim lock: one file is opened once and its transferred
  bytes are digest-verified, while a concurrent exclusive claim is `WORKSPACE_BUSY` instead of
  mutating the tree underneath the read. The read has no multi-file snapshot across calls.
  `workspace.remove` probes the claim file exclusively, so an open managed transfer or read makes
  removal `WORKSPACE_BUSY`.
- Replica files are filled with `FICLONE` when the filesystem supports reflink, otherwise a byte
  copy. Both keep the temp-file, fsync, mode, monotonic mtime and rename rules; the replica never
  hardlinks the store blob. Deletes are deepest-first, so an empty managed directory is removed;
  a directory/non-directory conflict with the pin remains `UNSUPPORTED_METADATA` (no recursive
  replacement).
- Idle eviction is opportunistic at the start of a claim, not a timer: the sweep takes each
  derived replica's claim lock non-blocking, re-reads release-refreshed idleness, skips held
  replicas and replica 0, and removes the replica tree including untracked files. Leftover trash is
  reclaimed by later sweeps. A claim racing the sweep rechecks state/root `(dev, ino)` under the
  registry lock and, before taking the claim lock, compares optional `state.json` content; a swept
  or recreated slot is skipped, never an empty replacement, and content that changed on the same
  state inode makes the claim re-enumerate the candidates once and retry. Deletion stays synchronous inside the claim: measured cost is
  about 2.6 s per 100,000 files, bounded by the number of evicted replicas and any leftover trash. A
  very large deletion can exceed the controller request timeout; the slot is already renamed to
  trash, but the retry's claim-start sweep reclaims that trash synchronously and may spend the
  remaining deletion time. A sweep failure is logged, never fatal.
- argv only; no shell mode.
- New session, process-group termination, optional timeout, optional cgroup later.
- stdout/stderr are credit-controlled streams with a bounded spool.
- Cancellation is a request; the final state reports the real outcome.
- A connection loss cancels the jobs of that connection and records the outcome; an agent crash
  leaves `unknown`.

### Detached background jobs

The OpenCode plugin's background jobs can outlive an OpenCode runtime restart without turning Tug
into a remote daemon. The extension service launches a local supervisor with the app runtime; the
supervisor owns the transport connection and writes atomic job records under
`~/.local/state/tug`. The plugin writes start/cancel requests and reads records through
the same directory. There is no listener and no new credential.

The agent still spawns per connection. Its new teardown rule is that closing the stdio session
terminates the job's process group, so a dead supervisor cannot leave an orphan on the node. The
supervisor's own teardown cancels active jobs first; a crash is reported as `interrupted`. The
design and its failure table are in ADR-0007.

Background preparation for `tug_run` with `background:true` uses one connection and one claim:
`workspace.open → replica.claim(hostPolicy) → sync under the claim → store.pin(committed manifest)
→ replica.release`. The order commit → pin → release is mandatory; there is no window where the
prepared manifest is unprotected after the claim is gone. A plan returns before a job is created and
pins nothing. A `sync:"never"` background job instead does no
source scan or upload: it reads the current replica list (owner affinity, then MRU), pins that
committed snapshot without a claim or mutation, and the supervisor materializes it under the
current excludes on whichever replica it claims. Entries excluded by
that policy are filtered out of the materialized manifest and never written or deleted; the run
manifest is the pin minus excludes, and excluded local values survive. The policy applies even
when the job lands on the pinned replica itself; foreground `sync:"never"` passes the same policy
before exec (and on a never-synced empty manifest, skips materialization without sending an empty
expected digest). Foreground `never` on an old-agent adopted workspace uses `verifyOnly` so an
incomplete store does not force `entries`; a filtered manifest that is not published is
`SYNC_REQUIRED`, never an unfiltered fallback. The pin names the pinned manifest; materialization returns the filtered pair, `exec.start` expects the filtered digest, and
the exec result/job record carry it. An unpublished legacy manifest fails
preparation with `STORE_CORRUPT` telling the caller to sync once. The pin TTL is
`min(7d, max(24h, effectiveTimeout + 1h))`, so a supervisor crash is covered until expiry. A pin
failure fails preparation instead of starting an unprotected job. If the supervisor is unavailable
or throws, the controller unpins before the in-process fallback (which claims immediately itself).

Background requests carry `owner`, `expectedManifestDigest`, `preferReplica`, `maxReplicas`,
`idleMs`, `pinId` and `pinExpiresAt`. The supervisor/in-process job path gives the policy and
expected manifest to `startExecCommand`, which acquires a claim (preferring the synced replica),
materializes the expected manifest with `ensureReplica` when needed, and releases the claim after
the job is terminal. The supervisor unpins on the same connection once `exec.start` has resolved;
start failure, queued cancellation, shutdown and the retry deadline also unpin. Unpin cannot change
the job outcome. A protocol-1 or protocol-2 supervisor is structurally recognised but gets no new
work: the plugin requests a cooperative drain once, runs in-process and releases the pin until the
old supervisor exits, and never grace-interrupts its jobs. A dead recognised lock is cleared and
replaced by the current protocol. Supervisor protocol 3 is the current one; the known set is
`{1, 2, 3}`. Only protocol 3 is admitted for new work.

Rollback note: a 0.14 build cannot read a protocol-3 lock, so its `readLock` returns null and its
acquire path cannot clear a stale one. After a crash followed by a downgrade, an operator must
remove `supervisor.lock` from the state root (`$TUG_STATE_DIR`, default
`~/.local/state/tug`) by hand before 0.14 can start a supervisor. A 0.14 plugin
beside a live protocol-3 supervisor is not supported: it cannot see the protocol-3 discovery, so it
would treat that supervisor's running records as orphaned. Do not share one state root between a
0.15 and a 0.14 install.

Only `REPLICA_POOL_EXHAUSTED` keeps the job queued: its request, pending entry and pin stay, and it
retries after 1 s, 2 s, 4 s … capped at 30 s. The window ends 10 minutes after `requestedAt`, when
the job becomes `failed` with `endedAt` and the agent message including `holders`. Other errors fail
at once; cancellation during backoff becomes `cancelled`. `requeueCount` and `lastAttemptAt` are
additive record fields.

### Status and GC

`tug_status`, `tug status` and the extension status section add a pool summary: replica count,
held count, store bytes, `maxReplicas`, `idleMs`, per-replica state and store counts. A
`replica.list` failure leaves the host's normal status intact; an old agent reports
`poolSupported:false` with empty pool fields. `tug_gc` and `tug gc` default to a dry run and
accept a duration grace age; the agent skips collection while a sync holds the exclusive store lock.
Pins, replica manifests, journals and transaction source manifests are references.

## 8. Errors and recovery

Stable codes (`protocol/errors.json`) and a `retryable` hint. Mutations are not replayed
automatically; an unknown outcome is inspected first. `OWNERSHIP_REQUIRED` is an approval gate with
the sorted foreign list, `NAME_COLLISION` is a destination-name refusal and `ROOT_MISMATCH` is a
replaced root; all are non-retryable. The controller's `sync` wraps a transaction in `abort` on
failure. The agent skips a stale replica 0 for pool claims, so derived replicas remain
usable; an explicit `prefer:0`, a pool limited to replica 0, or no usable alternative returns
`RECOVERY_REQUIRED`, while a live journal on a held replica is `SYNCING`, never a recovery
instruction. The admin/recovery lock (`workspace.lease` with `recovery:true` and a `txnId`) claims
replica 0 only for an orphan journal, returns `WORKSPACE_BUSY` while held and is refused when
there is no journal; derived replicas heal under a new claim, and `tug recover` keeps working on
replica 0. A pre-0.13 journal is
`STATE_TOO_OLD` and is never resumed or wiped. A corrupt or stale stat
cache never wipes a derived replica or its untracked files; verification rebuilds it. A damaged but
existing replica stays selectable but retained: an unresumable journal, unloadable authoritative
state, a stored-root or root-identity mismatch, and a root with no journal or committed state that
holds anything other than Tug temporary names are skipped without a wipe. Only a never-committed
materialization whose root is absent or Tug temporary-only is wiped and claimed; a root-only slot
counts against `maxReplicas`. Idle eviction additionally requires `origin:created`, loadable state
and manifest, a recorded birth time and a matching real root; a weak identity is never deleted.
When selection reaches a corrupt replica 0, its manifest returns `STORE_CORRUPT` and the claim does
not continue to the next candidate.

## 9. Non-goals for v1

Screen, input, browser, devices, PTY, watch mode, multi-node scheduling, network listeners,
dynamically loaded modules, Windows. The protocol reserves nothing for them: they are negotiated
capabilities, added with their own modules and tools.

## 10. Open work

Phase 1 froze the agent-side store, replica pool, claims and protocol additions. Phase 2 added the
controller claim lifecycle, desired-state plan tokens, background pin/materialize/requeue, host pool
policy, GC/status tooling, scratch transfers and SSH transport diagnostics. The invariant core adds
ownership state, the durable per-matcher grant, the filesystem probe, the shared establish-invariant
path and the supported type transitions. The administrative slice adds `workspace.list` and
`workspace.remove`, explicit `replica.evict`, plan metrics and exposed paths, the controller source
report, scratch TTL/lock/preflight and optional sizes, advisory growth and capacity, per-workspace
supervisor admission, and removal plans that measure outside the registry lock. The failure-injection
suite and the live tug/OpenChamber proof remain the gate. The protocol deliberately makes those
tests possible: every phase boundary is observable, every state is reported, and every unknown is
named.
