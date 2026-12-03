# tug

A tug moves what cannot move itself.

Run an OpenCode/OpenChamber agent's work on a machine that has the cores, while the session stays
where it is.

`tug` replicates a workspace to another machine and executes a command there — over
one versioned protocol, spoken to a small Rust agent through SSH stdio or an opt-in iroh connector.
No rsync, no shell-script transport; SSH needs no listener, and the iroh connector is the only
optional daemon.

## How it works

```
controller (OpenCode plugin / CLI)          node (sshd, or the iroh connector)
        │  tug.agent.v1 · length-prefixed frames
        ▼
SSH stdio or tug-iroh  ───────────────────▶  agent process
        ├─ workspace.open / lease / generation
        ├─ sync.begin → entries → plan → blobs → commit
        ├─ exec.start → stdout/stderr streams → status/cancel
        └─ artifact.open → stream + digest
```

- **One protocol**, specified in [`protocol/SPEC.md`](protocol/SPEC.md) with state machines in
  [`protocol/STATE.md`](protocol/STATE.md).
- **Node-owned truth**: leases (`flock`), generations, the manifest, the journal and the blob store
  live on the node. The controller cannot fence with local state.
- **Transactional sync**: plan → upload missing blobs → commit; an interrupted transaction is
  `RECOVERY` and blocks new work until it is resolved.
- **Bounded streaming**: stdout, stderr and artifacts are credit-controlled, with an 8 MiB spool and
  explicit end-of-stream frames.
- **Honest outcomes**: a crash yields `unknown`, never a guess; commits record the generation only
  after a clean apply.

## Install

### OpenChamber extension (no Nix)

1. Download `tug-extension-<version>.zip` from the latest GitHub release, or clone this
   repository and use `extensions/openchamber`.
2. In OpenChamber, open **Settings → Extensions** and install the ZIP or folder. Approve the local
   service (`ssh`, `git`) and the OpenCode plugin permission. The extension appears as
   `tug`.
3. On the target machine, install the matching `tug-agent` release binary, or build it with
   `cargo install --path agent`, and put it on the SSH user's `PATH`. `ssh` and `git` are required
   there. For an iroh host, install `tug-connector` and enable the NixOS module instead; see
   [docs/connector.md](docs/connector.md).
4. Open the Tug panel, add the host and project, and use the thirteen tools from any OpenCode session.
   Normal work uses `tug_run`: it scans the local checkout once, synchronizes the workspace when it
   changed, then executes one command there.

The extension bundles the controller and the OpenCode plugin. The `tug` CLI is optional. A ZIP or
folder install runs from OpenChamber's writable extension catalog and needs no Nix.

### CLI (optional)

```bash
# release tarball; or: npm ci && npm run build && npm link
npm install -g ./fleischerdesign-tug-<version>.tgz

# in the project: writes the local host registry + project configuration,
# never a file in the repository
tug init --host workstation --ssh philipp@10.10.100.20

# an existing registry alias can create the project without a new target
tug init --host workstation --requires linux --excludes 'target/,node_modules/'

tug run --host workstation -- cargo test --all-features
tug run --host auto --tag linux -- cargo test --all-features
tug sync --host workstation --plan
tug workspaces list --host workstation
tug workspaces remove old-workspace --host workstation --yes
tug fetch --host workstation --dest ./out -- target/release/app

# projectless: explicit scratch, no project config
tug run --scratch --host workstation -- uname -a
tug upload ./report.md --host workstation --to report.md
tug download report.json --host workstation --dest ./report.json --scratch
```

## Migrating from Fleet

0.16.0 renames the product from Fleet to Tug. The first start migrates existing state in place;
there is no export/import step and no loss of replicas or identity.

- **Controller directories.** `$XDG_CONFIG_HOME/openchamber-fleet` and
  `~/.local/state/openchamber-fleet` are renamed to their `tug` counterparts. The job
  spool, `supervisor.json` and `iroh.key` move with them, so the controller identity is unchanged.
  If both names exist, Tug refuses to start with `MIGRATION_CONFLICT` and names both paths.
