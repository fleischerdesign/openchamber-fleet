# ADR-0013: project self-init, identity recovery and the permission line

**Status:** accepted (0.16.1)

## Context

A project configuration file is keyed by `sha256(remote.origin.url without .git)`
(`projectIdFor`). Clones and worktrees with the same remote therefore share settings, but a
repository rename, a move between hosts, or an HTTPS/SSH spelling change makes the same checkout
look like a new project. The controller reports `CONFIG_MISSING` even though the checkout and the
host registry are intact.

Until now the only repair was a human running `tug init --host <alias> --ssh <user@host>` with a
new target, or hand-editing the XDG configuration. An agent could not recover its own session, and
a manual edit risked copying another project's roots or adopting an unmanaged replica.

At the same time, the ownership grant inside `tug_sync` was covered only by the broad `tug.sync`
approval. A user who trusts a plan/apply but wants to review a destructive ownership grant had no
separate switch.

## Decision

### Self-init

`tug_init` and `tug init` can create the project file from the **existing** host registry. They
never register, retarget or remove a host, never write into the repository, and never adopt an
existing remote replica.

The tool input is intentionally small: `requires`, `hosts`, `excludes` and `from`. There is no
`ssh`, `node`, `root`, `name`, `scope`, `force`, `directory` or `workspace` property. A tool call
acts only on the calling session's directory (ADR-0004).

When the project file is missing, the source of the new settings is, in order:

1. `from`: a previous remote URL or a 32-hex project id. Its parsed project settings are copied to
   the new id; the source file is never moved or deleted. A name-scoped source is refused by the
   tool; the CLI may copy it with `--force`, and the new file is still `scope: "checkout"`.
2. An **equivalent remote spelling** of the current `remote.origin.url`. The candidate spellings
   are `https://H/P`, `https://H/P.git`, `git@H:P`, `git@H:P.git`,
   `ssh://git@H[:22]/P` and `ssh://git@H[:22]/P.git`. Each is hashed the way `projectIdFor`
   hashes. Exactly one existing project file is copied; more than one is an error that lists the
   ids, and none falls through to a fresh project.
3. A fresh project. It is created **only** with an explicit `excludes` argument; `[]` is allowed.
   Tug never invents an empty or default exclude list for a project the user did not describe.

The written file uses only v1 keys: `scope: "checkout"`, `name` from `defaultWorkspaceName`,
copied or explicit `hosts`/`requires`/`excludes`/`env`/`shell`, and no `roots` or `rootBase`. A
project may follow the whole registry; an explicit host list or `requires` narrows the selection,
and an unknown alias or tag is an error. The host registry, including its bytes and mode, is
untouched.

Creation is exclusive: a temporary file is written with mode `0600` and `link()`ed into place.
Two concurrent calls produce one creator and one `created: false`. An existing target is returned
with its resolved configuration, writes nothing and asks for no permission.

The operation refuses a legacy `tug.json` (the CLI migration is the explicit path) and an
OpenChamber internal chat directory (use scratch or open a project). There is no `--adopt`.

### Identity rule

The canonical identity remains the hash of the exact remote spelling. Equivalent spellings are a
recovery aid, not a merge and not a global repository identity. Tug never writes a second project
file for the same checkout, and a copied project does not inherit per-host replica roots from the
old identity: the checkout identity (`projectId` + canonical root) already separates replicas, and
the old roots may belong to another machine or directory.

A rename is a new identity. If the previous project is still needed, `from` names it; if it is not,
the fresh path requires the excludes. Team-wide identity sharing remains the explicit
`scope: "name"` opt-in on the CLI.

### Permission line

`tug_init` asks for the dedicated `tug.init` action with a descriptor containing `projectId`, the
canonical `workspaceRoot`, `projectFile`, `source` (`fresh`, `equivalent-remote` or `from`), the
source id when applicable, `scope`, `followsRegistry`, selected hosts as
`{alias, endpointIdentity}`, `requires`, `excludes`, environment variable names only, and
`rootBase: null`. A denied question writes no file. An existing project asks for no permission.

The permission model is split by capability:

- **Policy-driven tools** have keys an OpenCode policy can allow or ask for: `tug.init`, `tug.sync`,
  `tug.own`, `tug.run`, `tug.exec`, `tug.recover`, `tug.job.cancel` and `tug.gc`.
- **Human-only operations** have no model-facing key: adding, retargeting or removing a host;
  changing host `allow` or pool limits; `--adopt`; `--accept-root`; `tug default`; and the
  `scope: "name"` / `--force` identity overrides. They are performed by the operator in the CLI or
  the panel.

A trusted user can set `permissionDefaultMode: auto` or explicit allow rules for the policy-driven
keys. A strict user keeps the asks; in particular, allowing `tug.sync` no longer implies allowing
the ownership grant.

`tug_sync` with `grantOwnership: true` still asks `tug.sync` first. Before asking `tug.own`, it
runs a read-only plan through the same connection and passes the plan's `matcherDigest`,
`foreignDigest`, foreign count, sample paths, replica id and plan token in the `tug.own` descriptor.
The apply reuses that plan token, so the grant is bound to the ownership set the user saw. A denied
`tug.own` therefore blocks the grant before any replica is created, adopted or modified.

## Consequences

- An agent can repair a renamed repository from its own session without a human `tug init` and
  without touching the host registry or the repository.
- `CONFIG_MISSING` remains the honest result when no source exists and the caller did not state
  the excludes. The error names `tug_init` and the CLI alternative.
- A user can trust routine sync/apply while still reviewing every ownership grant.
- The identity remains per spelling; the recovery path is explicit and local. There is no silent
  global identity, no repository file and no automatic adoption.

## Alternatives rejected

- **Hash only the normalized repository path regardless of host.** It would merge unrelated
  forges and break the existing per-remote settings model.
- **Copy every key from the source, including `roots` and `rootBase`.** A root recorded for one
  machine or checkout is not a safe default for another.
- **Let the tool register a host.** A model-facing tool must not change the machine trust
  registry; that stays a human decision.
- **Default the excludes to `[]`.** It would silently replicate a tree the user never described.
- **Treat `grantOwnership` as part of `tug.sync`.** A broad execution approval is not consent to
  delete or overwrite foreign paths.
