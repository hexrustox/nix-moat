//! Explicit rootless Podman checks for fresh host devshell entry, container
//! reuse, restart, cache restoration after manual teardown, and the optional
//! base image, all against a shared persistent Nix store volume.
//!
//! These tests are ignored by default because they require real Nix, Git, a
//! working rootless Podman installation, and network or substituter access
//! when the shared store volume is cold. Run checks explicitly with:
//!
//! ```sh
//! cargo nextest run --test podman_e2e --run-ignored only --no-capture
//! ```
//!
//! Run only the end-to-end check with the filter `end_to_end`, or the base
//! image check with the filter `base_image`.

#[path = "podman_e2e/base_image.rs"]
mod base_image;
#[path = "podman_e2e/end_to_end.rs"]
mod end_to_end;
#[path = "podman_e2e/fixture.rs"]
mod fixture;
#[path = "podman_e2e/harness.rs"]
mod harness;
#[path = "podman_e2e/lifecycle.rs"]
mod lifecycle;

#[test]
#[ignore = "requires Nix, Git, a working rootless Podman installation, and cold-cache network/substituters; run with `cargo nextest run --test podman_e2e --run-ignored only --no-capture`"]
fn end_to_end_host_devshell_reuses_restarts_and_restores_cache() {
    end_to_end::run();
}

#[test]
#[ignore = "requires Nix, Git, a working rootless Podman installation, and cold-cache network/substituters; run with `cargo nextest run --test podman_e2e --run-ignored only --no-capture`"]
fn base_image_satisfies_moat_image_contract() {
    base_image::run();
}
