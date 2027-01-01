//! `moat-ctl shell-hook` host `PATH` ordering and shell-assignment contract.

use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;

use super::*;

struct EvaluatedAssignments {
    project_root: Vec<u8>,
    container: Vec<u8>,
    path: Vec<u8>,
}

fn seed_current_running_project(workspace: &Workspace, name: &str) -> (PathBuf, String) {
    let project = workspace.create_project(name);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container = expected_container_name(name, &project);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.arm_server_current(&project);
    (project, container)
}

fn shell_hook_config(host_bin_paths: &[&str]) -> String {
    let mut config = base_ctl_config_value();
    config["watchFiles"] = serde_json::json!(["flake.lock"]);
    config["hostBinPaths"] = serde_json::json!(host_bin_paths);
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

fn evaluate_shell_assignments(
    workspace: &Workspace,
    assignments: &[u8],
    prefix: &str,
) -> EvaluatedAssignments {
    let assignments_path = workspace.root().join(format!("{prefix}-assignments.sh"));
    let project_root_path = workspace.root().join(format!("{prefix}-project-root"));
    let container_path = workspace.root().join(format!("{prefix}-container"));
    let path_path = workspace.root().join(format!("{prefix}-path"));
    fs::write(&assignments_path, assignments).expect("assignments should be writable");
    let script = concat!(
        "set -eu\n",
        "eval \"$(cat \"$1\")\"\n",
        "printf '%s' \"$__NIX_MOAT_PROJECT_ROOT\" > \"$2\"\n",
        "printf '%s' \"$__NIX_MOAT_CONTAINER\" > \"$3\"\n",
        "printf '%s' \"$PATH\" > \"$4\"\n",
    );
    let shell = find_program_on_path("sh").expect("test environment should provide sh");
    let evaluated = workspace
        .base_command_with_program(&shell, workspace.root())
        .args(["-c", script, "sh"])
        .arg(&assignments_path)
        .arg(&project_root_path)
        .arg(&container_path)
        .arg(&path_path)
        .run("shell should evaluate shell-hook assignments");

    assert_success(
        &evaluated,
        "shell-hook assignments should evaluate in POSIX sh",
    );
    EvaluatedAssignments {
        project_root: fs::read(&project_root_path)
            .expect("evaluated project root should be readable"),
        container: fs::read(&container_path).expect("evaluated container should be readable"),
        path: fs::read(&path_path).expect("evaluated PATH should be readable"),
    }
}

fn default_exec_path() -> Vec<u8> {
    // SAFETY: Querying the required size of the CS_PATH string with a null
    // destination buffer is valid and writes no memory.
    let required = unsafe { libc::confstr(0, std::ptr::null_mut(), 0) };
    assert!(
        required > 0,
        "the default exec search path should be queryable from confstr"
    );
    let mut buffer = vec![0_u8; required];
    // SAFETY: `buffer` has length `required`, matching the capacity expected
    // by confstr for the null-terminated default path string.
    let written = unsafe { libc::confstr(0, buffer.as_mut_ptr().cast(), required) };
    assert_eq!(
        written, required,
        "confstr should write the complete default exec search path"
    );
    assert_eq!(
        buffer.pop(),
        Some(0),
        "the default exec search path from confstr should be null-terminated"
    );
    buffer
}

fn first_default_exec_path_directory() -> PathBuf {
    default_exec_path()
        .split(|byte| *byte == b':')
        .filter(|entry| !entry.is_empty())
        .map(|entry| PathBuf::from(OsStr::from_bytes(entry)))
        .find(|path| path.is_dir())
        .expect("the default exec search path should contain an existing directory")
}

fn install_unset_path_tools(workspace: &Workspace) -> PathBuf {
    let bin = workspace.root().join("unset-path-tools");
    fs::create_dir(&bin).expect("unset-path tool directory should be creatable");
    symlink(workspace.tool_path("podman"), bin.join("podman"))
        .expect("fake podman symlink should be creatable");
    bin
}

fn c_string_path(path: &Path) -> CString {
    CString::new(path.as_os_str().as_bytes()).expect("path used for namespace mount must be valid")
}

fn write_proc_file(path: &CStr, value: &[u8]) -> io::Result<()> {
    // SAFETY: `path` is a valid null-terminated path string and open does not
    // require any other precondition.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut offset = 0;
    while offset < value.len() {
        // SAFETY: `fd` is open for writing and the remaining `value` bytes
        // point to valid memory.
        let written =
            unsafe { libc::write(fd, value[offset..].as_ptr().cast(), value.len() - offset) };
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            // SAFETY: `fd` was opened above and is still open here.
            unsafe {
                libc::close(fd);
            }
            return Err(error);
        }
        offset += usize::try_from(written).expect("write byte count should be non-negative");
    }
    // SAFETY: `fd` was opened above and is no longer used afterwards.
    if unsafe { libc::close(fd) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn run_shell_hook_with_unset_path(
    workspace: &Workspace,
    project: &Path,
    config: &str,
) -> std::process::Output {
    let fake_bin = install_unset_path_tools(workspace);
    let source = c_string_path(&fake_bin);
    let target = c_string_path(&first_default_exec_path_directory());
    let root = CString::new("/").expect("root path should be a valid C string");
    let setgroups = CString::new("/proc/self/setgroups").expect("proc path should be valid");
    let uid_map = CString::new("/proc/self/uid_map").expect("proc path should be valid");
    let gid_map = CString::new("/proc/self/gid_map").expect("proc path should be valid");
    // SAFETY: `getuid` has no preconditions and does not access memory.
    let user_id = unsafe { libc::getuid() };
    // SAFETY: `getgid` has no preconditions and does not access memory.
    let group_id = unsafe { libc::getgid() };
    let uid_mapping =
        CString::new(format!("0 {user_id} 1")).expect("uid mapping should be a valid C string");
    let gid_mapping =
        CString::new(format!("0 {group_id} 1")).expect("gid mapping should be a valid C string");

    let mut command = workspace
        .command_with_config_json("shell-hook", project, config.to_owned())
        .env_remove("PATH")
        .build();
    let closure = move || {
        // SAFETY: `unshare` has no pointer arguments and no preconditions
        // beyond the ambient namespace privileges needed by the check.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
            return Err(io::Error::last_os_error());
        }
        write_proc_file(&setgroups, b"deny")?;
        write_proc_file(&uid_map, uid_mapping.as_bytes())?;
        write_proc_file(&gid_map, gid_mapping.as_bytes())?;
        // SAFETY: all pointers are valid C strings or null for flags without
        // data arguments, and the records are only read during the call.
        if unsafe {
            libc::mount(
                std::ptr::null(),
                root.as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `source` and `target` are valid null-terminated path strings
        // captured before forking, and the bind record is read during the call.
        if unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: The closure runs between fork and exec and only calls
    // async-signal-safe libc syscalls using preallocated C strings. It mounts
    // the fake tools over the first default exec search directory inside a
    // private user and mount namespace so PATH remains genuinely unset.
    unsafe {
        command.pre_exec(closure);
    }

    RunningChild::spawn(
        &mut command,
        "moat-ctl shell-hook should run with PATH unset",
    )
    .wait("moat-ctl shell-hook should run with PATH unset")
}

#[test]
fn shell_hook_orders_host_bin_paths_dedup_runtime_and_remaining_entries() {
    let workspace = Workspace::new();
    let (project, container) = seed_current_running_project(&workspace, "project");
    let host_bin_paths = [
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
        .command_with_config_json("shell-hook", &project, shell_hook_config(&host_bin_paths))
        .env("PATH", &process_path)
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "",
        "reusing a current running container should print only assignments to stdout",
    );
    let mut expected_path = b"/nix/store/second/bin:/nix/store/first/bin:".to_vec();
    expected_path.extend_from_slice(runtime_dir.as_os_str().as_bytes());
    expected_path.extend_from_slice(b"::");
    expected_path.extend_from_slice(default_path.as_bytes());
    expected_path.extend_from_slice(b"::/pre:/tail:");
    let expected = expected_host_output_bytes(&project, &container, &expected_path);
    assert_eq!(
        output.stdout, expected,
        "shell-hook must deduplicate host bin paths, prepend them and the runtime directory, remove earlier host bin/runtime entries, and preserve remaining entries including empty entries"
    );
}

#[test]
fn shell_hook_deduplicates_runtime_dir_from_host_bin_paths() {
    let workspace = Workspace::new();
    let (project, container) = seed_current_running_project(&workspace, "project");
    let runtime_dir = expected_command_wrapper_dir(&project);
    let runtime_dir = runtime_dir
        .to_str()
        .expect("workspace project path should be UTF-8");
    let host_bin_paths = [
        "/nix/store/second/bin",
        runtime_dir,
        "/nix/store/first/bin",
        runtime_dir,
    ];
    let default_path = workspace.default_path();

    let output = workspace
        .command_with_config_json("shell-hook", &project, shell_hook_config(&host_bin_paths))
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "",
        "shell-hook should accept a runtime wrapper directory among host bin paths",
    );
    let mut expected_path = b"/nix/store/second/bin:/nix/store/first/bin:".to_vec();
    expected_path.extend_from_slice(runtime_dir.as_bytes());
    expected_path.push(b':');
    expected_path.extend_from_slice(default_path.as_bytes());
    let expected = expected_host_output_bytes(&project, &container, &expected_path);
    assert_eq!(
        output.stdout, expected,
        "the runtime directory must appear exactly once after the deduplicated host bin directories"
    );
}

#[test]
fn shell_hook_preserves_raw_path_bytes_and_shell_quotes_specials() {
    let workspace = Workspace::new();
    let (project, container) = seed_current_running_project(&workspace, "project");
    let host_bin_paths = ["/host/bin"];
    let default_path = workspace.default_path();
    let mut raw_path = default_path.as_bytes().to_vec();
    raw_path.extend_from_slice(b":/weird/it's\n\"$(touch pwned)\"\xff:/tail");
    let process_path = OsString::from_vec(raw_path.clone());

    let output = workspace
        .command_with_config_json("shell-hook", &project, shell_hook_config(&host_bin_paths))
        .env("PATH", &process_path)
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "",
        "shell-hook should handle raw non-UTF-8 PATH bytes and shell-sensitive entries",
    );
    let runtime_dir = expected_command_wrapper_dir(&project);
    let mut expected_path = b"/host/bin:".to_vec();
    expected_path.extend_from_slice(runtime_dir.as_os_str().as_bytes());
    expected_path.push(b':');
    expected_path.extend_from_slice(&raw_path);
    let expected = expected_host_output_bytes(&project, &container, &expected_path);
    assert_eq!(
        output.stdout, expected,
        "shell-hook must preserve raw PATH bytes and POSIX single-quote escape the PATH assignment"
    );

    let evaluated = evaluate_shell_assignments(&workspace, &output.stdout, "raw-path");
    assert_eq!(
        evaluated.project_root,
        project.as_os_str().as_bytes(),
        "evaluated project root must match the project directory exactly"
    );
    assert_eq!(
        evaluated.container,
        container.as_bytes(),
        "evaluated container must match the derived container name exactly"
    );
    assert_eq!(
        evaluated.path, expected_path,
        "evaluated PATH must contain the exact raw entries including non-UTF-8 bytes and special characters"
    );
    assert!(
        !workspace.root().join("pwned").exists(),
        "shell-quoted PATH entries must not execute embedded command substitutions"
    );
}

#[test]
fn shell_hook_includes_host_bin_and_runtime_directories_with_empty_path() {
    let workspace = Workspace::new();
    let (project, container) = seed_current_running_project(&workspace, "project");
    let host_bin_paths = ["/host/bin"];
    symlink(workspace.tool_path("podman"), project.join("podman"))
        .expect("project-local podman symlink should be creatable");

    let output = workspace
        .command_with_config_json("shell-hook", &project, shell_hook_config(&host_bin_paths))
        .env("PATH", "")
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "",
        "shell-hook should succeed with an empty PATH when project-local tools resolve child commands",
    );
    let runtime_dir = expected_command_wrapper_dir(&project);
    let mut expected_path = b"/host/bin:".to_vec();
    expected_path.extend_from_slice(runtime_dir.as_os_str().as_bytes());
    let expected = expected_host_output_bytes(&project, &container, &expected_path);
    assert_eq!(
        output.stdout, expected,
        "an empty PATH must still emit host bin directories followed by the runtime wrapper directory"
    );
}

#[test]
fn shell_hook_includes_host_bin_and_runtime_directories_with_unset_path() {
    let workspace = Workspace::new();
    let (project, container) = seed_current_running_project(&workspace, "project");
    let host_bin_paths = ["/host/bin"];

    let output =
        run_shell_hook_with_unset_path(&workspace, &project, &shell_hook_config(&host_bin_paths));

    assert_success_with_stderr(
        &output,
        "",
        "shell-hook should succeed with PATH unset when the default exec search path resolves child commands",
    );
    let runtime_dir = expected_command_wrapper_dir(&project);
    let mut expected_path = b"/host/bin:".to_vec();
    expected_path.extend_from_slice(runtime_dir.as_os_str().as_bytes());
    let expected = expected_host_output_bytes(&project, &container, &expected_path);
    assert_eq!(
        output.stdout, expected,
        "an unset PATH must emit host bin directories followed by the runtime wrapper directory"
    );
}

#[test]
fn shell_hook_quotes_shell_sensitive_project_root_assignments() {
    let workspace = Workspace::new();
    let name = "pro ject's $(touch pwned)";
    let project = workspace.create_project(name);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container = expected_container_name("pro-ject-s---touch-pwned-", &project);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.arm_server_current(&project);
    let host_bin_paths = ["/host/bin"];
    let default_path = workspace.default_path();

    let output = workspace
        .command_with_config_json("shell-hook", &project, shell_hook_config(&host_bin_paths))
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "",
        "shell-hook should succeed for a project root containing shell-sensitive characters",
    );
    let runtime_dir = expected_command_wrapper_dir(&project);
    let mut expected_path = b"/host/bin:".to_vec();
    expected_path.extend_from_slice(runtime_dir.as_os_str().as_bytes());
    expected_path.push(b':');
    expected_path.extend_from_slice(default_path.as_bytes());
    let expected = expected_host_output_bytes(&project, &container, &expected_path);
    assert_eq!(
        output.stdout, expected,
        "shell-hook must shell-quote a project root containing spaces, quotes, and command substitution syntax"
    );

    let evaluated = evaluate_shell_assignments(&workspace, &output.stdout, "special-root");
    assert_eq!(
        evaluated.project_root,
        project.as_os_str().as_bytes(),
        "evaluated project root must contain the exact shell-sensitive path"
    );
    assert_eq!(
        evaluated.container,
        container.as_bytes(),
        "evaluated container must match the sanitized project-derived container name"
    );
    assert_eq!(
        evaluated.path, expected_path,
        "evaluated PATH must retain the shell-sensitive runtime directory"
    );
    assert!(
        !workspace.root().join("pwned").exists(),
        "shell-sensitive project root assignments must not execute embedded command substitutions"
    );
}

#[test]
fn shell_hook_path_is_idempotent_across_repeated_evaluation() {
    let workspace = Workspace::new();
    let (project, _container) = seed_current_running_project(&workspace, "project");
    let host_bin_paths = ["/host/one", "/host/two", "/host/one"];
    let config = shell_hook_config(&host_bin_paths);
    let default_path = workspace.default_path();
    let mut initial_path = default_path.as_bytes().to_vec();
    initial_path.extend_from_slice(b":/host/two:/base/bin:/host/one:/tail");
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
