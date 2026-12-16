#!/usr/bin/env bash
set -euo pipefail

# Lock-free reclamation validation gate (items 1-3 from AGENTS.md / CLAUDE.md):
#   1. Nightly AddressSanitizer on epoch + crossbeam stress suites + core map tests
#   2. Release-mode loops (>=10x required in gate mode) with freed-memory poisoning
#   3. Release + debug-assertions=yes so retire-while-reachable canaries run at
#      release timing
#
# Intended for dedicated multi-core Linux (x86-64) or macOS (ARM64) hardware
# rather than small hosted CI runners.
#
# Known limitation (tracked in Engram w-9216a67b1f41): `starfish-epoch`
# unconditionally registers `EpochAlloc` (wrapping `MiMalloc`) as its global
# allocator, so `starfish-epoch` test allocations currently bypass ASan heap-UAF
# shadow poisoning and glibc `MALLOC_PERTURB_` / macOS `MallocScribble` (those
# lanes still validate `starfish-epoch` under release timing and debug-assertion
# canaries). The core map_collection_tests run directly under ASan. Poisoned
# release loops run the epoch and crossbeam suites; the crossbeam suite
# exercises core collections using the system allocator.
#
# Cargo gives CARGO_ENCODED_RUSTFLAGS precedence over RUSTFLAGS, so clear it
# before setting the exact compiler flags required by each lane.
unset CARGO_ENCODED_RUSTFLAGS

TARGET="${RECLAMATION_TARGET:-x86_64-unknown-linux-gnu}"
ASAN_TOOLCHAIN="${RECLAMATION_ASAN_TOOLCHAIN:-+nightly}"
RELEASE_LOOPS="${RECLAMATION_RELEASE_LOOPS:-10}"
SMOKE_MODE="${RECLAMATION_SMOKE:-0}"

if ! [[ "${RELEASE_LOOPS}" =~ ^[1-9][0-9]*$ ]]; then
  echo "RECLAMATION_RELEASE_LOOPS must be a positive integer (got '${RELEASE_LOOPS}')" >&2
  exit 2
fi
if (( RELEASE_LOOPS < 10 )) && [[ "${SMOKE_MODE}" != "1" ]]; then
  echo "RECLAMATION_RELEASE_LOOPS=${RELEASE_LOOPS} is below the 10-iteration gate minimum." >&2
  echo "Set RECLAMATION_SMOKE=1 to run a shortened non-gate smoke check." >&2
  exit 2
fi

if [[ "${ASAN_TOOLCHAIN}" != +* ]]; then
  echo "RECLAMATION_ASAN_TOOLCHAIN must start with '+' (got '${ASAN_TOOLCHAIN}')" >&2
  exit 2
fi

HOST_OS="$(uname -s)"
if [[ -z "${RECLAMATION_TARGET:-}" && "${HOST_OS}" == "Darwin" ]]; then
  case "$(uname -m)" in
    arm64) TARGET="aarch64-apple-darwin" ;;
    x86_64) TARGET="x86_64-apple-darwin" ;;
  esac
fi

echo "=== Toolchains ==="
cargo --version
cargo "${ASAN_TOOLCHAIN}" --version

echo "=== Lane 1/3: AddressSanitizer (${ASAN_TOOLCHAIN}, target=${TARGET}) ==="
env RUSTFLAGS='-Zsanitizer=address' \
  cargo "${ASAN_TOOLCHAIN}" test -p starfish-epoch --target "${TARGET}"

env RUSTFLAGS='-Zsanitizer=address' \
  cargo "${ASAN_TOOLCHAIN}" test -p starfish-crossbeam --target "${TARGET}" \
    --test skip_list_map_epoch \
    --test skip_list_map_reclamation \
    --test skip_list_pair_epoch \
    --test sorted_list_map_epoch \
    --test skip_trie_map_epoch

env RUSTFLAGS='-Zsanitizer=address' \
  cargo "${ASAN_TOOLCHAIN}" test -p starfish-core --target "${TARGET}" \
    --test map_collection_tests

echo "=== Lane 2/3: Release loops (${RELEASE_LOOPS}x with freed-memory poisoning) ==="
for ((i = 1; i <= RELEASE_LOOPS; i++)); do
  # Cycle through distinct non-zero byte values in 1..=255 (23 is coprime to 255).
  perturb=$(( ((i - 1) * 23) % 255 + 1 ))
  if [[ "${HOST_OS}" == "Darwin" ]]; then
    echo "--- Release loop ${i}/${RELEASE_LOOPS} (MallocScribble=1 MallocPreScribble=1) ---"
    env MallocScribble=1 MallocPreScribble=1 RUSTFLAGS='' \
      cargo test --release -p starfish-epoch
    env MallocScribble=1 MallocPreScribble=1 RUSTFLAGS='' \
      cargo test --release -p starfish-crossbeam
  else
    # glibc's per-thread cache bypasses free-time perturbation on small blocks.
    # Keep caller tunables and override any earlier tcache_count for this lane.
    tunables="${GLIBC_TUNABLES:+${GLIBC_TUNABLES}:}glibc.malloc.tcache_count=0"
    echo "--- Release loop ${i}/${RELEASE_LOOPS} (MALLOC_PERTURB_=${perturb}, tcache disabled) ---"
    env GLIBC_TUNABLES="${tunables}" MALLOC_PERTURB_="${perturb}" RUSTFLAGS='' \
      cargo test --release -p starfish-epoch
    env GLIBC_TUNABLES="${tunables}" MALLOC_PERTURB_="${perturb}" RUSTFLAGS='' \
      cargo test --release -p starfish-crossbeam
  fi
done

echo "=== Lane 3/3: Release + debug-assertions=yes ==="
env RUSTFLAGS='-C debug-assertions=yes' \
  cargo test --release -p starfish-epoch

env RUSTFLAGS='-C debug-assertions=yes' \
  cargo test --release -p starfish-crossbeam

if (( RELEASE_LOOPS < 10 )); then
  echo "=== Lock-free reclamation SMOKE RUN PASSED (${RELEASE_LOOPS}x; not a full >=10x gate) ==="
else
  echo "=== Lock-free reclamation validation gate PASSED ==="
fi
