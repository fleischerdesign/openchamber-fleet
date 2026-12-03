# Edge cases

Every row is a statement the implementation must satisfy. Coverage is tracked in
[`test-coverage.md`](test-coverage.md); a row is never silently claimed as tested.

## Protocol and session

| ID | Statement | Test |
|---|---|---|
| PROTO-01 | Unknown frame kind or oversize length closes the session | `frame::tests` |
| PROTO-02 | Sequence gaps in DATA frames are invalid | `session` (client side), `client.ts` |
| PROTO-03 | A method before `session.initialize` is `NOT_INITIALIZED` | `session::tests::method_before_handshake_is_refused` |
| PROTO-04 | Major version mismatch is `UNSUPPORTED_PROTOCOL` and closes | `session::tests::version_mismatch_closes` |
| PROTO-05 | A required capability the agent lacks is `UNSUPPORTED_CAPABILITY` | handshake fixtures |
| PROTO-06 | Control frames are bounded at 1 MiB, data at 1 MiB | `frame::tests::rejects_oversize_control` |
| PROTO-08 | A transport that ends during initialize reports sanitized stderr in `INVALID_FRAME` | `test/unit/client.test.js` |

## Workspace and leases

| ID | Statement | Test |
|---|---|---|
| WS-01 | The root guard refuses `/`, system directories, the home and short paths | `workspace::resolve_root` (unit) |
| WS-02 | An existing unmanaged root is refused with `WORKSPACE_UNMANAGED` without `adopt` | `session::tests::unmanaged_scratch_open_and_exec_without_claim` |
| WS-03 | A second lease/claim is `WORKSPACE_BUSY` or selects another replica; the kernel releases a dead claim | `test/integration/failure.test.js`, `agent/src/pool.rs` tests |
| WS-04 | Generation mismatch is refused at `begin` and `exec.start` | `sync::tests::generation_mismatch_is_refused` |
| WS-05 | A journal with a free claim is STALE/RECOVERY; a held journal is SYNCING and does not block derived replicas | `test/integration/failure.test.js`, `agent/src/pool.rs` tests |
| WS-15 | `replica.list` reports `recovery` only for a human cause; a held SYNCING journal and a free pre-applying STALE journal are not blocked and `tug recover` reports READY | `test/integration/recovery-safety.test.js`, `agent/src/pool.rs` tests |
| WS-16 | A derived slot exists when its state directory or root path exists; a root-only slot is listed, counts against `maxReplicas`, is not claimable, is never a creation target, and is reported with its cause when `retained` protects it; an empty/temp-only root-only slot keeps bare exhaustion | `pool::tests::a_removed_state_directory_does_not_wipe_a_derived_root`, `pool::tests::a_full_pool_with_an_unrecorded_root_reports_recovery`, `pool::tests::an_empty_root_only_slot_is_not_a_creation_target`, `test/integration/recovery-safety.test.js` |
| WS-17 | Adopting over a state directory that has `journal.json` but no `state.json` is `STORE_CORRUPT` with `{statePath,journalPath}`; the journal and root are untouched, and removing the journal allows the same open to adopt | `pool::tests::adopting_over_a_journal_without_state_is_refused`, `test/integration/recovery-safety.test.js` |
| WS-06 | Workspace state is `0700`, files `0600` | planned |
| MIG-06 | A valid stat cache survives agent restarts: only a legacy `fleet` marker migration or a missing/unknown cache `schema` discards it, so a warm no-op after a restart verifies by lstat alone and does not hash the managed tree again | `migrate::tests::a_current_stat_cache_survives_a_normal_start`, `migrate::tests::a_legacy_migration_still_drops_the_workspace_stat_cache`, `test/integration/stat-cache-startup.test.js` |
| MIG-05 | A journal in the current `tug-agent` state root is ordinary recovery state and never blocks agent startup: the agent starts, `status`/`sync.inspect` report `RECOVERY` and `tug recover` resumes it. Only a journal in the legacy `fleet-agent` root, or in a workspace whose root still carries the `fleet` marker, is `MIGRATION_BLOCKED`; a state directory without a root string is refused only in the legacy pass | `migrate::tests::a_current_journal_is_recovery_state_and_does_not_block_startup`, `migrate::tests::a_fleet_marked_workspace_still_blocks_on_its_journal_in_the_current_root`, `migrate::tests::a_state_directory_without_a_root_does_not_block_on_its_journal`, `migrate::tests::an_override_keeps_a_current_journal`, `test/integration/journal-startup.test.js` |

## Synchronization

| ID | Statement | Test |
|---|---|---|
| SYNC-01 | Add, update and delete are computed against the committed manifest | `sync::tests::plan_commit_and_idempotent_replan` |
| SYNC-02 | A second plan with the same tree is empty | same test |
| SYNC-03 | An excluded path survives a delete pass and is never entered | `sync::tests::the_sweep_does_not_enter_an_excluded_directory` |
| SYNC-04 | Excludes match the documented subset, including ancestors | `model::tests::exclude_patterns_match_like_rsync_subset` |
| SYNC-05 | Paths with `..`, absolute paths and empty segments are refused | `model::tests::unsafe_paths_are_rejected` |
| SYNC-06 | A blob is verified against its digest before commit | `sync::tests` (planned corrupt case) |
| SYNC-07 | A commit with a wrong plan digest is `PLAN_MISMATCH` | planned |
| SYNC-08 | A crash during apply leaves `RECOVERY`, never a marked generation | `test/integration/failure.test.js` |
| SYNC-09 | Two controllers cannot mutate one replica; different replicas proceed in parallel | `agent/src/pool.rs` claim contention tests, `test/integration/failure.test.js` |
| SYNC-10 | Symlinks are recreated, never followed | planned (agent test) |
| SYNC-24 | A replica file is reflinked or copied, never hardlinked; bytes, mode and monotonic mtime match | `agent/src/sync.rs` tests |
| SYNC-25 | The journal `pre` identity is type/dev/ino/birth plus size and mtime for a non-directory; ctime, link count, mode and atime are never part of it, so unlinking one hardlink does not make its sibling look replaced | `sync::tests::hardlinked_siblings_update_in_one_sync_without_a_plan_mismatch`, `stat::tests::object_identity_ignores_the_unlink_of_a_hardlink_sibling` |
| SYNC-26 | Both names of a hardlinked file are deleted in one delete pass, and a granted overwrite of two linked foreign files writes both | `sync::tests::hardlinked_siblings_are_both_deleted_in_one_sync`, `sync::tests::a_granted_overwrite_of_two_linked_foreign_files_writes_both` |
| SYNC-27 | A crash mid-write with hardlinked siblings recovers without `PLAN_MISMATCH` | `sync::tests::a_crash_mid_write_with_hardlinks_recovers`, `test/integration/strategy-d.test.js` |
| SYNC-28 | A directory that reuses a recorded inode number but has a new birth time is blocked for an overwrite and skipped as `changed` for a delete; the third-party directory stays | `sync::tests::a_reused_directory_inode_with_a_new_birth_time_blocks_or_skips` |
| SYNC-29 | A desired directory Tug creates or recreates after a crash is adopted when the directory check holds, including a mode update whose object identity changed (a new inode or birth time); a foreign child blocks `replaced` and is untouched, and a granted dir/dir overwrite still requires the recorded `pre` identity | `sync::tests::a_recreated_mode_updated_directory_is_adopted`, `sync::tests::a_recreated_mode_updated_directory_with_a_foreign_child_blocks`, `sync::tests::a_reused_directory_inode_with_a_new_birth_time_blocks_or_skips`, `test/integration/recovery-safety.test.js` |
| SYNC-30 | `sync.plan` and `sync.previewPlan` report response-only file-byte metrics, ten first-segment prefixes sorted by bytes then prefix bytes, and the count of desired paths a lifted exclusion exposes; the exposed list is paged as `kind:"exposed"` (plan `{items,more}`, preview `{items,total,offset}`), is null/empty without a committed policy, and never enters `planDigest`, the plan token or the journal | `sync::tests::plan_metrics_report_a_lifted_exclude_without_changing_the_digest`, `sync::tests::plan_metrics_report_top_prefixes_with_a_byte_order_tie_break` |
| SYNC-31 | The controller scan reports special mode bits and unrepresentable FIFOs/sockets/devices/non-UTF-8 names (at most 20 each, sorted), never fails on a non-UTF-8 name, reports it by hex, and does not misclassify a valid name containing U+FFFD | `test/unit/workspace.test.js` (`samples FIFOs and non-UTF-8 names without failing the scan`) |

