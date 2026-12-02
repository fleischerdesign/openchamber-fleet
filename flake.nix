{
  description = "openchamber-fleet — run work on a machine that has the cores";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      each = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      agentVersion = (builtins.fromTOML (builtins.readFile ./agent/Cargo.toml)).package.version;
      transportVersion = (builtins.fromTOML (builtins.readFile ./transport/Cargo.toml)).package.version;
      mkAgent =
        pkgs:
        pkgs.rustPlatform.buildRustPackage {
          pname = "fleet-agent";
          version = agentVersion;
          # The agent tests read protocol/fixtures via CARGO_MANIFEST_DIR/../protocol/fixtures.
          # Keep the repository-relative layout instead of copying fixtures into agent/.
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./agent
              ./protocol/fixtures
            ];
          };
          cargoRoot = "agent";
          # buildRustPackage does not chdir for the build/check hooks; the subdir form does.
          buildAndTestSubdir = "agent";
          cargoLock.lockFile = ./agent/Cargo.lock;
          # The handshake fixture creates the installation identity in the state root.
          # The Nix sandbox has no writable HOME, so give the test phase its own.
          preCheck = ''
            export FLEET_AGENT_STATE_DIR=$(mktemp -d)
          '';
        };
      mkTransport =
        pkgs:
        pkgs.rustPlatform.buildRustPackage {
          pname = "fleet-transport";
          version = transportVersion;
          src = ./transport;
          cargoLock.lockFile = ./transport/Cargo.lock;
          doCheck = true;
          preCheck = ''
            export FLEET_AGENT_BIN=${mkAgent pkgs}/bin/fleet-agent
            # The sandbox has no /bin/sh; test scripts use this interpreter instead.
            export FLEET_TEST_SHELL=${pkgs.bash}/bin/bash
          '';
        };
      # One shared transport build; each slim package exposes exactly one binary.
      mkBundledBin =
        pkgs: name: bin:
        pkgs.runCommandLocal "fleet-${name}-${transportVersion}" { } ''
          mkdir -p $out/bin
          ln -s ${mkTransport pkgs}/bin/${bin} $out/bin/${bin}
        '';
      packageVersion = (builtins.fromJSON (builtins.readFile ./package.json)).version;
      extensionVersion =
        (builtins.fromJSON (builtins.readFile ./extensions/openchamber/package.json)).version;
      mkExtension =
        pkgs:
        pkgs.runCommand "openchamber-fleet-extension-${extensionVersion}" { } ''
          mkdir -p $out
          cp -R ${./extensions/openchamber}/. $out/
        '';
      mkController =
        pkgs:
        pkgs.buildNpmPackage {
          pname = "openchamber-fleet";
          version = packageVersion;
          src = self;
          npmDepsHash = "sha256-dtyNt+HNJeRPWi8aKELN/OHIZV6OHMFkui0PPRxBLPI=";
          buildPhase = ''
            npm run build
          '';
          installPhase = ''
            mkdir -p $out/lib/node_modules/openchamber-fleet $out/bin
            cp -r package.json dist bin extensions docs README.md LICENSE $out/lib/node_modules/openchamber-fleet/
            cat > $out/bin/fleet <<EOF
            #!${pkgs.runtimeShell}
            export PATH=${pkgs.openssh}/bin:${pkgs.git}/bin:\$PATH
            exec ${pkgs.nodejs}/bin/node $out/lib/node_modules/openchamber-fleet/bin/fleet.js "\$@"
            EOF
            chmod +x $out/bin/fleet
          '';
        };
    in
    {
      packages = each (pkgs: {
        fleet-agent = mkAgent pkgs;
        fleet-connector = mkBundledBin pkgs "connector" "fleet-connector";
        fleet-iroh = mkBundledBin pkgs "iroh" "fleet-iroh";
        controller = mkController pkgs;
        extension = mkExtension pkgs;
        default =
          (mkController pkgs).overrideAttrs (previous: {
            meta = (previous.meta or { }) // {
              mainProgram = "fleet";
            };
          });
      });

      nixosModules.fleet-connector =
        { pkgs, lib, ... }:
        {
          imports = [ ./nix/connector-module.nix ];
          services.openchamber-fleet-connector = {
            package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.fleet-connector;
            agentPackage = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.fleet-agent;
          };
        };

      devShells = each (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            nodejs_22
            typescript
            cargo
            rustc
            rustfmt
            gcc
            openssh
            git
            coreutils
          ];
        };
      });

      checks = each (
        pkgs:
        {
          agent = mkAgent pkgs;
          transport = mkTransport pkgs;
          extension = mkExtension pkgs;
          build-and-test = pkgs.buildNpmPackage {
            pname = "openchamber-fleet-checks";
            version = packageVersion;
            src = self;
            doCheck = true;
            npmDepsHash = "sha256-dtyNt+HNJeRPWi8aKELN/OHIZV6OHMFkui0PPRxBLPI=";
            nativeBuildInputs = with pkgs; [
              openssh
              git
              bash
              coreutils
            ];
            checkPhase = ''
              # Test fixtures are executed as programs; a sandbox has no /usr/bin/env, so rewrite
              # their shebangs to the store paths the build already provides.
              patchShebangs test/fixtures
              FLEET_AGENT_BIN=${mkAgent pkgs}/bin/fleet-agent node --test 'test/**/*.test.js'
            '';
            installPhase = ''
              mkdir -p $out
            '';
          };
        }
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # Evaluate the module with a minimal configuration and pin the rendered unit and JSON.
          # Any broken option, assertion or serialization step fails `nix flake check`.
          connector-module =
            let
              mkConfig =
                connector:
                nixpkgs.lib.nixosSystem {
                  inherit (pkgs.stdenv.hostPlatform) system;
                  modules = [
                    self.nixosModules.fleet-connector
                    {
                      services.openchamber-fleet-connector = {
                        enable = true;
                      } // connector;
                      system.stateVersion = "24.11";
                    }
                  ];
                };
              evaluated = mkConfig {
                allowlist = [
                  "0000000000000000000000000000000000000000000000000000000000000000 controller"
                ];
              };
              fileEvaluated = mkConfig {
                allowlistFile = self.outPath + "/README.md";
              };
              configOf =
                system:
                builtins.fromJSON (
                  builtins.unsafeDiscardStringContext
                    system.config.environment.etc."openchamber-fleet/connector.json".text
                );
              inlineConfig = configOf evaluated;
              fileConfig = configOf fileEvaluated;
            in
            # A path literal must still point the connector at the stable /etc path, so a switch
            # replaces the file in place and revocation does not depend on a manual restart.
            assert inlineConfig.allowlist == "/etc/openchamber-fleet/allowlist";
            assert fileConfig.allowlist == "/etc/openchamber-fleet/allowlist";
            assert fileEvaluated.config.environment.etc ? "openchamber-fleet/allowlist";
            pkgs.writeText "connector-module-check.json" (
              # `fromJSON` refuses strings with store-path context and this check is an evaluation
              # smoke test, not a build of the packages, so drop the context here.
              builtins.toJSON {
                unit =
                  builtins.unsafeDiscardStringContext
                    evaluated.config.systemd.units."fleet-connector.service".text;
                config = inlineConfig;
                allowlist = evaluated.config.environment.etc."openchamber-fleet/allowlist".text;
                tmpfiles = evaluated.config.systemd.tmpfiles.rules;
                firewall = evaluated.config.networking.firewall.allowedUDPPorts;
                restartIfChanged = evaluated.config.systemd.services.fleet-connector.restartIfChanged;
                user = evaluated.config.users.users.fleet-connector;
                fileAllowlist = fileConfig.allowlist;
              }
            );
        }
      );

      formatter = each (pkgs: pkgs.nixfmt);
    };
}
