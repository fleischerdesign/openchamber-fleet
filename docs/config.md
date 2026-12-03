# Configuration

Tug keeps machine definitions and project settings separate:

```text
$XDG_CONFIG_HOME/tug/
  hosts.json                 # machines: SSH or iroh targets and tags, shared by projects
  workspaces/<project-id>.json   # project requirements, roots and excludes
  defaults.json              # optional: project used by projectless chats
```

`XDG_CONFIG_HOME` defaults to `~/.config`. `TUG_CONFIG_DIR` or `--config-dir` can override the
root. Nothing is written to the repository.

## Host registry

`hosts.json` contains connection data only. A host is reusable across projects.

```json
{
  "version": 1,
  "hosts": {
    "workstation": { "ssh": "philipp@10.10.100.20", "port": 22, "tags": ["linux", "gpu"] },
    "notebook": { "ssh": "philipp@10.10.100.30" }
  }
}
```

| Key | Type | Meaning |
|---|---|---|
| `version` | `1` | configuration format |
| `hosts.<alias>.ssh` | `user@host` | required for an SSH entry; absent when `transport` is used |
| `hosts.<alias>.port` | integer | SSH only; default 22 |
| `hosts.<alias>.transport` | object | iroh endpoint; mutually exclusive with `ssh`/`port`, see below |
| `hosts.<alias>.tags` | string[] | optional capabilities such as `linux`, `gpu`, `large`; lowercase identifiers, at most 20 |
| `hosts.<alias>.allow` | string[] | optional operations: `workspace`, `scratch`, `transfer`; omitted means all, an explicit empty array denies all |
| `hosts.<alias>.maxReplicas` | integer | optional pool size, 1–16, default 4; a larger value is a configuration error, never clamped |
| `hosts.<alias>.replicaIdleHours` | integer | optional idle eviction age for derived replicas, 1–8760, default 168 (7 days) |

Tags are how an agent selects a machine without a UI choice: `tug_hosts` lists them, and
`tug_run` accepts `host: "auto"` plus required tags. They describe capability; they are not
authorization. `allow` is controller-side policy: a host can be scratch-only or transfer-only
without becoming a sync target. The operations are independent: `workspace` covers sync, status and
workspace execution; `scratch` covers scratch execution/status; `transfer` covers upload and
download. A host that may only receive files therefore needs `transfer`, while a scratch-only host
needs `scratch` and, for uploads, `transfer`. It is not a sandbox — an allowed `exec` still runs with
the remote user's full rights. Omitting `allow` keeps the compatibility default of every operation; an
explicit empty array denies every operation.

The registry must define at least one host. Unknown keys are an error. File mode is `0600`.
`maxReplicas` and `replicaIdleHours` are the defaults every controller claim carries to
`replica.claim`; a legacy `tug.json` may set them on a host entry too. `maxReplicas` is a hard
bound: values above 16 are rejected, never silently reduced. `replicaIdleHours` is the default
eviction age; a caller may override it per claim (`idleMs`). Eviction is opportunistic at claim
time, never a background timer: idle counts from the last recorded claim or release, held replicas
and replica 0 are skipped, and an evicted replica tree (including untracked files) is removed. If
the agent is killed before it records a release, the claim time remains the last record, so the
replica can become eligible sooner than a full idle period after the job ended; a dropped transport
connection ends in EOF and records the release normally. Replicas above a lowered cap are evicted
by the same claim-time sweep. Leftover trash from an interrupted sweep is reclaimed by a later
sweep. Reusing an existing registry
alias in a legacy file keeps the registry's policy unless the legacy entry names its own value.

### iroh endpoints

A host can use the iroh QUIC transport instead of SSH. The entry carries a `transport` object and
must not also carry `ssh` or `port`; a mixed entry is a configuration error.

```json
{
  "version": 1,
  "hosts": {
    "edge": {
      "transport": {
        "kind": "iroh",
        "nodeId": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "relay": "https://relay.example/",
        "addrs": ["203.0.113.7:41641", "[2001:db8::7]:41641"]
      },
      "tags": ["linux"],
      "allow": ["workspace", "transfer"],
      "maxReplicas": 4,
      "replicaIdleHours": 168
    },
    "direct": {
      "transport": {
        "kind": "iroh",
        "nodeId": "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
        "relay": "disabled",
        "addrs": ["203.0.113.7:41641"]
      }
    }
  }
}
```

