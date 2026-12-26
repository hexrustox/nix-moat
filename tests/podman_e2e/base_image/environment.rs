//! Resulting moat image configuration, filesystem, and container environment
//! checks for the optional base image.

use std::fmt::Write as _;

use serde_json::Value;

use crate::harness::{Phase, TestWorkspace, output_text, shell_quote};
use crate::layers::load_image_package_untraced;

use super::evaluation::{BaseImagePackages, BaseImageTags};
use super::{BASE_IMAGE_MARKER, BASE_STORE_SENTINEL, DEFAULT_IMAGE_ENV, MOAT_SSL_CERT_FILE};

const MANAGED_ENV: &[(&str, &str)] = &[
    ("HOME", "/root"),
    ("PATH", "/bin"),
    ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
];

fn missing_env_key_tag(tags: &BaseImageTags) -> &str {
    tags.missing_env_key.as_str()
}

fn missing_env_keys_tag(tags: &BaseImageTags) -> &str {
    tags.missing_env_keys.as_str()
}

fn empty_env_tag(tags: &BaseImageTags) -> &str {
    tags.empty_env.as_str()
}

fn empty_env_values_tag(tags: &BaseImageTags) -> &str {
    tags.empty_env_values.as_str()
}

fn literal_path_tag(tags: &BaseImageTags) -> &str {
    tags.literal_path.as_str()
}

fn missing_env_key_package(packages: &BaseImagePackages) -> &str {
    packages.image_with_base_missing_env_key.as_str()
}

fn missing_env_keys_package(packages: &BaseImagePackages) -> &str {
    packages.image_with_base_missing_env_keys.as_str()
}

fn empty_env_package(packages: &BaseImagePackages) -> &str {
    packages.image_with_base_empty_env.as_str()
}

fn empty_env_values_package(packages: &BaseImagePackages) -> &str {
    packages.image_with_base_empty_env_values.as_str()
}

fn literal_path_package(packages: &BaseImagePackages) -> &str {
    packages.image_with_base_literal_path.as_str()
}

#[derive(Clone, Copy)]
pub(super) struct BaseImageEnvVariant {
    label: &'static str,
    tag_selector: fn(&BaseImageTags) -> &str,
    package_selector: fn(&BaseImagePackages) -> &str,
    expected_env: &'static [(&'static str, &'static str)],
    verifies_config_and_tags: bool,
}

impl BaseImageEnvVariant {
    pub(super) fn tag(self, tags: &BaseImageTags) -> &str {
        (self.tag_selector)(tags)
    }

    pub(super) fn package(self, packages: &BaseImagePackages) -> &str {
        (self.package_selector)(packages)
    }
}

pub(super) const BASE_IMAGE_ENV_VARIANTS: [BaseImageEnvVariant; 5] = [
    BaseImageEnvVariant {
        label: "missing-env-key",
        tag_selector: missing_env_key_tag,
        package_selector: missing_env_key_package,
        expected_env: MANAGED_ENV,
        verifies_config_and_tags: true,
    },
    BaseImageEnvVariant {
        label: "missing-env-keys",
        tag_selector: missing_env_keys_tag,
        package_selector: missing_env_keys_package,
        expected_env: &[
            ("BASE_ONLY", "missing-env-keys"),
            ("HOME", "/root"),
            ("PATH", "/bin"),
            ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
        ],
        verifies_config_and_tags: false,
    },
    BaseImageEnvVariant {
        label: "empty-env",
        tag_selector: empty_env_tag,
        package_selector: empty_env_package,
        expected_env: MANAGED_ENV,
        verifies_config_and_tags: false,
    },
    BaseImageEnvVariant {
        label: "empty-env-values",
        tag_selector: empty_env_values_tag,
        package_selector: empty_env_values_package,
        expected_env: &[
            ("BASE_ONLY", "empty-env-values"),
            ("HOME", "/root"),
            ("PATH", "/bin"),
            ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
        ],
        verifies_config_and_tags: false,
    },
    BaseImageEnvVariant {
        label: "literal-path",
        tag_selector: literal_path_tag,
        package_selector: literal_path_package,
        expected_env: &[
            ("BASE_ONLY", "literal-path"),
            ("HOME", "/literal-home"),
            ("PATH", "/bin::/bin"),
            ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
        ],
        verifies_config_and_tags: false,
    },
];

