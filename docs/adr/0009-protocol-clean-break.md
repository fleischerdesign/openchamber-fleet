# ADR-0009: protocol 1.3 clean break

**Status:** accepted

## Context

0.12 carried several sync behaviors behind one wire minor: the legacy `workspace.lease`, a
`claim` contract that verified but never classified, and an `invariant` contract that swept. The
controller chose among them by probing capabilities and reconnecting. That compatibility surface
caused two classes of failure:

- the fallback paths were not equivalent, so a 0.12 controller could take a destructive path the
  invariant was designed to prevent (a foreign file replaced by a managed directory without a
  grant);
- every new correctness rule had to be duplicated or branched for the plain and lease contracts,
  and old journals encoded assumptions the new engine no longer holds.

The product has one sync semantics: the source is authoritative, foreign paths need consent, the
tree converges on resume and crashes are recovered forward. There is no user need for a second
contract.

## Decision

Protocol 1.3 is a clean break.

- Controller and agent are upgraded together. Controller minor 3 is pinned exactly on both sides:
  any other minor is `UNSUPPORTED_PROTOCOL` after exactly one connection; a pre-1.3 agent is
  refused at handshake. There is no probe, no reconnect, no controller-side matcher and no contract
  switch.
- `replica.claim` always requires the compiled matcher and the raw excludes; every transaction
  classifies ownership, enforces the grant and sweeps. `sync.begin` and `exec.start` require a
  claim id; `leaseId` is refused.
- `workspace.lease` survives only as the admin/recovery lock used by `sync.recover`/`sync.abort`
  on one orphan journal.
- The policy is excludes only. `preserve` and `deleteManaged` are removed from the wire and from
  the engine. A pre-0.13 state file that still contains them is ignored when it loads.
- `state.json` compatibility is data-only: a file without `origin`/`ownership` loads as adopted,
  and the next commit records the root identity. There is no conversion step.
- Journal compatibility is refused. A journal below `schema:2`, without `matcherDigest`, or above
  `schema:2` is `STATE_TOO_OLD`/`STATE_TOO_NEW` on open/recover. It is never resumed, wiped or
  deleted. The agent reports the workspace and the recovery hint: finish or abort a pre-0.13
  journal with 0.12 before upgrading, upgrade the agent for a newer one, or remove the workspace
  state and re-adopt the root deliberately.
- A schema-2 journal carries `pre`, the object identity of every planned path at the `applying`
  record: `(type, dev, ino, birthNs?, size, mtimeNs)` for a file or symlink and
  `(type, dev, ino, birthNs?)` for a directory. ctime, the link count, the mode and atime are never
  part of it, because Fleet's own unlink or rename of one hardlink changes the ctime of the other
  link and a directory's ctime changes whenever a child changes. The field is additive and
  defaulted: a journal from an earlier unreleased 0.13 build has no `pre` and resumes as "no
  recorded object" — it writes absent paths, finishes paths that already equal the desired entry,
  blocks planned paths that must hold an entry, and skips deletes. It never deletes on an
  unrecorded identity. A desired directory Fleet creates or recreates (an add, a mode update, a
  transition to a directory, or an absent directory/directory overwrite) is adopted only when the
  directory check holds; it is never deleted, no third-party child is touched, and without a birth
  time its identity falls back to `(dev, ino)`. The recorded `pre` identity is required only for a
  granted directory/directory overwrite and for a delete decision; adoption does not use it, so a
  directory Fleet itself recreated after a crash is not blocked.
- Derived replicas follow the same rule: a pre-0.13 or newer journal, a root mismatch, a blocked
  mandatory removal and unloadable authoritative state are errors, not damage, and are never
  wiped. A replica with such state keeps its pool slot. Protocol 1.3 has no `replica.evict` RPC
  (that belongs to a later slice), so the actual removal path is the opportunistic idle sweep at
  claim time: a free derived replica older than `replicaIdleHours`/`idleMs` is renamed to
  `<root>.fleet/trash/<id>-<timestamp>` and deleted. The sweep first checks the recorded
  `rootIdentity` against the object at the root and the retention rules above; a journal,
  unloadable state, a different or unreadable root is skipped and nothing is deleted. A root without
  state may hold a third party's data, and a root without a recorded birth time is never deleted
  automatically. A human's 1.3 removal path is to resolve the cause, or to move the authoritative
  files aside deliberately: for a derived replica move `<root>.fleet/replicas/<k>` aside and then
  remove `<stateRoot>/<ws>/replicas/<k>/`; for replica 0 move `journal.json`, `state.json` and
  `manifest.json` aside, keep the store, plan, and adopt only if the preview is acceptable.

## One-way upgrade

1. Stop fleet work on the host.
2. With 0.12, finish or abort every journal (`fleet recover`), or remove the workspace state and
   re-adopt if the tree is expendable.
3. Upgrade controller and agent together.
4. Start work. Existing adopted trees keep their managed set; paths that appear later need a grant
   as before.

`fleet init` is the only configuration migration path. There is no runtime `fleet.json`
compatibility mode in 1.3; the config migration is a separate follow-up.

## Consequences

- A mixed 0.12/0.13 pair fails immediately and visibly instead of staging a journal under two
  contracts.
- Old state data remains usable; old journals require an explicit 0.12 recovery or removal.
- There is one apply engine and one set of tests. The migration suite proves the refusals and the
  data-only state load; it does not assert compatibility.
- A future breaking change must take the same shape: a minor bump, an explicit refusal, and a
  documented one-way path.
