#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf 'ticket-worktree: invalid invocation: %s\n' "$*" >&2
  printf 'ticket-worktree: hint: use scripts/ticket-worktree.sh create <number> <slug> [base] or remove <number> <slug> [--delete-branch]\n' >&2
  exit 2
}

fail() {
  printf 'ticket-worktree: %s\n' "$1" >&2
  exit 1
}

[[ $# -ge 3 ]] || usage "missing arguments"
command="$1"
number="$2"
slug="$3"
shift 3

case "$number" in
  ''|*[!0-9]*) usage "ticket number must be digits" ;;
esac
case "$slug" in
  ''|*[!a-z0-9-]*|-*|*-|*--*) usage "ticket slug must be lowercase words separated by single hyphens" ;;
esac

branch="ticket/${number}-${slug}"
common_dir="$(git rev-parse --path-format=absolute --git-common-dir)"
main_root="$(dirname "$common_dir")"
worktree_base="${NIX_MOAT_WORKTREE_DIR:-$main_root/.worktree}"
worktree_dir="$worktree_base/ticket-${number}-${slug}"

case "$command" in
  create)
    [[ $# -le 1 ]] || usage "too many arguments"
    if [[ $# -eq 1 ]]; then
      base="$1"
    else
      base="$(git symbolic-ref --quiet --short HEAD)" || fail "cannot infer base branch from detached HEAD"
    fi
    if git show-ref --verify --quiet "refs/heads/$branch"; then
      fail "branch '$branch' already exists"
    fi
    if [[ -e "$worktree_dir" ]]; then
      fail "worktree directory '$worktree_dir' already exists"
    fi
    mkdir -p "$worktree_base"
    git worktree add -b "$branch" "$worktree_dir" "$base" >&2
    printf 'worktree: %s\n' "$worktree_dir"
    printf 'branch: %s\n' "$branch"
    ;;
  remove)
    delete_branch=0
    for arg in "$@"; do
      case "$arg" in
        --delete-branch) delete_branch=1 ;;
        *) usage "unknown option '$arg'" ;;
      esac
    done
    git worktree remove "$worktree_dir"
    if [[ "$delete_branch" -eq 1 ]]; then
      git branch -d "$branch"
    fi
    ;;
  *)
    usage "unknown command '$command'"
    ;;
esac
