//! Rootless Podman and Nix API checks for the optional base image used to
//! build the moat image.

use std::fmt::Write as _;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use nix_moat::hex_encode;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::fixture::{EvaluatedFixture, materialize_fixture};
use crate::harness::{
    FIXTURE_MOAT_OUTPUT, FIXTURE_MOAT_TOOL, Phase, SERVER_READY_TIMEOUT, StoreLayersLock,
    TestWorkspace, assert_has_line, check_prerequisites, output_text, path_text, run_ok,
    shell_quote, unique_name,
};
use crate::layers::podman_image_exists;
use crate::lifecycle::{
    LifecycleWork, MoatDevshellCacheSnapshot, assert_lifecycle_work,
    assert_moat_devshell_cache_restored, snapshot_moat_devshell_cache,
};

const BASE_IMAGE_MARKER: &str = "nix-moat-e2e-base-file";
const ALTERNATE_BASE_IMAGE_MARKER: &str = "nix-moat-e2e-alternate-base-file";
const BASE_STORE_SENTINEL: &str = "/nix/store/00000000000000000000000000000000-moat-base-sentinel";
const MOAT_SSL_CERT_FILE: &str = "/etc/ssl/certs/ca-certificates.crt";
const DEFAULT_IMAGE_ENV: [&str; 3] = [
    "HOME=/root",
    "PATH=/bin",
    "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt",
];
const BASE_SANITIZED_ENV: [&str; 3] = [
    "BASE_ONLY=base-env",
    "HOME=/base-home",
    "PATH=/base-path:/bin",
];
const BASE_IMAGE_ENV: [&str; 4] = [
    "BASE_ONLY=base-env",
    "HOME=/base-home",
    "PATH=/base-path:/bin",
    "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt",
];

pub(crate) fn run() {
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

    verify_default_image_unchanged(&workspace.project);
    verify_default_image_environment(&workspace);
    verify_invalid_image_values_fail_evaluation(&workspace.project);

    let base_tag = eval_raw(
        &workspace.project,
        ".#baseImageTags.x86_64-linux.withDerivation",
    );
    let alternate_tag = eval_raw(
        &workspace.project,
        ".#baseImageTags.x86_64-linux.withAlternateDerivation",
    );
    assert!(
        !base_tag.is_empty(),
        "base image moat image tag should be non-empty"
    );
    assert_ne!(
        base_tag, "base-tag",
        "base image tags must be discarded when building the moat image"
    );
    assert_ne!(
        base_tag, alternate_tag,
        "changing the base image should change the resulting moat image tag; derivation tag: {base_tag:?}; alternate tag: {alternate_tag:?}"
    );

    verify_invalid_base_archives_fail_build(&workspace.project);
    verify_sanitization_is_deterministic(&workspace);

    let base_image_ref = format!("nix-moat:{base_tag}");
    let image_path = build_package_image(
        &workspace.project,
        ".#packages.x86_64-linux.image-with-base",
    );
    let loaded_ref = ensure_image_loaded(&workspace, &base_image_ref, &image_path);
    verify_image_config_and_tags(&workspace, &loaded_ref, &base_tag);
    verify_image_filesystem_and_store(&workspace, &loaded_ref);
    verify_container_environment(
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
    verify_base_image_env_variants(&workspace);
    verify_host_base_shell(&workspace, &base_image_ref, &base_tag);

    let alternate_image_ref = format!("nix-moat:{alternate_tag}");
    let alternate_image_path = build_package_image(
        &workspace.project,
        ".#packages.x86_64-linux.image-with-alternate-base",
    );
    let loaded_alternate_ref =
        ensure_image_loaded(&workspace, &alternate_image_ref, &alternate_image_path);
    assert!(
        loaded_alternate_ref.ends_with(&alternate_image_ref),
        "alternate-base moat image should load under the nix-moat name and deterministic tag {alternate_image_ref:?}; actual reference: {loaded_alternate_ref:?}"
    );
    verify_base_image_manual_teardown_lifecycle(
        &workspace,
        &base_image_ref,
        &alternate_image_ref,
        &nix_volume,
    );

    let path_tag = materialize_and_evaluate_base_path(&workspace.project);
    assert!(
        !path_tag.is_empty(),
        "path base image moat image tag should be non-empty"
    );
    let path_image_path = build_package_image(
        &workspace.project,
        ".#packages.x86_64-linux.image-with-base-path",
    );
    assert!(
        PathBuf::from(&path_image_path).is_file(),
        "path base image moat image should build to a file; actual: {path_image_path:?}"
    );
}

fn verify_default_image_unchanged(project: &Path) {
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
        "omitting image should keep mkMoat's image identical to mkPackages' default image"
    );
    assert_eq!(
        moat_image_drv, mk_packages_image_drv,
        "omitting image should keep mkMoat's image derivation identical to mkPackages' default image"
    );
    let fixture = EvaluatedFixture::evaluate(project);
    assert!(
        fixture.image_ref.starts_with("nix-moat:"),
        "default fixture moat image should keep the nix-moat image reference; actual: {:?}",
        fixture.image_ref
    );
}

