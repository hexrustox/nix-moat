//! Fixture Nix API evaluation checks for the optional base image.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

use crate::fixture::{
    EvaluatedFixture, fixture_batch_expression_fields, flake_evaluation_expression,
    nix_attribute_expression, parse_fixture_batch_fields, run_git, run_nix,
};
use crate::harness::{
    BoundedTasks, Phase, assert_success, build_package_images, find_executable_on_path,
    output_text, sha256_hex,
};

use super::eval_raw;

pub(super) struct MoatImagePaths {
    moat_image: String,
    moat_image_drv: String,
}

pub(super) struct DefaultImagePaths {
    moat_image: MoatImagePaths,
    mk_packages_image: String,
    mk_packages_image_drv: String,
}

pub(super) struct BaseImageTags {
    pub(super) derivation: String,
    pub(super) alternate_derivation: String,
    pub(super) missing_env_key: String,
    pub(super) missing_env_keys: String,
    pub(super) empty_env: String,
    pub(super) empty_env_values: String,
    pub(super) literal_path: String,
}

pub(super) struct BaseImageEvaluation {
    default_image_paths: DefaultImagePaths,
    forward_env_image_paths: MoatImagePaths,
    pub(super) fixture: EvaluatedFixture,
    pub(super) managed_store_collision: String,
    pub(super) base_image_tags: BaseImageTags,
}

pub(super) struct BaseImagePackages {
    pub(super) image: String,
    pub(super) image_with_base: String,
    pub(super) image_with_alternate_base: String,
    pub(super) image_with_base_missing_env_key: String,
    pub(super) image_with_base_missing_env_keys: String,
    pub(super) image_with_base_empty_env: String,
    pub(super) image_with_base_empty_env_values: String,
    pub(super) image_with_base_literal_path: String,
    pub(super) base_image: String,
}

const BASE_IMAGE_PACKAGE_ATTRIBUTES: [&str; 9] = [
    ".#packages.x86_64-linux.image",
    ".#packages.x86_64-linux.image-with-base",
    ".#packages.x86_64-linux.image-with-alternate-base",
    ".#packages.x86_64-linux.image-with-base-missing-env-key",
    ".#packages.x86_64-linux.image-with-base-missing-env-keys",
    ".#packages.x86_64-linux.image-with-base-empty-env",
    ".#packages.x86_64-linux.image-with-base-empty-env-values",
    ".#packages.x86_64-linux.image-with-base-literal-path",
    ".#packages.x86_64-linux.base-image",
];

pub(super) fn build_base_image_packages(project: &Path) -> BaseImagePackages {
    // `nix build --print-out-paths` prints one path per installable in
    // installable order; keep this destructuring aligned with the attributes.
    let [
        image,
        image_with_base,
        image_with_alternate_base,
        image_with_base_missing_env_key,
        image_with_base_missing_env_keys,
        image_with_base_empty_env,
        image_with_base_empty_env_values,
        image_with_base_literal_path,
        base_image,
    ] = build_package_images(project, BASE_IMAGE_PACKAGE_ATTRIBUTES);
    BaseImagePackages {
        image,
        image_with_base,
        image_with_alternate_base,
        image_with_base_missing_env_key,
        image_with_base_missing_env_keys,
        image_with_base_empty_env,
        image_with_base_empty_env_values,
        image_with_base_literal_path,
        base_image,
    }
}

pub(super) fn evaluate_base_image_values(project: &Path) -> BaseImageEvaluation {
    let _phase = Phase::new("evaluate_base_image_values");
    let expression = base_image_evaluation_expression();
    let output = run_nix(
        project,
        &["eval", "--json", "--impure", "--expr", &expression],
    );
    assert_success(
        &output,
        "fixture success-only base image values should be evaluable",
    );
    let text = output_text(&output.stdout);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "fixture success-only base image evaluation should return valid JSON; expected: JSON object; actual stdout: {text:?}; error: {error}"
        )
    });
    let Value::Object(mut object) = value else {
        panic!(
            "fixture success-only base image evaluation should return a JSON object; actual: {value:?}"
        );
    };
    let fixture =
        parse_fixture_batch_fields(&mut object).unwrap_or_else(|reason| panic!("{reason}"));
    let default_image_paths =
        parse_default_image_paths(&mut take_object(&mut object, "defaultImagePaths"));
    let forward_env_image_paths =
        parse_moat_image_paths(&mut take_object(&mut object, "forwardEnvImagePaths"));
    let base_image_tags = parse_base_image_tags(&mut take_object(&mut object, "baseImageTags"));
    let managed_store_collision = take_string(&mut object, "managedStoreCollision");
    BaseImageEvaluation {
        default_image_paths,
        forward_env_image_paths,
        fixture,
        managed_store_collision,
        base_image_tags,
    }
}

fn base_image_evaluation_expression() -> String {
    flake_evaluation_expression(&format!(
        "{} defaultImagePaths = {{ moatImage = {}; moatImageDrv = {}; mkPackagesImage = {}; mkPackagesImageDrv = {}; }}; forwardEnvImagePaths = {{ moatImage = {}; moatImageDrv = {}; }}; baseImageTags = {{ withDerivation = {}; withAlternateDerivation = {}; withMissingEnvKey = {}; withMissingEnvKeys = {}; withEmptyEnv = {}; withEmptyEnvValues = {}; withLiteralPath = {}; }}; managedStoreCollision = {};",
        fixture_batch_expression_fields(true),
        nix_attribute_expression(".#defaultImagePaths.x86_64-linux.moatImage"),
        nix_attribute_expression(".#defaultImagePaths.x86_64-linux.moatImageDrv"),
        nix_attribute_expression(".#defaultImagePaths.x86_64-linux.mkPackagesImage"),
        nix_attribute_expression(".#defaultImagePaths.x86_64-linux.mkPackagesImageDrv"),
        nix_attribute_expression(".#forwardEnvImagePaths.x86_64-linux.moatImage"),
        nix_attribute_expression(".#forwardEnvImagePaths.x86_64-linux.moatImageDrv"),
        nix_attribute_expression(".#baseImageTags.x86_64-linux.withDerivation"),
        nix_attribute_expression(".#baseImageTags.x86_64-linux.withAlternateDerivation"),
        nix_attribute_expression(".#baseImageTags.x86_64-linux.withMissingEnvKey"),
        nix_attribute_expression(".#baseImageTags.x86_64-linux.withMissingEnvKeys"),
        nix_attribute_expression(".#baseImageTags.x86_64-linux.withEmptyEnv"),
        nix_attribute_expression(".#baseImageTags.x86_64-linux.withEmptyEnvValues"),
        nix_attribute_expression(".#baseImageTags.x86_64-linux.withLiteralPath"),
        nix_attribute_expression(".#managedStoreCollision.x86_64-linux"),
    ))
}

fn parse_moat_image_paths(object: &mut serde_json::Map<String, Value>) -> MoatImagePaths {
    MoatImagePaths {
        moat_image: take_string(object, "moatImage"),
        moat_image_drv: take_string(object, "moatImageDrv"),
    }
}

fn parse_default_image_paths(object: &mut serde_json::Map<String, Value>) -> DefaultImagePaths {
    DefaultImagePaths {
        moat_image: parse_moat_image_paths(object),
        mk_packages_image: take_string(object, "mkPackagesImage"),
        mk_packages_image_drv: take_string(object, "mkPackagesImageDrv"),
    }
}

fn parse_base_image_tags(object: &mut serde_json::Map<String, Value>) -> BaseImageTags {
    BaseImageTags {
        derivation: take_string(object, "withDerivation"),
        alternate_derivation: take_string(object, "withAlternateDerivation"),
        missing_env_key: take_string(object, "withMissingEnvKey"),
        missing_env_keys: take_string(object, "withMissingEnvKeys"),
        empty_env: take_string(object, "withEmptyEnv"),
        empty_env_values: take_string(object, "withEmptyEnvValues"),
        literal_path: take_string(object, "withLiteralPath"),
    }
}

fn take_string(object: &mut serde_json::Map<String, Value>, key: &str) -> String {
    match object.remove(key) {
        Some(Value::String(value)) => value,
        other => panic!(
            "fixture success-only base image evaluation should return string '{key}'; actual: {other:?}"
        ),
    }
}

fn take_object(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
) -> serde_json::Map<String, Value> {
    match object.remove(key) {
        Some(Value::Object(value)) => value,
        other => panic!(
            "fixture success-only base image evaluation should return object '{key}'; actual: {other:?}"
        ),
    }
}

