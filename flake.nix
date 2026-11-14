{
  description = "pythia - a read-only MCP server that lets Claude troubleshoot a cluster through Loki";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      # Single source of truth for the version: Cargo.toml.
      version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          pythia = pkgs.rustPlatform.buildRustPackage {
            pname = "pythia";
            inherit version;
            # Only what cargo consumes: docs/CI/plan commits then don't
            # invalidate the build or the image.
            src = nixpkgs.lib.fileset.toSource {
              root = ./.;
              fileset = nixpkgs.lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./src
                (nixpkgs.lib.fileset.maybeMissing ./tests)
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            meta = {
              description = "Read-only MCP server that lets Claude troubleshoot a cluster through Loki";
              homepage = "https://github.com/hawkish/pythia";
              mainProgram = "pythia";
            };
          };
        in
        {
          default = pythia;
        }
        # The cluster runs this image, so it exists only where a Linux binary
        # can be built natively; a darwin `nix build .#image` would need a
        # remote Linux builder and isn't worth the surprise.
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # Built from `default` rather than a Dockerfile, so the image holds
          # exactly the binary CI just tested, compiled by the same toolchain.
          image = pkgs.dockerTools.buildLayeredImage {
            name = "ghcr.io/hawkish/pythia";
            tag = "v${version}";
            config = {
              Entrypoint = [
                "${pythia}/bin/pythia"
                "serve"
              ];
              # nobody: the server only reads Loki over HTTP and never needs
              # root, and the Deployment's runAsNonRoot refuses UID 0 anyway.
              User = "65534:65534";
              ExposedPorts."8080/tcp" = { };
              # Links the GHCR package to this repo, so it inherits the repo's
              # (private) visibility and access instead of being an orphan.
              Labels."org.opencontainers.image.source" = "https://github.com/hawkish/pythia";
            };
          };
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            rust-analyzer
            clippy
            rustfmt
            # `make notes`, and talking to Loki through a port-forward
            gnumake
            gh
            kubectl
          ];
        };
      });
    };
}
