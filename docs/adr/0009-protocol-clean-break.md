# ADR-0009: protocol 1.3 clean break

**Status:** accepted

## Context

0.12 carried several sync behaviors behind one wire minor: the 0.12 `workspace.lease` sync path, a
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
- `rootIdentity` compares as `Same` (dev+ino and a birth time equal or missing on one side),
  `Renumbered` (same ino and recorded births, different dev; accepted and the next commit records
  the new dev), `Unverifiable` (retained `ROOT_MISMATCH` with `reaccept:true` and a consent digest)
  or `Replaced` (different recorded births; never re-accepted). A missing/symlinked root is
  `Missing` and also never re-accepted. Consent is explicit through `replica.claim acceptRoot`
  (with `prefer` naming the replica) or `workspace.lease acceptRoot` for replica 0; it rewrites a
  schema-3 journal's root identity, sets its `ownershipGrant` to null in the same write, and remaps
  `pre[].dev` first, then writes `rootIdentity`=current, `origin:"adopted"`, `ownership:null`. A
  resumed transaction cannot restore the previous root's grant, and the next commit starts from
  `ownership:null`; it needs a fresh grant only when foreign paths are present. A wrong digest is
  `PLAN_STALE`.
- Journal compatibility is refused. A journal below `schema:3`, without `matcherDigest`, or above
  `schema:3` is `STATE_TOO_OLD`/`STATE_TOO_NEW` on open/recover. It is never resumed, wiped or
  deleted. Finish it with the agent that wrote it or move it aside deliberately per SPEC 7.7. A
  schema-3 `applying` journal without `rootIdentity` is `STORE_CORRUPT`.
- A schema-3 journal carries `pre`, the object identity of every planned path at the `applying`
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
- Derived replicas follow the same rule: a journal from another schema, a blocked mandatory removal,
  unloadable authoritative state, and a root identity that is `Replaced` or `Missing` are errors,
  not damage, and are never wiped; `Unverifiable` is retained and offers consent. A replica with
  such state keeps its pool slot. Protocol 1.3 keeps the opportunistic idle sweep at claim time and
  adds `replica.evict` for one derived replica: a dry run by default, the same observability and
  ownership proof, and no force path. A created root is renamed to
  `<root>.fleet/trash/<id>-<timestamp>` and deleted; an adopted or weak-identity root is retained
  and reported. The sweep first checks the recorded `rootIdentity` against the object at the root
  and the retention rules above; a journal, unloadable state, or an `Unverifiable`, `Replaced` or
  `Missing` root is skipped and nothing is deleted; `Renumbered` is accepted. A root without state
  may hold a third party's data, and a root without a recorded birth time is never deleted
  automatically. A human's 1.3 removal path is to resolve the cause, or to move the authoritative
  files aside deliberately: for a derived replica move `<root>.fleet/replicas/<k>` aside and move
  `<stateRoot>/<ws>/replicas/<k>/` aside too; never delete either. For replica 0 move `journal.json`,
  `state.json` and `manifest.json` aside, keep the store, plan, and adopt only if the preview is
  acceptable.

## One-way upgrade

1. Stop fleet work on the host.
2. With 0.12, finish or abort every journal (`fleet recover`), or move the journal and state aside
   deliberately per SPEC 7.7. Re-adoption is a separate, explicit step.
3. Upgrade controller and agent together.
4. Start work. Existing adopted trees keep their managed set; paths that appear later need a grant
   as before.

`fleet init` is the only configuration migration path. There is no runtime `fleet.json`
compatibility mode in 1.3; the config migration is a separate follow-up.

## A2 administrative follow-up

The controller-side `derived` configuration mode is gone: a project without a project file is
`CONFIG_MISSING` and `fleet init` is required. Protocol 1.3 keeps the same version and capability
names and adds the admin methods `workspace.list` and `workspace.remove`; scratch roots carry a
`scratch.json` bookkeeping entry so they can be listed and removed without becoming managed state.

## Consequences

- A mixed 0.12/0.13 pair fails immediately and visibly instead of staging a journal under two
  contracts.
- Old state data remains usable; old journals require an explicit 0.12 recovery or a deliberate
  move-aside per SPEC 7.7.
- There is one apply engine and one set of tests. The migration suite proves the refusals and the
  data-only state load; it does not assert compatibility.
- A future breaking change must take the same shape: a minor bump, an explicit refusal, and a
  documented one-way path.