pub(super) fn verify_default_image_unchanged(evaluation: &BaseImageEvaluation) {
    let _phase = Phase::new("verify_default_image_unchanged");
    let DefaultImagePaths {
        moat_image: MoatImagePaths {
            moat_image,
            moat_image_drv,
        },
        mk_packages_image,
        mk_packages_image_drv,
    } = &evaluation.default_image_paths;
    let MoatImagePaths {
        moat_image: forward_env_image,
        moat_image_drv: forward_env_image_drv,
    } = &evaluation.forward_env_image_paths;
    assert_eq!(
        moat_image, mk_packages_image,
        "omitting image should keep mkMoat's image identical to mkPackages' default image; expected: {mk_packages_image:?}; actual mkMoat image: {moat_image:?}"
    );
    assert_eq!(
        moat_image_drv, mk_packages_image_drv,
        "omitting image should keep mkMoat's image derivation identical to mkPackages' default image; expected: {mk_packages_image_drv:?}; actual mkMoat derivation: {moat_image_drv:?}"
    );
    assert_eq!(
        forward_env_image, moat_image,
        "changing forwardEnv must not alter the moat image; expected: {moat_image:?}; actual forwardEnv image: {forward_env_image:?}"
    );
    assert_eq!(
        forward_env_image_drv, moat_image_drv,
        "changing forwardEnv must not alter the moat image derivation; expected: {moat_image_drv:?}; actual forwardEnv image derivation: {forward_env_image_drv:?}"
    );
    assert!(
        evaluation.fixture.image_ref.starts_with("nix-moat:"),
        "default fixture moat image should keep the nix-moat image reference; input: omitted image; expected: 'nix-moat:' prefix; actual: {:?}",
        evaluation.fixture.image_ref
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "binary source metadata and error-case assertions stay together in one fixture evaluation check"
)]
pub(super) fn verify_binary_source_selection(project: &Path) {
    let _phase = Phase::new("verify_binary_source_selection");
    let output = run_nix(
        project,
        &["eval", "--json", ".#binarySourceMetadata.x86_64-linux"],
    );
    assert_success(
        &output,
        "fixture local compilation package metadata should be evaluable",
    );
    let text = output_text(&output.stdout);
    let metadata: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!("fixture local compilation metadata should be valid JSON; expected: JSON object; actual stdout: {text:?}; error: {error}")
    });
    let expected_package_names =
        serde_json::json!(["image", "moat", "moat-ctl", "moat-launcher", "moat-server"]);
    assert_eq!(
        metadata["packageNames"], expected_package_names,
        "fixture local compilation should produce existing package names; expected: {expected_package_names:?}; actual metadata: {metadata:?}"
    );
    let expected_binary_names = serde_json::json!({
        "moat": "moat-0.1.0",
        "moat-ctl": "moat-ctl-0.1.0",
        "moat-launcher": "moat-launcher-0.1.0",
        "moat-server": "moat-server-0.1.0"
    });
    assert_eq!(
        metadata["binaryNames"], expected_binary_names,
        "fixture local compilation should preserve binary package names; expected: {expected_binary_names:?}; actual metadata: {metadata:?}"
    );
    let expected_main_programs = serde_json::json!({
        "moat": "moat",
        "moat-ctl": "moat-ctl",
        "moat-launcher": "moat-launcher",
        "moat-server": "moat-server"
    });
    assert_eq!(
        metadata["mainPrograms"], expected_main_programs,
        "fixture local compilation should preserve mainProgram metadata; expected: {expected_main_programs:?}; actual metadata: {metadata:?}"
    );
    let expected_descriptions = serde_json::json!({
        "moat": "Client forwarding commands to a project's moat server",
        "moat-ctl": "Host-side lifecycle manager for a project's moat container",
        "moat-launcher": "Launcher that generates the moat devshell cache and starts moat-server",
        "moat-server": "Server running commands forwarded by the moat client"
    });
    assert_eq!(
        metadata["descriptions"], expected_descriptions,
        "fixture local compilation should preserve package descriptions; expected: {expected_descriptions:?}; actual metadata: {metadata:?}"
    );
    assert_eq!(
        metadata["imageName"], "docker-image-nix-moat.tar.gz",
        "fixture local compilation should preserve image derivation name; actual metadata: {metadata:?}"
    );
    assert_eq!(
        metadata["imageDescription"],
        "Pinned Nix OCI image with the moat launcher, moat server, and minimal bootstrap tools for moat containers",
        "fixture local compilation should preserve image description; actual metadata: {metadata:?}"
    );

    let cases = [
        (
            "default mkPackages missing release",
            ".#binarySourceCases.x86_64-linux.prebuiltDefaultMkPackages",
            "prebuilt",
            None,
        ),
        (
            "default mkMoat missing release",
            ".#binarySourceCases.x86_64-linux.prebuiltDefaultMkMoat",
            "prebuilt",
            None,
        ),
        (
            "mkPackages throwing prebuilt overlay",
            ".#binarySourceCases.x86_64-linux.prebuiltThrowingOverlayMkPackages",
            "prebuilt",
            Some("prebuilt overlay must not be evaluated"),
        ),
        (
            "mkMoat throwing prebuilt overlay",
            ".#binarySourceCases.x86_64-linux.prebuiltThrowingOverlayMkMoat",
            "prebuilt",
            Some("prebuilt overlay must not be evaluated"),
        ),
        (
            "mkPackages local missing overlay",
            ".#binarySourceCases.x86_64-linux.localMissingOverlayMkPackages",
            "local",
            None,
        ),
        (
            "mkMoat local missing overlay",
            ".#binarySourceCases.x86_64-linux.localMissingOverlayMkMoat",
            "local",
            None,
        ),
    ];
    for (label, attribute, mode, forbidden) in cases {
        let output = run_nix(project, &["eval", "--raw", attribute]);
        assert!(
            !output.status.success(),
            "fixture binary source case ({label}) should fail evaluation; expected: failing status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        );
        let stderr = output_text(&output.stderr);
        for expected in ["localCompile", "rustOverlay"] {
            assert!(
                stderr.contains(expected),
                "fixture binary source case ({label}) should name {expected:?}; actual stderr: {stderr:?}"
            );
        }
        match mode {
            "prebuilt" => assert!(
                stderr.contains("release manifest"),
                "fixture prebuilt case ({label}) should report the missing release manifest; actual stderr: {stderr:?}"
            ),
            "local" => assert!(
                stderr.contains("cannot compile locally"),
                "fixture local compilation case ({label}) should report the missing overlay; actual stderr: {stderr:?}"
            ),
            other => panic!("fixture test case ({label}) has unknown mode {other:?}"),
        }
        if let Some(forbidden) = forbidden {
            assert!(
                !stderr.contains(forbidden),
                "fixture prebuilt case ({label}) must not evaluate the throwing overlay; actual stderr: {stderr:?}"
            );
        }
    }

    let lazy_output = run_nix(
        project,
        &[
            "eval",
            "--raw",
            ".#binarySourceCases.x86_64-linux.prebuiltThrowingOverlayMoatShellHook",
        ],
    );
    assert_success(
        &lazy_output,
        "fixture moat devshell hook must not force prebuilt packages or the throwing overlay",
    );
    assert!(
        output_text(&lazy_output.stdout).contains("__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        "fixture moat devshell hook should export command wrapper packages; actual stdout: {:?}",
        output_text(&lazy_output.stdout)
    );
}

fn borrowed_object<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
) -> &'a serde_json::Map<String, Value> {
    match object.get(key) {
        Some(Value::Object(value)) => value,
        other => panic!(
            "fixture moat devshell fragment evaluation should include object '{key}'; actual: {other:?}"
        ),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "fragment shape, host composition, and unchanged image assertions stay together in one evaluation check"
)]
pub(super) fn verify_moat_devshell_fragments(project: &Path) {
    let _phase = Phase::new("verify_moat_devshell_fragments");
    let output = run_nix(project, &["eval", "--json", ".#moatFragments.x86_64-linux"]);
    assert_success(
        &output,
        "fixture moat devshell fragment values should be evaluable",
    );
    let text = output_text(&output.stdout);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "fixture moat devshell fragment values should be valid JSON; expected: JSON object; actual stdout: {text:?}; error: {error}"
        )
    });
    let Value::Object(fragments) = value else {
        panic!("fixture moat devshell fragment values should be a JSON object; actual: {value:?}");
    };

    let expected_return_keys = vec![
        "hostDevShell".to_owned(),
        "image".to_owned(),
        "moatDevShell".to_owned(),
    ];
    let return_keys = string_list_field(&fragments, "returnKeys");
    assert_eq!(
        return_keys, expected_return_keys,
        "mkMoat should return image, hostDevShell, and moatDevShell; expected keys: {expected_return_keys:?}; actual keys: {return_keys:?}"
    );
    let expected_fragment_keys = vec!["packages".to_owned(), "shellHook".to_owned()];
    for key in ["hostDevShellKeys", "moatDevShellKeys"] {
        let keys = string_list_field(&fragments, key);
        assert_eq!(
            keys, expected_fragment_keys,
            "devshell fragments should be plain attrsets shaped {{ packages; shellHook; }}; input: {key}; expected keys: {expected_fragment_keys:?}; actual keys: {keys:?}"
        );
    }

    let built_ins = borrowed_object(&fragments, "builtInPackagePaths");
    let moat_package = string_field(built_ins, "moat");
    let moat_ctl_package = string_field(built_ins, "moat-ctl");
    for (label, path) in [
        ("moat", moat_package.as_str()),
        ("moat-ctl", moat_ctl_package.as_str()),
    ] {
        assert!(
            path.starts_with("/nix/store/"),
            "built-in {label} package should be a Nix store path; actual: {path:?}"
        );
    }
    let host_package_paths = string_list_field(&fragments, "hostDevShellPackagePaths");
    assert_eq!(
        host_package_paths,
        vec![moat_package.clone(), moat_ctl_package.clone()],
        "hostDevShell.packages should contain built-in moat and moat-ctl in order; expected: {:?}; actual: {host_package_paths:?}",
        vec![moat_package, moat_ctl_package]
    );
    let moat_package_paths = string_list_field(&fragments, "moatDevShellPackagePaths");
    assert!(
        moat_package_paths.is_empty(),
        "moatDevShell.packages should be empty for this slice; expected: []; actual: {moat_package_paths:?}"
    );

    let host_hook = string_field(&fragments, "hostShellHook");
    for marker in [
        "export __NIX_MOAT_CTL_CONFIG=",
        "export __NIX_MOAT_CLIENT_CONFIG=",
        "moat-ctl shell-hook",
        "eval \"$__nix_moat_ctl_assignments\"",
    ] {
        assert!(
            host_hook.contains(marker),
            "hostDevShell.shellHook should contain nix-moat's host shellHook setup marker {marker:?}; actual hook: {host_hook:?}"
        );
    }
    for forbidden in [
        "__NIX_MOAT_COMMAND_WRAPPER_DIR",
        "export PATH",
        "IFS=",
        "read -r -a",
        "__nix_moat_ctl_known_bin_dirs",
        "__nix_moat_ctl_new_entries",
    ] {
        assert!(
            !host_hook.contains(forbidden),
            "hostDevShell.shellHook must not contain PATH ordering or wrapper-directory logic {forbidden:?}; actual hook: {host_hook:?}"
        );
    }
    let moat_hook = string_field(&fragments, "moatShellHook");
    assert_eq!(
        shell_json_array_export(&moat_hook, "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        Vec::<String>::new(),
        "moatDevShell.shellHook should export an empty __NIX_MOAT_COMMAND_WRAPPER_PACKAGES JSON array even when no packages are contributed; actual hook: {moat_hook:?}"
    );

    let extra_host_packages = string_list_field(&fragments, "extraHostPackagePaths");
    let composed_packages = string_list_field(&fragments, "composedHostDevShellPackagePaths");
    let mut expected_composed_packages = host_package_paths;
    expected_composed_packages.extend(extra_host_packages);
    assert_eq!(
        composed_packages, expected_composed_packages,
        "composed host devshell should include hostDevShell fragment packages followed by project host packages; expected: {expected_composed_packages:?}; actual: {composed_packages:?}"
    );
    let extra_hook = string_field(&fragments, "extraHostShellHook");
    let composed_hook = string_field(&fragments, "composedHostShellHook");
    let expected_composed_hook = format!("{host_hook}\n{extra_hook}");
    assert_eq!(
        composed_hook, expected_composed_hook,
        "composed host devshell shellHook should append the project hook after the host shellHook; expected: {expected_composed_hook:?}; actual: {composed_hook:?}"
    );
    assert!(
        !host_hook.contains(&extra_hook),
        "hostDevShell.shellHook should contain only host shellHook setup, not project hook {extra_hook:?}; actual hook: {host_hook:?}"
    );
    let composed_drv = string_field(&fragments, "composedHostDevShellDrv");
    assert!(
        composed_drv.starts_with("/nix/store/")
            && Path::new(&composed_drv)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("drv")),
        "composed host devshell should be a Nix derivation; actual drvPath: {composed_drv:?}"
    );

    let image_path = string_field(&fragments, "imagePath");
    let image_drv = string_field(&fragments, "imageDrvPath");
    let mk_packages_image_path = string_field(&fragments, "mkPackagesImagePath");
    let mk_packages_image_drv = string_field(&fragments, "mkPackagesImageDrvPath");
    assert_eq!(
        image_path, mk_packages_image_path,
        "mkMoat.image should remain identical to mkPackages' default image; expected: {mk_packages_image_path:?}; actual: {image_path:?}"
    );
    assert_eq!(
        image_drv, mk_packages_image_drv,
        "mkMoat.image derivation should remain identical to mkPackages' default image derivation; expected: {mk_packages_image_drv:?}; actual: {image_drv:?}"
    );
    let command_wrappers_image_path = string_field(&fragments, "commandWrappersImagePath");
    let command_wrappers_image_drv = string_field(&fragments, "commandWrappersImageDrvPath");
    assert_eq!(
        command_wrappers_image_path, mk_packages_image_path,
        "commandWrappers configuration must not alter mkMoat.image; expected: {mk_packages_image_path:?}; actual: {command_wrappers_image_path:?}"
    );
    assert_eq!(
        command_wrappers_image_drv, mk_packages_image_drv,
        "commandWrappers configuration must not alter mkMoat.image derivation; expected: {mk_packages_image_drv:?}; actual: {command_wrappers_image_drv:?}"
    );
}