| Key | Type | Meaning |
|---|---|---|
| `hosts.<alias>.transport.kind` | `"iroh"` | required when `ssh` is absent; the only other kind is the SSH shorthand |
| `hosts.<alias>.transport.nodeId` | 64 hex characters | required endpoint id; input is lowercased, anything else is rejected |
| `hosts.<alias>.transport.relay` | `n0` \| `disabled` \| http(s) URL | optional; default `n0`. `disabled` means no relay and no discovery, direct UDP only |
| `hosts.<alias>.transport.addrs` | string[] | optional direct UDP hints, `ip:port` with IPv4 or bracketed IPv6 |

`nodeId` is the endpoint identity: plan tokens, supervisor admission and endpoint-bound approvals
use `iroh:<nodeId>`. `relay` and `addrs` are routing hints only; changing them never invalidates a
plan token or an admission key. The legacy `tug.json` remains SSH-only and rejects a `transport`
entry. A host that changes between SSH and iroh is a different target and needs `tug init --force`.

The controller runs a per-session `tug-iroh` helper that bridges one QUIC stream to the agent's
stdio. Resolve it from `TUG_IROH_BIN` (a relative value is resolved against the working
directory), otherwise from `tug-iroh` on `PATH`; there is no SSH fallback. The controller key is
`TUG_IROH_KEY`, otherwise `<TUG_STATE_DIR or ~/.local/state/tug>/iroh.key`.

```bash
tug init --host edge --node 0123…cdef --relay disabled --addr 203.0.113.7:41641
tug init --host edge --node 0123…cdef --tag linux --root /srv/tug
```

The host-registration form of `tug init` accepts either `--ssh`/`--port` or
`--node`/`--relay`/`--addr`, never both. `--addr` may be repeated; `--workspace-file` remains the
legacy SSH-only form. The self-init form (`--host <existing alias>` without a target, or
`--requires`/`--from`/`--excludes`) is described under project identity below.

## Project configuration

Machines belong to the host registry, not to a project. A project describes what it needs and owns
its excludes and optional replica-root overrides.

A project file is **required**. Without one the controller reports `CONFIG_MISSING` (the wire code
is `CONFIG_MISSING`); run `tug init` in the project or call the `tug_init` tool. There is no
synthesized project and no default exclude list. The panel's editor view is the exception: it opens
a default project form with the existing host registry so the first save can create the project
file without dropping hosts other projects use.

`tug init` and `tug_init` write `workspaces/<project-id>.json` and never the repository. A fresh
project with no legacy configuration and no existing host registry keeps the plain `name` scope. A
project initialized over an existing host registry, or with
`--scope checkout`, stores `scope: "checkout"`: the settings file is shared by clones, but each
checkout computes its own workspace id and root. That id is
`defaultWorkspaceName + "-" + first 10 hex characters of SHA-256(projectId + NUL + canonical root)`,
the same identity the removed derived view used, so existing state is found again. `--scope name`
is the explicit opt-in to one shared replica id across checkouts. An existing explicit scope is
preserved; a later panel save cannot silently switch it. The panel's save path creates the project
file when it is missing.

`tug init --host <existing-alias>` (without `--ssh`/`--node`), `--requires`, `--from` and
`--excludes` are the self-init form. It selects from the existing host registry, writes no
`hosts.json` and never adopts a replica. The `tug_init` tool exposes the same selection as
`requires`, `hosts`, `excludes` and `from`; it has no `ssh`/`node`/`root`/`name`/`scope`/`force`/
`directory` property.

```json
{
  "version": 1,
  "name": "my-project",
  "requires": ["linux"],
  "roots": {
    "notebook": "/home/philipp/replicas/my-project"
  },
  "excludes": ["target/", "node_modules/", ".direnv/"],
  "env": {},
  "shell": "bash"
}
```

| Key | Type | Meaning |
|---|---|---|
| `name` | `^[a-z0-9][a-z0-9._-]*$` | display/name identity; a name-scoped file also uses it as replica id |
| `scope` | `name` \| `checkout` | optional; `checkout` keeps replica id per working tree while settings stay shared |
| `hosts` | string[] | optional allowlist; omitted means every host in the registry |
| `requires` | string[] | optional capabilities; a host must carry every listed tag |
| `roots` | object | optional per-host replica roots; under `checkout` scope each value is a **base** and the checkout workspace id is appended |
| `excludes` | string[] | baseline rsync-compatible patterns |
| `env` | object | environment variables passed to remote commands |
| `shell` | string | `bash`, `sh`, `dash` or `zsh` |

Host selection is the intersection of the two optional filters:

1. Start with `hosts` when present, otherwise with every registry host.
2. Keep only hosts that carry every tag in `requires`.
3. At least one host must remain.

