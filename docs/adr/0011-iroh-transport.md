# ADR-0011: iroh transport

**Status:** accepted

## Context

Fleet's agent is a process, not a service. Protocol 1.3 defines a connection as a session: the
controller spawns `fleet-agent stdio`, and EOF ends it (ADR-0006, ADR-0009). ADR-0010 made transport
one seam with one adapter, SSH stdio, and deferred identity, pairing, allowlist, relay and lifecycle
to this ADR.

SSH assumes a reachable sshd, a network path and a key the controller holds.
iroh dials a peer by public key over QUIC and uses a relay when NAT or a firewall blocks a direct
path. A second adapter reaches those nodes without changing the agent or the wire protocol.

Three identities stay distinct:

- the **alias** names a host in configuration, display and `fleet.job.cancel`;
- the **endpoint** is the machine and key the bytes reach (`iroh:<nodeId>` here);
- the **credentials** are the keys that set up the transport, not a shared secret.

## Decision

### Processes and streams

`fleet-connector` runs on the node. It accepts QUIC, enforces the allowlist, fixes the agent argv
and a minimal environment, and spawns exactly one `fleet-agent stdio` per session. The agent gains
no listener.

`fleet-iroh` runs on the controller as a per-session process. It dials one node ID and bridges its
local stdin and stdout to one bidirectional QUIC stream, and the agent's stderr to one
unidirectional stream (connector → helper). No extra framing: the stream carries protocol bytes
unchanged.

```
fleet-iroh id --key <path>
fleet-iroh connect --node <nodeId> --key <path> [--relay n0|disabled|<url>] [--addr <ip:port>]...
                   [--connect-timeout-ms 10000]
```

`id` prints the lowercase hex endpoint ID and creates the key if it is absent. `connect` is the
spawned mode: protocol bytes on stdin/stdout, diagnostics on stderr. The key is 32 raw bytes with
mode 0600; `connect` requires it and never creates it, and an existing key with group or other
permission bits is refused. The controller resolves `FLEET_IROH_KEY` or
`<FLEET_STATE_DIR or ~/.local/state/openchamber-fleet>/iroh.key`, and the helper from
`FLEET_IROH_BIN` (relative to the working directory) or `fleet-iroh` on `PATH`. A missing helper is
a clear transport error, never an SSH fallback. The connect deadline defaults to 10 s and the flag
exists so tests can shorten it.

One QUIC connection and one bidi stream carry one agent session; a second session MUST NOT share
the connection. A persistent helper would be a second lifecycle with its own admission and fencing,
and needs its own ADR. Both sides MUST refuse 0-RTT.

The ALPN is `openchamber-fleet/agent-stdio/1`.

The connector MUST close the agent's stdin first and MUST NOT signal first: the agent has no signal
handler and exec jobs run in their own process group, so a signal-first teardown leaks work. When
the controller→node direction ends, the connector closes stdin and then escalates a bounded grace →
SIGTERM → SIGKILL to the agent's process group. The grace is `shutdownGraceMs` (default 5 s). The side that
reads the last byte closes the connection; for stdout that is the helper. Helper exit status
is the transport outcome, not the agent's exit code: `AgentTransport` has no exit-code field and the
client reacts to EOF.

Helper exit codes:

| Code | Slug | Meaning |
|---|---|---|
| 0 | `ok` | normal close path |
| 1 | — | unassigned; an unclassified failure exits 10 |
| 2 | `usage` | bad command line |
| 3 | `config` | invalid key, node ID, relay or address |
| 4 | `unreachable` | no QUIC connection within 10 s |
| 5 | `denied` | allowlist refusal or revocation |
| 6 | `busy` | session limit |
| 7 | `agent-unavailable` | agent could not be started |
| 8 | `lost` | no clean close |
| 9 | `shutdown` | helper asked to stop |
| 10 | `internal` | unexpected helper failure |