fn verify_default_image_environment(workspace: &TestWorkspace) {
    let _phase = Phase::new("verify_default_image_environment");
    let image_path = build_package_image(&workspace.project, ".#packages.x86_64-linux.image");
    let image_tag = eval_raw(&workspace.project, ".#packages.x86_64-linux.image.imageTag");
    let image_ref = format!("nix-moat:{image_tag}");
    let loaded_ref = ensure_image_loaded(workspace, &image_ref, &image_path);
    verify_image_env_config(
        workspace,
        &loaded_ref,
        &DEFAULT_IMAGE_ENV,
        "default moat image should keep the existing HOME, PATH, and SSL_CERT_FILE environment",
    );
    verify_container_environment(
        workspace,
        &loaded_ref,
        "default",
        &[
            ("HOME", "/root"),
            ("PATH", "/bin"),
            ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
        ],
    );
}

fn verify_base_image_env_variants(workspace: &TestWorkspace) {
    let _phase = Phase::new("verify_base_image_env_variants");
    for (label, tag_attr, package_attr, expected) in [
        (
            "alternate-missing-env",
            ".#baseImageTags.x86_64-linux.withAlternateDerivation",
            ".#packages.x86_64-linux.image-with-alternate-base",
            &[
                ("HOME", "/root"),
                ("PATH", "/bin"),
                ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
            ][..],
        ),
        (
            "missing-env-keys",
            ".#baseImageTags.x86_64-linux.withMissingEnvKeys",
            ".#packages.x86_64-linux.image-with-base-missing-env-keys",
            &[
                ("BASE_ONLY", "missing-env-keys"),
                ("HOME", "/root"),
                ("PATH", "/bin"),
                ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
            ][..],
        ),
        (
            "empty-env",
            ".#baseImageTags.x86_64-linux.withEmptyEnv",
            ".#packages.x86_64-linux.image-with-base-empty-env",
            &[
                ("HOME", "/root"),
                ("PATH", "/bin"),
                ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
            ][..],
        ),
        (
            "empty-env-values",
            ".#baseImageTags.x86_64-linux.withEmptyEnvValues",
            ".#packages.x86_64-linux.image-with-base-empty-env-values",
            &[
                ("BASE_ONLY", "empty-env-values"),
                ("HOME", "/root"),
                ("PATH", "/bin"),
                ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
            ][..],
        ),
        (
            "literal-path",
            ".#baseImageTags.x86_64-linux.withLiteralPath",
            ".#packages.x86_64-linux.image-with-base-literal-path",
            &[
                ("BASE_ONLY", "literal-path"),
                ("HOME", "/literal-home"),
                ("PATH", "/bin::/bin"),
                ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
            ][..],
        ),
    ] {
        let tag = eval_raw(&workspace.project, tag_attr);
        let image_path = build_package_image(&workspace.project, package_attr);
        let image_ref = format!("nix-moat:{tag}");
        let loaded_ref = ensure_image_loaded(workspace, &image_ref, &image_path);
        verify_container_environment(workspace, &loaded_ref, label, expected);
    }
}

fn verify_container_environment(
    workspace: &TestWorkspace,
    image_ref: &str,
    label: &str,
    expected: &[(&str, &str)],
) {
    let _phase = Phase::new(format!("verify_container_environment/{label}"));
    let container = unique_name("nix-moat-e2e-env-inspect");
    workspace.track_temp_container(&container);
    let mut script = String::from("set -eu\n");
    for (name, value) in expected {
        let value_quoted = shell_quote(value);
        let name_quoted = shell_quote(name);
        write!(
            script,
            "actual=\"${{{name}-}}\"\nif ! test \"$actual\" = {value_quoted}; then printf '%s: expected [%s], got [%s]\\n' {name_quoted} {value_quoted} \"$actual\" >&2; exit 1; fi\n",
        )
        .expect("writing container environment assertion script to String should succeed");
    }
    workspace.podman_ok(
        &[
            "run",
            "--rm",
            "--name",
            &container,
            image_ref,
            "/bin/sh",
            "-c",
            &script,
        ],
        &format!(
            "{label} moat image container should expose the expected environment inside the container; expected: {expected:?}"
        ),
    );
}

fn verify_image_env_config(
    workspace: &TestWorkspace,
    image_ref: &str,
    expected: &[&str],
    context: &str,
) {
    let _phase = Phase::new(format!("verify_image_env_config/{image_ref}"));
    let output = workspace.podman_ok(
        &[
            "image",
            "inspect",
            "--format",
            "{{json .Config.Env}}",
            image_ref,
        ],
        "image environment should be inspectable",
    );
    let env: Vec<String> =
        serde_json::from_str(output_text(&output.stdout).trim()).unwrap_or_else(|error| {
            panic!(
                "image Env should be valid JSON: {error}; actual stdout: {:?}",
                output_text(&output.stdout)
            )
        });
    let actual: Vec<&str> = env.iter().map(String::as_str).collect();
    assert_eq!(actual, expected, "{context}; actual Env: {actual:?}");
}

