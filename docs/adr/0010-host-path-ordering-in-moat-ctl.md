# Host PATH ordering in moat-ctl and control configuration

`moat-ctl shell-hook` owns managed host `PATH` ordering instead of the Nix-generated **host devshell** hook. The **control configuration** gains a required `managedHostBinPaths` array listing built-in **moat client** and `moat-ctl` package `bin` directories followed by explicit **command wrapper** package directories in declaration order; Nix remains the source of those paths and their ordering, while `moat-ctl` computes the resulting `PATH` as raw bytes, splits on `:` preserving leading, middle, and trailing empty entries, deduplicates managed directories in first-occurrence order, prepends them followed by the fixed runtime command wrapper directory from ADR 0008, removes matching entries, and appends the retained entries in order. `shell-hook` emits only **project root**, **moat container**, and `PATH` assignments, after lifecycle setup succeeds. `PATH` stays unowned and is read directly without rewriting for child processes, and the runtime directory is always included even when absent so later-published wrappers need no reordering. `moat-ctl` validates the complete configuration, including `managedHostBinPaths`, before lifecycle work, with no compatibility fallback for older configurations. `__NIX_MOAT_COMMAND_WRAPPER_DIR` is removed because the runtime directory is fixed relative to the **project root** and no binary needs a shell-exported path.

## Considered Options

- **Keep PATH ordering in the Nix-generated host hook, as ADR 0008 previously did.** Rejected because it splits one contract across shell arrays, environment variables, and Rust, leaves the hook fragile and hard to test, and required a variable no binary consumes; accepting host `bin` paths as **control configuration** supersedes the earlier lifecycle-data-only stance.
- **Keep `__NIX_MOAT_COMMAND_WRAPPER_DIR` as the runtime-directory source.** Rejected because the directory is fixed relative to the **project root** and a stale inherited value could redirect ordering.
- **Use shell-string or UTF-8-only `PATH` handling.** Rejected because `PATH` is an arbitrary byte string and conversion loses non-UTF-8 bytes, special characters, and trailing empty entries.
- **Omit the runtime wrapper directory when it does not exist yet.** Rejected because a fresh entry may run before runtime wrappers are published, and keeping the directory in place lets later wrappers be found without reordering.
- **Validate `managedHostBinPaths` only in `shell-hook`, or provide a compatibility fallback.** Rejected because `start`, `status`, and `restart` load the same strict configuration, and a Nix/`moat-ctl` mismatch indicates a broken **host devshell** that should fail loudly.

## Consequences

- `managedHostBinPaths` is required; older configurations missing it fail structured validation before container lifecycle work.
- The managed host hook stays declarative and small, and `shell-hook` prints no partial assignments if container lifecycle fails.
- `PATH` remains unowned and visible to child processes, with empty and non-UTF-8 entries preserved and repeated hook evaluation idempotent.
- Launcher runtime wrapper publication, **moat devshell** configuration, fingerprints, labels, cache keys, lifecycle decisions, and server behavior are unchanged; inherited `__NIX_MOAT_COMMAND_WRAPPER_DIR` values are ignored.
