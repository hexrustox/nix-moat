//! Fixture project materialization and Nix evaluation helpers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

use crate::harness::{Phase, assert_success, output_text, run_ok, unique_name};
use crate::layers::LAYERS;

const IMAGE_TAG_ATTR: &str = ".#packages.x86_64-linux.image.imageTag";
const FIXTURE_MOAT_PACKAGE_PATHS_ATTR: &str = ".#fixtureMoatPackagePaths.x86_64-linux";
const CONTROLLED_DEPENDENCY_PATHS_ATTR: &str = ".#controlledDependencyPaths.x86_64-linux";
const CONTROLLED_DEPENDENCY_FILE: &str = "controlled-dependency.txt";
struct FixtureFlag {
    file_name: &'static str,
    description: &'static str,
}

const EXTRA_DEPENDENCY_FLAG: FixtureFlag = FixtureFlag {
    file_name: "extra-dependency",
    description: "extra dependency",
};
const DEPENDENCY_WARMING_FAILURE_FLAG: FixtureFlag = FixtureFlag {
    file_name: "fail-dependency-warming",
    description: "dependency warming failure",
};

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
        evaluate_fixture(project, None)
    }

    pub(crate) fn evaluate_with_image_ref(project: &Path, image_ref: &str) -> Self {
        let _phase = Phase::new("evaluate_fixture");
        evaluate_fixture(project, Some(image_ref))
    }

    pub(crate) fn layer(&self, index: usize) -> &EvaluatedLayer {
        &self.layers[index]
    }

    pub(crate) fn required_layer_key(&self, index: usize) -> &str {
        self.layer(index)
            .key
            .as_deref()
            .unwrap_or_else(|| panic!("{} layer should expose a key", LAYERS[index].name))
    }
}

pub(crate) fn evaluate_image_ref(project: &Path) -> String {
    let _phase = Phase::new("evaluate_image_ref");
    let image_tag = nix_eval_raw(
        project,
        IMAGE_TAG_ATTR,
        "fixture pinned moat image tag should be evaluable",
    );
    parse_image_ref(&image_tag).unwrap_or_else(|reason| panic!("{reason}"))
}

fn parse_image_ref(image_tag: &str) -> Result<String, String> {
    if image_tag.is_empty() {
        return Err(format!(
            "fixture pinned moat image tag must be non-empty; actual: {image_tag:?}"
        ));
    }
    Ok(format!("nix-moat:{image_tag}"))
}

struct RawFixture {
    image_tag: Option<String>,
    fixture_moat_package_paths: Vec<String>,
    controlled_dependency_paths: Vec<String>,
    layers: Vec<RawLayer>,
}

struct RawLayer {
    key: Option<String>,
    paths: Vec<String>,
    target: String,
}

fn evaluate_fixture(project: &Path, image_ref: Option<&str>) -> EvaluatedFixture {
    if let Some(fixture) = evaluate_batch(project, image_ref) {
        return fixture;
    }
    let raw = evaluate_per_attribute(project, image_ref.is_none());
    validate_fixture(raw, image_ref).unwrap_or_else(|reason| panic!("{reason}"))
}

fn evaluate_per_attribute(project: &Path, include_image_tag: bool) -> RawFixture {
    let layers = LAYERS
        .iter()
        .map(|spec| evaluate_layer(project, spec))
        .collect();
    let image_tag = include_image_tag.then(|| {
        nix_eval_raw(
            project,
            IMAGE_TAG_ATTR,
            "fixture pinned moat image tag should be evaluable",
        )
    });
    let fixture_moat_package_paths = nix_eval_json_paths(
        project,
        FIXTURE_MOAT_PACKAGE_PATHS_ATTR,
        "fixture moat package store paths should be evaluable",
    );
    let controlled_dependency_paths = nix_eval_json_paths(
        project,
        CONTROLLED_DEPENDENCY_PATHS_ATTR,
        "fixture controlled dependency store paths should be evaluable",
    );

    RawFixture {
        image_tag,
        fixture_moat_package_paths,
        controlled_dependency_paths,
        layers,
    }
}

fn evaluate_batch(project: &Path, known_image_ref: Option<&str>) -> Option<EvaluatedFixture> {
    let _phase = Phase::new("nix_eval/batch");
    let include_image_tag = known_image_ref.is_none();
    let expression = batch_evaluation_expression(include_image_tag);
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
    let Some(raw) = parse_batch_fixture(value, include_image_tag) else {
        eprintln!(
            "nix-moat e2e fixture batch evaluation returned malformed JSON; falling back to per-attribute evaluation: stdout: {text:?}"
        );
        return None;
    };
    match validate_fixture(raw, known_image_ref) {
        Ok(fixture) => Some(fixture),
        Err(reason) => {
            eprintln!(
                "nix-moat e2e fixture batch evaluation failed a value check; falling back to per-attribute evaluation: {reason}"
            );
            None
        }
    }
}