fn verify_invalid_image_values_fail_evaluation(project: &Path) {
    let _phase = Phase::new("verify_invalid_image_values_fail_evaluation");
    for (label, attribute) in [
        (
            "registry reference string",
            ".#invalidImages.x86_64-linux.registryReference",
        ),
        ("list", ".#invalidImages.x86_64-linux.list"),
        ("number", ".#invalidImages.x86_64-linux.number"),
        ("attrset", ".#invalidImages.x86_64-linux.attrset"),
    ] {
        let output = run_nix(project, &["eval", "--raw", attribute]);
        assert!(
            !output.status.success(),
            "invalid image value ({label}) should fail evaluation; actual status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        );
        let stderr = output_text(&output.stderr);
        assert!(
            stderr.contains("invalid image")
                && stderr.contains("derivation")
                && stderr.contains("path"),
            "invalid image value ({label}) should fail with a clear error naming image and accepted types; actual stderr: {stderr:?}"
        );
    }
}

fn verify_invalid_base_archives_fail_build(project: &Path) {
    let _phase = Phase::new("verify_invalid_base_archives_fail_build");
    for (label, attribute, expected_cause) in [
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
    ] {
        let output = run_nix(
            project,
            &["build", "--no-link", "--no-write-lock-file", attribute],
        );
        assert!(
            !output.status.success(),
            "{label} base archive should fail building the moat image; actual status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        );
        let stderr = output_text(&output.stderr);
        assert!(
            stderr.contains("invalid base image archive") && stderr.contains(expected_cause),
            "{label} base archive build failure should identify the invalid base archive and cause {expected_cause:?}; actual stderr: {stderr:?}"
        );
    }
}

fn verify_sanitization_is_deterministic(workspace: &TestWorkspace) {
    let _phase = Phase::new("verify_sanitization_is_deterministic");
    let project = &workspace.project;
    let first = build_package_image(project, ".#packages.x86_64-linux.sanitized-base-image");
    let second = build_package_image(
        project,
        ".#packages.x86_64-linux.sanitized-tagged-base-image",
    );
    let first_bytes = fs::read(&first)
        .unwrap_or_else(|error| panic!("failed to read sanitized base archive {first:?}: {error}"));
    let second_bytes = fs::read(&second).unwrap_or_else(|error| {
        panic!("failed to read sanitized base archive {second:?}: {error}")
    });
    assert!(
        !first_bytes.is_empty(),
        "sanitized base archive should not be empty"
    );
    assert_eq!(
        first_bytes, second_bytes,
        "sanitizing base archives that differ only by discarded tags should produce identical deterministic archives"
    );
    verify_sanitized_archive_config(workspace, &first);
    let output = run_nix(
        project,
        &[
            "build",
            "--rebuild",
            "--no-link",
            "--no-write-lock-file",
            ".#packages.x86_64-linux.sanitized-base-image",
        ],
    );
    assert!(
        output.status.success(),
        "rebuilding the sanitized base archive should reproduce identical bytes; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );
}

fn verify_sanitized_archive_config(workspace: &TestWorkspace, archive_path: &str) {
    let _phase = Phase::new("verify_sanitized_archive_config");
    let extract_dir = workspace.root.join("sanitized-base");
    if extract_dir.exists() {
        fs::remove_dir_all(&extract_dir).unwrap_or_else(|error| {
            panic!("failed to clear sanitized archive directory {extract_dir:?}: {error}")
        });
    }
    fs::create_dir_all(&extract_dir).unwrap_or_else(|error| {
        panic!("failed to create sanitized archive directory {extract_dir:?}: {error}")
    });
    let mut command = Command::new("tar");
    command.args(["-xf", archive_path, "-C", path_text(&extract_dir)]);
    let _ = run_ok(
        &mut command,
        "sanitized base archive should be extractable for config inspection",
    );

    let manifest_data = fs::read(extract_dir.join("manifest.json")).unwrap_or_else(|error| {
        panic!("sanitized base archive should contain manifest.json: {error}")
    });
    let manifest: Value = serde_json::from_slice(&manifest_data)
        .unwrap_or_else(|error| panic!("sanitized manifest should be valid JSON: {error}"));
    let images = manifest.as_array().unwrap_or_else(|| {
        panic!("sanitized manifest should be a JSON array; actual: {manifest:?}")
    });
    assert_eq!(
        images.len(),
        1,
        "sanitized manifest should contain exactly one image; actual: {manifest:?}"
    );
    let image = images[0].as_object().unwrap_or_else(|| {
        panic!("sanitized manifest entry should be a JSON object; actual: {manifest:?}")
    });
    assert_eq!(
        image.get("RepoTags"),
        Some(&serde_json::json!([])),
        "sanitized manifest should discard base image tags; actual manifest: {manifest:?}"
    );
    let config_name = image
        .get("Config")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            panic!("sanitized manifest should reference a config file; actual: {manifest:?}")
        });
    let config_path = extract_dir.join(config_name);
    assert!(
        config_path.is_file(),
        "sanitized manifest config reference {config_name:?} should exist in the archive"
    );
    let actual_json_names = root_json_names(&extract_dir);
    let mut expected_json_names = vec!["manifest.json".to_owned(), config_name.to_owned()];
    expected_json_names.sort();
    assert_eq!(
        actual_json_names, expected_json_names,
        "sanitized archive should contain only the manifest and the config referenced by it"
    );
    let config_data = fs::read(&config_path)
        .unwrap_or_else(|error| panic!("failed to read sanitized config {config_path:?}: {error}"));
    let config: Value = serde_json::from_slice(&config_data)
        .unwrap_or_else(|error| panic!("sanitized config should be valid JSON: {error}"));
    let config_section = config
        .get("config")
        .and_then(Value::as_object)
        .unwrap_or_else(|| {
            panic!("sanitized config should contain a config object; actual: {config:?}")
        });
    assert_eq!(
        config_section.len(),
        1,
        "sanitized config should discard all base config fields except Env; actual: {config_section:?}"
    );
    let env: Vec<&str> = config_section
        .get("Env")
        .and_then(Value::as_array)
        .unwrap_or_else(|| {
            panic!("sanitized config should contain config.Env; actual config: {config:?}")
        })
        .iter()
        .map(|value| {
            value
                .as_str()
                .unwrap_or_else(|| panic!("sanitized Env entries should be strings: {value:?}"))
        })
        .collect();
    assert_eq!(
        env, BASE_SANITIZED_ENV,
        "sanitized base config should apply the base Env rules; actual Env: {env:?}"
    );
}

fn root_json_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .unwrap_or_else(|error| {
            panic!("failed to read sanitized archive directory {directory:?}: {error}")
        })
        .map(|entry| {
            entry
                .unwrap_or_else(|error| panic!("failed to read sanitized archive entry: {error}"))
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| {
            Path::new(name)
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
        })
        .collect();
    names.sort();
    names
}

fn materialize_and_evaluate_base_path(project: &Path) -> String {
    let _phase = Phase::new("materialize_base_image_path");
    let base_image_path = build_package_image(project, ".#packages.x86_64-linux.base-image");
    let archive_path = project.join("base-image.tar");
    fs::copy(&base_image_path, &archive_path).unwrap_or_else(|error| {
        panic!(
            "failed to copy built base image archive from {base_image_path:?} to {archive_path:?}: {error}"
        )
    });
    run_git(project, &["add", "base-image.tar"]);
    run_git(project, &["commit", "-q", "-m", "add base image archive"]);
    eval_raw(project, ".#baseImageTags.x86_64-linux.withPath")
}

fn build_package_image(project: &Path, attribute: &str) -> String {
    let _phase = Phase::new(format!("build_package/{attribute}"));
    let mut command = Command::new("nix");
    command.current_dir(project).args([
        "build",
        "--no-link",
        "--print-out-paths",
        "--no-write-lock-file",
        attribute,
    ]);
    let output = run_ok(
        &mut command,
        &format!(
            "package '{attribute}' should build; a cold build requires network access or configured substituters"
        ),
    );
    let path = output_text(&output.stdout).trim().to_owned();
    assert!(
        !path.is_empty() && PathBuf::from(&path).is_file(),
        "built package '{attribute}' should be a file; actual: {path:?}"
    );
    path
}

fn ensure_image_loaded(workspace: &TestWorkspace, canonical_ref: &str, image_path: &str) -> String {
    let _phase = Phase::new("load_image");
    workspace.track_image_for_cleanup(canonical_ref);
    workspace.podman_ok(
        &["load", "-i", image_path],
        "pinned fixture moat image should load into Podman",
    );
    if podman_image_exists(workspace, canonical_ref) {
        canonical_ref.to_owned()
    } else {
        let local_ref = format!("localhost/{canonical_ref}");
        assert!(
            podman_image_exists(workspace, &local_ref),
            "pinned fixture moat image {canonical_ref:?} should be loaded in Podman after `podman load -i {image_path}`"
        );
        local_ref
    }
}

fn verify_image_config_and_tags(workspace: &TestWorkspace, image_ref: &str, image_tag: &str) {
    let _phase = Phase::new("verify_image_config");
    let config_output = workspace.podman_ok(
        &[
            "image",
            "inspect",
            "--format",
            "{{json .Config}}",
            image_ref,
        ],
        "resulting moat image config should be inspectable",
    );
    let config: Value = serde_json::from_str(output_text(&config_output.stdout).trim())
        .unwrap_or_else(|error| {
            panic!(
                "resulting moat image config should be valid JSON: {error}; actual stdout: {:?}",
                output_text(&config_output.stdout)
            )
        });
    let config = config.as_object().unwrap_or_else(|| {
        panic!("resulting moat image config should be a JSON object; actual: {config:?}")
    });
    assert_eq!(
        config.get("Cmd"),
        Some(&serde_json::json!(["/bin/moat-launcher"])),
        "resulting moat image should ignore base Cmd and run the managed launcher; actual config: {config:?}"
    );
    assert!(
        matches!(config.get("Entrypoint"), None | Some(Value::Null)),
        "resulting moat image should ignore base Entrypoint; actual config: {config:?}"
    );
    assert_eq!(
        config.get("WorkingDir").and_then(Value::as_str),
        Some("/"),
        "resulting moat image should ignore base WorkingDir; actual config: {config:?}"
    );
    assert!(
        matches!(config.get("User"), None | Some(Value::Null))
            || config.get("User").and_then(Value::as_str) == Some(""),
        "resulting moat image should ignore base User; actual config: {config:?}"
    );
    let env: Vec<&str> = config
        .get("Env")
        .and_then(Value::as_array)
        .unwrap_or_else(|| {
            panic!("resulting moat image config should have Env; actual: {config:?}")
        })
        .iter()
        .map(|value| {
            value
                .as_str()
                .unwrap_or_else(|| panic!("image Env entries should be strings; actual: {value:?}"))
        })
        .collect();
    assert_eq!(
        env, BASE_IMAGE_ENV,
        "resulting base-backed moat image should inherit sanitized base Env with nix-moat's managed SSL_CERT_FILE; actual Env: {env:?}"
    );
    assert!(
        config
            .get("Labels")
            .and_then(Value::as_object)
            .is_none_or(|labels| !labels.contains_key("org.example.base-image")),
        "resulting moat image should ignore base image labels; actual config: {config:?}"
    );

    let tags_output = workspace.podman_ok(
        &[
            "image",
            "inspect",
            "--format",
            "{{json .RepoTags}}",
            image_ref,
        ],
        "resulting moat image tags should be inspectable",
    );
    let tags: Vec<String> = serde_json::from_str(output_text(&tags_output.stdout).trim())
        .unwrap_or_else(|error| {
            panic!(
                "resulting moat image tags should be valid JSON: {error}; actual stdout: {:?}",
                output_text(&tags_output.stdout)
            )
        });
    assert!(
        !tags.is_empty(),
        "resulting moat image should have a loaded tag; actual tags: {tags:?}"
    );
    let expected_tag = format!("nix-moat:{image_tag}");
    for tag in &tags {
        let stripped = tag.strip_prefix("localhost/").unwrap_or(tag);
        assert_eq!(
            stripped, expected_tag,
            "resulting moat image should keep only the nix-moat name and deterministic tag; actual tags: {tags:?}"
        );
        assert!(
            !tag.contains("base-tag") && !tag.contains("nix-moat-e2e-base"),
            "base image tags must be discarded from the resulting moat image; actual tags: {tags:?}"
        );
    }
}

fn verify_image_filesystem_and_store(workspace: &TestWorkspace, image_ref: &str) {
    let _phase = Phase::new("verify_image_filesystem_and_store");
    let container = unique_name("nix-moat-e2e-base-image-inspect");
    workspace.track_temp_container(&container);
    let script = format!(
        r#"set -eu
test "$(cat /opt/moat-e2e-base/non-managed.txt)" = "{BASE_IMAGE_MARKER}"
if test "$(wc -c < /bin/moat-launcher)" -lt 100; then echo 'base launcher was not shadowed' >&2; exit 1; fi
if test "$(wc -c < /bin/moat-server)" -lt 100; then echo 'base server was not shadowed' >&2; exit 1; fi
case "$(cat /etc/nix/nix.conf)" in
  *"experimental-features = nix-command flakes"*) ;;
  *) echo 'managed nix.conf is missing' >&2; exit 1 ;;
esac
case "$(cat /etc/nix/nix.conf)" in
  *base-nix-conf*) echo 'base nix.conf was not shadowed' >&2; exit 1 ;;