The helper writes one diagnostic line to stderr when it fails: `fleet-iroh: <slug>: <message>`;
peer-controlled text in it is escaped and length-bounded. Each side caps forwarded agent stderr at
64 KiB and keeps draining. The connector reserves room for its own
`[fleet-connector: dropped N bytes]` marker inside that budget, so the helper forwards it; a
misbehaving node is cut off by the helper's `[fleet-iroh: dropped N bytes]` marker. Stderr MUST NOT
backpressure the framed stream.

Close codes:

| Code | Name | Meaning |
|---|---|---|
| 0 | `OK` | normal end |
| 1 | `DENIED` | controller not allowlisted |
| 2 | `BUSY` | session limit or admission refusal |
| 3 | `AGENT_UNAVAILABLE` | the connector could not spawn the agent |
| 4 | `SHUTDOWN` | connector or helper is stopping |
| 5 | `PROTOCOL` | extra stream or transport misuse |
| 6 | `REVOKED` | the allowlist no longer admits the peer |
| 7 | `INTERNAL` | unexpected connector failure |

Timeouts mirror the SSH adapter:

| Timer | Value | Behaviour |
|---|---|---|
| Connect | 10 s | below the client's 15 s `session.initialize` timeout; expiry exits 4 |
| Keep-alive | 15 s | one QUIC keep-alive per interval |
| Idle | 60 s | no keep-alive response marks the session lost; a running command is not aged out |

The mapping is fixed in `CloseCode::helper_exit` (`transport/src/lib.rs`) and
`transport/src/client.rs`: `BUSY` and `SHUTDOWN` map by name, `DENIED` and `REVOKED` report as
`denied`, `PROTOCOL` and `INTERNAL` as `internal`, and an unknown close code is `internal`.

### Identity, pairing, authorization

Identity is the iroh endpoint ID: the Ed25519 raw public key, rendered as 64 lowercase hex
characters. `endpointIdentity` for this adapter is `iroh:<nodeId>`. Relay URLs and direct addresses
are routing hints and MUST NOT be part of identity or endpoint-bound approvals.

Mutual pinning: the controller names the node ID in its host config, and the node holds an allowlist
of controller endpoint IDs. The default is deny, and an empty allowlist accepts nothing. There is
no shared secret, no ticket and no trust-on-first-use.

Pairing is out-of-band: `fleet-connector id` prints the node ID for the controller's host entry, and
`fleet-iroh id` prints the controller ID for the node's allowlist.

The allowlist is re-read atomically per accept. A missing, malformed or group/other-writable
allowlist denies everything. Live sessions are revalidated every 30 s against the same check; a
revoked session is torn down through the normal stdin-EOF path and the connection is closed with
`REVOKED`.

The connector fixes argv (`stdio`) and the environment; the client never chooses the agent path or
arguments. This is the equivalent of `authorized_keys` `command=`.

Limits are 16 sessions per peer and 64 globally, one bidi and one stderr stream per connection, no
others. A connection over a limit is closed with `BUSY` before any spawn. CPU, memory and task
limits belong in the systemd unit, not in connector code.

The connector enforces only what sshd enforced at the network boundary: authentication, admission,
session limits, fixed argv and environment. It MUST NOT parse protocol frames, inspect paths, or
duplicate controller-side `allow` policy.

### Relay and discovery

The default is the n0 relay, so NAT works without a VPN. Payload stays end-to-end encrypted; the
relay sees endpoint IDs, addresses, timing and volume.

Config can select a custom relay URL or `direct` (`relay: "disabled"`), which disables relay and
discovery and requires a reachable UDP address. The controller helper resolves and never publishes:
no pkarr publish and no portmapper. `direct` therefore means neither relay nor n0 discovery.

The connector parses this configuration as `ConnectorConfig` version 1: strict JSON, unknown keys
rejected, every path absolute. The NixOS module writes it to `/etc/openchamber-fleet/connector.json`.

### Configuration and durable jobs

`hosts.json` gains an additive form:

