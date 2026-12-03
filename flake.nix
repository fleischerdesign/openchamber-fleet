{
  description = "tug — run work on a machine that has the cores";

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
          pname = "tug-agent";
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
            export TUG_AGENT_STATE_DIR=$(mktemp -d)
          '';
        };
      mkTransport =
        pkgs:
        pkgs.rustPlatform.buildRustPackage {
          pname = "tug-transport";
          version = transportVersion;
          src = ./transport;
          cargoLock.lockFile = ./transport/Cargo.lock;
          doCheck = true;
          preCheck = ''
            export TUG_AGENT_BIN=${mkAgent pkgs}/bin/tug-agent
            # The sandbox has no /bin/sh; test scripts use this interpreter instead.
            export TUG_TEST_SHELL=${pkgs.bash}/bin/bash
          '';
        };
      # One shared transport build; each slim package exposes exactly one binary.
      mkBundledBin =
        pkgs: name: bin:
        pkgs.runCommandLocal "tug-${name}-${transportVersion}" { } ''
          mkdir -p $out/bin
          ln -s ${mkTransport pkgs}/bin/${bin} $out/bin/${bin}
        '';
      packageVersion = (builtins.fromJSON (builtins.readFile ./package.json)).version;
      extensionVersion =
        (builtins.fromJSON (builtins.readFile ./extensions/openchamber/package.json)).version;
      mkExtension =
        pkgs:
        pkgs.runCommand "tug-extension-${extensionVersion}" { } ''
          mkdir -p $out
          cp -R ${./extensions/openchamber}/. $out/
        '';
      mkController =
        pkgs:
        pkgs.buildNpmPackage {
          pname = "tug";
          version = packageVersion;
          src = self;
          npmDepsHash = "sha256-OnvqNMOxRh5ALRIR/q7f1x7VDJe4jkXJxUKNF88z/Lw=";
          buildPhase = ''
            npm run build
          '';
          installPhase = ''
            mkdir -p $out/lib/node_modules/@fleischerdesign/tug $out/bin
            cp -r package.json dist bin extensions docs README.md LICENSE $out/lib/node_modules/@fleischerdesign/tug/
            cat > $out/bin/tug <<EOF
            #!${pkgs.runtimeShell}
            export PATH=${pkgs.openssh}/bin:${pkgs.git}/bin:\$PATH
            exec ${pkgs.nodejs}/bin/node $out/lib/node_modules/@fleischerdesign/tug/bin/tug.js "\$@"
            EOF
            chmod +x $out/bin/tug
          '';
        };
    in
    {
      packages = each (pkgs: {
        tug-agent = mkAgent pkgs;
        tug-connector = mkBundledBin pkgs "connector" "tug-connector";
        tug-iroh = mkBundledBin pkgs "iroh" "tug-iroh";
        controller = mkController pkgs;
        extension = mkExtension pkgs;
        default =
          (mkController pkgs).overrideAttrs (previous: {
            meta = (previous.meta or { }) // {
              mainProgram = "tug";
            };
          });
      });

      nixosModules.tug-connector =
        { pkgs, lib, ... }:
        {
          imports = [ ./nix/connector-module.nix ];
          services.tug-connector = {
            package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.tug-connector;
            agentPackage = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.tug-agent;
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
            pname = "tug-checks";
            version = packageVersion;
            src = self;
            doCheck = true;
            npmDepsHash = "sha256-OnvqNMOxRh5ALRIR/q7f1x7VDJe4jkXJxUKNF88z/Lw=";
            nativeBuildInputs = with pkgs; [
              openssh
              git
              bash
              coreutils
              bun
            ];
            checkPhase = ''
              # Test fixtures are executed as programs; a sandbox has no /usr/bin/env, so rewrite
              # their shebangs to the store paths the build already provides.
              patchShebangs test/fixtures
              TUG_BUN_BIN=${pkgs.bun}/bin/bun TUG_REQUIRE_BUN=1 TUG_AGENT_BIN=${mkAgent pkgs}/bin/tug-agent node --test 'test/**/*.test.js'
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
                    self.nixosModules.tug-connector
                    {
                      services.tug-connector = {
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
                    system.config.environment.etc."tug/connector.json".text
                );
              inlineConfig = configOf evaluated;
              fileConfig = configOf fileEvaluated;
              keyMigration =
                evaluated.config.services.tug-connector._keyMigrationScript;
              rendered = pkgs.writeText "connector-module-check.json" (
                # `fromJSON` refuses strings with store-path context and this check is an evaluation
                # smoke test, not a build of the packages, so drop the context here.
                builtins.toJSON {
                  unit =
                    builtins.unsafeDiscardStringContext
                      evaluated.config.systemd.units."tug-connector.service".text;
                  config = inlineConfig;
                  allowlist = evaluated.config.environment.etc."tug/allowlist".text;
                  tmpfiles = evaluated.config.systemd.tmpfiles.rules;
                  firewall = evaluated.config.networking.firewall.allowedUDPPorts;
                  restartIfChanged = evaluated.config.systemd.services.tug-connector.restartIfChanged;
                  user = evaluated.config.users.users.tug-connector;
                  fileAllowlist = fileConfig.allowlist;
                }
              );
            in
            # A path literal must still point the connector at the stable /etc path, so a switch
            # replaces the file in place and revocation does not depend on a manual restart.
            assert inlineConfig.allowlist == "/etc/tug/allowlist";
            assert fileConfig.allowlist == "/etc/tug/allowlist";
            assert fileEvaluated.config.environment.etc ? "tug/allowlist";
            # The connector reads `agent` once at startup, so the module points it at a stable
            # path that every switch replaces; a store path would pin the started generation.
            assert inlineConfig.agent == "/etc/tug/agent";
            assert fileConfig.agent == "/etc/tug/agent";
            assert evaluated.config.environment.etc ? "tug/agent";
            pkgs.runCommand "connector-module-check" { } ''
              mkdir -p $out old new
              printf 'key-material\n' > old/iroh.key
              chmod 600 old/iroh.key
              ${keyMigration} "$PWD/old/iroh.key" "$PWD/new/iroh.key" "" ""
              test -e old/iroh.key
              test "$(${pkgs.coreutils}/bin/stat -c %a new/iroh.key)" = 600
              test "$(${pkgs.coreutils}/bin/sha256sum old/iroh.key | ${pkgs.coreutils}/bin/cut -d' ' -f1)" \
                = "$(${pkgs.coreutils}/bin/sha256sum new/iroh.key | ${pkgs.coreutils}/bin/cut -d' ' -f1)"
              cp ${rendered} $out/result.json
            '';
        }
      );

      formatter = each (pkgs: pkgs.nixfmt);
    };
}