esac
test -f {BASE_STORE_SENTINEL}/marker
nix-store --dump-db >/tmp/nix-db-dump
while IFS= read -r line || test -n "$line"; do
  case "$line" in
    *moat-base-sentinel*) echo 'base store path was merged into the managed validity database' >&2; exit 1 ;;
  esac
done < /tmp/nix-db-dump
if nix-store --check-validity {BASE_STORE_SENTINEL} >/dev/null 2>&1; then echo 'base store path is registered in the managed validity database' >&2; exit 1; fi
"#
    );
    workspace.podman_ok(
        &[
            "run",
            "--rm",
            "--name",
            &container,
            image_ref,
            "/bin/sh",
            "-c",
            &script,
        ],
        "raw resulting moat image container should expose base files and managed shadowing without merging base Nix store state",
    );
}

fn verify_host_base_shell(workspace: &TestWorkspace, base_image_ref: &str, base_tag: &str) {
    let _phase = Phase::new("verify_host_base_shell");
    let container = container_name(&workspace.project);
    workspace.track_temp_container(&container);
    let entry_output = run_host_shell(
        workspace,
        &workspace.project,
        "host-base",
        "printf 'host-base-entry\\n'",
        "fixture host-base devshell entry should succeed",
    );
    assert!(
        output_text(&entry_output.stdout)
            .lines()
            .any(|line| line == "host-base-entry"),
        "fixture host-base devshell entry should run its command; actual stdout: {:?}",
        output_text(&entry_output.stdout)
    );
    assert!(
        workspace.container_exists(&container),
        "host-base devshell entry should create moat container '{container}'"
    );
    let running = workspace.inspect_container(&container, "{{.State.Running}}");
    assert_eq!(
        running, "true",
        "host-base devshell entry should start moat container '{container}'"
    );
    let image_name = workspace.inspect_container(&container, "{{.ImageName}}");
    assert!(
        image_name.ends_with(base_image_ref),
        "host-base container should use the base-image moat image with nix-moat name and deterministic tag {base_image_ref:?}; actual image name: {image_name:?}"
    );
    assert!(
        !image_name.contains("base-tag") && !image_name.contains("nix-moat-e2e-base"),
        "host-base container image should discard base image tags; actual image name: {image_name:?}"
    );
    assert_eq!(
        base_image_ref,
        format!("nix-moat:{base_tag}"),
        "fixture base image reference should use the nix-moat name and deterministic tag"
    );

    let socket = workspace.project.join(".nix-moat/server.sock");
    wait_for_server_ready(workspace, &container, &socket);
    let base_file = workspace.exec_container(
        &container,
        &["cat", "/opt/moat-e2e-base/non-managed.txt"],
        "moat container from a base image should expose non-managed base files",
    );
    assert_eq!(
        output_text(&base_file.stdout).trim(),
        BASE_IMAGE_MARKER,
        "moat container from a base image should expose non-managed base file contents"
    );

    let capture_dir = workspace.root.join("base-capture");
    fs::create_dir_all(&capture_dir).expect("base capture directory should be creatable");
    let stdout_path = capture_dir.join("moat.stdout");
    let stderr_path = capture_dir.join("moat.stderr");
    let status_path = capture_dir.join("moat.status");
    let script = format!(
        "moat {tool} >{stdout} 2>{stderr}\nstatus=$?\nprintf '%s' \"$status\" >{status}\n",
        tool = shell_quote(FIXTURE_MOAT_TOOL),
        stdout = shell_quote(path_text(&stdout_path)),
        stderr = shell_quote(path_text(&stderr_path)),
        status = shell_quote(path_text(&status_path)),
    );
    let _ = run_host_shell(
        workspace,
        &workspace.project,
        "host-base",
        &script,
        "moat client invocation in host-base devshell should run",
    );
    let status_text = fs::read_to_string(&status_path)
        .unwrap_or_else(|error| panic!("failed to read moat status {status_path:?}: {error}"));
    assert_eq!(
        status_text.trim(),
        "0",
        "moat client should forward a command to the image-owned moat server above the base image; stdout: {:?}; stderr: {:?}",
        fs::read_to_string(&stdout_path).ok(),
        fs::read_to_string(&stderr_path).ok()
    );
    wait_for_forwarded_command(workspace, &container);
}

