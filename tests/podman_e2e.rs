//! Explicit rootless Podman checks for the shared base store volumes, fresh
//! host devshell entry over a disposable overlay upper, container reuse,
//! restart, cache restoration after manual teardown, and the optional base
//! image.
//!
//! These tests are ignored by default because they require real Nix, Git, a
//! working rootless Podman installation, and network or substituter access
//! when a shared base store volume is cold. `warm_only` and `end_to_end` also
//! require host `fuse-overlayfs` on `PATH` and a usable `/dev/fuse` device.
//! The `end_to_end` check additionally requires rootless Podman overlay volume
//! support with explicit `upperdir` and `workdir` paths; `warm_only` uses
//! default Podman volume options. Run both checks explicitly with:
//!
//! ```sh
//! cargo nextest run --test podman_e2e --run-ignored only --no-capture
//! ```
//!
//! Run only the warm-only check with the filter `warm_only`, the end-to-end
//! check with the filter `end_to_end`, or the base image check with the filter
//! `base_image`.

#[path = "podman_e2e/base_image.rs"]
mod base_image;
#[path = "podman_e2e/end_to_end.rs"]
mod end_to_end;
#[path = "podman_e2e/fixture.rs"]
mod fixture;
#[path = "podman_e2e/fuse.rs"]
mod fuse;
#[path = "podman_e2e/harness.rs"]
mod harness;
#[path = "podman_e2e/layers.rs"]
mod layers;
#[path = "podman_e2e/lifecycle.rs"]
mod lifecycle;
#[path = "podman_e2e/warm_only.rs"]
mod warm_only;

#[test]
#[ignore = "requires Nix, Git, fuse-overlayfs, usable /dev/fuse, a working rootless Podman installation, and cold-cache network/substituters; run with `cargo nextest run --test podman_e2e --run-ignored only --no-capture`"]
fn warm_only_bootstraps_and_invalidates_layered_store_volumes() {
    warm_only::run();
}

#[test]
#[ignore = "requires Nix, Git, fuse-overlayfs, usable /dev/fuse, a working rootless Podman installation with overlay volume support, and cold-cache network/substituters; run with `cargo nextest run --test podman_e2e --run-ignored only --no-capture`"]
fn end_to_end_host_devshell_reuses_restarts_and_restores_cache() {
    end_to_end::run();
}

#[test]
#[ignore = "requires Nix, Git, a working rootless Podman installation, and cold-cache network/substituters; run with `cargo nextest run --test podman_e2e --run-ignored only --no-capture`"]
fn base_image_satisfies_moat_image_contract() {
    base_image::run();
}