- **Node state.** `~/.local/state/fleet-agent` becomes `~/.local/state/tug-agent`, and each
  workspace's `<root>.fleet` becomes `<root>.tug`. Derived replica `state.json` roots are rewritten
  atomically and `stat.json` caches are dropped. An open journal in the legacy `fleet-agent` root,
  or in a workspace that still carries the `fleet` marker, refuses the migration
  (`MIGRATION_BLOCKED`); finish or abort it with the 0.15 agent first. A journal written by Tug
  itself is recovery state and never blocks startup.
- **Connector key.** The NixOS module copies `/var/lib/openchamber-fleet-connector/iroh.key` to
  `/var/lib/tug-connector/iroh.key` before the first start (root, mode 0600) and leaves
  the old file in place, so node identity and controller pins survive.
- **Environment variables.** Use `TUG_*`. `FLEET_CONFIG_DIR`, `FLEET_STATE_DIR`, `FLEET_AGENT_PATH`,
  `FLEET_SSH_PATH` and `FLEET_IROH_BIN` are read for one release with a warning; test hooks are not
  aliased.
- **Workspace file.** `fleet.json` is still accepted as a legacy input. New files written by
  `tug init --workspace-file` are named `tug.json`.
- **Existing workspace roots** under `~/.cache/openchamber-fleet/...` keep their path; it is recorded
  in the migrated host/project configuration. Only the default for new workspaces becomes
  `~/.cache/tug/...`. Moving an existing root would orphan the agent state that records it.
- **Ephemeral records.** Detached `fleet-job:` records and `fleet-plan-v2:` tokens are not migrated.
  Jobs end with their session and plan tokens are short-lived, so finish or discard any open work
  before upgrading.

`tug run` synchronizes first (default `--sync auto`), then executes. `tug exec` is `tug run --sync
never`: its claim carries the project's excludes and it never touches an excluded path. `--scratch`
selects a private per-session remote space without a source tree or manifest. Uploads go only into
scratch; downloads can read scratch or
one named replica (`--replica N`/`replicaId`); with several replicas and no id the read is refused
with `REPLICA_REQUIRED` instead of guessing replica 0. A background `sync:"never"` job pins a
committed snapshot and materializes its managed set under the current excludes on the claimed
replica, including the pinned replica, and foreground `--sync never` applies the same policy;
excluded local files stay local. A metadata-only source-mtime difference adopts the pinned manifest
at the same generation, so a snapshot is identified by `(generation, manifestDigest)`. Idle derived
replicas are evicted opportunistically at claim time, not by a background timer; a claim racing an
eviction rechecks identity and never takes a recreated empty tree. Foreground `never` on an adopted
workspace verifies without a store; an unpublished filtered manifest is `SYNC_REQUIRED`. The
agent-facing tools are `tug_init`, `tug_run`, `tug_sync`, `tug_fetch`,
`tug_upload`, `tug_download`, `tug_hosts`, `tug_status`, `tug_jobs`, `tug_job_status`,
`tug_job_cancel`, `tug_recover` and `tug_gc`.

### Nix (optional)

```bash
nix profile install github:fleischerdesign/tug#tug-agent
nix profile install github:fleischerdesign/tug#controller
```

The flake also exposes `packages.<system>.extension`, the portable package for declarative runtime
installs.

## OpenCode and OpenChamber

The repository builds three artifacts from one controller core:

- the `tug` CLI/library,
- a dependency-free OpenCode V2 plugin (`@fleischerdesign/tug/plugin`),
- a complete OpenChamber extension in [`extensions/openchamber`](extensions/openchamber).

The extension contributes native tool cards/tables, a project configuration panel, a read-only Work
Status section and the OpenCode plugin. It is a normal runtime extension: install it from Settings →
Extensions and approve the declared service and plugin permissions. The panel edits the same local
XDG configuration as the CLI: hosts are machine-level, projects state requirements and own
excludes. A project file is required; run `tug init` or call `tug_init` in the project. Without one
the controller reports `CONFIG_MISSING`. On first run the panel fills both editors from the existing host
registry, reports `configMissing`, and only writes the project file when the form is saved; it
never invents a workspace. A host's `allow` field can limit it to scratch or transfers. Nothing is written to the repository. It uses only public
OpenChamber SDK and OpenCode plugin APIs; Nix is an optional packaging path, not a runtime
requirement.

