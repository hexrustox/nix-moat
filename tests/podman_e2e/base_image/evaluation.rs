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
    BoundedTasks, Phase, assert_success, build_package_images, output_text, sha256_hex,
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

    let host_hook = string_field(&fragments, "hostDevShellShellHook");
    for marker in [
        "export NIX_MOAT_CTL_CONFIG=",
        "export NIX_MOAT_CLIENT_CONFIG=",
        "moat-ctl shell-hook",
    ] {
        assert!(
            host_hook.contains(marker),
            "hostDevShell.shellHook should contain nix-moat's managed host setup marker {marker:?}; actual hook: {host_hook:?}"
        );
    }
    let moat_hook = string_field(&fragments, "moatDevShellShellHook");
    assert_eq!(
        shell_json_array_export(&moat_hook, "NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        Vec::<String>::new(),
        "moatDevShell.shellHook should export an empty NIX_MOAT_COMMAND_WRAPPER_PACKAGES JSON array even when no packages are contributed; actual hook: {moat_hook:?}"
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
    let composed_hook = string_field(&fragments, "composedHostDevShellShellHook");
    let expected_composed_hook = format!("{host_hook}\n{extra_hook}");
    assert_eq!(
        composed_hook, expected_composed_hook,
        "composed host devshell shellHook should append the project hook after the managed host hook; expected: {expected_composed_hook:?}; actual: {composed_hook:?}"
    );
    assert!(
        !host_hook.contains(&extra_hook),
        "hostDevShell.shellHook should contain only managed host setup, not project hook {extra_hook:?}; actual hook: {host_hook:?}"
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

pub(super) fn verify_command_wrapper_configs(
    project: &Path,
    fixture_moat_package_paths: &[String],
) {
    let _phase = Phase::new("verify_command_wrapper_configs");
    let output = run_nix(
        project,
        &["eval", "--json", ".#commandWrapperConfigs.x86_64-linux"],
    );
    assert_success(
        &output,
        "fixture command wrapper lifecycle configurations should be evaluable",
    );
    let text = output_text(&output.stdout);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "fixture command wrapper lifecycle configurations should be valid JSON; expected: JSON object; actual stdout: {text:?}; error: {error}"
        )
    });
    let Value::Object(configs) = value else {
        panic!(
            "fixture command wrapper lifecycle configurations should be a JSON object; actual: {value:?}"
        );
    };

    let mut default_fingerprint_inputs = configs
        .get("default")
        .and_then(Value::as_object)
        .unwrap_or_else(|| {
            panic!("default wrapper config should be an object; actual configs: {configs:?}")
        })
        .clone();
    default_fingerprint_inputs.remove("commandWrappers");
    for (name, config) in &configs {
        let Value::Object(config) = config else {
            panic!("wrapper config '{name}' should be a JSON object; actual: {config:?}");
        };
        let mut fingerprint_inputs = config.clone();
        fingerprint_inputs.remove("commandWrappers");
        assert_eq!(
            fingerprint_inputs, default_fingerprint_inputs,
            "commandWrappers configuration '{name}' must not alter lifecycle fields used for fingerprints, labels, launcher configuration, or cache keys; expected unchanged inputs: {default_fingerprint_inputs:?}; actual: {fingerprint_inputs:?}"
        );
    }

    let default = wrapper_config(&configs, "default");
    let client_path = default
        .get("moatClientPath")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            panic!(
                "default command wrapper lifecycle configuration should include a string moatClientPath; actual config: {default:?}"
            )
        });
    assert!(
        client_path.starts_with("/nix/store/") && client_path.ends_with("/bin/moat"),
        "default command wrapper lifecycle configuration should carry the absolute built moat client path; expected prefix '/nix/store/' and suffix '/bin/moat'; actual moatClientPath: {client_path:?}"
    );
    assert_eq!(
        default.get("commandWrappers"),
        Some(&Value::Array(Vec::new())),
        "default commandWrappers should normalize to an empty JSON array; actual config: {default:?}"
    );

    let explicit = wrapper_config(&configs, "explicit");
    assert_eq!(
        explicit.get("moatClientPath"),
        default.get("moatClientPath"),
        "explicit command wrapper configuration should carry the same moat client path"
    );
    assert_eq!(
        explicit.get("commandWrappers"),
        Some(&serde_json::json!([{
            "kind": "spec",
            "name": "cargo",
            "command": ["cargo"],
            "options": []
        }])),
        "a single-string explicit command should normalize to a tagged spec with basename name, single-token command array, and default empty options"
    );

    let absolute = wrapper_config(&configs, "absoluteCommand");
    assert_eq!(
        absolute.get("commandWrappers"),
        Some(&serde_json::json!([{
            "kind": "spec",
            "name": "cargo",
            "command": ["/usr/bin/cargo"],
            "options": []
        }])),
        "an explicit absolute command path should keep its command token verbatim and default its name from the basename"
    );
    let expected_package_path = fixture_moat_package_paths
        .first()
        .unwrap_or_else(|| panic!("fixture moat package paths should contain the fixture package"));
    verify_extended_spec_configs(&configs, expected_package_path);

    let package = wrapper_config(&configs, "package");
    assert_eq!(
        package.get("commandWrappers"),
        Some(&serde_json::json!([{
            "kind": "package",
            "storePath": expected_package_path
        }])),
        "a derivation commandWrappers entry should normalize to a tagged package entry carrying its plain bin output store path; expected package path: {expected_package_path:?}"
    );

    verify_command_wrapper_package_paths(project, &configs, expected_package_path);
}

