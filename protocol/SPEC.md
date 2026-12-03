# tug.agent.v1 — normative specification

Status: draft for implementation. This document is the contract; code that disagrees is wrong.

The key words MUST, MUST NOT, SHOULD, MAY are used as in RFC 2119.

## 1. Purpose and scope

A controller (the `tug` CLI or the OpenCode plugin) uses resources of another machine: a
workspace copy, commands, artifacts. The agent is a **process**, not a service: it is spawned per
connection over a transport adapter (§2) and exits when the connection closes.

### 1.1 In scope

- session handshake, identity, capabilities, limits;
- workspaces with node-owned locks, generations and crash recovery;
- transactional one-way synchronization (canonical → replica);
- non-interactive command execution with bounded streaming, cancellation and inspection;
- artifact transfer with integrity;
- structured diagnostics.

### 1.2 Out of scope for v1

Screen, input, browser, devices, PTY, watch mode, multi-node scheduling, network listeners in the
agent (a node-side transport adapter may listen; §2), dynamically loaded modules, Windows. The
wire protocol reserves no message numbers for them; new capabilities are negotiated, not assumed.

## 2. Transport

A connection is exactly one agent session, carried by one of two v1 adapters. The agent and the
wire format are transport-neutral: an adapter delivers the same authenticated, encrypted, ordered
byte stream and nothing else. SSH stdio is the default; iroh is opt-in.

SSH stdio:

```
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes host /absolute/path/tug-agent stdio
```

iroh:

```
tug-iroh connect --node <64 lowercase hex> --key <path> [--relay n0|disabled|<url>]
                   [--addr <ip:port>]... [--connect-timeout-ms 10000]
```

- One QUIC connection carries exactly one agent session: one bidirectional stream for agent
  stdin/stdout and one connector→helper unidirectional stream for agent stderr. The ALPN is
  `tug/agent-stdio/1`; no other ALPN or extra stream is accepted.
- The node-side `tug-connector` authenticates the controller endpoint against an allowlist, fixes
  the agent argv and environment, and spawns exactly `tug-agent stdio`. The agent gains no
  listener and never sees transport metadata.
- A failed connection MUST be a clear transport error and MUST NOT fall back to SSH or another host.

Both adapters:

- No PTY. Protocol bytes on stdin/stdout only; logs go to stderr.
- The remote command is a **fixed string**; no user-controlled argument is interpolated into it.
- One connection carries exactly one agent session; the protocol multiplexes any number of requests
  and logical streams over it.
- Connection setup, operation and idle timeouts are distinct.

## 3. Framing

Every frame:

```
u32 length (big endian)   number of bytes after this field: kind + payload
u8  kind                  1 = CONTROL, 2 = DATA
payload
```

- CONTROL payload is UTF-8 JSON (one JSON-RPC 2.0 object). Maximum 1 MiB.
- DATA payload is `u32 streamId (BE) | u64 seq (BE) | bytes`, maximum 1 MiB per frame.
- A frame with an unknown kind, a length above the negotiated maximum, or malformed JSON is a
  protocol violation: the agent responds with `INVALID_FRAME` and closes.
- `seq` starts at 0 per stream and increases by one per DATA frame; a gap is a protocol violation.

## 4. Control messages

JSON-RPC 2.0, no batches, no notifications except `session.shutdown` and stream credit messages.
Identifiers are strings.

| Method | Direction | Purpose |
|---|---|---|
| `session.initialize` | C→A | handshake |
| `session.shutdown` | C→A | graceful close |
| `workspace.open` | C→A | register or read a replica root (`readOnly` never provisions) |
| `workspace.status` | C→A | generation, lock, recovery state |
| `workspace.lease` | C→A | acquire the admin/recovery lock for one orphan journal |
| `workspace.release` | C→A | release a claim or recovery lock |
| `workspace.list` | C→A | list managed and scratch workspace state read-only |
| `workspace.remove` | C→A | plan or remove a workspace and its derived replicas |
| `replica.claim` | C→A | claim one replica of the workspace pool |
| `replica.release` | C→A | release a replica claim (idempotent) |
| `replica.list` | C→A | read-only replica pool and store statistics |
| `replica.evict` | C→A | plan or evict one derived replica |
| `store.pin` | C→A | protect a published manifest from GC |
| `store.unpin` | C→A | release a manifest pin (`workspaceId`, `pinId`) |
| `store.gc` | C→A | collect unreferenced blobs and manifests |
| `sync.begin` | C→A | open a transaction |
| `sync.entries` | C→A | stream the desired manifest |
| `sync.plan` | C→A | compute the diff; returns the digest and counts |
| `sync.planPage` | C→A | page through changes or needed digests |
| `sync.previewBegin` | C→A | start an in-memory, read-only plan |
| `sync.previewEntries` | C→A | add entries to a preview |
| `sync.previewPlan` | C→A | compute a preview diff without a journal |
| `sync.previewPage` | C→A | page preview changes or needed digests |
| `sync.previewEnd` | C→A | discard a preview |
| `blob.put` | C→A | upload one blob, then DATA frames |
| `sync.commit` | C→A | apply the plan under the owning claim per §7.6 |
| `sync.abort` | C→A | abandon a transaction before apply; requires its claim |
| `sync.recover` | C→A | complete an interrupted apply; requires its claim or a recovery lease |
| `sync.inspect` | C→A | transaction/liveness state after a crash; accepts `root` without opening |
| `exec.start` | C→A | start a command |
| `exec.status` | C→A | inspect a job |
| `exec.cancel` | C→A | request cancellation |
| `exec.list` | C→A | jobs of this agent instance |
| `artifact.open` | C→A | stream one file out |
| `stream.credit` | C→A | grant N bytes of output credit |
| `transfer.put` | C→A | upload one file below a workspace root |
| `transfer.get` | C→A | stream one file below a workspace root |
| `policy.compile` | C→A | compile excludes into the versioned matcher AST |
| `policy.classify` | C→A | classify paths with a compiled matcher (differential oracle) |
| `doctor` | C→A | environment facts and limits |

A response carries exactly one of `result` or `error`.

## 5. Handshake

The first control message MUST be `session.initialize`:

```json
{"jsonrpc":"2.0","id":"1","method":"session.initialize","params":{
  "protocol":{"major":1,"minor":3},
  "client":{"name":"tug","version":"0.16.3","instance":"8d1f…"},
  "capabilities":["workspace.sync@1","workspace.replicas@1","workspace.policy@1",
                  "exec@1","artifact@1"]
}}
```

The result:

```json
{"protocol":{"major":1,"minor":3},
 "agent":{"version":"0.16.3","build":"2026-12-01","installationId":"…","os":"linux","arch":"x86_64"},
 "capabilities":{"workspace.sync":1,"workspace.probe":1,"workspace.preview":1,
                 "workspace.replicas":1,"workspace.policy":1,"workspace.invariant@1":1,
                 "exec":1,"artifact":1,"transfer":1},
 "limits":{"maxFrame":16777216,"maxChunk":1048576,"maxControl":1048576,"maxStreams":32,
           "maxManifestEntries":500000,"defaultLeaseMs":300000,
           "defaultMaxReplicas":4,"maxReplicasCap":16,"defaultReplicaIdleHours":168}}
```

Rules:

- Protocol 1.3 is a clean break. A major mismatch, or any controller minor other than 3, is
  `UNSUPPORTED_PROTOCOL`; the agent closes after the error response, before any workspace
  operation. A 1.2 or older controller is refused: there is no fallback, no reconnect, no legacy
  matcher and no `claim`/`invariant`/`lease` contract switch. A 1.4 or newer controller is refused
  the same way; minor 3 is pinned exactly on both sides so neither side guesses.
- The controller requires `workspace.replicas@1`, `workspace.policy@1` and
  `workspace.invariant@1` at handshake. A 1.3 agent provides all three; a pre-1.3 agent refuses the
  required list, and the controller reports `UNSUPPORTED_PROTOCOL` after exactly one connection.
- Controller and agent are upgraded together. A rolling upgrade is not supported; a mismatch fails
  clearly instead of staging a journal under two contracts.
- `installationId` is stable per agent installation (a file in the state directory). It identifies
  the node, not the connection.
- The agent MUST refuse every other method before a successful handshake with `NOT_INITIALIZED`.
- The agent reports its own limits; the effective limit is the minimum of both sides.

## 6. Workspaces

### 6.1 Registration

`workspace.open {workspaceId, root, adopt?, readOnly?, unmanaged?, expectedRoot?, expectedManifestDigest?, expectedState?}`

- `workspaceId` matches `^[a-z0-9][a-z0-9._-]*$` and MUST NOT end in `.managed-legacy`; that
  suffix is reserved for the scratch conversion backup.
- `root` MUST pass the root guard: not `/`, not a system directory, not the user's home, at least
  two segments. It is canonicalized before use.
- The agent owns `<stateRoot>/<workspaceId>/` (default `~/.local/state/tug-agent/workspaces`), containing
  replica 0's manifest/generation/journal, the shared blob and manifest store, pins, the pool policy
  and job records. Derived replica state is below `<stateRoot>/<workspaceId>/replicas/<id>/`. The
  state directory MUST be `0700`.
- `workspace.open` on an unknown root creates it `0700`. On a root that exists but is not managed,
  it refuses with `WORKSPACE_UNMANAGED` unless `adopt: true` is passed. `readOnly: true` loads a
  snapshot and never creates a root, state directory or manifest; an absent workspace is returned
  with generation 0.
- `unmanaged: true` registers a scratch root: it validates the id and root guard, creates the root
  `0700` if absent, and writes `<stateRoot>/<workspaceId>/scratch.json` as
  `{root, createdAt, installationId?, origin:"created"|"adopted", rootIdentity?, lastUsedAt}`. It
  creates **no** `state.json`, manifest, claim or journal. `origin` is `created` only when this open
  created the root; an existing or legacy entry is `adopted`. A legacy `scratch.json` without the
  additive fields loads as adopted with no identity and no `lastUsedAt`. The result is the normal
  open shape with `generation:0`, the empty manifest digest, `recovery:false`, `absent:false`,
  `state:"UNMANAGED"` and the additive `space:{freeBytes,totalBytes}` from `statvfs` on the root.
  `unmanaged` and `readOnly` are mutually exclusive; `idleMs` is accepted only with
  `unmanaged:true`. The scratch entry reserves its root: a managed or scratch open of the same root
  under another id is `WORKSPACE_ROOT_CONFLICT`. `transfer.put`, `transfer.get` and a claim-less
  `exec.start` work against it; `replica.claim`, `store.*` and `sync.*` refuse it as unmanaged.
  A managed `workspace.open` with `adopt:true` for an id that still has `scratch.json` writes
  `state.json` beside it; the entry becomes managed and the scratch file is left in place.