fn verify_base_image_manual_teardown_lifecycle(
    workspace: &TestWorkspace,
    base_image_ref: &str,
    alternate_image_ref: &str,
    nix_volume: &str,
) {
    let _phase = Phase::new("verify_base_image_manual_teardown_lifecycle");
    let container = container_name(&workspace.project);
    workspace.track_temp_container(&container);
    assert!(
        workspace.container_exists(&container),
        "existing base-image moat container '{container}' should exist before changing the base image"
    );
    let old_container_id = workspace.inspect_container(&container, "{{.Id}}");
    let old_image_name = workspace.inspect_container(&container, "{{.ImageName}}");
    assert!(
        old_image_name.ends_with(base_image_ref),
        "existing moat container should run the base-image moat image {base_image_ref:?}; actual image name: {old_image_name:?}"
    );
    let socket = workspace.project.join(".nix-moat/server.sock");
    let preserved_cache =
        snapshot_moat_devshell_cache(&workspace.project, "before base image change");

    verify_updated_image_reuses_running_container(
        workspace,
        &container,
        &old_container_id,
        &old_image_name,
        &preserved_cache,
    );
    verify_updated_image_restarts_stopped_container(
        workspace,
        &container,
        &socket,
        &old_container_id,
        &old_image_name,
        &preserved_cache,
    );
    verify_manual_teardown_preserves_base_image_cache(
        workspace,
        &container,
        nix_volume,
        &preserved_cache,
    );
    verify_recreated_container_uses_updated_image(
        workspace,
        &container,
        &socket,
        &old_container_id,
        &old_image_name,
        alternate_image_ref,
        &preserved_cache,
    );
}

