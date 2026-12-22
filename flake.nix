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

      releasesBuiltOn = nixpkgs.legacyPackages.x86_64-linux;
      releaseTargets = {
        x86_64-linux = releasesBuiltOn.pkgsCross.musl64;
        aarch64-linux = releasesBuiltOn.pkgsCross.aarch64-multiplatform-musl;
        x86_64-windows = releasesBuiltOn.pkgsCross.mingw-msvcrt-x86_64;
      };
      referenceTarget = "x86_64-linux";

      goldenArchives = nixpkgs.lib.fileset.maybeMissing ./tests/golden;
      smokeFiles = nixpkgs.lib.fileset.toSource {
        root = ./tests;
        fileset = nixpkgs.lib.fileset.unions [
          ./tests/smoke.sh
          goldenArchives
        ];
      };

      perPkgs =
        pkgs:
        let
          craneLib = crane.mkLib pkgs;
          hostPlatform = pkgs.stdenv.hostPlatform;

          common = {
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                (craneLib.fileset.commonCargoSources ./.)
                ./vendor/pbdems2
                goldenArchives
              ];
            };
            strictDeps = true;
          }
          // pkgs.lib.optionalAttrs hostPlatform.isMusl {
            "CARGO_TARGET_${hostPlatform.rust.cargoEnvVarTarget}_RUSTFLAGS" = "-C target-feature=+crt-static";
          };
          cargoArtifacts = craneLib.buildDepsOnly common;
          withDeps = common // {
            inherit cargoArtifacts;
          };

          crateRoots = "src/lib.rs src/bin/remcoder/main.rs tests/roundtrip.rs examples/made_up_replay.rs";

          canRunWhatItBuilds = pkgs.stdenv.buildPlatform.canExecute hostPlatform;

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

          release =
            target:
            let
              executable = "remcoder${hostPlatform.extensions.executable}";
              released = "$out/remcoder-${target}${hostPlatform.extensions.executable}";
              strip = "${pkgs.stdenv.cc.bintools.bintools}/bin/${pkgs.stdenv.cc.targetPrefix}strip";
            in
            pkgs.buildPackages.runCommand "remcoder-${target}" { } ''
              install -D -m 755 ${package}/bin/${executable} ${released}
              ${strip} --strip-all ${released}
              chmod 555 ${released}
            '';

          madeUpReplay = craneLib.mkCargoDerivation (
            withDeps
            // {
              pname = "remcoder-made-up-replay";
              doInstallCargoArtifacts = false;
              buildPhaseCargoCommand = "cargo run --release --locked --example made_up_replay -- made-up-replay.dem";
              installPhaseCommand = "install -D -m 444 made-up-replay.dem $out";
            }
          );

          smokeTest =
            program:
            pkgs.runCommand "remcoder-smoke" { } ''
              RAYON_NUM_THREADS=$NIX_BUILD_CORES sh ${smokeFiles}/smoke.sh ${madeUpReplay} ${program} >$out
            '';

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
          }
          // pkgs.lib.optionalAttrs canRunWhatItBuilds {
            smoke = smokeTest "${package}/bin/remcoder";
          };
        in
        {
          inherit
            package
            release
            madeUpReplay
            smokeTest
            checks
            ;

          formatter = pkgs.writeShellScriptBin "remcoder-fmt" ''
            exec ${pkgs.rustfmt}/bin/rustfmt --edition 2024 "$@" ${crateRoots}
          '';

          devShell = craneLib.devShell {
            inherit checks;
            packages = [
              pkgs.just
              pkgs.curl
              pkgs.jq
              pkgs.zstd
              pkgs.bzip2
            ];
          };
        };

      releases = nixpkgs.lib.mapAttrs (target: pkgs: (perPkgs pkgs).release target) releaseTargets;
      reference = perPkgs releasesBuiltOn;
    in
    {
      packages =
        nixpkgs.lib.recursiveUpdate
          (forEachSystem (s: {
            default = s.package;
          }))
          {
            ${releasesBuiltOn.stdenv.hostPlatform.system} =
              {
                smoke = releasesBuiltOn.runCommand "remcoder-smoke" { } ''
                  install -D -m 444 ${smokeFiles}/smoke.sh $out/smoke.sh
                  if [ -d ${smokeFiles}/golden ]; then
                    install -D -m 444 -t $out/golden ${smokeFiles}/golden/*
                  fi
                  install -D -m 444 ${reference.madeUpReplay} $out/made-up-replay.dem
                  install -D -m 444 ${
                    reference.smokeTest "${releases.${referenceTarget}}/remcoder-${referenceTarget}"
                  } $out/archives.sha256
                '';
              }
              // nixpkgs.lib.mapAttrs' (target: release: {
                name = "release-${target}";
                value = release;
              }) releases;
          };
      checks = forEachSystem (s: s.checks);
      formatter = forEachSystem (s: s.formatter);
      devShells = forEachSystem (s: {
        default = s.devShell;
      });

      lib.packageFor = pkgs: (perPkgs pkgs).package;
    };
}