- Every `unmanaged` open refreshes its entry's `lastUsedAt` and opportunistically sweeps other
  scratch entries idle longer than 168 h, measured from `lastUsedAt` and falling back to
  `createdAt`; `idleMs` on that open overrides the age for the sweep. A running job or transfer is
  never expired: `exec.start` and each `transfer.*` hold a shared `scratch.lock` for its lifetime,
  and remove/TTL take the exclusive lock non-blocking. A held lock is `WORKSPACE_BUSY` with the lock
  holder. The sweep unregisters an expired entry and deletes its root only with `origin:"created"`,
  a recorded birth time and a `Same`/`Renumbered` identity, staging the root to
  `<root>.tug/trash`; an `adopted` or weak-identity root is kept and only unregistered. The same
  ownership rule governs explicit `workspace.remove`.
- A scratch id (`scratch-` prefix) may have been created as managed state by an older
  controller/agent. `unmanaged: true` may convert it once when the recorded root matches and the
  state has no journal and no held claim (including derived replicas): the state directory is renamed to
  `<stateRoot>/<workspaceId>.managed-legacy` and its `state.json` marker is removed so it is no
  longer a workspace registration. Any other managed id, a different root, or a busy scratch state
  is `WORKSPACE_MANAGED`/`WORKSPACE_BUSY`; management is never silently stripped for a non-scratch
  id.
- A process-wide registry lock serializes root reservation and state creation. One real root MUST
  NOT be bound to two workspace ids or overlap a nested root, including a `scratch.json` entry; a
  conflict is `WORKSPACE_ROOT_CONFLICT`. Corrupt existing state files fail the reservation instead
  of being skipped.
- `expectedRoot`, `expectedManifestDigest` and `expectedState` are checked under that lock before a
  missing state directory is created. A mismatch is `PLAN_STALE`. An approval describes the
  **base**; `ABSENT → READY` is the approved transition, not a stale base. An unmanaged adopt cannot
  be approved by a manifest token.

### 6.2 Generation

Each replica has its own `generation` (monotonic integer, starts at 0) and `manifestDigest` (SHA-256
over the canonical manifest encoding, §7.2). Both are written together after a clean commit. The
workspace has no generation of its own; `workspace.open`/`workspace.status` report replica 0 for
compatibility. A replica that was mid-transaction is:
- `RECOVERY`/`STALE` only when its journal exists and its claim is free;
- `SYNCING` while it is claimed and a journal exists;
- `READY` when it is claimed with no journal.

`sync.inspect` and `workspace.status` therefore report `recovery:true` only for a journal whose claim
is free. A held journal is a live transaction, never an invitation to run `tug recover`.

### 6.3 Replica pool and claims

A workspace owns a pool of independent replicas. Each replica has its own root, manifest, generation,
journal and exclusive claim:

- **Replica 0** is the configured/adopted root and keeps its state files
  `<stateRoot>/<workspaceId>/{state.json,manifest.json,journal.json,lease.lock,stat.json}`.
  It is never evicted. Its claim lock is `lease.lock`, so a replica claim and the recovery lock
  contend on the same primitive.
- **Derived replicas** are `<root>.tug/replicas/<id>` with state below
  `<stateRoot>/<workspaceId>/replicas/<id>/` (`state.json`, `manifest.json`, `journal.json`,
  `claim.lock`, `claim.json`, `stat.json`, `meta.json`). `<root>.tug` MUST NOT be a symlink, and a
  derived root MUST NOT overlap another workspace's root or its own workspace root.
- Replica ids are integers `0..maxReplicas-1`. A derived slot exists when its state directory or
  its root path exists, so a slot whose state directory was removed is still listed and counts
  against `maxReplicas`. Creation uses the lowest id for which neither the state directory nor
  the root path exists; a root-only slot is never a creation target, even when its root is empty or
  holds only `.tug-tmp-*`/`.tug-probe-*`. A full pool or an explicit `prefer` for a protected
  root-only slot reports `RECOVERY_REQUIRED` with `{replicaId,cause,statePath,rootPath}`; an empty
  or temp-only root-only slot has no protected content and keeps bare `REPLICA_POOL_EXHAUSTED`,
  and the human removes the empty directory. `maxReplicas` defaults to 4, is capped at 16, and is
  persisted in `<state>/<ws>/pool.json` together with `replicaIdleHours` (default 168).
  `replicaIdleHours` is the default eviction age; `idleMs` may override it per claim.
- New derived replicas start empty and are materialized from the store (§7.6). They contain managed
  files only; excluded canonical paths are not copied.

`replica.claim {workspaceId, operationId, owner?, prefer?, desiredManifestDigest?, maxReplicas?,
idleMs?, verify?, createDerived?, matcherDigest, excludes}` → `{claimId, replicaId, root,
generation, manifestDigest, created, verified, matcherDigest}`. `createDerived` defaults to `true`.

Protocol 1.3 has one claim contract. `matcherDigest` and the raw `excludes` behind it are required;
the agent compiles them, refuses a different digest as `POLICY_MISMATCH`, and stores the policy with
the claim. The stored policy is what an `exec.start` sweep uses, because a digest alone cannot
reconstruct the excluded subtrees. `sync.begin` must repeat the same `matcherDigest` and excludes
and refuses `preserve` or `deleteManaged` (`INVALID_REQUEST`). There is no `contract` parameter and
no `callback`/fallback claim. The removed fields `leaseId`, `preserve`, `deleteManaged`,
`policy.preserve`, `policy.deleteManaged` and `contract` are `INVALID_REQUEST` on `replica.claim`,
`sync.begin`, `exec.start` and `sync.previewBegin`; only `sync.recover`/`sync.abort` still accept
`leaseId` as the recovery-lock handle. The typed `policy` object has exactly one key, `excludes`;
any other key, including an unknown name, is `INVALID_REQUEST` on those four methods, never
silently ignored.

Every claim classifies and sweeps at plan/commit, at a no-op `sync.begin`, and at `exec.start` only
while no invariant has yet been established under that claim. Once a commit, no-op or exec-start
establish has succeeded under the claim, a later `exec.start` verifies and repairs but never
sweeps, so a second command cannot delete the first command's output; verify and repair never touch
an excluded path.

Selection order:

1. `prefer` if free and usable;
2. a free replica whose `lastOwner == owner` (session affinity);
3. a free replica whose manifest digest equals `desiredManifestDigest`;
4. the most recently used free replica;
5. create a new replica below `maxReplicas` (skipped when `createDerived:false`);
6. `REPLICA_POOL_EXHAUSTED` with `data:{holders:[{replicaId,owner,operationId,since}],maxReplicas}`.

Before selection, the claim runs one best-effort bounded idle sweep: derived replicas only, claim
lock non-blocking, `lastUsedAt` re-read under that lock, no waiting; a sweep failure does not fail
the claim.

`createDerived:false` restricts selection to replicas that already exist. A never-synced managed
workspace still has replica 0, so an execution may use its adopted/empty root; a derived replica is
never created as an empty fallback. When every existing replica is held the error is
`REPLICA_POOL_EXHAUSTED` with holders, not `REPLICA_REQUIRED`.

- The claim is `flock(LOCK_EX | LOCK_NB)` on the replica's claim file, bound to the connection. A
  contended replica is skipped; the agent never waits for another agent's sync or run.
- The same claim file has a shared mode. A managed `transfer.put` on replica 0, and a
  `transfer.get` or `artifact.open` on a resolved replica, takes `flock(LOCK_SH | LOCK_NB)` for the
  operation's lifetime (an upload holds it until `stream.end` or failure; a read until its producer
  has spooled the file). While an exclusive claim is held the operation is `WORKSPACE_BUSY` with
  `data:{replicaId}`; while a transfer or artifact read holds the shared lock, a claim cannot take
  that replica and selection moves on. The `workspace.remove` guard probes the same file
  exclusively, so a shared transfer or artifact holder also makes removal `WORKSPACE_BUSY`. A
  scratch transfer keeps the shared `scratch.lock` instead.
- A claim covers sync and execution together. `replica.release {claimId}` is idempotent
  (`{released:false}` when unknown). Connection close and `session.shutdown` release every claim.
  Release is refused as `WORKSPACE_BUSY` while that claim owns a transaction or a running job.
- `lastOwner`, `lastUsedAt`, `operationId` and `claim.json` are advisory; the kernel lock is the
  authority. A leftover metadata file is never treated as ownership.
- Replica 0 with a stale journal is skipped by pool selection; derived replicas remain usable and
  are selected or created normally. An explicit `prefer:0` is never silently substituted: while
  replica 0 is stale it returns `RECOVERY_REQUIRED` with `data:{replicaId:0}`. A pool that can only
  resolve to replica 0 (for example `maxReplicas:1`) and a selection that leaves no usable replica
  after creation and eviction return the same error rather than `REPLICA_POOL_EXHAUSTED`. A held
  replica-0 journal is a live sync. `workspace.lease` requires `recovery:true` and a `txnId`, claims
  replica 0 only as the admin/recovery lock, returns `WORKSPACE_BUSY` while held, and is refused
  when there is no journal (§6.3.2). `tug recover` remains the resolution for replica 0. Derived replicas heal on claim: a current-schema journal before
  `applying` is discarded (nothing was applied), an `applying` journal resumes forward, and a
  never-committed materialization is wiped only when its root is absent or Tug temporary-only; a
  root with any other content is retained. A journal from another schema or one this agent cannot
  read, `state.json`/`manifest.json` that does not load, a state that records another root path,
  and a root identity that is `Unverifiable` (consent offered), `Replaced` or `Missing` are
  retained (§7.7); they are never wiped, claimed or evicted, and a claim that cannot heal the
  replica moves to the next candidate.
- `verify:true` runs the drift verification of §7.7 during the claim and returns `verified:true` on
  success. `exec.start` and the no-op `sync.begin` path verify at the point of use, so a sync that
  follows a claim does not pay twice.

`replica.list {workspaceId, root?}` → `{replicas:[{replicaId, root, state, generation,
manifestDigest, owner?, lastOwner?, lastUsedAt, journalPhase?, recovery?:{code,message?},
evictionHold?: "weak-root-identity"|"not-owned", entries, growth:{runs, medianStoreBytes,
maxStoreBytes, lastDesiredBytes}, capacity:{storeFreeBytes, rootFreeBytes, estimatedRuns?}}],
store:{blobs, bytes, manifests}, maxReplicas, idleMs}`. `state` is `FREE | HELD | SYNCING | STALE` (`HELD` = claim held,
no journal; `SYNCING` = claim held + journal; `STALE` = free + journal). `recovery` is present only
when a human must resolve the cause: a journal from another schema or one this agent cannot read,
`state.json`/`manifest.json` that does not load, a stored root that differs from the replica root,
a root identity that is `Unverifiable` (with `reaccept:true`/`consentDigest`), `Replaced` or
`Missing`, or a root with no journal and no committed state that is not Tug temporary-only. The
root cause is reported ahead of a journal's generic unfinished-transaction cause. A readable
current-schema journal is described by `state`: a held journal is a live `SYNCING` transaction and
a free one is `STALE`
and heals under its next claim; neither is `recovery`. `evictionHold` is present only on an
otherwise healthy derived replica that the idle sweep would refuse: `not-owned` when the committed
state's origin is not `created`, `weak-root-identity` when the state or manifest does not load, no
birth time was recorded, or the recorded identity compares `Unverifiable`, `Replaced` or
`Missing`. Replica 0
never carries it. The call is read-only: it never creates a root, state directory or manifest. `maxReplicas` is the current creation/eviction
policy, not a visibility filter: every existing replica is listed even when the policy cap was
lowered below its id.

