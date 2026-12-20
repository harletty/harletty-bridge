#!/usr/bin/env bash
# Assert the artifacts this workspace builds stay in separate crate graphs.
#
# The repo produces realtime plugins, one per codec family
# (harletty-{dolby,dts,iamf}-bridge), and an offline CLI (harletty) from one
# decoder lineage. The whole point of splitting them into
# sibling packages instead of feature-gating one inside the other is that the
# bridge's compile time, binary size and runtime cost are unaffected by the
# CLI's existence. That property is invisible in review — someone adds a
# convenient `use damf::…` in bridge/src and nothing looks wrong — so it is
# checked mechanically here instead of being left to convention.
#
# See docs/plan-truehdd-resurrection-in-harletty.md ("Dependency rules").
set -uo pipefail

repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_dir"

status=0

# A deny check covers every target (`--target all`): run on Linux, plain
# `cargo tree` leaves out dependencies only Windows or macOS builds pull in.
# A required dependency must be there on each target the release builds, so
# `require` asks each of them in turn (the union would hide a dependency only
# one platform has). Only stdout is parsed; cargo's warnings and errors go to
# stderr as they are, so a warning is never read as a dependency.
release_targets=(
  x86_64-unknown-linux-gnu
  x86_64-pc-windows-msvc
  aarch64-apple-darwin
  x86_64-apple-darwin
)

# $1 = package, $2 = human description, rest = crate names that must be absent.
# FEATURES, when set, builds the package with exactly those features
# (--no-default-features --features "$FEATURES") instead of its defaults.
check() {
  local pkg="$1" desc="$2"; shift 2
  local args=(-p "$pkg" -e normal --target all)
  if [ -n "${FEATURES:-}" ]; then
    args+=(--no-default-features --features "$FEATURES")
  fi
  local tree
  if ! tree="$(cargo tree "${args[@]}")"; then
    echo "FAIL: cargo tree -p $pkg failed (above)" >&2
    status=1
    return
  fi

  local found=()
  for crate in "$@"; do
    # Match a dependency line's crate name: "<tree glyphs><name> v<version>".
    if grep -qE "(^|[^[:alnum:]_-])${crate} v[0-9]" <<<"$tree"; then
      found+=("$crate")
    fi
  done

  if [ ${#found[@]} -gt 0 ]; then
    echo "FAIL: $pkg ($desc) must not depend on: ${found[*]}" >&2
    for crate in "${found[@]}"; do
      echo "  --- path to $crate ---" >&2
      cargo tree "${args[@]}" -i "$crate" 2>/dev/null | head -20 >&2
    done
    status=1
  else
    echo "ok: $pkg ($desc) is clean of: $*"
  fi
}

# $1 = package, $2 = human description, $3 = a crate it must depend on, on
# every release target: the neutral crates are meant for both sides, so
# their use is checked too.
require() {
  local pkg="$1" desc="$2" crate="$3" target tree missing=()
  for target in "${release_targets[@]}"; do
    if ! tree="$(cargo tree -p "$pkg" -e normal --target "$target")"; then
      echo "FAIL: cargo tree -p $pkg --target $target failed (above)" >&2
      status=1
      return
    fi
    if ! grep -qE "(^|[^[:alnum:]_-])${crate} v[0-9]" <<<"$tree"; then
      missing+=("$target")
    fi
  done
  if [ ${#missing[@]} -gt 0 ]; then
    echo "FAIL: $pkg ($desc) does not depend on $crate on: ${missing[*]}" >&2
    status=1
  else
    echo "ok: $pkg ($desc) depends on $crate on every release target"
  fi
}

# $1 = package, $2 = human description: the package may have no normal
# dependency at all, with every feature enabled (an optional dependency
# behind a feature counts).
alone() {
  local pkg="$1" desc="$2" tree extra
  if ! tree="$(cargo tree -p "$pkg" -e normal --target all --all-features --depth 1 --prefix none)"; then
    echo "FAIL: cargo tree -p $pkg failed (above)" >&2
    status=1
    return
  fi
  extra="$(tail -n +2 <<<"$tree" | grep -v '^$')"
  if [ -n "$extra" ]; then
    echo "FAIL: $pkg ($desc) must have no dependency, has:" >&2
    echo "$extra" >&2
    status=1
  else
    echo "ok: $pkg ($desc) has no dependency, all features on"
  fi
}

# What no bridge may hold: the offline writers and CLI machinery, and a logger
# of its own (its diagnostics go through the host's log sink).
cli=(damf clap indicatif indicatif-log-bridge env_logger)

# The plugins, one per codec family: each holds its own family's decoders and
# no other's (the IAMF plugin none but iamf-rs), nor anything of the CLI.
check harletty-dolby-bridge "Dolby plugin" dca auro iamf-dec iamf-obu iamf-codecs "${cli[@]}"
check harletty-dts-bridge "DTS plugin" truehd eac3 iamf-dec iamf-obu iamf-codecs "${cli[@]}"
check harletty-iamf-bridge "IAMF plugin" truehd eac3 dca auro "${cli[@]}"

# The combined bridge (an rlib, kept with its router tests until it is removed).
check harletty-bridge "combined bridge" "${cli[@]}"

# What the codec families share holds no decoder, and a family holds no other
# family's decoders: an IAMF-only bridge carries none of them
# (docs/plan-codec-family-crates.md).
check bridge-common "shared by the codec families" truehd eac3 dca auro iamf-dec iamf-obu iamf-codecs
# The plugins' development tools (bridge_bench, the fuzz input): no decoder.
check bridge-testkit "plugin development tools" truehd eac3 dca auro iamf-dec iamf-obu iamf-codecs "${cli[@]}"
check bridge-family-iamf "IAMF family" truehd eac3 dca auro
check bridge-family-dolby "Dolby family" dca auro iamf-dec iamf-obu iamf-codecs
FEATURES=iamf check harletty-bridge "IAMF-only combined build" truehd eac3 dca auro
check bridge-family-dts "DTS family" truehd eac3 iamf-dec iamf-obu iamf-codecs

# ...and the offline CLI must never pull in the bridge ABI: it stays a pure
# offline tool, buildable without the sibling Omniphony checkout.
check harletty "offline CLI" bridge_api spdif abi_stable

# The neutral session crate is shared by the plugins and the CLI. The
# plugins and the CLI are built in one cargo invocation (release.yml builds
# all four; build_bridge.sh the three plugins), where features unify: a
# dependency this crate gained, even an optional one behind a feature one
# side turns on, would land in every plugin and in the CLI. So it holds no
# dependency at all, with every feature on; shared code that needs a decoder
# belongs to that codec's own crate. The deny list below says why, should
# this allowance ever be widened.
alone decode-session "neutral session crate"
check decode-session "neutral session crate" bridge_api spdif abi_stable \
  truehd eac3 dca auro iamf-dec iamf-obu iamf-codecs "${cli[@]}"
require bridge-common "shared by the codec families" decode-session
require harletty "offline CLI" decode-session

exit $status
