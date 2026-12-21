#!/usr/bin/env bash
# Run the vendored obscura-net and obscura-render test suites (#1909).
#
# They cannot run from the root package: they are not root workspace members
# and need dev-dependencies, plus files that live outside crates/ in the
# Obscura repository (render-repros/, crates/test-support/). This script
# rebuilds Obscura's layout in a temporary directory:
#
#   <tmp>/crates/{Cargo.toml, obscura-js, obscura-net, obscura-render}  <- vendor/obscura-native
#   <tmp>/crates/test-support, <tmp>/render-repros                      <- pinned upstream checkout
#   <tmp>/vendor/{taffy, cosmic-text, wreq-util}                        <- this repository
#
# and runs each test in its own process, as upstream does with cargo-nextest
# (several tests set process environment variables or cache it per process).
# Tests listed in scripts/obscura-vendor-tests.known-failures also fail at the
# pristine pinned revision; any other failure fails the run.
#
# Usage: scripts/test_obscura_vendor_crates.sh <obscura checkout at the pinned rev>
set -euo pipefail

upstream=${1:?usage: $0 <obscura checkout at the pinned revision>}
repo=$(cd "$(dirname "$0")/.." && pwd)
rev=$(sed -n 's/.*obscura-core = .*rev = "\([0-9a-f]\{40\}\)".*/\1/p' "$repo/Cargo.toml")
test -n "$rev"
actual=$(git -C "$upstream" rev-parse HEAD)
if [ "$actual" != "$rev" ]; then
  echo "upstream checkout is at $actual, expected pinned $rev" >&2
  exit 1
fi

work=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/obscura-vendor-tests.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/crates" "$work/vendor"
cp -R "$repo/vendor/obscura-native/." "$work/crates/"
cp -R "$upstream/crates/test-support" "$work/crates/"
cp -R "$upstream/render-repros" "$work/"
cp -R "$repo/vendor/taffy" "$repo/vendor/cosmic-text" "$repo/vendor/wreq-util" "$work/vendor/"
# The same crates.io patches as the root manifest (and Obscura's own).
cat >>"$work/crates/Cargo.toml" <<'EOF'

[patch.crates-io]
taffy = { path = "../vendor/taffy" }
cosmic-text = { path = "../vendor/cosmic-text" }
wreq-util = { path = "../vendor/wreq-util" }
EOF
cp "$repo/scripts/obscura-vendor-tests.Cargo.lock" "$work/crates/Cargo.lock"

manifest="$work/crates/Cargo.toml"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$work/target}
# The features the gateway builds them with: paint holds the incremental
# render/prepare path and its tests; stealth the wreq transport.
cargo test --locked --manifest-path "$manifest" -p obscura-net -p obscura-render --no-run \
  --features obscura-render/paint,obscura-net/stealth \
  --message-format=json-render-diagnostics >"$work/build.json"
python3 -I -c '
import json, sys
for line in open(sys.argv[1]):
    msg = json.loads(line)
    if msg.get("reason") == "compiler-artifact" and msg.get("profile", {}).get("test") and msg.get("executable"):
        print(msg["target"]["name"] + "\t" + msg["executable"])
' "$work/build.json" | sort -u >"$work/binaries"

known="$repo/scripts/obscura-vendor-tests.known-failures"
passed=0
: >"$work/failed"
while IFS=$'\t' read -r target binary; do
  # Like cargo test, run from the crate directory (fixtures are crate-relative).
  case "$(basename "$binary")" in
    obscura_net-*) crate_dir="$work/crates/obscura-net" ;;
    *) crate_dir="$work/crates/obscura-render" ;;
  esac
  while IFS= read -r name; do
    [ -n "$name" ] || continue
    if (cd "$crate_dir" && "$binary" --exact "$name" --test-threads=1 >"$work/out" 2>&1); then
      passed=$((passed + 1))
    else
      echo "$target::$name" >>"$work/failed"
    fi
  done < <("$binary" --list --format terse 2>/dev/null | sed -n 's/: test$//p')
done <"$work/binaries"

sort -o "$work/failed" "$work/failed"
{ grep -v '^#' "$known" || true; } | sed '/^$/d' | sort >"$work/known"
unexpected=$(comm -23 "$work/failed" "$work/known")
fixed=$(comm -13 "$work/failed" "$work/known")
echo "vendored obscura-net/render: $passed passed, $(wc -l <"$work/failed" | tr -d ' ') failed ($(wc -l <"$work/known" | tr -d ' ') known upstream failures)"
if [ -n "$fixed" ]; then
  echo "known upstream failures that now pass (remove them from $known):"
  printf '  %s\n' $fixed
fi
if [ -n "$unexpected" ]; then
  echo "unexpected failures:" >&2
  printf '  %s\n' $unexpected >&2
  exit 1
fi