`growth` is advisory: the last 20 successful commits in the workspace write
`{at, replicaId, generation, storeBytesAdded, blobsAdded, desiredBytes}` to `<state>/<ws>/growth.json`,
where `storeBytesAdded` and `blobsAdded` count only blobs that `blob.put` actually added to the
store. The summary is per replica: `runs`, the median and maximum of `storeBytesAdded`, and the last
`desiredBytes`. `capacity` reports `statvfs` free bytes of the shared store and the replica root;
`estimatedRuns` is `floor(min(storeFreeBytes, rootFreeBytes) / medianStoreBytes)` when the median
is above zero; a run grows both, so the smaller free space bounds it. Neither
field is a second replica counter or an eviction decision.

Eviction is opportunistic at claim time, not a background timer. It removes only free derived
replicas (`id >= 1`) that are idle longer than the policy; idle is measured from `lastUsedAt`,
refreshed at release while the claim lock is still held. Held replicas are skipped; replica 0 is
never an eviction candidate. Before either an idle eviction or a healing wipe deletes anything, the
agent compares the object at the replica root with the recorded `rootIdentity`; an
`Unverifiable`, `Replaced` or `Missing` root, unloadable state or any journal retains the replica
and nothing is deleted. `Renumbered` is accepted.

A derived replica is evicted only when, in addition to `retained() == None`, a free claim and the
idle age: `state.json` and `manifest.json` exist and parse; `origin` is `created`; `rootIdentity`
records a birth time; and the root is a real directory (not a symlink) whose current
`symlink_metadata` matches that identity. Otherwise nothing is renamed or deleted; the replica stays
claimable and keeps its slot. A root is never deleted on a weak identity. The list reports the
reason as `evictionHold` (`not-owned` or `weak-root-identity`); a replica with a `recovery` cause is
already explained by that cause and carries no hold. The sweep makes the same checks before and
under the claim lock.

A never-committed materialization is a derived replica with no journal, `state.json` or
`manifest.json`. It is wiped only when the root is absent or is a real directory whose top-level
names all start with `.tug-tmp-` or `.tug-probe-`. Any other root — a non-empty directory, a
file, a symlink or a dangling symlink, an unreadable directory — is retained as `ROOT_MISMATCH`
with `data:{root,reason:"unrecorded"}` and is never wiped or evicted. Such a slot still counts
against `maxReplicas`; creation moves to the next id, and a full pool reports `RECOVERY_REQUIRED`
with the cause. A root-only slot is never a creation target: an empty/temp-only one keeps bare
exhaustion and the human removes it. A slot with a state directory stays a claim candidate while it
exists, but a load failure alone never authorizes a wipe. When selection reaches an unloadable
replica 0, the claim returns `STORE_CORRUPT` and does not continue to the next candidate. The root is renamed to
`<root>.tug/trash/<id>-<timestamp>` before deletion. A claim that races the sweep rechecks the
enumerated identity under the registry lock and skips the vanished replica; it never claims a
recreated empty tree. The replica tree, including untracked files, is removed; leftover trash is
reclaimed by later sweeps. A sweep failure is logged and does not fail the claim. The same
claim-start sweep also evicts idle replicas above a lowered cap; there is no separate
exhaustion-only eviction path.

#### Explicit replica eviction

`replica.evict {workspaceId, root, replicaId, dryRun?}` → `{workspaceId, replicaId, dryRun, evicted,
root, reason?, deletedBytes?, remains?}`. It does not require `workspace.open`: the state directory
is read by workspace id and the stored root is compared with `root` exactly like
`workspace.remove`; `<root>.tug`, its `replicas`/`trash` children and `<state>/replicas` must be
real directories, never symlinks. Replica 0 is `INVALID_REQUEST`; a replica with neither a state
directory nor its root path is `REPLICA_UNKNOWN`; a stored root that differs from `root` is
`ROOT_MISMATCH`; a held claim is `WORKSPACE_BUSY` with `holders`; retained state is
`RECOVERY_REQUIRED` with `{replicaId, cause}`. A free replica that is not Tug-owned or has a weak
root identity reports `evicted:false, reason:"not-owned"|"weak-root-identity"`; a root-only slot
(state directory gone, root present) reports `reason:"root-only"`; a slot staged by a concurrent
sweep reports `reason:"unknown"`. Age is ignored. `dryRun` defaults to true, plans with the same
checks, creates no lock file and stages nothing; a plan reports `evicted:false` and, when the apply
would evict, `wouldEvict:true`, with `deletedBytes` absent. An apply takes the claim lock non-blocking, stages
the replica root to `<root>.tug/trash/<id>-<stamp>` and its state directory to
`<state>/replicas/.trash-<id>-<stamp>` under the registry lock, releases the lock, measures
`deletedBytes` from the staged trash, and deletes it; `remains` lists undeleted staged paths. There
is no force path: a re-accepted derived replica is `origin:adopted` and stays.

### 6.3.1 Store

The workspace store lives beside replica 0's state:

```
<stateRoot>/<workspaceId>/
  blobs/<sha256>                 immutable, published by verified rename
  manifests/<sha256>.json        published manifest, verified on load
  pins/<pinId>.json              durable pin with expiry
  store.lock                     sync holds LOCK_SH; GC takes LOCK_EX | LOCK_NB
```

- A blob is created only by a verified rename and is never modified. A manifest becomes visible only
  after every referenced blob exists; publication is temp + fsync + rename + parent fsync. Loading a
  manifest re-verifies both its stored digest and the digest over its entries. A missing or corrupt
  manifest is treated as unknown and falls back to streaming entries, never trusted.
- `store.pin {workspaceId, manifestDigest, ttlMs}` → `{pinId, expiresAt}` (`ttlMs` defaults to
  24 h). The manifest MUST already be published; `MANIFEST_MISMATCH` otherwise. `store.unpin
  {workspaceId, pinId}` → `{released}`. Pins persist across an agent restart; expired pins are
  ignored and cleaned.
- `store.gc {workspaceId, dryRun?, minAgeMs?}` → `{deletedBlobs, deletedBytes, deletedManifests,
  skipped, reason?}`. References are every replica manifest, every journal (any phase, including
  stale), every pin, and every transaction seeded from the store. Only unreferenced files older
  than the grace age (default 7 days, tests may pass `minAgeMs`) are deleted. GC takes the exclusive
  store lock non-blocking and returns `skipped:true` while a sync transaction holds the shared lock.
- `store.pin`, `store.unpin` and `store.gc` resolve the state by `workspaceId` and do **not**
  require `workspace.open` on the calling connection. They require `state.json`; an unknown id or
  unmanaged scratch state is `WORKSPACE_UNKNOWN`. They keep the store lock then registry lock
  order. This lets the connection running a job unpin its own manifest.
- Replica 0's legacy manifest is backfilled into the store when it is opened, if all blobs exist.
- `SYNC_REQUIRED` is a controller-originated code: a claim’s desired filtered/published manifest
  cannot be materialized without a source because the store lacks it. Run a full sync once; never
  substitute the unfiltered manifest or an excluded local file.

`replica.claim` requires an opened, managed workspace. `artifact.open` and `transfer.get` accept an
optional `replicaId` and resolve the path in that replica; absent or `0` means replica 0 and an
unknown id is `REPLICA_UNKNOWN`. The controller resolves an ambiguous pool before calling: an
explicit id, or the only replica; more than one without an id is controller-side
`REPLICA_REQUIRED` with the replica list. A read never gates on replica 0 being `READY` when a
named healthy replica exists.

### 6.3.2 Recovery lock

`workspace.lease {workspaceId, operationId, ttlMs, recovery:true, txnId}` → `{leaseId, claimId,
replicaId:0, generation, expiresAt}`. It is the admin/recovery lock used by `sync.recover` and
`sync.abort` on an orphan journal. It is not a sync or execution credential.

- `recovery` must be `true` and `txnId` must name the journal; otherwise `INVALID_REQUEST`.
- It claims replica 0 on `lease.lock` only as the admin/recovery lock, returns `WORKSPACE_BUSY`
  while another process holds it, and is refused with `INVALID_REQUEST` when there is no journal.
- `workspace.release` releases it. A 1.3 controller never uses it for a sync: `sync.begin` and
  `exec.start` require a `replica.claim` claim id and refuse `leaseId`.

### 6.4 Workspace administration

`workspace.list {includeRetained?, sizes?}` → `{workspaces:[...]}`. It is read-only: it takes no claim and
holds only a momentary shared, non-blocking `flock` probe of each replica's claim lock file. Shared
probes never conflict with each other; an exclusive claim acquisition that collides with one
retries briefly (bounded, at most about 10 ms), so a list probe cannot fail a claim or a recovery
lease. A probe during a genuinely held claim reports `HELD`/`SYNCING`, and the next call sees the
settled state. It creates no directory or lock file and never materializes a replica. Each entry is
`{workspaceId, root, kind:"managed"|"scratch", origin, generation, manifestDigest, state,
replicas:[{replicaId, root, state, origin, generation, manifestDigest, size?}], retained?, error?,
size?}`. Entries are sorted by `workspaceId`. A managed entry has `state.json`; a scratch entry has
`scratch.json`. `state` is `READY`, `RECOVERY` (a free journal), `SYNCING` (a held claim),
`RETAINED` (a human cause is also in `retained`), `UNMANAGED` (scratch), or `UNREADABLE` with an
`error` for a state directory that looks registered but cannot be read. A corrupt entry is one
`UNREADABLE` row, not a failed list. `includeRetained` defaults to true; false omits entries whose
state is `RETAINED`. `sizes` defaults to false and performs no walk. With `sizes:true`, each listed
root (the workspace root and every replica root) carries `size:{bytes, entries, complete}`: `bytes`
is the sum of non-directory sizes, `entries` counts visited objects, symlinks are never followed and
mount points are never crossed. One call shares a 1,000,000-entry budget across every root; a walk
that stops at the budget, an unreadable directory, a mount or a crossing reports
`complete:false`. No registry lock or claim is held while measuring. A name that starts with `.` or ends with `.managed-legacy` is Tug-internal
(a crash tombstone, the registry lock, or the managed-scratch conversion backup); it is never
listed as a workspace and never blocks a root reservation. An unreadable `scratch.json` is
reported as one `UNREADABLE` row but is skipped by the root-conflict checks: scratch does not
prove ownership, so it must not block an unrelated open. An unreadable `state.json` still blocks,
because ownership cannot be proven without it.

`workspace.remove {workspaceId, root?, dryRun?, expectUnknown?}` → `{workspaceId, dryRun, removed,
rootKept, stateDir, replicas:[{replicaId, root, state, reason?}], retained?, rootIdentity?,
deletedBytes?, reason?, remains?}`. `root` is optional: a registered workspace supplies its stored
root, and an unregistered id is only asked to collect its crash tombstone. `dryRun` defaults to
**true**; only `dryRun:false` mutates. `expectUnknown` defaults to false; when true, a registration
for the id checked under the registry lock on the dry run as well as the apply is `PLAN_STALE`
(the id became registered; re-list and plan again), with nothing staged or collected. The request
refuses with:

- `WORKSPACE_ROOT_CONFLICT` when `<root>.tug`, its `replicas`/`trash` children, or
  `<state>/replicas` is a symlink or not a real directory; the call deletes nothing;
- `PLAN_STALE` when `expectUnknown` is true but a registration for the id exists;
- `ROOT_MISMATCH` when an explicit root does not name the stored root;
- `WORKSPACE_BUSY` with `data:{holders:[{replicaId,lock,claim?}]}` when replica 0's `lease.lock`
  or any derived `claim.lock` is held, including shared by a running managed transfer or artifact
  read; the guard probes the lock exclusively, never with the read-only shared probe;
- `RECOVERY_REQUIRED` with `data:{cause:[{replicaId,state,root}]}` when replica 0 or a derived
  replica has a journal; move the journal and state directory aside deliberately per §7.7.

Replica 0's tree is deleted only when the committed `origin` is `created` **and** its recorded
`rootIdentity` still compares `Same`/`Renumbered` with the real root. A missing, unverifiable,
replaced or absent identity keeps the root and sets `rootKept:true` plus
`rootIdentity:"unverifiable"|"replaced"|"missing"`; a symlink or non-directory is never followed or
deleted. A derived replica root is deleted only when its state loads, its recorded root is the
expected `<root>.tug/replicas/<k>`, and it passes exactly the idle-eviction proof: loadable
`state.json` and `manifest.json`, `origin:"created"`, a recorded birth time and a real directory
whose identity compares `Same`/`Renumbered`. A root that fails these checks is retained with
`reason:"not-owned"` or `reason:"weak-root-identity"` (plus `state-missing`, `state-unreadable` or
`root-mismatch` when the state itself is missing, unreadable or names another path); its state
entry is still removed with the workspace, leaving the root as an explicit orphan. Derived
replicas and state entries are staged, not deleted by their original paths.

Under the registry lock, after the claim/journal recheck, every doomed path is renamed on the same
filesystem before the lock is released: a derived root to `<root>.tug/trash/<k>-<stamp>`, its
state to `<stateRoot>/<workspaceId>/replicas/.trash-<k>-<stamp>`, a created replica-0 root to
`<root>.tug/trash/0-<stamp>` (the `<root>.tug` directory is a sibling, created before the move),
and the workspace state directory to `<stateRoot>/.remove-<workspaceId>@<stamp>`. If any rename
fails, completed renames are rolled back in reverse order and the call fails without deleting
anything. Tug leftovers are collected under the lock whether or not a root is being deleted:
old `.remove-<workspaceId>@*` tombstones for this id, every entry under a real
`<root>.tug/trash`, and every `<state>/replicas/.trash-*`. They are deleted with the staged
paths outside the lock. The state directory and its registration are rechecked while the lock is
held immediately before staging; if either disappeared (a concurrent remove won) the call returns
`removed:false` with `reason:"unknown"` and deletes nothing. Deletion of the tombstones happens
outside the lock. An unknown id succeeds with `removed:false` and `reason:"unknown"`; with
`dryRun:false` it also collects any crashed `.remove-<id>@*` state tombstone, so a failed delete
heals on the next call. It does not guess a root or collect `<root>.tug/trash`; that needs a
registered root. A second remove is therefore a no-op. A partial deletion reports `remains` rather
than claiming success for paths that are still present.

Removing a scratch entry checks its `scratch.lock`: a running job or transfer makes it
`WORKSPACE_BUSY` with the lock holder, and the entry is never removed underneath it. It deletes the
root only with the same proof TTL uses (`origin:"created"`, a recorded birth time and a
`Same`/`Renumbered` identity), staged to `<root>.tug/trash`; an `adopted` or legacy root is kept
and only unregistered. A managed `adopt:true` open of an id that still has `scratch.json` writes
`state.json` beside it and makes the entry managed.

`deletedBytes` is measured from the staged trash after the registry lock is released; the plan
(type/decision set) is computed under the lock, but no size walk runs there. A dry run measures the
same plan's targets without the lock because it deletes nothing.

An unknown id succeeds with `removed:false` and `reason:"unknown"`; with `dryRun:false` it also
collects any crashed `.remove-<id>@*` state tombstone, so a failed delete heals on the next call. It
does not guess a root or collect `<root>.tug/trash`; that needs a registered root. A second
remove is therefore a no-op. A partial deletion reports `remains` rather than claiming success for
paths that are still present.

A workspace object is bound to its registration. A cached object whose `state.json` is gone or
names another root is `WORKSPACE_UNMANAGED`; policy, claim, lease and metadata writes recheck that
under the registry lock before writing and never recreate a removed state directory. Advisory
idleness metadata is skipped silently when the registration is gone.

## 7. Synchronization

One-way: the controller's tree is authoritative; the replica is derived.

### 7.1 Manifest entry

```json
{"path":"src/main.rs","type":"file","mode":"100644","size":1234,"mtimeMs":1764000000000,"digest":"sha256:…"}
{"path":"target","type":"dir","mode":"40755"}
{"path":"link","type":"symlink","link":"src/main.rs"}
```

- `path` is a relative POSIX path, no `..`, no empty segments, no NUL.
- `type` ∈ `file|dir|symlink`.
- `mode` is the permission bits as an octal string; the executable bit is the only bit with
  portable meaning in v1.
- For `file`, `digest` is the SHA-256 of the content and is required when the blob is needed.
- Entries are sorted by the byte order of `path`.

### 7.2 Manifest digest

SHA-256 over each entry encoded as:

```
type \0 path \0 mode \0 size \0 mtimeMs \0 digest \0 link \n
```

with missing fields as the empty string. Metadata-level identity; content identity is the set of
blob digests.

### 7.3 Ownership

The agent tracks the managed set: every path recorded in the replica's last committed manifest.
Classification is by the byte-exact relative path, never by inode. A recycled inode, a rename or a
hardlink MUST NOT turn a foreign path into a managed one. The object identity used as a
time-of-check/time-of-use guard on a planned delete, overwrite or transition, and for the root, is:

| Object | Identity |
|---|---|
| regular file | `type`, `dev`, `ino`, `birthNs?`, `size`, `mtimeNs` |
| symlink | the same fields (`size` is the target length) |
| directory | `type`, `dev`, `ino`, `birthNs?` |
| other (FIFO, socket, device) | `type:"other"`, which never matches |

`birthNs` is the birth time the stat probe returns and is absent when the filesystem does not
report one. The identity NEVER includes ctime, the link count, the mode or atime: Tug's own
unlink or rename of one hardlink changes the ctime of the other link, and a directory's ctime
changes whenever a child changes. Two identities match when type, `dev` and `ino` are equal, a
recorded birth time is present and equal on the current object (a missing current value fails
closed) while an unrecorded one is not checked, and — for a non-directory — `size` and `mtimeNs`
are also equal. This is an object identity, not a content hash. On an unchanged managed path, an
in-place rewrite that preserves `(dev, ino, birthNs, size, mtimeNs)` is not a replacement; drift
verification finds the content change. On a planned path whose identity still matches `pre`, resume
treats the object as the recorded one and applies the plan; an in-place rewrite that preserves the
full identity is outside the resume guarantee. On a case-
or normalization-folding destination, a disk name that folds to a managed sibling is an alias, is
the same entry, and is never deleted; a parent directory implied by a managed path counts as a
managed sibling. Alias detection is a read-only per-pair check, independent of the root probe: a
disk name `N` is an alias of managed sibling `M` when `M ≠ N`, `M` is not listed by `readdir` of
the parent, and `lstat(parent/M)` has the same `(dev, ino)` as `N`. Candidates come from a coarse
fold, so a preview and a claimed plan compute the same foreign set on any filesystem. A directory
alias is entered with the managed spelling as its logical prefix, so its children are matched
against the managed names; an alias of a managed file is simply kept. When the sibling is
desired-only and there is no exact disk entry, the scan emits an `overwrite` with the disk identity,
so an adopted replica needs a grant; a foreign `foo` with the source adding `Foo` on a folding
filesystem is that overwrite, never a silent alias.

Policy per transaction (protocol 1.3, excludes only):

```json
{"excludes":["target/","node_modules/"]}
```

- `excludes` are applied to the incoming manifest before planning, `needed`, changes, residual
  repair and publication. An excluded desired entry is never written; a local file at that path is
  left untouched and is never repaired or captured at a point of use. The sweep never enters an
  excluded directory.
- `preserve` and `deleteManaged` were removed with the clean break. A request that carries them, or
  the removed `leaseId`/`contract` on a method that used to take it, is `INVALID_REQUEST`; a
  pre-0.13 state file that still contains them is ignored when it loads.
- Paths under `.git` are ordinary entries; no special casing.

#### 7.3.1 Replica origin and ownership state

Each replica's `state.json` carries additive fields, all defaulted for a legacy state file:

```json
{"origin":"created|adopted",
 "ownership":{"matcherDigest":"sha256:…","foreignDigest":"sha256:…","grantedAt":1764000000000},
 "policy":{"excludes":["target/"],"matcherDigest":"sha256:…"},
 "rootIdentity":{"dev":2049,"ino":123456,"birthNs":1764000000000000000}}
```

- `origin` is `created` when Tug created the root or a derived replica, and `adopted` when
  `adopt=true` took over an existing root. A state file without the field is `adopted`; that is the
  safe fallback because an unknown root is never treated as wholly owned.
- `ownership` is a durable consent, valid only while its `matcherDigest` matches the current
  compiled matcher and `rootIdentity` compares `Same` or `Renumbered`. It is written in the same
  `state.json` write as the generation. Missing or stale state is `null`.
- `policy` is the excludes policy that produced the current manifest; it detects an exclusion that
  was removed and now exposes an existing path to an overwrite.
- State compatibility is data-only: a state file without `origin`, `ownership`, `policy` or
  `rootIdentity` loads as `adopted` with no grant and no policy. The next commit records the root
  identity. No journal migration is performed.
- `rootIdentity` is recorded at adoption and at every commit. `RootIdentity::compare` classifies
  the recorded identity against the object at the root:
  - `Same`: `dev` and `ino` are equal and the birth times are equal or at least one is absent. A
    missing current birth time is not evidence of a replacement.
  - `Renumbered`: `ino` and a recorded, equal birth time are equal but `dev` differs. A reboot or
    remount renumbered the device; the object provably survived. This is accepted automatically and
    the next commit records the new `dev`.
  - `Unverifiable`: not enough evidence to prove either identity. It is retained with
    `ROOT_MISMATCH`, `data.reaccept:true` and an opaque `consentDigest` computed by the agent. A
    human accepts it with `replica.claim` `acceptRoot:{replicaId,consentDigest}`, where `prefer`
    must equal `replicaId`, or with `workspace.lease` `acceptRoot:{consentDigest}` for replica 0
    after the existing `recovery:true`+`txnId` validation. A wrong digest is `PLAN_STALE`.
  - `Replaced`: both birth times are present and different. It carries `reaccept:false`, has no
    digest, and is never accepted. A root that is missing, unreadable or a symlink is `Missing`
    (a caller case, not a `compare` result) and is also never accepted.
