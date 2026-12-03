# Tug OpenChamber extension

This folder is a complete OpenChamber extension package. It uses only public OpenChamber SDK and OpenCode plugin APIs.

## Install

Prerequisites on the machine Tug connects to:

- `ssh` and `git` on `PATH`.
- `tug-agent` on the SSH user's `PATH` (release binary or `cargo install --path agent`).
- A writable replica root.

Then:

- In OpenChamber: Settings → Extensions → install this folder, the release
  `tug-extension-<version>.zip`, or the Git repository subdirectory
  `extensions/openchamber`.
- Approve the local service (`ssh`, `git`) and the OpenCode plugin permission. The extension appears
  as `tug`.
- In OpenCode without OpenChamber: install the `@fleischerdesign/tug` npm package and add
  `@fleischerdesign/tug/plugin` to the plugin list.

The extension contributes the Tug OpenCode plugin, native tool cards/tables, a project
configuration panel, and a read-only Work Status section. It is a normal runtime extension, does not
patch OpenChamber or OpenCode, and does not require Nix.

## Configuration

Hosts are machine-level and shared by projects. A project selects aliases and owns its excludes:

```text
$XDG_CONFIG_HOME/tug/
  hosts.json
  workspaces/<project-id>.json
```

Use `tug init --host workstation --ssh philipp@10.10.100.20`, `tug init --host workstation`
(an existing alias) or edit both documents in the extension panel. `tug_init` can create the
project file from the existing registry without a new target. Nothing is written to the
repository. The panel refuses a stale save and a host removal that another project still selects. The panel is the configuration and observability surface;
the agent runs work through the tools. `tug_run` synchronizes first when needed, so there is no
user-facing sync toggle. A chat without a project uses OpenChamber's internal chat-data directory; the
status section then uses the configured default workspace (`tug default <project-dir>`) and names it,
or shows “no project selected” when none is set. A real unconfigured project gets a short hint that the
legacy `tug.json` is not required.

## Agent workflow

- `tug_init` creates the missing project file from the existing host registry; it never writes the
  repository or registry and never adopts a replica.
- `tug_run` is the normal execution tool: it synchronizes, runs, and returns a compact result.
- `tug_hosts` lists aliases and tags; `tug_run` accepts `host: "auto"` with tags.
- `tug_jobs` lists the session's background jobs; `tug_job_status` and `tug_job_cancel` inspect
  and cancel them.
- `tug_sync` remains for explicit plan/apply review and destructive changes.
- `tug_run` with `sync: "never"` is the low-level no-sync variant. The model-facing `tug_exec`
  tool was removed in 0.16.3; the CLI keeps `tug exec` as an alias.

## Background jobs

`tug_run` accepts `background: true`. It returns a `jobId` and the agent can end
its turn. When the job reaches a terminal state, the plugin uses OpenCode's official
`session.synthetic` API with `resume: true` to wake the same session. `tug_jobs`,
`tug_job_status` and `tug_job_cancel` list, inspect and cancel those jobs. A terminal job whose
notification was not delivered is re-notified once after a plugin restart.

The extension service launches a **detached local supervisor** with the app runtime. It owns the
SSH connection and writes atomic records under `~/.local/state/tug`; the plugin writes
start and cancel requests and reads the records. An OpenCode runtime restart, plugin unload or
location eviction therefore leaves the job running, and the new plugin instance resumes the session
when it finishes. The supervisor has no listener and no new credential. It uses the app runtime
(Bun or Electron-as-Node), so no system `node` is required.

If the service is not approved or not running, background jobs fall back to the runtime-bound
implementation and report `supervised: false`; there, an OpenCode restart interrupts the job. Very
long runtime-bound jobs need a project `experimental.location_idle_timeout` large enough for the
expected duration, or `false`.

An OpenChamber service stop or machine reboot removes the supervisor; the next plugin run marks the
job `interrupted` and the remote agent kills its process group when the SSH session closes. The
state directory is `0700` and its files are `0600`; request files carry environment values only
until the supervisor claims them. `TUG_SUPERVISOR=off` disables the detached path explicitly.

## Security

- `tug_init` asks `tug.init` before writing the project file; a denial leaves no file.
- `tug_run` evaluates `tug.run` and OpenCode `shell` permissions for the exact remote argv.
- `tug_sync` apply, the `tug.own` ownership grant and `tug_recover` use dedicated actions. A
  strict user can allow `tug.sync` but deny `tug.own`.
- `tug_fetch` evaluates `edit` and, outside the project, `external_directory`.
- Status and sync planning are read-only.
- A configured SSH host is a trust declaration; permissions are not a remote sandbox.

## Build

From the repository root:

```sh
npm ci
npm run build
```

The build refreshes `panel/main.js`, `service/main.js`, and `plugin/dist`. Commit those built assets so folder and Git installs work without running a build inside OpenChamber.
