# NixOS module for the `tug-connector` node service.
#
# The flake wrapper (`nixosModules.tug-connector`) supplies `package` and `agentPackage` from
# the flake's packages. This file does not depend on `self`, so it can also be imported directly
# when both packages are set explicitly.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  inherit (lib)
    mkEnableOption
    mkIf
    mkOption
    types
    ;

  cfg = config.services.tug-connector;

  stateDirectory = "tug-connector";
  legacyStateDirectory = "openchamber-fleet-connector";
  defaultKeyFile = "/var/lib/${stateDirectory}/iroh.key";
  legacyKeyFile = "/var/lib/${legacyStateDirectory}/iroh.key";

  # Runs as root before the connector starts. The old key is owned by the old service user with
  # mode 0600; install keeps the bytes and sets the new service user as owner.
  keyMigrationScript = pkgs.writeShellScript "tug-connector-key-migration" ''
    oldKey="$1"
    newKey="$2"
    user="$3"
    group="$4"
    if [ ! -e "$newKey" ] && [ -e "$oldKey" ]; then
      ownerArgs=()
      if [ -n "$user" ]; then ownerArgs+=(-o "$user"); fi
      if [ -n "$group" ]; then ownerArgs+=(-g "$group"); fi
      ${pkgs.coreutils}/bin/install -m 0600 "''${ownerArgs[@]}" "$oldKey" "$newKey"
    fi
  '';
  generatedAllowlist = "/etc/tug/allowlist";
  connectorConfig = "/etc/tug/connector.json";

  # A path literal (or a store path string) is copied to the store. Point the connector at the
  # stable /etc path instead, so a switch replaces the file in place and the connector's per-accept
  # re-read sees it; a store path would survive in the previous generation and make revocation
  # ineffective.
  allowlistManaged =
    cfg.allowlistFile != null
    && (
      builtins.isPath cfg.allowlistFile
      || lib.hasPrefix "${builtins.storeDir}/" (toString cfg.allowlistFile)
    );

  allowlistPath =
    if cfg.allowlistFile == null || allowlistManaged then
      generatedAllowlist
    else
      toString cfg.allowlistFile;

  # Parse a decimal string without relying on `builtins.fromJSON`, which rejects leading zeros.
  pow10 = n: lib.foldl' (acc: _: acc * 10) 1 (lib.range 1 n);
  toDec = value: builtins.fromJSON ("1" + value) - pow10 (builtins.stringLength value);

  isAllowlistKeyLine =
    line: builtins.match "[[:space:]]*[0-9a-fA-F]{64}([[:space:]].*)?" line != null;
  isCommentOrBlank = line: builtins.match "[[:space:]]*(#.*)?" line != null;
  isAllowlistLine =
    line:
    !(lib.hasInfix "\n" line)
    && !(lib.hasInfix "\r" line)
    && (isAllowlistKeyLine line || isCommentOrBlank line);

  relayValid =
    cfg.relay == "n0"
    || cfg.relay == "disabled"
    || builtins.match "https?://[^:/?#[:space:]]+([:/?#].*)?" cfg.relay != null;

  ipv4HostValid =
    host:
    let
      octets = builtins.match "(0|[1-9][0-9]{0,2})\\.(0|[1-9][0-9]{0,2})\\.(0|[1-9][0-9]{0,2})\\.(0|[1-9][0-9]{0,2})" host;
    in
    octets != null && builtins.all (octet: toDec octet <= 255) octets;

  ipv6HostValid =
    host:
    let
      halves = lib.splitString "::" host;
      hasDouble = builtins.length halves == 2;
      groupsOf = side: if side == "" then [ ] else lib.splitString ":" side;
      isGroup = group: builtins.match "[0-9a-fA-F]{1,4}" group != null;
      lastOf =
        side:
        let
          groups = groupsOf side;
          count = builtins.length groups;
        in
        if count == 0 then "" else builtins.elemAt groups (count - 1);
      # A trailing dotted group is IPv4 and counts as two 16-bit groups.
      countOf =
        side:
        let
          groups = groupsOf side;
        in
        builtins.length groups + (if lib.hasInfix "." (lastOf side) then 1 else 0);
      sideValid =
        final: side:
        let
          groups = groupsOf side;
          count = builtins.length groups;
          last = lastOf side;
          prefix = if count == 0 then [ ] else lib.take (count - 1) groups;
        in
        count == 0
        || (
          builtins.all isGroup prefix
          && (if lib.hasInfix "." last then final && ipv4HostValid last else isGroup last)
        );
      head = builtins.elemAt halves 0;
      tail = if hasDouble then builtins.elemAt halves 1 else "";
      count = countOf head + countOf tail;
    in
    builtins.length halves <= 2
    && sideValid (!hasDouble) head
    && (if hasDouble then sideValid true tail else true)
    && (if hasDouble then count <= 7 else count == 8);

  bindParts =
    let
      bracketed = builtins.match "[[]([0-9a-fA-F:.]+)[]]:([0-9]{1,5})" cfg.bind;
      plain = lib.splitString ":" cfg.bind;
      plainHost = if builtins.length plain == 2 then builtins.elemAt plain 0 else null;
      plainPort = if builtins.length plain == 2 then builtins.elemAt plain 1 else null;
      portOf = value: if value == null then null else toDec value;
    in
    if bracketed != null then
      {
        valid =
          ipv6HostValid (builtins.elemAt bracketed 0)
          && portOf (builtins.elemAt bracketed 1) >= 1
          && portOf (builtins.elemAt bracketed 1) <= 65535;
        port = portOf (builtins.elemAt bracketed 1);
        host = builtins.elemAt bracketed 0;
      }
    else if plainHost != null then
      {
        valid = ipv4HostValid plainHost && portOf plainPort >= 1 && portOf plainPort <= 65535;
        port = portOf plainPort;
        host = plainHost;
      }
    else
      {
        valid = false;
        port = 0;
        host = "";
      };

  loopbackBind =
    bindParts.host == "::1"
    || bindParts.host == "0:0:0:0:0:0:0:1"
    || builtins.match "127\\..*" bindParts.host != null;
