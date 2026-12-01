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
ABSENT ──open unmanaged──▶ UNMANAGED (root + scratch.json; no managed state, journal or manifest)
UNMANAGED ──open/adopt──▶ READY
UNMANAGED ──open unmanaged──▶ UNMANAGED
UNMANAGED ──TTL/remove──▶ ABSENT (root kept unless created and identity-proven)
ABSENT ──preview──▶ ABSENT (no state, no journal)
```

- Workspace-level states stay `ABSENT | UNMANAGED | READY`. `RECOVERY` is reported only for replica 0
  with a stale journal; a live transaction is `READY` with `recovery:false`.
- A workspace has no generation of its own. `workspace.open`, `workspace.status` and
  `workspace.probe` report replica 0 for compatibility; each replica carries its own generation and
  manifest.
- `workspace.open {unmanaged:true}` creates the root `0700` if absent and writes
  `<stateRoot>/<workspaceId>/scratch.json` (`{root, createdAt, installationId?, origin,
  rootIdentity?, lastUsedAt}`). `origin` is `created` only when this open created the root; a
  legacy entry loads as `adopted`. It creates no `state.json`, manifest, claim or journal and
  returns `UNMANAGED` with additive `space:{freeBytes,totalBytes}` from `statvfs`. A scratch entry
  reserves its root; another workspace id with the same root is `WORKSPACE_ROOT_CONFLICT`. An id
  must not end in `.managed-legacy`; that suffix is reserved for the conversion backup. Managed
  open of an unregistered root is `WORKSPACE_UNMANAGED` unless adopted; `adopt:true` on an id that
  still has `scratch.json` writes `state.json` beside it and makes the entry managed. A managed
  scratch id (`scratch-` prefix) with the same root and an idle state is converted once: the state
  directory is renamed to `<stateRoot>/<workspaceId>.managed-legacy` and its `state.json` marker is
  removed, then the scratch entry is written. Other ids stay `WORKSPACE_MANAGED`.
- Scratch (`UNMANAGED`) has no claim: `transfer.put`/`transfer.get` and `exec.start` without a
  claim work against it only while the live registration names the same root as the cached object.
  A claim-less `exec.start` requires `state.json` → `LEASE_UNKNOWN` or a readable `scratch.json`
  naming the cached root; a missing, unreadable or differently rooted entry is
  `WORKSPACE_UNMANAGED`. Transfer additionally accepts a live managed `state.json` naming the same
  root (it takes no claim) and reports `STORE_CORRUPT` for an unreadable managed state. A cached
  workspace object is never proof. `replica.claim`, `store.*` and sync refuse scratch.
  `workspace.list` reports it with `kind:"scratch"` and `state:"UNMANAGED"`.
- Scratch lifetime is a `scratch.lock`: `exec.start` and every `transfer.*` hold it shared for the
  operation's lifetime; remove and the TTL sweep take it exclusive non-blocking. A held lock is
  `WORKSPACE_BUSY` with its holder, so a running job is never expired or removed underneath.
  `lastUsedAt` is refreshed on unmanaged open, exec and transfer. An unmanaged open sweeps other
  entries idle longer than 168 h from `lastUsedAt` (falling back to `createdAt`); `idleMs` on that
  open overrides the age. The sweep and `workspace.remove` use one ownership rule: unregister the
  entry, stage a `created` root with a recorded birth time and a `Same`/`Renumbered` identity to
  `<root>.fleet/trash`, and keep an `adopted` or weak-identity root. A claim-less job whose state
  directory is removed by other means keeps running in the surviving root; its later record write
  is dropped, and a new id may adopt that root.
- `workspace.list` is read-only. A managed entry with a free journal is `RECOVERY`, a held journal
  is `SYNCING`, a human-retained cause is `RETAINED`, and a registered-looking directory that
  cannot be read is `UNREADABLE` with an error rather than a failed list. It takes no claim and
  holds only a momentary shared, non-blocking `flock` probe of each claim lock file. Shared probes
  never conflict with each other; an exclusive claim acquisition that collides with a probe retries
  briefly (bounded), so a probe cannot fail a claim or a recovery lease. A probe during a genuinely
  held claim reports `HELD`/`SYNCING`, and the next call sees the settled state. A name starting
  with `.` or ending in `.managed-legacy` is Fleet-internal and is never a listed workspace.
- An unreadable `scratch.json` is listed as `UNREADABLE` but skipped by the root-conflict checks:
  scratch is unmanaged bookkeeping and cannot prove ownership, so it must not block an unrelated
  open. An unreadable `state.json` still blocks, because ownership cannot be proven without it.
- `workspace.remove` defaults to a dry run and accepts an omitted root: a registered workspace
  supplies its stored root. It refuses `WORKSPACE_ROOT_CONFLICT` when `<root>.fleet`, its
  `replicas`/`trash` children, or `<state>/replicas` is a symlink or not a real directory;
  `ROOT_MISMATCH`, `WORKSPACE_BUSY` with holders, and `RECOVERY_REQUIRED` with journal causes. Replica 0's tree survives for `adopted` and
  scratch, and is deleted for `created` only when its recorded identity still compares
  `Same`/`Renumbered`; otherwise it stays and the result names `unverifiable`, `replaced` or
  `missing`. A derived root is deleted only with loadable state and manifest at the expected
  `<root>.fleet/replicas/<k>`, origin `created`, a recorded birth time and a `Same`/`Renumbered`
  identity — the same proof idle eviction uses; otherwise it is retained with
  `not-owned`/`weak-root-identity` (or `state-missing`/`state-unreadable`/`root-mismatch`), listed
  with its cause, and left as an orphan while the state entry is removed. All doomed paths are
  renamed to `<root>.fleet/trash/`/`replicas/.trash-`/`.remove-<id>@` tombstones under the registry
  lock and deleted outside it. Old `.remove-<workspaceId>@*` tombstones and every
  `.fleet/trash`/`replicas/.trash-*` leftover are collected under the lock whether or not a root is
  deleted, and a failed rename rolls back the earlier moves. The state directory is rechecked
  under the lock immediately before staging; if it is gone, the call reports
  `removed:false, reason:"unknown"` and deletes nothing. An unknown id is a successful
  `removed:false` and, with `dryRun:false`, collects its crashed state tombstone; root trash needs
  a registered root and is not guessed.

## Ownership

```
created root        whole non-excluded area is owned
adopted root        previous manifest + missing paths are owned
foreign disk path   not in M_prev or M_new, not excluded, not an alias
                    created origin  -> sweep without a grant
                    adopted origin  -> OWNERSHIP_REQUIRED -> grant -> sweep