`hosts` is an escape hatch, not the normal way to describe a project. It is useful when a project
must run on one specific machine. An explicit alias must exist in the registry and must satisfy
`requires`; an empty array is an error (omit the key to use every host). `roots` may only name a
host that survives the selection. `requires` is the preferred restriction: it says what the work
needs, so a machine added later with the same tags becomes eligible without editing the project.

`tug init` registers the machine globally and writes no `hosts` allowlist for a new project, so
the project follows the registry. Migrating a legacy `tug.json` preserves its explicit host list,
and `tug init` in a project that already has an allowlist adds the named machine to it.

Adding a host to the registry extends every project without an allowlist; a project with one is
unchanged. Removing a host is refused while another project names it in `hosts` or `roots`;
implicit projects simply follow the remaining registry. Changing a tag is a global capability
change: a project whose `requires` no longer matches any host fails with an error naming the
missing tags.

Unknown keys are an error.

## Project identity

The project settings file is keyed by `sha256(remote.origin.url without .git)`, so clones and
worktrees share the same local project settings. Without a git remote, the canonical workspace path
is used. Moving a non-git directory therefore creates a new settings identity. A checkout-scoped
workspace id also includes the canonical checkout path, so two checkouts never share a replica by
accident. A file written by the panel, `tug init` or `tug_init` over an existing host registry
records `scope: "checkout"` and keeps that guarantee. An explicit `tug init --scope name` file uses
its `name` and remains opt-in sharing.

The remote URL is a grouping heuristic, not a global repository identity: SSH and HTTPS spellings of
the same repository do not share settings, and identical relative URLs can collide. A change to
`origin` changes the settings identity; a move with the same `origin` keeps the settings but not the
checkout-scoped workspace id.

### Self-init and recovery

`tug_init` (and `tug init` with an existing alias, or `--from`/`--requires`/`--excludes`) creates
the missing project file from the local host registry. It never writes the repository, never
changes `hosts.json` and never adopts an unmanaged replica. The sources are, in order:

1. `from`: a previous remote URL or a 32-hex project id. Its settings are copied to the new project
   id; the source is never moved or deleted. A name-scoped source is refused by the tool; the CLI
   may copy it with `--force`.
2. An equivalent spelling of the current `remote.origin.url`: `https://H/P`, `https://H/P.git`,
   `git@H:P`, `git@H:P.git`, `ssh://git@H[:22]/P` and `ssh://git@H[:22]/P.git`. Exactly one
   existing project file is copied. More than one is refused with the ids listed.
3. A fresh project. It is created only with an explicit `excludes` list (`[]` is allowed); Tug
   never invents a default.

The new file is always `scope: "checkout"`, named from the checkout directory, and carries no
`roots` or `rootBase`. A copied project keeps its requirements, host filter, excludes, environment
and shell; per-host replica roots belong to the old identity and are not inherited. The host list
is the explicit `hosts`/`requires` selection when given, otherwise the project follows the whole
registry. An unknown alias or tag is an error. The create is exclusive: mode `0600`, a temporary
file linked into place, and concurrent calls produce one `created: true` and one `created: false`.

The tool asks for the dedicated `tug.init` permission before writing; a denial leaves no file. An
existing project file is returned unchanged and asks for no permission. A legacy `tug.json` is
refused and points to the CLI migration; an OpenChamber internal chat directory is refused and
points to scratch.

Use `--scope name` when a team intentionally wants one identity across checkouts. That remains a
human-only CLI decision, as do host registration, retargeting, `allow`/pool limits, `--adopt`,
`--accept-root`, `tug default` and `--force`.

## Default workspace for projectless chats

OpenChamber can open a chat without a project. Its location is then an internal chat-data
directory, not a repository. Tug uses `defaults.json` for that case:

```json
{
  "version": 1,
  "directory": "/home/philipp/dev/nixfiles"
}
```

```bash
tug default /home/philipp/dev/nixfiles   # set it
tug default                              # show it
tug default --clear                      # remove it
```

The default is a real project directory; Tug loads that project's normal split configuration.
It is consulted **only** for OpenChamber internal chat directories. A real project without Tug
configuration is `CONFIG_MISSING` until `tug init` or `tug_init`; it never borrows another project.
`tug_hosts` and `tug_jobs` also work in a projectless chat without a default.

`tug.json` is not part of this. It remains a legacy fallback for old checkouts and is never
written by `tug init`.

## Scratch and ad-hoc transfers

A projectless chat can run without any workspace by selecting an explicit scratch target. Scratch is
a private remote directory per session, not a replica:

```text
~/.cache/tug/scratch/<session-hash>
```

