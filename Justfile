import? "Justfile.local"

# Default the test stage to cargo-nextest (parallel scheduling, flake
# retries per .config/nextest.toml); set SWAGE_TEST_RUNNER=cargo on a
# machine without cargo-nextest installed.
export SWAGE_TEST_RUNNER := env("SWAGE_TEST_RUNNER", "nextest")

default:
    @just --list

list:
    @just --list

# Download and verify the V8 static library pinned in v8-archive.toml; every
# recipe that compiles the workspace runs it first, so the v8 crate never
# fetches an unverified archive.
fetch-v8:
    cargo run -q -p fetch-v8

setup: fetch-v8
    cargo run -p xtask -- setup

build-dev: fetch-v8
    cargo run -p xtask -- build-dev

build-dev-embedded: fetch-v8
    cargo run -p xtask -- build-dev --embed-frontend

dev gateway_port="3000" vite_port="5173" vite_host="0.0.0.0": fetch-v8
    cargo run -p xtask -- dev --gateway-port {{ gateway_port }} --vite-port {{ vite_port }} --vite-host {{ vite_host }}

fmt: fetch-v8
    cargo run -p xtask -- fmt

fmt-check: fetch-v8
    cargo run -p xtask -- fmt-check

# Workspace and frontend type check only.
check: fetch-v8
    cargo run -p xtask -- check

# Full fast static gate: local state, formatting, workspace/frontend, design-token, and clippy checks.
check-gate: fetch-v8
    cargo run -p xtask -- check-gate

clippy: fetch-v8
    cargo run -p xtask -- clippy

test: fetch-v8
    cargo run -p xtask -- test

# The browser journeys, against a gateway built from this tree. Neither
# `test` nor `verify` runs them: a build run's shakedown runs them once over
# everything it landed. Arguments go to Playwright, so
# `just test-e2e -g "<journey title>"` or `just test-e2e <file>:<line>` runs
# one journey.
[positional-arguments]
test-e2e *args: fetch-v8
    cargo run -p xtask -- test-e2e "$@"

# Rust test name regex, e.g. just test-repeat "data_root_hold|probe_accepts" 20
test-repeat filter count: fetch-v8
    cargo run -p xtask -- test-repeat {{ quote(filter) }} {{ quote(count) }}

# A few of one package's library tests, from the build the gate makes. Each
# name after the package is a part of the names to run, and several may be
# given: `just test-lib swage-gateway first_name second_name`. Nextest's own
# filters go through too: `just test-lib swage-gateway -E 'test(/one|other/)'`.
[positional-arguments]
test-lib package *filter: fetch-v8
    cargo run -p xtask -- test-lib "$@"

# The same for one integration test target, most often named `integration`.
[positional-arguments]
test-integration package target *filter: fetch-v8
    cargo run -p xtask -- test-integration "$@"

# CI runs this same recipe, so the local gate and CI cannot drift apart.
# The full gate: check-gate, the Rust and frontend tests, desktop smoke and
# projection freshness. The browser journeys are `test-e2e`'s.
verify: fetch-v8
    env -u SWAGE_HOME cargo run -p xtask -- verify

# Alias for `verify`, kept for muscle memory.
ci: verify

sweep: fetch-v8
    cargo run -p xtask -- sweep

# Move the changelog entries under changelog.d/ into CHANGELOG.md's
# Unreleased section; a release runs this before naming that section.
gather-changelog:
    cargo run -q -p xtask -- gather-changelog

# Record the store schema shipped by a release before bumping its version.
record-release-schema version:
    python3 scripts/record-release-schema.py {{ quote(version) }}

# Record the files a release's gateway writes beside its store, from a build
# of this tree run on a data root made for it.
record-release-data-root version: fetch-v8
    cargo run -p xtask -- record-release-data-root {{ quote(version) }}

# Build, upgrade and test a release in a checkout of its commit alone: the
# commit or tag named, or, with none, the commit that what is staged would be.
# `--quick` leaves out the full gate. `--hosted` also has CI check the commit,
# on a branch pushed to origin for as long as that takes, and only a pass with
# it lets the commit's release tag be pushed.
[positional-arguments]
check-release *args: fetch-v8
    cargo run -p xtask -- check-release "$@"

# Fail unless `check-release --hosted` passed this very commit in this clone.
assert-release-checked revision:
    cargo run -q -p xtask -- assert-release-checked {{ quote(revision) }}

# Show a data root the latest release made, or the release named, opening
# under a build of this tree with everything in it. The release is built from
# its own source.
check-upgrade release="": fetch-v8
    cargo run -p xtask -- check-upgrade {{ quote(release) }}

# Measure what a brand-new session is sent before anything is said, from a
# build of this tree on a data root made for it. scripts/session-opening-sizes.md
# holds the last figures, and says how each was taken.
[positional-arguments]
measure-opening *args: fetch-v8
    cargo build -p swage-gateway --bin swage
    python3 scripts/measure-opening.py "${CARGO_TARGET_DIR:-target}/debug/swage" "$@"

# Name the algorithm of each hash and key Swage keeps in a data root, and
# fail on one its lines on cryptography do not allow.
data-root-algorithms root:
    python3 scripts/data-root-algorithms.py {{ quote(root) }}

# Stand up the four TLS peers a secured connection is proved against and
# show a gateway on a fresh data root connecting to each.
secured-connection-peers swage="":
    scripts/secured-connection-peers.sh {{ if swage == "" { "" } else { quote(swage) } }}

# Make vendor/<crate> afresh from the release named, with its patch applied.
# Then `cargo update <crate>`.
vendor-crate crate version:
    scripts/vendor-crate.sh {{ quote(crate) }} {{ quote(version) }}

release: fetch-v8
    cargo run -p xtask -- release

release-force: fetch-v8
    cargo run -p xtask -- release --force-frontend

install prefix=(env("HOME") / ".local/bin"): fetch-v8
    cargo run -p xtask -- install --prefix {{ quote(prefix) }}

# Omitted flags let the installer keep a saved binding or initialise it.
install-lan prefix=(env("HOME") / ".local/bin") host="" port="": fetch-v8
    cargo run -p xtask -- install --prefix {{ quote(prefix) }} --lan {{ if host == "" { "" } else { "--host " + quote(host) } }} {{ if port == "" { "" } else { "--port " + quote(port) } }}

install-hooks:
    git config core.hooksPath .githooks
