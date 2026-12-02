# ADR-0012: naming

**Status:** accepted

## Context

Fleet's names grew from the bottom up: the protocol, the agent, the controller, the plugin, the
connector, the flake and the NixOS module each added identifiers where they were needed. Most are
right, but two spellings are used for the same idea and the boundary between them was never
written down.

- `fleet-*` names a program a user runs: `fleet`, `fleet-agent`, `fleet-connector`, `fleet-iroh`.
- `openchamber-fleet*` occupies a slot in someone else's namespace: the npm package, the
  OpenChamber extension id, the NixOS module and option prefix, the directories under `$XDG_*`,
  `/etc` and `/var/lib`, and the packaged files a systemd unit reads.

The split is not cosmetic. A program name is ours to choose and appears in argv, `PATH` and process
tables. A slot in a foreign namespace is a contract with that namespace's resolver, installer or
configuration schema; changing it breaks consumers even when our own code follows. The cost of a
rename is asymmetric: the program name is cheap, the namespace slot is not.

This ADR records the rule so later additions stop guessing. It also records what is already
deployed and therefore frozen, so a future cleanup does not mistake a stable wire or disk name for
an oversight. The 0.16.0 cut applies it only internally (the controller's versioned source
directory becomes `src/protocol`, the end-to-end tests move to `test/integration`, and the
in-process job registry file becomes `src/plugin/in-process-jobs.ts`) and to the flake surface; no
wire, npm, extension, NixOS or on-disk name changes.

## Decision

**Principle.** Names that identify a *program* use `fleet[-<role>]`. Names that occupy a *slot in
someone else's namespace* — npm, flake attr, NixOS option, XDG directory, systemd unit files and
configured paths — use `openchamber-fleet[-<role>]`.

A role is the smallest word that distinguishes the thing: `agent`, `connector`, `iroh`,
`controller`, `extension`. A role name is not repeated in the scheme (`fleet-agent`, not
`fleet-agent-binary`; `openchamber-fleet-connector`, not `openchamber-fleet-fleet-connector`).

The row decides. A systemd unit is named `fleet-<role>` because it starts that program, while the
files and paths the unit owns sit in the `openchamber-fleet` namespace.

### Rule table

| Artifact | Scheme | State |
|---|---|---|
| Executables | `fleet` (CLI), `fleet-<role>` | applies; `fleet` is grandfathered |
| Rust crates / folders | package `fleet-<role>`, folder `<role>/` | applies |
| npm | `openchamber-fleet`; one subpath export per adapter (`/plugin`) | name and `./plugin` export grandfathered; a new adapter adds one subpath |
| OpenChamber extension id | `openchamber-fleet` | grandfathered |
| Flake packages | Rust → binary name; TS distributions → role (`controller`, `extension`); `default` = controller; no internal build products | applies; the existing attrs are grandfathered |
| NixOS | `nixosModules.<unit>`; options `services.openchamber-fleet-<role>`; main package `package`, others `<role>Package` | module and option names grandfathered; `package`/`<role>Package` applies |
| systemd unit / user | `fleet-<role>` | applies |
| Directories (XDG, `/etc`, `/var/lib`, `~/.cache`) | `openchamber-fleet[-<role>]` | applies; paths already in use are grandfathered |
| Markers inside Fleet-owned trees | `.fleet*` (normative: `<root>.fleet`, `.fleet-tmp-*`, `.fleet-probe-*`, `.fleet-upload-*`) | frozen |
| Env vars | `FLEET_<NAME>` controller, `FLEET_<ROLE>_<NAME>` component; new executable overrides `_PATH`; test hooks `FLEET_TEST_*` | applies to new names; existing `FLEET_*` grandfathered |
| Error codes | SCREAMING_SNAKE, no prefix; one registry per layer (`protocol/errors.json`, `src/errors.ts`) | applies |
| Model-facing tools | `fleet_<verb>` | grandfathered |
| Wire identifiers | `fleet.agent.v<major>`; ALPN `openchamber-fleet/<stream>/<n>` (frozen) | frozen |
| Release assets | `<binary>-<target-triple>`, `openchamber-fleet-extension-<ver>.zip` | applies |