fn package_bin_dir(package_path: &str) -> String {
    format!("{package_path}/bin")
}

struct EvaluatedHostHook {
    ctl_config: Value,
    client_config: Value,
    project_root: String,
    container: String,
    path: String,
    second_path: String,
    stale_wrapper_dir: String,
}

fn assert_evaluated_host_hook_matches(
    evaluated: &EvaluatedHostHook,
    expected_config: &Value,
    emitted_path: &str,
    label: &str,
) {
    assert_eq!(
        &evaluated.ctl_config, expected_config,
        "{label} must export its control configuration to the invoked moat-ctl"
    );
    assert_eq!(
        evaluated.path, emitted_path,
        "{label} must evaluate PATH assignments emitted by moat-ctl"
    );
    assert_eq!(
        evaluated.second_path, emitted_path,
        "re-evaluating the {label} must preserve the emitted PATH"
    );
    assert_eq!(
        evaluated.stale_wrapper_dir, "/stale/wrapper/dir",
        "{label} must leave inherited __NIX_MOAT_COMMAND_WRAPPER_DIR untouched"
    );
}

fn evaluate_host_hook(hook: &str, emitted_path: &str) -> EvaluatedHostHook {
    let bash = find_executable_on_path("bash")
        .unwrap_or_else(|| panic!("bash should be available on PATH to run the host shellHook"));
    let script = r#"set -eu
moat-ctl() {
  if [ "$#" -ne 1 ] || [ "$1" != "shell-hook" ]; then
    printf 'unexpected moat-ctl arguments: %s\n' "$*" >&2
    exit 1
  fi
  printf 'export __NIX_MOAT_PROJECT_ROOT=%s\n' "'/fake/project'"
  printf 'export __NIX_MOAT_CONTAINER=%s\n' "'fake-container'"
  printf 'export PATH=%s\n' "'$FAKE_EMITTED_PATH'"
}
export __NIX_MOAT_COMMAND_WRAPPER_DIR='/stale/wrapper/dir'
eval "$HOST_HOOK"
printf 'ctl_config=%s\n' "$__NIX_MOAT_CTL_CONFIG"
printf 'client_config=%s\n' "$__NIX_MOAT_CLIENT_CONFIG"
printf 'project_root=%s\n' "$__NIX_MOAT_PROJECT_ROOT"
printf 'container=%s\n' "$__NIX_MOAT_CONTAINER"
printf 'path=%s\n' "$PATH"
printf 'stale_wrapper_dir=%s\n' "$__NIX_MOAT_COMMAND_WRAPPER_DIR"
eval "$HOST_HOOK"
printf 'second_path=%s\n' "$PATH"
"#;
    let output = Command::new(bash)
        .args(["-c", script])
        .env("HOST_HOOK", hook)
        .env("FAKE_EMITTED_PATH", emitted_path)
        .env("PATH", "/fake/initial")
        .output()
        .unwrap_or_else(|error| panic!("host shellHook shell should run: {error}"));
    assert_success(
        &output,
        "host shellHook should evaluate moat-ctl shell-hook assignments",
    );
    let stdout = output_text(&output.stdout);
    let field = |name: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .unwrap_or_else(|| {
                panic!("host shellHook should print {name}; actual stdout: {stdout:?}")
            })
            .to_owned()
    };
    let parse_json = |name: &str| {
        let text = field(name);
        serde_json::from_str(&text).unwrap_or_else(|error| {
            panic!("host shellHook field {name} should be JSON: {error}; actual: {text:?}")
        })
    };
    EvaluatedHostHook {
        ctl_config: parse_json("ctl_config"),
        client_config: parse_json("client_config"),
        project_root: field("project_root"),
        container: field("container"),
        path: field("path"),
        second_path: field("second_path"),
        stale_wrapper_dir: field("stale_wrapper_dir"),
    }
}

