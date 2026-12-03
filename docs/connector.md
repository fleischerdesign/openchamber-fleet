# tug-connector operations

`tug-connector` is the node-side service that accepts iroh connections and runs one
`tug-agent stdio` session per connection. The controller-side helper is `tug-iroh`;
its `connect` mode bridges one local stdio session to one node.

## Install with the NixOS module

```nix
{
  imports = [ inputs.tug.nixosModules.tug-connector ];

  services.tug-connector = {
    enable = true;
    allowlist = [
      "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef workstation"
    ];
  };
}
```

The module generates `/etc/tug/connector.json`, creates the
`tug-connector` user and group, and runs the service. The defaults bind
`0.0.0.0:4433` UDP and use the n0 relay. Set `package` or `agentPackage` only when you do not use
the flake wrapper. Without the module, run the binary directly with a config that matches
`transport/src/config.rs`; unknown keys and relative paths are rejected.

The service has `restartIfChanged = false` on purpose (ADR-0011). `nixos-rebuild switch` updates the
unit definition but does not restart a running connector, so a configuration change does not kill
every live session. Restart it explicitly when you want the new configuration to take effect:

```sh
systemctl restart tug-connector
```

One setting does not need that restart: `agentPackage`. The module writes the package to the stable
path `/etc/tug/agent` and the connector config points there, so a switch replaces the target in
place and every session started afterwards uses the new generation's agent. Sessions that were
already running keep the binary they started with. Everything else in the config — including
`agentEnv`, `bind`, `relay` and the limits — is read when the connector starts.

## Node key and identity

The connector creates its key at `keyFile` (default
`/var/lib/tug-connector/iroh.key`) with mode 0600 on first use. The parent state
directory is created 0700 and owned by the service user. Start the service once and read the node
ID from the journal, or run `id` as the service user after creating the state directory:

```sh
sudo install -d -o tug-connector -g tug-connector -m 0700 /var/lib/tug-connector
sudo -u tug-connector /path/to/tug-connector id --config /etc/tug/connector.json
```

Put that 64-character lowercase hex ID in the controller's host entry. The controller names the
node, and the node names the controller; there is no shared secret and no trust on first use.

## Allowlist

The allowlist holds one `<64 hex> [label]` entry per line. Blank lines and lines starting with `#`
are ignored. Get a controller ID with `tug-iroh id --key <path>` on the controller and put it in
`services.tug-connector.allowlist`, or point `allowlistFile` at a managed file. Set
exactly one of the two. The module writes the inline list to
`/etc/tug/allowlist`. A managed file must be owned by root or the connector user and
must not be group/other writable.

The connector re-reads the file for every accept and revalidates live sessions every
`revocationCheckMs` (default 30 s). A missing, malformed, empty, group/other-writable or wrongly
owned file denies everyone. Removing an entry tears the affected sessions down through the normal
stdin-EOF path within one revocation interval.

## Relay, direct addresses and firewall

- `relay = "n0"` (default) uses the n0 relay and discovery, so NAT works without a VPN. Payload is
  end-to-end encrypted; the relay sees endpoint IDs, addresses, timing and volume. The connector
  publishes its endpoint ID and addresses to n0 discovery; use `disabled` to opt out.
- `relay = "disabled"` disables relay and discovery and requires a reachable UDP path. Give the
  controller one or more `addrs` (`ip:port`) for the node.
- `relay = "https://relay.example/"` uses a custom relay.

`openFirewall = true` (default) opens the `bind` port as UDP; a loopback `bind` does not open it.
If you manage the firewall yourself, open that UDP port, or set `openFirewall = false` and do it in
your own rules. A network that
permits TCP/22 may still block QUIC; test the UDP path before relying on direct mode.

## Trust boundary

The connector runs as a dedicated Unix user, and every allowlisted controller shares that user's
authority and the agent state root. An allowlist entry grants the controller everything that user
can do. Run one connector instance per Unix user when controllers must not share authority.

The unit sets `NoNewPrivileges`, kernel/module/control-group protections, `LimitNOFILE = 65536` and
`TasksMax = 4096`. It deliberately does not set `ProtectSystem=strict` or `PrivateTmp`: agent
sessions run arbitrary user work, and the Unix user is the authority boundary (ADR-0011).

The connector starts each agent with a fixed environment and adds `agentEnv`. The service's default
PATH is the systemd unit path, not a login shell's PATH; set `agentEnv.PATH` when project commands
need tools from the system profile. `agentEnv` is stored in the world-readable connector config;
keep secrets out of it.

## Rollback after a crash-downgrade

A 0.14 controller cannot read a protocol-3 supervisor lock and cannot clear it. After downgrading
from a protocol-3 release, remove `supervisor.lock` from the controller's state root by hand:

```sh
rm "${TUG_STATE_DIR:-$HOME/.local/state/tug}/supervisor.lock"
```

Only do this when no supervisor is running.
