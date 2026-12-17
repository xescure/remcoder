{
  description = "remcoder: content-aware exact compression of Deadlock replays";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
    }:
    let
      systemsInTheOneNixpkgs = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forEachSystem =
        f:
        nixpkgs.lib.genAttrs systemsInTheOneNixpkgs (
          system: f (perPkgs nixpkgs.legacyPackages.${system})
        );

      perPkgs =
        pkgs:
        let
          craneLib = crane.mkLib pkgs;

          common = {
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                (craneLib.fileset.commonCargoSources ./.)
                ./vendor/pbdems2
              ];
            };
            strictDeps = true;
          };
          cargoArtifacts = craneLib.buildDepsOnly common;
          withDeps = common // {
            inherit cargoArtifacts;
          };

          crateRoots = "src/lib.rs src/bin/remcoder.rs tests/roundtrip.rs";

          canRunWhatItBuilds = pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform;

          package = craneLib.buildPackage (
            withDeps
            // {
              doCheck = false;
              cargoExtraArgs = "--locked --bin remcoder";
              nativeBuildInputs = [ pkgs.installShellFiles ];
              postInstall = pkgs.lib.optionalString canRunWhatItBuilds ''
                installShellCompletion --cmd remcoder \
                  --bash <($out/bin/remcoder completions bash) \
                  --fish <($out/bin/remcoder completions fish) \
                  --zsh <($out/bin/remcoder completions zsh)
                $out/bin/remcoder man man-pages
                installManPage man-pages/*.1
              '';
            }
          );

          checks = {
            inherit package;
            test = craneLib.cargoTest withDeps;
            clippy = craneLib.cargoClippy (
              withDeps
              // {
                cargoClippyExtraArgs = "--all-targets -- --deny warnings";
              }
            );
            fmt = pkgs.runCommand "remcoder-fmt-check" { } ''
              cd ${common.src}
              ${pkgs.rustfmt}/bin/rustfmt --edition 2024 --check ${crateRoots}
              touch $out
            '';
          };
        in
        {
          inherit package checks;

          formatter = pkgs.writeShellScriptBin "remcoder-fmt" ''
            exec ${pkgs.rustfmt}/bin/rustfmt --edition 2024 "$@" ${crateRoots}
          '';

          devShell = craneLib.devShell {
            inherit checks;
            packages = [ pkgs.just ];
          };
        };
    in
    {
      packages = forEachSystem (s: {
        default = s.package;
      });
      checks = forEachSystem (s: s.checks);
      formatter = forEachSystem (s: s.formatter);
      devShells = forEachSystem (s: {
        default = s.devShell;
      });

      lib.packageFor = pkgs: (perPkgs pkgs).package;
    };
}