```json
{
  "version": 1,
  "hosts": {
    "workstation": { "ssh": "philipp@10.10.100.20" },
    "edge": {
      "transport": {
        "kind": "iroh",
        "nodeId": "<64 lowercase hex>",
        "relay": "https://relay.example/",
        "addrs": ["203.0.113.7:41641"]
      },
      "tags": ["linux"],
      "allow": ["workspace", "transfer"],
      "maxReplicas": 4,
      "replicaIdleHours": 168
    }
  }
}
```

An entry carries `ssh`/`port` or `transport`, never both; a mixed entry is rejected. SSH entries
keep `ssh`/`port` and serialize byte-identically, including the omitted `port` at 22. The legacy
`fleet.json` stays SSH-only. `relay` is `"n0"`, the string `"disabled"` or a relay URL; omitting it
means n0. `addrs` is an optional list of UDP socket addresses. The controller implements the union and its
validation.

A durable `JobHost` keeps its SSH shape byte-identically and gains
`{alias, root, transport:{kind:'iroh', …}}` with no `ssh` or `port`. Old readers reject the iroh
shape structurally, so a 0.14 supervisor never runs an iroh job over SSH. The supervisor implements
the union and its validators.

`StartRequest` carries `helperPath` and `keyPath` for iroh, and no `agentPath`, `sshPath` or
`sshEnv`; SSH keeps today's fields. The helper and key paths travel in the request because the
supervisor's environment is an explicit allowlist. The supervisor implements this shape.

Supervisor protocol moves from 2 to 3. A 0.15 plugin MUST still recognize a live protocol-2
supervisor (known set {1,2,3}) so it can drain it and run new work runtime-bound. It MUST NOT
grace-interrupt the older supervisor's running SSH records. Only protocol 3 accepts new work. The
plugin implements the reader and the drain.

### Lifecycle, packaging, operations

- The connector is a long-lived node service (systemd/NixOS module) with `restartIfChanged = false`.
  A configuration switch MUST NOT kill every session and job.
- Release artifacts: connector for linux x86_64 and aarch64; helper for linux x86_64 and aarch64 and
  macOS arm64. The repository ships them as release artifacts and as the Nix packages
  `fleet-transport`, `fleet-connector` and `fleet-iroh`.
- The connector runs as a dedicated user; per-user instances give controllers different Unix
  authority.
- Rollback: a 0.14 build cannot read a protocol-3 lock and cannot clear it. After a crash-downgrade,
  the operator removes `supervisor.lock` from the state root (`$FLEET_STATE_DIR`, default
  `~/.local/state/openchamber-fleet`) by hand; `docs/connector.md` documents the step.

### Trust boundary and gaps versus SSH

- TLS 1.3 with mutual raw public keys gives confidentiality and integrity against off-path attackers
  and the relay.
- Every allowlisted controller shares the connector's Unix user and agent state root. An allowlist
  entry grants that user's full authority. SSH can map keys to different users; multi-tenant
  deployments need one connector instance per Unix user.
- Revocation is local to the node and does not propagate.
- UDP reachability differs from TCP/22. A network that permits SSH may block QUIC.
- Unauthenticated work is bounded by the systemd unit's task, fd and memory limits plus the 60 s
  QUIC idle timeout. iroh/noq's `max_incoming` (default 65536) only caps connections not yet
  accepted, so it does not bound handshakes already in progress; the connector adds no second
  pre-handshake counter. Admitted sessions are capped at 16 per peer and 64 in total. The NixOS
  module owns the unit.
- Payload and workspace data are protected on the wire. The node and the relay's metadata are not.

## Amendment (0.16.6): agent across switches

`restartIfChanged = false` keeps the connector process across a switch, and the connector reads its
config once at startup. With `agent` pointing at a store path, an iroh host therefore kept spawning
the agent from the release the connector was started under: after a fleet upgrade it reported the
previous agent while the rest of the fleet had switched.

The module now installs the agent at the stable path `/etc/tug/agent` and the connector config
points there. A switch replaces that symlink's target in place, so sessions started afterwards use
the new generation's agent; running sessions keep the binary they started with. The connector still
needs an explicit restart when `agentEnv`, `bind`, `relay` or a limit changes.

