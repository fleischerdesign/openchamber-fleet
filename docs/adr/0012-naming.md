# ADR-0012: naming

**Status:** accepted

## Context

Tug's names grew from the bottom up: the protocol, the agent, the controller, the plugin, the
connector, the flake and the NixOS module each added identifiers where they were needed. Most are
right, but two spellings were used for the same idea and the boundary between them was never
written down.

- `tug-*` names a program a user runs: `tug`, `tug-agent`, `tug-connector`, `tug-iroh`.
- `openchamber-tug*` occupies a slot in someone else's namespace: the npm package, the
  OpenChamber extension id, the NixOS module and option prefix, the directories under `$XDG_*`,
  `/etc` and `/var/lib`, and the packaged files a systemd unit reads.

The split is not cosmetic. A program name is ours to choose and appears in argv, `PATH` and process
tables. A slot in a foreign namespace is a contract with that namespace's resolver, installer or
configuration schema; changing it breaks consumers even when our own code follows. The cost of a
rename is asymmetric: the program name is cheap, the namespace slot is not.

The product was named **Fleet until 0.16.0**. The 0.16.0 release is one complete rename to Tug:
the wire protocol name, ALPN, executable names, npm and extension identities, flake attributes,
NixOS options, systemd units, directories, environment variables, model-facing tools and on-disk
markers all moved. Existing installations are migrated once, in place, by `src/migrate.ts`,
`agent/src/migrate.rs` and the NixOS module's pre-start command; those modules are the only
non-historical code that still names Fleet. The protocol version stays 1.3; only its name changes.

This ADR records the rule so later additions stop guessing. It also records what is frozen after
the 0.16.0 rename, so a future cleanup does not mistake a stable wire or disk name for an
oversight.

## Decision

**Principle.** Names that identify a *program* use `tug[-<role>]`. Names that occupy a *slot in
someone else's namespace* — npm, flake attr, NixOS option, XDG directory, systemd unit files and
configured paths — use `openchamber-tug[-<role>]`.

A role is the smallest word that distinguishes the thing: `agent`, `connector`, `iroh`,
`controller`, `extension`. A role name is not repeated in the scheme (`tug-agent`, not
`tug-agent-binary`; `openchamber-tug-connector`, not `openchamber-tug-tug-connector`).

The row decides. A systemd unit is named `tug-<role>` because it starts that program, while the
files and paths the unit owns sit in the `openchamber-tug` namespace.

### Rule table

| Artifact | Scheme | State |
|---|---|---|
| Executables | `tug` (CLI), `tug-<role>` | applies; frozen since 0.16.0 |
| Rust crates / folders | package `tug-<role>`, folder `<role>/` | applies |
| npm | `openchamber-tug`; one subpath export per adapter (`/plugin`) | name and `./plugin` export frozen; a new adapter adds one subpath |
| OpenChamber extension id | `openchamber-tug` | frozen since 0.16.0 |
| Flake packages | Rust → binary name; TS distributions → role (`controller`, `extension`); `default` = controller; no internal build products | applies; the 0.16.0 attrs are frozen |
| NixOS | `nixosModules.<unit>`; options `services.openchamber-tug-<role>`; main package `package`, others `<role>Package` | module and option names frozen; `package`/`<role>Package` applies |
| systemd unit / user | `tug-<role>` | applies; frozen since 0.16.0 |
| Directories (XDG, `/etc`, `/var/lib`, `~/.cache`) | `openchamber-tug[-<role>]` | applies; paths in use are frozen |
| Markers inside Tug-owned trees | `.tug*` (normative: `<root>.tug`, `.tug-tmp-*`, `.tug-probe-*`, `.tug-upload-*`) | frozen since 0.16.0 |
| Env vars | `TUG_<NAME>` controller, `TUG_<ROLE>_<NAME>` component; new executable overrides `_PATH`; test hooks `TUG_TEST_*` | applies; the 0.16.0 names are frozen, Fleet-era names are a one-release fallback |
| Error codes | SCREAMING_SNAKE, no prefix; one registry per layer (`protocol/errors.json`, `src/errors.ts`) | applies |
| Model-facing tools | `tug_<verb>` | frozen since 0.16.0 |
| Wire identifiers | `tug.agent.v<major>`; ALPN `openchamber-tug/<stream>/<n>` | frozen since 0.16.0 |
| Release assets | `<binary>-<target-triple>`, `openchamber-tug-extension-<ver>.zip` | applies; frozen since 0.16.0 |

A new artifact takes the row that owns its namespace, not the row that owns its implementation. A
new TypeScript package that ships through npm is `openchamber-tug-<role>` even if its executable
is `tug-<role>`; a new Rust helper distributed only as a binary is `tug-<role>` even when its
crate package is also named that way.

### Grandfathered, never rename

These names are part of the 0.16.0 contract. The Fleet-era spellings were migrated once and do not
move again; the Tug spellings below are now frozen.