## Execution

| ID | Statement | Test |
|---|---|---|
| EXEC-01 | stdout and stderr are streamed and separable | `session::tests::exec_streams_output_and_reports_exit` |
| EXEC-02 | Exit codes are preserved | `exec::tests::exit_code_is_preserved` |
| EXEC-03 | Timeout terminates the process group | `exec::tests::timeout_terminates` |
| EXEC-04 | Cancel terminates the process group | `exec::tests::cancel_terminates_the_process_group` |
| EXEC-05 | The caller environment is not inherited | planned (explicit env test) |
| EXEC-06 | Output is credit-controlled with a bounded spool | `session` pump test |
| EXEC-07 | A connection loss cancels its jobs | `test/integration/protocol.test.js` |
| EXEC-08 | A crash leaves `unknown`, never a guessed outcome | planned (failure suite) |
| EXEC-11 | A workspace `tug exec` (CLI alias) or `tug_run sync=never` is a `run sync=never`: the claim carries the project's excludes, verifies and repairs the committed manifest filtered by them, and never touches an excluded path; a changed exclude takes effect on the next exec; a managed exec without the project policy is refused (`INVALID_REQUEST`) before any claim | `test/integration/exec-policy.test.js`, `test/integration/legacy-state.test.js` (`a managed exec without a policy is refused; a never run restores a deleted managed file under the project policy`); `test/integration/pin-lifecycle.test.js` (`excluded local files stay local and are removed from the materialized manifest`, `a foreground never run applies the current policy before exec`) |
| EXEC-12 | `exec.start` returns `repaired` as the number of distinct drifted managed paths restored at that start (`0` when clean), counted once when the engine transitioned a path and the trusted-baseline drift pass rewrote it, including an empty directory the establish engine recreated, and passes a non-empty `sweepSkipped` list through; a later exec under the same claim verifies/repairs only and reports the same count | `session::tests::exec_start_reports_repair_and_sweep_skips`, `session::tests::exec_start_counts_a_restored_empty_directory`, `session::tests::exec_start_counts_a_restored_transition_once` |
| EXEC-13 | Untracked content under an excluded path survives an exec on adopted, created and background replicas | `test/integration/exec-policy.test.js` (E1, E2, E3), `test/unit/plugin-exec-policy.test.js`, `test/unit/cli.test.js` |
| EXEC-14 | `OWNERSHIP_REQUIRED` from a run without synchronization carries `grantable:false`, names the exec operation and redirects to a reviewed sync | `test/integration/exec-policy.test.js` (E4), `test/unit/operations.test.js` |
| EXEC-15 | A claimed job's leader exit terminates its process group (`SIGTERM`, up to 2 s, then `SIGKILL`) before the terminal state is readable and therefore before the claim is released; the cleanup closes a stdout pipe an orphan holds; a claim-less scratch job keeps a surviving child; a re-`setsid` grandchild escapes until cgroups | `exec::tests::a_claimed_job_kills_the_group_before_its_terminal_state`, `exec::tests::a_claimed_job_closes_the_stdout_pipe_an_orphan_holds`, `exec::tests::a_scratch_job_keeps_a_surviving_child`, `exec::tests::a_detached_grandchild_escapes_the_group_cleanup`, `test/integration/process-group.test.js` |
| RUNTIME-01 | The workspace scan produces identical entries, digests, reports and blob digests under Node and Bun for both module roots | `test/integration/runtime-conformance.test.js` |

## Artifacts

| ID | Statement | Test |
|---|---|---|
| ART-01 | A file streams with size and digest | `session::tests::artifact_streams_a_file_with_digest` |
| ART-02 | The controller verifies the digest before writing | `test/integration/protocol.test.js` |
| ART-03 | Symlinks and non-files are refused | `artifact.open` code path (unit planned) |
| ART-04 | Protocol 1.3 has no artifact read under an exclusive claim: the same connection's claim makes `transfer.get`/`artifact.open` `WORKSPACE_BUSY`, and a read succeeds after release; collecting artifacts inside the claim is deferred to a later protocol round | `test/integration/artifact-claim.test.js` |

## Controller