fn verify_updated_image_reuses_running_container(
    workspace: &TestWorkspace,
    container: &str,
    old_container_id: &str,
    old_image_name: &str,
    preserved_cache: &MoatDevshellCacheSnapshot,
) {
    let _phase = Phase::new("verify_updated_image_reuses_running_container");
    let _ = run_host_shell_entry(
        workspace,
        "host-base-alternate",
        "updated-base-running",
        "entering the host devshell with an updated moat image while the existing moat container is running should succeed",
    );
    assert_lifecycle_work(
        workspace,
        "entering host devshell with an updated moat image while the existing moat container is running",
        LifecycleWork::NONE,
    );
    assert_eq!(
        workspace.inspect_container(container, "{{.Id}}"),
        old_container_id,
        "entering host devshell with an updated moat image must reuse the existing moat container instead of recreating it"
    );
    assert_eq!(
        workspace.inspect_container(container, "{{.State.Running}}"),
        "true",
        "reused moat container '{container}' must remain running after entering host devshell with an updated moat image"
    );
    assert_eq!(
        workspace.inspect_container(container, "{{.ImageName}}"),
        old_image_name,
        "existing moat container must keep running the old moat image until manual teardown"
    );
    assert_moat_devshell_cache_restored(
        &workspace.project,
        preserved_cache,
        "entering host devshell with an updated moat image must preserve the existing moat devshell cache",
    );
}

