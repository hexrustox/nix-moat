//! Explicit rootless Podman checks for `end_to_end` and `base_image`.
//!
//! `end_to_end` exercises the host devshell lifecycle, container reuse and
//! restart, manual teardown, moat devshell cache restoration, command wrappers,
//! forwarded environment, fixture package forwarding, cleanup, and the two
//! independent freshness axes: watch-file refresh preserving container identity
//! and filesystem state, active-command interruption, failed cache regeneration
//! preserving the old server, empty watch files refreshing without container
//! recreation, and container recreation with cached devshell reuse after moat
//! image or Podman creation option changes.
//! `base_image` exercises the optional base image and resulting moat image
//! contract, environment and filesystem isolation, archive validation,
//! deterministic builds, and base-backed container lifecycle.
//!
//! Both checks use one shared persistent Podman volume,
//! `nix-moat-e2e-test-store`, mounted read-write at `/nix`. It is created on
//! demand when absent and never removed by the checks. After the fixture moat
//! image is loaded and before the first fixture moat container starts, each
//! check resolves the pinned nixpkgs source on the host through the dev flake
//! input and seeds it into the shared store through the loaded fixture moat
//! image, skipping the import when the path is already valid. Each fixture
//! consumes the live nix-moat checkout through a read-only mount at its
//! canonical host path, and a tracked checkout change after fixture lock
//! generation fails the check visibly. Reset the shared volume manually with:
//!
//! ```sh
//! podman volume rm nix-moat-e2e-test-store
//! ```
//!
//! These tests are ignored by default because they require real Nix, Git, a
//! working rootless Podman installation, and network or substituter access
//! when the shared volume is cold or the pinned nixpkgs source is absent from
//! the host store. Run checks explicitly with:
//!
//! ```sh
//! cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture
//! ```
//!
//! Run only the end-to-end check with the filter `end_to_end`, or the base
//! image check with the filter `base_image`. Set
//! `__NIX_MOAT_E2E_PHASE_TIMINGS=1` to print phase timings on stderr.
//!
//! Both checks use the production `__NIX_MOAT_*` environment contract through
//! generated devshell hooks and real containers; only
//! `__NIX_MOAT_E2E_PHASE_TIMINGS` is test-only. Branch-scoped validation and
//! owned-variable removal are covered primarily by the compiled-binary suites.

#[path = "podman_e2e/base_image.rs"]
mod base_image;
#[path = "podman_e2e/end_to_end.rs"]
mod end_to_end;
#[path = "podman_e2e/fixture.rs"]
mod fixture;
#[path = "podman_e2e/freshness.rs"]
mod freshness;
#[path = "podman_e2e/harness.rs"]
mod harness;
#[path = "podman_e2e/lifecycle.rs"]
mod lifecycle;

#[test]
#[ignore = "requires Nix, Git, a working rootless Podman installation, and network or substituters when the shared volume is cold; run with `cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture`"]
fn end_to_end_host_devshell_reuses_restarts_and_restores_cache() {
    end_to_end::run();
}

#[test]
#[ignore = "requires Nix, Git, a working rootless Podman installation, and network or substituters when the shared volume is cold; run with `cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture`"]
fn base_image_satisfies_moat_image_contract() {
    base_image::run();
}