| ID | Statement | Test |
|---|---|---|
| CTL-01 | The manifest digest sorts entries by path bytes exactly like the agent | `test/unit/workspace.test.js`, `test/integration/pool.test.js` |
| CTL-02 | The controller scans the source, never the replica | `test/integration/protocol.test.js` |
| CTL-03 | SSH argv is fixed and the agent path is validated | planned (unit) |
| CTL-04 | Sync, exec and fetch work against the real agent | `test/integration/protocol.test.js`, `test/integration/pool.test.js` |
| CTL-05 | One claim is held across sync and execution; a supplied claim is never opened, claimed or released by sync | `test/unit/operations.test.js`, `test/integration/pool.test.js` |
| CTL-06 | Two sessions sync and execute concurrently in one workspace without waiting | `test/integration/pool.test.js` |
| CTL-07 | Claim affinity reuses the same owner's replica; preview targets the affinity replica | `test/integration/pool.test.js` |
| CTL-08 | The plan token binds desired state, survives a different replica and is invalidated by source/policy changes | `test/unit/operations.test.js`, `test/integration/pool.test.js` |
| CTL-09 | `sync.begin` noop/known/entries modes skip work correctly | `test/unit/operations.test.js`, `test/integration/pool.test.js` |
| CTL-10 | Unmanaged scratch executes without a claim; managed exec still needs one | `test/integration/pool.test.js` |
| CTL-11 | A 0.12 agent is refused at handshake; a removed `contract`/`leaseId` field is `INVALID_REQUEST` | `test/integration/migration.test.js`, `test/integration/clean-break.test.js` |
| CTL-12 | Pool exhaustion is not retried and exposes `details.holders` | `test/integration/pool.test.js` |
| CTL-13 | Background preparation uses one claim in the order commit → pin → release; a pin failure prevents the job | `test/unit/background.test.js` |
| CTL-14 | The manifest pin survives a supervisor crash until its TTL and is released after start, start failure, queued cancellation, shutdown and the retry deadline | `test/unit/supervisor.test.js`, `test/unit/background.test.js` |
| CTL-15 | Only `REPLICA_POOL_EXHAUSTED` is requeued, with 1/2/4 s backoff capped at 30 s; the 10-minute window fails with holders, and cancellation during backoff cancels and unpins | `test/unit/supervisor.test.js` |
| CTL-16 | GC keeps every pinned, replica, journal and transaction-reference file and skips while a sync holds the store lock | `agent/src/store.rs` tests, `test/integration/pool.test.js` |
| CTL-17 | Scratch upload/download use the unmanaged open and a claim-less exec; managed transfers keep the managed path | `test/integration/pool.test.js` |
| CTL-18 | A path excluded but present locally stays out of every remote replica by design; a command must not require it | `docs/config.md` (policy statement) |
| CTL-19 | GC defaults to a dry run, accepts a duration grace age, reports pool status additively and never fails status when `replica.list` fails | `test/unit/status.test.js`, `test/unit/cli.test.js`, `test/unit/plugin.test.js` |
| CTL-20 | A read names one replica; no id with more than one replica is `REPLICA_REQUIRED`, a stale replica 0 never blocks a healthy replica, and old agents read replica 0 | `test/integration/pool.test.js` |
| CTL-21 | `sync:"never"` and foreground exec never create an empty derived replica; a background never job pins the current published snapshot or fails preparation | `test/integration/pool.test.js`, `test/integration/pin-lifecycle.test.js`, `test/integration/legacy-state.test.js` |
| CTL-22 | A missing file or stale stat baseline repairs from the store without an applying journal; adopt and old-agent state publish a complete store; unique blobs are uploaded even when no path changes | `test/integration/legacy-state.test.js`, `agent/src/stat.rs` tests, `agent/src/sync.rs` tests |
| CTL-23 | `store.pin`/`unpin`/`gc` work on a fresh connection and unpin real pins on cancel, shutdown and retry deadline | `test/integration/pin-lifecycle.test.js`, `agent/src/session.rs` tests |
| CTL-24 | Old managed scratch state converts once for the same scratch id/root; non-scratch state stays managed; CLI `fetch --scratch` works | `test/integration/legacy-state.test.js`, `agent/src/session.rs` tests, `test/unit/cli.test.js` |
| CTL-25 | A live protocol-1 or protocol-2 supervisor is left in place and gets no new work; a dead one is replaced by protocol 3; its jobs are not interrupted | `test/unit/health.test.js`, `test/unit/supervisor.test.js`, `test/unit/supervised.test.js`, `test/unit/iroh-transport.test.js` |
| CTL-26 | Cancellation during a start attempt wins over exhaustion; the job becomes cancelled and the pin is released | `test/unit/supervisor.test.js` |
| CTL-27 | Materialization sends the preparing sync policy, so excluded previously managed paths are not deleted | `test/unit/operations.test.js`, `test/unit/background.test.js` |
| CTL-28 | A failed claim release stays unreleased and is retried; a failed release does not mask the operation; the CLI owner is stable; a shared list probe does not make a free replica look busy, and a probe colliding with an exclusive acquisition makes the acquisition retry rather than fail, while a genuine holder still fails immediately | `test/unit/operations.test.js`, `test/integration/pool.test.js`, `workspace::tests::acquire_claim_lock_retries_a_shared_probe`, `workspace::tests::acquire_claim_lock_does_not_wait_for_an_exclusive_holder` |
| CTL-29 | A background `sync:"never"` pins a committed snapshot and materializes exactly that managed set on the claimed replica, deleting old managed ghosts and keeping untracked files | `test/integration/pin-lifecycle.test.js` |
| CTL-30 | A missing or stale stat baseline re-verifies regular files by content hash; a trusted baseline stays on ino/size/mtime/ctime and does not hash | `test/integration/legacy-state.test.js`, `agent/src/stat.rs` tests |
| CTL-31 | A live protocol-1 or protocol-2 supervisor is asked to drain once, runs no new jobs, and its jobs are never interrupted; protocol 3 is unchanged | `test/unit/supervised.test.js`, `test/unit/iroh-transport.test.js` |
| CTL-32 | A running background job exposes the actual replica from `exec.start`, not the preparation replica; output schemas match background/foreground results | `test/integration/pool.test.js`, `test/unit/plugin.test.js` |
| CTL-33 | An old agent rejects an explicit non-zero replica; a failed best-effort unpin is logged; a lowered `maxReplicas` still lists existing replicas; reads make no multi-file snapshot promise | `test/integration/pool.test.js`, `test/unit/background.test.js`, `agent/src/pool.rs`, `docs/adr/0008-replica-pool.md` |
| CTL-34 | A changed sync without a trusted stat baseline hashes unchanged managed files and repairs same-size rewrites before capture; a corrupt stat cache rebuilds, while corrupt state/manifest/journal stays `STORE_CORRUPT` | `test/integration/legacy-state.test.js`, `agent/src/sync.rs` tests |
| CTL-35 | Equal content/mode/link with different source mtimes is an empty plan that adopts the desired manifest at the same generation without rewriting files; real content/mode/type/link changes bump the generation | `test/integration/pin-lifecycle.test.js`, `agent/src/sync.rs` tests |
| CTL-36 | A `sync:"never"` materialization filters currently excluded entries out of the managed manifest and never writes or deletes them; the run manifest is the pin minus excludes | `test/integration/pin-lifecycle.test.js` |
| CTL-37 | Deletes run deepest-first, so a managed parent directory whose last child is removed disappears | `test/integration/legacy-state.test.js`, `agent/src/sync.rs` tests |
| CTL-38 | A failed protocol-1 drain write is retried on the next observation instead of being marked done | `test/unit/supervised.test.js` |
| CTL-39 | A supplied `syncPolicy` materializes on every pool claim, including the pinned replica and foreground `sync:"never"`; an empty legacy digest skips materialization without sending an empty expected digest | `test/integration/pin-lifecycle.test.js`, `test/unit/operations.test.js` |
| CTL-40 | A corrupt or stale stat cache never wipes a derived replica or its untracked files; authoritative state/manifest/journal corruption is retained, a state whose stored root differs from the replica root is `RECOVERY_REQUIRED` with cause `ROOT_MISMATCH` and is never wiped, an `Unverifiable` root is retained with a consent digest, a `Replaced`/`Missing` root is never re-accepted, and a root with no journal or committed state that holds content is retained `ROOT_MISMATCH` `reason:"unrecorded"` | `agent/src/pool.rs` tests, `test/integration/recovery-safety.test.js` |
| POOL-12 | Idle eviction is opportunistic at claim time, never a timer; the sweep is bounded, non-blocking, best-effort, and skips held replicas, replica 0, any replica with a journal or unloadable state, and any replica that is not `origin:created`, lacks a recorded birth time, or whose root does not compare `Same`/`Renumbered` | `agent/src/pool.rs` tests, `test/integration/recovery-safety.test.js` |
| CTL-41 | A claim racing an idle sweep rechecks state `(dev, ino)`, optional root identity and optional content; changed content re-enumerates once, a swept slot is skipped and never claimed as an empty replacement, and candidate acquire never recreates a missing state/root | `agent/src/pool.rs` tests, `test/integration/pool.test.js` |
| CTL-46 | The supervisor starts a managed job only below `maxReplicas ?? 4` starting+active jobs for its host:port and workspace key, skips a blocked key for the next queued job, exempts scratch, records an additive `waiting` reason, measures the exhaustion retry window from the first attempt, and bounds an admission wait by the pin window | `test/unit/supervisor.test.js` (`supervisor replica-capacity admission`) |
| CTL-47 | A pool policy save writes only the caller-owned fields and does not erase a concurrent `replica0.lastUsedAt` release | `pool::tests::a_policy_save_does_not_erase_a_concurrent_replica0_release` |
| CTL-48 | `replica.evict` is a dry run by default, refuses replica 0/unknown/root-mismatch/held/retained state, reports not-owned/weak-root-identity/root-only/unknown without deleting, evicts a healthy non-idle replica through trash with `deletedBytes`, and the CLI plans by default with `--yes` as the only execution switch | `admin::tests::evict_refuses_replica_zero_and_unknown_ids`, `admin::tests::evict_reports_a_held_claim_and_a_retained_journal`, `admin::tests::evict_plans_without_mutating_and_evicts_a_healthy_replica`, `admin::tests::evict_reports_an_adopted_replica_as_not_owned`, `admin::tests::evict_after_a_concurrent_sweep_reports_unknown`, `admin::tests::evict_refuses_a_symlinked_tug_or_replica_state_namespace`, `test/unit/cli.test.js` (`evicts one derived replica only with --yes`) |
| CTL-49 | A successful commit appends one advisory growth run (actual added store bytes and blobs, desired bytes) to a 20-run ring; a failed write is ignored, a removed state directory is not recreated, and `replica.list` reports per-replica growth and statvfs capacity without becoming a second replica counter | `session::tests::a_commit_records_advisory_growth_and_capacity`, `pool::tests::growth_does_not_recreate_a_removed_workspace` |
| CTL-50 | An iroh host parses and round-trips its relay/addrs; mixed `ssh`+`transport`, unknown kinds/keys and malformed node ids, relays or addresses are refused; the legacy `tug.json` stays SSH-only; `tug init --node` writes the transport form | `test/unit/iroh-transport.test.js` |
| CTL-51 | An iroh `JobHost` has no `ssh`/`port`, a 0.14 host reader rejects it, an old SSH record rewrites byte-identically, `StartRequest` accepts only the matching transport fields, and the helper argv/identity/resolution follow the frozen contract | `test/unit/iroh-transport.test.js` |
| CTL-52 | A run scans the local tree once: one `policy.compile` and one `scanWorkspace` whose snapshot feeds both the claim's desired digest and the sync; a prepared scan for another source or exclude set is ignored and the sync scans itself; run output carries `scan` counters (`scans`, `files`, `hashed`, `bytesHashed`, `walkMs`, `hashMs`) and phase timings | `test/unit/prepared-scan.test.js`, `test/unit/timing.test.js`, `test/unit/cli.test.js` |
| CTL-53 | `tug status --processes`/`tug_status processes:true` runs one fixed unmanaged `/proc` scan, joins paths with replica state, reports a FREE replica as unclaimed and keeps HELD/SYNCING/STALE/unknown separate, reports unavailable when the host forbids scratch, and asks `tug.processes` before connecting | `test/unit/processes.test.js`, `test/unit/cli.test.js`, `test/unit/plugin.test.js` |
| POOL-17 | `replica.evict` reuses the idle-eviction ownership proof without the age filter; a free adopted or weak-identity replica is reported, not deleted; a root-only or vanished slot is reported; the apply stages under the registry lock and measures/deletes outside it | `admin::tests::evict_plans_without_mutating_and_evicts_a_healthy_replica`, `admin::tests::evict_after_a_concurrent_sweep_reports_unknown` |
| CTL-42 | Foreground `never` on an old-agent adopted workspace uses `verifyOnly`, succeeds without a complete store, and reports `SYNC_REQUIRED` for an unpublished filtered manifest without touching excluded files | `test/integration/legacy-state.test.js`, `test/unit/operations.test.js` |
| POOL-13 | Leftover eviction trash is reclaimed by later sweeps; a failed state rename undoes the root rename, the sweep returns success, and other candidates are left intact for a later sweep | `pool::tests::a_failed_state_rename_undoes_the_root_rename_and_keeps_other_candidates`, `pool::tests::a_sweep_reclaims_leftover_trash` |
| CTL-43 | A damaged but existing replica stays a candidate but is retained: a corrupt derived state or a missing, non-directory or replaced root returns `RECOVERY_REQUIRED` with its cause and keeps its slot, while a never-committed materialization with an absent or Tug temporary-only root is wiped and claimed; a root with any other content is retained `ROOT_MISMATCH` `reason:"unrecorded"`; a missing replica 0 root stays claimable for `prefer:0`, `maxReplicas:1` and `createDerived:false`; when selection reaches a corrupt replica 0, the claim returns `STORE_CORRUPT` and does not continue to the next candidate | `agent/src/pool.rs` tests, `test/integration/recovery-safety.test.js` |
| CTL-44 | `verifyOnly` drift with a missing store blob is `STORE_CORRUPT` (with or without a stat baseline); with the blob present the tree is repaired and executes at the same generation | `test/integration/legacy-state.test.js` |
| CTL-45 | A 0.13 controller refuses a v0.12 agent after one connection with `UNSUPPORTED_PROTOCOL`; a 0.13 agent refuses a v0.12 journal with `STATE_TOO_OLD` and touches nothing | `test/integration/migration.test.js` with `TUG_AGENT_PREV_BIN` |
| POOL-14 | Idle time counts from the last recorded claim or release; an agent killed before recording its release leaves the claim time, so eviction can come sooner than a full idle period after the job ended; a dropped SSH connection ends in EOF and records the release normally | `agent/src/pool.rs` release/idle code path |

