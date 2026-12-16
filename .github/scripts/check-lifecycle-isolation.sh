#!/usr/bin/env bash
set -euo pipefail

# Cargo features are additive across a workspace build. Prove that forwarding
# test support alone cannot expose QUIC's invalid-state hooks unless the
# separately controlled compiler cfg is also present.
# CI runs without arguments. Local reviews pass only the changed lifecycle
# packages. A QUIC-only review enables the feature directly on that package.
scope=(--workspace)
feature=starfish-http/lifecycle-test-support
if (( $# )); then
  scope=()
  feature=starfish-quic/test-support
  for package in "$@"; do
    case "$package" in
      starfish-http) feature=starfish-http/lifecycle-test-support ;;
      starfish-quic) ;;
      *) echo "Unsupported lifecycle package '$package'" >&2; exit 2 ;;
    esac
    scope+=(-p "$package")
  done
fi

# Cargo gives CARGO_ENCODED_RUSTFLAGS precedence over RUSTFLAGS, so clear it
# before setting the exact compiler projection required by each probe.
unset CARGO_ENCODED_RUSTFLAGS
env RUSTFLAGS='' \
  cargo check "${scope[@]}" --all-targets --features "$feature"

set +e
doctest_output=$(env RUSTFLAGS='' \
  cargo test -p starfish-quic --doc --features test-support 2>&1)
doctest_status=$?
set -e
printf '%s\n' "$doctest_output"
if [[ $doctest_status -ne 0 ]]; then
  exit "$doctest_status"
fi
if ! grep -Fq '__LifecycleFeatureIsolationDoctest' <<<"$doctest_output"; then
  echo 'lifecycle feature-isolation doctest did not run'
  exit 1
fi

# Prove the inverse gate: the compiler cfg alone must fail with the deliberate
# compile_error rather than exposing the hooks or failing for an unrelated
# reason.
set +e
cfg_output=$(env RUSTFLAGS='--cfg starfish_quic_unstable_test_hooks' \
  cargo check -p starfish-quic 2>&1)
cfg_status=$?
set -e
printf '%s\n' "$cfg_output"
if [[ $cfg_status -eq 0 ]]; then
  echo 'unstable lifecycle cfg compiled without starfish-quic/test-support'
  exit 1
fi
if ! grep -Fq \
  'starfish_quic_unstable_test_hooks is reserved for lifecycle tests' \
  <<<"$cfg_output"; then
  echo 'cargo failed without proving the lifecycle cfg isolation guard'
  exit 1
fi
