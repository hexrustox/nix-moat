//! Fixture project materialization and Nix evaluation helpers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::harness::{Phase, output_text, run_ok, unique_name};
use crate::layers::LAYERS;

const IMAGE_TAG_ATTR: &str = ".#packages.x86_64-linux.image.imageTag";
const FIXTURE_MOAT_PACKAGE_PATHS_ATTR: &str = ".#fixtureMoatPackagePaths.x86_64-linux";
const CONTROLLED_DEPENDENCY_PATHS_ATTR: &str = ".#controlledDependencyPaths.x86_64-linux";
const CONTROLLED_DEPENDENCY_FILE: &str = "controlled-dependency.txt";
const EXTRA_DEPENDENCY_FILE: &str = "extra-dependency";
const DEPENDENCY_WARMING_FAILURE_FILE: &str = "fail-dependency-warming";

pub(crate) struct EvaluatedLayer {
    pub(crate) key: Option<String>,
    pub(crate) paths: Vec<String>,
    pub(crate) target: String,
}

pub(crate) struct EvaluatedFixture {
    pub(crate) layers: Vec<EvaluatedLayer>,
    pub(crate) image_ref: String,
    pub(crate) fixture_moat_package_paths: Vec<String>,
    pub(crate) controlled_dependency_paths: Vec<String>,
}

impl EvaluatedFixture {
    pub(crate) fn evaluate(project: &Path) -> Self {
        let _phase = Phase::new("evaluate_fixture");
        evaluate_batch(project).unwrap_or_else(|| evaluate_per_attribute(project))
    }

    pub(crate) fn layer(&self, index: usize) -> &EvaluatedLayer {
        &self.layers[index]
    }
}

fn evaluate_per_attribute(project: &Path) -> EvaluatedFixture {
    let layers = LAYERS
        .iter()
        .map(|spec| {
            evaluate_layer(
                project,
                spec.name,
                spec.key_attr,
                spec.paths_attr,
                spec.target_attr,
            )
        })
        .collect();
    let image_tag = nix_eval_raw(
        project,
        IMAGE_TAG_ATTR,
        "fixture pinned moat image tag should be evaluable",
    );
    assert!(
        !image_tag.is_empty(),
        "fixture pinned moat image tag must be non-empty; actual: {image_tag:?}"
    );
    let fixture_moat_package_paths = nix_eval_json_paths(
        project,
        FIXTURE_MOAT_PACKAGE_PATHS_ATTR,
        "fixture moat package store paths should be evaluable",
    );
    assert!(
        !fixture_moat_package_paths.is_empty(),
        "fixture moat package store paths must be non-empty"
    );
    let controlled_dependency_paths = nix_eval_json_paths(
        project,
        CONTROLLED_DEPENDENCY_PATHS_ATTR,
        "fixture controlled dependency store paths should be evaluable",
    );
    assert!(
        !controlled_dependency_paths.is_empty(),
        "fixture controlled dependency store paths must be non-empty"
    );

    EvaluatedFixture {
        layers,
        image_ref: format!("nix-moat:{image_tag}"),
        fixture_moat_package_paths,
        controlled_dependency_paths,
    }
}

struct BatchFixture {
    image_tag: String,
    fixture_moat_package_paths: Vec<String>,
    controlled_dependency_paths: Vec<String>,
    layers: Vec<BatchLayer>,
}

struct BatchLayer {
    key: Option<String>,
    paths: Vec<String>,
    target: String,
}

fn evaluate_batch(project: &Path) -> Option<EvaluatedFixture> {
    let _phase = Phase::new("nix_eval/batch");
    let expression = batch_evaluation_expression();
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .args(["eval", "--json", "--impure", "--expr", &expression]);
    let output = match command.output() {
        Ok(output) => output,
        Err(error) => {
            eprintln!(
                "nix-moat e2e fixture batch evaluation could not run; falling back to per-attribute evaluation: {error}"
            );
            return None;
        }
    };
    if !output.status.success() {
        eprintln!(
            "nix-moat e2e fixture batch evaluation failed; falling back to per-attribute evaluation: status: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stderr)
        );
        return None;
    }
    let text = output_text(&output.stdout);
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            eprintln!(
                "nix-moat e2e fixture batch evaluation returned invalid JSON; falling back to per-attribute evaluation: {error}; stdout: {text:?}"
            );
            return None;
        }
    };
    let Some(raw) = parse_batch_fixture(value) else {
        eprintln!(
            "nix-moat e2e fixture batch evaluation returned malformed JSON; falling back to per-attribute evaluation: stdout: {text:?}"
        );
        return None;
    };
    Some(validate_batch_fixture(raw))
}