in
{
  options.services.tug-connector = {
    enable = mkEnableOption "the tug-connector iroh node service";

    package = mkOption {
      type = types.package;
      description = "The `tug-connector` package to run.";
    };

    agentPackage = mkOption {
      type = types.package;
      description = ''
        The `tug-agent` package the connector spawns for every session. The module installs it at
        the stable path `/etc/tug/agent`, so a switch replaces the target without a connector
        restart; sessions already running keep the binary they started with.
      '';
    };

    user = mkOption {
      type = types.str;
      default = "tug-connector";
      description = "Unix user the connector and agent sessions run as.";
    };

    group = mkOption {
      type = types.str;
      default = "tug-connector";
      description = "Unix group of the connector user.";
    };

    createUser = mkOption {
      type = types.bool;
      default = true;
      description = "Create the connector user and group. Disable when they are managed elsewhere.";
    };

    keyFile = mkOption {
      type = types.str;
      default = defaultKeyFile;
      description = ''
        Absolute connector endpoint key path outside the Nix store. Created with mode 0600 on first
        start; the state directory is 0700 and owned by the service user.
      '';
    };

    _keyMigrationScript = mkOption {
      type = types.package;
      internal = true;
      default = keyMigrationScript;
      description = "Internal: the root pre-start key migration, used by the flake check.";
    };

    allowlist = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "0123…cdef workstation" ];
      description = ''
        Controller endpoint IDs, one `<64 hex> [label]` entry per line. Entries starting with `#`
        are comments. Mutually exclusive with `allowlistFile`. The list is written to
        /etc/tug/allowlist.
      '';
    };

    allowlistFile = mkOption {
      type = types.nullOr types.path;
      default = null;
      description = ''
        Existing allowlist file. Mutually exclusive with `allowlist`. The connector re-reads it
        per accept and every `revocationCheckMs`; it must be owned by root or the connector user
        and must not be group/other writable.
      '';
    };

    relay = mkOption {
      type = types.str;
      default = "n0";
      description = ''
        `n0` for the n0 relay and discovery, `disabled` for direct UDP only, or a custom http(s)
        relay URL.
      '';
    };

    bind = mkOption {
      type = types.str;
      default = "0.0.0.0:4433";
      description = "UDP socket address the QUIC endpoint binds.";
    };

    openFirewall = mkOption {
      type = types.bool;
      default = true;
      description = "Open the bind port as UDP in the NixOS firewall.";
    };

    limits = {
      sessionsPerPeer = mkOption {
        type = types.ints.between 1 16;
        default = 16;
        description = "Maximum concurrent sessions from one controller endpoint.";
      };

      sessions = mkOption {
        type = types.ints.between 1 64;
        default = 64;
        description = "Maximum concurrent sessions across all controllers.";
      };
    };

    idleTimeoutMs = mkOption {
      type = types.ints.positive;
      default = 60000;
      description = "QUIC idle timeout in milliseconds.";
    };

    keepAliveMs = mkOption {
      type = types.ints.positive;
      default = 15000;
      description = "QUIC keep-alive interval in milliseconds.";
    };

    shutdownGraceMs = mkOption {
      type = types.ints.between 0 60000;
      default = 5000;
      description = "Grace between closing agent stdin and signalling the agent process group.";
    };

    revocationCheckMs = mkOption {
      type = types.ints.positive;
      default = 30000;
      description = "How often live sessions are revalidated against the allowlist.";
    };

    agentEnv = mkOption {
      type = types.attrsOf types.str;
      default = { };
      description = ''
        Extra environment for every spawned agent, applied after the connector's fixed
        PATH/HOME/LANG. The default PATH is the systemd unit's minimal path; set `agentEnv.PATH`
        when projects need tools from the system profile. Values are visible in
        /etc/tug/connector.json; do not put secrets here.
      '';
    };
  };

  config = mkIf cfg.enable {
    assertions = [
      {
        assertion = (cfg.allowlist != [ ]) != (cfg.allowlistFile != null);
        message = "services.tug-connector: set exactly one of `allowlist` or `allowlistFile`.";
      }
      {
        assertion = cfg.allowlistFile != null || builtins.all isAllowlistLine cfg.allowlist;
        message = "services.tug-connector.allowlist: every entry must be blank, a `#` comment, or `<64 hex> [label]`.";
      }
      {
        assertion = cfg.allowlistFile != null || builtins.any isAllowlistKeyLine cfg.allowlist;
        message = "services.tug-connector.allowlist: the list contains no controller endpoint ID.";
      }
      {
        assertion = lib.hasPrefix "/" cfg.keyFile && !(lib.hasPrefix "${builtins.storeDir}/" cfg.keyFile);
        message = "services.tug-connector.keyFile: use an absolute runtime path outside the Nix store.";
      }
      {
        assertion = builtins.all (name: name != "" && !(lib.hasInfix "=" name)) (
          builtins.attrNames cfg.agentEnv
        );
        message = "services.tug-connector.agentEnv: names must be non-empty and contain no `=`.";
      }
      {
        assertion = relayValid;
        message = "services.tug-connector.relay: use \"n0\", \"disabled\" or an http(s) URL.";
      }
      {
        assertion = bindParts.valid;
        message = "services.tug-connector.bind: use a valid IP socket address with a port from 1 to 65535, for example \"0.0.0.0:4433\".";
      }
    ];

    users.users = mkIf cfg.createUser {
      ${cfg.user} = {
        isSystemUser = true;
        group = cfg.group;
        home = "/var/lib/${stateDirectory}";
      };
    };

    users.groups = mkIf cfg.createUser {
      ${cfg.group} = { };
    };

    systemd.tmpfiles.rules = [
      "d /var/lib/${stateDirectory} 0700 ${cfg.user} ${cfg.group} -"
    ];

    # The connector is long-lived and reads `agent` once at startup (ADR-0011: a switch must not
    # kill live sessions). Point it at a stable path whose target the switch replaces, so new
    # sessions use the new generation's agent without a connector restart; running sessions keep
    # the agent they were started with.
    environment.etc."tug/agent".source = "${cfg.agentPackage}/bin/tug-agent";

    environment.etc."tug/connector.json" = {
      mode = "0644";
      text = builtins.toJSON {
        version = 1;
        key = toString cfg.keyFile;
        allowlist = allowlistPath;
        agent = "/etc/tug/agent";
        agentEnv = cfg.agentEnv;
        relay = cfg.relay;
        bind = cfg.bind;
        limits = {
          sessionsPerPeer = cfg.limits.sessionsPerPeer;
          sessions = cfg.limits.sessions;
        };
        idleTimeoutMs = cfg.idleTimeoutMs;
        keepAliveMs = cfg.keepAliveMs;
        shutdownGraceMs = cfg.shutdownGraceMs;
        revocationCheckMs = cfg.revocationCheckMs;
      };
    };

    environment.etc."tug/allowlist" =
      mkIf (cfg.allowlistFile == null || allowlistManaged)
        (
          if cfg.allowlistFile == null then
            {
              mode = "0644";
              text = lib.concatStringsSep "\n" cfg.allowlist + "\n";
            }
          else
            {
              mode = "0644";
              source = cfg.allowlistFile;
            }
        );

    networking.firewall.allowedUDPPorts = mkIf (cfg.openFirewall && !loopbackBind) [ bindParts.port ];

    systemd.services.tug-connector = {
      description = "tug-connector iroh transport";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      # ADR-0011: a configuration switch must not kill every session and job.
      restartIfChanged = false;

      # A NixOS `preStart` runs as the service user; the old key is readable only by root. This
      # pre-start command therefore carries systemd's `+` (full privileges) prefix.
      serviceConfig = {
        ExecStartPre = [
          "+${keyMigrationScript} ${lib.escapeShellArg legacyKeyFile} ${lib.escapeShellArg cfg.keyFile} ${lib.escapeShellArg cfg.user} ${lib.escapeShellArg cfg.group}"
        ];
        Type = "simple";
        ExecStart = "${cfg.package}/bin/tug-connector run --config ${connectorConfig}";
        User = cfg.user;
        Group = cfg.group;
        Restart = "on-failure";
        RestartSec = 2;
        # No ExecReload: the connector installs its SIGHUP handler only after the endpoint has
        # bound, and a reload during startup would terminate a Type=simple service for good.
        # Allowlist edits are re-read per accept and every revocationCheckMs.
        StateDirectory = stateDirectory;
        StateDirectoryMode = "0700";
        NoNewPrivileges = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        LimitNOFILE = 65536;
        TasksMax = 4096;
        # Deliberately absent: ProtectSystem=strict and PrivateTmp. Agent sessions run arbitrary
        # user work and the Unix user is the authority boundary (ADR-0011).
      };
    };
  };
}
