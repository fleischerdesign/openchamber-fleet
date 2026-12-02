# ADR-0004: Tools, one core, no daemon in the plugin

**Status:** accepted; amended by ADR-0006 (protocol-first surface) and ADR-0013 (`tug_init` and
`tug.own`). The v1 tool set is listed below.

## Context

OpenCode plugins can add tools through `ctx.tool.transform`. The alternative surfaces were a standalone MCP server, a CLI-only workflow, or a custom
OpenChamber panel.

## Decision

Ship an **OpenCode plugin** that registers the Tug tools, backed by the same core the CLI uses:

| Tool | Why it exists |
|---|---|
| `tug_status` | the agent must be able to see replicas, revisions and drift before deciding |
| `tug_init` | create the local project file from the existing host registry; never writes the repository or registry |
| `tug_sync` | plan first, apply second — never an unconditional mirror; an ownership grant also asks `tug.own` |
| `tug_exec` | low-level remote execution, with timeout and exit code |
| `tug_run` | the normal path: synchronize when needed, then execute |
| `tug_hosts` | machine aliases, tags and operations |
| `tug_jobs`, `tug_job_status`, `tug_job_cancel` | background jobs and their bounded lifecycle |
| `tug_fetch` | results, explicitly named |
| `tug_upload`, `tug_download` | single-file scratch and replica transfers |
| `tug_recover` | resolve an interrupted transaction |
| `tug_gc` | bounded store garbage collection |

`tug_own` is a permission action, not a separately callable model tool. The fourteen registered
tools are `tug_status`, `tug_init`, `tug_sync`, `tug_exec`, `tug_run`, `tug_hosts`, `tug_jobs`,
`tug_job_status`, `tug_job_cancel`, `tug_fetch`, `tug_upload`, `tug_download`, `tug_recover` and
`tug_gc`.

Rules:

- Tool input is JSON Schema. The plugin is compiled to plain ESM with no runtime dependency on
  OpenCode or Effect, so any OpenCode build that supports `tool.transform` can load it.
- The plugin is a thin adapter: validation, lease, call, format. It contains no transport logic.
- `tug_sync` defaults to `plan`, not `apply`. A destructive default is a design error.
- `tug_init` is the only tool that writes local project configuration. It writes only
  `$XDG_CONFIG_HOME/tug/workspaces/<projectId>.json`, never the repository or `hosts.json`.
- `tug_exec` and `tug_run` cap the text they return to the model and point at the spill file; the
  full log always exists on disk.
- No daemon, no background watcher, no panel. The plugin does nothing until a tool is called.

### Session workspace (amended)

A tool call resolves its workspace from the **calling session's** directory
(`ctx.session.get(sessionID).location.directory`). A call without a session — the CLI, direct
tests — uses the plugin location.

Resolution is fail-closed. When the session cannot be read, or reports no absolute directory, the
tool fails with `SESSION_UNRESOLVED`; it never falls back to the server directory. A fallback would
resolve to another valid checkout, and since the plan token, the ownership grant and the permission
check are bound to the workspace, a run on the wrong tree would look like valid evidence.

There is deliberately no per-call `workspace` or `directory` parameter. It would let one approval
act on another checkout. A lead whose children work in different worktrees sends the work to a
child whose session lives there, or uses the CLI with an explicit cwd. Results report
`workspaceId` alongside the label, so a caller can check which tree a run used.

## Consequences

- The same functionality is scriptable without an agent (`tug` CLI) and usable from CI.
- A second editor integration is a small adapter over the CLI, not a rewrite.
- The tool surface is stable enough to document, and small enough to test exhaustively.

## Alternatives rejected

- **MCP server:** requires a running process and a client-specific configuration; the plugin path is
  native to OpenCode and needs none.
- **CLI only:** agents can call a CLI through bash, but then there is no plan/apply contract, no
  lease, and no structured result. The tools make the contract explicit.
- **Custom panel:** UI work that does not change what is possible, only how it looks.