fn batch_evaluation_expression() -> String {
    let layers = LAYERS
        .iter()
        .map(|spec| {
            let key = spec
                .key_attr
                .map_or_else(|| "null".to_owned(), nix_attribute_expression);
            let paths = nix_attribute_expression(spec.paths_attr);
            let target = nix_attribute_expression(spec.target_attr);
            format!("{{ key = {key}; paths = {paths}; target = {target}; }}")
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "let f = builtins.getFlake (toString ./.); in {{ imageTag = {}; fixtureMoatPackagePaths = {}; controlledDependencyPaths = {}; layers = [ {layers} ]; }}",
        nix_attribute_expression(IMAGE_TAG_ATTR),
        nix_attribute_expression(FIXTURE_MOAT_PACKAGE_PATHS_ATTR),
        nix_attribute_expression(CONTROLLED_DEPENDENCY_PATHS_ATTR),
    )
}

fn nix_attribute_expression(attribute: &str) -> String {
    let path = attribute.strip_prefix(".#").unwrap_or_else(|| {
        panic!("fixture attribute should start with '.#'; actual: {attribute:?}")
    });
    path.split('.').fold("f".to_owned(), |selection, segment| {
        let segment = serde_json::to_string(segment)
            .expect("fixture attribute segment should serialize as a JSON string");
        format!("(builtins.getAttr {segment} {selection})")
    })
}

fn parse_batch_fixture(value: Value) -> Option<BatchFixture> {
    let Value::Object(mut object) = value else {
        return None;
    };
    let image_tag = take_string(&mut object, "imageTag")?;
    let fixture_moat_package_paths = take_string_list(&mut object, "fixtureMoatPackagePaths")?;
    let controlled_dependency_paths = take_string_list(&mut object, "controlledDependencyPaths")?;
    let layers = match object.remove("layers")? {
        Value::Array(values) if values.len() == LAYERS.len() => values,
        _ => return None,
    };
    let mut parsed_layers = Vec::with_capacity(layers.len());
    for (spec, layer) in LAYERS.iter().zip(layers) {
        let Value::Object(mut layer_object) = layer else {
            return None;
        };
        let key = match (spec.key_attr.is_some(), layer_object.remove("key")?) {
            (true, Value::String(key)) => Some(key),
            (false, Value::Null) => None,
            _ => return None,
        };
        let paths = take_string_list(&mut layer_object, "paths")?;
        let target = take_string(&mut layer_object, "target")?;
        parsed_layers.push(BatchLayer { key, paths, target });
    }
    Some(BatchFixture {
        image_tag,
        fixture_moat_package_paths,
        controlled_dependency_paths,
        layers: parsed_layers,
    })
}

fn take_string(object: &mut serde_json::Map<String, Value>, key: &str) -> Option<String> {
    match object.remove(key)? {
        Value::String(value) => Some(value),
        _ => None,
    }
}

fn take_string_list(object: &mut serde_json::Map<String, Value>, key: &str) -> Option<Vec<String>> {
    let Value::Array(values) = object.remove(key)? else {
        return None;
    };
    values
        .into_iter()
        .map(|value| match value {
            Value::String(value) => Some(value),
            _ => None,
        })
        .collect()
}

fn validate_batch_fixture(raw: BatchFixture) -> EvaluatedFixture {
    let mut layers = Vec::with_capacity(raw.layers.len());
    for (spec, raw_layer) in LAYERS.iter().zip(raw.layers) {
        if let Some(key) = &raw_layer.key {
            assert!(
                !key.is_empty(),
                "fixture {} layer key must be non-empty; actual: {key:?}",
                spec.name
            );
        }
        let paths_context = format!(
            "fixture {} layer store paths should be evaluable",
            spec.name
        );
        assert_store_paths(&raw_layer.paths, &paths_context);
        assert!(
            raw_layer.target.starts_with("/nix/store/"),
            "fixture {} layer target must be a Nix store path; actual: {:?}",
            spec.name,
            raw_layer.target
        );
        assert!(
            !raw_layer.paths.is_empty(),
            "fixture {} layer store paths must be non-empty",
            spec.name
        );
        layers.push(EvaluatedLayer {
            key: raw_layer.key,
            paths: raw_layer.paths,
            target: raw_layer.target,
        });
    }
    assert!(
        !raw.image_tag.is_empty(),
        "fixture pinned moat image tag must be non-empty; actual: {:?}",
        raw.image_tag
    );
    assert_store_paths(
        &raw.fixture_moat_package_paths,
        "fixture moat package store paths should be evaluable",
    );
    assert!(
        !raw.fixture_moat_package_paths.is_empty(),
        "fixture moat package store paths must be non-empty"
    );
    assert_store_paths(
        &raw.controlled_dependency_paths,
        "fixture controlled dependency store paths should be evaluable",
    );
    assert!(
        !raw.controlled_dependency_paths.is_empty(),
        "fixture controlled dependency store paths must be non-empty"
    );
    EvaluatedFixture {
        layers,
        image_ref: format!("nix-moat:{}", raw.image_tag),
        fixture_moat_package_paths: raw.fixture_moat_package_paths,
        controlled_dependency_paths: raw.controlled_dependency_paths,
    }
}

pub(crate) fn set_extra_dependency(project: &Path, enabled: bool) {
    let _phase = Phase::new(format!("set_extra_dependency/{enabled}"));
    set_flag_file(
        project,
        EXTRA_DEPENDENCY_FILE,
        enabled,
        "extra dependency",
        "enable extra dependency",
        "disable extra dependency",
    );
}

pub(crate) fn set_dependency_warming_failure(project: &Path, enabled: bool) {
    let _phase = Phase::new(format!("set_dependency_warming_failure/{enabled}"));
    set_flag_file(
        project,
        DEPENDENCY_WARMING_FAILURE_FILE,
        enabled,
        "dependency warming failure",
        "enable dependency warming failure",
        "disable dependency warming failure",
    );
}

pub(crate) fn set_controlled_dependency_token(project: &Path, token: &str) {
    let _phase = Phase::new("set_controlled_dependency_token");
    let path = project.join(CONTROLLED_DEPENDENCY_FILE);
    fs::write(&path, format!("{token}\n")).unwrap_or_else(|error| {
        panic!("failed to write fixture controlled dependency token {path:?}: {error}")
    });
    commit_fixture_change(
        project,
        "controlled dependency token should be committed",
        "update controlled dependency token",
    );
}

fn set_flag_file(
    project: &Path,
    file_name: &str,
    enabled: bool,
    description: &str,
    enable_message: &str,
    disable_message: &str,
) {
    let path = project.join(file_name);
    if enabled {
        fs::write(&path, "enabled\n").unwrap_or_else(|error| {
            panic!("failed to write fixture {description} marker {path:?}: {error}")
        });
    } else if path.exists() {
        fs::remove_file(&path).unwrap_or_else(|error| {
            panic!("failed to remove fixture {description} marker {path:?}: {error}")
        });
    }
    let commit = if enabled {
        format!("fixture enabled {description} should be committed")
    } else {
        format!("fixture disabled {description} should be committed")
    };
    commit_fixture_change(
        project,
        &commit,
        if enabled {
            enable_message
        } else {
            disable_message
        },
    );
}

fn commit_fixture_change(project: &Path, context: &str, message: &str) {
    run_git(project, &["add", "-A"], &format!("{context}; git add"));
    run_git(
        project,
        &["commit", "-q", "-m", message],
        &format!("{context}; git commit"),
    );
}

fn evaluate_layer(
    project: &Path,
    layer_name: &str,
    key_attr: Option<&str>,
    paths_attr: &str,
    target_attr: &str,
) -> EvaluatedLayer {
    let _phase = Phase::new(format!("evaluate_layer/{layer_name}"));
    let key = key_attr.map(|attribute| {
        let key = nix_eval_raw(
            project,
            attribute,
            &format!(
                "fixture {layer_name} layer key should be evaluable; the rootless Podman checks require Nix with flakes enabled"
            ),
        );
        assert!(
            !key.is_empty(),
            "fixture {layer_name} layer key must be non-empty; actual: {key:?}"
        );
        key
    });
    let target = nix_eval_raw(
        project,
        target_attr,
        &format!("fixture canonical {layer_name} layer target should be evaluable"),
    );
    let paths = nix_eval_json_paths(
        project,
        paths_attr,
        &format!("fixture {layer_name} layer store paths should be evaluable"),
    );
    assert!(
        target.starts_with("/nix/store/"),
        "fixture {layer_name} layer target must be a Nix store path; actual: {target:?}"
    );
    assert!(
        !paths.is_empty(),
        "fixture {layer_name} layer store paths must be non-empty"
    );
    EvaluatedLayer { key, paths, target }
}

fn nix_eval_raw(project: &Path, attribute: &str, context: &str) -> String {
    let _phase = Phase::new(format!("nix_eval/{attribute}"));
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .args(["eval", "--raw", attribute]);
    let output = run_ok(&mut command, context);
    output_text(&output.stdout).trim().to_owned()
}

pub(crate) fn nix_eval_json_paths(project: &Path, attribute: &str, context: &str) -> Vec<String> {
    let _phase = Phase::new(format!("nix_eval/{attribute}"));
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .args(["eval", "--json", attribute]);
    let output = run_ok(&mut command, context);
    let text = output_text(&output.stdout);
    let paths: Vec<String> = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("{context}; invalid JSON {text:?}: {error}"));
    assert_store_paths(&paths, context);
    paths
}