pub(super) fn verify_default_image_environment(
    workspace: &TestWorkspace,
    image_ref: &str,
    image_path: &str,
) {
    let _phase = Phase::new("verify_default_image_environment");
    let loaded_ref = load_image_package_untraced(workspace, image_ref, image_path);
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

pub(super) fn verify_base_image_env_variant(
    workspace: &TestWorkspace,
    variant: BaseImageEnvVariant,
    tag: &str,
    image_path: &str,
) {
    let label = variant.label;
    let _phase = Phase::new(format!("verify_base_image_env_variants/{label}"));
    let image_ref = format!("nix-moat:{tag}");
    let loaded_ref = load_image_package_untraced(workspace, &image_ref, image_path);
    verify_container_environment(workspace, &loaded_ref, label, variant.expected_env);
    if variant.verifies_config_and_tags {
        verify_image_config_and_tags(
            workspace,
            &loaded_ref,
            tag,
            &DEFAULT_IMAGE_ENV,
            "raw base archive with a missing Env key and top-level container_config should produce the managed moat image configuration",
        );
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
    workspace.raw_podman_ok(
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

struct ImageInspection {
    image_ref: String,
    document: Value,
}

impl ImageInspection {
    fn inspect(
        workspace: &TestWorkspace,
        image_ref: &str,
        inspect_context: &str,
        decode_summary: &str,
        decode_expected: &str,
    ) -> Self {
        let output = workspace.raw_podman_ok(
            &["image", "inspect", "--format", "{{json .}}", image_ref],
            inspect_context,
        );
        let stdout = output_text(&output.stdout);
        let document: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
            panic!(
                "{decode_summary}; input: image '{image_ref}'; expected: {decode_expected}; actual stdout: {stdout:?}; error: {error}"
            )
        });
        Self {
            image_ref: image_ref.to_owned(),
            document,
        }
    }

    fn config(&self) -> &serde_json::Map<String, Value> {
        let config = self.document.get("Config").unwrap_or(&Value::Null);
        config.as_object().unwrap_or_else(|| {
            panic!(
                "resulting moat image config should be a JSON object; input: image '{}'; expected: JSON object; actual: {config:?}",
                self.image_ref
            )
        })
    }

    fn config_field(&self, field: &str) -> &Value {
        self.document
            .get("Config")
            .and_then(|config| config.get(field))
            .unwrap_or(&Value::Null)
    }

    fn repo_tags_field(&self) -> &Value {
        self.document.get("RepoTags").unwrap_or(&Value::Null)
    }
}

fn verify_image_env_config(
    workspace: &TestWorkspace,
    image_ref: &str,
    expected: &[&str],
    context: &str,
) {
    let _phase = Phase::new(format!("verify_image_env_config/{image_ref}"));
    let inspection = ImageInspection::inspect(
        workspace,
        image_ref,
        "image environment should be inspectable",
        "image Env should be valid JSON",
        "valid JSON Env array",
    );
    let env_field = inspection.config_field("Env");
    let env: Vec<String> = serde_json::from_value(env_field.clone()).unwrap_or_else(|error| {
        panic!(
            "image Env should be valid JSON; input: image '{image_ref}'; expected: valid JSON Env array; actual stdout: {:?}; error: {error}",
            env_field.to_string()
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
    let inspection = {
        let _phase = Phase::new("verify_image_inspect");
        ImageInspection::inspect(
            workspace,
            image_ref,
            "resulting moat image config should be inspectable",
            "resulting moat image config should be valid JSON",
            "valid JSON config",
        )
    };
    verify_image_config_fields(&inspection, expected_env, context);
    verify_image_tags(&inspection, image_tag, context);
}

fn verify_image_config_fields(inspection: &ImageInspection, expected_env: &[&str], context: &str) {
    let _phase = Phase::new("verify_image_config");
    let image_ref = inspection.image_ref.as_str();
    let config = inspection.config();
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

fn verify_image_tags(inspection: &ImageInspection, image_tag: &str, context: &str) {
    let _phase = Phase::new("verify_image_tags");
    let image_ref = inspection.image_ref.as_str();
    let tags_field = inspection.repo_tags_field();
    let tags: Vec<String> = serde_json::from_value(tags_field.clone()).unwrap_or_else(|error| {
        panic!(
            "resulting moat image tags should be valid JSON; input: image '{image_ref}'; expected: JSON string array; actual stdout: {:?}; error: {error}",
            tags_field.to_string()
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
    workspace.raw_podman_ok(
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