## Controller scan cache

| ID | Statement | Test |
|---|---|---|
| SCAN-01 | With no `ScanOptions` the scan is the 0.16.3 scan: `cache:off`, `saved:off`, no cache syscalls, `scans:1`; `verify` without a store stays off | `test/integration/scan-cache.test.js` (`no options is the 0.16.3 path...`), `test/unit/timing.test.js` |
| SCAN-02 | A cold scan writes the cache (`absent`/`written`, hashes every file); a warm scan hits every file (`loaded`, `hits=files`, `hashed=0`, `unchanged`) and does not rewrite the file; the directory is `0700`, the file `0600` | `test/integration/scan-cache.test.js` (`a cold scan writes...`), `test/unit/scan-cache.test.js` (`absent, written, loaded and unchanged`) |
| SCAN-03 | Content, mtime, ctime, size and mode changes, deletes, creates, hardlinks, swaps, file↔symlink/dir/FIFO transitions, narrowed/widened excludes and non-UTF-8 siblings all miss once and stay byte-identical to the uncached scan | `test/integration/scan-cache.test.js` (`every change misses...`) |
| SCAN-04 | A file inside the 3 s racy margin is hashed but not stored; after the margin it is stored and then hits. Clock skew suppresses new entries and keeps hits | `test/integration/scan-cache.test.js` (`a file inside the margin...`, `clock skew...`) |
| SCAN-05 | A path replaced between `lstat` and open is `unstable`, emits the read digest and is not stored; a failed descriptor `fstat` is unstable, never a scan failure | `test/integration/scan-cache.test.js` (`a path replaced between lstat and open...`, `a failed descriptor fstat...`) |
| SCAN-06 | Verify hashes every file, counts `verifyMismatches`, always emits the fresh digest and corrects the cached entry; a clean tree reports zero and unchanged | `test/integration/scan-cache.test.js` (`a poisoned digest...`) |
| SCAN-07 | Header, root, future time, payload size, checksum, count, tuple, path, ordering and duplicate failures discard the whole file; truncation at every sampled offset and 256 bit flips never load a different entry set | `test/unit/scan-cache.test.js` (`every malformed file...`, `a truncation...`, `256 single-bit flips...`), `test/integration/scan-cache.test.js` (`a truncated or bit-flipped cache...`) |
| SCAN-08 | A symlinked target is `discarded:symlink`, a group-writable file `discarded:permissions`, an oversized file `too-large`; a symlinked directory is `unavailable` and is never written through | `test/unit/scan-cache.test.js`, `test/integration/scan-cache.test.js` (`a symlinked or group-writable cache file...`, `a symlinked cache directory...`) |
| SCAN-09 | A cache written with a future clock, or loaded after a clock rollback, is discarded and the tree is scanned uncached | `test/integration/scan-cache.test.js` (`clock rollback and a future file...`) |
| SCAN-10 | Two roots keep separate files and never share entries; a replaced root inode discards its file | `test/integration/scan-cache.test.js` (`two roots...`, `a replaced root inode...`) |
| SCAN-11 | A store whose load/save rejects, throws or returns garbage leaves the scan result unchanged with `unavailable`/`failed`; a walk error still rejects and no save happens | `test/integration/scan-cache.test.js` (`a rejecting or garbage store...`, `a scan error is not masked...`) |
| SCAN-12 | A concurrent writer never causes a stored digest to disagree with its identity; four processes (two Node, two Bun) can save one root while it is mutated, and every published file decodes | `test/integration/scan-cache.test.js` (`never stores a digest...`, `four processes share one cache...`) |
| SCAN-13 | Node writes and Bun reads a cache and vice versa: `hits=files`, `hashed=0` and the digest equals the uncached scan | `test/integration/runtime-conformance.test.js` (`Node and Bun read each other's scan cache`) |
| SCAN-14 | `TUG_SCAN_CACHE` unset/`off`/unknown disables the cache and creates no store; `on` and `verify` build the store under the configured state root and set `scanVerify` only for `verify` | `test/unit/cli.test.js`, `test/unit/plugin.test.js` (`scan cache adapter policy`) |
| SCAN-15 | A `runWorkspace` with the cache commits the same manifest as off; the warm and verify runs are `sync.begin` noops with `scans=1`, and verify reports zero mismatches on a clean tree | `test/integration/scan-cache.test.js` (`on and off produce the same manifest...`) |
| SCAN-16 | `emptyScanStats`, `mergeScanStats` and `formatScanStats` carry the new counters and last-non-`off` statuses | `test/integration/scan-cache.test.js` (`empty, merge and format...`) |

