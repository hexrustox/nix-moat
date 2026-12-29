//! Project root discovery, container naming, and exported project identity.

use super::*;

#[test]
fn git_repository_root_wins_over_nested_flake_without_root_flake() {
    let workspace = Workspace::new();
    let root = workspace.root().join("repo-root");
    fs::create_dir(&root).expect("git root directory should be creatable");
    let root = fs::canonicalize(&root).expect("git root should canonicalize");
    let nested = root.join("packages/inner");
    fs::create_dir_all(&nested).expect("nested directory should be creatable");
    fs::write(nested.join("flake.nix"), "{}\n").expect("nested flake should be writable");
    let log = workspace.root().join("git-calls.log");
    workspace.install_tool(
        "git",
        &format!(
            "printf '%s %s\\n' \"$PWD\" \"$*\" >> {}\nprintf '%s\\n' {}\n",
            shell_quote(&log.to_string_lossy()),
            shell_quote(&root.to_string_lossy()),
        ),
    );
    let container = expected_container_name("repo-root", &root);
    let context = "input: git repository root without flake.nix with cwd in nested flake";

    workspace.arm_ready_once(&root);
    let output = workspace
        .command(&nested)
        .run(&format!("{context}: moat-ctl should run"));

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        context,
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&root, &container, &workspace.default_path()),
        "{context}; expected identity derived from the git repository root; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(&root, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
            string_args(&["start", &container]),
        ],
        "{context}; expected create to mount and use the git repository root"
    );
    assert!(
        workspace.container_exists(&container),
        "{context}; expected container '{container}' named from the git repository root"
    );
    let git_calls = fs::read_to_string(&log).expect("fake git call log should be readable");
    assert_eq!(
        git_calls,
        format!("{} rev-parse --show-toplevel\n", nested.display()),
        "{context}; expected git to run rev-parse --show-toplevel from the canonical current directory"
    );
}

#[test]
fn git_repository_root_is_canonicalized_after_symlink_resolution() {
    let workspace = Workspace::new();
    let actual_root = workspace.root().join("actual-root");
    fs::create_dir(&actual_root).expect("actual git root should be creatable");
    let actual_root = fs::canonicalize(&actual_root).expect("actual root should canonicalize");
    let nested = actual_root.join("nested");
    fs::create_dir(&nested).expect("nested directory should be creatable");
    let link = workspace.root().join("root-link");
    std::os::unix::fs::symlink(&actual_root, &link).expect("root symlink should be creatable");
    workspace.install_tool(
        "git",
        &format!("printf '%s\\n' {}\n", shell_quote(&link.to_string_lossy())),
    );
    let container = expected_container_name("actual-root", &actual_root);
    let context = "input: git reports a symlink to the repository root";

    workspace.arm_ready_once(&actual_root);
    let output = workspace
        .command(&nested)
        .run(&format!("{context}: moat-ctl should run"));

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        context,
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&actual_root, &container, &workspace.default_path()),
        "{context}; expected the canonical resolved git root in exported identity"
    );
    assert!(
        workspace.container_exists(&container),
        "{context}; expected container named from the canonical resolved root"
    );
}

#[test]
fn git_nonzero_exit_falls_back_to_nearest_ancestor_flake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let deep = project.join("one/two");
    fs::create_dir_all(&deep).expect("deep directory should be creatable");
    workspace.install_tool("git", "exit 128");
    let container = expected_container_name("project", &project);
    let context = "input: git exits nonzero outside any repository";

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&deep)
        .run(&format!("{context}: moat-ctl should run"));

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        context,
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container, &workspace.default_path()),
        "{context}; expected fallback to the nearest ancestor flake.nix root"
    );
    assert!(
        workspace.container_exists(&container),
        "{context}; expected container named from the flake fallback root"
    );
}

#[test]
fn git_spawn_failure_falls_back_to_nearest_ancestor_flake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let deep = project.join("one/two");
    fs::create_dir_all(&deep).expect("deep directory should be creatable");
    let container = expected_container_name("project", &project);
    let context = "input: git is unavailable on PATH";

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&deep)
        .path_mode(PathMode::Isolated)
        .run(&format!("{context}: moat-ctl should run"));

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        context,
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container, &workspace.isolated_path()),
        "{context}; expected fallback to the nearest ancestor flake.nix root"
    );
    assert!(
        workspace.container_exists(&container),
        "{context}; expected container named from the flake fallback root"
    );
}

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
        expected_stdout(&canonical_inner, &container, &workspace.default_path()),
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
            expected_stdout(&project, &container, &workspace.default_path()),
            "project directory name {directory_name:?} must produce sanitized container name"
        );
        assert!(
            workspace.container_exists(&container),
            "sanitized container {container:?} should be created for {directory_name:?}"
        );
    }
}

#[test]
fn missing_project_root_reports_searched_directory_and_both_discovery_methods() {
    let workspace = Workspace::new();
    let directory = workspace.root().join("no-root");
    fs::create_dir(&directory).expect("directory without root markers should be creatable");
    let log = workspace.root().join("git-calls.log");
    workspace.install_tool(
        "git",
        &format!(
            "printf '%s %s\\n' \"$PWD\" \"$*\" >> {}\nexit 128\n",
            shell_quote(&log.to_string_lossy()),
        ),
    );

    let output = workspace.command(&directory).run("moat-ctl should run");

    assert_failure(&output, "missing project root must fail setup");
    let canonical = fs::canonicalize(&directory).expect("directory should canonicalize");
    let expected = format!(
        "moat-ctl: cannot find project root for '{}': no git repository root from 'git rev-parse --show-toplevel' and no 'flake.nix' in the searched directory or any parent directory\n",
        canonical.display()
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "missing root error must identify the searched directory and both discovery methods"
    );
    let git_calls = fs::read_to_string(&log).expect("fake git call log should be readable");
    assert_eq!(
        git_calls,
        format!("{} rev-parse --show-toplevel\n", canonical.display()),
        "missing root discovery must attempt git rev-parse --show-toplevel from the canonical directory before fallback"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty(),
        "missing root must fail before invoking podman; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "missing root must fail before invoking nix-store; actual: {:?}",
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
