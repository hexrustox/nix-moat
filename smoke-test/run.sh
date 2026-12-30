#!/usr/bin/env bash
# Source this script to keep your shell in the generated project:
#   source smoke-test/run.sh

_smoke_test_setup() (
  set -euo pipefail

  script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
  checkout="$(cd -- "$script_dir/.." && pwd -P)"

  encode_path() {
    local LC_ALL=C value="$1" result="" char hex
    local i
    for ((i = 0; i < ${#value}; i++)); do
      char="${value:i:1}"
      case "$char" in
        [a-zA-Z0-9._~/-]) result+="$char" ;;
        *)
          printf -v hex '%%%02X' "'$char"
          result+="$hex"
          ;;
      esac
    done
    printf '%s' "$result"
  }

  json_string() {
    local value="$1"
    value="${value//\\/\\\\}"
    value="${value//\"/\\\"}"
    value="${value//$'\n'/\\n}"
    value="${value//$'\r'/\\r}"
    value="${value//$'\t'/\\t}"
    printf '"%s"' "$value"
  }

  checkout_encoded="$(encode_path "$checkout")"
  project="${TMPDIR:-/tmp}/nix-moat-smoke-test-$(printf '%s' "$checkout" | sha256sum | cut -c1-16)"

  rm -rf "$project"
  mkdir -p "$project"
  template="$(<"$script_dir/flake.nix")"
  printf '%s\n' "${template//@NIX_MOAT_CHECKOUT@/$checkout_encoded}" >"$project/flake.nix"

  podman_options=(
    "--volume" "nix_moat_smoke-test-store:/nix"
    "--volume" "$checkout:$checkout:ro"
  )
  git_common_dir="$(git -C "$checkout" rev-parse --git-common-dir)"
  if [[ "$git_common_dir" != /* ]]; then
    git_common_dir="$checkout/$git_common_dir"
  fi
  git_common_dir="$(cd -- "$git_common_dir" && pwd -P)"
  if [[ "$git_common_dir" != "$checkout" && "$git_common_dir" != "$checkout/"* ]]; then
    podman_options+=("--volume" "$git_common_dir:$git_common_dir:ro")
  fi

  {
    printf '['
    separator=""
    for option in "${podman_options[@]}"; do
      printf '%s%s' "$separator" "$(json_string "$option")"
      separator=", "
    done
    printf ']\n'
  } >"$project/podman-options.json"

  printf '.nix-moat/\n' >"$project/.gitignore"
  git -C "$project" init -q
  git -C "$project" config user.email "smoke-test@example.invalid"
  git -C "$project" config user.name "nix-moat smoke test"
  git -C "$project" add .gitignore flake.nix podman-options.json
  git -C "$project" commit -q -m smoke-test
  (
    cd "$project"
    nix flake lock --allow-dirty-locks
  )
  git -C "$project" add flake.lock
  git -C "$project" commit -q -m smoke-test-lock

  printf '%s\n' "$project" >&3
)

if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
  _smoke_test_project="$(_smoke_test_setup 3>&1 1>&2)" || {
    unset -f _smoke_test_setup
    return 1
  }
  unset -f _smoke_test_setup
  cd -- "$_smoke_test_project" || {
    unset -v _smoke_test_project
    return 1
  }
  unset -v _smoke_test_project
  return 0
fi

_smoke_test_setup 3>&1 1>&2
exit $?