## Context, transfers and read-only operations

| ID | Statement | Test |
|---|---|---|
| CTX-01 | Status and probe never create a replica root or state entry | `test/integration/protocol.test.js`, `test/unit/operations.test.js` |
| CTX-02 | `sync plan` is read-only, previews an absent replica and writes no journal | `test/unit/operations.test.js`, `test/integration/protocol.test.js` |
| CTX-03 | A lease is bound to the workspace that acquired it | `test/integration/protocol.test.js` |
| CTX-04 | `sync=plan` never executes a command | `test/unit/run.test.js` |
| CTX-05 | `cwd` stays relative to the root and rejects symlink or parent escapes | `test/integration/protocol.test.js` |
| CTX-06 | A scratch target is explicit and has no source or sync | `test/unit/scratch.test.js`, `test/unit/plugin.test.js` |
| XFR-01 | A regular file round-trips through scratch with size and digest verification | `test/integration/protocol.test.js` |
| XFR-02 | Symlinks, path traversal and non-regular files are refused | `test/integration/protocol.test.js` |
| XFR-03 | An existing destination is not overwritten by default | `test/integration/protocol.test.js` |
| XFR-04 | Jobs are addressed by id and owning session, not by the current workspace | `test/unit/jobs.test.js`, `test/unit/supervised.test.js` |
| XFR-05 | A background exec carries the synchronized generation | `test/unit/supervised.test.js` |
| WS-07 | A project without a workspace file is `CONFIG_MISSING` with a `tug init` hint; init then loads and no default excludes are created | `test/unit/config.test.js` |
| WS-08 | Two checkout-scoped projects with the same basename get different workspace ids | `test/unit/config.test.js` |
| WS-09 | A real project without a project file does not borrow the configured default | `test/unit/config.test.js` |
| WS-10 | A panel save or init over an existing host registry keeps checkout identity and writes no default excludes | `test/unit/config.test.js` |
| WS-18 | `workspace.list` reports managed, scratch and unreadable entries, sorted by id, without writing or taking a claim; its only lock is a momentary shared non-blocking probe, a concurrent claim may show `HELD`/`SYNCING`, and a probe collision makes an exclusive acquisition retry briefly rather than fail, while a real holder fails immediately | `admin::tests::list_reports_managed_scratch_and_unreadable_entries`, `workspace::tests::acquire_claim_lock_retries_a_shared_probe`, `workspace::tests::acquire_claim_lock_does_not_wait_for_an_exclusive_holder` |
| WS-19 | `workspace.remove` dry-run mutates nothing; adopted replica 0 and adopted scratch roots survive; created replica 0 and created scratch roots with a matching identity are deleted; a second remove is a no-op; with `expectUnknown:true` a registration that appeared after the list is `PLAN_STALE` on the dry run and the apply while a genuine ghost still heals its state tombstone | `admin::tests::remove_dry_run_keeps_everything_and_adopted_keeps_the_root`, `admin::tests::remove_created_deletes_the_replica_zero_root`, `admin::tests::remove_scratch_keeps_the_root_and_second_remove_is_a_noop`, `session::tests::a_running_scratch_job_blocks_removal_and_keeps_its_entry`, `admin::tests::expect_unknown_refuses_a_registered_workspace`, `session::tests::workspace_list_and_remove_default_to_a_dry_run`, `test/unit/cli.test.js` (`lists and removes with only a host registry`) |
| WS-27 | A managed scratch entry is unregistered by TTL or removal but its adopted/legacy root is kept; a created root is deleted only with a recorded birth time and a `Same`/`Renumbered` identity; a running claim-less job or transfer holds `scratch.lock` shared and makes removal `WORKSPACE_BUSY`; an expired entry is swept on the next unmanaged open; `lastUsedAt` falls back to `createdAt`; the open reports `statvfs` space | `session::tests::scratch_ttl_sweeps_created_roots_but_keeps_adopted_roots`, `session::tests::a_running_scratch_job_blocks_removal_and_keeps_its_entry`, `session::tests::a_transfer_get_holds_the_scratch_lock_until_the_file_is_spooled` |
| XFR-09 | A managed `transfer.put`, `transfer.get` and `artifact.open` take the replica's shared claim for the operation's lifetime: an exclusive claim refuses each with `WORKSPACE_BUSY` and `data:{replicaId}` before a path or upload temp is touched, the upload temp appears only after the guard, an open upload or transfer read makes `replica.claim` fail with `REPLICA_POOL_EXHAUSTED` until `stream.end`/spooling ends, and a scratch transfer keeps `scratch.lock` | `session::tests::a_managed_claim_refuses_transfers_and_artifact_reads`, `session::tests::a_managed_transfer_get_holds_the_shared_claim_until_spooled`, `session::tests::a_managed_upload_holds_the_shared_claim_until_stream_end` |
| WS-28 | `workspace.list {sizes:true}` walks each root without following symlinks or crossing mounts, shares a 1,000,000-entry budget across the response, reports `complete:false` when it stops early, and holds no claim or registry lock; `sizes` is off by default | `admin::tests::size_walks_respect_the_entry_budget_and_do_not_follow_symlinks`, `test/unit/cli.test.js` (`lists a managed workspace and removes it only with --yes`) |
| WS-29 | A removal computes its decisions under the registry lock but measures `deletedBytes` only from the staged trash after the lock is released; a dry run measures the same plan without the lock | `admin::tests::remove_measures_deleted_bytes_outside_the_registry_lock` |
| WS-20 | `workspace.remove` refuses a held claim, a journal and a root mismatch | `admin::tests::remove_refuses_a_held_claim_or_a_journal_and_a_root_mismatch` |
| WS-30 | `workspace.remove` probes each claim file exclusively, so a running managed upload or artifact read (shared holder) is `WORKSPACE_BUSY` with a holder; once the stream ends, removal succeeds | `session::tests::workspace_remove_refuses_an_open_managed_upload` |
| WS-21 | A created replica-0 root is kept with `rootKept:true` and `rootIdentity:"unverifiable"`/`"replaced"`/`"missing"` when its identity no longer proves Tug ownership | `admin::tests::created_root_with_a_weak_identity_is_kept_and_reported` |
| WS-22 | A foreign numeric directory under `<root>.tug/replicas/` with no readable state is retained, not deleted, while the workspace state entry is removed | `admin::tests::a_foreign_numeric_directory_under_tug_replicas_is_retained` |
| WS-23 | Removal stages every doomed path under `.tug/trash/`/`replicas/.trash-`/`.remove-<id>@` before deleting; a path recreated at the old root after staging is not deleted; a failed rename rolls back completed moves and leaves no tombstone; a symlinked/non-directory `.tug`, `.tug/replicas`, `.tug/trash` or `<state>/replicas` refuses the call, and `remove a` collects only `a`'s tombstone | `admin::tests::removal_deletes_only_tombstones_not_a_recreated_root`, `admin::tests::rename_rollback_restores_completed_moves_and_leaves_no_tombstones`, `admin::tests::remove_dry_run_keeps_everything_and_adopted_keeps_the_root`, `admin::tests::symlinked_tug_or_replica_state_namespaces_refuse_removal`, `admin::tests::remove_matches_only_its_own_tombstone` |
| WS-24 | A dry-run removal reports the same keep/delete/retain decisions that execution applies | `admin::tests::remove_dry_run_keeps_everything_and_adopted_keeps_the_root`, `admin::tests::a_foreign_numeric_directory_under_tug_replicas_is_retained` |
| WS-25 | A derived replica whose recorded identity is weak (unverifiable, replaced, missing or absent), whose origin is not `created`, or whose stored root differs is retained with its eviction proof while the workspace state is removed | `admin::tests::derived_root_with_a_weak_identity_is_retained`, `admin::tests::derived_roots_use_the_eviction_proof` |
| WS-26 | A workspace id ending in `.managed-legacy` is reserved: open is `INVALID_REQUEST`, `tug init --name` is `config-invalid`, and removing the conversion backup still reports `removed:false, reason:"unknown"` | `admin::tests::the_managed_legacy_suffix_is_not_a_valid_workspace_id`, `test/unit/config.test.js` (`init refuses the reserved managed-legacy suffix`), `admin::tests::a_managed_legacy_backup_is_not_a_workspace_and_never_blocks_an_open` |
| HOST-01 | A host's `allow` limits workspace, scratch and transfer operations | `test/unit/config.test.js` |
| HOST-04 | An explicit empty allowlist denies every operation | `test/unit/config.test.js` |
| HOST-02 | Invalid host operation names are refused | `test/unit/config.test.js` |
| HOST-03 | An idle supervisor of another version is replaced; a busy one defers | `test/unit/health.test.js` |
| HOST-12 | Pool policy defaults to 4/168, accepts 16/8760, rejects out-of-range values and reaches claims | `test/unit/config.test.js`, `test/unit/operations.test.js`, `test/unit/supervisor.test.js` |

