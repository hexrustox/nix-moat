//! Self-tests for the shared workspace, script installation, and prepared commands.

use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::Duration;

use super::{catch_panic_message, process_exists, wait_until_process_gone};
use crate::support::process::{RunningChild, StdinInput};
use crate::support::workspace::{ISOLATED_UTILITIES, PathMode, Workspace, find_program_on_path};

const CONCURRENT_WORKSPACES: usize = 16;

#[test]
fn concurrent_workspace_roots_are_unique_private_and_cleaned_up() {
    let barrier = Arc::new(Barrier::new(CONCURRENT_WORKSPACES));
    let handles: Vec<_> = (0..CONCURRENT_WORKSPACES)
        .map(|index| {
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                let workspace = Workspace::new();
                let root = workspace.root().to_path_buf();
                let mode = fs::metadata(&root)
                    .unwrap_or_else(|error| {
                        panic!(
                            "input: workspace root {root:?}; expected: readable metadata; actual error: {error}"
                        )
                    })
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(
                    mode, 0o700,
                    "input: workspace root {root:?}; expected: private mode 0700; actual: {mode:#o}"
                );
                fs::write(root.join("marker"), format!("workspace-{index}"))
                    .unwrap_or_else(|error| {
                        panic!(
                            "input: workspace root {root:?}; expected: marker file to be writable; actual error: {error}"
                        )
                    });
                (root, workspace)
            })
        })
        .collect();

    let mut roots = Vec::new();
    let mut workspaces = Vec::new();
    for handle in handles {
        let (root, workspace) = handle.join().unwrap_or_else(|_| {
            panic!("input: concurrent workspace thread; expected: thread to finish; actual: thread panicked")
        });
        roots.push(root);
        workspaces.push(workspace);
    }

    let unique_roots: HashSet<_> = roots.iter().collect();
    assert_eq!(
        unique_roots.len(),
        CONCURRENT_WORKSPACES,
        "input: {CONCURRENT_WORKSPACES} concurrently created workspace roots; expected: all unique; actual: {roots:?}"
    );
    for root in &roots {
        assert!(
            root.join("marker").is_file(),
            "input: workspace root {root:?}; expected: marker file present before drop; actual: missing"
        );
    }

    drop(workspaces);

    for root in &roots {
        assert!(
            !root.exists(),
            "input: dropped workspace root {root:?}; expected: entire tree removed; actual: path still exists"
        );
    }
}

#[test]
fn project_roots_are_canonical_and_left_empty_for_suites() {
    let workspace = Workspace::new();
    let root = workspace.root().to_path_buf();

    let plain = workspace.create_project("plain");
    let expected_plain = fs::canonicalize(root.join("plain")).unwrap_or_else(|error| {
        panic!(
            "input: plain project path; expected: canonicalizable directory; actual error: {error}"
        )
    });
    assert_eq!(
        plain, expected_plain,
        "input: project name \"plain\"; expected: canonical path {expected_plain:?}; actual: {plain:?}"
    );
    assert!(
        plain.is_absolute(),
        "input: project name \"plain\"; expected: absolute canonical path; actual: {plain:?}"
    );
    let entries: Vec<_> = fs::read_dir(&plain)
        .unwrap_or_else(|error| {
            panic!(
                "input: project root {plain:?}; expected: readable directory; actual error: {error}"
            )
        })
        .collect::<Result<_, _>>()
        .unwrap_or_else(|error| {
            panic!(
                "input: project root {plain:?}; expected: readable entries; actual error: {error}"
            )
        });
    assert!(
        entries.is_empty(),
        "input: freshly created project root {plain:?}; expected: suite-owned empty contents; actual entries: {entries:?}"
    );

    fs::create_dir(root.join("real")).unwrap_or_else(|error| {
        panic!("input: real directory under workspace; expected: created; actual error: {error}")
    });
    std::os::unix::fs::symlink("real", root.join("link")).unwrap_or_else(|error| {
        panic!("input: workspace symlink; expected: created; actual error: {error}")
    });
    let linked = workspace.create_project("link/project");
    let expected_linked = fs::canonicalize(root.join("real/project")).unwrap_or_else(|error| {
        panic!(
            "input: linked project path; expected: canonicalizable directory; actual error: {error}"
        )
    });
    assert_eq!(
        linked, expected_linked,
        "input: project through symlink; expected: canonical path {expected_linked:?}; actual: {linked:?}"
    );
    assert_ne!(
        linked,
        root.join("link/project"),
        "input: project through symlink; expected: canonicalized symlink path; actual: uncanonicalized path {linked:?}"
    );

    fs::write(plain.join("flake.nix"), "{}\n").unwrap_or_else(|error| {
        panic!("input: suite fixture file; expected: writable project root; actual error: {error}")
    });
    assert_eq!(
        fs::read_to_string(plain.join("flake.nix")).unwrap_or_else(|error| {
            panic!("input: suite fixture file; expected: readable; actual error: {error}")
        }),
        "{}\n",
        "input: suite-seeded flake.nix; expected: suite contents preserved; actual: mismatch"
    );
}

