[doc('List the commands.')]
default:
    @just --list

[doc('Everything CI runs, with emulators standing in for the ARM64 and Windows runners.')]
ci: check release smoke-emulated

[doc('The flake checks: package, tests, clippy, formatting, smoke test.')]
check:
    nix flake check

[doc('Build the release binaries and the smoke reference, which smoke-tests the x86-64 binary.')]
release:
    nix build --no-link --print-out-paths .#release-x86_64-linux .#release-aarch64-linux .#release-x86_64-windows .#smoke

[doc('Smoke-test the ARM64 binary under qemu-user and the Windows one under wine against the x86-64 archives.')]
smoke-emulated:
    #!/usr/bin/env bash
    set -euo pipefail
    built() { nix build --no-link --print-out-paths "$@"; }
    smoke=$(built .#smoke)
    arm=$(built .#release-aarch64-linux)
    windows=$(built .#release-x86_64-windows)
    qemu=$(built --inputs-from . nixpkgs#qemu-user)
    wine=$(built --inputs-from . nixpkgs#wine64)
    against_x86_64=(sh "$smoke/smoke.sh" --expect "$smoke/archives.sha256" "$smoke/made-up-replay.dem")
    "${against_x86_64[@]}" "$qemu/bin/qemu-aarch64" "$arm/remcoder-aarch64-linux"
    prefix=$(mktemp -d)
    trap 'rm -rf "$prefix"' EXIT
    WINEPREFIX=$prefix WINEDEBUG=-all "${against_x86_64[@]}" "$wine/bin/wine" "$windows/remcoder-x86_64-windows.exe"

[doc('Build the package with Nix; the program is at result/bin/remcoder.')]
build:
    nix build

[doc('Unit and end-to-end tests. No real replay is needed or read.')]
test:
    cargo test --release

[doc('Clippy with warnings as errors.')]
lint:
    cargo clippy --release --all-targets -- --deny warnings

[doc('Format the sources.')]
fmt:
    nix fmt

[doc('Pack and restore every *.dem in a directory in memory and compare.')]
real-replays dir:
    REMCODER_REPLAYS={{dir}} cargo test --release real_replays -- --nocapture

[doc('Write tests/golden/NAME.remc from the made-up replay with PROFILE, and beside it NAME.sha256 of the replay it restores to.')]
golden name profile="balanced":
    #!/usr/bin/env bash
    set -euo pipefail -o noclobber
    cargo build --release --bin remcoder --example made_up_replay
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    target/release/examples/made_up_replay "$tmp/{{name}}.dem"
    mkdir -p tests/golden
    target/release/remcoder pack --profile "{{profile}}" -o "tests/golden/{{name}}.remc" "$tmp/{{name}}.dem"
    (cd "$tmp" && sha256sum "{{name}}.dem") >"tests/golden/{{name}}.sha256"

[doc('Pack, restore and compare COUNT recent public replays from Valve with the static x86-64 release binary, as a release does.')]
recent-replays count="3":
    #!/usr/bin/env bash
    set -euo pipefail
    release=$(nix build --no-link --print-out-paths .#release-x86_64-linux)
    sh tests/real-replays.sh {{count}} "$release/remcoder-x86_64-linux"

[doc('Pack one file to a temporary archive, unpack it and compare with the original.')]
roundtrip file:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release --bin remcoder
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    target/release/remcoder pack "{{file}}" -o "$tmp/archive.remc"
    target/release/remcoder unpack "$tmp/archive.remc" -o "$tmp/restored"
    cmp "{{file}}" "$tmp/restored"
    echo "identical: {{file}}"