## Host selection

| ID | Statement | Test |
|---|---|---|
| SEL-01 | A project without `hosts` uses every host in the global registry | `test/unit/config.test.js` |
| SEL-02 | A present `hosts` allowlist restricts the registry | `test/unit/config.test.js` |
| SEL-03 | `requires` keeps only hosts carrying every tag | `test/unit/config.test.js` |
| SEL-04 | An explicit host that lacks a required tag is refused | `test/unit/config.test.js` |
| SEL-05 | An empty allowlist, duplicate alias or duplicate requirement is refused, and an empty allowlist stays repairable in the panel | `test/unit/config.test.js` |
| SEL-06 | A replica root must target a selected host | `test/unit/config.test.js` |
| SEL-07 | Removing a registry host is refused while another project names it in `hosts` or `roots`; implicit projects follow the registry | `test/unit/config.test.js` |
| SEL-08 | A new project registered by `tug init` omits the allowlist and uses the registry | `test/unit/config.test.js` |
| SEL-09 | Panel read and save routes use the default project for a projectless chat | `test/unit/service.test.js` |

## Default workspace

| ID | Statement | Test |
|---|---|---|
| PROJ-01 | A projectless OpenChamber chat uses the configured default project | `test/unit/config.test.js`, `test/unit/service.test.js` |
| PROJ-02 | A real project without Tug configuration never borrows the default | `test/unit/config.test.js` |
| PROJ-03 | `tug_hosts` lists the global registry without a project or default | `test/unit/cli.test.js` |
| PROJ-04 | `tug default` sets, shows and clears the default | `test/unit/cli.test.js` |
| PROJ-05 | A fresh self-init needs an explicit excludes list and writes no file without one | `test/unit/config.test.js`, `test/unit/plugin.test.js` |
| PROJ-06 | An HTTPS remote finds an SSH-spelled project and copies its settings | `test/unit/config.test.js` |
| PROJ-07 | An ambiguous equivalent match lists the ids and refuses | `test/unit/config.test.js` |
| PROJ-08 | `from` copies by URL and by 32-hex id without moving or deleting the source | `test/unit/config.test.js` |
| PROJ-09 | A name-scoped source is refused on the tool path; the CLI `--force` path may copy it | `test/unit/config.test.js`, `test/unit/cli.test.js` |
| PROJ-10 | An unknown `from` source is an error | `test/unit/config.test.js` |
| PROJ-11 | An existing project is returned byte-identically and asks for no permission | `test/unit/config.test.js`, `test/unit/plugin.test.js` |
| PROJ-12 | Legacy `tug.json` and an OpenChamber internal chat directory are refused | `test/unit/config.test.js`, `test/unit/plugin.test.js` |
| PROJ-13 | Invalid excludes and a denied `tug.init` leave no file; `hosts.json` is byte-identical; mode is 0600 | `test/unit/config.test.js`, `test/unit/plugin.test.js` |
| PROJ-14 | Parallel creates have one winner; a worktree shares the project file with another workspace id; an origin rename recovers from the previous URL | `test/unit/config.test.js` |

## Detached jobs

| ID | Statement | Test |
|---|---|---|
| JOB-01 | A background job survives an OpenCode runtime restart | live gate + model in `test/unit/supervised.test.js` |
| JOB-02 | An old running record is interrupted, never resumed | `test/unit/supervisor.test.js` |
| JOB-03 | A new plugin instance can cancel an old job | `test/unit/supervised.test.js` |
| JOB-04 | A terminal job produces one resuming notification | `test/unit/supervised.test.js` |
| JOB-05 | Closing the agent session kills the remote process group | `test/integration/protocol.test.js` |
| JOB-06 | Without the service the plugin falls back to the runtime-bound path | `test/unit/supervised.test.js` |
| JOB-07 | The spool is `0700`/`0600` and carries no environment in job records | `test/unit/job-store.test.js` |

## Replica pool, claims and store