A new artifact takes the row that owns its namespace, not the row that owns its implementation. A
new TypeScript package that ships through npm is `openchamber-fleet-<role>` even if its executable
is `fleet-<role>`; a new Rust helper distributed only as a binary is `fleet-<role>` even when its
crate package is also named that way.

### Grandfathered, never rename

These names are part of a deployed contract. Each line gives the reason it cannot move without
breaking something a user already has.

- **Wire protocol name `fleet.agent.v1`** — it is versioned on the wire; renaming it is a protocol
  break with no functional gain, and the major is how both sides refuse.
- **ALPN `openchamber-fleet/agent-stdio/1`** — selected before any application byte is exchanged,
  and deployed controllers, connectors and helpers pin the exact string.
- **`fleet-agent stdio` command line** — controllers and the NixOS module spawn it; the argv is the
  deployed start contract, including its argument names.
- **Method names and `protocol/errors.json` codes** — clients branch on them; a code is a stable
  identifier in logs, tests and approvals, not a message to reword.
- **Node state `~/.local/state/fleet-agent`** — it holds installed-agent identity and workspace
  data that must survive upgrades; moving it would orphan deployed state.
- **`<root>.fleet/`, `.fleet-*`** — these are on-disk markers and temporary prefixes; recovery,
  cleanup and eviction classify by exact bytes, so a rename is a data migration.
- **Default remote roots `~/.cache/openchamber-fleet/…`** — content-addressed stores, keys and
  derived material already live there; a new path would strand them.
- **`/var/lib/openchamber-fleet-connector/iroh.key`** — the connector's deployed identity; moving
  it would force every node to re-pair.
- **Controller state `$XDG_CONFIG_HOME/openchamber-fleet/`, `~/.local/state/openchamber-fleet/`**
  (job spool + `iroh.key`) — running jobs and transport identity survive restarts there.
- **`fleet-job:`, `fleet-plan-v2:`** — persisted job keys and plan-token prefixes; renaming
  invalidates outstanding jobs and plans.
- **`SUPERVISOR_PROTOCOL`** — the supervisor discovery and admission contract between versions.
- **Consumer surface: npm name and `./plugin` export, `fleet` command + flags, `fleet_*` tools,
  extension id, all `FLEET_*` env vars** — users install, invoke, configure and branch on these;
  an env-var rename in particular fails silently (an unset variable falls back to a default), so
  there is no safe deprecation window.
- **Flake attrs `fleet-agent`, `fleet-iroh`, `controller`, `extension`,
  `nixosModules.fleet-connector`, `services.openchamber-fleet-connector.*`** — user flakes and the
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

**Rename environment variables to the new scheme.** Environment variables fail silently: an
unset `FLEET_AGENT_PATH` becomes the default `fleet-agent` rather than an error, and an unset
`FLEET_STATE_DIR` becomes the grandfathered path. Deployed shells, CI, supervisor units and the
NixOS module already set the old names, and no runtime can tell a deliberate old name from a
missing one. New variables follow the scheme; existing ones stay.

**Rename the `controller` and `extension` flake attributes.** They name distributions, not
programs, and the nixfiles repository and user flakes reference them directly. The role names are
already the shortest accurate words; a rename would break evaluation and buy no clarity.

## Consequences

- A new program gets `fleet[-<role>]`; a new namespace slot gets `openchamber-fleet[-<role>]`. The
  next component does not need a new discussion to pick a name.
- The 0.16.0 internal rename changes no public API, wire byte, disk path or consumer name; it ends
  the versioned source directory and the ambiguous `jobs.ts` name inside `src/`.
- The frozen list is normative. A future change to any line in it needs its own ADR and a
  migration, not a cleanup commit.
- Documentation can keep historical `v1/` references in ADR-0008 and ADR-0010, and current
  documents use `protocol/` and `test/integration/`.