## Test evidence

- S1: Rust loopback tests with relay and discovery disabled: a full 1.3 session, byte equality,
  half-close both ways, the close-code→helper-exit table and the helper's mapping, allowlist reload
  and revocation, limits, process-group cleanup after stdin EOF, and the helper's own 64 KiB stderr
  cap with its marker.
- S1 negative: unlisted peer `DENIED` before a spawn, exhausted limit `BUSY`, second bidi stream
  `PROTOCOL`, group-writable or missing allowlist denying all, revoked session `REVOKED`.
- S2: Node tests through a stub helper: `openTransport`, `endpointIdentity`, `endpointFields`
  round-trip, host parsing (mixed entry rejected, legacy file SSH-only), `JobHost` and `StartRequest`
  shapes, and a record-migration test where a 0.14 reader rejects the iroh shape structurally.
- S2 supervision: known set {1,2,3}, drain of a live protocol-2 supervisor without
  grace-interrupting its records, and no new work below protocol 3.
- S3: real-binary E2E over loopback: `fleet-connector`, `fleet-iroh` and a shell agent with relay
  disabled; one line bridged through the real binaries; SIGTERM drains the session, the connector
  exits 0 and the helper reports `shutdown` (exit 9). The in-process suite covers the 64 KiB stderr
  cap, a killed helper leaving no agent process group, unlisted peers, limits and revocation.
- S3: the NixOS module check evaluates the module and pins the rendered unit, connector JSON,
  allowlist, tmpfiles and firewall port; an invalid allowlist, relay, bind or limit fails evaluation.
- S3: a relay test through a local relay (or n0 when reachable) is ignored by default and non-gating.

## Consequences

- The agent, protocol 1.3, manifests, claims and journals are unchanged. A new adapter is one switch
  arm plus a node service.
- The controller has one place to open a transport; endpoint identity binds plan tokens and
  supervisor admission for both kinds.
- `endpointFields` MUST round-trip both kinds. A save path that silently drops iroh hosts is a bug.
- Cold start (bind, discovery, relay) is slower than SSH with connection reuse. Measure it; a
  multi-second cold start is a revisit trigger for a persistent helper, not a reason to multiplex
  now.
- SPEC §2 and §1.2 carry the editorial amendment: the agent remains a process with no listener, an
  adapter may own a connector delivering one authenticated, encrypted, ordered byte stream per
  session, and SSH stdio is the reference adapter. The wire format does not change. This ADR is
  accepted.

## Rejected alternatives

- **Shared secret or ticket pairing:** another secret to distribute and rotate; public-key pinning
  gives the same authority with simpler revocation.
- **Multiplexing sessions over one long-lived controller connection:** a second lifecycle and
  admission model, not an adapter.
- **iroh in Node or in the agent:** splits the transport across runtimes and puts networking into the
  process that stays stdio-only.
- **A listener in the agent:** reverses the trust boundary and adds authentication and lifecycle to
  the wrong binary.
- **iroh-blobs as the data plane:** the agent already owns the CAS, manifests and claims; a second
  data plane would fork the state model.
- **Merging stderr into stdout:** stdout is framed protocol; stderr is diagnostics and is drained
  separately.
- **Silent SSH fallback:** a failed iroh connection MUST be a clear transport error, never a
  different machine path.

## Not covered

- Pairing UX beyond printing IDs: no invitation flow, discovery UI or QR code.
- Key rotation tooling: key rotation and allowlist edits stay manual.
- Multi-tenant policy: one connector per Unix user is the only separation offered.
- Relay operation: no relay deployment, SLA or accounting is part of Fleet.

## Open questions

- What is the measured cold start (bind, discovery, relay) against an established SSH connection?
- Is the documented manual `rm supervisor.lock` after a crash-downgrade enough, or should a later
  release ship a downgrade tool?
- Do two plugin versions ever share one state root? If so, the lock reader needs a forward-compatible
  rule instead of a known protocol set.