| ID | Statement | Test |
|---|---|---|
| POOL-01 | A contended replica is skipped for another free replica; no claim waits | `pool::tests::contention_moves_to_another_replica_and_affinity_reuses_it` |
| POOL-02 | Exhaustion returns `REPLICA_POOL_EXHAUSTED` with holders and maxReplicas | `pool::tests::exhaustion_reports_holders`, `session::tests::replica_pool_exhaustion_has_structured_holders` |
| POOL-03 | A free replica last used by the same owner is reused before MRU order | `pool::tests::contention_moves_to_another_replica_and_affinity_reuses_it` |
| POOL-04 | A stale replica 0 is skipped by pool claims; a derived replica is created or reused, and a stale derived replica heals on claim | `pool::tests::stale_replica_zero_requires_recovery_but_derived_replica_heals` |
| POOL-10 | Explicit `prefer:0` and `maxReplicas:1` return `RECOVERY_REQUIRED` with `replicaId:0` while c0 is stale, never a substitute | same test |
| POOL-11 | `workspace.lease` requires `recovery:true` + `txnId`, claims replica 0 only as the admin/recovery lock, returns `WORKSPACE_BUSY` while held, and is refused when there is no journal | `session::tests::replica_pool_wire_modes_and_lease`, `test/integration/invariant.test.js`, `test/integration/failure.test.js` |
| POOL-05 | Claim-time eviction removes only free, idle, Tug-created replicas `k>=1` with loadable state/manifest and a strong recorded birth-time identity; replica 0, held replicas and weak or adopted identities survive; release refreshes idleness; untracked files go with the tree | `pool::tests::claim_start_sweep_evicts_an_idle_derived_replica`, `pool::tests::an_idle_replica_without_a_birth_time_is_held`, `test/integration/recovery-safety.test.js` |
| POOL-15 | A derived root with no journal or committed state is wiped only when absent or Tug temporary-only; anything else is retained `ROOT_MISMATCH` `reason:"unrecorded"` by healing and eviction, keeps its slot and is reported by `replica.list`; a full pool or `prefer` reports the cause instead of bare exhaustion | `pool::tests::a_removed_state_directory_does_not_wipe_a_derived_root`, `pool::tests::a_state_directory_without_committed_state_retains_a_nonempty_root`, `pool::tests::a_full_pool_with_an_unrecorded_root_reports_recovery` |
| POOL-16 | Eviction is refused with `evictionHold:"weak-root-identity"` without a birth time or recorded identity, and `"not-owned"` for an adopted derived replica; the root survives | `pool::tests::an_idle_replica_without_a_birth_time_is_held`, `pool::tests::an_idle_replica_without_a_recorded_identity_is_held`, `pool::tests::an_idle_adopted_derived_replica_is_not_evicted`, `test/integration/recovery-safety.test.js` |
| POOL-06 | `workspace.lease` maps to replica 0 on `lease.lock` and returns a claimId | `pool::tests::admin_lock_maps_to_replica_zero`, `session::tests::replica_pool_wire_modes_and_lease` |
| POOL-07 | `replica.list` is read-only and reports FREE/HELD/SYNCING/STALE | `pool::tests::list_is_read_only_and_reports_syncing_stale` |
| POOL-08 | Pool policy (`maxReplicas`, idle) round-trips through `pool.json` | `pool::tests::materialized_pool_policy_round_trips` |
| POOL-09 | A claim covers sync plus exec and rejects a second concurrent job | `session::tests::replica_pool_wire_modes_and_lease`, `test/integration/protocol.test.js` EXEC-09 |
| STORE-01 | A manifest is published only with all blobs and is verified on load; corrupt/missing falls back | `store::tests::published_manifest_loads_and_corrupt_is_ignored` |
| STORE-02 | GC protects replica manifests, journals and pins; deletes only old unreferenced files | `store::tests::gc_protects_referenced_blobs_and_manifests`, `store::tests::gc_protects_journals_and_pins` |
| STORE-03 | GC skips while a sync holds the shared store lock | `store::tests::gc_skips_while_a_sync_holds_the_shared_lock` |
| STORE-04 | Dry-run reports without deleting; grace age is overridable | `store::tests::dry_run_reports_without_deleting` |
| STORE-05 | Replica 0's legacy manifest is backfilled only when every blob exists | `store::tests::backfill_requires_every_blob` |
| SYNC-19 | `sync.begin` returns `noop`, `known` or `entries` and seeds known transactions | `session::tests::replica_pool_wire_modes_and_lease` |
| SYNC-20 | Drift is detected by lstat and repaired from the store without hashing | `pool::tests::verify_repairs_drifted_file_from_store`, `stat::tests` |
| SYNC-21 | The stat cache records no directory mtimes and is strict about ctime/ino/size; a cache without the current `schema` is untrusted | `stat::tests::capture_and_verify_detects_changes`, `stat::tests::a_cache_without_the_current_schema_is_untrusted` |
| WS-14 | A journal with a held claim is SYNCING; the same journal with a free claim is STALE/RECOVERY | `pool::tests::list_is_read_only_and_reports_syncing_stale`, `test/integration/failure.test.js` |
| SYNC-22 | Apply never copies controller mtimes and a repaired file's mtime stays above the previous watermark | `pool::tests::repair_keeps_mtime_monotonic` |
| SYNC-23 | `sync.previewBegin.replicaId` previews the selected replica's committed manifest; missing derived replica is `REPLICA_UNKNOWN`; preview writes nothing | `session::tests::preview_can_target_a_derived_replica` |
| WS-15 | `workspace.open {unmanaged:true}` creates a private root and `scratch.json` bookkeeping with no state/manifest/journal; transfer and claim-less exec work there; a managed open of the same root under another id is `WORKSPACE_ROOT_CONFLICT`; unmanaged open of a managed workspace is `WORKSPACE_MANAGED`; a cached object is not proof, so a removed entry or a re-registered id at another root is `WORKSPACE_UNMANAGED`; a running scratch job blocks removal and leaves no recreated state after its entry is gone | `session::tests::unmanaged_scratch_open_and_exec_without_claim`, `session::tests::exec_start_rejects_a_cached_scratch_object_registered_to_another_root`, `session::tests::exec_start_refuses_a_removed_managed_workspace_without_a_claim`, `session::tests::a_running_scratch_job_blocks_removal_and_keeps_its_entry` |
| EXEC-10 | `exec.start` under a claim checks the manifest and verifies the replica; verify/repair is filtered by the claim's excludes | `session::tests`, `test/integration/strategy-d.test.js` |
| XFR-08 | `artifact.open`/`transfer.get` resolve an optional `replicaId`; an unknown id is `REPLICA_UNKNOWN` | `session::tests::replica_pool_wire_modes_and_lease` (artifact), shared root resolver for transfer |

## Ownership and the invariant

