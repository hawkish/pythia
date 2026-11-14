{
  description = "pythia - a read-only MCP server that lets Claude troubleshoot a cluster through Loki";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    # Builds the dependencies as their own derivation, so a change under src/
    # recompiles one crate instead of all of Cargo.lock, and lets clippy and
    # the tests reuse that build instead of compiling everything again.
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
    }:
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

      # Everything built from the crate, per system: the package, and the
      # checks that `nix flake check` runs in CI.
      build =
        pkgs:
        let
          craneLib = crane.mkLib pkgs;
          commonArgs = {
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
            strictDeps = true;
          };
          # Rebuilt only when Cargo.toml or Cargo.lock change.
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
        in
        {
          pythia = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
              # The test check below runs them, against the same dependencies.
              doCheck = false;
              meta = {
                description = "Read-only MCP server that lets Claude troubleshoot a cluster through Loki";
                homepage = "https://github.com/hawkish/pythia";
                mainProgram = "pythia";
              };
            }
          );
          checks = {
            clippy = craneLib.cargoClippy (
              commonArgs
              // {
                inherit cargoArtifacts;
                cargoClippyExtraArgs = "--all-targets -- -D warnings";
              }
            );
            test = craneLib.cargoTest (commonArgs // { inherit cargoArtifacts; });
            fmt = craneLib.cargoFmt { inherit (commonArgs) src; };
          };
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          inherit (build pkgs) pythia;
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

      checks = forAllSystems (
        pkgs:
        let
          b = build pkgs;
        in
        b.checks // { inherit (b) pythia; }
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
