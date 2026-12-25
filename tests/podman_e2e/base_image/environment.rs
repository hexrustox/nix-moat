//! Resulting moat image configuration, filesystem, and container environment
//! checks for the optional base image.

use std::fmt::Write as _;

use serde_json::Value;

use crate::harness::{Phase, TestWorkspace, output_text, shell_quote};
use crate::layers::{build_package_image, load_image_package};

use super::{
    BASE_IMAGE_MARKER, BASE_STORE_SENTINEL, DEFAULT_IMAGE_ENV, MOAT_SSL_CERT_FILE, eval_raw,
};

pub(super) fn verify_default_image_environment(workspace: &TestWorkspace) {
    let _phase = Phase::new("verify_default_image_environment");
    let image_path = build_package_image(&workspace.project, ".#packages.x86_64-linux.image");
    let image_tag = eval_raw(&workspace.project, ".#packages.x86_64-linux.image.imageTag");
    let image_ref = format!("nix-moat:{image_tag}");
    let loaded_ref = load_image_package(workspace, &image_ref, &image_path);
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

pub(super) fn verify_base_image_env_variants(workspace: &TestWorkspace) {
    let _phase = Phase::new("verify_base_image_env_variants");
    for (label, tag_attr, package_attr, expected) in [
        (
            "missing-env-key",
            ".#baseImageTags.x86_64-linux.withMissingEnvKey",
            ".#packages.x86_64-linux.image-with-base-missing-env-key",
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
        let loaded_ref = load_image_package(workspace, &image_ref, &image_path);
        verify_container_environment(workspace, &loaded_ref, label, expected);
        if label == "missing-env-key" {
            verify_image_config_and_tags(
                workspace,
                &loaded_ref,
                &tag,
                &DEFAULT_IMAGE_ENV,
                "raw base archive with a missing Env key and top-level container_config should produce the managed moat image configuration",
            );
        }
    }
}

pub(super) fn verify_container_environment(
    workspace: &TestWorkspace,
    image_ref: &str,
    label: &str,
    expected: &[(&str, &str)],
) {
    let _phase = Phase::new(format!("verify_container_environment/{label}"));
    let container = crate::harness::unique_name("nix-moat-e2e-env-inspect");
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
                "image Env should be valid JSON; input: image '{image_ref}'; expected: valid JSON Env array; actual stdout: {:?}; error: {error}",
                output_text(&output.stdout)
            )
        });
    let actual: Vec<&str> = env.iter().map(String::as_str).collect();
    assert_eq!(
        actual, expected,
        "{context}; input: image '{image_ref}'; expected Env: {expected:?}; actual Env: {actual:?}"
    );
}

pub(super) fn verify_image_config_and_tags(
    workspace: &TestWorkspace,
    image_ref: &str,
    image_tag: &str,
    expected_env: &[&str],
    context: &str,
) {
    verify_image_config_fields(workspace, image_ref, expected_env, context);
    verify_image_tags(workspace, image_ref, image_tag, context);
}

