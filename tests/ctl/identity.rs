//! Project root discovery, container naming, and exported project identity.

use super::*;

#[test]
fn project_root_is_nearest_ancestor_flake_after_canonicalizing_symlinks() {
    let workspace = Workspace::new();
    let outer = workspace.create_project("outer");
    let inner = outer.join("inner");
    fs::create_dir(&inner).expect("inner project directory should be creatable");
    fs::write(inner.join("flake.nix"), "{}\n").expect("inner flake.nix should be writable");
    let deep = inner.join("one/two");
    fs::create_dir_all(&deep).expect("deep project directory should be creatable");

    let symlink = workspace.root().join("symlink-to-deep");
    std::os::unix::fs::symlink(&deep, &symlink).expect("symlink to deep directory should work");
    let canonical_inner = fs::canonicalize(&inner).expect("inner root should canonicalize");
    let container = expected_container_name("inner", &canonical_inner);

    workspace.arm_ready_once(&canonical_inner);
    let output = workspace.command(&symlink).run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "symlinked subdirectory discovery should succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&canonical_inner, &container),
        "project root must be the canonical nearest ancestor containing flake.nix"
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh project must create a container");
    assert!(
        create.contains(&canonical_inner.to_string_lossy().into_owned()),
        "create must use the canonical nearest project root; actual create args: {create:?}"
    );
    assert!(
        workspace.container_exists(&container),
        "container named from canonical nearest root should exist"
    );
}

#[test]
fn container_basename_is_sanitized_deterministically() {
    let workspace = Workspace::new();
    let cases = [
        ("my project", "my-project"),
        (".hidden", "hidden"),
        ("keep_a.b-c", "keep_a.b-c"),
        ("!!!", "project"),
    ];

    for (directory_name, expected_basename) in cases {
        let project = workspace.create_project(directory_name);
        let container = expected_container_name(expected_basename, &project);

        workspace.arm_ready_once(&project);
        let output = workspace.command(&project).run("moat-ctl should run");

        assert_success_with_states(
            &output,
            &[
                &format!("creating moat container '{container}'"),
                "waiting for moat server",
            ],
            &format!("project directory name {directory_name:?} should be accepted"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected_stdout(&project, &container),
            "project directory name {directory_name:?} must produce sanitized container name"
        );
        assert!(
            workspace.container_exists(&container),
            "sanitized container {container:?} should be created for {directory_name:?}"
        );
    }
}

#[test]
fn missing_flake_nix_fails_clearly_without_invoking_tools() {
    let workspace = Workspace::new();
    let directory = workspace.root().join("no-flake");
    fs::create_dir(&directory).expect("directory without flake should be creatable");

    let output = workspace.command(&directory).run("moat-ctl should run");

    assert_failure(&output, "missing flake.nix must fail setup");
    let canonical = fs::canonicalize(&directory).expect("directory should canonicalize");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot find 'flake.nix' in '{}' or any parent directory\n",
            canonical.display()
        ),
        "missing flake error must identify the searched directory in standard format"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty(),
        "missing flake must fail before invoking podman; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "missing flake must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn exported_assignments_remain_exported_and_safe_to_evaluate_for_hostile_paths() {
    let workspace = Workspace::new();
    let directory_name = "pro ject's \"$(touch pwned)\"; echo &";
    let project = workspace.create_project(directory_name);
    let expected_id = project_id(&project);
    let expected_suffix = format!("-{expected_id}");
    let container = expected_container_name("pro-ject-s----touch-pwned----echo--", &project);

    workspace.arm_ready_once(&project);
    let output = workspace.command(&project).run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "hostile project path should still succeed",
    );

    let assignments_path = workspace.root().join("assignments.sh");
    fs::write(&assignments_path, &output.stdout).expect("assignments should be writable");
    let eval_script = r#"
set -eu
eval "$(cat "$1")"
printf '%s\0' "$__NIX_MOAT_PROJECT_ROOT" "$__NIX_MOAT_CONTAINER"
sh -c 'printf "%s\0" "$__NIX_MOAT_PROJECT_ROOT" "$__NIX_MOAT_CONTAINER"'
"#;
    let shell = find_program_on_path("sh").expect("test environment should provide sh");
    let evaluated = workspace
        .base_command_with_program(&shell, workspace.root())
        .args(["-c", eval_script, "sh"])
        .arg(&assignments_path)
        .run("shell should evaluate assignments");
    assert_success(
        &evaluated,
        "assignments must evaluate successfully in a shell",
    );

    let fields: Vec<&[u8]> = evaluated
        .stdout
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    assert_eq!(
        fields.len(),
        4,
        "expected evaluated root/container and exported child copies; actual fields: {fields:?}"
    );
    assert_eq!(
        fields[0],
        project.as_os_str().as_bytes(),
        "__NIX_MOAT_PROJECT_ROOT must equal the canonical project root after shell evaluation"
    );
    assert_eq!(
        fields[2], fields[0],
        "__NIX_MOAT_PROJECT_ROOT must be exported to child processes"
    );
    assert_eq!(
        fields[1], fields[3],
        "__NIX_MOAT_CONTAINER must be exported to child processes"
    );
    let container = String::from_utf8_lossy(fields[1]);
    assert!(
        container.starts_with("nix-moat-") && container.ends_with(&expected_suffix),
        "container name must keep the expected prefix and project id; actual: {container:?}, expected suffix: {expected_suffix:?}"
    );
    assert!(
        workspace.container_exists(&container),
        "evaluated container name must match the created container"
    );
    assert!(
        !workspace.root().join("pwned").exists(),
        "evaluating assignments must not execute shell metacharacters from the path"
    );
}

#[test]
fn old_style_container_name_is_left_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let old_container = format!("nix-moat-{}", project_id(&project));
    workspace.set_container_running(&old_container, true);
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace.command(&project).run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "creating the readable container name should succeed",
    );
    assert!(
        workspace.container_exists(&old_container) && workspace.container_running(&old_container),
        "old-name container must be left untouched"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| !call.iter().any(|argument| argument == &old_container)),
        "moat-ctl must never inspect, stop, remove, or otherwise touch old-name containers; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "new readable-name container should be created and started"
    );
}