- Consent writes `rootIdentity` = the current identity, `origin:"adopted"` and `ownership:null`,
  keeping `root`, `generation`, `manifestDigest`, `policyDigest` and `policy`. If a schema-3
  journal exists, its `rootIdentity` is rewritten to the current identity first, its
  `ownershipGrant` is set to null in the same journal write, and every `pre[].dev` equal to the
  journal's old root `dev` is remapped; the state is written after the journal so a crash between
  them retries with the same digest. A resumed transaction therefore cannot restore a grant shown
  for the previous root, and the next commit starts from `ownership:null`; it needs a fresh grant
  only when foreign paths are present.
  A replaced or missing root is never re-accepted. Tug never treats a root mismatch as permission
  to wipe a root.

Ownership semantics:

- `created`: Tug owns the whole non-excluded area. Foreign paths may be swept without a grant.
- `adopted`: Tug owns paths in the previous manifest plus paths that did not exist. An existing
  path that is not in the previous manifest, not in the new manifest, not excluded and not an
  alias is foreign and needs a grant.
- `adopt=true` consents to M0, the full scan at adoption. The first sync deletes M0 minus M_new as
  owned paths without a grant. Paths that appear after M0 need a grant.
- Removing an exclusion that would overwrite an existing path needs a grant on every origin, and
  the previous policy is stored so this is detectable. On the first sync after adoption, the
  previous exclusion set is empty. If `state.policy` is absent but `policyDigest` is present and
  differs from the new policy, or both are absent, existing paths in M_new but not M_prev are
  treated as potential overwrites until one commit stores the policy.
- A grant is durable per matcher digest: once recorded, later foreign paths under that matcher are
  covered. A policy change with an empty ownership set needs no grant; a non-empty set needs a grant
  for the new matcher.

The **ownership set** is the full list of foreign paths a plan would delete (`delete`) or write
over (`overwrite`), sorted by the byte order of path. Its canonical digest is SHA-256 over
`action\0type\0path\n`, prefix `sha256:`; `protocol/fixtures/ownership.json` is the shared example.
`type` is `file`, `dir`, `symlink` or `other`. The planned object identity is an agent-local guard:
it is recorded in the journal's `pre` and is not part of the digest or sent to the controller;
`foreign` list items are `{path,type,action}`. The replica root identity is separate: it is
recorded in `state.json` as `rootIdentity` and appears in `ROOT_MISMATCH` diagnostics.

Only a path the apply can actually remove is scheduled. A non-excluded foreign directory is
deletable exactly when it is not in M_new and no excluded, aliased, mounted or still managed path
remains below it. A foreign directory with retained content is reported as retained
with reason `content` and is not a delete; a fully deletable directory remains a delete and is
removed with its children, deepest first. Retained entries are reported in `sweepSkipped` and never
abort the commit.

The ownership scan refuses loudly, with `UNSUPPORTED_METADATA` and `data:{path, reason}`, when a
non-UTF-8 name (`reason:"non-utf8"`) or a special file such as a FIFO, socket or device
(`reason:"special-file"`) sits outside an excluded subtree; the agent never silently keeps or
deletes such an entry and never enters an excluded directory. When the
filesystem probe reports that names are not preserved and the filesystem does not fold case or
normalization either, the invariant cannot be established: the plan is refused with
`UNSUPPORTED_METADATA` `data:{reason:"non-preserving"}`. The scan also refuses a type conflict
before the journal reaches `applying`, with `data:{path, reason:"type-conflict", retained:[…]}`:
a proper ancestor of a desired path is a non-directory or symlink not in the delete set; a desired
non-directory sits on a real directory with retained content below; or a type change sits on a
mount point. A managed path whose disk type differs is a transition, not a refusal.

#### 7.3.2 Filesystem name probe

Before a plan under a claim, the agent probes the replica root once per `(dev, ino)` per process:

- `.tug-probe-<rand>-Ab` versus `.tug-probe-<rand>-aB` for case folding;
- `.tug-probe-<rand>-é` in NFC versus NFD for normalization folding;
- the bytes `readdir` returns versus the bytes written, for name preservation.

The probe removes its names. A read-only preview never writes: it uses a cached result when this
process has one and otherwise treats names as exact. A preview collision is therefore a hint, not a
refusal on an exact filesystem; the probe under the claim is authoritative and refuses before
`applying`. A plan refuses two new entries in one directory whose names fold together with
`NAME_COLLISION {paths:[a,b], fold:"case"|"normalization"}` before any journal is written.

The agent folds names with full Unicode NFD, then full default case folding, then NFD again, using
only the insensitivities the probe reported. This fold is at least as coarse as the common
filesystems: a pair that differs only by decomposition is `normalization`, a pair that differs in
case is `case`, and a coarser fold can only keep an alias or refuse a pair, never delete a file
that should stay. An exact filesystem applies no fold.

#### 7.3.1 Compiled matcher

The agent is the single compiler of exclude patterns. A controller that advertises
`workspace.policy@1` MUST compile through `policy.compile`, evaluate the returned AST, and send the
digest with every transaction. The controller's portable evaluator is a direct port of
`matches_with_ancestors`/`match_segments`/`glob_match`; it never parses patterns and never uses a
regular expression.

`policy.compile {excludes: string[]}` → `{ast, matcherDigest}`. It is agent-level: it needs no
workspace and no handshake beyond the session.

The AST is a versioned envelope. `MATCHER_VERSION` is 1.

```json
{"version":1,
 "patterns":[
   {"anchored":false,"dirOnly":false,"hasSlash":true,
    "segments":[{"kind":"glob","glob":"build"},{"kind":"any-depth"}]}]}
```

`matcherDigest` is `sha256:` followed by SHA-256 over the canonical JSON of that envelope, encoded
by Serde with fields in declaration order: `version`, `patterns`; then `anchored`, `dirOnly`,
`hasSlash`, `segments`; a segment is `{"kind":"any-depth"}` or
`{"kind":"glob","glob":"…"}`. Key order on the JSON-RPC wire is not semantic; only the declared
order is hashed. The order and the segment form are part of version 1: changing either starts a new
matcher version.

Bounds, enforced with `INVALID_REQUEST`: at most 4096 patterns, 64 segments per pattern, and 4096
UTF-8 bytes per pattern. An empty pattern, a NUL, or a `..` segment is invalid.

`policy.classify {excludes, matcherDigest, entries:[{path,isDir}]}` → `{excluded: boolean[]}`. The
agent recompiles `excludes`, compares `matcherDigest`, and classifies each path with the same
evaluator. It is the differential oracle for tests and `doctor`. A valid but different digest is
`POLICY_MISMATCH`; at most 10 000 entries and 4096 UTF-8 bytes per path, otherwise
`INVALID_REQUEST`. An empty path classifies as not excluded.

A transaction whose `sync.begin`/`sync.previewBegin` carries `matcherDigest` has committed to that
AST. The agent recompiles the raw `policy.excludes` before creating a journal and refuses a
different digest as `POLICY_MISMATCH`. Entries streamed through `sync.entries` (or
`sync.previewEntries`) and store-seeded `known` entries are held to the same matcher: an excluded
entry is `INVALID_REQUEST`, never a silent filter. There is no controller-side matcher path.

### 7.4 Transaction

1. `sync.begin {workspaceId?, claimId, baseGeneration, policy, matcherDigest,
   desiredManifestDigest?, baseManifestDigest?, verifyOnly?}` → `{txnId, mode}`. `claimId` is
   required and `leaseId` is `INVALID_REQUEST`; a recovery lock cannot begin a transaction. The
   agent recompiles `policy.excludes`, requires `matcherDigest` to equal both the compiled digest
   and the claim's matcher, and refuses a mismatch as `POLICY_MISMATCH` before writing a journal.
   `baseGeneration` must equal the replica's current generation, else `GENERATION_MISMATCH`. The
   journal records schema 3, the root identity, the owning claim and replica, the matcher and the policy; every
   transaction operation refuses another claim. `workspaceId` may be omitted when `claimId`
   identifies the workspace.

   Modes:
   - `noop`: the desired digest equals the replica manifest, the policy digest equals the last
     applied policy, every referenced store blob exists, the current manifest contains no entry
     excluded by this policy, the ownership set is empty, and verification is clean. A missing
     store blob or an excluded entry skips this shortcut so the transaction can upload/repair the
     store or filter the managed set. The policy digest hashes the compiled excludes matcher
     identity, never the raw pattern strings. No journal and no transaction are created; `txnId`
     is absent. The result carries `generation` and `manifestDigest`.
   - `verifyOnly:true` is for a no-source materialization caller. When the desired digest equals
     the replica manifest and the manifest is clean under the policy, it may take `noop` even if
     the store is incomplete: the tree already is the desired content. A legacy state without a
     policy digest is accepted on this path. If verification finds drift and the needed blob is
     missing, the result is `STORE_CORRUPT` (run a full sync); the controller must not fall back to
     an unfiltered manifest or source. A filtered desired manifest whose store manifest is absent
     yields `entries`, which `ensureReplica` reports as `SYNC_REQUIRED`.
   - `known`: the desired digest names a published store manifest. The transaction is seeded with
     that manifest's entries and `txnId` is returned. The controller MUST skip `sync.entries` and
     use the normal `sync.plan`/`sync.commit` path; no second apply engine exists. Sending entries
     after a seeded transaction is a duplicate-path error.
   - `entries`: the agent does not have the desired manifest; the controller streams entries as
     below.

   There is no old-controller shape in protocol 1.3: a missing `claimId` or `matcherDigest` is
   `INVALID_REQUEST`.
2. `sync.entries {txnId, entries, more, claimId?}` — zero or more pages of at most 5000 entries.
   `claimId` is checked when present; `leaseId` is `INVALID_REQUEST`. Streamed and store-seeded
   entries are held to the same compiled matcher: an excluded entry is `INVALID_REQUEST`, never a
   silent filter.
