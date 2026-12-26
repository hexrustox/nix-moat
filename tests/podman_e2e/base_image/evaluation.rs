//! Fixture Nix API evaluation checks for the optional base image.

use std::fs;
use std::path::Path;
use std::process::Output;

use crate::fixture::{EvaluatedFixture, run_git, run_nix};
use crate::harness::{BoundedTasks, Phase, output_text, sha256_hex};

use super::eval_raw;

pub(super) fn verify_default_image_unchanged(project: &Path) {
    let _phase = Phase::new("verify_default_image_unchanged");
    let moat_image = eval_raw(project, ".#defaultImagePaths.x86_64-linux.moatImage");
    let moat_image_drv = eval_raw(project, ".#defaultImagePaths.x86_64-linux.moatImageDrv");
    let mk_packages_image = eval_raw(project, ".#defaultImagePaths.x86_64-linux.mkPackagesImage");
    let mk_packages_image_drv = eval_raw(
        project,
        ".#defaultImagePaths.x86_64-linux.mkPackagesImageDrv",
    );
    assert_eq!(
        moat_image, mk_packages_image,
        "omitting image should keep mkMoat's image identical to mkPackages' default image; expected: {mk_packages_image:?}; actual mkMoat image: {moat_image:?}"
    );
    assert_eq!(
        moat_image_drv, mk_packages_image_drv,
        "omitting image should keep mkMoat's image derivation identical to mkPackages' default image; expected: {mk_packages_image_drv:?}; actual mkMoat derivation: {moat_image_drv:?}"
    );
    let fixture = EvaluatedFixture::evaluate(project);
    assert!(
        fixture.image_ref.starts_with("nix-moat:"),
        "default fixture moat image should keep the nix-moat image reference; input: omitted image; expected: 'nix-moat:' prefix; actual: {:?}",
        fixture.image_ref
    );
}

pub(super) fn verify_invalid_image_values_fail_evaluation(project: &Path) {
    let _phase = Phase::new("verify_invalid_image_values_fail_evaluation");
    let cases = [
        (
            "registry reference string",
            ".#invalidImages.x86_64-linux.registryReference",
        ),
        ("list", ".#invalidImages.x86_64-linux.list"),
        ("number", ".#invalidImages.x86_64-linux.number"),
        ("attrset", ".#invalidImages.x86_64-linux.attrset"),
    ];
    let mut tasks = BoundedTasks::<Output>::new();
    for &(label, attribute) in &cases {
        tasks.push(move || {
            let _phase = Phase::new(format!("invalid_image_value/{label}"));
            run_nix(project, &["eval", "--raw", attribute])
        });
    }
    for (&(label, _attribute), output) in cases.iter().zip(tasks.run()) {
        assert!(
            !output.status.success(),
            "invalid image value ({label}) should fail evaluation; input: {label}; expected: failing status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        );
        let stderr = output_text(&output.stderr);
        assert!(
            stderr.contains("invalid image")
                && stderr.contains("derivation")
                && stderr.contains("path"),
            "invalid image value ({label}) should fail with a clear error naming image and accepted types; input: {label}; expected stderr containing 'invalid image', 'derivation', and 'path'; actual stderr: {stderr:?}"
        );
    }
}

pub(super) fn verify_invalid_base_archives_fail_build(project: &Path) {
    let _phase = Phase::new("verify_invalid_base_archives_fail_build");
    let cases = [
        (
            "malformed",
            ".#packages.x86_64-linux.invalid-base-malformed",
            "cannot read archive",
        ),
        (
            "missing manifest",
            ".#packages.x86_64-linux.invalid-base-missing-manifest",
            "missing manifest",
        ),
        (
            "missing config",
            ".#packages.x86_64-linux.invalid-base-missing-config",
            "missing image config",
        ),
        (
            "multi-image",
            ".#packages.x86_64-linux.invalid-base-multi-image",
            "expected exactly one image",
        ),
        (
            "missing layer",
            ".#packages.x86_64-linux.invalid-base-missing-layer",
            "missing image layer",
        ),
    ];
    let mut tasks = BoundedTasks::<Output>::new();
    for &(label, attribute, _expected_cause) in &cases {
        tasks.push(move || {
            let _phase = Phase::new(format!("invalid_base_archive/{label}"));
            run_nix(
                project,
                &["build", "--no-link", "--no-write-lock-file", attribute],
            )
        });
    }
    for (&(label, _attribute, expected_cause), output) in cases.iter().zip(tasks.run()) {
        assert!(
            !output.status.success(),
            "{label} base archive should fail building the moat image; input: {label}; expected: failing status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        );
        let stderr = output_text(&output.stderr);
        assert!(
            stderr.contains("invalid base image archive") && stderr.contains(expected_cause),
            "{label} base archive build failure should identify the invalid base archive and cause; input: {label}; expected stderr containing 'invalid base image archive' and {expected_cause:?}; actual stderr: {stderr:?}"
        );
    }
}

pub(super) fn verify_moat_image_build_is_deterministic(
    workspace: &crate::harness::TestWorkspace,
    image_path: &str,
    attribute: &str,
) {
    let _phase = Phase::new("verify_moat_image_build_is_deterministic");
    let first_bytes = fs::read(image_path).unwrap_or_else(|error| {
        panic!("failed to read built moat image archive {image_path:?}: {error}")
    });
    let first_hash = sha256_hex(&first_bytes);
    assert!(
        !first_bytes.is_empty(),
        "built base-backed moat image archive should not be empty; input: {image_path:?}; expected: non-empty archive; actual bytes: {}",
        first_bytes.len()
    );

    let output = run_nix(
        &workspace.project,
        &[
            "build",
            "--rebuild",
            "--no-link",
            "--no-write-lock-file",
            attribute,
        ],
    );
    assert!(
        output.status.success(),
        "rebuilding the base-backed moat image should succeed reproducibly; input: {attribute}; expected: exit status 0; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );

    let second_bytes = fs::read(image_path).unwrap_or_else(|error| {
        panic!("failed to read rebuilt moat image archive {image_path:?}: {error}")
    });
    let second_hash = sha256_hex(&second_bytes);
    assert!(
        first_bytes == second_bytes,
        "rebuilding the base-backed moat image should produce identical deterministic bytes; input: {attribute}; expected hash: {first_hash}, length: {}; actual hash: {second_hash}, length: {}",
        first_bytes.len(),
        second_bytes.len()
    );
}

pub(super) fn materialize_and_evaluate_base_path(project: &Path) -> String {
    let _phase = Phase::new("materialize_base_image_path");
    let base_image_path =
        crate::layers::build_package_image(project, ".#packages.x86_64-linux.base-image");
    let archive_path = project.join("base-image.tar");
    fs::copy(&base_image_path, &archive_path).unwrap_or_else(|error| {
        panic!(
            "failed to copy built base image archive from {base_image_path:?} to {archive_path:?}: {error}"
        )
    });
    run_git(
        project,
        &["add", "base-image.tar"],
        "base image archive should be added to the fixture repository",
    );
    run_git(
        project,
        &["commit", "-q", "-m", "add base image archive"],
        "base image archive should be committed to the fixture repository",
    );
    eval_raw(project, ".#baseImageTags.x86_64-linux.withPath")
}