pub(super) fn verify_host_shell_hook_delegates_path(project: &Path) {
    let _phase = Phase::new("verify_host_shell_hook_delegates_path");
    let output = run_nix(project, &["eval", "--json", ".#moatFragments.x86_64-linux"]);
    assert_success(&output, "fixture host shellHook values should be evaluable");
    let text = output_text(&output.stdout);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "fixture host shellHook values should be valid JSON; expected: JSON object; actual stdout: {text:?}; error: {error}"
        )
    });
    let Value::Object(fragments) = value else {
        panic!("fixture host shellHook values should be a JSON object; actual: {value:?}");
    };

    let built_ins = borrowed_object(&fragments, "builtInPackagePaths");
    let builtin_bin_dirs = vec![
        package_bin_dir(&string_field(built_ins, "moat")),
        package_bin_dir(&string_field(built_ins, "moat-ctl")),
    ];
    let default_hook = string_field(&fragments, "hostShellHook");
    let default_config = shell_export_json(&default_hook, "__NIX_MOAT_CTL_CONFIG");
    assert_eq!(
        string_list_field(
            default_config.as_object().unwrap_or_else(|| {
                panic!("control configuration should be a JSON object; actual: {default_config:?}")
            }),
            "hostBinPaths",
        ),
        builtin_bin_dirs,
        "default control configuration should carry built-in package bin directories in order; actual hook: {default_hook:?}"
    );
    let emitted_path = "/fake/emitted:/fake/second";
    let default_evaluated = evaluate_host_hook(&default_hook, emitted_path);
    assert_evaluated_host_hook_matches(
        &default_evaluated,
        &default_config,
        emitted_path,
        "host shellHook",
    );
    assert!(
        default_evaluated.client_config.is_object(),
        "host shellHook must export client configuration to the invoked moat-ctl; actual: {:?}",
        default_evaluated.client_config
    );
    assert_eq!(
        default_evaluated.project_root, "/fake/project",
        "host shellHook must evaluate project root assignments emitted by moat-ctl"
    );
    assert_eq!(
        default_evaluated.container, "fake-container",
        "host shellHook must evaluate container assignments emitted by moat-ctl"
    );

    let compiled_hook = string_field(&fragments, "compiledHostShellHook");
    let compiled_packages = string_list_field(&fragments, "compiledHostDevShellPackagePaths");
    assert_eq!(
        compiled_packages.len(),
        6,
        "compiled host devshell should contain built-in moat, moat-ctl, and four explicit wrapper packages; actual: {compiled_packages:?}"
    );
    assert_eq!(
        &compiled_packages[..2],
        [
            string_field(built_ins, "moat"),
            string_field(built_ins, "moat-ctl")
        ],
        "compiled host devshell packages should start with built-in moat and moat-ctl; actual: {compiled_packages:?}"
    );
    let compiled_config = shell_export_json(&compiled_hook, "__NIX_MOAT_CTL_CONFIG");
    let compiled_host_bin_paths = string_list_field(
        compiled_config.as_object().unwrap_or_else(|| {
            panic!("control configuration should be a JSON object; actual: {compiled_config:?}")
        }),
        "hostBinPaths",
    );
    let expected_compiled_host_bin_paths: Vec<String> = compiled_packages
        .iter()
        .map(|package| package_bin_dir(package))
        .collect();
    assert_eq!(
        compiled_host_bin_paths, expected_compiled_host_bin_paths,
        "control configuration should carry the exact built-in package bin directories followed by explicit command wrapper package bin directories in declaration order; actual hook: {compiled_hook:?}"
    );
    let compiled_evaluated = evaluate_host_hook(&compiled_hook, emitted_path);
    assert_evaluated_host_hook_matches(
        &compiled_evaluated,
        &compiled_config,
        emitted_path,
        "compiled host shellHook",
    );
}

pub(super) fn verify_invalid_moat_arguments_fail_evaluation(project: &Path) {
    let _phase = Phase::new("verify_invalid_moat_arguments_fail_evaluation");
    let cases = [
        (
            "host packages",
            ".#invalidMkMoatArguments.x86_64-linux.hostPackages",
            "packages",
        ),
        (
            "host shellHook",
            ".#invalidMkMoatArguments.x86_64-linux.hostShellHook",
            "shellHook",
        ),
    ];
    let mut tasks = BoundedTasks::<Output>::new();
    for &(label, attribute, _argument) in &cases {
        tasks.push(move || {
            let _phase = Phase::new(format!("invalid_mk_moat_argument/{label}"));
            run_nix(project, &["eval", "--raw", attribute])
        });
    }
    for (&(label, _attribute, argument), output) in cases.iter().zip(tasks.run()) {
        assert!(
            !output.status.success(),
            "removed mkMoat argument ({label}) should fail evaluation; expected: failing status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        );
        let stderr = output_text(&output.stderr);
        assert!(
            stderr.contains("unexpected argument") && stderr.contains(argument),
            "removed mkMoat argument ({label}) should fail with an unexpected argument error naming {argument:?}; actual stderr: {stderr:?}"
        );
    }
}

fn assert_invalid_argument_fails(subject: &str, label: &str, expected: &str, output: &Output) {
    assert!(
        !output.status.success(),
        "{subject} ({label}) should fail evaluation; input: {label}; expected: failing status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );
    let stderr = output_text(&output.stderr);
    assert!(
        stderr.contains(expected),
        "{subject} ({label}) should fail with {expected:?}; input: {label}; expected stderr containing: {expected:?}; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains(&format!("{expected}.")),
        "{subject} ({label}) error message must not have a trailing period; input: {label}; expected no trailing period after: {expected:?}; actual stderr: {stderr:?}"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "table-driven invalid plain-string argument evaluation cases keep related assertions together"
)]
pub(super) fn verify_invalid_plain_string_arguments_fail_evaluation(project: &Path) {
    const LIST_DESCRIPTION: &str = "list of non-empty string without Nix string context";
    const STRING_DESCRIPTION: &str = "non-empty string without Nix string context";
    let _phase = Phase::new("verify_invalid_plain_string_arguments_fail_evaluation");
    let cases = [
        (
            "forwardEnv non-list",
            ".#invalidPlainStringArguments.x86_64-linux.forwardEnvNonList",
            "forwardEnv",
            LIST_DESCRIPTION,
        ),
        (
            "forwardEnv empty entry",
            ".#invalidPlainStringArguments.x86_64-linux.forwardEnvEmptyEntry",
            "forwardEnv",
            LIST_DESCRIPTION,
        ),
        (
            "forwardEnv whitespace entry",
            ".#invalidPlainStringArguments.x86_64-linux.forwardEnvWhitespaceEntry",
            "forwardEnv",
            LIST_DESCRIPTION,
        ),
        (
            "forwardEnv context entry",
            ".#invalidPlainStringArguments.x86_64-linux.forwardEnvContextEntry",
            "forwardEnv",
            LIST_DESCRIPTION,
        ),
        (
            "forwardEnv non-string entry",
            ".#invalidPlainStringArguments.x86_64-linux.forwardEnvNonStringEntry",
            "forwardEnv",
            LIST_DESCRIPTION,
        ),
        (
            "watchFiles non-list",
            ".#invalidPlainStringArguments.x86_64-linux.watchFilesNonList",
            "watchFiles",
            LIST_DESCRIPTION,
        ),
        (
            "watchFiles empty entry",
            ".#invalidPlainStringArguments.x86_64-linux.watchFilesEmptyEntry",
            "watchFiles",
            LIST_DESCRIPTION,
        ),
        (
            "watchFiles whitespace entry",
            ".#invalidPlainStringArguments.x86_64-linux.watchFilesWhitespaceEntry",
            "watchFiles",
            LIST_DESCRIPTION,
        ),
        (
            "watchFiles context entry",
            ".#invalidPlainStringArguments.x86_64-linux.watchFilesContextEntry",
            "watchFiles",
            LIST_DESCRIPTION,
        ),
        (
            "watchFiles non-string entry",
            ".#invalidPlainStringArguments.x86_64-linux.watchFilesNonStringEntry",
            "watchFiles",
            LIST_DESCRIPTION,
        ),
        (
            "moatDevShellName non-string",
            ".#invalidPlainStringArguments.x86_64-linux.moatDevShellNameNonString",
            "moatDevShellName",
            STRING_DESCRIPTION,
        ),
        (
            "moatDevShellName empty",
            ".#invalidPlainStringArguments.x86_64-linux.moatDevShellNameEmpty",
            "moatDevShellName",
            STRING_DESCRIPTION,
        ),
        (
            "moatDevShellName whitespace",
            ".#invalidPlainStringArguments.x86_64-linux.moatDevShellNameWhitespace",
            "moatDevShellName",
            STRING_DESCRIPTION,
        ),
        (
            "moatDevShellName context",
            ".#invalidPlainStringArguments.x86_64-linux.moatDevShellNameContext",
            "moatDevShellName",
            STRING_DESCRIPTION,
        ),
        (
            "podmanOptions non-list",
            ".#invalidPlainStringArguments.x86_64-linux.podmanOptionsNonList",
            "podmanOptions",
            LIST_DESCRIPTION,
        ),
        (
            "podmanOptions empty entry",
            ".#invalidPlainStringArguments.x86_64-linux.podmanOptionsEmptyEntry",
            "podmanOptions",
            LIST_DESCRIPTION,
        ),
        (
            "podmanOptions whitespace entry",
            ".#invalidPlainStringArguments.x86_64-linux.podmanOptionsWhitespaceEntry",
            "podmanOptions",
            LIST_DESCRIPTION,
        ),
        (
            "podmanOptions context entry",
            ".#invalidPlainStringArguments.x86_64-linux.podmanOptionsContextEntry",
            "podmanOptions",
            LIST_DESCRIPTION,
        ),
        (
            "podmanOptions non-string entry",
            ".#invalidPlainStringArguments.x86_64-linux.podmanOptionsNonStringEntry",
            "podmanOptions",
            LIST_DESCRIPTION,
        ),
    ];
    let mut tasks = BoundedTasks::<Output>::new();
    for &(label, attribute, _argument, _description) in &cases {
        tasks.push(move || {
            let _phase = Phase::new(format!("invalid_plain_string_argument/{label}"));
            run_nix(project, &["eval", "--raw", attribute])
        });
    }
    for (&(label, _attribute, argument, description), output) in cases.iter().zip(tasks.run()) {
        let expected = format!("nix-moat: invalid {argument}: expected {description}");
        assert_invalid_argument_fails("invalid plain-string argument", label, &expected, &output);
    }
}

fn eval_json_object(
    project: &Path,
    attribute: &str,
    success_message: &str,
    context: &str,
) -> serde_json::Map<String, Value> {
    let output = run_nix(project, &["eval", "--json", attribute]);
    assert_success(&output, success_message);
    let text = output_text(&output.stdout);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "{context} should return valid JSON; expected: JSON object; actual stdout: {text:?}; error: {error}"
        )
    });
    let Value::Object(object) = value else {
        panic!("{context} should return a JSON object; actual: {value:?}");
    };
    object
}