fn verify_command_wrapper_package_paths(
    project: &Path,
    configs: &serde_json::Map<String, Value>,
    expected_package_path: &str,
) {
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
    let split_package = wrapper_config(configs, "splitPackage");
    assert_eq!(
        split_package.get("commandWrappers"),
        Some(&serde_json::json!([{
            "kind": "package",
            "storePath": split_bin
        }])),
        "a derivation with split outputs should resolve its bin output through nixpkgs bin-output lookup; expected bin output: {split_bin:?}; actual config: {split_package:?}"
    );

    let package_requisites = nix_store_requisites(project, &package_host_drv);
    assert!(
        !package_requisites
            .lines()
            .any(|line| line == expected_package_path),
        "a commandWrappers package output must not be added to the host devshell closure; unexpected package output: {expected_package_path:?}; host devshell drv: {package_host_drv:?}; requisites: {package_requisites:?}"
    );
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

fn shell_json_array_export(hook: &str, variable: &str) -> Vec<String> {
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
            "shell export for {variable} should be a JSON string array; actual value: {unescaped:?}; error: {error}"
        )
    })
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
    let fixture_split_out = string_field(expected_packages, "fixtureSplitOut");
    let fixture_split_bin = string_field(expected_packages, "fixtureSplitBin");
    let fixture_options = string_field(expected_packages, "fixtureOptions");
    let hello = string_field(expected_packages, "hello");

    assert!(
        string_list_field(&compilation, "defaultMoatPackages").is_empty(),
        "moatDevShell.packages should be empty when no wrapper packages are contributed; actual: {:?}",
        string_list_field(&compilation, "defaultMoatPackages")
    );
    let default_hook = string_field(&compilation, "defaultMoatShellHook");
    assert_eq!(
        shell_json_array_export(&default_hook, "NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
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
        fixture_exit,
        fixture_inventory,
    ];
    assert_eq!(
        string_list_field(&compilation, "packageOnlyMoatPackages"),
        package_only_expected,
        "bare commandWrappers package derivations should contribute their deduplicated bin outputs to moatDevShell.packages in declaration order"
    );
    let package_only_hook = string_field(&compilation, "packageOnlyMoatShellHook");
    assert_eq!(
        shell_json_array_export(&package_only_hook, "NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        package_only_expected,
        "moatDevShell.shellHook should export contributed package bin outputs as a JSON array; actual hook: {package_only_hook:?}"
    );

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
        shell_json_array_export(&split_hook, "NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        vec![fixture_split_bin.clone()],
        "split-output package contribution should be exported through NIX_MOAT_COMMAND_WRAPPER_PACKAGES; actual hook: {split_hook:?}"
    );

    let compiled_expected = vec![
        fixture_moat.clone(),
        hello,
        fixture_argument.clone(),
        fixture_split_bin,
    ];
    assert_eq!(
        string_list_field(&compilation, "compiledMoatPackages"),
        compiled_expected,
        "compiled commandWrappers should contribute explicit, default, deduplicated, and split bin packages to moatDevShell.packages in first-declaration order"
    );
    let compiled_hook = string_field(&compilation, "compiledMoatShellHook");
    assert_eq!(
        shell_json_array_export(&compiled_hook, "NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        compiled_expected,
        "moatDevShell.shellHook should export the deduplicated contributed package bin paths in declaration order; actual hook: {compiled_hook:?}"
    );

    let compiled_host_packages = string_list_field(&compilation, "compiledHostPackages");
    assert_eq!(
        compiled_host_packages.len(),
        5,
        "compiled hostDevShell.packages should contain built-in moat and moat-ctl followed by three explicit wrapper packages; actual: {compiled_host_packages:?}"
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
        vec!["hello", "pytest", "pytest"],
        "explicit wrappers should be named from the command basename default or explicit name in declaration order"
    );
    let scripts = string_list_field(&compilation, "compiledHostWrapperScripts");
    assert_eq!(
        scripts.len(),
        3,
        "compiled fixture should expose three explicit wrapper scripts; actual: {scripts:?}"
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

    let changed_expected = vec![fixture_moat, fixture_argument, fixture_options];
    assert_eq!(
        string_list_field(&compilation, "changedMoatPackages"),
        changed_expected,
        "changing commandWrappers should contribute packages in first-declaration order with duplicate package contributions removed"
    );
    let changed_hook = string_field(&compilation, "changedMoatShellHook");
    assert_eq!(
        shell_json_array_export(&changed_hook, "NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        changed_expected,
        "changed declaration order should be reflected in NIX_MOAT_COMMAND_WRAPPER_PACKAGES; actual hook: {changed_hook:?}"
    );
    assert_eq!(
        string_list_field(&compilation, "changedHostWrapperNames"),
        vec![
            "moat-e2e-moat-tool",
            "moat-e2e-alt-tool",
            "moat-e2e-args-tool",
            "moat-e2e-options-tool"
        ],
        "explicit wrapper packages should be emitted in commandWrappers declaration order"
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

#[expect(
    clippy::too_many_lines,
    reason = "table-like assertions for each fixture wrapper configuration shape keep expected JSON together"
)]
fn verify_extended_spec_configs(
    configs: &serde_json::Map<String, Value>,
    expected_package_path: &str,
) {
    let list_command = wrapper_config(configs, "listCommand");
    assert_eq!(
        list_command.get("commandWrappers"),
        Some(&serde_json::json!([{
            "kind": "spec",
            "name": "python3",
            "command": ["/usr/bin/python3", "-m", "pytest"],
            "options": []
        }])),
        "a command token list should normalize to a token array, preserve token order, and derive its name from the first token basename"
    );

    let explicit_name_and_options = wrapper_config(configs, "explicitNameAndOptions");
    assert_eq!(
        explicit_name_and_options.get("commandWrappers"),
        Some(&serde_json::json!([{
            "kind": "spec",
            "name": "pytest",
            "command": ["python -m pytest"],
            "options": ["--cwd", "/work dir", "-e", "X=it's"]
        }])),
        "an explicit name should override the invalid command-derived name and options should preserve their exact token order"
    );

    let multiple_specs = wrapper_config(configs, "multipleSpecs");
    assert_eq!(
        multiple_specs.get("commandWrappers"),
        Some(&serde_json::json!([
            {
                "kind": "spec",
                "name": "first",
                "command": ["first"],
                "options": ["--cwd", "."]
            },
            {
                "kind": "spec",
                "name": "second",
                "command": ["second", "--flag"],
                "options": []
            }
        ])),
        "multiple explicit specs should normalize in declaration order with default empty options"
    );

    let mixed = wrapper_config(configs, "mixed");
    assert_eq!(
        mixed.get("commandWrappers"),
        Some(&serde_json::json!([
            {
                "kind": "spec",
                "name": "before",
                "command": ["before"],
                "options": ["--cwd", "."]
            },
            {
                "kind": "package",
                "storePath": expected_package_path
            },
            {
                "kind": "spec",
                "name": "after",
                "command": ["python", "-m", "pytest"],
                "options": []
            }
        ])),
        "mixed explicit and package entries should preserve declaration order; expected package path: {expected_package_path:?}"
    );

    let duplicates = wrapper_config(configs, "duplicates");
    assert_eq!(
        duplicates.get("commandWrappers"),
        Some(&serde_json::json!([
            {
                "kind": "spec",
                "name": "shared",
                "command": ["first"],
                "options": []
            },
            {
                "kind": "spec",
                "name": "shared",
                "command": ["second", "--flag"],
                "options": ["--cwd", "/"]
            }
        ])),
        "duplicate explicit wrapper names should remain in declaration order for runtime first-wins resolution"
    );

    let reserved = wrapper_config(configs, "reserved");
    assert_eq!(
        reserved.get("commandWrappers"),
        Some(&serde_json::json!([
            {
                "kind": "spec",
                "name": "moat",
                "command": ["moat"],
                "options": []
            },
            {
                "kind": "spec",
                "name": "moat-ctl",
                "command": ["moat-ctl"],
                "options": []
            }
        ])),
        "reserved wrapper names should be accepted and normalized without filtering"
    );
}

fn wrapper_config<'a>(
    configs: &'a serde_json::Map<String, Value>,
    key: &str,
) -> &'a serde_json::Map<String, Value> {
    match configs.get(key) {
        Some(Value::Object(config)) => config,
        other => panic!(
            "fixture command wrapper configuration '{key}' should be a JSON object; actual: {other:?}"
        ),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "table-driven invalid command wrapper evaluation cases keep related assertions together"
)]
fn invalid_command_wrapper_cases() -> [(&'static str, &'static str, &'static str); 28] {
    [
        (
            "non-list",
            ".#invalidCommandWrappers.x86_64-linux.nonList",
            "expected a list",
        ),
        (
            "non-spec entry",
            ".#invalidCommandWrappers.x86_64-linux.nonSpecEntry",
            "expected an explicit wrapper spec",
        ),
        (
            "unknown field",
            ".#invalidCommandWrappers.x86_64-linux.unknownField",
            "unknown field 'extra'",
        ),
        (
            "unknown field with single quote",
            ".#invalidCommandWrappers.x86_64-linux.unknownFieldWithSingleQuote",
            "unknown field \"it's\"",
        ),
        (
            "missing command",
            ".#invalidCommandWrappers.x86_64-linux.missingCommand",
            "missing required field 'command'",
        ),
        (
            "empty command",
            ".#invalidCommandWrappers.x86_64-linux.emptyCommand",
            "non-empty plain string",
        ),
        (
            "empty list command",
            ".#invalidCommandWrappers.x86_64-linux.emptyListCommand",
            "non-empty list",
        ),
        (
            "empty list command token",
            ".#invalidCommandWrappers.x86_64-linux.emptyListCommandToken",
            "non-empty list",
        ),
        (
            "wrong command type",
            ".#invalidCommandWrappers.x86_64-linux.wrongCommandType",
            "command must be",
        ),
        (
            "wrong command list token type",
            ".#invalidCommandWrappers.x86_64-linux.wrongCommandListTokenType",
            "command must be",
        ),
        (
            "invalid derived name",
            ".#invalidCommandWrappers.x86_64-linux.invalidDerivedName",
            "derived wrapper name 'not a command'",
        ),
        (
            "invalid derived list name",
            ".#invalidCommandWrappers.x86_64-linux.invalidDerivedListName",
            "derived wrapper name 'not a command'",
        ),
        (
            "context command",
            ".#invalidCommandWrappers.x86_64-linux.contextCommand",
            "Nix string context",
        ),
        (
            "context list command token",
            ".#invalidCommandWrappers.x86_64-linux.contextListCommand",
            "Nix string context",
        ),
        (
            "empty option",
            ".#invalidCommandWrappers.x86_64-linux.emptyOption",
            "options must be",
        ),
        (
            "wrong options type",
            ".#invalidCommandWrappers.x86_64-linux.wrongOptionsType",
            "options must be",
        ),
        (
            "wrong option token type",
            ".#invalidCommandWrappers.x86_64-linux.wrongOptionTokenType",
            "options must be",
        ),
        (
            "context option",
            ".#invalidCommandWrappers.x86_64-linux.contextOption",
            "Nix string context",
        ),
        (
            "wrong name type",
            ".#invalidCommandWrappers.x86_64-linux.wrongNameType",
            "name must be",
        ),
        (
            "empty name",
            ".#invalidCommandWrappers.x86_64-linux.emptyName",
            "name must be",
        ),
        (
            "invalid explicit name",
            ".#invalidCommandWrappers.x86_64-linux.invalidExplicitName",
            "name 'bad/name' must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "invalid explicit name with single quote",
            ".#invalidCommandWrappers.x86_64-linux.invalidExplicitNameWithSingleQuote",
            "name \"bad'name\" must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "context name",
            ".#invalidCommandWrappers.x86_64-linux.contextName",
            "Nix string context",
        ),
        (
            "null explicit package",
            ".#invalidCommandWrappers.x86_64-linux.explicitPackageNull",
            "package must be a derivation",
        ),
        (
            "string explicit package",
            ".#invalidCommandWrappers.x86_64-linux.explicitPackageString",
            "package must be a derivation",
        ),
        (
            "attrset explicit package",
            ".#invalidCommandWrappers.x86_64-linux.explicitPackageAttrset",
            "package must be a derivation",
        ),
        (
            "missing default package",
            ".#invalidCommandWrappers.x86_64-linux.missingDefaultPackage",
            "default package 'nix-moat-e2e-missing-package'",
        ),
        (
            "non-derivation default package",
            ".#invalidCommandWrappers.x86_64-linux.nonDerivationDefaultPackage",
            "default package 'lib' is not a derivation",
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
            stderr.contains("nix-moat:") && stderr.contains(expected),
            "invalid commandWrappers ({label}) should fail with a nix-moat error containing {expected:?}; actual stderr: {stderr:?}"
        );
    }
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
