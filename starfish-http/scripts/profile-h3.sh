#!/usr/bin/env bash
# Run a single HTTP/3 profile under GNU gprofng on Linux, outside Cargo.
set -euo pipefail
cd "$(dirname "$0")/../.."
case "${1:-}" in
  get|multiplex|connect) requests=12000 ;;
  upload|download) requests=512 ;;
  *) echo "usage: $0 get|multiplex|connect|upload|download [benchmark options]" >&2; exit 2 ;;
esac
profile=$1
shift
for arg in "$@"; do
  case "$arg" in
    --profile|--help|-h) echo "choose the profile with the first argument" >&2; exit 2 ;;
  esac
done
for tool in cargo python3 gprofng; do
  command -v "$tool" >/dev/null || { echo "missing $tool" >&2; exit 1; }
done
exe=$(cargo bench -p starfish-http --bench h3 --no-run --message-format=json |
  python3 -c '
import json, sys
for line in sys.stdin:
    obj = json.loads(line)
    if obj["reason"] == "compiler-message":
        print(obj["message"]["rendered"], file=sys.stderr, end="")
    if obj["reason"] == "compiler-artifact" and obj["target"]["name"] == "h3" and obj["executable"]:
        print(obj["executable"])
')
[[ -x "$exe" ]] || { echo "missing h3 bench executable" >&2; exit 1; }

target=$(cargo metadata --no-deps --format-version 1 |
  python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
out=$(mktemp -d "$target/h3-$profile.XXXXXXXX")
echo "Profile directory: $out" >&2
gprofng collect app -p hi -o "$out/cpu.er" "$exe" --profile "$profile" \
  --requests "$requests" "$@" >"$out/run.log" 2>&1 || { cat "$out/run.log" >&2; exit 1; }
grep '^{' "$out/run.log" | tee "$out/result.json"
gprofng display text -functions "$out/cpu.er" >"$out/functions.txt"
gprofng display text -calltree "$out/cpu.er" >"$out/calltree.txt"
head -n 16 "$out/functions.txt" >&2
