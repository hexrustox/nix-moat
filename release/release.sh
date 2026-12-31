#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

fail() {
  printf 'release: %s\n' "$1" >&2
  exit 1
}

if [[ -n "$(git status --porcelain)" ]]; then
  fail "cannot start a release with a dirty worktree"
fi

if [[ ! -t 0 ]]; then
  fail "cannot read the release version from a non-interactive terminal"
fi

current_version="$(
  awk '
    /^\[package\]$/ { in_package = 1; next }
    /^\[/ { in_package = 0 }
    in_package && /^version[[:space:]]*=/ {
      sub(/^version[[:space:]]*=[[:space:]]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' Cargo.toml
)"
if [[ -z "$current_version" ]]; then
  fail "cannot read the package version from 'Cargo.toml'"
fi

printf 'Current version: %s\n' "$current_version"
read -r -p "New version: " version

if [[ -z "$version" ]]; then
  fail "cannot release an empty version"
fi
if [[ "$version" == v* ]]; then
  fail "cannot use a 'v' prefix in version '$version'"
fi
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$ ]]; then
  fail "invalid version '$version'"
fi
if [[ "$version" == "$current_version" ]]; then
  fail "cannot release version '$version': it is already the current version"
fi

tag="v$version"
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  fail "cannot release version '$version': tag '$tag' already exists"
fi

sed -i "s/^version = \"${current_version}\"$/version = \"${version}\"/" Cargo.toml

cargo update --workspace

archive_path="$(nix build --no-link --print-out-paths ./release#archive)"
hash="$(nix hash file --type sha256 --sri "$archive_path")"

sed -i "s|^\([[:space:]]*hash = \)\"sha256-[^\"]*\";\$|\1\"${hash}\";|" lib/prebuilt.nix

task check

git add -- Cargo.toml Cargo.lock lib/prebuilt.nix
convco commit --chore -s release -m "release v${version}"
git tag -a "$tag" -m "$tag"

printf 'Created release commit and tag %s\n' "$tag"