fn object_string_field(
    object: &serde_json::Map<String, Value>,
    key: &str,
    context: &str,
) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{context} should include string '{key}'; actual: {object:?}"))
        .to_owned()
}

pub(super) fn verify_plain_string_argument_validation_is_lazy(project: &Path) {
    let _phase = Phase::new("verify_plain_string_argument_validation_is_lazy");
    let context = "lazy invalid plain-string argument evaluation";
    let object = eval_json_object(
        project,
        ".#lazyInvalidPlainStringArguments.x86_64-linux",
        "evaluating an unrelated returned field should not force plain-string argument validation",
        context,
    );
    let image_tag = object_string_field(&object, "imageTag", context);
    let default_image_tag = object_string_field(&object, "defaultImageTag", context);
    assert!(
        !image_tag.is_empty(),
        "evaluating the moat image with invalid plain-string arguments should yield a non-empty image tag; expected: non-empty tag; actual: {image_tag:?}"
    );
    assert_eq!(
        image_tag, default_image_tag,
        "invalid plain-string arguments must not alter the moat image when an unrelated returned field is evaluated; expected image tag: {default_image_tag:?}; actual image tag: {image_tag:?}"
    );
}

pub(super) fn verify_log_level_configs(project: &Path) {
    let _phase = Phase::new("verify_log_level_configs");
    let output = run_nix(
        project,
        &["eval", "--json", ".#logLevelConfigs.x86_64-linux"],
    );
    assert_success(
        &output,
        "fixture logLevel control configurations should be evaluable",
    );
    let text = output_text(&output.stdout);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "fixture logLevel control configurations should be valid JSON; expected: JSON object; actual stdout: {text:?}; error: {error}"
        )
    });
    let Value::Object(configs) = value else {
        panic!(
            "fixture logLevel control configurations should be a JSON object; actual: {value:?}"
        );
    };
    let cases = [
        ("default", "info"),
        ("error", "error"),
        ("warning", "warning"),
        ("info", "info"),
    ];
    for (name, expected) in cases {
        let config = configs
            .get(name)
            .and_then(Value::as_object)
            .unwrap_or_else(|| {
                panic!(
                    "logLevel configuration '{name}' should be a JSON object; actual configs: {configs:?}"
                )
            });
        assert_eq!(
            config.get("logLevel").and_then(Value::as_str),
            Some(expected),
            "logLevel configuration '{name}' should preserve the canonical logLevel {expected:?}; actual config: {config:?}"
        );
    }
}

pub(super) fn verify_invalid_log_level_arguments_fail_evaluation(project: &Path) {
    let _phase = Phase::new("verify_invalid_log_level_arguments_fail_evaluation");
    let cases = [
        (
            "logLevel non-string",
            ".#invalidLogLevelArguments.x86_64-linux.nonString",
        ),
        (
            "logLevel null",
            ".#invalidLogLevelArguments.x86_64-linux.nullValue",
        ),
        (
            "logLevel list",
            ".#invalidLogLevelArguments.x86_64-linux.listValue",
        ),
        (
            "logLevel empty",
            ".#invalidLogLevelArguments.x86_64-linux.empty",
        ),
        (
            "logLevel uppercase",
            ".#invalidLogLevelArguments.x86_64-linux.uppercase",
        ),
        (
            "logLevel mixed case",
            ".#invalidLogLevelArguments.x86_64-linux.mixedCase",
        ),
        (
            "logLevel unsupported",
            ".#invalidLogLevelArguments.x86_64-linux.unsupported",
        ),
        (
            "logLevel leading whitespace",
            ".#invalidLogLevelArguments.x86_64-linux.leadingWhitespace",
        ),
        (
            "logLevel trailing whitespace",
            ".#invalidLogLevelArguments.x86_64-linux.trailingWhitespace",
        ),
        (
            "logLevel context",
            ".#invalidLogLevelArguments.x86_64-linux.context",
        ),
    ];
    let expected = "nix-moat: invalid logLevel: expected one of 'error', 'warning', or 'info' without Nix string context";
    let mut tasks = BoundedTasks::<Output>::new();
    for &(label, attribute) in &cases {
        tasks.push(move || {
            let _phase = Phase::new(format!("invalid_log_level_argument/{label}"));
            run_nix(project, &["eval", "--raw", attribute])
        });
    }
    for (&(label, _attribute), output) in cases.iter().zip(tasks.run()) {
        assert_invalid_argument_fails("invalid logLevel argument", label, expected, &output);
    }
}

pub(super) fn verify_log_level_validation_is_lazy(project: &Path) {
    let _phase = Phase::new("verify_log_level_validation_is_lazy");
    let context = "lazy invalid logLevel argument evaluation";
    let object = eval_json_object(
        project,
        ".#lazyInvalidLogLevelArguments.x86_64-linux",
        "evaluating an unrelated returned field should not force logLevel validation",
        context,
    );
    let image_tag = object_string_field(&object, "imageTag", context);
    let default_image_tag = object_string_field(&object, "defaultImageTag", context);
    assert!(
        !image_tag.is_empty(),
        "evaluating the moat image with an invalid logLevel should yield a non-empty image tag; expected: non-empty tag; actual: {image_tag:?}"
    );
    assert_eq!(
        image_tag, default_image_tag,
        "invalid logLevel must not alter the moat image when an unrelated returned field is evaluated; expected image tag: {default_image_tag:?}; actual image tag: {image_tag:?}"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "table-driven wrapper configuration checks keep related assertions together"
)]
pub(super) fn verify_command_wrapper_configs(project: &Path) {
    let _phase = Phase::new("verify_command_wrapper_configs");
    let output = run_nix(
        project,
        &["eval", "--json", ".#commandWrapperConfigs.x86_64-linux"],
    );
    assert_success(
        &output,
        "fixture command wrapper control configurations should be evaluable",
    );
    let text = output_text(&output.stdout);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "fixture command wrapper control configurations should be valid JSON; expected: JSON object; actual stdout: {text:?}; error: {error}"
        )
    });
    let Value::Object(configs) = value else {
        panic!(
            "fixture command wrapper control configurations should be a JSON object; actual: {value:?}"
        );
    };

    let default_fingerprint_inputs = configs
        .get("default")
        .and_then(Value::as_object)
        .unwrap_or_else(|| {
            panic!("default wrapper config should be an object; actual configs: {configs:?}")
        })
        .clone();
    let default_host_bin_paths = default_fingerprint_inputs
        .get("hostBinPaths")
        .and_then(Value::as_array)
        .unwrap_or_else(|| {
            panic!(
                "default control configuration should include hostBinPaths array; actual config: {default_fingerprint_inputs:?}"
            )
        })
        .clone();
    assert_eq!(
        default_host_bin_paths.len(),
        2,
        "default control configuration hostBinPaths should contain built-in moat and moat-ctl bin directories; actual: {default_host_bin_paths:?}"
    );
    assert!(
        !default_fingerprint_inputs.contains_key("commandWrappers")
            && !default_fingerprint_inputs.contains_key("moatClientPath"),
        "mkMoat control configuration must no longer emit command wrapper declarations or the moat client path; actual config: {default_fingerprint_inputs:?}"
    );
    let mut default_fingerprint_inputs_without_bins = default_fingerprint_inputs;
    default_fingerprint_inputs_without_bins.remove("hostBinPaths");
    for (name, config) in &configs {
        let Value::Object(config) = config else {
            panic!("wrapper config '{name}' should be a JSON object; actual: {config:?}");
        };
        let mut fingerprint_inputs = config.clone();
        let host_bin_paths = fingerprint_inputs
            .remove("hostBinPaths")
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_else(|| {
                panic!(
                    "wrapper config '{name}' should include hostBinPaths array; actual config: {config:?}"
                )
            });
        assert_eq!(
            fingerprint_inputs, default_fingerprint_inputs_without_bins,
            "commandWrappers configuration '{name}' must not alter control configuration fields used for fingerprints, labels, launcher configuration, or cache keys; expected unchanged inputs: {default_fingerprint_inputs_without_bins:?}; actual: {fingerprint_inputs:?}"
        );
        assert!(
            host_bin_paths.starts_with(default_host_bin_paths.as_slice()),
            "commandWrappers configuration '{name}' should place built-in package bin directories before explicit wrapper package bin directories; actual: {host_bin_paths:?}"
        );
        if matches!(name.as_str(), "default" | "package" | "splitPackage") {
            assert_eq!(
                host_bin_paths, default_host_bin_paths,
                "bare package commandWrappers configuration '{name}' should not add explicit wrapper bin directories; actual: {host_bin_paths:?}"
            );
        } else if name == "identicalWrappers" {
            assert_eq!(
                host_bin_paths.len(),
                default_host_bin_paths.len() + 2,
                "identical explicit command wrapper declarations must preserve both package bin directories; actual: {host_bin_paths:?}"
            );
            let first = &host_bin_paths[default_host_bin_paths.len()];
            let second = &host_bin_paths[default_host_bin_paths.len() + 1];
            assert_eq!(
                first, second,
                "identical explicit command wrapper declarations must preserve declaration-order duplicates; actual: {host_bin_paths:?}"
            );
            let first = first.as_str().unwrap_or_else(|| {
                panic!(
                    "identical explicit command wrapper bin directory should be a string; actual: {first:?}"
                )
            });
            assert!(
                first.starts_with("/nix/store/") && first.ends_with("/bin"),
                "identical explicit command wrapper bin directory should be a Nix store bin path; actual: {first:?}"
            );
        } else {
            assert!(
                host_bin_paths.len() > default_host_bin_paths.len(),
                "explicit commandWrappers configuration '{name}' should append explicit wrapper bin directories; actual: {host_bin_paths:?}"
            );
        }
    }

    verify_command_wrapper_package_paths(project);
}

