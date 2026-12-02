# ADR-0010: transport seam

**Status:** accepted

## Context

Fleet's agent protocol is defined over one connection: a session is opened, used and closed. Until
now the controller built that connection by spawning `ssh <host> <agent-path> stdio` directly in
`v1/transport.ts`, and carried the SSH target in the same host object as the alias, root and pool
policy. That is a single adapter, not a single interface: a future dial-out transport would either
have to change the protocol or grow a parallel path beside `connectSsh`.

The distinction matters because three identities are currently easy to confuse:

- the **alias** names a host in configuration, display and `fleet.job.cancel`;
- the **endpoint** is the machine the bytes reach (`ssh:port` today);
- the **credentials** are whatever the adapter needs to authenticate that endpoint.

## Decision

The host transport becomes one internal seam with one interface: a transport opens one
authenticated, encrypted, ordered byte stream per agent session, and EOF ends the session. There is
no second "dial an existing agent" capability. Protocol 1.3 defines a connection as a session
(protocol/SPEC.md §1, ADR-0007 and ADR-0008).

- SSH stdio is the default and only adapter in this cut. `HostTransport` is the internal union
  `SshTransport`, and `SshTransport` is `{ kind: 'ssh', ssh, port }`. The on-disk grammar is
  unchanged: `hosts.json` and the legacy `fleet.json` still carry `ssh`, `port`, `tags`, `allow`,
  `maxReplicas` and `replicaIdleHours`, and no `transport` object is accepted in a file.
- **Alias** stays the configuration, display and `fleet.job.cancel` scope. **Endpoint identity**
  (`ssh:port`) is derived by the transport; plan tokens and supervisor admission bind it only.
  **Credentials** belong to transport setup. Endpoint-bound approvals always carry the endpoint and
  never identify a machine by the alias alone; where an approval pattern includes the alias
  (`fleet.download`, `fleet.upload`), the alias is an additional discriminator.
- Authentication and authorization belong to the transport. SSH supplies both today through its
  key, agent and host-verification configuration; a future adapter must supply equivalents rather
  than moving a credential into the protocol or a config document.
- A future adapter must not need a protocol change. Any node-side listener belongs in a connector
  that spawns `fleet-agent stdio` once per session, never in the agent itself; the agent remains a
  process with one connection and no listener.
- A dial-out transport needs its own ADR covering lifecycle, pairing, allowlist and relay policy,
  because those are transport decisions, not protocol decisions.

This cut changes no behavior on disk, on the wire, or in permissions. It records the seam so that
the second adapter is an implementation of the interface, not a fork of the protocol.

## Consequences

- The controller has exactly one place that turns a host into a byte stream (`openTransport`), one
  place that derives the endpoint identity, and one place that serializes the endpoint back into
  the config grammar.
- `HostConfig` carries `transport` instead of `ssh`/`port`; the compiler finds every reader. The
  public `sshArgs` signature is preserved because `SshTarget` still contains `ssh` and `port`, and
  `SshTransport` extends it.
- Durable job records keep `JobHost{ssh, port, ...}` as JSON; only the live path rebuilds a
  transport from that record.
- `connectSsh` remains a public alias for `connectHost`, and Fleet's own callers need no change.
  External callers of the exported TypeScript API break where they pass `{ssh, port, root}`:
  `Host` is now `{transport, root}`, so they must pass
  `{transport: {kind: 'ssh', ssh, port}, root}`. The on-disk and durable JSON shapes do not change.
- A new adapter needs a switch arm, an endpoint identity and a serialization, and no change to
  protocol/SPEC.md, protocol/STATE.md or the agent.

## Rejected alternatives

- **A second "dial an existing agent" capability:** a connection already is a session; a persistent
  agent would be a second lifecycle with its own fencing and admission. That is a dialect of the
  protocol, not an adapter for it.
- **A `transport` object in `hosts.json`:** the file format is a user interface. Adding a
  discriminated object now would change every existing file and the panel save path, and would
  expose a transport choice before there is a second adapter.
- **Keying an endpoint-bound approval or plan token on the alias alone:** an alias is a convenience
  name that a user can repoint. Binding a grant to it would silently move the grant to a different
  machine.
- **A listener in the agent:** it would reverse the trust boundary and add authentication, pairing
  and lifecycle to the node binary. A connector can offer that without changing the agent.
