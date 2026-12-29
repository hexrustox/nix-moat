//! `moat-ctl shell-hook` host `PATH` ordering and shell-assignment contract.

use std::os::unix::fs::symlink;
use std::path::PathBuf;

use super::*;

fn seed_current_running_project(workspace: &Workspace, name: &str) -> (PathBuf, String) {
    let project = workspace.create_project(name);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container = expected_container_name(name, &project);
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);
    (project, container)
}

fn shell_hook_config(managed_host_bin_paths: &[&str]) -> String {
    let mut config = base_ctl_config_value();
    config["watchFiles"] = serde_json::json!(["flake.lock"]);
    config["managedHostBinPaths"] = serde_json::json!(managed_host_bin_paths);
    config.to_string()
}

fn extract_path_assignment(stdout: &[u8]) -> Vec<u8> {
    let prefix = b"export PATH='";
    let line = stdout
        .split(|byte| *byte == b'\n')
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| {
            panic!(
                "shell-hook output should contain a PATH assignment; actual stdout: {:?}",
                String::from_utf8_lossy(stdout)
            )
        });
    let inner = line
        .strip_prefix(prefix)
        .expect("matched prefix should strip")
        .strip_suffix(b"'")
        .unwrap_or_else(|| {
            panic!(
                "PATH assignment should be single-quoted; actual line: {:?}",
                String::from_utf8_lossy(line)
            )
        });
    let mut output = Vec::with_capacity(inner.len());
    let mut index = 0;
    while index < inner.len() {
        if inner[index..].starts_with(b"'\\''") {
            output.push(b'\'');
            index += 4;
        } else {
            output.push(inner[index]);
            index += 1;
        }
    }
    output
}

#[test]
fn shell_hook_orders_managed_paths_dedup_runtime_and_remaining_entries() {
    let workspace = Workspace::new();
    let (project, container) = seed_current_running_project(&workspace, "project");
    let managed = [
        "/nix/store/second/bin",
        "/nix/store/first/bin",
        "/nix/store/second/bin",
    ];
    let default_path = workspace.default_path();
    let runtime_dir = expected_command_wrapper_dir(&project);
    let mut raw_path = Vec::new();
    raw_path.push(b':');
    raw_path.extend_from_slice(default_path.as_bytes());
    raw_path.extend_from_slice(b":/nix/store/first/bin::");
    raw_path.extend_from_slice(runtime_dir.as_os_str().as_bytes());
    raw_path.extend_from_slice(b":/pre:/nix/store/second/bin:/tail:");
    let process_path = OsString::from_vec(raw_path);

    let output = workspace
        .command_with_config_json("shell-hook", &project, shell_hook_config(&managed))
        .env("PATH", &process_path)
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "",
        "reusing a current running container should print only assignments to stdout",
    );
    let expected = expected_host_output_bytes(
        &project,
        &container,
        Some(process_path.as_bytes()),
        &managed,
    );
    assert_eq!(
        output.stdout, expected,
        "shell-hook must deduplicate managed paths, prepend them and the runtime directory, remove earlier managed/runtime entries, and preserve remaining entries including empty entries"
    );
}

#[test]
fn shell_hook_preserves_raw_path_bytes_and_shell_quotes_specials() {
    let workspace = Workspace::new();
    let (project, container) = seed_current_running_project(&workspace, "project");
    let managed = ["/managed/bin"];
    let default_path = workspace.default_path();
    let mut raw_path = default_path.as_bytes().to_vec();
    raw_path.extend_from_slice(b":/weird/it's\n\"$(touch pwned)\"\xff:/tail");
    let process_path = OsString::from_vec(raw_path.clone());

    let output = workspace
        .command_with_config_json("shell-hook", &project, shell_hook_config(&managed))
        .env("PATH", &process_path)
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "",
        "shell-hook should handle raw non-UTF-8 PATH bytes and shell-sensitive entries",
    );
    let expected = expected_host_output_bytes(&project, &container, Some(&raw_path), &managed);
    assert_eq!(
        output.stdout, expected,
        "shell-hook must preserve raw PATH bytes and POSIX single-quote escape the PATH assignment"
    );

    let assignments = workspace.root().join("assignments.sh");
    let evaluated_path = workspace.root().join("evaluated-path");
    fs::write(&assignments, &output.stdout).expect("assignments should be writable");
    let script = "set -eu\neval \"$(cat \"$1\")\"\nprintf '%s' \"$PATH\" > \"$2\"\n";
    let shell = find_program_on_path("sh").expect("test environment should provide sh");
    let evaluated = workspace
        .base_command_with_program(&shell, workspace.root())
        .args(["-c", script, "sh"])
        .arg(&assignments)
        .arg(&evaluated_path)
        .run("shell should evaluate shell-hook assignments");

    assert_success(
        &evaluated,
        "shell-hook assignments should evaluate in POSIX sh",
    );
    let actual_path = fs::read(&evaluated_path).expect("evaluated PATH should be readable");
    let expected_path = expected_host_path(&managed, &project, Some(&raw_path));
    assert_eq!(
        actual_path, expected_path,
        "evaluated PATH must contain the exact raw entries including non-UTF-8 bytes and special characters"
    );
    assert!(
        !workspace.root().join("pwned").exists(),
        "shell-quoted PATH entries must not execute embedded command substitutions"
    );
}

#[test]
fn shell_hook_includes_managed_and_runtime_directories_with_empty_path() {
    let workspace = Workspace::new();
    let (project, container) = seed_current_running_project(&workspace, "project");
    let managed = ["/managed/bin"];
    let podman = find_program_on_path("cat").expect("test environment should provide cat");
    symlink(workspace.tool_path("podman"), project.join("podman"))
        .expect("project-local podman symlink should be creatable");
    symlink(podman, project.join("cat")).expect("project-local cat symlink should be creatable");

    let output = workspace
        .command_with_config_json("shell-hook", &project, shell_hook_config(&managed))
        .env("PATH", "")
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "",
        "shell-hook should succeed with an empty PATH when project-local tools resolve child commands",
    );
    let expected = expected_host_output_bytes(&project, &container, Some(b""), &managed);
    assert_eq!(
        output.stdout, expected,
        "an empty PATH must still emit managed directories followed by the runtime wrapper directory"
    );
}

#[test]
fn shell_hook_path_is_idempotent_across_repeated_evaluation() {
    let workspace = Workspace::new();
    let (project, _container) = seed_current_running_project(&workspace, "project");
    let managed = ["/managed/one", "/managed/two", "/managed/one"];
    let config = shell_hook_config(&managed);
    let default_path = workspace.default_path();
    let mut initial_path = default_path.as_bytes().to_vec();
    initial_path.extend_from_slice(b":/managed/two:/base/bin:/managed/one:/tail");
    let initial_path = OsString::from_vec(initial_path);

    let first = workspace
        .command_with_config_json("shell-hook", &project, config.clone())
        .env("PATH", &initial_path)
        .run("moat-ctl should run");
    assert_success_with_stderr(&first, "", "first shell-hook evaluation should succeed");
    let emitted_path = extract_path_assignment(&first.stdout);
    let emitted_path = OsString::from_vec(emitted_path);

    let second = workspace
        .command_with_config_json("shell-hook", &project, config)
        .env("PATH", &emitted_path)
        .run("moat-ctl should run");
    assert_success_with_stderr(&second, "", "second shell-hook evaluation should succeed");
    assert_eq!(
        second.stdout, first.stdout,
        "re-evaluating shell-hook with the PATH it emitted must be idempotent"
    );
}