- **Wire protocol name `tug.agent.v1`** — it is versioned on the wire; renaming it is a protocol
  break with no functional gain, and the major is how both sides refuse.
- **ALPN `openchamber-tug/agent-stdio/1`** — selected before any application byte is exchanged,
  and deployed controllers, connectors and helpers pin the exact string.
- **`tug-agent stdio` command line** — controllers and the NixOS module spawn it; the argv is the
  deployed start contract, including its argument names.
- **Method names and `protocol/errors.json` codes** — clients branch on them; a code is a stable
  identifier in logs, tests and approvals, not a message to reword.
- **Node state `~/.local/state/tug-agent`** — it holds installed-agent identity and workspace
  data that must survive upgrades; moving it would orphan deployed state.
- **`<root>.tug/`, `.tug-*`** — these are on-disk markers and temporary prefixes; recovery,
  cleanup and eviction classify by exact bytes, so a rename is a data migration.
- **Default remote roots `~/.cache/openchamber-tug/…`** — content-addressed stores, keys and
  derived material already live there; a new path would strand them.
- **`/var/lib/openchamber-tug-connector/iroh.key`** — the connector's deployed identity; moving
  it would force every node to re-pair.
- **Controller state `$XDG_CONFIG_HOME/openchamber-tug/`, `~/.local/state/openchamber-tug/`**
  (job spool + `iroh.key`) — running jobs and transport identity survive restarts there.
- **`tug-job:`, `tug-plan-v2:`** — persisted job keys and plan-token prefixes; renaming
  invalidates outstanding jobs and plans.
- **`SUPERVISOR_PROTOCOL`** — the supervisor discovery and admission contract between versions.
- **Consumer surface: npm name and `./plugin` export, `tug` command + flags, `tug_*` tools,
  extension id, all `TUG_*` env vars** — users install, invoke, configure and branch on these;
  an env-var rename in particular fails silently (an unset variable falls back to a default), so
  there is no safe deprecation window.
- **Flake attrs `tug-agent`, `tug-iroh`, `controller`, `extension`,
  `nixosModules.tug-connector`, `services.openchamber-tug-connector.*`** — user flakes and the
  nixfiles repository evaluate them by name; a rename breaks evaluation, not one import.
- **Docs anchors: invariant IDs (I1, S1…), edge-case IDs (WS-03, SYNC-08…), ADR-0001–0011
  bodies** — cross-references and dated records; rewriting them loses the traceability the
  documents exist for. ADR-0008 and ADR-0010 keep their `v1/` paths for the same reason.

## Rejected alternatives

**Move the TypeScript to `controller/`.** `src/` is a build source root, not a name any consumer
sees; calling it `controller/` would trade a neutral word for a role that the package already
carries. It also rewrites every relative import in `src/`, `test/`, `bench/` and
`extensions/openchamber/src/`, and a tree that took the TypeScript and its `docs/` with it would
break the package's `files` entry that ships `docs` from the package root.

**Adopt a `crates/` directory and a Cargo workspace.** The agent and transport are separate Cargo
packages with separate lockfiles and separate release cadences. A workspace shares one lockfile,
so an iroh dependency bump would re-resolve the agent's graph (and vice versa), coupling a protocol
process to a transport helper for the sake of a folder name. The current layout keeps each build
independent and its lockfile meaningful.

**Split `src/protocol` into `wire/` and `sync/`.** The protocol layer is one client seam, and
`operations.ts` spans both: it composes frame calls, stream credits and the sync/exec leases in one
place. Splitting on those words would either duplicate the seam or make the two halves import each
other, and the resulting names would describe code that is not separable.

**Rename the environment variables without a fallback.** Environment variables fail silently: an
unset `TUG_AGENT_PATH` becomes the default `tug-agent` rather than an error, and an unset
`TUG_STATE_DIR` becomes the default path. A user with `FLEET_STATE_DIR` still set would silently
use a different directory. The 0.16.0 cut therefore reads the five Fleet-era overrides once, with
a warning, and keeps the new names authoritative when both are set.

**Rename the `controller` and `extension` flake attributes.** They name distributions, not
programs, and the nixfiles repository and user flakes reference them directly. The role names are
already the shortest accurate words; a rename would break evaluation and buy no clarity.

## Consequences

- A new program gets `tug[-<role>]`; a new namespace slot gets `openchamber-tug[-<role>]`. The
  next component does not need a new discussion to pick a name.
- The 0.16.0 rename changes no protocol version and no state format: the wire is still 1.3, the
  state schema is unchanged, and the one-time migration preserves inodes, replica identity and the
  connector key. It is observable in every other name.
- The Fleet-era names survive only in the migration modules, the historical ADRs and the migration
  documentation. A future change to any frozen line needs its own ADR and a migration, not a
  cleanup commit.
- Documentation can keep historical `v1/` references in ADR-0008 and ADR-0010, and current
  documents use `protocol/` and `test/integration/`.