3. `sync.plan {txnId, claimId?}` → `{planDigest, changes:<count>, needed:<count>, foreign:<count>,
   ownershipRequired:<bool>, foreignDigest}`. The agent computes the diff against the replica's
   last committed manifest. `needed` includes every file entry in the desired manifest whose blob
   is absent from the store, including unchanged entries: this is how an adopted or legacy tree
   completes its store. A controller MUST upload `needed` even when `changes` is zero. The
   `planDigest` covers `changes` and the ownership set. The scan also derives `transitions`: a
   desired path whose disk type differs. They are reported as `transitions` (count); they are
   planned work applied by the same delete pass, not a refusal, and are not part of `changes` or
   the foreign digest. A managed path that became a user file or directory is such a transition
   and needs no grant because it is in M_prev. Transitions never bump the generation. Lists are paged (a 200k-file plan would not
   fit in a bounded control frame): `sync.planPage {txnId,
   kind:"changes"|"needed"|"foreign"|"exposed", offset, limit}` → `{items, more}` with `limit` capped at
   5000. `foreign` items are `{path,type,action}` sorted by path bytes. The foreign list is not
   part of `changes`: a pure sweep is not a content change. A `claim` or `lease` transaction has
   same contract as every other transaction; there is no plain or lease transaction.

   `sync.plan` and `sync.previewPlan` also return a response-only `metrics` object (identical
   shape from both):

   ```json
   {"bytes":{"desired":0,"changed":0,"needed":0},
    "topPrefixes":[{"prefix":"target","entries":0,"bytes":0,"neededBytes":0}],
    "exposed":0}
   ```

   `bytes` sums file `size`: `desired` over the filtered desired manifest, `changed` over files
   with an `add`/`update` change, and `needed` over distinct needed digests, one size each.
   `topPrefixes` has at most 10 entries grouped by the first path segment (a top-level file is its
   own prefix) over the desired manifest, sorted by `bytes` descending then `prefix` byte order;
   the set is fixed and has no parameters. `exposed` counts desired entries whose path the
   committed `state.policy.excludes` excluded and the transaction policy does not, evaluated with
   the same compiled matcher; disk presence is irrelevant. It is `null` when the replica has no
   committed policy. The exposed list itself is kept out of the journal and paged through
   `kind:"exposed"` as `{path,type}` sorted by path bytes; `sync.previewPage` keeps its
   `{items,total,offset}` shape. `metrics` and the exposed list are not in `planDigest`, the plan
   token or the journal.
4. For every needed blob: `blob.put {txnId, digest, size, claimId?}` → `{streamId}`; DATA frames;
   the agent verifies the digest and size and stores it in the workspace's content-addressed store.
   A mismatch is `BLOB_CORRUPT`; the transaction is aborted.
5. `sync.commit {txnId, claimId, planDigest, ownership?}` → `{generation,
   manifestDigest, sweepSkipped:[{path,reason}]}`. `ownership` is
   `{matcherDigest, foreignDigest}`. The agent recomputes the ownership set and the transitions,
   verifies the digest and matcher, and rechecks every planned overwrite's object identity — type,
   device, inode, birth time when recorded, and size and mtime for a file or symlink — before
   writing the `applying` record; any difference is `PLAN_MISMATCH` while the journal is still
   `planned` and abortable. The `applying` record also
   carries `pre`: the object identity of every path a change, transition or ownership entry names,
   sorted by path bytes. Ownership paths copy the plan entry; other paths take one commit-time
   `lstat`; a path with no entry was absent at commit. A missing or stale grant is `OWNERSHIP_REQUIRED` before `applying`; the
   transaction stays `planned` and the full list is available through
   `sync.planPage kind:"foreign"`. A replaced overwrite target is refused, never overwritten.
   Resume never resolves a grant, recomputes the foreign set or raises `OWNERSHIP_REQUIRED`: it
   uses the grant already in the journal. An empty plan verifies the managed tree against the desired manifest (stat with a
   trusted cache, content hash without one), repairs real drift from the store, sweeps the planned
   foreign paths, and then publishes the desired manifest and refreshes the stat cache at the same
   generation without rewriting matching files. This is metadata-only adoption (for example source
   mtimes); the generation counts content changes and stays unchanged, while the manifest digest
   changes. Consumers compare the pair `(generation, manifestDigest)`. A real content, mode, type
   or link difference is a non-empty plan and bumps the generation. A pure sweep keeps the
   generation. Per-entry sweep conflicts are reported as `sweepSkipped` with `changed`, `enotempty`,
   `eacces`, `mount` or `content`; they never abort the commit. A mount point and a directory with
   retained content are reported, not deleted. A `ROOT_MISMATCH` between the recorded and current
   root identity is fatal before `applying` for every contract, and the state is not wiped.
6. `sync.abort {txnId, claimId|leaseId}` discards a journal that has not started applying and
   leaves the previous generation intact. An applying transaction needs `sync.recover`.
   A commit whose plan has no changes verifies and repairs the tree before writing the `applying`
   record. If verification fails it clears the planned journal; an existing no-op `applying`
   journal is cleared on the same failure. Missing managed files are `BLOB_MISSING`/`STORE_CORRUPT`
   with an actionable message, never an `INTERNAL` wedge.

A transaction holds the store's shared lock from `begin` through commit/abort, so GC cannot remove
a blob it may still reference. `sync.begin` refuses while the same claim has a transaction or a
running job; transactions on other replicas proceed in parallel.

#### Read-only preview

`sync.previewBegin {workspaceId, root, replicaId?, policy, matcherDigest?, adopt?}` →
`{txnId, generation, state, root, manifestDigest, replicaId}` loads the selected replica's current
manifest without opening or creating it. `replicaId` defaults to 0. `adopt:true` scans an unmanaged
root read-only and returns its full M0 manifest with `state:"UNMANAGED"`, so the plan shows
M0 minus M_new; the apply still requires `adopt=true` and a plan token for an unmanaged root stays
refused. `sync.previewEntries`, `sync.previewPlan` and `sync.previewPage` all compute against that
replica. `sync.previewPlan` returns the same `foreign`, `ownershipRequired`, `foreignDigest` and
`metrics` fields, and `sync.previewPage` pages `kind:"foreign"` and `kind:"exposed"`. A preview that
carries the compiled
matcher digest reports the ownership set and checks name pairs; a preview without one keeps the
additive fields empty. `sync.previewEnd` discards the preview. No journal, blob, root, state
directory or generation is written, and the name probe never writes in a preview: it uses a cached
result when this process has one, otherwise it treats names as exact. A preview collision is
therefore a hint; the probe under the claim is authoritative and refuses before `applying`.

#### 7.4.1 Controller scan report

The controller reports what its local scan could not represent. After scanning the source for a
sync plan or apply it includes an additive `source` object in the sync summary:

```json
{"entries":0,
 "specialModeBits":{"count":0,"sample":["…"]},
 "unrepresentable":{"count":0,"sample":[{"path":"…","kind":"fifo|socket|char-device|block-device|non-utf8"}]}}
```

`entries` is the final manifest entry count. `specialModeBits` counts scanned paths whose mode
carries setuid, setgid or sticky bits (those bits are dropped from the replicated identity) and
samples at most 20 paths sorted by path bytes. `unrepresentable` counts sockets, FIFOs, character
and block devices and names whose bytes do not round-trip through UTF-8; sockets/FIFOs/devices stay
out of the manifest, and a non-UTF-8 name is reported by hex (`hex:<raw path bytes>`) and skipped
instead of failing the scan. The sample holds at most 20 entries sorted by raw path bytes. This is
report-only: it never refuses a plan, and a valid UTF-8 name that merely contains U+FFFD is an
ordinary entry.

- Replica 0 keeps the existing preview behavior, including an absent root and refusal of an
  unmanaged root or a stale replica-0 journal (free claim). A held sync on replica 0 does not block
  reading the last committed manifest.
- For `replicaId >= 1`, the derived replica must exist, else `REPLICA_UNKNOWN`. Its committed
  `state.json`/`manifest.json` are loaded read-only; a replica that exists but has never committed
  previews as generation 0 with the empty manifest. A stale journal (free claim) is
  `RECOVERY_REQUIRED`; a held sync does not block the last committed manifest.
- Preview targets are explicit: the controller previews the affinity replica it intends to claim.
  The result is advisory and never reserves the replica.

### 7.5 Filesystem hazards

The agent MUST:

- use directory-relative, no-follow operations for every path segment;
- reject entries whose parent is a symlink or a non-directory;
- resolve a file/directory/symlink type change through the delete pass, never by following a link:
  one delete pass removes the old type (deepest path first), then directories are created, then
  files and symlinks are written;
- reject a path if any component is `.` or `..`; refuse `NAME_COLLISION` when two desired names in
  one directory fold together on the probed destination filesystem (§7.3.2);
- reject hardlinks in a manifest (v1 does not model them), non-UTF-8 names and special files
  (FIFO, socket, device): the ownership scan refuses such an entry outside an excluded subtree
  with `UNSUPPORTED_METADATA` instead of keeping or deleting it;
- refuse with `UNSUPPORTED_METADATA` when the destination does not preserve the bytes of a name and
  does not fold case or normalization, because the managed set cannot be established;
- preserve the executable bit; all other mode bits are set to `0644`/`0755` for files and `0755` for
  directories;
- write file content to a temporary name in the destination directory, `fsync`, `rename` over the
  target, and `fsync` the directory;
- on any failure, leave the previous generation intact and the transaction `INCOMPLETE`.

Cross-filesystem rename is never required: temporary files are created in the destination
directory.

### 7.6 Commit semantics and the store

Commit is **journaled in place under the claim**, not an atomic replacement of the whole tree. The
specification therefore promises:

- after a crash, the replica is either at the previous generation or a journaled `applying` state;
- no partial file is ever visible under a final name;
- a recovery pass completes an interrupted apply forward before any new mutation; abort is only
  available before apply starts.

A type conflict between a pinned manifest and the target tree is a normal transition when the old
path is managed or the plan carries ownership consent for a foreign path. Managed deletes, sweep
entries and type-changing updates share one delete pass, applied deepest-first, so a managed
directory whose last child is removed also disappears. A non-empty real directory that is not
covered by the plan's ownership set is `OWNERSHIP_REQUIRED`; the agent never recursively replaces it
silently.

On success the agent:

1. applies the changes (temp file, fsync, rename, directory fsync);
2. verifies that every referenced blob exists and publishes the manifest into
   `<state>/<ws>/manifests/<digest>.json` (temp + fsync + rename + parent fsync);
3. writes the replica `manifest.json`, `stat.json` and `state.json`, then clears the journal.

A manifest visible in the store therefore always has all of its blobs. Publishing is idempotent.
A crash between apply and the state write leaves the journal in `applying`; completing forward is
idempotent. It does not promise that 200 000 files change in one instant. Callers that need a
snapshot use the generation precondition.

At apply time the agent records `stat.json` for every managed non-directory entry:
`{ino, size, mtimeNs, ctimeNs}` (and the link target for a symlink). Directory mtimes are not
recorded because children change them. Verification is O(managed paths) of `lstat` calls and does
not hash file content on the normal trusted path; a missing or stale baseline is re-verified by
content hash as described in §7.7.1. The agent never copies controller mtimes; a replacement's mtime
only moves forward per replica, so make-style freshness stays correct.

### 7.7 Recovery and liveness

A journal alone never means RECOVERY. The agent classifies a replica by journal and claim:

| journal | claim | state |
|---|---|---|
| no | free | FREE |
| no | held | HELD |
| yes | held | SYNCING |
| yes | free | STALE (RECOVERY for replica 0) |

- `sync.inspect {workspaceId}` → `{state:"RECOVERY"|"SYNCING"|"READY", txnId?, phase?, planDigest?,
  startedAt?}`. A journal whose claim is free is `RECOVERY`; a held journal is `SYNCING`; no
  journal is `READY`. It describes replica 0. The controller combines it with `replica.list` for
  `tug recover`, reports every replica that needs a human as
  `blocked:[{replicaId,root,code,message}]`, and does not report `READY` while one exists. A live
  `SYNCING` replica and a self-healing `STALE` replica are not blocked.
