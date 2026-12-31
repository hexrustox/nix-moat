#!/bin/sh
set -eu

saw_ref=0
run_checks=0

validate_release_tag() {
  tag=$1
  commit=$2
  if command -v moat-release >/dev/null 2>&1; then
    moat-release validate-tag "$tag" --commit "$commit"
  else
    cargo run --locked --quiet --bin moat-release -- validate-tag "$tag" --commit "$commit"
  fi
}

while IFS=' ' read -r local_ref local_sha remote_ref remote_sha; do
  if [ -z "${remote_ref:-}" ]; then
    continue
  fi
  saw_ref=1
  case "$remote_ref" in
    refs/tags/*)
      tag=${remote_ref#refs/tags/}
      validate_release_tag "$tag" "$local_sha"
      ;;
    *)
      run_checks=1
      ;;
  esac
done

if [ "$saw_ref" -eq 0 ]; then
  run_checks=1
fi

if [ "$run_checks" -eq 1 ]; then
  exec task check
fi