| ID | Statement | Test |
|---|---|---|
| INV-01 | `adopt=true` consents to M0; a pre-existing file not in the source is an owned delete on the first sync, while a path created after M0 is foreign and `OWNERSHIP_REQUIRED` | `agent/src/sync.rs` tests, `test/integration/invariant.test.js` |
| INV-02 | A grant carries the matcher and the canonical foreign digest, is written with the generation, survives a later sync under the same matcher, and covers later foreign paths | `agent/src/sync.rs` tests, `test/integration/invariant.test.js` |
| INV-03 | A created replica owns its non-excluded area and sweeps foreign paths without a grant; excluded and mount paths remain | `agent/src/sync.rs` tests |
| INV-04 | Removing an exclusion that would overwrite an existing path needs a grant on every origin; a missing stored policy with a changed or absent digest is conservative | `agent/src/sync.rs` tests |
| INV-05 | A legacy state without the ownership fields is adopted with no grant, no policy and no root identity | `agent/src/sync.rs` tests |
| INV-06 | Classification is by byte-exact path: a recycled inode, a hardlink and a rename never make a foreign path managed; a hardlink is only unlinked | `agent/src/sync.rs` tests |
| INV-07 | A missing, corrupt or stale stat cache does not change ownership classification | `agent/src/sync.rs` tests |
| INV-08 | Alias detection is a read-only per-pair inode check independent of the probe: a directory alias is entered under the managed spelling and never deleted; a desired-only sibling with no exact disk entry is an overwrite needing a grant; a foreign `foo` and a new `Foo` on a folding filesystem is not a silent alias | `agent/src/sync.rs` tests, `test/integration/strategy-d.test.js` |
| INV-09 | Two new names that fold to one entry are `NAME_COLLISION` before a journal; an exact filesystem keeps `Foo` and `foo`; a preview treats uncached names as exact and its collision is a hint, while the claim-time probe is authoritative | `agent/src/sync.rs`, `agent/src/probe.rs`, `agent/src/session.rs` tests, `test/integration/protocol.test.js` |
| INV-10 | File→directory, directory→file and file↔symlink transitions complete without `UNSUPPORTED_METADATA` and clear the journal | `agent/src/sync.rs` tests |
| INV-11 | A pure sweep keeps the generation and runs deepest first; a replaced delete target is skipped as `changed`; a replaced ownership overwrite is recoverable `PLAN_MISMATCH` after `applying`; resume is idempotent and uses the journal grant; the sweep never enters an excluded directory and retains/reports a mount or a directory with retained content | `agent/src/sync.rs` tests, `test/integration/strategy-d.test.js` |
| INV-12 | Every claim sweeps at plan/commit, at a no-op, and at an exec before the invariant was established under that claim; after a first exec a later exec verifies/repairs (filtered by the claim's excludes) and keeps the first command's output. An adopt preview scans an unmanaged root read-only | `agent/src/session.rs` tests, `test/integration/invariant.test.js`, `test/integration/strategy-d.test.js` |
| INV-13 | Root identity classes are `Same`, `Renumbered`, `Unverifiable` (retained with `reaccept:true` and a digest) and `Replaced`/`Missing` (`reaccept:false`); only `Same`/`Renumbered` pass without consent, and a root with no journal or committed state is `ROOT_MISMATCH` `reason:"unrecorded"` | `workspace::tests::root_identity_compare_cases`, `pool::tests::a_renumbered_root_is_accepted_without_consent`, `pool::tests::an_unverifiable_root_is_retained_with_a_consent_digest`, `pool::tests::a_replaced_root_is_never_reaccepted`, `test/integration/strategy-d.test.js` |
| INV-14 | `tug workspaces own` lists the paths, does not grant without `--yes`, and grants exactly the listed set with it | `test/unit/cli.test.js` |
| INV-15 | A non-UTF-8 name or special file outside an excluded subtree is `UNSUPPORTED_METADATA` with `path` and `reason`; an excluded subtree is not entered; a destination that rewrites names without folding is refused as `non-preserving` before the plan; a type conflict is refused as `type-conflict` with `retained` | `agent/src/sync.rs` tests, `test/integration/strategy-d.test.js` |
| INV-16 | Names fold with full NFD and full default case folding: `é` NFC/NFD, `ß`/`ss` and Greek sigma pairs classify correctly, and an exact filesystem never folds | `agent/src/probe.rs` tests |
| INV-17 | A 0.12 journal is `STATE_TOO_OLD` and untouched; a 0.13 controller refuses a 0.12 agent after one connection; removed fields (`contract`, `leaseId`, `preserve`, `deleteManaged`) are `INVALID_REQUEST` | `test/integration/migration.test.js`, `test/integration/clean-break.test.js` |
| INV-18 | A managed directory replaced by a user file is repaired; a managed file replaced by a directory is swept and restored in sync and exec; a crash at any fault point recovers to the same generation and manifest | `test/integration/strategy-d.test.js` |
| INV-19 | A directory Tug creates after commit is adopted only when the directory check holds: it receives the manifest mode, is never deleted and no third-party child is touched; a non-planned child blocks as `replaced` | `sync::tests::a_transition_to_a_directory_adopts_only_a_directory_whose_check_holds` |
| INV-20 | `Same` requires both `dev` and `ino` equal, with birth equal or absent on at least one side; a missing recorded birth time is not evidence of a replacement. Eviction refuses a derived replica with no recorded birth time (`evictionHold:"weak-root-identity"`) and accepts a recorded birth on a renumbered device | `workspace::tests::root_identity_compare_cases`, `pool::tests::an_idle_replica_without_a_birth_time_is_held`, `pool::tests::eviction_accepts_a_renumbered_root` |
| INV-21 | `replica.claim` accepts an unverifiable root only with `prefer == acceptRoot.replicaId` and the exact digest; a wrong digest is `PLAN_STALE`, `Replaced`/`Missing` are `ROOT_MISMATCH` and write nothing, and success writes the current identity, `origin:"adopted"` and `ownership:null` | `pool::tests::an_unverifiable_root_is_retained_with_a_consent_digest`, `pool::tests::a_wrong_consent_digest_is_plan_stale`, `pool::tests::consent_requires_prefer_to_name_the_replica`, `test/integration/recovery-safety.test.js` |
| INV-22 | `workspace.lease` accepts a replica-0 unverifiable root with `acceptRoot:{consentDigest}` after `recovery:true`+`txnId`; consent rewrites a schema-3 journal's root identity and `pre[].dev`, clears `ownershipGrant`, then writes the state; the journal grant is not restored | `sync::tests::consent_rewrites_a_renumbered_journal`, `sync::tests::resume_remaps_a_renumbered_device_without_consent`, `session::tests::workspace_lease_consent_clears_the_journal_grant`, `session::tests::workspace_lease_requires_the_journal_txn_id`, `pool::tests::claim_consent_clears_the_journal_grant_before_resume`, `test/integration/recovery-safety.test.js` |
| INV-23 | `replica.list` reports a root `ROOT_MISMATCH` (with digest when `Unverifiable`) ahead of a journal's generic `RECOVERY_REQUIRED`; a schema-3 `applying` journal without `rootIdentity` is `STORE_CORRUPT`; schema 2 is `STATE_TOO_OLD` | `pool::tests::replica_list_prefers_root_consent_over_a_journal`, `sync::tests::an_applying_journal_without_root_identity_is_corrupt`, `sync::tests::a_schema_two_journal_is_state_too_old` |
| INV-24 | Consent clears the journal's `ownershipGrant` in the same journal rewrite on claim and lease paths; a resumed transaction cannot restore a grant shown for the previous root, and the next sync requires a fresh grant only when foreign paths are present | `pool::tests::reaccept_root_clears_the_journal_grant`, `pool::tests::claim_consent_clears_the_journal_grant_before_resume`, `pool::tests::no_journal_consent_clears_a_state_grant`, `session::tests::workspace_lease_consent_clears_the_journal_grant` |
| INV-25 | `recover` with `acceptRoot` and no replica-0 journal is `INVALID_REQUEST` naming `tug sync --apply --accept-root 0:<digest>`; without `acceptRoot` the blocked report is unchanged, and a journaled replica 0 whose recovery fails on an unverifiable root prints the recover consent command | `test/unit/operations.test.js`, `test/unit/cli.test.js` |
| INV-26 | An unresumable journal is listed ahead of a root consent; a no-state applying journal with an `Unverifiable`/`Replaced` root is `ROOT_MISMATCH` `reaccept:false` and is never wiped | `pool::tests::an_unresumable_journal_wins_over_root_consent_in_the_list`, `pool::tests::a_first_materialization_with_a_replaced_journal_root_is_reported` |
| INV-27 | `.tug-tmp-*` is an ordinary name, never a special ownership class: a stray one in a created root is swept as a foreign delete by establish and commit; a managed file or directory with that name survives both; an unmanaged non-empty `.tug-tmp-*` directory is entered, so a parent directory-to-file transition removes it without `enotempty`; in an adopted root a stray one is a foreign delete requiring the grant, and survives `OWNERSHIP_REQUIRED` without it | `sync::tests::a_created_root_sweeps_a_stray_tug_temporary_as_foreign`, `sync::tests::managed_tug_temporary_names_are_ordinary_manifest_paths`, `sync::tests::a_temporary_directory_is_entered_for_a_directory_to_file_transition`, `sync::tests::an_adopted_root_needs_a_grant_for_a_foreign_tug_temporary` |

## Recovery, failure, performance

| ID | Statement | Test |
|---|---|---|
| FAIL-01 | Disconnect at begin, entries, plan, blob and commit is recoverable | planned |
| FAIL-02 | Disk full fails before a generation is committed | `test/integration/failure.test.js` (simulated) |
| FAIL-03 | Output flood blocks at the spool limit and never grows memory | planned |
| FAIL-04 | 200k files plan/commit within a documented time and memory bound | planned |
| FAIL-05 | Symlink traversal attempts are refused | partially (path validation) |

Planned rows are the definition of the failure-injection suite; they are not implemented yet and are
not claimed as done.

## Known limitation: root ancestry and the post-check delete window

The removal guards cover Tug's own names: `<root>.tug`, `<root>.tug/replicas`,
`<root>.tug/trash` and `<state>/replicas` must be real directories, never symlinks or
non-directories. They do not cover a symlinked **ancestor** of the configured root, or a swap of
the root path between the guard and the delete that runs outside the registry lock. The idle sweep
follows the same root path and shares both limitations. The guarantee is therefore against
concurrent Tug processes and ordinary user files, not an adversary with same-user write access to
the root's parent directory. See
`admin::tests::symlinked_tug_or_replica_state_namespaces_refuse_removal`.

`replica.evict` stages the root and the state in one rollback-protected rename set, but a crash
between the two renames leaves the root in `<root>.tug/trash` and the state in place. The next
`replica.evict` finds the state without its root and reports it as retained; `tug workspaces
remove` clears the state and the staged root trash. This slice does not change the staging order.
