//! Rootless Podman and Nix API checks for the optional base image used to
//! build the moat image.

#[path = "base_image/environment.rs"]
mod environment;
#[path = "base_image/evaluation.rs"]
mod evaluation;
#[path = "base_image/lifecycle.rs"]
mod lifecycle;

use std::path::PathBuf;

use crate::fixture::{materialize_fixture, nix_eval_raw};
use crate::harness::{Phase, StoreLayersLock, TestWorkspace, check_prerequisites, unique_name};
use crate::layers::{build_package_image, load_image_package};

const BASE_IMAGE_MARKER: &str = "nix-moat-e2e-base-file";
const ALTERNATE_BASE_IMAGE_MARKER: &str = "nix-moat-e2e-alternate-base-file";
const BASE_STORE_SENTINEL: &str = "/nix/store/00000000000000000000000000000000-moat-base-sentinel";
const MOAT_SSL_CERT_FILE: &str = "/etc/ssl/certs/ca-certificates.crt";
const DEFAULT_IMAGE_ENV: [&str; 3] = [
    "HOME=/root",
    "PATH=/bin",
    "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt",
];
const BASE_IMAGE_ENV: [&str; 4] = [
    "BASE_ONLY=base-env",
    "HOME=/base-home",
    "PATH=/base-path:/bin",
    "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt",
];

fn eval_raw(project: &std::path::Path, attribute: &str) -> String {
    nix_eval_raw(
        project,
        attribute,
        &format!("fixture evaluation of '{attribute}' should succeed"),
    )
}

pub(crate) fn run() {
    // Workflow: this single rootless Podman workflow checks the base-image
    // evaluation contract, builds and inspects resulting moat images, verifies
    // container environment and filesystem isolation, and exercises the
    // manual-teardown lifecycle after a base image change.
    let _root_phase = Phase::new("base_image");
    check_prerequisites("rootless Podman base image check");
    let _lock = StoreLayersLock::acquire();
    let workspace = TestWorkspace::new();
    let nix_volume = unique_name("nix-moat-e2e-base-image-nix");
    workspace.track_temp_volume(&nix_volume);
    workspace.podman_ok(
        &["volume", "create", &nix_volume],
        "base-image moat container persistent Nix volume should be creatable",
    );
    let podman_options = vec!["--volume".to_owned(), format!("{nix_volume}:/nix:rw")];
    materialize_fixture(&workspace.project, &podman_options);

    let evaluation = evaluation::evaluate_base_image_values(&workspace.project);
    let packages = evaluation::build_base_image_packages(&workspace.project);

    evaluation::verify_default_image_unchanged(&evaluation);
    environment::verify_default_image_environment(
        &workspace,
        &evaluation.fixture.image_ref,
        &packages.image,
    );
    evaluation::verify_invalid_image_values_fail_evaluation(&workspace.project);
    let (base_tag, alternate_tag) = verify_base_image_tags(&evaluation.base_image_tags);
    evaluation::verify_invalid_base_archives_fail_build(&workspace.project);

    let managed_store_collision = evaluation.managed_store_collision.as_str();
    assert!(
        managed_store_collision.starts_with("/nix/store/"),
        "fixture managed store collision should be a Nix store path; input: fixture output; expected: '/nix/store/' prefix; actual: {managed_store_collision:?}"
    );

    let base_image_ref = format!("nix-moat:{base_tag}");
    let image_path = packages.image_with_base.as_str();
    let loaded_ref = load_image_package(&workspace, &base_image_ref, image_path);
    environment::verify_image_config_and_tags(
        &workspace,
        &loaded_ref,
        base_tag,
        &BASE_IMAGE_ENV,
        "resulting base-backed moat image should inherit sanitized base Env with nix-moat's managed SSL_CERT_FILE and ignore base configuration",
    );
    environment::verify_image_filesystem_and_store(
        &workspace,
        &loaded_ref,
        managed_store_collision,
    );
    environment::verify_container_environment(
        &workspace,
        &loaded_ref,
        "base",
        &[
            ("BASE_ONLY", "base-env"),
            ("HOME", "/base-home"),
            ("PATH", "/base-path:/bin"),
            ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
        ],
    );
    evaluation::verify_moat_image_build_is_deterministic(
        &workspace,
        image_path,
        ".#packages.x86_64-linux.image-with-base",
    );
    environment::verify_base_image_env_variants(&workspace, &evaluation.base_image_tags, &packages);
    lifecycle::verify_host_base_shell(&workspace, &base_image_ref, base_tag);

    let alternate_image_ref = format!("nix-moat:{alternate_tag}");
    let loaded_alternate_ref = load_image_package(
        &workspace,
        &alternate_image_ref,
        &packages.image_with_alternate_base,
    );
    assert!(
        loaded_alternate_ref.ends_with(&alternate_image_ref),
        "alternate-base moat image should load under the nix-moat name and deterministic tag; expected reference ending with {alternate_image_ref:?}; actual reference: {loaded_alternate_ref:?}"
    );
    lifecycle::verify_base_image_manual_teardown_lifecycle(
        &workspace,
        &base_image_ref,
        &alternate_image_ref,
        &nix_volume,
    );
    verify_path_base_image(&workspace.project, &packages.base_image);
}

fn verify_base_image_tags(tags: &evaluation::BaseImageTags) -> (&str, &str) {
    let base_tag = tags.derivation.as_str();
    let alternate_tag = tags.alternate_derivation.as_str();
    assert!(
        !base_tag.is_empty(),
        "base image moat image tag should be non-empty; input: fixture base image; expected: non-empty tag; actual: {base_tag:?}"
    );
    assert_ne!(
        base_tag, "base-tag",
        "base image tags must be discarded when building the moat image; input: base image tag 'base-tag'; expected: resulting tag other than 'base-tag'; actual: {base_tag:?}"
    );
    assert_ne!(
        base_tag, alternate_tag,
        "changing the base image should change the resulting moat image tag; input: base versus alternate base image; expected: different tags; actual derivation tag: {base_tag:?}; alternate tag: {alternate_tag:?}"
    );
    (base_tag, alternate_tag)
}

fn verify_path_base_image(project: &std::path::Path, base_image_path: &str) {
    let path_tag = evaluation::materialize_and_evaluate_base_path(project, base_image_path);
    assert!(
        !path_tag.is_empty(),
        "path base image moat image tag should be non-empty; input: base image archive path; expected: non-empty tag; actual: {path_tag:?}"
    );
    let path_image_path =
        build_package_image(project, ".#packages.x86_64-linux.image-with-base-path");
    assert!(
        PathBuf::from(&path_image_path).is_file(),
        "path base image moat image should build to a file; input: fixture archive path; expected: existing file; actual: {path_image_path:?}"
    );
}