pub(crate) fn fixture_batch_expression_fields(include_image_tag: bool) -> String {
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
    let image_tag = if include_image_tag {
        format!("imageTag = {}; ", nix_attribute_expression(IMAGE_TAG_ATTR))
    } else {
        String::new()
    };
    format!(
        "{image_tag}fixtureMoatPackagePaths = {}; controlledDependencyPaths = {}; layers = [ {layers} ];",
        nix_attribute_expression(FIXTURE_MOAT_PACKAGE_PATHS_ATTR),
        nix_attribute_expression(CONTROLLED_DEPENDENCY_PATHS_ATTR),
    )
}

fn batch_evaluation_expression(include_image_tag: bool) -> String {
    flake_evaluation_expression(&fixture_batch_expression_fields(include_image_tag))
}

pub(crate) fn flake_evaluation_expression(fields: &str) -> String {
    format!("let f = builtins.getFlake (toString ./.); in {{ {fields} }}")
}

pub(crate) fn nix_attribute_expression(attribute: &str) -> String {
    let path = attribute.strip_prefix(".#").unwrap_or_else(|| {
        panic!("fixture attribute should start with '.#'; actual: {attribute:?}")
    });
    path.split('.').fold("f".to_owned(), |selection, segment| {
        let segment = serde_json::to_string(segment)
            .expect("fixture attribute segment should serialize as a JSON string");
        format!("(builtins.getAttr {segment} {selection})")
    })
}

fn parse_batch_fixture(value: Value, include_image_tag: bool) -> Option<RawFixture> {
    let Value::Object(mut object) = value else {
        return None;
    };
    parse_batch_fixture_fields(&mut object, include_image_tag)
}

pub(crate) fn parse_fixture_batch_fields(
    object: &mut serde_json::Map<String, Value>,
) -> Result<EvaluatedFixture, String> {
    let raw = parse_batch_fixture_fields(object, true).ok_or_else(|| {
        "fixture evaluation should return fixture values in the expected JSON shape".to_owned()
    })?;
    validate_fixture(raw, None)
}

