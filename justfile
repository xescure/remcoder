[doc('List the commands.')]
default:
    @just --list

[doc('Everything CI runs: package, tests, clippy, formatting.')]
check:
    nix flake check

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