A chat without a project uses OpenChamber's internal chat-data directory. Tug then falls back to a
configured **default workspace** (`tug default /path/to/project`); the status section names it and
the tools operate on that project. A real project without Tug configuration is `CONFIG_MISSING`
until `tug init` or `tug_init`; it never silently borrows another project. A legacy workspace file
is never required.

Without OpenChamber, install the npm package and add `@fleischerdesign/tug/plugin` to OpenCode's plugin
list. That path provides the thirteen tools and the CLI, but not the OpenChamber panel or status section.

`tug_run` accepts `background: true`. The tool returns a `jobId`, the agent can end its turn, and
the plugin resumes the same session through OpenCode's official `session.synthetic` API when the job
finishes. `tug_jobs` lists the session's jobs; `tug_job_status` and
`tug_job_cancel` inspect and cancel them. A terminal job whose notification was not delivered is
re-notified once after a plugin restart.

When the OpenChamber extension service is available, background jobs run in a **detached local
supervisor**, not in the OpenCode plugin runtime. The service launches it with the app runtime; it
owns the transport connection and writes atomic records under `~/.local/state/tug`. An
OpenCode runtime restart or plugin reload therefore leaves the job running, and the next plugin
instance resumes the session when it finishes. The supervisor holds no listener and needs no new
credential. On an OpenChamber service stop or machine reboot it is gone, and the job is reported as
`interrupted`; the remote agent kills its process group when the transport session closes, so no
orphan is left behind.

Without the extension service (the npm-only plugin path), background jobs fall back to the 0.5.0
runtime-bound implementation and report `supervised: false`. `tug_jobs` and `tug_job_status` show
which mode a job used. The approval model is unchanged: `tug.run` and `shell` are evaluated before
the request is written; the supervisor executes only the approved argv.

### Detached job state

```
~/.local/state/tug/
  supervisor.json   discovery and heartbeat
  supervisor.lock   one supervisor per user
  supervisor.log    bounded operator log; no argv or environment
  jobs/<jobId>.json atomic job records
  requests/         start requests, claimed atomically
  cancel/           cancellation requests
```

The directory is `0700`, the files are `0600`. A runtime pointer in the OS temp directory lets the
plugin find the service's state root even if `HOME` differs. `TUG_STATE_DIR` overrides the root for
tests and advanced setups, and `TUG_SUPERVISOR=off` keeps jobs runtime-bound. The supervisor stays
resident while the extension service is alive; it exits after the service heartbeat has been gone
for 90 seconds and no job is active. If a crash is followed by a downgrade to 0.14, remove
`supervisor.lock` from the state root by hand: 0.14 cannot read a protocol-3 lock and cannot clear
it itself.

Permissions follow OpenCode rules. The policy-driven tool actions are `tug.init`, `tug.sync`,
`tug.own`, `tug.run`, `tug.recover`, `tug.job.cancel`, `tug.gc`, `tug.processes`, `tug.upload` and
`tug.download`; `shell`, `read`, `edit` and `external_directory` remain the standard host
permissions. `tug_init` asks `tug.init` before writing the project file; an existing file asks for
nothing. `tug_run` evaluates the combined sync-and-run descriptor under `tug.run` and the exact
command under `shell`. Fetch evaluates `edit` and `external_directory`; sync apply asks
`tug.sync`, and an ownership grant additionally asks `tug.own` with the plan's matcher digest,
foreign digest, count and sample paths. A strict user can allow `tug.sync` but deny `tug.own`.
`tug_status` with `processes: true` asks `tug.processes`. Status, planning and recovery inspection
are read-only.