fn parse_batch_fixture_fields(
    object: &mut serde_json::Map<String, Value>,
    include_image_tag: bool,
) -> Option<RawFixture> {
    let image_tag = if include_image_tag {
        Some(take_string(object, "imageTag")?)
    } else {
        None
    };
    let fixture_moat_package_paths = take_string_list(object, "fixtureMoatPackagePaths")?;
    let controlled_dependency_paths = take_string_list(object, "controlledDependencyPaths")?;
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
        parsed_layers.push(RawLayer { key, paths, target });
    }
    Some(RawFixture {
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

fn validate_fixture(
    raw: RawFixture,
    known_image_ref: Option<&str>,
) -> Result<EvaluatedFixture, String> {
    let mut layers = Vec::with_capacity(raw.layers.len());
    for (spec, raw_layer) in LAYERS.iter().zip(raw.layers) {
        if raw_layer.key.is_some() != spec.key_attr.is_some() {
            return Err(format!(
                "fixture {} layer key presence should match key attribute {:?}; actual key: {:?}",
                spec.name, spec.key_attr, raw_layer.key
            ));
        }
        layers.push(validate_layer(spec.name, raw_layer)?);
    }
    let image_ref = match (known_image_ref, raw.image_tag) {
        (Some(image_ref), _) => image_ref.to_owned(),
        (None, Some(image_tag)) => parse_image_ref(&image_tag)?,
        (None, None) => {
            return Err("fixture pinned moat image reference should be evaluated".to_owned());
        }
    };
    validate_store_paths(
        &raw.fixture_moat_package_paths,
        "fixture moat package store paths should be evaluable",
    )?;
    if raw.fixture_moat_package_paths.is_empty() {
        return Err("fixture moat package store paths must be non-empty".to_owned());
    }
    validate_store_paths(
        &raw.controlled_dependency_paths,
        "fixture controlled dependency store paths should be evaluable",
    )?;
    if raw.controlled_dependency_paths.is_empty() {
        return Err("fixture controlled dependency store paths must be non-empty".to_owned());
    }
    Ok(EvaluatedFixture {
        layers,
        image_ref,
        fixture_moat_package_paths: raw.fixture_moat_package_paths,
        controlled_dependency_paths: raw.controlled_dependency_paths,
    })
}

fn validate_layer(layer_name: &str, raw_layer: RawLayer) -> Result<EvaluatedLayer, String> {
    if let Some(key) = &raw_layer.key
        && key.is_empty()
    {
        return Err(format!(
            "fixture {layer_name} layer key must be non-empty; actual: {key:?}"
        ));
    }
    validate_store_paths(
        &raw_layer.paths,
        &format!("fixture {layer_name} layer store paths should be evaluable"),
    )?;
    if !raw_layer.target.starts_with("/nix/store/") {
        return Err(format!(
            "fixture {layer_name} layer target must be a Nix store path; actual: {:?}",
            raw_layer.target
        ));
    }
    if raw_layer.paths.is_empty() {
        return Err(format!(
            "fixture {layer_name} layer store paths must be non-empty"
        ));
    }
    Ok(EvaluatedLayer {
        key: raw_layer.key,
        paths: raw_layer.paths,
        target: raw_layer.target,
    })
}

pub(crate) fn set_extra_dependency(project: &Path, enabled: bool) {
    let _phase = Phase::new(format!("set_extra_dependency/{enabled}"));
    set_flag_file(project, &EXTRA_DEPENDENCY_FLAG, enabled);
}

pub(crate) fn set_dependency_warming_failure(project: &Path, enabled: bool) {
    let _phase = Phase::new(format!("set_dependency_warming_failure/{enabled}"));
    set_flag_file(project, &DEPENDENCY_WARMING_FAILURE_FLAG, enabled);
}

fn set_flag_file(project: &Path, flag: &FixtureFlag, enabled: bool) {
    let path = project.join(flag.file_name);
    let description = flag.description;
    if enabled {
        fs::write(&path, "enabled\n").unwrap_or_else(|error| {
            panic!("failed to write fixture {description} marker {path:?}: {error}")
        });
    } else if path.exists() {
        fs::remove_file(&path).unwrap_or_else(|error| {
            panic!("failed to remove fixture {description} marker {path:?}: {error}")
        });
    }
    let action = if enabled { "enabled" } else { "disabled" };
    commit_fixture_change(
        project,
        &format!("fixture {action} {description} should be committed"),
        &format!("{action} {description}"),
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

fn evaluate_layer(project: &Path, spec: &crate::layers::LayerSpec) -> RawLayer {
    let _phase = Phase::new(format!("evaluate_layer/{}", spec.name));
    let key = spec.key_attr.map(|attribute| {
        nix_eval_raw(
            project,
            attribute,
            &format!(
                "fixture {} layer key should be evaluable; the rootless Podman checks require Nix with flakes enabled",
                spec.name
            ),
        )
    });
    let target = nix_eval_raw(
        project,
        spec.target_attr,
        &format!(
            "fixture canonical {} layer target should be evaluable",
            spec.name
        ),
    );
    let paths = nix_eval_json_paths(
        project,
        spec.paths_attr,
        &format!(
            "fixture {} layer store paths should be evaluable",
            spec.name
        ),
    );
    RawLayer { key, paths, target }
}

pub(crate) fn nix_eval_raw(project: &Path, attribute: &str, context: &str) -> String {
    let _phase = Phase::new(format!("nix_eval/{attribute}"));
    let output = run_nix(project, &["eval", "--raw", attribute]);
    assert_success(&output, context);
    output_text(&output.stdout).trim().to_owned()
}

pub(crate) fn nix_eval_json_paths(project: &Path, attribute: &str, context: &str) -> Vec<String> {
    let _phase = Phase::new(format!("nix_eval/{attribute}"));
    let output = run_nix(project, &["eval", "--json", attribute]);
    assert_success(&output, context);
    let text = output_text(&output.stdout);
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("{context}; invalid JSON {text:?}: {error}"))
}

pub(crate) fn run_nix(project: &Path, args: &[&str]) -> Output {
    Command::new("nix")
        .current_dir(project)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn `nix {}`: {error}", args.join(" ")))
}

fn validate_store_paths(paths: &[String], context: &str) -> Result<(), String> {
    for path in paths {
        if !path.starts_with("/nix/store/") {
            return Err(format!(
                "{context}; expected Nix store path; actual: {path:?}"
            ));
        }
    }
    Ok(())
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

pub(crate) fn run_git(project: &Path, args: &[&str], context: &str) {
    let mut command = Command::new("git");
    command.current_dir(project).args(args);
    let _ = run_ok(&mut command, context);
}
