//! `moat-ctl direnv-watch-files` output for direnv's `watch_file`.

use super::*;

fn direnv_watch_files_output(
    workspace: &Workspace,
    cwd: &Path,
    project: &Path,
    watch_files: &[&str],
) -> std::process::Output {
    let config = ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, watch_files, &[]);
    let container = expected_container_name("project", project);
    workspace
        .command_with_config_json("direnv-watch-files", cwd, config)
        .env("__NIX_MOAT_PROJECT_ROOT", project)
        .env("__NIX_MOAT_CONTAINER", container)
        .run("moat-ctl should run")
}

#[test]
fn direnv_watch_files_prints_sorted_absolute_watch_file_calls_without_tooling() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/deep");
    fs::create_dir_all(&nested).expect("nested working directory should be creatable");

    let output = direnv_watch_files_output(
        &workspace,
        &nested,
        &project,
        &["b.lock", "a.lock", "a.lock"],
    );

    assert_success(
        &output,
        "direnv-watch-files must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "watch_file '{}' '{}'\n",
            project.join("a.lock").display(),
            project.join("b.lock").display()
        ),
        "direnv-watch-files must resolve configured watch files from the project root, sort and deduplicate them, and quote each absolute path"
    );
    assert!(
        workspace.podman_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "direnv-watch-files must not invoke podman or nix-store; podman: {:?}, nix-store: {:?}",
        workspace.podman_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "direnv-watch-files must not create runtime or cache state"
    );
}

#[test]
fn direnv_watch_files_prints_nothing_for_empty_watch_files() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = direnv_watch_files_output(&workspace, &project, &project, &[]);

    assert_success(
        &output,
        "direnv-watch-files with no watch files must succeed with silent stderr",
    );
    assert_stdout_empty(
        &output,
        "direnv-watch-files with no watch files must print no watch_file call",
    );
    assert!(
        workspace.podman_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "direnv-watch-files must not invoke podman or nix-store; podman: {:?}, nix-store: {:?}",
        workspace.podman_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "direnv-watch-files must not create runtime or cache state"
    );
}

#[test]
fn direnv_watch_files_quotes_shell_metacharacters_and_newlines_in_absolute_paths() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let watch_file = "weird 'quote' $dollar \\ space\nline.lock";

    let output = direnv_watch_files_output(&workspace, &project, &project, &[watch_file]);

    assert_success(
        &output,
        "direnv-watch-files with shell metacharacters must succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "watch_file '{}/weird '\\''quote'\\'' $dollar \\ space\nline.lock'\n",
            project.display()
        ),
        "direnv-watch-files must shell-quote absolute watch file paths without interpolating metacharacters or treating embedded newlines as command separators"
    );
}

#[test]
fn direnv_watch_files_includes_missing_watch_files_as_absolute_paths() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output =
        direnv_watch_files_output(&workspace, &project, &project, &["missing/nested.lock"]);

    assert_success(
        &output,
        "direnv-watch-files with missing watch files must succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("watch_file '{}/missing/nested.lock'\n", project.display()),
        "direnv-watch-files must emit missing watch files without requiring them to exist"
    );
}