fn verify_command_wrapper_package_paths(project: &Path) {
    let paths_output = run_nix(
        project,
        &[
            "eval",
            "--json",
            ".#commandWrapperPackagePaths.x86_64-linux",
        ],
    );
    assert_success(
        &paths_output,
        "fixture command wrapper package paths should be evaluable",
    );
    let paths_text = output_text(&paths_output.stdout);
    let paths: Value = serde_json::from_str(&paths_text).unwrap_or_else(|error| {
        panic!(
            "fixture command wrapper package paths should be valid JSON; expected: JSON object; actual stdout: {paths_text:?}; error: {error}"
        )
    });
    let Value::Object(paths) = paths else {
        panic!("fixture command wrapper package paths should be a JSON object; actual: {paths:?}");
    };
    let split_out = string_field(&paths, "splitOut");
    let split_bin = string_field(&paths, "splitBin");
    let split_drv = string_field(&paths, "splitDrv");
    let package_host_drv = string_field(&paths, "packageWrapperHostDrv");
    let split_host_drv = string_field(&paths, "splitPackageWrapperHostDrv");
    assert_ne!(
        split_out, split_bin,
        "fixture split package should have distinct out and bin outputs; input: fixture split package; expected: different output paths; actual out: {split_out:?}, bin: {split_bin:?}"
    );

    let package_requisites = nix_store_requisites(project, &package_host_drv);
    for package_drv in string_list_field(&paths, "packageWrapperPackageDrvs") {
        assert!(
            !package_requisites.lines().any(|line| line == package_drv),
            "a commandWrappers package derivation must not be added to the host devshell closure; unexpected package derivation: {package_drv:?}; host devshell drv: {package_host_drv:?}; requisites: {package_requisites:?}"
        );
    }

    let split_requisites = nix_store_requisites(project, &split_host_drv);
    for (label, path) in [
        ("out output", split_out.as_str()),
        ("bin output", split_bin.as_str()),
        ("derivation", split_drv.as_str()),
    ] {
        assert!(
            !split_requisites.lines().any(|line| line == path),
            "a split-package commandWrappers {label} must not be added to the host devshell closure; unexpected split package path: {path:?}; host devshell drv: {split_host_drv:?}; requisites: {split_requisites:?}"
        );
    }
}

fn shell_export_json(hook: &str, variable: &str) -> Value {
    let prefix = format!("export {variable}=");
    let line = hook
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("shell hook should export {variable}; actual hook: {hook:?}"));
    let quoted = line
        .strip_prefix(&prefix)
        .expect("matched prefix should strip");
    let inner = if let Some(stripped) = quoted.strip_prefix('\'') {
        stripped.strip_suffix('\'').unwrap_or_else(|| {
            panic!("shell export for {variable} should be single-quoted; actual line: {line:?}")
        })
    } else {
        quoted
    };
    let unescaped = inner.replace("'\\''", "'");
    serde_json::from_str(&unescaped).unwrap_or_else(|error| {
        panic!(
            "shell export for {variable} should be a JSON value; actual value: {unescaped:?}; error: {error}"
        )
    })
}

fn shell_json_array_export(hook: &str, variable: &str) -> Vec<String> {
    let value = shell_export_json(hook, variable);
    let Value::Array(values) = value else {
        panic!(
            "shell export for {variable} should be a JSON string array; actual value: {value:?}"
        );
    };
    values
        .into_iter()
        .map(|value| match value {
            Value::String(text) => text,
            other => {
                panic!(
                    "shell export for {variable} should be a JSON string array; actual entry: {other:?}"
                )
            }
        })
        .collect()
}

