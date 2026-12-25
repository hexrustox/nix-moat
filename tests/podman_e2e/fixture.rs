//! Fixture project materialization and Nix evaluation helpers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::harness::{Phase, output_text, run_ok, unique_name};
use crate::layers::LAYERS;

const IMAGE_TAG_ATTR: &str = ".#packages.x86_64-linux.image.imageTag";
const FIXTURE_MOAT_PACKAGE_PATHS_ATTR: &str = ".#fixtureMoatPackagePaths.x86_64-linux";
const CONTROLLED_DEPENDENCY_PATHS_ATTR: &str = ".#controlledDependencyPaths.x86_64-linux";
const CONTROLLED_DEPENDENCY_FILE: &str = "controlled-dependency.txt";
const EXTRA_DEPENDENCY_FILE: &str = "extra-dependency";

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

        Self {
            layers,
            image_ref: format!("nix-moat:{image_tag}"),
            fixture_moat_package_paths,
            controlled_dependency_paths,
        }
    }

    pub(crate) fn layer(&self, index: usize) -> &EvaluatedLayer {
        &self.layers[index]
    }
}

pub(crate) fn set_extra_dependency(project: &Path, enabled: bool) {
    let _phase = Phase::new(format!("set_extra_dependency/{enabled}"));
    let path = project.join(EXTRA_DEPENDENCY_FILE);
    if enabled {
        fs::write(&path, "enabled\n").unwrap_or_else(|error| {
            panic!("failed to write extra fixture dependency marker {path:?}: {error}")
        });
    } else if path.exists() {
        fs::remove_file(&path).unwrap_or_else(|error| {
            panic!("failed to remove extra fixture dependency marker {path:?}: {error}")
        });
    }
    let context = if enabled {
        "fixture enabled extra dependency should be committed"
    } else {
        "fixture disabled extra dependency should be committed"
    };
    run_git(project, &["add", "-A"], &format!("{context}; git add"));
    run_git(
        project,
        &[
            "commit",
            "-q",
            "-m",
            if enabled {
                "enable extra dependency"
            } else {
                "disable extra dependency"
            },
        ],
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
    for path in &paths {
        assert!(
            path.starts_with("/nix/store/"),
            "{context}; expected Nix store path; actual: {path:?}"
        );
    }
    paths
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