0.16.3 removes the model-facing `tug_exec` tool. A session that still calls it receives OpenCode's
unknown-tool error; use `tug_run` with `sync: "never"` for the same no-sync execution. The CLI keeps
`tug exec` as an alias, and `tug.exec` remains a reserved permission descriptor, so existing saved
approvals stay inert rather than becoming a different grant.

Human-only operations have no model-facing key: host registry add/retarget/allow/pool limits,
`--adopt`, `--accept-root`, `tug default`, `scope: "name"` and `--force`. A trusted user can set
`permissionDefaultMode: auto` or explicit allow rules; strict users keep the asks.

Hosts can carry tags in the local host registry, for example `"tags": ["linux", "gpu"]`. The agent
uses `tug_hosts` to inspect them and `tug_run` with `host: "auto"` plus tags to select a machine;
there is no per-run switch in the UI.

## Guarantees

- One writer: canonical → replica; conflicts cannot occur.
- A command runs only at the generation the caller expected (`GENERATION_MISMATCH` otherwise).
- Excluded paths are never deleted or repaired; unmanaged files are never touched.
- An unreachable node fails; there is no local fallback.
- A crashed sync leaves the previous generation or `RECOVERY`, never a half-applied tree marked
  current.
- Commands do not inherit the controller's environment; the base is `HOME`, a fixed `PATH`,
  `LANG=C.UTF-8`, `TZ=UTC` plus declared variables.

## Requirements

- OpenChamber ≥ 2.8.0 for the extension; Node.js ≥ 22 for the CLI and the standalone OpenCode plugin.
- Node: `git` and the `tug-agent` binary, plus `ssh` for SSH hosts. Nothing else — no rsync, no
  bash wrapper. The iroh connector is the only optional node service.
- The agent is a Rust binary; the release publishes Linux x86_64/aarch64 builds. On macOS, build it
  from source with `cargo install --path agent` (or `cargo install --git
  https://github.com/fleischerdesign/tug tug-agent`).
- Linux is covered by the flake gate. macOS is not covered by CI; it uses Unix APIs only and needs
  a source build of the agent. Release binaries are published for Linux. Windows is unsupported.
- SSH key authentication, host keys verified (`StrictHostKeyChecking=yes`). For iroh, both sides
  pin endpoint IDs; TLS 1.3 with a deny-by-default allowlist and no shared secret.

## Status

v1 is implemented end to end in this repository: protocol, Rust agent, TypeScript controller, CLI,
OpenCode plugin and OpenChamber runtime extension. The test suite covers two controllers, recovery
after a dead controller, agent kills at transaction boundaries, disk full, cancellation, the
negotiated frame size and the packaged extension surface. The extension is installed and exercised
live as a runtime extension in the Nixfiles tug; the remaining rows in
[`docs/test-coverage.md`](docs/test-coverage.md) stay the public coverage ledger.

## Documentation

| Document | Purpose |
|---|---|
| [`protocol/SPEC.md`](protocol/SPEC.md) | normative wire contract |
| [`protocol/STATE.md`](protocol/STATE.md) | state machines and crash windows |
| [`docs/design.md`](docs/design.md) | invariants and component boundaries |
| [`docs/edge-cases.md`](docs/edge-cases.md) | the catalogue the tests refer to |
| [`docs/security.md`](docs/security.md) | trust boundary, grants, audit |
| [`docs/config.md`](docs/config.md) | host registry and project selection |
| [`docs/cli.md`](docs/cli.md) | commands and exit codes |
| [`docs/test-coverage.md`](docs/test-coverage.md) | which claim is proven where |
| [`docs/benchmarks.md`](docs/benchmarks.md) | measured large-workspace numbers |
| [`docs/adr/`](docs/adr/) | decisions with rejected alternatives |

## Development

```bash
nix develop          # Node, Rust, OpenSSH
npm ci && npm run build
cargo test --manifest-path agent/Cargo.toml
npm test             # TypeScript tests; set TUG_AGENT_BIN to the built agent
```

The migration suite skips when `TUG_AGENT_PREV_BIN` is unset; it names a v0.12.x agent and proves
the clean-break refusals, not compatibility. Controller and agent must be upgraded together.

## License

MIT.