#[expect(
    clippy::too_many_lines,
    reason = "package compilation, hook exports, and fragment ordering assertions stay together in one evaluation check"
)]
pub(super) fn verify_command_wrapper_compilation(project: &Path) {
    let _phase = Phase::new("verify_command_wrapper_compilation");
    let output = run_nix(
        project,
        &["eval", "--json", ".#commandWrapperCompilation.x86_64-linux"],
    );
    assert_success(
        &output,
        "fixture command wrapper compilation values should be evaluable",
    );
    let text = output_text(&output.stdout);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "fixture command wrapper compilation values should be valid JSON; expected: JSON object; actual stdout: {text:?}; error: {error}"
        )
    });
    let Value::Object(compilation) = value else {
        panic!(
            "fixture command wrapper compilation values should be a JSON object; actual: {value:?}"
        );
    };
    let built_ins = borrowed_object(&compilation, "builtInPackagePaths");
    let moat_package = string_field(built_ins, "moat");
    let moat_ctl_package = string_field(built_ins, "moat-ctl");
    let built_in_packages = vec![moat_package, moat_ctl_package];

    let expected_packages = borrowed_object(&compilation, "expectedPackagePaths");
    let fixture_moat = string_field(expected_packages, "fixtureMoat");
    let fixture_argument = string_field(expected_packages, "fixtureArgument");
    let fixture_exit = string_field(expected_packages, "fixtureExit");
    let fixture_inventory = string_field(expected_packages, "fixtureInventory");
    let fixture_invalid_name = string_field(expected_packages, "fixtureInvalidName");
    let fixture_reserved_runtime = string_field(expected_packages, "fixtureReservedRuntime");
    let fixture_split_out = string_field(expected_packages, "fixtureSplitOut");
    let fixture_split_bin = string_field(expected_packages, "fixtureSplitBin");
    let fixture_options = string_field(expected_packages, "fixtureOptions");
    let fixture_alternate = string_field(expected_packages, "fixtureAlternate");
    let project_moat = string_field(expected_packages, "projectMoat");
    let hello = string_field(expected_packages, "hello");

    assert!(
        string_list_field(&compilation, "defaultMoatPackages").is_empty(),
        "moatDevShell.packages should be empty when no wrapper packages are contributed; actual: {:?}",
        string_list_field(&compilation, "defaultMoatPackages")
    );
    let default_hook = string_field(&compilation, "defaultMoatShellHook");
    assert_eq!(
        shell_json_array_export(&default_hook, "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        Vec::<String>::new(),
        "default moatDevShell.shellHook should export [] for its package contract; actual hook: {default_hook:?}"
    );

    assert_eq!(
        string_list_field(&compilation, "packageOnlyHostPackages"),
        built_in_packages,
        "bare commandWrappers package derivations should not add explicit host wrapper packages"
    );
    let package_only_expected = vec![
        fixture_moat.clone(),
        fixture_argument.clone(),
        fixture_exit.clone(),
        fixture_options.clone(),
        fixture_inventory,
        fixture_invalid_name,
        fixture_reserved_runtime,
    ];
    assert_eq!(
        string_list_field(&compilation, "packageOnlyMoatPackages"),
        package_only_expected,
        "bare commandWrappers package derivations should contribute their deduplicated bin outputs to moatDevShell.packages in declaration order"
    );
    let package_only_hook = string_field(&compilation, "packageOnlyMoatShellHook");
    assert_eq!(
        shell_json_array_export(&package_only_hook, "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        package_only_expected,
        "moatDevShell.shellHook should export contributed package bin outputs as a JSON array; actual hook: {package_only_hook:?}"
    );
    let mut expected_composed_moat_packages = package_only_expected.clone();
    expected_composed_moat_packages.push(project_moat);
    assert_eq!(
        string_list_field(&compilation, "composedMoatPackages"),
        expected_composed_moat_packages,
        "composed moat devshell should include moatDevShell fragment packages followed by project moat devshell packages"
    );
    let composed_moat_hook = string_field(&compilation, "composedMoatShellHook");
    assert_eq!(
        shell_json_array_export(&composed_moat_hook, "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        package_only_expected,
        "composed moat devshell should retain the fragment's __NIX_MOAT_COMMAND_WRAPPER_PACKAGES contract; actual hook: {composed_moat_hook:?}"
    );
    let composed_moat_drv = string_field(&compilation, "composedMoatDevShellDrv");
    let composed_requisites = nix_store_requisites(project, &composed_moat_drv);
    for package_drv in string_list_field(&compilation, "composedMoatPackageDrvs") {
        assert!(
            composed_requisites.lines().any(|line| line == package_drv),
            "every contributed commandWrappers package should be reachable from the composed moat devshell closure; missing package derivation: {package_drv:?}; moat devshell drv: {composed_moat_drv:?}; requisites: {composed_requisites:?}"
        );
    }

    assert_ne!(
        fixture_split_out, fixture_split_bin,
        "fixture split package should have distinct out and bin outputs"
    );
    assert_eq!(
        string_list_field(&compilation, "splitHostPackages"),
        built_in_packages,
        "split-output bare commandWrappers package derivation should not add an explicit host wrapper package"
    );
    assert_eq!(
        string_list_field(&compilation, "splitMoatPackages"),
        vec![fixture_split_bin.clone()],
        "split-output commandWrappers package derivation should contribute its bin output rather than its default output"
    );
    let split_hook = string_field(&compilation, "splitMoatShellHook");
    assert_eq!(
        shell_json_array_export(&split_hook, "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        vec![fixture_split_bin.clone()],
        "split-output package contribution should be exported through __NIX_MOAT_COMMAND_WRAPPER_PACKAGES; actual hook: {split_hook:?}"
    );

    let compiled_expected = vec![
        fixture_moat,
        hello,
        fixture_argument.clone(),
        fixture_exit,
        fixture_split_bin,
    ];
    assert_eq!(
        string_list_field(&compilation, "compiledMoatPackages"),
        compiled_expected,
        "compiled commandWrappers should contribute explicit, default, duplicate-named, deduplicated, and split bin packages to moatDevShell.packages in first-declaration order"
    );
    let compiled_hook = string_field(&compilation, "compiledMoatShellHook");
    assert_eq!(
        shell_json_array_export(&compiled_hook, "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        compiled_expected,
        "moatDevShell.shellHook should export the deduplicated contributed package bin paths in declaration order; actual hook: {compiled_hook:?}"
    );

    let compiled_host_packages = string_list_field(&compilation, "compiledHostPackages");
    assert_eq!(
        compiled_host_packages.len(),
        6,
        "compiled hostDevShell.packages should contain built-in moat and moat-ctl followed by four explicit wrapper packages; actual: {compiled_host_packages:?}"
    );
    assert_eq!(
        &compiled_host_packages[..2],
        built_in_packages.as_slice(),
        "hostDevShell.packages should place built-in moat and moat-ctl before explicit wrapper packages; actual: {compiled_host_packages:?}"
    );
    let wrapper_paths = &compiled_host_packages[2..];
    for path in wrapper_paths {
        assert!(
            path.starts_with("/nix/store/")
                && !built_in_packages.iter().any(|builtin| builtin == path),
            "explicit wrapper package should be a separate Nix store package after built-ins; actual path: {path:?}; built-ins: {built_in_packages:?}"
        );
    }
    assert_ne!(
        wrapper_paths[1], wrapper_paths[2],
        "duplicate explicit wrapper names should emit both packages in declaration order"
    );
    assert_eq!(
        string_list_field(&compilation, "compiledHostWrapperNames"),
        vec!["hello", "pytest", "pytest", "shorthand"],
        "explicit wrappers should be named from the command basename default or explicit name in declaration order"
    );
    let scripts = string_list_field(&compilation, "compiledHostWrapperScripts");
    assert_eq!(
        scripts.len(),
        4,
        "compiled fixture should expose four explicit wrapper scripts; actual: {scripts:?}"
    );
    for script in &scripts {
        assert!(
            script.starts_with("#!"),
            "explicit wrapper should be a writeShellScriptBin-shaped package with a shebang; actual script: {script:?}"
        );
    }
    let hello_suffix = "exec moat 'hello' \"$@\"\n";
    assert!(
        scripts[0].ends_with(hello_suffix),
        "default-package explicit wrapper should execute moat from PATH with the single-token command and forwarded arguments; expected suffix: {hello_suffix:?}; actual script: {:?}",
        scripts[0]
    );
    let pytest_suffix =
        "exec moat '--cwd' '/work dir' '-e' 'X=it'\\''s' 'python3' '-m' 'pytest' \"$@\"\n";
    assert!(
        scripts[1].ends_with(pytest_suffix),
        "explicit wrapper should shell-quote options and fixed command tokens before forwarding arguments; expected suffix: {pytest_suffix:?}; actual script: {:?}",
        scripts[1]
    );
    assert!(
        scripts[2].ends_with(hello_suffix),
        "duplicate explicit wrapper package should retain its own declaration-order script; expected suffix: {hello_suffix:?}; actual script: {:?}",
        scripts[2]
    );
    let shorthand_suffix = "exec moat 'python -m pytest' \"$@\"\n";
    assert!(
        scripts[3].ends_with(shorthand_suffix),
        "string shorthand command should remain one quoted argv token without shell word splitting; expected suffix: {shorthand_suffix:?}; actual script: {:?}",
        scripts[3]
    );

    let changed_expected = vec![fixture_alternate, fixture_argument, fixture_options];
    assert_eq!(
        string_list_field(&compilation, "changedMoatPackages"),
        changed_expected,
        "changing commandWrappers should contribute packages in first-declaration order with duplicate package contributions removed"
    );
    let changed_hook = string_field(&compilation, "changedMoatShellHook");
    assert_eq!(
        shell_json_array_export(&changed_hook, "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        changed_expected,
        "changed declaration order should be reflected in __NIX_MOAT_COMMAND_WRAPPER_PACKAGES; actual hook: {changed_hook:?}"
    );
    assert_eq!(
        string_list_field(&compilation, "changedHostWrapperNames"),
        vec![
            "moat-e2e-moat-tool",
            "moat-e2e-alt-tool",
            "moat-e2e-args-tool",
            "moat-e2e-options-wrapper"
        ],
        "explicit wrapper packages should be emitted in commandWrappers declaration order"
    );
    let changed_scripts = string_list_field(&compilation, "changedHostWrapperScripts");
    assert_eq!(
        changed_scripts.len(),
        4,
        "changed fixture should expose four explicit wrapper scripts; actual: {changed_scripts:?}"
    );
    let changed_options_suffix = "exec moat '--cwd' '/tmp' '-e' 'MOAT_E2E_WRAPPER_ENV=after-change' 'moat-e2e-options-tool' \"$@\"\n";
    assert!(
        changed_scripts[3].ends_with(changed_options_suffix),
        "changed explicit options wrapper should reflect the new options and command; expected suffix: {changed_options_suffix:?}; actual script: {:?}",
        changed_scripts[3]
    );
}

fn string_field(object: &serde_json::Map<String, Value>, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            panic!(
                "fixture command wrapper package paths should include string '{key}'; actual: {object:?}"
            )
        })
        .to_owned()
}

fn string_list_field(object: &serde_json::Map<String, Value>, key: &str) -> Vec<String> {
    object
        .get(key)
        .and_then(Value::as_array)
        .unwrap_or_else(|| {
            panic!(
                "fixture command wrapper package paths should include array '{key}'; actual: {object:?}"
            )
        })
        .iter()
        .map(|value| {
            value.as_str().unwrap_or_else(|| {
                panic!(
                    "fixture command wrapper package paths array '{key}' should contain strings; actual: {value:?}"
                )
            }).to_owned()
        })
        .collect()
}

fn nix_store_requisites(project: &Path, path: &str) -> String {
    let output = Command::new("nix-store")
        .current_dir(project)
        .args(["--query", "--requisites", path])
        .output()
        .unwrap_or_else(|error| {
            panic!("failed to run `nix-store --query --requisites {path}`: {error}")
        });
    assert_success(
        &output,
        &format!(
            "querying nix-store requisites for host devshell derivation {path:?} should succeed"
        ),
    );
    output_text(&output.stdout)
}

const FIRST_COMMAND_ERROR: &str = "commandWrappers[0].command: expected non-empty string without Nix string context or non-empty (list of non-empty string without Nix string context)";

#[expect(
    clippy::too_many_lines,
    reason = "table-driven invalid command wrapper evaluation cases keep related assertions together"
)]
fn invalid_command_wrapper_cases() -> [(&'static str, &'static str, &'static str); 33] {
    [
        (
            "non-list",
            ".#invalidCommandWrappers.x86_64-linux.nonList",
            "commandWrappers: expected list of (derivation or explicit wrapper spec attrset)",
        ),
        (
            "non-spec entry",
            ".#invalidCommandWrappers.x86_64-linux.nonSpecEntry",
            "commandWrappers[0]: expected derivation or explicit wrapper spec attrset",
        ),
        (
            "second entry command type",
            ".#invalidCommandWrappers.x86_64-linux.secondEntryCommandType",
            "commandWrappers[1].command: expected non-empty string without Nix string context or non-empty (list of non-empty string without Nix string context)",
        ),
        (
            "unknown field",
            ".#invalidCommandWrappers.x86_64-linux.unknownField",
            "commandWrappers[0]: unknown field 'extra'",
        ),
        (
            "unknown field with single quote",
            ".#invalidCommandWrappers.x86_64-linux.unknownFieldWithSingleQuote",
            "commandWrappers[0]: unknown field \"it's\"",
        ),
        (
            "missing command",
            ".#invalidCommandWrappers.x86_64-linux.missingCommand",
            "commandWrappers[0]: missing required field 'command'",
        ),
        (
            "empty command",
            ".#invalidCommandWrappers.x86_64-linux.emptyCommand",
            FIRST_COMMAND_ERROR,
        ),
        (
            "whitespace command",
            ".#invalidCommandWrappers.x86_64-linux.whitespaceCommand",
            FIRST_COMMAND_ERROR,
        ),
        (
            "empty list command",
            ".#invalidCommandWrappers.x86_64-linux.emptyListCommand",
            FIRST_COMMAND_ERROR,
        ),
        (
            "empty list command token",
            ".#invalidCommandWrappers.x86_64-linux.emptyListCommandToken",
            FIRST_COMMAND_ERROR,
        ),
        (
            "whitespace list command token",
            ".#invalidCommandWrappers.x86_64-linux.whitespaceListCommandToken",
            FIRST_COMMAND_ERROR,
        ),
        (
            "wrong command type",
            ".#invalidCommandWrappers.x86_64-linux.wrongCommandType",
            FIRST_COMMAND_ERROR,
        ),
        (
            "wrong command list token type",
            ".#invalidCommandWrappers.x86_64-linux.wrongCommandListTokenType",
            FIRST_COMMAND_ERROR,
        ),
        (
            "invalid derived name",
            ".#invalidCommandWrappers.x86_64-linux.invalidDerivedName",
            "commandWrappers[0]: derived wrapper name 'not a command': must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'; set an explicit valid 'name'",
        ),
        (
            "invalid derived list name",
            ".#invalidCommandWrappers.x86_64-linux.invalidDerivedListName",
            "commandWrappers[0]: derived wrapper name 'not a command': must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'; set an explicit valid 'name'",
        ),
        (
            "context command",
            ".#invalidCommandWrappers.x86_64-linux.contextCommand",
            FIRST_COMMAND_ERROR,
        ),
        (
            "context list command token",
            ".#invalidCommandWrappers.x86_64-linux.contextListCommand",
            FIRST_COMMAND_ERROR,
        ),
        (
            "empty option",
            ".#invalidCommandWrappers.x86_64-linux.emptyOption",
            "commandWrappers[0].options: expected list of non-empty string without Nix string context",
        ),
        (
            "whitespace option",
            ".#invalidCommandWrappers.x86_64-linux.whitespaceOption",
            "commandWrappers[0].options: expected list of non-empty string without Nix string context",
        ),
        (
            "wrong options type",
            ".#invalidCommandWrappers.x86_64-linux.wrongOptionsType",
            "commandWrappers[0].options: expected list of non-empty string without Nix string context",
        ),
        (
            "wrong option token type",
            ".#invalidCommandWrappers.x86_64-linux.wrongOptionTokenType",
            "commandWrappers[0].options: expected list of non-empty string without Nix string context",
        ),
        (
            "context option",
            ".#invalidCommandWrappers.x86_64-linux.contextOption",
            "commandWrappers[0].options: expected list of non-empty string without Nix string context",
        ),
        (
            "wrong name type",
            ".#invalidCommandWrappers.x86_64-linux.wrongNameType",
            "commandWrappers[0].name: expected non-empty string without Nix string context matching the pattern '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "empty name",
            ".#invalidCommandWrappers.x86_64-linux.emptyName",
            "commandWrappers[0].name: expected non-empty string without Nix string context matching the pattern '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "whitespace name",
            ".#invalidCommandWrappers.x86_64-linux.whitespaceName",
            "commandWrappers[0].name: expected non-empty string without Nix string context matching the pattern '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "invalid explicit name",
            ".#invalidCommandWrappers.x86_64-linux.invalidExplicitName",
            "commandWrappers[0].name: expected non-empty string without Nix string context matching the pattern '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "invalid explicit name with single quote",
            ".#invalidCommandWrappers.x86_64-linux.invalidExplicitNameWithSingleQuote",
            "commandWrappers[0].name: expected non-empty string without Nix string context matching the pattern '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "context name",
            ".#invalidCommandWrappers.x86_64-linux.contextName",
            "commandWrappers[0].name: expected non-empty string without Nix string context matching the pattern '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "null explicit package",
            ".#invalidCommandWrappers.x86_64-linux.explicitPackageNull",
            "commandWrappers[0].package: expected derivation",
        ),
        (
            "string explicit package",
            ".#invalidCommandWrappers.x86_64-linux.explicitPackageString",
            "commandWrappers[0].package: expected derivation",
        ),
        (
            "attrset explicit package",
            ".#invalidCommandWrappers.x86_64-linux.explicitPackageAttrset",
            "commandWrappers[0].package: expected derivation",
        ),
        (
            "missing default package",
            ".#invalidCommandWrappers.x86_64-linux.missingDefaultPackage",
            "commandWrappers[0]: default package 'nix-moat-e2e-missing-package' does not exist in nixpkgs; set an explicit 'package'",
        ),
        (
            "non-derivation default package",
            ".#invalidCommandWrappers.x86_64-linux.nonDerivationDefaultPackage",
            "commandWrappers[0]: default package 'lib' is not a derivation; set an explicit 'package'",
        ),
    ]
}

pub(super) fn verify_invalid_command_wrappers_fail_evaluation(project: &Path) {
    let _phase = Phase::new("verify_invalid_command_wrappers_fail_evaluation");
    let cases = invalid_command_wrapper_cases();
    let mut tasks = BoundedTasks::<Output>::new();
    for &(label, attribute, _expected) in &cases {
        tasks.push(move || {
            let _phase = Phase::new(format!("invalid_command_wrapper/{label}"));
            run_nix(project, &["eval", "--raw", attribute])
        });
    }
    for (&(label, _attribute, expected), output) in cases.iter().zip(tasks.run()) {
        assert!(
            !output.status.success(),
            "invalid commandWrappers ({label}) should fail evaluation; input: {label}; expected: failing status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        );
        let stderr = output_text(&output.stderr);
        assert!(
            stderr.contains("nix-moat: invalid ") && stderr.contains(expected),
            "invalid commandWrappers ({label}) should fail with a nix-moat invalid error containing {expected:?}; actual stderr: {stderr:?}"
        );
    }
}

pub(super) fn verify_invalid_image_values_fail_evaluation(project: &Path) {
    let _phase = Phase::new("verify_invalid_image_values_fail_evaluation");
    let expected =
        "nix-moat: invalid image: expected Nix derivation or path to a single-image Docker archive";
    let cases = [
        (
            "registry reference string",
            ".#invalidImages.x86_64-linux.registryReference",
        ),
        (
            "absolute path string",
            ".#invalidImages.x86_64-linux.absolutePathString",
        ),
        (
            "store-path string",
            ".#invalidImages.x86_64-linux.storePathString",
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
        assert_invalid_argument_fails("invalid image value", label, expected, &output);
    }
}

pub(super) fn verify_invalid_image_validation_is_lazy(project: &Path) {
    let _phase = Phase::new("verify_invalid_image_validation_is_lazy");
    let context = "lazy invalid image argument evaluation";
    let object = eval_json_object(
        project,
        ".#lazyInvalidImageArguments.x86_64-linux",
        "evaluating an unrelated returned field should not force image validation",
        context,
    );
    let shell_hook = object_string_field(&object, "moatDevShellShellHook", context);
    let default_shell_hook = object_string_field(&object, "defaultMoatDevShellShellHook", context);
    assert_eq!(
        shell_hook, default_shell_hook,
        "invalid image arguments must not alter the moat devshell when an unrelated returned field is evaluated; expected shell hook: {default_shell_hook:?}; actual shell hook: {shell_hook:?}"
    );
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

pub(super) fn materialize_and_evaluate_base_path(project: &Path, base_image_path: &str) -> String {
    let _phase = Phase::new("materialize_base_image_path");
    let archive_path = project.join("base-image.tar");
    fs::copy(base_image_path, &archive_path).unwrap_or_else(|error| {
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