It has no source tree and no normal sync lifecycle. On a replica-pool agent it is registered with
`workspace.open {unmanaged:true}`, so it has no state directory, manifest or journal; an old agent
keeps the previous managed empty-workspace registration. If a pre-0.13 agent created managed state
for the same `scratch-` id and root, the first unmanaged open converts it once by renaming the state
directory to `<id>.managed-legacy` and removing its `state.json` marker. A non-scratch id is never
converted. Upload a file into scratch, run a command there, then download the result. The same `scratch` id is stable for the session. A command may still access absolute paths
such as `/tmp`; scratch is the safe default working directory, not a sandbox. The agent's
`transfer.put` is a root-relative file write; "uploads only into scratch" is enforced by the CLI and
plugin, not by a separate agent identity. Scratch persists until its directory and agent state are
removed; there is no automatic quota or garbage collection in this release.

```text
tug upload ./report.md --host workstation --to report.md
tug run --scratch --host workstation -- python report.py
tug download result.json --host workstation --dest ./result.json --scratch
```

Transfers are limited to one regular file. Directories, symlinks, devices, FIFOs and sockets are
refused. Each transfer verifies a SHA-256 digest, writes atomically, does not overwrite by default,
and streams in bounded memory. Uploads are accepted only for scratch; downloads can read scratch or
an existing replica. A workspace read names one replica: pass `replicaId`/`--replica`, or let the
controller use the only replica. With more than one replica and no id the read is refused with
`REPLICA_REQUIRED` and the replica list instead of silently reading replica 0. A transfer into a replica root is outside the sync manifest and therefore not
tracked by the next workspace sync.

The workspace's `status`, `sync plan`, `sync inspect`/recovery inspection and `fetch` paths are
read-only. A plan is a read-only preview, works even before the first apply, and never writes a
transaction journal. On a host without a replica these paths report that it does not exist; they
never create a root or a state entry. `sync apply`, an upload and an explicit `run` create the
replica.

## Resolution order

1. `--config <file>` (legacy full configuration)
2. `TUG_CONFIG` (legacy full configuration)
3. the split project configuration above
4. `tug.json` in the workspace (legacy full configuration, until a split project config exists)
5. for an OpenChamber internal chat directory only: the default project from `defaults.json`

The legacy shape is accepted for migration:

```json
{
  "name": "my-project",
  "hosts": {
    "workstation": {
      "ssh": "philipp@10.10.100.20",
      "port": 22,
      "root": "/home/philipp/replicas/my-project"
    }
  },
  "excludes": ["target/"]
}
```

`tug init` writes the split format. When a legacy `tug.json` exists and no split project
configuration does, it migrates instead of replacing: the name, hosts, replica roots, excludes,
environment and shell are preserved. Selecting an alias that already exists in the shared registry
only adds it to the project; `--force` replaces its SSH target but preserves an existing
`allow` list. A legacy alias also inherits the shared allowlist when one exists; if the legacy file
names a different SSH target than the shared registry, loading refuses until `tug init --force`
migrates the conflict. `tug init --workspace-file` is the
explicit opt-in for the legacy file and writes it at the workspace root.

The OpenChamber panel saves the split format locally and never writes to the repository. It loads
both documents independently, so a new project keeps the existing host registry and a project with a
missing host remains editable. A save carries the revision it loaded; a stale save is refused instead
of overwriting a concurrent change. Removing a host that another project names in `hosts` or `roots`
is refused. The host list shows whether a project follows the whole registry or an allowlist, which
hosts are eligible for its `requires`, and which explicit entries need attention.

## Excludes

Patterns use the rsync subset the agent implements:

| Pattern | Matches |
|---|---|
| `target/` | any directory named `target`, at any depth |
| `/dist` | `dist` at the workspace root only |
| `*.log` | basenames at any depth |
| `build/**` | the `build` directory itself and everything below it, at any depth |
| `**/tmp/` | any directory named `tmp` at any depth, including the directory itself |

`dir/**` matches the directory `dir` itself, not only its children. That is the agent's semantics
and the reason the controller evaluates the agent's compiled AST instead of a second matcher:
`build/**` excludes the entry `build` (a directory) and `build/x`, and also `pkg/build`.

A call may add patterns (`--exclude`, or `excludes` on the tool). The union is used for that
transaction and stored with the replica, so the next `exec`/`status` judges it against the set it
was synced with. Nothing is guessed from the project type; a plan names generated output it is about
to replicate, and the caller decides.