#[test]
fn installed_scripts_are_executable_with_requested_interpreter_and_usable() {
    let sh = find_program_on_path("sh")
        .unwrap_or_else(|| panic!("input: host PATH; expected: sh executable; actual: missing"));
    let bash = find_program_on_path("bash")
        .unwrap_or_else(|| panic!("input: host PATH; expected: bash executable; actual: missing"));
    let workspace = Workspace::new();

    let sh_script = workspace.install_script("plain-script", &sh, r#"printf 'sh:%s' "$1""#);
    assert_eq!(
        fs::metadata(&sh_script)
            .unwrap_or_else(|error| {
                panic!("input: installed script {sh_script:?}; expected: metadata; actual error: {error}")
            })
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "input: installed script {sh_script:?}; expected: executable mode 0755; actual: different mode"
    );
    let sh_contents = fs::read_to_string(&sh_script).unwrap_or_else(|error| {
        panic!("input: installed script {sh_script:?}; expected: readable; actual error: {error}")
    });
    assert!(
        sh_contents.starts_with(&format!("#!{}\n", sh.display())),
        "input: installed script {sh_script:?}; expected: shebang for {}; actual contents: {sh_contents:?}",
        sh.display()
    );
    let output = Command::new(&sh_script)
        .arg("hello")
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "input: installed script {sh_script:?}; expected: executable; actual error: {error}"
            )
        });
    assert!(
        output.status.success(),
        "input: installed script {sh_script:?}; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"sh:hello",
        "input: installed sh script; expected stdout {:?}; actual: {:?}",
        b"sh:hello", output.stdout
    );

    let custom_directory = Path::new("custom-scripts");
    let bash_script = workspace.install_script_in(
        custom_directory,
        "bash-script",
        &bash,
        r#"printf 'bash:%s:%s' "${BASH_VERSION:+set}" "$1""#,
    );
    let expected_directory = workspace.root().join(custom_directory);
    assert!(
        bash_script.is_absolute(),
        "input: workspace-relative script directory {custom_directory:?}; expected absolute script path; actual: {bash_script:?}"
    );
    assert!(
        bash_script.starts_with(&expected_directory),
        "input: workspace-relative script directory {custom_directory:?}; expected: script under {expected_directory:?}; actual: {bash_script:?}"
    );
    assert_eq!(
        fs::metadata(&bash_script)
            .unwrap_or_else(|error| {
                panic!("input: installed script {bash_script:?}; expected: metadata; actual error: {error}")
            })
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "input: installed script {bash_script:?}; expected: executable mode 0755; actual: different mode"
    );
    let bash_contents = fs::read_to_string(&bash_script).unwrap_or_else(|error| {
        panic!("input: installed script {bash_script:?}; expected: readable; actual error: {error}")
    });
    assert!(
        bash_contents.starts_with(&format!("#!{}\n", bash.display())),
        "input: installed script {bash_script:?}; expected: shebang for {}; actual contents: {bash_contents:?}",
        bash.display()
    );
    let output = Command::new(&bash_script)
        .arg("world")
        .output()
        .unwrap_or_else(|error| {
            panic!("input: installed script {bash_script:?}; expected: executable; actual error: {error}")
        });
    assert!(
        output.status.success(),
        "input: installed script {bash_script:?}; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"bash:set:world",
        "input: installed bash script; expected stdout {:?}; actual: {:?}",
        b"bash:set:world", output.stdout
    );
}