fn assert_store_paths(paths: &[String], context: &str) {
    for path in paths {
        assert!(
            path.starts_with("/nix/store/"),
            "{context}; expected Nix store path; actual: {path:?}"
        );
    }
}

pub(crate) fn materialize_fixture(project: &Path, podman_options: &[String]) {
    let _phase = Phase::new("materialize_fixture");
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture = repository.join("tests/e2e/fixture/flake.nix");
    fs::copy(&fixture, project.join("flake.nix"))
        .unwrap_or_else(|error| panic!("failed to copy fixture flake {fixture:?}: {error}"));
    let podman_options_json = serde_json::to_string(podman_options)
        .expect("fixture podman options should serialize as JSON");
    fs::write(
        project.join("podman-options.json"),
        format!("{podman_options_json}\n"),
    )
    .expect("fixture podman-options.json should be writable");
    fs::write(
        project.join(CONTROLLED_DEPENDENCY_FILE),
        format!("{}\n", unique_name("controlled-dependency")),
    )
    .expect("fixture controlled dependency token should be writable");
    fs::write(project.join(".gitignore"), ".nix-moat/\n")
        .expect("fixture .gitignore should be writable");

    let nix_moat_dir = project.join("nix-moat");
    fs::create_dir(&nix_moat_dir).expect("fixture nix-moat directory should be creatable");
    for entry in [
        "Cargo.toml",
        "Cargo.lock",
        "flake.nix",
        "flake.lock",
        "lib",
        "src",
        "tests",
    ] {
        copy_recursive(&repository.join(entry), &nix_moat_dir.join(entry));
    }

    run_git(project, &["init", "-q"], "git init should succeed");
    run_git(
        project,
        &["config", "user.email", "e2e@example.invalid"],
        "git config user.email should succeed",
    );
    run_git(
        project,
        &["config", "user.name", "nix-moat e2e"],
        "git config user.name should succeed",
    );
    run_git(
        project,
        &["add", "-A"],
        "git add for fixture files should succeed",
    );
    run_git(
        project,
        &["commit", "-q", "-m", "fixture"],
        "initial fixture commit should succeed",
    );

    let mut lock_command = Command::new("nix");
    lock_command.current_dir(project).args(["flake", "lock"]);
    {
        let _lock_phase = Phase::new("flake_lock");
        run_ok(
            &mut lock_command,
            "fixture flake.lock should be generated from the local nix-moat input; generating a cold lock requires network access or configured substituters",
        );
    }
    run_git(
        project,
        &["add", "flake.lock"],
        "git add for fixture flake.lock should succeed",
    );
    run_git(
        project,
        &["commit", "-q", "-m", "lock"],
        "fixture lock commit should succeed",
    );
}

fn copy_recursive(source: &Path, destination: &Path) {
    let metadata = fs::metadata(source)
        .unwrap_or_else(|error| panic!("failed to inspect fixture source {source:?}: {error}"));
    if metadata.is_dir() {
        fs::create_dir_all(destination).unwrap_or_else(|error| {
            panic!("failed to create fixture directory {destination:?}: {error}")
        });
        let entries = fs::read_dir(source)
            .unwrap_or_else(|error| panic!("failed to read fixture directory {source:?}: {error}"));
        for entry in entries {
            let entry =
                entry.unwrap_or_else(|error| panic!("failed to read entry in {source:?}: {error}"));
            copy_recursive(&entry.path(), &destination.join(entry.file_name()));
        }
    } else if metadata.is_file() {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).unwrap_or_else(|error| {
                panic!("failed to create fixture parent directory {parent:?}: {error}")
            });
        }
        fs::copy(source, destination).unwrap_or_else(|error| {
            panic!("failed to copy fixture file {source:?} to {destination:?}: {error}")
        });
    }
}

fn run_git(project: &Path, args: &[&str], context: &str) {
    let mut command = Command::new("git");
    command.current_dir(project).args(args);
    let _ = run_ok(&mut command, context);
}