The agent is the single compiler: the controller asks it for the AST (`policy.compile`), scans
with a direct port of the agent's evaluator, and binds the plan token (`tug-plan-v2`, including
`matcherDigest`) to that AST. The agent recompiles the raw excludes at `sync.begin` and refuses a
different digest as `POLICY_MISMATCH` before any journal. There is no controller-side matcher in
protocol 1.3.

Patterns are compiled before `tug init` or a panel save writes the project. An invalid exclusion
is refused instead of producing a configuration the tools reject on the next read.

An excluded path stays out of **every** remote replica, even when it exists in the local checkout.
That is deliberate: a pattern such as `.env`, `*.pem` or a local secrets directory keeps the file
off the node. An excluded entry is removed from the transaction's managed manifest before planning,
so it is never written or deleted; a local value already present on a replica survives (including
during background or foreground `sync:"never"`). A command must therefore not depend on an
excluded file being present in the replica; the omission is policy, not a sync gap. Include the
value through the host's `env` or a declared secret when the command genuinely needs it.

A workspace `tug exec` (the CLI alias of `tug run --sync never`, and `tug_run` with
`sync: "never"`) is a `run sync=never`: the claim carries the project's excludes, verifies and
repairs the committed manifest filtered by them, and never touches an excluded path. A changed
exclusion takes effect on the next exec. A managed exec without the project sync policy is refused
with `INVALID_REQUEST` before any claim.

### Ownership grants

Ownership is not a project setting. A replica that Tug created owns its whole non-excluded area,
so ordinary new paths need no consent. An adopted replica owns only what it recorded at adoption
plus paths that do not exist; anything that appeared later is foreign, and a sync plans it as a
delete or overwrite. Removing an exclusion can expose an existing local value to an overwrite on
any replica.

`tug_sync`/`tug sync` without a grant reports `OWNERSHIP_REQUIRED` and lists the paths; it never
deletes or overwrites them. `tug_sync` has a `grantOwnership` flag, and `tug workspaces own`
plans, lists and then grants with `--yes`. On the tool path, `grantOwnership: true` asks for
`tug.sync` and then a separate `tug.own` approval whose descriptor carries the matcher digest,
foreign digest, count and sample paths from a read-only plan; the apply reuses that plan token. A
strict user can therefore allow `tug.sync` but deny `tug.own`, which blocks the grant. The grant is
durable per compiled matcher: later foreign paths under the same excludes are covered, while a
different exclusion set needs a new consent. A policy change whose ownership set is empty needs no
grant. Every 1.3 sync consults this; there is no plain claim or lease sync path. Excluded and mount
paths are never swept, and a directory that still holds retained content is reported as retained
instead of being scheduled for deletion. A delete path that changes between the plan and the commit
is reported as `sweepSkipped`; an ownership overwrite that was replaced is a recoverable
`PLAN_MISMATCH` instead of writing over the replacement.

## Replica root

The default is `~/.cache/tug/<project-name>`. A per-project `roots` entry overrides it
for one host.

The root must be a dedicated directory. The agent refuses `/`, system directories, the node's home
and any path with fewer than two segments, because commit deletes paths.

## Agent path

`TUG_AGENT_PATH` (default `tug-agent`) or `--agent-path` names the binary on an SSH node. It must
be found in the SSH user's `PATH` or given as an absolute path without spaces. An iroh connector
fixes the agent argv and environment itself; the controller does not choose the agent path for an
iroh host.

## Scan cache

The controller can cache the SHA-256 digest of regular files it has already hashed for a scan root,
so a warm run does not read unchanged file content again. The cache is advisory and **on by default**
since 0.16.5.

| `TUG_SCAN_CACHE` | Behaviour |
|---|---|
| unset, `on`, or any other value | load and save the cache; a cached digest is used only when the file's identity matches |
| `off` | no cache; the scan is the 0.16.3 scan |
| `verify` | use the cache and hash every file; mismatches are reported and the fresh digest is used |

The directory is `<TUG_STATE_DIR or ~/.local/state/tug>/scan-cache/v1/`, one file per real scan-root
path. It is owner-only (`0700` for the directory, `0600` for the files), checksummed, never read
through a symlink and discarded whole on any validation failure. It is safe to delete at any time;
the next scan rebuilds it. It is not written into the repository and is not shared by different
worktrees (the key is the real path). A cache failure never fails or changes a run.
`TUG_SCAN_CACHE=verify` hashes every file even on a hit and is the trust check for a rollout; `off`
is the revert to the 0.16.3 scan. The counters are in `tug run --json` and `tug_run` metadata
(`scan.cache`, `scan.saved`, `scan.hits`, `scan.hashed`, `scan.verifyMismatches`).