- `sync.abort {txnId, claimId|leaseId}` clears a transaction that has not started applying. A
  recovery lock acquired with `recovery:true` is accepted for an orphan journal and bound to its
  `txnId`.
- `sync.recover {txnId, claimId|leaseId}` completes an apply that was interrupted; the apply is
  idempotent and uses the journal's grant. A recovery lock is allowed only while replica 0 has a
  journal and is bound to its `txnId`.
- A journal below schema 3, or a schema-3 journal without `matcherDigest`, is `STATE_TOO_OLD` on
  open/recover; a journal above schema 3 is `STATE_TOO_NEW`. Neither is resumed, wiped or evicted;
  finish it with the agent that wrote it or move it aside deliberately per the procedure below.
  A schema-3 `applying` journal without `rootIdentity` is `STORE_CORRUPT` and is never wiped.
- A derived replica is retained when its journal comes from another schema or cannot be read, when
  `state.json`/`manifest.json` exists but does not load, when the stored root differs from the
  replica root, when the root is missing, unreadable or a symlink, when the root identity is
  `Unverifiable` (consent offered) or `Replaced` (never re-accepted), or when the root has no
  journal and no committed state and is not an absent or Tug temporary-only real directory
  (`ROOT_MISMATCH`, `data:{root,reason:"unrecorded"}`). The list reports the root cause ahead of a
  journal's generic `RECOVERY_REQUIRED`: a journaled derived replica with an unverifiable root is
  `ROOT_MISMATCH` with `reaccept:true` and the digest. An unresumable journal (another schema,
  unreadable, or `applying` without `rootIdentity`) is reported by `candidate_retention` ahead of
  any root cause, because consent cannot succeed. A first materialization with no `state.json` but
  a schema-3 `applying` journal whose `rootIdentity` is `Unverifiable` or `Replaced` against the
  real root, or whose real root is missing, is also `ROOT_MISMATCH` with `reaccept:false`; no
  consent path exists without state, and the root and state directory are moved aside deliberately
  per the procedure below. Healing and the idle sweep never delete retained state; a
  current-schema journal that never reached `applying` may still be discarded
  because nothing was applied. Selection
  skips a retained replica without wiping it, keeps its slot against `maxReplicas`, and reports
  `RECOVERY_REQUIRED` with
  `data:{replicaId,cause:{code,message,data},statePath,rootPath}` when nothing usable or creatable
  remains, or when `prefer` names it. `replica.list` reports `recovery:{code}` only for the causes a
  human must resolve; a readable current-schema journal is reported by `state` (`SYNCING` or
  `STALE`).
- Replica 0 with a stale journal is skipped by pool claims; derived replicas remain usable.
  `prefer:0`, a pool limited to replica 0, or no usable alternative after selection/creation/
  eviction returns `RECOVERY_REQUIRED` with `data:{replicaId:0}`. The recovery lock also claims
  replica 0 and is accepted only while its journal exists. A derived replica heals under its new
  claim: discard a current-schema journal before `applying`, resume an `applying` journal forward,
  and wipe only a never-committed materialization whose root is absent or holds only Tug
  temporary names. A missing, stale or corrupt
  stat cache is derived data and is kept for verification to rebuild. A root with no journal and
  no committed state that holds anything else is retained, never wiped. A journal from another schema
  or one this agent cannot read, `state.json`/`manifest.json` that exists but does not load, a
  stored root that differs from the replica root, and a root identity that is `Unverifiable`,
  `Replaced` or `Missing` retain the replica with `STORE_CORRUPT`, `ROOT_MISMATCH`,
  `STATE_TOO_OLD`, `STATE_TOO_NEW` or `RECOVERY_REQUIRED`; `Renumbered` is different but
  accepted. The replica is never wiped by
  healing or evicted, and its slot counts against `maxReplicas`. If nothing usable or creatable
  remains the claim returns `RECOVERY_REQUIRED` with
  `data:{replicaId,cause:{code,message,data},statePath,rootPath}`. A root identity mismatch, a
  pre-0.13 or newer journal and a blocked mandatory removal are not damage and never wipe the state
  or the journal.

For an `Unverifiable` root, resolve consent first: use the digest reported by `replica.list` or
`tug recover` with `tug sync --apply --accept-root <k>:<digest>` for a derived replica, or
with `tug recover --accept-root <digest>` for replica 0 with a journal. Replica 0 without a
journal has no lease application; use `tug sync --apply --accept-root 0:<digest>`, and
`tug recover --accept-root` is refused with that instruction. A wrong digest is `PLAN_STALE` and writes nothing.
`Replaced` and `Missing` roots are never re-accepted.

To resolve a retained replica deliberately, move the authoritative files aside instead of deleting
them in place. For a derived replica, move `<root>.tug/replicas/<k>` aside and move
`<stateRoot>/<ws>/replicas/<k>/` aside too; never delete either. For replica 0, move `journal.json`,
`state.json` and `manifest.json` aside and keep the shared store; plan the root, then apply only if
the adoption
preview is acceptable. Adopting over a state directory that has `journal.json` but no `state.json`
is `STORE_CORRUPT` with `data:{statePath,journalPath}`: the journal is the only record of that
transaction and must be moved aside explicitly, not overwritten by re-adoption.

Resume applies this table from the journal; it never rescans the disk to rebuild identity. "Disk ==
`pre`" means the current object has the journal's `pre` identity: equal type, `dev` and `ino`; a
recorded `birthNs` must be present and equal on the current object (a missing current value fails
closed) and an unrecorded one is not checked; for a non-directory, equal `size` and `mtimeNs` as
well. A directory's size and mtime are never compared. "Disk == desired" for a file means regular
file, same digest and same `mode & 0o777`; for a symlink the same target; for a directory the
directory check below. `pre` is tested before desired everywhere a step is decided, so old content
is hashed only for a path that does not match `pre`.

The `applying` record carries the root identity. Resume checks the state identity first, then the
journal's: `Same` proceeds; `Renumbered` remaps every `pre[].dev` equal to the journal root's `dev`
to the current `dev` and proceeds automatically; `Unverifiable`, `Replaced`, a missing journal
identity or a missing current root is `ROOT_MISMATCH`/`STORE_CORRUPT` and is not resumed. Consent is
only offered from claim/lease, never from resume.

| Path class | absent | disk == `pre` | disk == desired | else |
|---|---|---|---|---|
| add (no `pre`) | write | — | done | blocked `appeared` |
| plain update | write | overwrite | done | blocked `replaced` |
| transition to file/symlink | write | delete then write | done | blocked `replaced` |
| transition to directory | `mkdir` | delete then `mkdir` | directory check holds → adopted, done | blocked `replaced` |
| granted overwrite file/symlink | write | delete then write | done | blocked `replaced` |
| granted overwrite dir/dir | create | keep if `pre` matches and directory check holds | same | blocked `replaced` |
| directory Tug creates (new or mode update) | `mkdir` | directory check holds → adopted, done | directory check holds → adopted, done | blocked |
| managed delete | done | delete (`rmdir` for dirs) | — | skip `changed` |
| foreign sweep delete | done | delete | — | skip `changed` |

A path that must hold an entry blocks; a path that must end absent skips. A mandatory path never
becomes `skipped`. For a plain update or a granted overwrite, any directory found is blocked as
`replaced`. For a managed or foreign sweep delete, a directory that is not the object `pre` recorded
is skipped as `changed` and stays.

The directory check requires a real directory on the root's device and every child to be a desired
path, a `delete` change, an ownership path, a retained path, excluded by the journal's policy, or
`.tug-tmp-*`/`.tug-probe-*`. It does not require the recorded `pre` identity by itself. A
granted directory/directory overwrite additionally requires the planned directory to still carry
the `pre` identity the grant was shown for; a delete decision likewise removes only an object that
matches `pre`.

A desired directory Tug creates or recreates — an add classified as a created directory, a mode
update, a transition to a directory, or an absent directory/directory overwrite — is adopted only
when the directory check holds. This includes a directory Tug itself created before a crash and a
directory Tug recreated on resume: adoption does not require the recorded `pre` identity, because
it never deletes the directory or a child and only applies the manifest mode and writes planned
children. It receives the manifest mode and is never deleted; no third-party child is ever touched,
and a child that is not planned work blocks the path as `replaced`. When the filesystem reports no
birth time, a directory is identified by `(dev, ino)` alone. Inode reuse can then make a new
directory look like the recorded one; the consequences are bounded because adoption never deletes
the directory or a child, and a delete path can remove only an empty directory (`rmdir` reports
`enotempty` otherwise), so no third-party content is lost. A file handle from `name_to_handle_at`
would be a stronger identity on such a filesystem; it is not used in this round.

A schema-3 journal from an earlier unreleased build has no `pre`: it writes absent paths, finishes paths that
already equal the desired entry, blocks planned paths that must hold an entry, and skips deletes; it
never deletes. Leftover apply-time `PATH_UNSAFE`/`UNSUPPORTED_METADATA` from a directory or writer
becomes the same recoverable `PLAN_MISMATCH` with the offending ancestor path. Unchanged managed
paths stay under drift repair.

### 7.7.1 Drift verification

Before returning `noop` from `sync.begin`, and at `exec.start` under a claim (unless a sync already
committed under that claim), the agent lstats every managed path and compares it with `stat.json`.
A mismatch is drift: the path is repaired from the store as the apply engine does. A missing blob
for a referenced entry is `BLOB_MISSING` (or `STORE_CORRUPT`), never silently accepted. A missing
managed path is recorded as missing. The `exec.start` response reports the number of restored paths
as `repaired` and any retained or failed sweep paths as `sweepSkipped`. A missing or stale baseline
is compared against the committed
manifest (missing paths, types, sizes, modes and link targets) and every regular file is hashed
against its entry digest; real drift is repaired from the store, and only then is a new baseline
written. The normal trusted baseline never hashes and detects changes via ino/size/mtime/ctime.
A corrupt stat cache is derived-data corruption and rebuilds exactly like a missing one; corrupt
`state.json`, `manifest.json` or `journal.json` remains `STORE_CORRUPT`. `claim`
verifies only when `verify:true`; the point of use always verifies so a sync that follows does not
pay twice.

## 8. Execution

`exec.start {workspaceId, claimId, expectedManifestDigest?, expectedGeneration?, argv,
cwd?, env?, timeoutMs?, output?}` → `{jobId, state, stdoutStream, stderrStream, replicaId,
repaired, sweepSkipped?}`.

- `repaired` is the number of distinct drifted managed paths restored by the verify/establish pass
  at this start; each path is counted once even when the engine transitioned it and the drift pass
  then rewrote it from the trusted baseline. A desired directory the apply engine recreated counts
  once. It is always present and `0` when the replica was clean. `sweepSkipped` is present only
  when non-empty and reports the same retained or failed sweep entries as `sync.commit`.