fn verify_image_config_fields(
    workspace: &TestWorkspace,
    image_ref: &str,
    expected_env: &[&str],
    context: &str,
) {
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
                "resulting moat image config should be valid JSON; input: image '{image_ref}'; expected: valid JSON config; actual stdout: {:?}; error: {error}",
                output_text(&config_output.stdout)
            )
        });
    let config = config.as_object().unwrap_or_else(|| {
        panic!(
            "resulting moat image config should be a JSON object; input: image '{image_ref}'; expected: JSON object; actual: {config:?}"
        )
    });
    let expected_cmd = serde_json::json!(["/bin/moat-launcher"]);
    assert_eq!(
        config.get("Cmd"),
        Some(&expected_cmd),
        "{context}; input: image '{image_ref}'; expected Cmd: {expected_cmd}; actual config: {config:?}"
    );
    let entrypoint = config.get("Entrypoint");
    assert!(
        matches!(entrypoint, None | Some(Value::Null)),
        "{context}; input: image '{image_ref}'; expected Entrypoint: absent or null; actual Entrypoint: {entrypoint:?}"
    );
    let working_dir = config.get("WorkingDir").and_then(Value::as_str);
    assert_eq!(
        working_dir,
        Some("/"),
        "{context}; input: image '{image_ref}'; expected WorkingDir: Some(\"/\"); actual WorkingDir: {working_dir:?}"
    );
    let user = config.get("User");
    assert!(
        matches!(user, None | Some(Value::Null)) || user.and_then(Value::as_str) == Some(""),
        "{context}; input: image '{image_ref}'; expected User: absent, null, or empty; actual User: {user:?}"
    );
    let env: Vec<&str> = config
        .get("Env")
        .and_then(Value::as_array)
        .unwrap_or_else(|| {
            panic!(
                "{context}; input: image '{image_ref}'; expected Env array in image config; actual config: {config:?}"
            )
        })
        .iter()
        .map(|value| {
            value.as_str().unwrap_or_else(|| {
                panic!(
                    "{context}; image Env entries should be strings; input: image '{image_ref}'; expected: string entry; actual entry: {value:?}"
                )
            })
        })
        .collect();
    assert_eq!(
        env, expected_env,
        "{context}; input: image '{image_ref}'; expected Env: {expected_env:?}; actual Env: {env:?}"
    );
    let labels = config.get("Labels");
    let labels_object = labels.and_then(Value::as_object);
    for label in ["org.example.base-image", "org.example.container-config"] {
        assert!(
            labels_object.is_none_or(|labels| !labels.contains_key(label)),
            "{context}; input: image '{image_ref}'; expected label {label:?} to be absent; actual Labels: {labels:?}"
        );
    }
}

fn verify_image_tags(workspace: &TestWorkspace, image_ref: &str, image_tag: &str, context: &str) {
    let _phase = Phase::new("verify_image_tags");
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
                "resulting moat image tags should be valid JSON; input: image '{image_ref}'; expected: JSON string array; actual stdout: {:?}; error: {error}",
                output_text(&tags_output.stdout)
            )
        });
    assert!(
        !tags.is_empty(),
        "resulting moat image should have a loaded tag; input: image '{image_ref}'; expected: non-empty tags; actual tags: {tags:?}"
    );
    let expected_tag = format!("nix-moat:{image_tag}");
    for tag in &tags {
        let stripped = tag.strip_prefix("localhost/").unwrap_or(tag);
        assert_eq!(
            stripped, expected_tag,
            "{context}; input: image tag '{image_tag}'; expected tag: {expected_tag:?}; actual tag: {tag:?}; all tags: {tags:?}"
        );
        assert!(
            !tag.contains("base-tag")
                && !tag.contains("nix-moat-e2e-base")
                && !tag.contains("raw-base")
                && !tag.contains("alternate-base"),
            "{context}; input: image tag '{image_tag}'; expected: no base image tag in resulting tags; actual tag: {tag:?}; all tags: {tags:?}"
        );
    }
}

pub(super) fn verify_image_filesystem_and_store(
    workspace: &TestWorkspace,
    image_ref: &str,
    managed_store_collision: &str,
) {
    let _phase = Phase::new("verify_image_filesystem_and_store");
    let container = crate::harness::unique_name("nix-moat-e2e-base-image-inspect");
    workspace.track_temp_container(&container);
    let collision = shell_quote(managed_store_collision);
    let script = format!(
        r#"set -eu
collision={collision}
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
if test -e "$collision/base-shadow-marker"; then echo 'base colliding store path content leaked into the managed store path' >&2; exit 1; fi
version="$("$collision/bin/bash" --version 2>/dev/null || true)"
case "$version" in
  *"GNU bash"*) ;;
  *) echo 'managed bash store path was shadowed by the base image' >&2; exit 1 ;;
esac
for db_sibling in /nix/var/nix/db/db.sqlite-wal /nix/var/nix/db/db.sqlite-shm /nix/var/nix/db/base-sibling-marker; do
  if test -e "$db_sibling"; then
    case "$(cat "$db_sibling" 2>/dev/null || true)" in
      *base-validity-db-sibling*) echo "base validity database sibling '$db_sibling' was merged into the managed database" >&2; exit 1 ;;
    esac
  fi
done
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
        "raw resulting moat image container should expose base files, shadow managed paths, and keep base Nix store state isolated; expected: base files visible, managed paths shadowed, no base store validity registration, and no base database sibling merge",
    );
}
