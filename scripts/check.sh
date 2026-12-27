#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

usage() {
  printf 'check: invalid invocation: %s\n' "$*" >&2
  printf 'check: hint: use scripts/check.sh or scripts/check.sh --fast\n' >&2
  exit 2
}

[[ $# -le 1 ]] || usage "too many arguments"
mode="${1:-full}"
case "$mode" in
  full) ;;
  --fast) ;;
  *) usage "unknown option '$mode'" ;;
esac

cargo fmt --check
typos
nixfmt --check flake.nix dev/flake.nix lib/default.nix tests/e2e/fixture/flake.nix

run_quiet() {
  local log status
  log="$(mktemp)"
  if "$@" >"$log" 2>&1; then
    rm -f "$log"
    return 0
  fi
  status=$?
  cat "$log" >&2
  rm -f "$log"
  return "$status"
}

if [[ "$mode" == "full" ]]; then
  cargo clippy --all-targets --all-features --locked -- -D warnings
  run_quiet cargo test --locked -- --quiet
fi