fn verify_updated_image_restarts_stopped_container(
    workspace: &TestWorkspace,
    container: &str,
    socket: &Path,
    old_container_id: &str,
    old_image_name: &str,
    preserved_cache: &MoatDevshellCacheSnapshot,
) {
    let _phase = Phase::new("verify_updated_image_restarts_stopped_container");
    workspace.podman_ok(
        &["stop", "--time", "2", container],
        "stopping the existing base-image moat container should succeed",
    );
    let _ = run_host_shell_entry(
        workspace,
        "host-base-alternate",
        "updated-base-restart",
        "entering the host devshell with an updated moat image and stopped moat container should succeed",
    );
    assert_lifecycle_work(
        workspace,
        "restarting the existing moat container after entering host devshell with an updated moat image",
        LifecycleWork::START_EXISTING,
    );
    assert_eq!(
        workspace.inspect_container(container, "{{.Id}}"),
        old_container_id,
        "entering host devshell with an updated moat image must restart the existing stopped moat container instead of recreating it"
    );
    assert_eq!(
        workspace.inspect_container(container, "{{.State.Running}}"),
        "true",
        "restarted moat container '{container}' must be running"
    );
    assert_eq!(
        workspace.inspect_container(container, "{{.ImageName}}"),
        old_image_name,
        "restarted moat container must keep running the old moat image until manual teardown"
    );
    wait_for_server_ready(workspace, container, socket);
    assert_moat_devshell_cache_restored(
        &workspace.project,
        preserved_cache,
        "restarting the existing moat container after entering host devshell with an updated moat image must preserve the existing moat devshell cache",
    );
}

fn verify_manual_teardown_preserves_base_image_cache(
    workspace: &TestWorkspace,
    container: &str,
    nix_volume: &str,
    preserved_cache: &MoatDevshellCacheSnapshot,
) {
    let _phase = Phase::new("verify_manual_teardown_preserves_base_image_cache");
    workspace.podman_ok(
        &["rm", "--force", container],
        "manual teardown should remove the base-image moat container",
    );
    assert!(
        !workspace.container_exists(container),
        "manual teardown must remove the moat container; expected missing: '{container}'"
    );
    assert_eq!(
        snapshot_moat_devshell_cache(&workspace.project, "after manual teardown"),
        *preserved_cache,
        "manual teardown must remove only the moat container and preserve the moat devshell cache"
    );
    assert!(
        workspace.volume_exists(nix_volume),
        "manual teardown must remove only the moat container and keep the persistent Nix volume '{nix_volume}'"
    );
}

fn verify_recreated_container_uses_updated_image(
    workspace: &TestWorkspace,
    container: &str,
    socket: &Path,
    old_container_id: &str,
    old_image_name: &str,
    alternate_image_ref: &str,
    preserved_cache: &MoatDevshellCacheSnapshot,
) {
    let _phase = Phase::new("verify_recreated_container_uses_updated_image");
    let _ = run_host_shell_entry(
        workspace,
        "host-base-alternate",
        "updated-base-teardown",
        "entering the host devshell with an updated moat image after manual teardown should succeed",
    );
    assert_lifecycle_work(
        workspace,
        "entering host devshell with an updated moat image after manual teardown",
        LifecycleWork::CREATE_FROM_IMAGE,
    );
    assert!(
        workspace.container_exists(container),
        "entering host devshell after manual teardown must create a new moat container '{container}'"
    );
    let new_container_id = workspace.inspect_container(container, "{{.Id}}");
    assert_ne!(
        new_container_id, old_container_id,
        "manual teardown and host devshell entry must create a moat container with a different container ID; old container id: {old_container_id}; new container id: {new_container_id}"
    );
    assert_eq!(
        workspace.inspect_container(container, "{{.State.Running}}"),
        "true",
        "fresh moat container '{container}' must be running after manual teardown and host devshell entry"
    );
    let new_image_name = workspace.inspect_container(container, "{{.ImageName}}");
    assert!(
        new_image_name.ends_with(alternate_image_ref),
        "after manual teardown the host devshell must create a container from the updated moat image with nix-moat name and deterministic tag {alternate_image_ref:?}; actual image name: {new_image_name:?}"
    );
    assert_ne!(
        new_image_name, old_image_name,
        "after manual teardown the new moat container must use the updated moat image instead of the old image"
    );
    assert!(
        !new_image_name.contains("nix-moat-e2e-base")
            && !new_image_name.contains("base-tag")
            && !new_image_name.contains("alternate-base-tag"),
        "the updated moat container must discard base image tags; actual image name: {new_image_name:?}"
    );
    wait_for_server_ready(workspace, container, socket);
    assert_moat_devshell_cache_restored(
        &workspace.project,
        preserved_cache,
        "the next host devshell entry after manual teardown must create a container from the updated moat image while preserving the valid moat devshell cache",
    );
    let base_file = workspace.exec_container(
        container,
        &["cat", "/opt/moat-e2e-base/non-managed.txt"],
        "the new moat container from the updated moat image should expose the updated base image content",
    );
    assert_eq!(
        output_text(&base_file.stdout).trim(),
        ALTERNATE_BASE_IMAGE_MARKER,
        "the new moat container from the updated moat image should expose the updated non-managed base file"
    );
    verify_updated_container_forwarding(workspace, container);
}