desired path        page type differs from disk -> transition (delete pass), never a grant
```


- `state.json` carries `origin`, `ownership`, `policy` and `rootIdentity`; a legacy state without
  them is `adopted` with no grant and no policy. `rootIdentity` is `{dev, ino, birthNs?}`. Its
  comparison classes are `Same` (dev+ino equal; birth equal or at least one absent), `Renumbered`
  (same ino and equal recorded births, different dev; accepted automatically and the next commit
  records the new dev), `Unverifiable` (retained with `reaccept:true` and a `consentDigest`) and
  `Replaced` (different recorded births; `reaccept:false`). A missing, unreadable or symlinked root
  is `Missing`, also `reaccept:false`. Consent writes `rootIdentity`=current, `origin:"adopted"` and
  `ownership:null`; for a schema-3 journal it first rewrites the journal's root identity, sets its
  `ownershipGrant` to null in the same write, and remaps `pre[].dev` from the old root dev. A
  resumed transaction cannot restore a grant shown for the previous root, and the next commit
  starts from `ownership:null`; it needs a fresh grant only when foreign paths are present.
  `birthNs` is a nanosecond epoch value above JavaScript's safe
  integer range; a tool that reads `state.json` must not round-trip it through a JS number.
- A grant is durable per compiled matcher digest and valid only while the root identity compares
  `Same` or `Renumbered`. It is written with the generation in one state write.
- `adopt=true` consents to M0. The first sync removes M0 minus M_new as owned paths. Anything that
  appears after M0 is foreign.
- Removing an exclusion that would write over an existing path needs a grant on every origin. A
  missing `state.policy` with a changed or absent policy digest is conservative until one commit
  stores the policy.
- The ownership digest is SHA-256 over `action\0type\0path\n`, sorted by path bytes.
- A direct `.fleet-tmp-*` child of a non-excluded directory is Fleet-owned cleanup only when the
  root is recorded as `origin:"created"`: it is never in the ownership digest, needs no grant, and
  the apply removes a file or symlink (a symlink is unlinked as a link, never followed) and an empty
  directory deepest-first. Cleanup never enters an excluded subtree and never changes the generation
  or the manifest; `.fleet-probe-*` is left alone because a live probe may own it. In an `adopted`
  root the name gives no ownership: the path is an ordinary foreign delete, enters the ownership set
  and digest, and needs the grant. The cleanup list is recorded at commit and journaled; a failed
  removal is `sweepSkipped`.
- Every protocol 1.3 transaction classifies and sweeps; there is no plain or lease contract. A sync
  sweeps at plan/commit, at a no-op `sync.begin`, and at `exec.start` only until the invariant was
  first established under that claim; after that the claim is marked `ever_synced` and later execs
  verify/repair only, so a second command keeps the first command's output. Verify/repair and
  capture use the committed manifest filtered by the claim's excludes.
- The scan derives `transitions`: a desired path whose disk type differs. They are applied by the
  same delete pass as managed deletes and ownership entries, are not part of `changes` or the
  foreign digest, and never bump the generation.
- Type-transition refusals happen in the scan before `applying`, and are rechecked in `commit`
  before the applying record. `UNSUPPORTED_METADATA` with `reason:"type-conflict"` covers a
  non-directory or symlink ancestor not in the delete set, a desired non-directory over a real
  directory with retained content, and a type change on a mount point.
- Classification never uses an inode for ownership. Alias detection is a read-only per-pair
  check, independent of the root probe: disk name `N` is an alias of managed sibling `M` when
  `M ≠ N`, `M` is not listed by `readdir` of the parent, and `lstat(parent/M)` has the same
  `(dev, ino)` as `N`; candidates come from a coarse fold. A directory alias is entered under the
  managed spelling so its children match the managed names and is never deleted. A desired-only
  sibling with no exact disk entry becomes an `overwrite` with the disk identity, so an adopted
  replica needs a grant.
- A non-excluded foreign directory is deleted only when no retained content remains below it. A
  parent with excluded, aliased, mounted or still-managed content is reported as retained with
  reason `content` and is not a delete. A non-UTF-8 name or special file outside an excluded
  subtree is `UNSUPPORTED_METADATA` (`non-utf8`/`special-file`); a destination that rewrites names
  without folding is `UNSUPPORTED_METADATA` (`non-preserving`). Neither is silently kept or deleted.
- Names fold with full NFD, full default case folding and NFD again, using only the insensitivities
  the probe reported. The fold is at least as coarse as the common filesystems.
- A pure sweep does not bump the generation. A manifest change does.
- Optional sweep conflicts are reported, not fatal: `changed`, `enotempty`, `eacces`, `mount`,
  `content`. A mount point and a directory with retained content are retained. The sweep never
  enters an excluded directory. A mandatory planned path (an add, update, transition or ownership
  `overwrite`) that is blocked after `applying` keeps the journal and returns `PLAN_MISMATCH` with
  `data:{path,reason,recoverable:true}`; a third party's file is never overwritten, and moving the
  path away makes the next recover succeed. A mandatory planned path never becomes `skipped`; a
  path that must end absent (a managed delete or a foreign sweep delete) whose object no longer
  matches `pre` is skipped as `changed`. Unchanged managed paths stay under drift repair.
- The `applying` record carries `pre`: the object identity of every path named by a change,
  transition or ownership entry, sorted by path bytes, and the cleanup list recorded at commit. A file or symlink is
  `(type, dev, ino, birthNs?, size, mtimeNs)`; a directory is `(type, dev, ino, birthNs?)`;
  `other` never matches. ctime, the link count, the mode and atime are never part of it. Ownership
  paths copy the plan entry; every other path takes one commit-time `lstat`. A path with no `pre`
  entry was absent at commit. Resume never rescans to build it.
- "Disk == `pre`" means type, `dev` and `ino` are equal, a recorded `birthNs` is present and equal
  on the current object (a missing current value fails closed) while an unrecorded one is not
  checked, and for a non-directory `size` and `mtimeNs` are also equal. `pre` is tested before
  desired everywhere a step is decided, so old content is hashed only for a path that does not
  match `pre`.
- Resume decides from `pre`, the desired entry and the plan class, never from the current disk
  type alone:
  - add: absent writes; disk equals desired is done; anything else blocks `appeared`;
  - plain update: absent writes; disk equals `pre` overwrites; disk equals desired is done;
    anything else blocks `replaced`;
  - transition to a file or symlink, or granted file/symlink overwrite: absent writes; disk equals
    `pre` deletes then writes; disk equals desired is done; anything else blocks `replaced`;
  - transition to a directory: absent creates; disk equals `pre` deletes then creates; a directory
    whose check holds is adopted and receives the manifest mode; anything else blocks `replaced`;
  - granted directory/directory overwrite: absent creates; the planned directory whose `pre`
    identity matches and whose directory check holds is kept; anything else blocks `replaced`;
  - directory Fleet creates, including a mode update: absent creates; a directory whose check
    holds is adopted, including one Fleet recreated after a crash; anything else blocks;
  - managed delete and foreign sweep delete: absent is done; disk equals `pre` is deleted (`rmdir`
    for a directory); anything else, including a directory that is not the `pre` object, skips
    `changed`.
  - The directory check requires a real directory on the root's device and every child to be a
    desired path, a delete change, an ownership path, a retained path, excluded by the journal's
    policy, or `.fleet-tmp-*`/`.fleet-probe-*`. It does not require the recorded `pre` identity by
    itself: a granted directory/directory overwrite additionally requires the `pre` identity the
    grant was shown for, and a delete decision removes only an object that matches `pre`.
  - A desired directory Fleet creates or recreates — an add, a mode update, a transition to a
    directory, or an absent directory/directory overwrite — is adopted only when the check holds;
    it receives the manifest mode, is never deleted, and no third-party child is touched. Adoption
    does not require the `pre` identity, so a directory Fleet itself recreated after a crash is not
    blocked. Without a birth time a directory falls back to `(dev, ino)`; inode reuse can then look
    like the recorded directory, but adoption never deletes and no child is touched, and `rmdir`
    removes only an empty directory. A file handle from `name_to_handle_at` would be stronger and
    is not used in this round.
  - A schema-3 journal that carries no `pre` (an earlier unreleased build) writes absent paths,
    finishes paths that already equal the desired entry, blocks planned paths that must hold an
    entry, and skips deletes. It never deletes.
- Resume never resolves a grant, recomputes the foreign digest or raises `OWNERSHIP_REQUIRED`. The
  generation is `base + 1` when `changes` is non-empty and unchanged otherwise; transitions and
  drift never bump it.

Crash windows:

| Crash after | On resume |
|---|---|
| grant checked, before the `applying` record | journal `planned`; commit can be retried or aborted |
| part of the delete pass | journal `applying`; resume deletes only objects matching `pre` and blocks a mandatory path that no longer matches |
| a sweep delete target was replaced by another process | `pre` differs: skipped as `changed` and reported; the third party's object stays |
| an overwrite or transition target was replaced | recoverable `PLAN_MISMATCH`; the journal is kept and the third party's object is untouched |
| directories created, before writes | a planned directory whose check holds is adopted with the manifest mode; a replacement directory, a new birth time or an unexpected child blocks |
| state written, before journal clear | resume repeats the idempotent finish |
| root replaced | `ROOT_MISMATCH`; state and journal are not wiped |
| journal below schema 3 or above | `STATE_TOO_OLD`/`STATE_TOO_NEW`; nothing is resumed, wiped or deleted |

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
- `replica.list` reports a human cause in `recovery` only: a journal from another schema or one
  the agent cannot read, unloadable authoritative state, a stored-root mismatch, a root that is
  `Unverifiable`, `Replaced` or `Missing`, or a root with no journal and no committed state that
  is not absent or Fleet temporary-only (`ROOT_MISMATCH`,
  `data:{root,reason:"unrecorded"}`). A readable current-schema journal is described by `state`;
  `SYNCING` and the self-healing `STALE` are not blocked. An otherwise healthy derived replica
  that the idle sweep would refuse carries `evictionHold:"not-owned"|"weak-root-identity"`; replica
  0 never carries it. `fleet recover` reports `READY` when replica 0 is clean and no human-blocked
  replica exists.

Derived healing under a fresh claim:

| Found | Action |
|---|---|
| journal from another schema, unreadable, not JSON or without `matcherDigest` | retained: `STATE_TOO_OLD`, `STATE_TOO_NEW` or `STORE_CORRUPT`; never wiped |
| no committed `state.json`/`manifest.json`, and no journal, root absent or only `.fleet-tmp-*`/`.fleet-probe-*` | wipe the tree and start empty |
| no committed `state.json`/`manifest.json`, and no journal, root holds anything else | retained: `ROOT_MISMATCH` `reason:"unrecorded"`; never wiped |
| current-schema journal before `applying` | discard the journal, keep the committed generation; nothing was applied |
| journal `applying` | resume forward; a blocked removal, root mismatch, missing blob or unloadable journal retains it |
| committed state, no journal | use the replica as-is |
| `state.json`/`manifest.json` exists but does not load | retained: `STORE_CORRUPT`; never wiped |
| `state.json` loads but records another root path | retained: `ROOT_MISMATCH`; never wiped |
| root identity `Unverifiable` | retained: `ROOT_MISMATCH` with `reaccept:true` and `consentDigest`; consent rewrites the schema-3 journal root, clears `ownershipGrant` and remaps `pre[].dev`, then the state |
| root identity `Renumbered` | accepted; a journal's `pre[].dev` is remapped and the next commit records the new dev |
| root identity `Replaced`, or root missing/unreadable/symlinked | retained: `ROOT_MISMATCH` with `reaccept:false`; never resumed, accepted or wiped |
| first materialization (no `state.json`) with an `applying` journal whose `rootIdentity` compares `Unverifiable`/`Replaced` (or is missing) | retained: `ROOT_MISMATCH` with `reaccept:false`; move the root and state directory aside deliberately |
| corrupt/stale stat cache | keep committed state and untracked files; rebuild by verification |

Workspace administration:

| Found | `workspace.list` | `workspace.remove` |
|---|---|---|
| managed `state.json`, no human cause | `READY` | plan/delete as origin allows |
| free journal | `RECOVERY` | refused `RECOVERY_REQUIRED` with the journal cause |
| held claim (with or without a journal) | `SYNCING` | refused `WORKSPACE_BUSY` with holders |
| root/state/channel cause from the table above | `RETAINED` with `retained` | removable; an unproven root survives and is reported |
| `scratch.json` | `UNMANAGED`, kind `scratch` | deletes the state entry; deletes a `created`, identity-proven root, keeps an `adopted`/weak-identity root; a held `scratch.lock` is `WORKSPACE_BUSY` |
| unreadable `scratch.json` | `UNREADABLE` + `error` | refused `STORE_CORRUPT` for that id; skipped by root-conflict checks |
| state directory without readable state | `UNREADABLE` + `error` | refused `STORE_CORRUPT` until a human inspects it |
| `*.managed-legacy` conversion backup | absent (Fleet-internal) | `removed:false, reason:"unknown"`; backup untouched |
| created replica 0 with weak/missing identity | `RETAINED`/`READY` | root kept with `rootIdentity:"unverifiable"|"replaced"|"missing"` |
| derived root with missing/unreadable state or weak identity | replica retained | root kept as an orphan, listed in `retained` with `state-missing`/`state-unreadable`/`root-mismatch`/`not-owned`/`weak-root-identity`; state entry removed |
| no state directory | absent | `removed:false`, `reason:"unknown"`; crashed `.remove-*` tombstone collected |

A derived root and an idle eviction use one deletion proof: loadable `state.json` and
`manifest.json`, `origin:created`, a recorded birth time, and a real root matching that identity
(`Same`/`Renumbered`). Removal never deletes on a weaker identity.

The idle sweep is not a heal: it skips every replica with a journal, unloadable state or a
root-identity mismatch, and never discards a pre-`applying` journal. Only a fresh claim's healing
step discards that journal. The sweep deletes an idle derived replica only when `retained()` is
empty and the committed `state.json`/`manifest.json` load, `origin` is `created`, a birth time was
recorded, and the root is a real directory matching that identity; otherwise the root stays and the
list reports `evictionHold`. A root is never deleted on a weak identity.

`replica.evict` is the explicit counterpart and reuses the sweep's checks without the age filter:
`replicaId:0` is `INVALID_REQUEST`, an absent slot is `REPLICA_UNKNOWN`, a stored-root mismatch is
`ROOT_MISMATCH`, a held claim is `WORKSPACE_BUSY`, retained state is `RECOVERY_REQUIRED`, and a
free replica is staged like the sweep only when `retained()` is empty and the idle-eviction proof
holds. A free replica that is not owned or has a weak identity reports
`evicted:false, reason:"not-owned"|"weak-root-identity"`; a root-only slot reports `root-only`; a
slot a concurrent sweep staged reports `unknown`. A dry run performs the same checks but creates no
lock file, stages nothing and deletes nothing. The apply takes the claim lock non-blocking, stages
the root and its state directory under the registry lock, and measures `deletedBytes` from the
staged trash outside it.

Adopting over a state directory that has `journal.json` but no `state.json` is `STORE_CORRUPT`
with `data:{statePath,journalPath}`; the journal and root are untouched. Move the journal aside
deliberately before adopting.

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
- Protocol 1.3 has one claim contract. `replica.claim` requires the compiled `matcherDigest` and
  the raw `excludes`; the claim is bound to both and stores the policy. A claim sweeps at
  plan/commit, at a no-op `sync.begin`, and at `exec.start` when no invariant was established under
  the claim yet (`ever_synced` is false). If an invariant was established and a command then clears
  `synced`, a later exec verifies/repairs without sweeping; `ever_synced` is never cleared by an
  exec or abort. There is no `contract` parameter and no fallback claim. `leaseId`, `preserve`,
  `deleteManaged`, `policy.preserve`, `policy.deleteManaged` and `contract` are `INVALID_REQUEST`
  on `replica.claim`, `sync.begin`, `exec.start` and `sync.previewBegin`; `sync.recover` and
  `sync.abort` keep `leaseId` as the recovery-lock handle only. The `policy` object has exactly one
  key, `excludes`; every other key, known or unknown, is `INVALID_REQUEST` on those four methods.
- `workspace.lease` is not a sync credential. It is the admin/recovery lock used by `sync.recover`
  and `sync.abort` on an orphan journal, requires `recovery:true` and its `txnId`, and claims
  replica 0 on `lease.lock`.
- A workspace object is valid only while its registration exists. `replica.claim`, the policy
  write, `workspace.lease`, derived creation and claim metadata recheck under the registry lock
  that `state.json` exists and records this root; otherwise they refuse `WORKSPACE_UNMANAGED` and
  never recreate the state directory. Advisory `lastUsedAt` writes skip silently.
- The claim lock is never waited on beyond the bounded retry for a shared probe; an exclusive
  holder fails immediately.
- Candidate enumeration captures state `(dev, ino)` (required), optional root `(dev, ino)`
  (absent when the root is missing), and optional content `(generation, state.json manifestDigest)`
  (absent when an existing `state.json` cannot be read or parsed; a derived replica without one
  carries `(0, empty digest)`).
- Under the registry lock, before taking the claim lock, the claim checks state and root identity
  and compares content when present. A state or root identity mismatch is skipped; content that
  changed on the same state inode is `Changed`. After taking the claim lock it rechecks only state
  and root `(dev, ino)`.
- A swept or recreated replica is therefore skipped, never claimed empty. A slot that still exists
  remains a candidate when it fails to load, but a load failure does not by itself make it damage:
  a derived replica that fails to load and has a journal, unloadable authoritative state, a stored
  root that differs from the replica root or an `Unverifiable`, `Replaced` or `Missing` root is
  retained (see the healing table) and selection moves past it. A readable replica with a current-schema journal is not
  skipped here; its claim heals it. A never-committed materialization (no journal, no state) is
  wiped and claimed only when its root is absent or holds only `.fleet-tmp-*`/`.fleet-probe-*`;
  any other root is retained `ROOT_MISMATCH` `reason:"unrecorded"`. A derived slot exists when its
  state directory or its root path exists, so a root-only slot is listed and counts against
  `maxReplicas`. A root-only slot is never a creation target, even when its root is empty or
  temp-only: it keeps bare exhaustion and the human removes the empty directory. A full pool or
  `prefer` for a protected root-only slot reports `RECOVERY_REQUIRED` with
  `{replicaId,cause,statePath,rootPath}`.
  When selection reaches an unloadable replica 0, the claim returns `STORE_CORRUPT` and does not
  continue to the next candidate. `Changed` makes the claim re-enumerate the candidates once and
  retry.
- A contended replica is skipped, never waited for.
- Selection: `prefer` → `lastOwner` affinity → manifest digest → most recently used → create (only
  when `createDerived` is true, the default) → `REPLICA_POOL_EXHAUSTED`. Before selection one
  best-effort idle sweep runs; it never waits, skips replica 0 and held replicas, and refreshes
  `lastUsedAt` at release. The sweep also skips a replica retained by the healing table: a journal,
  unloadable authoritative state or a root identity that is `Unverifiable`, `Replaced` or
  `Missing` is never renamed to trash or deleted; `Renumbered` is accepted. Eviction additionally requires loadable state and manifest,
  `origin:created`, a recorded birth time and a real root matching that identity (`Same` or
  `Renumbered`); otherwise the replica is held
  (`evictionHold:"not-owned"|"weak-root-identity"`) and a root is never deleted on a weak identity.
  `createDerived:false` never creates an empty derived fallback.
- Replica 0 is removed from the candidate list while STALE. An explicit `prefer:0`, a pool limited
  to replica 0, or no usable alternative after selection/creation/eviction returns
  `RECOVERY_REQUIRED` with `data:{replicaId:0}`. `workspace.lease` requires `recovery:true` and a
  `txnId`, claims replica 0 only as the admin/recovery lock, returns `WORKSPACE_BUSY` while held,
  and is refused when there is no journal.
- Replica 0 uses `lease.lock`, so the recovery lock and `replica.claim` contend on the same
  primitive. The recovery lock maps to replica 0.
- A claim covers sync and exec. Release is refused while the claim owns a transaction or a running
  job; connection death releases it through the kernel.

## Lock order

Locks are acquired in the order below when an operation needs more than one. The claim lock is
never waited on:

```
store.lock → .registry.lock → claim lock
                             → scratch.lock
