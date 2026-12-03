#!/bin/sh
# Runs the WASM binding's wasm32 tests (crates/agentstategraph-wasm/tests)
# under Node, the way `wasm-pack test --node crates/agentstategraph-wasm` does
# on a developer machine. The binding's native tests (persistence, tasks) run
# with the rest of the workspace in `cargo test`.
#
# Needs node on PATH and the wasm32-unknown-unknown target installed. The
# test runner must be the exact wasm-bindgen version Cargo.lock resolves, or
# it can't read the test binaries. So this script pins that version and the
# published SHA-256 of its Linux x86_64 build, and fails early if Cargo.lock
# has moved on: then update both pins from the new release's assets, e.g.
#   gh api repos/wasm-bindgen/wasm-bindgen/releases/tags/<version> \
#     --jq '.assets[] | select(.name | endswith("x86_64-unknown-linux-musl.tar.gz")) | .digest'
#
# WASM_BINDGEN_TEST_RUNNER, if set, names a wasm-bindgen-test-runner to use
# instead of downloading one (wasm-pack keeps one in its cache).
set -eu

WASM_BINDGEN_VERSION=0.2.121
WASM_BINDGEN_SHA256=3039f38f65fe237b640cf06a140c919ca8d717ec5012146d145d3f27bb4d6b28

locked=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/"/, "", $3); print $3; exit }' Cargo.lock)
if [ "$locked" != "$WASM_BINDGEN_VERSION" ]; then
    echo "Cargo.lock has wasm-bindgen $locked, but .ci/wasm-test.sh pins the test runner at $WASM_BINDGEN_VERSION." >&2
    echo "Update WASM_BINDGEN_VERSION and WASM_BINDGEN_SHA256 in .ci/wasm-test.sh to $locked's release." >&2
    exit 1
fi

runner=${WASM_BINDGEN_TEST_RUNNER:-}
if [ -z "$runner" ]; then
    case "$(uname -s)-$(uname -m)" in
        Linux-x86_64) ;;
        *)
            echo "The pinned test runner is a Linux x86_64 build. Elsewhere, run" >&2
            echo "  wasm-pack test --node crates/agentstategraph-wasm" >&2
            echo "or set WASM_BINDGEN_TEST_RUNNER to a wasm-bindgen-test-runner $WASM_BINDGEN_VERSION." >&2
            exit 1
            ;;
    esac
    dir=$(mktemp -d)
    archive="$dir/wasm-bindgen.tar.gz"
    curl -fsSL -o "$archive" \
        "https://github.com/wasm-bindgen/wasm-bindgen/releases/download/$WASM_BINDGEN_VERSION/wasm-bindgen-$WASM_BINDGEN_VERSION-x86_64-unknown-linux-musl.tar.gz"
    echo "$WASM_BINDGEN_SHA256  $archive" | sha256sum -c -
    tar -xzf "$archive" -C "$dir" --strip-components=1
    runner="$dir/wasm-bindgen-test-runner"
fi

node --version
"$runner" --version
CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER="$runner" \
    cargo test --locked -p agentstategraph-wasm --target wasm32-unknown-unknown