fn run_host_shell_entry(
    workspace: &TestWorkspace,
    shell: &str,
    marker: &str,
    context: &str,
) -> Output {
    let _phase = Phase::new(format!("host_entry/{shell}/{marker}"));
    workspace.reset_tool_logs();
    let script = format!("printf '{marker}\\n'");
    let output = run_host_shell(workspace, &workspace.project, shell, &script, context);
    assert_has_line(
        &output_text(&output.stdout),
        marker,
        &format!("{context}; fixture host devshell command should run"),
    );
    output
}

fn verify_updated_container_forwarding(workspace: &TestWorkspace, container: &str) {
    let _phase = Phase::new("verify_updated_container_forwarding");
    let capture_dir = workspace.root.join("updated-base-capture");
    fs::create_dir_all(&capture_dir).expect("updated base capture directory should be creatable");
    let stdout_path = capture_dir.join("moat.stdout");
    let stderr_path = capture_dir.join("moat.stderr");
    let status_path = capture_dir.join("moat.status");
    let script = format!(
        "moat {tool} >{stdout} 2>{stderr}\nstatus=$?\nprintf '%s' \"$status\" >{status}\n",
        tool = shell_quote(FIXTURE_MOAT_TOOL),
        stdout = shell_quote(path_text(&stdout_path)),
        stderr = shell_quote(path_text(&stderr_path)),
        status = shell_quote(path_text(&status_path)),
    );
    let _ = run_host_shell(
        workspace,
        &workspace.project,
        "host-base-alternate",
        &script,
        "moat client invocation in host-base-alternate devshell should run",
    );
    let status_text = fs::read_to_string(&status_path)
        .unwrap_or_else(|error| panic!("failed to read moat status {status_path:?}: {error}"));
    assert_eq!(
        status_text.trim(),
        "0",
        "moat client should forward a command to the image-owned moat server in a container recreated from the updated moat image; stdout: {:?}; stderr: {:?}",
        fs::read_to_string(&stdout_path).ok(),
        fs::read_to_string(&stderr_path).ok()
    );
    wait_for_forwarded_command(workspace, container);
}

fn wait_for_server_ready(workspace: &TestWorkspace, container: &str, socket: &Path) {
    let _phase = Phase::new("wait_for_server_ready");
    let deadline = Instant::now() + SERVER_READY_TIMEOUT;
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => {
                drop(stream);
                return;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) => {}
            Err(error) => panic!("failed to probe moat server socket {socket:?}: {error}"),
        }
        let running = workspace.inspect_container(container, "{{.State.Running}}");
        if running != "true" {
            let logs = workspace.container_logs(container);
            panic!(
                "moat container '{container}' stopped before server became ready at '{}'; state running={running}; logs: {logs:?}",
                socket.display()
            );
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for moat server at '{}' in container '{container}'; container logs: {:?}",
            socket.display(),
            workspace.container_logs(container)
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_forwarded_command(workspace: &TestWorkspace, container: &str) {
    let _phase = Phase::new("wait_for_forwarded_command");
    let deadline = Instant::now() + Duration::from_secs(30);
    let command_line = format!("command: {FIXTURE_MOAT_TOOL}");
    loop {
        let logs = workspace.container_logs(container);
        let commands = logs.lines().filter(|line| *line == command_line).count();
        let outputs = logs
            .lines()
            .filter(|line| *line == FIXTURE_MOAT_OUTPUT)
            .count();
        let exits = logs
            .lines()
            .filter(|line| *line == "child exited: exit status: 0")
            .count();
        if commands >= 1 && outputs >= 1 && exits >= 1 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for forwarded command in container '{container}'; commands: {commands}, outputs: {outputs}, exits: {exits}; logs: {logs:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn run_host_shell(
    workspace: &TestWorkspace,
    project: &Path,
    shell: &str,
    script: &str,
    context: &str,
) -> Output {
    let flake = format!(".#{shell}");
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .args(["develop", &flake, "--command", "sh", "-c", script]);
    workspace.with_tool_wrappers(&mut command);
    run_ok(&mut command, context)
}

fn eval_raw(project: &Path, attribute: &str) -> String {
    let output = run_nix(project, &["eval", "--raw", attribute]);
    assert!(
        output.status.success(),
        "nix eval {attribute} should succeed; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );
    output_text(&output.stdout).trim().to_owned()
}

fn run_nix(project: &Path, args: &[&str]) -> Output {
    Command::new("nix")
        .current_dir(project)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn `nix {}`: {error}", args.join(" ")))
}

fn run_git(project: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(project)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn `git {}`: {error}", args.join(" ")));
    assert!(
        output.status.success(),
        "`git {}` should succeed; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        args.join(" "),
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );
}

fn container_name(project: &Path) -> String {
    let name = project
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed =
        sanitized.trim_start_matches(|character: char| !character.is_ascii_alphanumeric());
    let basename = if trimmed.is_empty() {
        "project"
    } else {
        trimmed
    };
    let digest = Sha256::digest(project.as_os_str().as_bytes());
    let mut id = hex_encode(&digest);
    id.truncate(12);
    format!("nix-moat-{basename}-{id}")
}