```

- `store.lock` is the store's shared/exclusive lock (§6.3.1). A transaction takes it `LOCK_SH` before
  it can reach the registry or a claim; GC takes `LOCK_EX | LOCK_NB` and yields.
- `.registry.lock` is the node-wide workspace registry lock. Every state, policy, pool-metadata and
  staging write holds it. It may be taken while a claim lock is held (release metadata and growth
  do exactly that); no path waits for a claim while holding it, and an exclusive claim acquisition
  never waits for a registry holder.
- A replica's claim lock (`lease.lock` for replica 0, `claim.lock` for a derived replica) and a
  scratch entry's `scratch.lock` never wait for a holder. Claim acquisition is `LOCK_EX | LOCK_NB`:
  a contended replica is skipped, never waited for. The bounded retry exists only to let a
  momentary shared list probe pass; an exclusive holder fails immediately. A managed transfer or
  artifact read holds that same claim file `LOCK_SH | LOCK_NB` for its lifetime: an exclusive claim
  refuses it with `WORKSPACE_BUSY` and `data:{replicaId}`, and its shared lock makes a claim skip
  the replica. Advisory release metadata (`pool.json`/`meta.json`) is refreshed while the claim is
  still held and takes the registry lock after it; a shared scratch holder likewise refreshes
  `lastUsedAt` under the registry lock. Neither lock is a strict leaf: the registry lock may be
  held while a claim or scratch lock is held. That cannot deadlock because no registry holder
  waits for either lock and an exclusive claim acquisition never waits for a registry holder. The
  scratch lock is shared for a job/transfer lifetime and exclusive non-blocking for remove and
  TTL.
- An operation that stages paths (removal, eviction) takes the registry lock, renames the doomed
  paths, releases the registry lock, and only then deletes them. Size measurement of staged trees
  also happens outside the registry lock.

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

- `BEGIN` records schema 3, the root identity, `baseGeneration`, the owning claim, replica, compiled
  matcher and policy **before** any file is touched. A journal below schema 3 or without
  `matcherDigest` is `STATE_TOO_OLD`; a newer schema is `STATE_TOO_NEW`. Neither is resumed, wiped
  or deleted. An `applying` journal without `rootIdentity` is `STORE_CORRUPT`. A transaction on one
  replica never blocks a transaction on another.
- Modes: `noop` returns without a journal when the store has every referenced blob, verification
  is clean and the ownership set is empty; otherwise the transaction path plans the sweep.
  `verifyOnly` may take the same noop path without a complete store when the current tree is the
  desired policy-filtered content. `known` seeds entries from the store and skips `sync.entries`;
  `entries` streams as before. Streamed and seeded entries are held to the same matcher.
- `sync.plan.needed` includes every desired file blob missing from the store, even for an unchanged
  path, so a legacy/adopted tree completes the store without a content change. The controller
  uploads `needed` even when `changes` is empty.
- `commit` requires the owning claim and the exact `planDigest`; a mismatch is `PLAN_MISMATCH` and
  leaves the transaction open for inspection. The plan digest covers the changes and the ownership
  set. The agent recomputes the ownership set and transitions before `applying`, rechecks every
  planned overwrite identity, and validates a grant (a durable one for the same matcher, or the
  request's digest); a missing or stale grant is `OWNERSHIP_REQUIRED` and leaves the transaction
  `planned`. The root identity is checked. A commit with changes verifies the whole desired tree
  before publishing (stat for unchanged paths with a trusted cache; content hash without one) and
  repairs drift. An empty-change commit adopts a metadata-only desired manifest at the same
  generation after verification, refreshes the stat cache, applies transitions and the planned
  sweep, and does not rewrite matching files. A verification failure clears the planned journal;
  a blocked mandatory removal keeps it.
- The apply order is one delete set (managed deletes, transitions and ownership entries, deepest
  first), then directories parents-first, then files and symlinks. A file that becomes a directory,
  a directory that becomes a file, and a file/symlink swap therefore all complete without a lost
  journal. A delete whose ancestor became a non-directory or a symlink is already done and is never
  followed.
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

## Recovery lock

```
FREE ──workspace.lease+recovery+txnId──▶ HELD(replica 0) ──release/connection lost──▶ FREE
```

- `leaseId` and `claimId` are the same value; `operationId` is correlation metadata.
- `ttlMs`/`expiresAt` are advisory. The kernel lock and connection own the lock.
- The request must carry `recovery:true` and the orphan journal's `txnId`; otherwise
  `INVALID_REQUEST`. A second acquisition reports `WORKSPACE_BUSY` and the holder.
- The lock authorizes only `sync.recover`/`sync.abort` for that journal. It is not a sync path:
  `sync.begin` and `exec.start` refuse `leaseId`, and `workspace.lease` without `recovery:true` is
  `INVALID_REQUEST`.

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
- The supervisor admits a managed queued job only while `starting + active` for its
  `(host.ssh:port, workspace)` key is below `maxReplicas ?? 4`; scratch jobs are exempt. A blocked
  key does not block another key, and the process-wide `MAX_ACTIVE_JOBS` stays the upper bound.
  The agent's `REPLICA_POOL_EXHAUSTED` remains the authoritative fallback. A queued job records
  `waiting:{reason:"replica-capacity"|"pool-exhausted", since, holders?}`; the exhaustion retry
  window runs from the first start attempt, and an admission wait is bounded by `pinExpiresAt − 1h`
  (or the retry window without a pin), after which the job fails clearly and releases its pin.
- A job record is written before the process is spawned (`STARTING`); a crash after spawn but
  before `RUNNING` yields `UNKNOWN`, which is honest. If the workspace entry is removed while the
  job runs, the record write is dropped rather than recreating the state directory; the job
  continues in the surviving root.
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