- `argv` is an array of strings; v1 has no shell mode. `cwd` is relative to the replica root.
- With `claimId`, the agent requires the claim, no journal, a manifest matching
  `expectedManifestDigest` when given (`MANIFEST_MISMATCH`), a generation matching
  `expectedGeneration` when given (`GENERATION_MISMATCH`), and a clean drift verification (unless a
  sync committed under that claim already). A missing claim on a managed workspace is refused.
- `leaseId` is `INVALID_REQUEST`: a recovery lock cannot start a job. An exec under a claim applies
  the claim's excludes to the committed manifest before verify/repair and capture, so an excluded
  host edit is never repaired. Every start checks the replica root identity, including under a
  claim whose sync already established the invariant; a replaced root, a missing root and a file
  at the root path are `ROOT_MISMATCH` and leave the path untouched. A `verify:true` claim checks
  the same identity before repairing and reports `ROOT_MISMATCH`, never `INTERNAL`.
- An unmanaged/scratch workspace has no managed manifest and no apply, so it may run without a
  claim. Register it with `workspace.open {unmanaged:true}`; it has no state directory, journal or
  manifest. A claim-less start rechecks the entry: `state.json` is `LEASE_UNKNOWN`, a readable
  `scratch.json` naming the same root as the cached object allows the run, and a missing,
  unreadable or differently rooted entry is `WORKSPACE_UNMANAGED`. A cached workspace object is
  never proof; the registration must exist and name the same root. This is the only exception; a
  managed workspace always requires a claim.
- One claim cannot run two jobs concurrently (`WORKSPACE_BUSY`); another replica runs in parallel.
- `env` replaces the base environment except `HOME`, `PATH`, `LANG=C.UTF-8`, `TZ=UTC`. `PATH` is the
  agent process PATH (node-local); declared entries may override any of them.
- The agent starts the process in a new session (`setsid`) and, on Linux, inside a cgroup when the
  cgroup v2 delegation is available; otherwise process-group cleanup is the documented fallback.
- A job started under a claim (a managed replica) is owned until it ends: after its leader exits,
  the agent sends `SIGTERM` to the job's process group, waits up to 2 s for the group to disappear
  and sends `SIGKILL` if it is still there. This happens before the terminal state becomes readable through
  `exec.status` and therefore before the controller can release the claim, so a terminal claimed
  job has no process left in its group and any stdout pipe an orphan held is closed. A claim-less
  scratch job keeps the previous behaviour and does not kill on leader exit. A process that calls
  `setsid` again leaves the job's group and is not reached; cgroups close that gap when available.
- stdout and stderr become streams. Each stream obeys credits:

  `stream.credit {streamId, bytes}` increases the allowance. The agent sends data only within the
  allowance, buffering up to `maxSpoolBytes` (default 8 MiB per stream) on disk. When the spool is
  full and no credit arrives, the job **blocks** (default) or truncates with a durable marker if
  `output: "truncate"`.
- End of stream is a CONTROL `stream.end {streamId, seq, bytes}` followed by DATA with the final
  sequence number.
- `exec.status {jobId}` → `{state, exitCode?, signal?, startedAt, endedAt?, unknown?:true}`.
  `state` ∈ `starting|running|cancel-requested|succeeded|failed|cancelled|unknown`.
- `exec.cancel {jobId, graceMs}` → `{accepted:true}`; the final state reports the real outcome.
  Cancellation is `SIGTERM`, then `SIGKILL` after `graceMs`.
- On connection loss the agent MUST cancel all jobs of that connection (v1 policy), record the
  outcome, and flush the final state to the job record. A crash of the agent leaves `unknown`; the
  record is never rewritten to a guess.
- A job record is advisory persistence. If the workspace entry is removed while a claim-less job
  runs, the job continues in the surviving root and its next record write is dropped instead of
  recreating the state directory; `exec.status` still reports the in-memory job on that session.
- Exit codes are the process's own. The agent maps a signal to `signal` and `exitCode: null`.

## 9. Artifacts and transfers

`artifact.open {workspaceId, path, replicaId?}` → `{streamId, size, digest}`; DATA frames;
`stream.end`. `replicaId` resolves the path in that replica; absent or `0` means replica 0.
Paths obey §7.5. A symlink is rejected unless `follow:true`, which the agent refuses for links
outside the workspace. The controller verifies the digest itself.

`transfer.put {workspaceId, path, size, digest, overwrite}` → `{streamId}`; DATA frames;
`stream.end` verifies size and digest, fsyncs the temporary file and publishes it atomically.
`overwrite:false` uses an atomic no-clobber link and returns `DEST_EXISTS` if the target appeared.
`transfer.get {workspaceId, path, replicaId?}` hashes and streams one regular file; symlinks and
special files are refused. An unknown `replicaId` is `REPLICA_UNKNOWN`. All three methods require a
live registration for the id whose recorded root matches the cached workspace root, checked before
any path, lock or `.tug-upload-*` temporary is touched: a removed entry or a registration naming
another root is `WORKSPACE_UNMANAGED`, and an unreadable managed state is `STORE_CORRUPT`. A cached
workspace object is never proof. A managed transfer or artifact read then takes the replica's shared
claim lock (`LOCK_SH | LOCK_NB`) for the operation's lifetime: an exclusive claim makes it
`WORKSPACE_BUSY` with `data:{replicaId}` before any path is read or temporary created, and a claim
cannot be acquired while it holds the lock. A scratch transfer keeps the existing shared
`scratch.lock` for that lifetime. The controller decides which root is scratch; the agent enforces
the root boundary, not a scratch identity.

## 10. Errors

Every error response uses a stable code, a human message and optional details:

```json
{"code":"GENERATION_MISMATCH","message":"generation 4 is not 3","retryable":false,
 "details":{"expected":3,"actual":4}}
```

Codes: `INVALID_FRAME`, `INVALID_REQUEST`, `NOT_INITIALIZED`, `UNSUPPORTED_PROTOCOL`,
`UNSUPPORTED_CAPABILITY`, `WORKSPACE_UNKNOWN`, `WORKSPACE_BUSY`, `WORKSPACE_UNMANAGED`,
`WORKSPACE_MANAGED`,
`WORKSPACE_ROOT_CONFLICT`, `RECOVERY_REQUIRED`, `GENERATION_MISMATCH`, `LEASE_UNKNOWN`,
`LEASE_MISMATCH`, `LEASE_EXPIRED`, `PATH_UNSAFE`, `UNSUPPORTED_METADATA`, `PLAN_MISMATCH`,
`BLOB_MISSING`, `BLOB_CORRUPT`, `DISK_FULL`, `PERMISSION_DENIED`, `RESOURCE_EXHAUSTED`,
`OPERATION_UNKNOWN`, `CANCELLED`, `INTERNAL`, `REPLICA_POOL_EXHAUSTED`, `REPLICA_UNKNOWN`,
`MANIFEST_MISMATCH`, `STORE_CORRUPT`, `OWNERSHIP_REQUIRED`, `NAME_COLLISION`, `ROOT_MISMATCH`,
`STATE_TOO_OLD`, `STATE_TOO_NEW`.

Structured details are additive and ignored by old clients:
`REPLICA_POOL_EXHAUSTED` carries `{holders:[{replicaId,owner,operationId,since}],maxReplicas}`,
`RECOVERY_REQUIRED` carries `{replicaId?}`, `MANIFEST_MISMATCH` and `GENERATION_MISMATCH` carry
`{replicaId,expected,actual}`, and `REPLICA_UNKNOWN` names the replica.
`OWNERSHIP_REQUIRED` carries `{replicaId, matcherDigest, baseManifestDigest, foreignDigest, count,
paths:[{path,type,action}] (at most 100, sorted by path bytes), truncated}`; the full list is
available through `sync.planPage kind:"foreign"` while the transaction is `planned`.
`NAME_COLLISION` carries `{paths:[a,b], fold:"case"|"normalization"}` and `ROOT_MISMATCH` carries
`{root, replicaId?, expected?, actual?, reaccept, consentDigest?}` for an identity mismatch.
`expected`/`actual` are the recorded and current root identities; `reaccept:true` is only
`Unverifiable` and carries the opaque `consentDigest`; `Replaced` and `Missing` are `reaccept:false`
and carry no digest. A root with no journal or committed state that holds content Tug cannot
claim carries `{root, reason:"unrecorded"}` and is never re-accepted. A schema-3 `applying` journal
without `rootIdentity` is `STORE_CORRUPT`. `UNSUPPORTED_METADATA` carries `{path, reason}` with
`reason` one of
`non-utf8` or `special-file`, and `{reason:"non-preserving"}` when the destination rewrites names
without folding. All of these are non-retryable.

`retryable` is advice, never an instruction to replay a mutation.

## 11. Idempotency and unknown outcomes

- `operationId` correlates a lease/claim request with its holder; it is not a mutation idempotency key.
- Repeating a mutation while its transaction or job is still present is refused as
  `WORKSPACE_BUSY`; this version does not keep a general operation-result cache.
- No exactly-once guarantee exists for process execution: there is a window between spawn and the
  persisted job record. The protocol exposes `unknown` rather than guessing.
- A controller MUST inspect before replaying an operation whose outcome is unknown.

## 12. Limits

| Limit | Default | Enforcement |
|---|---|---|
| control frame | 1 MiB | reject |
| data frame | 1 MiB | reject |
| manifest entries | 500 000 | reject the transaction |
| matcher patterns | 4096 | `INVALID_REQUEST` from `policy.compile` |
| matcher segments/pattern | 64 | `INVALID_REQUEST` from `policy.compile` |
| matcher pattern bytes | 4096 | `INVALID_REQUEST` from `policy.compile` |
| classify entries | 10 000 | `INVALID_REQUEST` |
| classify path bytes | 4096 | `INVALID_REQUEST` |
| streams per session | 32 | reject |
| spool per stream | 8 MiB | block or truncate per job policy |
| lease/claim TTL | 300 000 ms | advisory; the claim lives with its connection |
| replicas per workspace | 4 default, 16 cap | `maxReplicas`, oldest idle derived replicas evicted |
| derived replica idle age | 168 h | eviction policy in `pool.json` |
| store GC grace age | 7 days | delete only unreferenced, old objects |
| ownership paths in an error | 100 | truncate; page the full list |
| ownership digest lines | one per foreign path | sorted by path bytes |
| name probe | once per `(dev, ino)` per process | cached; preview never writes |
| operation record TTL | 24 h | prune |

## 13. Conformance

Conformance is executable. The agent suite and the controller suite are run against the built agent;
together they cover framing, handshake, workspaces, claims and the replica pool, store publish/GC,
sync modes, recovery/liveness, ownership classification and grants, the filesystem probe, the sweep
and type transitions, execution and artifacts against the real agent (see
`docs/test-coverage.md`). Compatibility is the opposite gate: a 0.12 agent MUST be refused with
`UNSUPPORTED_PROTOCOL` after one connection, and a 0.12 journal MUST be refused with
`STATE_TOO_OLD` without being touched.

`protocol/fixtures/handshake.json` is a readable example of the frame sequence; it is not yet
consumed by a data-driven runner. A language-agnostic fixture runner is future work, not a claim.