#[test]
fn default_path_places_installed_tools_first_and_preserves_host_utilities() {
    let sh = find_program_on_path("sh")
        .unwrap_or_else(|| panic!("input: host PATH; expected: sh executable; actual: missing"));
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let installed_cat = workspace.install_tool("cat", &sh, "printf 'installed-cat'");
    assert_eq!(
        installed_cat.parent(),
        Some(workspace.bin_dir()),
        "input: installed tool path {installed_cat:?}; expected: inside workspace bin directory {:?}; actual: different parent",
        workspace.bin_dir()
    );

    let output = workspace
        .prepare_command("cat", &project)
        .run("installed tool precedence");
    assert!(
        output.status.success(),
        "input: prepared command resolving installed cat; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"installed-cat",
        "input: prepared command resolving cat; expected: workspace tool stdout {:?}; actual: {:?}",
        b"installed-cat", output.stdout
    );

    let output = workspace
        .prepare_command("sh", &project)
        .args(["-c", "printf 'host-shell'"])
        .run("host utility preservation");
    assert!(
        output.status.success(),
        "input: prepared command resolving host sh; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"host-shell",
        "input: preserved host utility; expected stdout {:?}; actual: {:?}",
        b"host-shell", output.stdout
    );

    let output = workspace
        .prepare_command("sh", &project)
        .args(["-c", r#"printf '%s' "$PATH""#])
        .run("prepared PATH inspection");
    assert!(
        output.status.success(),
        "input: prepared PATH inspection; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let path_text = String::from_utf8(output.stdout).unwrap_or_else(|error| {
        panic!("input: prepared PATH output; expected: UTF-8; actual error: {error}")
    });
    let entries: Vec<PathBuf> = env::split_paths(OsStr::new(&path_text)).collect();
    assert_eq!(
        entries.first().map(PathBuf::as_path),
        Some(workspace.bin_dir()),
        "input: prepared default PATH; expected: first entry {:?}; actual entries: {entries:?}",
        workspace.bin_dir()
    );
    let host_path = env::var_os("PATH").unwrap_or_default();
    let host_entries: Vec<PathBuf> = env::split_paths(&host_path).collect();
    assert_eq!(
        &entries[1..],
        host_entries.as_slice(),
        "input: prepared default PATH; expected: host entries {host_entries:?} after workspace bin; actual entries: {entries:?}"
    );
}

#[test]
fn isolated_path_exposes_only_installed_tools_and_required_utilities() {
    let sh = find_program_on_path("sh")
        .unwrap_or_else(|| panic!("input: host PATH; expected: sh executable; actual: missing"));
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    workspace.install_tool("fake-tool", &sh, "printf 'isolated-tool'");

    let output = workspace
        .prepare_command("fake-tool", &project)
        .path_mode(PathMode::Isolated)
        .run("isolated installed tool");
    assert!(
        output.status.success(),
        "input: isolated prepared command resolving installed tool; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"isolated-tool",
        "input: isolated prepared command; expected stdout {:?}; actual: {:?}",
        b"isolated-tool", output.stdout
    );

    let output = workspace
        .prepare_command(&sh, &project)
        .path_mode(PathMode::Isolated)
        .args(["-c", r#"printf '%s' "$PATH""#])
        .run("isolated PATH inspection");
    assert!(
        output.status.success(),
        "input: isolated PATH inspection; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let path_text = String::from_utf8(output.stdout).unwrap_or_else(|error| {
        panic!("input: isolated PATH output; expected: UTF-8; actual error: {error}")
    });
    let entries: Vec<PathBuf> = env::split_paths(OsStr::new(&path_text)).collect();
    assert_eq!(
        entries.len(),
        2,
        "input: isolated PATH; expected: workspace bin and isolated utilities only; actual entries: {entries:?}"
    );
    assert_eq!(
        entries[0],
        workspace.bin_dir(),
        "input: isolated PATH first entry; expected: {:?}; actual: {:?}",
        workspace.bin_dir(),
        entries[0]
    );
    let utilities = &entries[1];
    for utility in ISOLATED_UTILITIES {
        let link = utilities.join(utility);
        let metadata = fs::symlink_metadata(&link).unwrap_or_else(|error| {
            panic!(
                "input: isolated utility link {link:?}; expected: symlink metadata; actual error: {error}"
            )
        });
        assert!(
            metadata.file_type().is_symlink(),
            "input: isolated utility {utility:?}; expected: symlink to host utility; actual mode: {:o}",
            metadata.permissions().mode()
        );
        let resolved = fs::canonicalize(&link).unwrap_or_else(|error| {
            panic!(
                "input: isolated utility link {link:?}; expected: resolvable target; actual error: {error}"
            )
        });
        assert!(
            resolved.is_file(),
            "input: isolated utility {utility:?}; expected: executable regular file at {resolved:?}; actual: not a file"
        );
    }

    let output = workspace
        .prepare_command(&sh, &project)
        .path_mode(PathMode::Isolated)
        .args([
            "-c",
            "cat; mkdir utility-check; rm -r utility-check; sleep 0; printf 'utilities-ok'",
        ])
        .run("isolated utility availability");
    assert!(
        output.status.success(),
        "input: isolated utility command; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"utilities-ok",
        "input: isolated utility command; expected stdout {:?}; actual: {:?}",
        b"utilities-ok", output.stdout
    );
}

#[test]
fn isolated_path_hides_unavailable_host_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let hidden_tool = ["true", "ls", "uname", "dirname"]
        .into_iter()
        .find(|candidate| {
            !ISOLATED_UTILITIES.contains(candidate)
                && find_program_on_path(candidate).is_some()
        })
        .unwrap_or_else(|| {
            panic!(
                "input: host PATH; expected: one host program outside {ISOLATED_UTILITIES:?}; actual: none found"
            )
        });
    let mut command = workspace
        .prepare_command(hidden_tool, &project)
        .path_mode(PathMode::Isolated)
        .build();
    let error = match command.output() {
        Ok(output) => panic!(
            "input: hidden host tool {hidden_tool:?} in isolated PATH; expected: spawn failure; actual status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(error) => error,
    };
    assert_eq!(
        error.kind(),
        io::ErrorKind::NotFound,
        "input: hidden host tool {hidden_tool:?} in isolated PATH; expected: NotFound; actual error: {error}"
    );
}

#[test]
fn prepared_commands_remove_inherited_nix_moat_variables_and_preserve_explicit_environment() {
    if env::var_os("SELFTEST_ENV_CHILD").is_some() {
        assert_inherited_nix_moat_environment_cleared();
        println!("SELFTEST_ENV_CHILD_OK");
        return;
    }
    let current_exe = env::current_exe().unwrap_or_else(|error| {
        panic!("input: current test executable; expected: resolvable path; actual error: {error}")
    });
    let test_name = "workspace_tests::prepared_commands_remove_inherited_nix_moat_variables_and_preserve_explicit_environment";
    let mut command = Command::new(&current_exe);
    command
        .args(["--exact", test_name, "--nocapture"])
        .env("SELFTEST_ENV_CHILD", "1")
        .env("__NIX_MOAT_LEAK", "leaked")
        .env("__NIX_MOAT_LAUNCHER_CONFIG", "leaked-config")
        .env("__NIX_MOAT_PROBE_TIMEOUT", "0")
        .env("SELFTEST_HOST_ENV", "preserved-host");
    let output =
        crate::support::process::run_command(&mut command, "inherited environment child selftest");
    assert!(
        output.status.success(),
        "input: child selftest {test_name}; expected: success; actual status: {:?}; stdout: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("SELFTEST_ENV_CHILD_OK"),
        "input: child selftest {test_name}; expected: child mode success marker; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn assert_inherited_nix_moat_environment_cleared() {
    assert_eq!(
        env::var("__NIX_MOAT_LEAK").as_deref(),
        Ok("leaked"),
        "input: child selftest inherited environment; expected: __NIX_MOAT_LEAK leak setup; actual: different value"
    );
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let leftover = workspace
        .prepare_command("sh", &project)
        .args([
            "-c",
            r#"env | while IFS= read -r line; do case "$line" in __NIX_MOAT_*) printf 'leaked:%s\n' "$line";; esac; done; printf 'host=%s' "${SELFTEST_HOST_ENV-<unset>}""#,
        ])
        .run("inherited __NIX_MOAT clearing selftest");
    assert!(
        leftover.status.success(),
        "input: inherited environment probe; expected: success; actual status: {:?}; stderr: {:?}",
        leftover.status,
        String::from_utf8_lossy(&leftover.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&leftover.stdout),
        "host=preserved-host",
        "input: prepared command with inherited __NIX_MOAT_* variables; expected: all removed and unrelated host env preserved; actual stdout: {:?}",
        String::from_utf8_lossy(&leftover.stdout)
    );

    let explicit = workspace
        .prepare_command("sh", &project)
        .args([
            "-c",
            r#"printf 'project=%s failure=%s' "${__NIX_MOAT_PROJECT_ROOT-<unset>}" "${FAKE_FAILURE-<unset>}""#,
        ])
        .env("__NIX_MOAT_PROJECT_ROOT", "/explicit/project/root")
        .env("FAKE_FAILURE", "injected-failure")
        .run("explicit environment selftest");
    assert!(
        explicit.status.success(),
        "input: explicit environment probe; expected: success; actual status: {:?}; stderr: {:?}",
        explicit.status,
        String::from_utf8_lossy(&explicit.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&explicit.stdout),
        "project=/explicit/project/root failure=injected-failure",
        "input: prepared command with explicit suite environment; expected: explicit variables set; actual stdout: {:?}",
        String::from_utf8_lossy(&explicit.stdout)
    );
}

#[test]
fn workspace_command_env_reaches_prepared_commands_and_can_be_overridden_or_removed() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let log_path = workspace.root().join("fake-tool.log");
    workspace.register_command_env("FAKE_TOOL_LOG", log_path.as_os_str());

    let script = r#"printf '%s' "${FAKE_TOOL_LOG-<unset>}""#;
    let output = workspace
        .prepare_command("sh", &project)
        .args(["-c", script])
        .run("workspace env injection");
    assert!(
        output.status.success(),
        "input: workspace env injection; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = String::from_utf8_lossy(&output.stdout);
    let expected = log_path.to_string_lossy();
    assert_eq!(
        actual.as_ref(),
        expected.as_ref(),
        "input: registered workspace env; expected: {expected:?}; actual: {actual:?}"
    );

    let output = workspace
        .prepare_command("sh", &project)
        .args(["-c", script])
        .env("FAKE_TOOL_LOG", "caller-override")
        .run("caller env override");
    assert!(
        output.status.success(),
        "input: caller env override; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "caller-override",
        "input: caller override of workspace env; expected: caller value; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    let output = workspace
        .prepare_command("sh", &project)
        .args(["-c", script])
        .env_remove("FAKE_TOOL_LOG")
        .run("caller env removal");
    assert!(
        output.status.success(),
        "input: caller env removal; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "<unset>",
        "input: caller removal of workspace env; expected: variable unset; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    workspace.register_command_env("FAKE_TOOL_LOG", "replaced-value");
    let output = workspace
        .prepare_command("sh", &project)
        .args(["-c", script])
        .run("workspace env replacement");
    assert!(
        output.status.success(),
        "input: workspace env replacement; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "replaced-value",
        "input: re-registered workspace env; expected: replacement value; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn prepared_commands_run_with_stdin_and_timeout_through_process_runner() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .prepare_command("sh", &project)
        .args(["-c", "cat; printf ' done'"])
        .run_with_stdin(
            StdinInput::Bytes(b"prepared-input".to_vec()),
            "prepared stdin run",
        );
    assert!(
        output.status.success(),
        "input: prepared command with stdin; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"prepared-input done",
        "input: prepared command stdin; expected stdout {:?}; actual: {:?}",
        b"prepared-input done", output.stdout
    );

    let output = workspace
        .prepare_command("sh", &project)
        .args(["-c", "cat; printf ' timed'"])
        .run_with_stdin_timeout(
            StdinInput::Bytes(b"timed-input".to_vec()),
            Duration::from_secs(5),
            "prepared stdin timeout run",
        );
    assert!(
        output.status.success(),
        "input: prepared command with stdin timeout override; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"timed-input timed",
        "input: prepared command stdin timeout override; expected stdout {:?}; actual: {:?}",
        b"timed-input timed", output.stdout
    );

    let output = workspace
        .prepare_command("sh", &project)
        .args(["-c", "printf 'prepared-timeout-run'"])
        .run_with_timeout(Duration::from_secs(5), "prepared timeout run");
    assert!(
        output.status.success(),
        "input: prepared command with timeout; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"prepared-timeout-run",
        "input: prepared command timeout run; expected stdout {:?}; actual: {:?}",
        b"prepared-timeout-run", output.stdout
    );
}

#[test]
fn prepared_command_diagnostics_include_command_working_directory_and_environment_context() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    workspace.register_command_env("FAKE_TOOL_LOG", "/workspace/tool.log");
    let missing = workspace.root().join("missing-tool");
    let context = "prepared diagnostic selftest";
    let command = workspace
        .prepare_command(&missing, &project)
        .arg("--flag")
        .env("__NIX_MOAT_PROJECT_ROOT", "/explicit/project/root")
        .env("FAKE_FAILURE", "injected-failure")
        .path_mode(PathMode::Isolated);

    let message = catch_panic_message(move || {
        let _ = command.run(context);
    });

    assert!(
        message.contains(context),
        "input: prepared command panic message; expected: context {context:?}; actual: {message:?}"
    );
    assert!(
        message.contains("failed to spawn command"),
        "input: prepared command panic message; expected: spawn failure operation; actual: {message:?}"
    );
    let missing_text = missing.to_string_lossy();
    assert!(
        message.contains(missing_text.as_ref()),
        "input: prepared command panic message; expected: command {missing_text:?}; actual: {message:?}"
    );
    assert!(
        message.contains("--flag"),
        "input: prepared command panic message; expected: argument \"--flag\"; actual: {message:?}"
    );
    let project_text = project.to_string_lossy();
    assert!(
        message.contains(project_text.as_ref()),
        "input: prepared command panic message; expected: working directory {project_text:?}; actual: {message:?}"
    );
    assert!(
        message.contains("__NIX_MOAT_PROJECT_ROOT=/explicit/project/root"),
        "input: prepared command panic message; expected: __NIX_MOAT_PROJECT_ROOT environment context; actual: {message:?}"
    );
    assert!(
        message.contains("FAKE_FAILURE=injected-failure"),
        "input: prepared command panic message; expected: FAKE_FAILURE environment context; actual: {message:?}"
    );
    assert!(
        message.contains("FAKE_TOOL_LOG=/workspace/tool.log"),
        "input: prepared command panic message; expected: workspace environment context; actual: {message:?}"
    );
    assert!(
        message.contains("path mode Isolated"),
        "input: prepared command panic message; expected: isolated PATH mode context; actual: {message:?}"
    );
}

#[test]
fn cleanup_ordering_stops_children_and_responders_before_workspace_root_removal() {
    let workspace = Workspace::new();
    let root = workspace.root().to_path_buf();
    let project = workspace.create_project("project");
    let mut command = workspace
        .prepare_command("sh", &project)
        .args(["-c", "exec sleep 30"])
        .build();
    let child = RunningChild::spawn(&mut command, "cleanup ordering child");
    let pid = child.pid();
    assert!(
        process_exists(pid),
        "input: cleanup ordering child {pid}; expected: running after spawn; actual: /proc/{pid} missing"
    );

    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let responder_root = root.clone();
    let responder = thread::spawn(move || {
        let _ = stop_rx.recv();
        responder_root.is_dir()
    });

    child.kill();
    wait_until_process_gone(pid, "cleanup ordering child");
    stop_tx.send(()).unwrap_or_else(|error| {
        panic!("input: responder stop channel; expected: send succeeds; actual error: {error}")
    });
    let root_existed_when_stopped = responder.join().unwrap_or_else(|_| {
        panic!("input: responder thread; expected: finished cleanly; actual: panicked")
    });
    assert!(
        root_existed_when_stopped,
        "input: workspace root {root:?}; expected: still present while adapter stopped responders and children; actual: missing"
    );
    assert!(
        root.join("project").is_dir(),
        "input: workspace root {root:?}; expected: project remains until workspace drop; actual: missing"
    );

    drop(workspace);

    assert!(
        !root.exists(),
        "input: dropped workspace root {root:?}; expected: tree removed after adapter cleanup; actual: path still exists"
    );
}
