//! Container lifecycle, host devshell re-entry, moat client forwarding, and
//! moat devshell cache observations for the end-to-end check.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::fixture::{EvaluatedFixture, verify_fixture_checkout_unchanged};
use crate::harness::{
    FIXTURE_FORWARDED_ENV, FIXTURE_MOAT_OUTPUT, FIXTURE_MOAT_TOOL, HOST_SHELL, Phase,
    SERVER_READY_TIMEOUT, TestWorkspace, assert_has_line, assert_nix_store_invocation_count,
    assert_podman_subcommand_count, log_line_count, output_text, output_value, path_text,
    podman_image_exists, run_interactive_pty, run_ok, sha256_hex, shell_quote,
};

const CACHE_ARTIFACTS: [&str; 4] = ["metadata", "env.sh", "closure-paths", "profile.export"];
const CACHE_PROFILE_LINK: &str = "profile";

#[derive(Debug, Clone, Copy)]
pub(crate) struct LifecycleWork {
    image_realizations: usize,
    image_loads: usize,
    container_creates: usize,
    container_starts: usize,
}

impl LifecycleWork {
    pub(crate) const NONE: Self = Self {
        image_realizations: 0,
        image_loads: 0,
        container_creates: 0,
        container_starts: 0,
    };

    pub(crate) const CREATE_FROM_IMAGE: Self = Self {
        image_realizations: 1,
        image_loads: 1,
        container_creates: 1,
        container_starts: 1,
    };

    pub(crate) const START_EXISTING: Self = Self {
        image_realizations: 0,
        image_loads: 0,
        container_creates: 0,
        container_starts: 1,
    };
}

pub(crate) fn assert_lifecycle_work(
    workspace: &TestWorkspace,
    context: &str,
    expected: LifecycleWork,
) {
    assert_nix_store_invocation_count(
        workspace,
        expected.image_realizations,
        &format!("{context}; pinned moat image realization count"),
    );
    assert_podman_subcommand_count(
        workspace,
        "load",
        expected.image_loads,
        &format!("{context}; pinned moat image load count"),
    );
    assert_podman_subcommand_count(
        workspace,
        "create",
        expected.container_creates,
        &format!("{context}; container creation count"),
    );
    assert_podman_subcommand_count(
        workspace,
        "start",
        expected.container_starts,
        &format!("{context}; container start count"),
    );
}

fn run_host_devshell_script(
    workspace: &TestWorkspace,
    shell: &str,
    marker: &str,
    script_tail: &str,
    context: &str,
) -> Output {
    workspace.reset_tool_logs();
    let script = if script_tail.is_empty() {
        format!("printf '{marker}\\n'")
    } else {
        format!("printf '{marker}\\n'\n{script_tail}")
    };
    let mut command = nix_develop(workspace, &workspace.project, shell, &["sh", "-c", &script]);
    let output = run_ok(&mut command, context);
    assert_has_line(
        &output_text(&output.stdout),
        marker,
        &format!(
            "{context}; fixture host devshell command should run; expected line: {marker:?}; actual stdout: {:?}",
            output_text(&output.stdout)
        ),
    );
    output
}

pub(crate) fn run_host_entry(
    workspace: &TestWorkspace,
    shell: &str,
    marker: &str,
    context: &str,
) -> Output {
    let _phase = Phase::new(format!("host_entry/{shell}/{marker}"));
    run_host_devshell_script(workspace, shell, marker, "", context)
}

pub(crate) fn run_host_entry_with_moat_command(
    workspace: &TestWorkspace,
    shell: &str,
    marker: &str,
    capture_name: &str,
    moat_args: &[&str],
    context: &str,
) -> MoatInvocation {
    let _phase = Phase::new(format!("host_entry_with_moat/{shell}/{marker}"));
    // Keep both old failure contexts verbatim now that one host devshell entry
    // starts the entry marker and forwards the moat command.
    let context = format!(
        "{context}; host devshell moat invocation '{capture_name}' in shell '{shell}' should succeed"
    );
    let capture = prepare_moat_capture(workspace, capture_name);
    let moat_script = moat_capture_script(moat_args, &capture);
    run_host_devshell_script(workspace, shell, marker, &moat_script, &context);
    read_moat_capture(&capture)
}

pub(crate) fn nix_develop(
    workspace: &TestWorkspace,
    project: &Path,
    shell: &str,
    command_args: &[&str],
) -> Command {
    verify_fixture_checkout_unchanged(project);
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .arg("develop")
        .arg(format!(".#{shell}"))
        .arg("--command")
        .args(command_args);
    workspace.with_tool_wrappers(&mut command);
    command
}

pub(crate) fn verify_fresh_host_entry(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    container: &str,
    capture_name: &str,
) -> MoatInvocation {
    let _phase = Phase::new("verify_fresh_host_entry");
    let invocation = run_host_entry_with_moat_command(
        workspace,
        HOST_SHELL,
        "host-entry",
        capture_name,
        &[FIXTURE_MOAT_TOOL],
        "fresh fixture host devshell entry should succeed",
    );
    assert_lifecycle_work(
        workspace,
        "fresh host devshell entry",
        LifecycleWork::CREATE_FROM_IMAGE,
    );
    assert!(
        workspace.container_exists(container),
        "fresh host devshell entry must create moat container '{container}'"
    );
    assert_eq!(
        workspace.inspect_container(container, "{{.State.Running}}"),
        "true",
        "fresh host devshell entry must start moat container '{container}'"
    );
    assert_container_image(workspace, fixture, container);
    let socket = workspace.project.join(".nix-moat/server.sock");
    wait_for_server_ready(workspace, container, &socket, SERVER_READY_TIMEOUT);
    invocation
}

fn assert_container_image(workspace: &TestWorkspace, fixture: &EvaluatedFixture, container: &str) {
    let image_name = workspace.inspect_container(container, "{{.ImageName}}");
    assert!(
        image_name.ends_with(&fixture.image_ref),
        "container '{container}' must use the fixture's pinned nix-moat image; expected ImageName ending with {:?}; actual: {image_name:?}",
        fixture.image_ref
    );
    assert!(
        podman_image_exists(workspace, &image_name),
        "pinned moat image '{image_name}' must be loaded into Podman"
    );
}

fn assert_container_id(
    workspace: &TestWorkspace,
    container: &str,
    expected_id: &str,
    context: &str,
) {
    let actual_container_id = workspace.inspect_container(container, "{{.Id}}");
    assert_eq!(
        actual_container_id, expected_id,
        "{context}; expected container id: {expected_id}; actual container id: {actual_container_id}"
    );
}

fn assert_container_running(
    workspace: &TestWorkspace,
    container: &str,
    context: &str,
    expectation: &str,
) {
    let actual_running = workspace.inspect_container(container, "{{.State.Running}}");
    assert_eq!(
        actual_running, "true",
        "{context}; {expectation}; expected running: true; actual running: {actual_running}"
    );
}

fn assert_container_reused_while_running(
    workspace: &TestWorkspace,
    container: &str,
    container_id: &str,
    context: &str,
) {
    assert_lifecycle_work(workspace, context, LifecycleWork::NONE);
    assert_container_id(workspace, container, container_id, context);
    assert_container_running(
        workspace,
        container,
        context,
        &format!("moat container '{container}' must remain running"),
    );
}

pub(crate) fn verify_forward_env_delivery(
    workspace: &TestWorkspace,
    container: &str,
    container_id: &str,
    capture_name: &str,
    expected_invocations: usize,
) {
    let _phase = Phase::new("verify_forward_env_delivery");
    let context = "entering host devshell with configured forwardEnv";
    let preserved_cache = snapshot_moat_devshell_cache(&workspace.project, context);
    let invocation = run_host_entry_with_moat_command(
        workspace,
        "host-forward-env",
        "reentered-forward-env",
        capture_name,
        &[FIXTURE_MOAT_TOOL],
        &format!("{context}; host devshell entry should succeed"),
    );
    assert_container_reused_while_running(workspace, container, container_id, context);
    assert_moat_devshell_cache_restored(
        &workspace.project,
        &preserved_cache,
        &format!(
            "{context}; changing forwardEnv must not recreate the moat container or regenerate the moat devshell cache"
        ),
    );
    assert_eq!(
        invocation.status,
        0,
        "{context}; expected forwarded command status 0; actual status: {}; stdout: {:?}; stderr: {:?}",
        invocation.status,
        output_text(&invocation.stdout),
        output_text(&invocation.stderr)
    );
    let expected_stdout = format!("forwarded={FIXTURE_FORWARDED_ENV}\n");
    let actual_stdout = output_text(&invocation.stdout);
    assert_eq!(
        actual_stdout, expected_stdout,
        "{context}; expected forwarded command to observe configured forwardEnv value including shell-sensitive characters; actual stdout: {actual_stdout:?}"
    );
    let actual_stderr = output_text(&invocation.stderr);
    assert!(
        actual_stderr.is_empty(),
        "{context}; expected empty moat client stderr; actual stderr: {actual_stderr:?}"
    );
    assert_fixture_moat_invocations_logged(
        workspace,
        container,
        expected_invocations,
        Duration::from_secs(30),
        "moat server must log the configured-environment forwarded command",
    );
}

pub(crate) fn verify_running_container_reuse(
    workspace: &TestWorkspace,
    container: &str,
    container_id: &str,
    capture_name: &str,
) -> MoatInvocation {
    let _phase = Phase::new(format!("verify_running_container_reuse/{HOST_SHELL}"));
    let context = "re-entering host devshell with a running moat container";
    let invocation = run_host_entry_with_moat_command(
        workspace,
        HOST_SHELL,
        "reentered-running",
        capture_name,
        &[FIXTURE_MOAT_TOOL],
        &format!("{context}; host devshell entry should succeed"),
    );
    assert_container_reused_while_running(workspace, container, container_id, context);
    invocation
}

pub(crate) fn verify_running_container_reuse_in_shell(
    workspace: &TestWorkspace,
    shell: &str,
    marker: &str,
    container: &str,
    container_id: &str,
    context: &str,
) {
    let _phase = Phase::new(format!("verify_running_container_reuse/{shell}"));
    let _ = run_host_entry(
        workspace,
        shell,
        marker,
        &format!("{context}; host devshell entry should succeed"),
    );
    assert_container_reused_while_running(workspace, container, container_id, context);
}

fn stop_container_for_restart(workspace: &TestWorkspace, container: &str) {
    let _stop_phase = Phase::new("stop_container");
    workspace.podman_ok(
        &["stop", "--time", "2", container],
        "stopping the moat container should succeed",
    );
    let stopped_running = workspace.inspect_container(container, "{{.State.Running}}");
    assert_eq!(
        stopped_running, "false",
        "moat container '{container}' should be stopped before testing restart; expected running: false; actual running: {stopped_running}"
    );
}

fn assert_container_restarted_after_stop(
    workspace: &TestWorkspace,
    container: &str,
    container_id: &str,
    context: &str,
) {
    assert_lifecycle_work(workspace, context, LifecycleWork::START_EXISTING);
    assert_container_id(workspace, container, container_id, context);
    assert_container_running(
        workspace,
        container,
        context,
        &format!("restarted moat container '{container}' must be running"),
    );
}

pub(crate) fn verify_stopped_container_restart(
    workspace: &TestWorkspace,
    container: &str,
    container_id: &str,
    capture_name: &str,
) -> MoatInvocation {
    let _phase = Phase::new(format!("verify_stopped_container_restart/{HOST_SHELL}"));
    let context = "re-entering host devshell with a stopped moat container";
    stop_container_for_restart(workspace, container);
    let invocation = run_host_entry_with_moat_command(
        workspace,
        HOST_SHELL,
        "reentered-stopped",
        capture_name,
        &[FIXTURE_MOAT_TOOL],
        &format!("{context}; host devshell entry should succeed"),
    );
    assert_container_restarted_after_stop(workspace, container, container_id, context);
    invocation
}

pub(crate) fn verify_stopped_container_restart_in_shell(
    workspace: &TestWorkspace,
    shell: &str,
    marker: &str,
    container: &str,
    container_id: &str,
    context: &str,
) {
    let _phase = Phase::new(format!("verify_stopped_container_restart/{shell}"));
    stop_container_for_restart(workspace, container);
    let _ = run_host_entry(
        workspace,
        shell,
        marker,
        &format!("{context}; host devshell entry should succeed"),
    );
    assert_container_restarted_after_stop(workspace, container, container_id, context);
}

fn teardown_container_preserving_cache(
    workspace: &TestWorkspace,
    container: &str,
) -> MoatDevshellCacheSnapshot {
    let moat_dir = workspace.project.join(".nix-moat");
    assert_cache_published(&moat_dir);
    let preserved_cache =
        snapshot_moat_devshell_cache(&workspace.project, "before manual teardown");

    {
        let _remove_phase = Phase::new("remove_container");
        workspace.podman_ok(
            &["rm", "--force", container],
            "manual teardown should remove the moat container",
        );
        assert!(
            !workspace.container_exists(container),
            "manual teardown must remove the moat container; expected missing container: '{container}'; actual: container still exists"
        );
    }
    let after_teardown = snapshot_moat_devshell_cache(&workspace.project, "after manual teardown");
    assert_eq!(
        after_teardown, preserved_cache,
        "manual teardown must leave the moat devshell cache intact; expected preserved cache: {preserved_cache:?}; actual cache: {after_teardown:?}"
    );
    preserved_cache
}

fn assert_recreated_container(
    workspace: &TestWorkspace,
    container: &str,
    old_container_id: &str,
    context: &str,
) {
    assert_lifecycle_work(workspace, context, LifecycleWork::CREATE_FROM_IMAGE);
    assert!(
        workspace.container_exists(container),
        "{context}; expected new moat container '{container}' to exist; actual: container missing"
    );
    let new_container_id = workspace.inspect_container(container, "{{.Id}}");
    assert_ne!(
        new_container_id, old_container_id,
        "{context}; expected new container id different from old container id: {old_container_id}; actual new container id: {new_container_id}"
    );
    assert_container_running(
        workspace,
        container,
        context,
        &format!("new moat container '{container}' must be running"),
    );
}

fn reenter_after_manual_teardown<T>(
    workspace: &TestWorkspace,
    container: &str,
    old_container_id: &str,
    context: &str,
    run_entry: impl FnOnce() -> T,
) -> (MoatDevshellCacheSnapshot, T) {
    let preserved_cache = teardown_container_preserving_cache(workspace, container);
    let entry_output = run_entry();
    assert_recreated_container(workspace, container, old_container_id, context);
    (preserved_cache, entry_output)
}

pub(crate) fn verify_manual_teardown_recreates_container(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    container: &str,
    old_container_id: &str,
    capture_name: &str,
) -> (MoatDevshellCacheSnapshot, MoatInvocation) {
    let _phase = Phase::new(format!(
        "verify_manual_teardown_recreates_container/{HOST_SHELL}"
    ));
    let context = "re-entering host devshell after manual teardown";
    let (preserved_cache, invocation) =
        reenter_after_manual_teardown(workspace, container, old_container_id, context, || {
            run_host_entry_with_moat_command(
                workspace,
                HOST_SHELL,
                "reentered-teardown",
                capture_name,
                &[FIXTURE_MOAT_TOOL],
                &format!("{context}; host devshell entry should succeed"),
            )
        });
    assert_container_image(workspace, fixture, container);
    (preserved_cache, invocation)
}

pub(crate) fn verify_manual_teardown_recreates_container_in_shell(
    workspace: &TestWorkspace,
    shell: &str,
    marker: &str,
    capture_name: &str,
    container: &str,
    old_container_id: &str,
    context: &str,
) -> (MoatDevshellCacheSnapshot, MoatInvocation) {
    let _phase = Phase::new(format!(
        "verify_manual_teardown_recreates_container/{shell}"
    ));
    reenter_after_manual_teardown(workspace, container, old_container_id, context, || {
        run_host_entry_with_moat_command(
            workspace,
            shell,
            marker,
            capture_name,
            &[FIXTURE_MOAT_TOOL],
            &format!("{context}; host devshell entry should succeed"),
        )
    })
}

fn fixed_runtime_wrapper_dir(workspace: &TestWorkspace) -> PathBuf {
    workspace.project.join(".nix-moat/command-wrapper-binaries")
}

fn assert_fixed_wrapper_dir(workspace: &TestWorkspace, wrapper_dir: &Path, context: &str) {
    let expected = fixed_runtime_wrapper_dir(workspace);
    assert_eq!(
        wrapper_dir, expected,
        "{context}; expected the fixed project-local runtime wrapper directory"
    );
}

fn assert_runtime_wrapper_script(wrapper_dir: &Path, name: &str, context: &str) -> PathBuf {
    let path = wrapper_dir.join(name);
    assert!(
        path.is_file(),
        "{context}; expected runtime wrapper {path:?} to exist"
    );
    let script = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("{context}; runtime wrapper {path:?} should be readable: {error}")
    });
    let expected = format!("#!/usr/bin/env bash\nexec moat {name} \"$@\"\n");
    assert_eq!(
        script, expected,
        "{context}; runtime wrapper {name:?} should invoke moat with the command name and forward all arguments"
    );
    let mode = fs::metadata(&path)
        .unwrap_or_else(|error| {
            panic!("{context}; runtime wrapper {path:?} should be inspectable: {error}")
        })
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o755,
        "{context}; runtime wrapper {name:?} should be mode 0755; actual mode: {mode:o}"
    );
    path
}

fn assert_absent_runtime_wrapper(wrapper_dir: &Path, name: &str, context: &str) {
    let path = wrapper_dir.join(name);
    assert!(
        path.symlink_metadata().is_err(),
        "{context}; runtime wrapper {name:?} must not exist at {path:?}"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "explicit host wrapper checks cover PATH precedence, fixed runtime directory, launcher wrappers, options, arguments, and exit status"
)]
pub(crate) fn verify_command_wrapper_host_devshell(workspace: &TestWorkspace, container: &str) {
    let _phase = Phase::new("verify_command_wrapper_host_devshell");
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let script = r#"
wrapper_dir="${__NIX_MOAT_PROJECT_ROOT}/.nix-moat/command-wrapper-binaries"
count_wrapper_entries() {
  count=0
  old_ifs=$IFS
  IFS=:
  for entry in $PATH; do
    if [ "$entry" = "$wrapper_dir" ]; then
      count=$((count + 1))
    fi
  done
  IFS=$old_ifs
  printf '%s' "$count"
}
printf 'wrapper_dir=%s\n' "$wrapper_dir"
old_ifs=$IFS
IFS=:
read -r -a path_entries <<< "$PATH"
IFS=$old_ifs
for path_index in 0 1 2 3 4 5 6 7 8; do
  printf 'path_%s=%s\n' "$path_index" "${path_entries[$path_index]-}"
done
printf 'wrapper_path_count_before=%s\n' "$(count_wrapper_entries)"
printf 'moat_path=%s\n' "$(command -v moat)"
printf 'moat_ctl_path=%s\n' "$(command -v moat-ctl)"
printf 'moat_tool_path=%s\n' "$(command -v moat-e2e-moat-tool)"
printf 'args_tool_path=%s\n' "$(command -v moat-e2e-args-tool)"
printf 'options_tool_path=%s\n' "$(command -v moat-e2e-options-tool)"
printf 'moat_wrapper_path=%s\n' "$(command -v moat-e2e-moat-wrapper)"
printf 'args_wrapper_path=%s\n' "$(command -v moat-e2e-args-wrapper)"
printf 'options_wrapper_path=%s\n' "$(command -v moat-e2e-options-wrapper)"
printf 'exit_wrapper_path=%s\n' "$(command -v moat-e2e-exit-wrapper)"
path_before_eval=$PATH
eval "$shellHook"
eval "$shellHook"
path_after_eval=$PATH
if [ "$path_before_eval" = "$path_after_eval" ]; then
  printf 'path_dedup=same\n'
else
  printf 'path_dedup=changed\n'
fi
printf 'wrapper_path_count_after=%s\n' "$(count_wrapper_entries)"
moat-e2e-moat-wrapper
args_status=0
moat-e2e-args-wrapper "one two" "it's" || args_status=$?
printf 'args_status=%s\n' "$args_status"
moat-e2e-exit-wrapper
exit_status=$?
printf 'exit_status=%s\n' "$exit_status"
moat-e2e-options-wrapper "option arg one" "it's"
options_status=$?
printf 'options_status=%s\n' "$options_status"
exit 0
"#;
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        "host-wrappers",
        &["bash", "-c", script],
    );
    let output = run_ok(
        &mut command,
        "host-wrappers devshell should enter via nix develop --command and run explicit wrappers and runtime wrappers",
    );
    assert_lifecycle_work(
        workspace,
        "host-wrappers devshell entry with a running current container",
        LifecycleWork::NONE,
    );
    assert_container_id(
        workspace,
        container,
        &container_id,
        "host-wrappers devshell entry should reuse the running container",
    );
    let stdout = output_text(&output.stdout);
    let value_for = |key: &str| output_value(&output, key, "host-wrappers");
    let wrapper_dir = PathBuf::from(value_for("wrapper_dir"));
    assert_fixed_wrapper_dir(workspace, &wrapper_dir, "host-wrappers");
    let wrapper_dir_text = wrapper_dir.to_string_lossy().into_owned();
    let moat_path = value_for("moat_path");
    let moat_ctl_path = value_for("moat_ctl_path");
    let moat_dir = Path::new(&moat_path)
        .parent()
        .expect("built-in moat path should have a bin directory")
        .to_string_lossy()
        .into_owned();
    let moat_ctl_dir = Path::new(&moat_ctl_path)
        .parent()
        .expect("built-in moat-ctl path should have a bin directory")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        value_for("path_0"),
        moat_dir,
        "the host shellHook must place the built-in moat bin directory first on PATH"
    );
    assert_eq!(
        value_for("path_1"),
        moat_ctl_dir,
        "the host shellHook must place the built-in moat-ctl bin directory second on PATH"
    );
    for (path_index, wrapper_key) in [
        (2, "moat_wrapper_path"),
        (3, "args_wrapper_path"),
        (4, "exit_wrapper_path"),
        (5, "options_wrapper_path"),
    ] {
        let wrapper_path = value_for(wrapper_key);
        let wrapper_parent = Path::new(&wrapper_path)
            .parent()
            .expect("explicit wrapper path should have a bin directory")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            value_for(&format!("path_{path_index}")),
            wrapper_parent,
            "the host shellHook must place explicit command wrapper bin directories in declaration order after built-in binaries"
        );
    }
    for path_index in [6, 7] {
        let reserved_wrapper_dir = value_for(&format!("path_{path_index}"));
        assert!(
            reserved_wrapper_dir.starts_with("/nix/store/")
                && reserved_wrapper_dir != moat_dir
                && reserved_wrapper_dir != moat_ctl_dir
                && !reserved_wrapper_dir.starts_with(&wrapper_dir_text),
            "explicit wrappers named moat and moat-ctl must remain after built-in binaries and before the runtime wrapper directory; actual path_{path_index}: {reserved_wrapper_dir:?}"
        );
    }
    assert_eq!(
        value_for("path_8"),
        wrapper_dir_text,
        "the host shellHook must place the runtime wrapper directory after built-in and explicit wrapper bin directories"
    );
    for key in ["wrapper_path_count_before", "wrapper_path_count_after"] {
        assert_eq!(
            value_for(key),
            "1",
            "{key} should count exactly one runtime wrapper directory entry after repeated shellHook evaluation; actual stdout: {stdout:?}"
        );
    }
    assert_has_line(
        &stdout,
        "path_dedup=same",
        "re-evaluating the host shellHook must deduplicate the runtime wrapper directory on PATH",
    );
    for wrapper in [
        "moat-e2e-moat-tool",
        "moat-e2e-args-tool",
        "moat-e2e-exit-tool",
        "moat-e2e-options-tool",
        "moat-e2e-reserved-tool",
    ] {
        assert_runtime_wrapper_script(&wrapper_dir, wrapper, "host-wrappers");
    }
    for excluded in [
        "moat",
        "moat-ctl",
        "moat-e2e-moat-wrapper",
        "moat-e2e-args-wrapper",
        "moat-e2e-exit-wrapper",
        "moat-e2e-options-wrapper",
    ] {
        assert_absent_runtime_wrapper(&wrapper_dir, excluded, "host-wrappers");
    }
    assert!(
        moat_path.starts_with("/nix/store/")
            && !moat_path.starts_with(&wrapper_dir_text)
            && !moat_path.contains("nix-moat-e2e-host-reserved-package"),
        "built-in moat must remain reachable ahead of explicit and host-package wrappers named moat; expected /nix/store built-in path outside runtime directory {wrapper_dir:?} and host package; actual: {moat_path:?}"
    );
    assert!(
        moat_ctl_path.starts_with("/nix/store/")
            && !moat_ctl_path.starts_with(&wrapper_dir_text)
            && !moat_ctl_path.contains("nix-moat-e2e-host-reserved-package"),
        "built-in moat-ctl must remain reachable ahead of explicit and host-package wrappers named moat-ctl; expected /nix/store built-in path outside runtime directory {wrapper_dir:?} and host package; actual: {moat_ctl_path:?}"
    );
    for (key, tool) in [
        ("moat_tool_path", "moat-e2e-moat-tool"),
        ("args_tool_path", "moat-e2e-args-tool"),
        ("options_tool_path", "moat-e2e-options-tool"),
    ] {
        assert_eq!(
            value_for(key),
            wrapper_dir.join(tool).to_string_lossy(),
            "{key} must select the launcher-published runtime wrapper for {tool}"
        );
    }
    for (key, wrapper) in [
        ("moat_wrapper_path", "moat-e2e-moat-wrapper"),
        ("args_wrapper_path", "moat-e2e-args-wrapper"),
        ("options_wrapper_path", "moat-e2e-options-wrapper"),
        ("exit_wrapper_path", "moat-e2e-exit-wrapper"),
    ] {
        let path = value_for(key);
        assert!(
            path.starts_with("/nix/store/")
                && !path.starts_with(&wrapper_dir_text)
                && !path.contains("nix-moat-e2e-host-package"),
            "explicit wrapper {wrapper:?} should resolve to its Nix-built host package ahead of project host packages and outside the runtime wrapper directory; expected /nix/store package path outside {wrapper_dir:?}, actual: {path:?}"
        );
    }
    let options_wrapper_script = fs::read_to_string(value_for("options_wrapper_path"))
        .unwrap_or_else(|error| {
            panic!("options explicit wrapper script should be readable: {error}")
        });
    assert!(
        options_wrapper_script.ends_with(
            "exec moat '--cwd' '/tmp' '-e' 'MOAT_E2E_WRAPPER_ENV=from-wrapper-options' 'moat-e2e-options-tool' \"$@\"\n"
        ),
        "explicit wrapper script must execute moat via PATH with options, fixed command tokens, and forwarded arguments; actual script: {options_wrapper_script:?}"
    );
    assert_has_line(
        &stdout,
        "moat-tool",
        "explicit wrapper should execute its declared command inside the moat devshell",
    );
    assert_has_line(
        &stdout,
        "args:one two it's",
        "explicit wrapper must forward arguments verbatim to the moat devshell command",
    );
    assert_has_line(
        &stdout,
        "args_status=0",
        "explicit wrapper command should exit successfully",
    );
    assert_has_line(
        &stdout,
        "failing",
        "explicit wrapper command output should be forwarded",
    );
    assert_has_line(
        &stdout,
        "exit_status=7",
        "explicit wrapper must preserve the wrapped command exit status",
    );
    assert_has_line(
        &stdout,
        "options-pwd:/tmp",
        "explicit wrapper must pass moat client options before the command so --cwd changes the command working directory",
    );
    assert_has_line(
        &stdout,
        "options-env:from-wrapper-options",
        "explicit wrapper must pass moat client options before the command so -e overrides the command environment",
    );
    assert_has_line(
        &stdout,
        "options-args:option arg one it's",
        "explicit wrapper must forward caller arguments verbatim after fixed command tokens",
    );
    assert_has_line(
        &stdout,
        "options_status=0",
        "explicit wrapper with moat client options should exit successfully",
    );
    for host_output in [
        "host-tool",
        "host-args-tool",
        "host-options-wrapper",
        "host-moat",
        "host-moat-ctl",
    ] {
        assert!(
            !stdout.lines().any(|line| line == host_output),
            "wrapper invocation must not run colliding host package output {host_output:?}; actual stdout: {stdout:?}"
        );
    }
    assert!(
        workspace
            .podman_log()
            .lines()
            .all(|line| line != "exec" && !line.starts_with("exec ")),
        "command wrapper host entry must not inspect packages with podman exec; podman log: {:?}",
        workspace.podman_log()
    );

    workspace.reset_tool_logs();
    let interactive_script = "printf 'interactive-entry-start\\n'\nmoat-e2e-moat-wrapper\nmoat-e2e-args-wrapper 'interactive arg'\nmoat-e2e-options-wrapper 'interactive opt'\nprintf 'interactive_options_status=%s\\n' \"$?\"\nmoat-e2e-exit-wrapper\nprintf 'interactive_exit_status=%s\\n' \"$?\"\nexit\n";
    let interactive_home = workspace.root.join("interactive-home");
    fs::create_dir_all(&interactive_home)
        .unwrap_or_else(|error| panic!("interactive home directory should be creatable: {error}"));
    let host_home = std::env::var_os("HOME").unwrap_or_default();
    let host_data_home = std::env::var_os("XDG_DATA_HOME").map_or_else(
        || PathBuf::from(&host_home).join(".local/share"),
        PathBuf::from,
    );
    let host_config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map_or_else(|| PathBuf::from(&host_home).join(".config"), PathBuf::from);
    let host_cache_home = std::env::var_os("XDG_CACHE_HOME")
        .map_or_else(|| PathBuf::from(&host_home).join(".cache"), PathBuf::from);
    verify_fixture_checkout_unchanged(&workspace.project);
    let mut interactive = Command::new("nix");
    interactive
        .current_dir(&workspace.project)
        .env("HOME", &interactive_home)
        .env("XDG_DATA_HOME", host_data_home)
        .env("XDG_CONFIG_HOME", host_config_home)
        .env("XDG_CACHE_HOME", host_cache_home)
        .args(["develop", ".#host-wrappers"]);
    let output = run_interactive_pty(
        workspace,
        &mut interactive,
        interactive_script,
        "interactive host-wrappers devshell",
    );
    assert!(
        output.status.success(),
        "interactive host-wrappers devshell should exit successfully; actual status: {:?}; stdout: {:?}",
        output.status,
        output_text(&output.stdout)
    );
    let stdout = output_text(&output.stdout).replace('\r', "\n");
    assert!(
        stdout.contains("interactive-entry-start"),
        "interactive host devshell entry should run stdin commands; actual stdout: {stdout:?}"
    );
    for expected in [
        "moat-tool",
        "args:interactive arg",
        "options-pwd:/tmp",
        "options-env:from-wrapper-options",
        "options-args:interactive opt",
        "interactive_options_status=0",
        "interactive_exit_status=7",
    ] {
        assert!(
            stdout.lines().any(|line| line.trim() == expected),
            "interactive host-wrappers entry should produce {expected:?}; actual stdout: {stdout:?}"
        );
    }
    assert_lifecycle_work(
        workspace,
        "interactive host-wrappers devshell entry with a running current container",
        LifecycleWork::NONE,
    );
    assert_container_id(
        workspace,
        container,
        &container_id,
        "interactive host-wrappers devshell entry should reuse the running container",
    );
}

pub(crate) fn verify_mixed_command_wrapper_host_devshell(
    workspace: &TestWorkspace,
    container: &str,
) {
    let _phase = Phase::new("verify_mixed_command_wrapper_host_devshell");
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let script = r#"
printf 'wrapper_dir=%s\n' "${__NIX_MOAT_PROJECT_ROOT}/.nix-moat/command-wrapper-binaries"
printf 'moat_tool_path=%s\n' "$(command -v moat-e2e-moat-tool)"
printf 'args_tool_path=%s\n' "$(command -v moat-e2e-args-tool)"
moat-e2e-moat-tool "mixed one"
moat-e2e-args-tool "mixed two"
exit 0
"#;
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        "host-mixed-wrappers",
        &["bash", "-c", script],
    );
    let output = run_ok(
        &mut command,
        "host-mixed-wrappers devshell should enter via nix develop --command and apply explicit wrapper precedence",
    );
    assert_lifecycle_work(
        workspace,
        "host-mixed-wrappers devshell entry with a running current container",
        LifecycleWork::NONE,
    );
    assert_container_id(
        workspace,
        container,
        &container_id,
        "host-mixed-wrappers devshell entry should reuse the running container",
    );
    let stdout = output_text(&output.stdout);
    let value_for = |key: &str| output_value(&output, key, "host-mixed-wrappers");
    let wrapper_dir = PathBuf::from(value_for("wrapper_dir"));
    assert_fixed_wrapper_dir(workspace, &wrapper_dir, "host-mixed-wrappers");
    let wrapper_dir_text = wrapper_dir.to_string_lossy().into_owned();
    for key in ["moat_tool_path", "args_tool_path"] {
        let path = value_for(key);
        assert!(
            path.starts_with("/nix/store/")
                && !path.starts_with(&wrapper_dir_text)
                && !path.contains("nix-moat-e2e-host-package"),
            "explicit wrapper {key} must take precedence over a same-named runtime wrapper and host package; expected /nix/store explicit wrapper path outside runtime directory {wrapper_dir:?}, actual: {path:?}"
        );
    }
    assert_runtime_wrapper_script(&wrapper_dir, "moat-e2e-moat-tool", "host-mixed-wrappers");
    assert_runtime_wrapper_script(&wrapper_dir, "moat-e2e-args-tool", "host-mixed-wrappers");
    assert_has_line(
        &stdout,
        "args:mixed one",
        "the first explicit wrapper moat-e2e-moat-tool should forward its fixed command and arguments inside the moat devshell",
    );
    assert_has_line(
        &stdout,
        "moat-tool",
        "the second explicit wrapper moat-e2e-args-tool should forward its fixed command inside the moat devshell",
    );
    assert!(
        !stdout.lines().any(|line| line == "args:mixed two"),
        "the same-named runtime wrapper must not run when an explicit wrapper takes precedence; actual stdout: {stdout:?}"
    );
    assert_eq!(
        stdout
            .lines()
            .filter(|line| *line == "args:mixed one")
            .count(),
        1,
        "the declared explicit wrapper should run exactly once for its invocation; actual stdout: {stdout:?}"
    );
    assert!(
        !stdout
            .lines()
            .any(|line| line == "host-tool" || line == "host-args-tool"),
        "mixed wrapper invocations must not execute colliding host package commands; actual stdout: {stdout:?}"
    );
    assert!(
        workspace
            .podman_log()
            .lines()
            .all(|line| line != "exec" && !line.starts_with("exec ")),
        "mixed wrapper host entry must not inspect packages with podman exec; podman log: {:?}",
        workspace.podman_log()
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "runtime package wrapper checks cover launcher publication, skipped entries, reserved names, PATH precedence, forwarding, environment, and exit status"
)]
pub(crate) fn verify_package_command_wrapper_host_devshell(
    workspace: &TestWorkspace,
    container: &str,
) {
    let _phase = Phase::new("verify_package_command_wrapper_host_devshell");
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let base_tool = workspace.root.join("bin").join("moat-e2e-moat-tool");
    fs::write(&base_tool, "#!/bin/sh\nprintf 'base-path-tool\\n'\n")
        .unwrap_or_else(|error| panic!("base PATH fixture tool should be writable: {error}"));
    fs::set_permissions(&base_tool, PermissionsExt::from_mode(0o755))
        .unwrap_or_else(|error| panic!("base PATH fixture tool should be executable: {error}"));
    let script = r#"
printf 'wrapper_dir=%s\n' "${__NIX_MOAT_PROJECT_ROOT}/.nix-moat/command-wrapper-binaries"
old_ifs=$IFS
IFS=:
read -r -a path_entries <<< "$PATH"
IFS=$old_ifs
printf 'path_0=%s\n' "${path_entries[0]-}"
printf 'path_1=%s\n' "${path_entries[1]-}"
printf 'path_2=%s\n' "${path_entries[2]-}"
printf 'moat_path=%s\n' "$(command -v moat)"
printf 'moat_ctl_path=%s\n' "$(command -v moat-ctl)"
printf 'moat_tool_path=%s\n' "$(command -v moat-e2e-moat-tool)"
printf 'args_tool_path=%s\n' "$(command -v moat-e2e-args-tool)"
printf 'exit_tool_path=%s\n' "$(command -v moat-e2e-exit-tool)"
printf 'options_tool_path=%s\n' "$(command -v moat-e2e-options-tool)"
printf 'inventory_tool_path=%s\n' "$(command -v moat-e2e-inventory-tool)"
printf 'inventory_link_path=%s\n' "$(command -v moat-e2e-inventory-link)"
printf 'good_tool_path=%s\n' "$(command -v moat-e2e-good-tool)"
printf 'reserved_tool_path=%s\n' "$(command -v moat-e2e-reserved-tool)"
for tool in moat-e2e-not-executable moat-e2e-broken-link ignored-dir; do
  if command -v "$tool" >/dev/null 2>&1; then
    printf '%s_visible=yes\n' "$tool"
  else
    printf '%s_visible=no\n' "$tool"
  fi
done
moat-e2e-moat-tool
moat-e2e-args-tool "package arg" "it's"
args_status=$?
printf 'args_status=%s\n' "$args_status"
moat-e2e-inventory-tool
moat-e2e-inventory-link
moat-e2e-good-tool
moat-e2e-reserved-tool
moat-e2e-options-tool "runtime option arg"
options_status=$?
printf 'options_status=%s\n' "$options_status"
moat-e2e-exit-tool
exit_status=$?
printf 'exit_status=%s\n' "$exit_status"
exit 0
"#;
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        "host-package-wrappers",
        &["bash", "-c", script],
    );
    let output = run_ok(
        &mut command,
        "host-package-wrappers devshell should enter via nix develop --command and run launcher-published runtime wrappers",
    );
    assert_lifecycle_work(
        workspace,
        "host-package-wrappers devshell entry with a running current container",
        LifecycleWork::NONE,
    );
    assert_container_id(
        workspace,
        container,
        &container_id,
        "host-package-wrappers devshell entry should reuse the running container",
    );
    let stdout = output_text(&output.stdout);
    let value_for = |key: &str| output_value(&output, key, "host-package-wrappers");
    let wrapper_dir = PathBuf::from(value_for("wrapper_dir"));
    assert_fixed_wrapper_dir(workspace, &wrapper_dir, "host-package-wrappers");
    let wrapper_dir_text = wrapper_dir.to_string_lossy().into_owned();
    let moat_path = value_for("moat_path");
    let moat_ctl_path = value_for("moat_ctl_path");
    let moat_dir = Path::new(&moat_path)
        .parent()
        .expect("built-in moat path should have a bin directory")
        .to_string_lossy()
        .into_owned();
    let moat_ctl_dir = Path::new(&moat_ctl_path)
        .parent()
        .expect("built-in moat-ctl path should have a bin directory")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        value_for("path_0"),
        moat_dir,
        "the host shellHook must place the built-in moat bin directory first on PATH"
    );
    assert_eq!(
        value_for("path_1"),
        moat_ctl_dir,
        "the host shellHook must place the built-in moat-ctl bin directory second on PATH"
    );
    assert_eq!(
        value_for("path_2"),
        wrapper_dir_text,
        "runtime wrapper directory must follow built-in binaries on PATH after the host shellHook"
    );
    for (key, wrapper) in [
        ("moat_tool_path", "moat-e2e-moat-tool"),
        ("args_tool_path", "moat-e2e-args-tool"),
        ("exit_tool_path", "moat-e2e-exit-tool"),
        ("options_tool_path", "moat-e2e-options-tool"),
        ("inventory_tool_path", "moat-e2e-inventory-tool"),
        ("inventory_link_path", "moat-e2e-inventory-link"),
        ("good_tool_path", "moat-e2e-good-tool"),
        ("reserved_tool_path", "moat-e2e-reserved-tool"),
    ] {
        assert_eq!(
            value_for(key),
            wrapper_dir.join(wrapper).to_string_lossy(),
            "{key} must select the launcher-published runtime wrapper {wrapper:?} from the fixed runtime directory"
        );
        assert_runtime_wrapper_script(&wrapper_dir, wrapper, "host-package-wrappers");
    }
    for skipped in [
        "moat",
        "moat-ctl",
        "moat-e2e-not-executable",
        "moat-e2e-broken-link",
        "ignored-dir",
        "bad name",
    ] {
        assert_absent_runtime_wrapper(&wrapper_dir, skipped, "host-package-wrappers");
    }
    assert!(
        moat_path.starts_with("/nix/store/")
            && !moat_path.starts_with(&wrapper_dir_text)
            && !moat_path.contains("nix-moat-e2e-host-reserved-package"),
        "built-in moat must remain reachable outside the runtime wrapper directory even when a contributed package contains a moat binary; actual: {moat_path:?}"
    );
    assert!(
        moat_ctl_path.starts_with("/nix/store/")
            && !moat_ctl_path.starts_with(&wrapper_dir_text)
            && !moat_ctl_path.contains("nix-moat-e2e-host-reserved-package"),
        "built-in moat-ctl must remain reachable outside the runtime wrapper directory even when a contributed package contains a moat-ctl binary; actual: {moat_ctl_path:?}"
    );
    assert_has_line(
        &stdout,
        "forwarded=runtime-wrapper-env",
        "runtime wrapper should preserve moat client forwarded environment delivery to the moat devshell command",
    );
    assert_has_line(
        &stdout,
        "args:package arg it's",
        "runtime wrapper must forward arguments verbatim to the wrapped command",
    );
    assert_has_line(
        &stdout,
        "args_status=0",
        "runtime wrapper command should exit successfully",
    );
    assert_has_line(
        &stdout,
        "valid-tool",
        "runtime wrapper should publish binaries with valid names from a package bin directory",
    );
    assert_has_line(
        &stdout,
        "reserved-tool",
        "runtime wrapper should publish non-reserved binaries from a contributed package",
    );
    let inventory_lines = stdout
        .lines()
        .filter(|line| line.trim() == "inventory-tool")
        .count();
    assert_eq!(
        inventory_lines, 2,
        "runtime wrappers for the inventory executable and its symlink should both run inside the moat devshell; actual stdout: {stdout:?}"
    );
    assert_has_line(
        &stdout,
        "options-env:unset",
        "runtime wrapper should not invent moat client environment options",
    );
    assert_has_line(
        &stdout,
        "options-args:runtime option arg",
        "runtime wrapper must forward arguments verbatim to the wrapped options fixture command",
    );
    assert_has_line(
        &stdout,
        "options_status=0",
        "runtime wrapper command should exit successfully",
    );
    assert_has_line(
        &stdout,
        "exit_status=7",
        "runtime wrapper must preserve the wrapped command exit status",
    );
    for expected in [
        "moat-e2e-not-executable_visible=no",
        "moat-e2e-broken-link_visible=no",
        "ignored-dir_visible=no",
    ] {
        assert_has_line(
            &stdout,
            expected,
            "unusable package bin entries must not expose runtime wrappers on PATH",
        );
    }
    assert!(
        !stdout.lines().any(|line| line.trim() == "host-tool"),
        "runtime wrapper must shadow the colliding host package output; actual stdout: {stdout:?}"
    );
    assert!(
        !stdout.lines().any(|line| line.trim() == "base-path-tool"),
        "runtime wrapper must shadow the colliding base PATH command output; actual stdout: {stdout:?}"
    );
    assert!(
        workspace
            .podman_log()
            .lines()
            .all(|line| line != "exec" && !line.starts_with("exec ")),
        "launcher-published runtime wrappers must not rely on podman exec package inspection; podman log: {:?}",
        workspace.podman_log()
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "contributed package change checks cover host wrapper updates, unchanged container and cache, runtime wrapper reuse, and normal cache rules"
)]
pub(crate) fn verify_contributed_command_wrapper_change_uses_existing_cache(
    workspace: &TestWorkspace,
    container: &str,
) {
    let _phase = Phase::new("verify_contributed_command_wrapper_change_uses_existing_cache");
    let context = "changing contributed command wrapper packages with the same moat devshell name";
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let preserved_cache = snapshot_moat_devshell_cache(&workspace.project, context);
    let wrapper_dir_before = fixed_runtime_wrapper_dir(workspace);
    let wrappers_before = directory_entry_names(&wrapper_dir_before);
    let script = r#"
printf 'wrapper_dir=%s\n' "${__NIX_MOAT_PROJECT_ROOT}/.nix-moat/command-wrapper-binaries"
printf 'moat_tool_path=%s\n' "$(command -v moat-e2e-moat-tool)"
printf 'changed_wrapper_path=%s\n' "$(command -v moat-e2e-changed-options-wrapper)"
if command -v moat-e2e-split-tool >/dev/null 2>&1; then
  printf 'split_visible=yes\n'
else
  printf 'split_visible=no\n'
fi
moat-e2e-moat-tool
moat-e2e-changed-options-wrapper "cache change"
options_status=$?
printf 'options_status=%s\n' "$options_status"
exit 0
"#;
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        "host-contributed-change",
        &["bash", "-c", script],
    );
    let output = run_ok(
        &mut command,
        "host-contributed-change devshell should enter with changed host wrappers while following normal moat devshell cache rules",
    );
    assert_lifecycle_work(workspace, context, LifecycleWork::NONE);
    assert_container_id(
        workspace,
        container,
        &container_id,
        &format!("{context}; moat devshell fingerprint inputs did not change"),
    );
    assert_moat_devshell_cache_restored(
        &workspace.project,
        &preserved_cache,
        &format!(
            "{context}; changing contributed packages must follow normal moat devshell cache rules and reuse the existing cache"
        ),
    );
    let stdout = output_text(&output.stdout);
    let value_for = |key: &str| output_value(&output, key, "host-contributed-change");
    let wrapper_dir = PathBuf::from(value_for("wrapper_dir"));
    assert_fixed_wrapper_dir(workspace, &wrapper_dir, "host-contributed-change");
    assert_eq!(
        directory_entry_names(&wrapper_dir),
        wrappers_before,
        "{context}; reusing the running container must leave the runtime wrapper directory unchanged"
    );
    assert_eq!(
        value_for("moat_tool_path"),
        wrapper_dir.join("moat-e2e-moat-tool").to_string_lossy(),
        "{context}; existing runtime wrapper should remain selected"
    );
    let changed_wrapper_path = value_for("changed_wrapper_path");
    assert!(
        changed_wrapper_path.starts_with("/nix/store/")
            && !changed_wrapper_path.starts_with(&wrapper_dir.to_string_lossy().into_owned()),
        "{context}; changed explicit wrapper should be an ordinary Nix host package outside the runtime wrapper directory; actual: {changed_wrapper_path:?}"
    );
    let changed_script = fs::read_to_string(&changed_wrapper_path).unwrap_or_else(|error| {
        panic!("{context}; changed explicit wrapper script {changed_wrapper_path:?} should be readable: {error}")
    });
    assert!(
        changed_script.ends_with(
            "exec moat '--cwd' '/tmp' '-e' 'MOAT_E2E_WRAPPER_ENV=contributed-change' 'moat-e2e-options-tool' \"$@\"\n"
        ),
        "{context}; changed explicit wrapper script should reflect the new options and command immediately; actual script: {changed_script:?}"
    );
    assert_has_line(
        &stdout,
        "moat-tool",
        "{context}; existing runtime wrapper should continue running the contributed package binary",
    );
    assert_has_line(
        &stdout,
        "split_visible=no",
        "{context}; a newly declared contributed package must not appear in runtime wrappers without cache regeneration",
    );
    assert_absent_runtime_wrapper(&wrapper_dir, "moat-e2e-split-tool", context);
    assert_has_line(
        &stdout,
        "options-pwd:/tmp",
        "{context}; changed explicit wrapper should apply its moat client --cwd option",
    );
    assert_has_line(
        &stdout,
        "options-env:contributed-change",
        "{context}; changed explicit wrapper should apply its moat client -e option",
    );
    assert_has_line(
        &stdout,
        "options-args:cache change",
        "{context}; changed explicit wrapper should forward arguments",
    );
    assert_has_line(
        &stdout,
        "options_status=0",
        "{context}; changed explicit wrapper should preserve success status",
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "one later host devshell entry checks name-only reuse, manual teardown and cache deletion, and runtime wrapper replacement"
)]
pub(crate) fn verify_moat_devshell_name_change_requires_manual_refresh(
    workspace: &TestWorkspace,
    container: &str,
) {
    let _phase = Phase::new("verify_moat_devshell_name_change_requires_manual_refresh");
    let old_container_id = workspace.inspect_container(container, "{{.Id}}");
    let name_only_context = "changing only the moat devshell name";
    let preserved_cache = snapshot_moat_devshell_cache(&workspace.project, name_only_context);

    workspace.reset_tool_logs();
    let mut name_only_command = nix_develop(
        workspace,
        &workspace.project,
        "host-wrappers-alt",
        &["true"],
    );
    let _ = run_ok(
        &mut name_only_command,
        "host-wrappers-alt devshell should enter when only the moat devshell name changes",
    );
    assert_lifecycle_work(workspace, name_only_context, LifecycleWork::NONE);
    assert_container_id(
        workspace,
        container,
        &old_container_id,
        &format!("{name_only_context}; container must remain current"),
    );
    assert_container_running(
        workspace,
        container,
        name_only_context,
        "existing moat container must remain running after a name-only change",
    );
    assert_moat_devshell_cache_restored(
        &workspace.project,
        &preserved_cache,
        &format!("{name_only_context}; existing moat devshell cache must remain valid"),
    );
    let launcher_config_path = workspace.project.join(".nix-moat/launcher-config.json");
    let reused_launcher_config =
        fs::read_to_string(&launcher_config_path).unwrap_or_else(|error| {
            panic!(
                "reused moat container project should record launcher configuration at {}: {error}",
                launcher_config_path.display()
            )
        });
    assert!(
        reused_launcher_config.contains(r#""moatDevShellName":"moat""#),
        "reused moat container project must keep its previous moat devshell selector in the launcher configuration file; actual launcher configuration: {reused_launcher_config:?}"
    );
    assert!(
        workspace
            .container_env(container, "__NIX_MOAT_LAUNCHER_CONFIG")
            .is_none(),
        "reused moat container must not carry launcher configuration in its creation environment; actual environment value: {:?}",
        workspace.container_env(container, "__NIX_MOAT_LAUNCHER_CONFIG")
    );

    workspace.podman_ok(
        &["rm", "--force", container],
        "manual teardown for a moat devshell name change should remove the moat container",
    );
    assert!(
        !workspace.container_exists(container),
        "manual teardown must remove the moat container before a moat devshell name change; actual: container still exists"
    );
    let moat_dir = workspace.project.join(".nix-moat");
    for artifact in CACHE_ARTIFACTS {
        fs::remove_file(moat_dir.join(artifact)).unwrap_or_else(|error| {
            panic!("deleting the moat devshell cache artifact {artifact:?} should succeed: {error}")
        });
    }
    fs::remove_file(moat_dir.join(CACHE_PROFILE_LINK)).unwrap_or_else(|error| {
        panic!("deleting the moat devshell cache profile link should succeed: {error}")
    });

    let script = r#"
printf 'wrapper_dir=%s\n' "${__NIX_MOAT_PROJECT_ROOT}/.nix-moat/command-wrapper-binaries"
printf 'moat_tool_path=%s\n' "$(command -v moat-e2e-moat-tool)"
printf 'alt_tool_path=%s\n' "$(command -v moat-e2e-alt-tool)"
printf 'options_wrapper_path=%s\n' "$(command -v moat-e2e-options-wrapper)"
printf 'moat_ctl_path=%s\n' "$(command -v moat-ctl)"
moat-e2e-moat-tool
moat-e2e-alt-tool
moat-e2e-args-tool "after change"
moat-e2e-options-wrapper "alt option arg"
options_status=$?
printf 'options_status=%s\n' "$options_status"
exit 0
"#;
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        "host-wrappers-alt",
        &["bash", "-c", script],
    );
    let output = run_ok(
        &mut command,
        "host-wrappers-alt devshell should enter after manual teardown and cache deletion and republish runtime wrappers",
    );
    assert_lifecycle_work(
        workspace,
        "host-wrappers-alt devshell entry after manual teardown and cache deletion",
        LifecycleWork::CREATE_FROM_IMAGE,
    );
    let new_container_id = workspace.inspect_container(container, "{{.Id}}");
    assert_ne!(
        new_container_id, old_container_id,
        "manual teardown plus cache deletion should recreate the moat container for the changed moat devshell name; expected a new container id different from {old_container_id}; actual: {new_container_id}"
    );
    assert_container_running(
        workspace,
        container,
        "host-wrappers-alt devshell entry after manual teardown and cache deletion",
        "new moat container must be running",
    );
    let launcher_config = fs::read_to_string(&launcher_config_path).unwrap_or_else(|error| {
        panic!(
            "recreated moat container project should record launcher configuration at {}: {error}",
            launcher_config_path.display()
        )
    });
    assert!(
        launcher_config.contains(r#""moatDevShellName":"moat-alt""#),
        "recreated moat container launcher configuration file should select the changed moat devshell name; actual launcher configuration: {launcher_config:?}"
    );
    assert!(
        workspace
            .container_env(container, "__NIX_MOAT_LAUNCHER_CONFIG")
            .is_none(),
        "recreated moat container must not carry launcher configuration in its creation environment; actual environment value: {:?}",
        workspace.container_env(container, "__NIX_MOAT_LAUNCHER_CONFIG")
    );

    let stdout = output_text(&output.stdout);
    let value_for = |key: &str| output_value(&output, key, "host-wrappers-alt");
    let wrapper_dir = PathBuf::from(value_for("wrapper_dir"));
    assert_fixed_wrapper_dir(workspace, &wrapper_dir, "host-wrappers-alt");
    assert_eq!(
        directory_entry_names(&wrapper_dir),
        vec![
            "moat-e2e-args-tool".to_owned(),
            "moat-e2e-moat-tool".to_owned(),
            "moat-e2e-options-tool".to_owned(),
        ],
        "recreated moat devshell should replace the fixed runtime wrapper directory with wrappers for the new contributed packages"
    );
    assert_runtime_wrapper_script(&wrapper_dir, "moat-e2e-moat-tool", "host-wrappers-alt");
    assert_runtime_wrapper_script(&wrapper_dir, "moat-e2e-args-tool", "host-wrappers-alt");
    assert_runtime_wrapper_script(&wrapper_dir, "moat-e2e-options-tool", "host-wrappers-alt");
    assert_absent_runtime_wrapper(&wrapper_dir, "moat", "host-wrappers-alt");
    assert_absent_runtime_wrapper(&wrapper_dir, "moat-ctl", "host-wrappers-alt");
    let moat_tool_path = value_for("moat_tool_path");
    assert!(
        moat_tool_path.starts_with("/nix/store/")
            && !moat_tool_path.starts_with(&wrapper_dir.to_string_lossy().into_owned()),
        "explicit wrapper moat-e2e-moat-tool should take precedence over the regenerated same-named runtime wrapper; actual: {moat_tool_path:?}"
    );
    let moat_tool_script = fs::read_to_string(&moat_tool_path).unwrap_or_else(|error| {
        panic!("explicit moat-e2e-moat-tool wrapper script should be readable: {error}")
    });
    assert!(
        moat_tool_script.ends_with("exec moat 'moat-e2e-moat-tool' \"$@\"\n"),
        "explicit moat-e2e-moat-tool wrapper script should forward its fixed command; actual script: {moat_tool_script:?}"
    );
    let alt_tool_path = value_for("alt_tool_path");
    assert!(
        alt_tool_path.starts_with("/nix/store/")
            && !alt_tool_path.starts_with(&wrapper_dir.to_string_lossy().into_owned()),
        "moat-e2e-alt-tool should resolve to its Nix-built explicit wrapper package outside the runtime wrapper directory; actual: {alt_tool_path:?}"
    );
    let alt_script = fs::read_to_string(&alt_tool_path)
        .unwrap_or_else(|error| panic!("alt explicit wrapper script should be readable: {error}"));
    assert!(
        alt_script.ends_with("exec moat 'moat-e2e-moat-tool' \"$@\"\n"),
        "changed explicit alt wrapper script should execute the changed fixed command through moat; actual script: {alt_script:?}"
    );
    let options_wrapper_path = value_for("options_wrapper_path");
    let options_script = fs::read_to_string(&options_wrapper_path).unwrap_or_else(|error| {
        panic!("changed options explicit wrapper script should be readable: {error}")
    });
    assert!(
        options_script.ends_with(
            "exec moat '--cwd' '/tmp' '-e' 'MOAT_E2E_WRAPPER_ENV=after-change' 'moat-e2e-options-tool' \"$@\"\n"
        ),
        "changed explicit wrapper script must reflect the changed options configuration; actual script: {options_script:?}"
    );
    let moat_ctl_path = value_for("moat_ctl_path");
    assert!(
        moat_ctl_path.starts_with("/nix/store/")
            && !moat_ctl_path.starts_with(&wrapper_dir.to_string_lossy().into_owned()),
        "built-in moat-ctl must remain reachable after the moat devshell change; actual: {moat_ctl_path:?}"
    );
    let updated_tool_lines = stdout
        .lines()
        .filter(|line| line.trim() == "moat-tool-alt")
        .count();
    assert_eq!(
        updated_tool_lines, 2,
        "runtime and explicit wrappers should execute commands from the changed moat devshell after regeneration; expected 2 'moat-tool-alt' lines; actual stdout: {stdout:?}"
    );
    assert!(
        !stdout.lines().any(|line| line.trim() == "moat-tool"),
        "regenerated wrappers must not execute the previous moat devshell command output; actual stdout: {stdout:?}"
    );
    assert_has_line(
        &stdout,
        "args:after change",
        "regenerated runtime wrapper should forward arguments after a moat devshell change",
    );
    assert_has_line(
        &stdout,
        "options-pwd:/tmp",
        "regenerated explicit wrapper should apply moat client options after a moat devshell change",
    );
    assert_has_line(
        &stdout,
        "options-env:after-change",
        "regenerated explicit wrapper should apply changed environment options after a moat devshell change",
    );
    assert_has_line(
        &stdout,
        "options-args:alt option arg",
        "regenerated explicit wrapper should forward arguments with options after a moat devshell change",
    );
    assert_has_line(
        &stdout,
        "options_status=0",
        "regenerated explicit wrapper should preserve success status after a moat devshell change",
    );
}
fn directory_entry_names(path: &Path) -> Vec<String> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            panic!("failed to read directory {path:?} while checking wrapper publication: {error}")
        }
    };
    let mut names: Vec<String> = entries
        .map(|entry| {
            entry
                .unwrap_or_else(|error| {
                    panic!("failed to read entry in directory {path:?}: {error}")
                })
                .file_name()
                .into_string()
                .unwrap_or_else(|name| {
                    panic!("expected UTF-8 entry name in directory {path:?}; actual: {name:?}")
                })
        })
        .collect();
    names.sort();
    names
}

pub(crate) fn verify_fixture_moat_package_and_server(
    workspace: &TestWorkspace,
    container: &str,
    scenario_name: &str,
    expected_invocations: usize,
    preserved_cache: Option<&MoatDevshellCacheSnapshot>,
    invocation: &MoatInvocation,
) {
    let _phase = Phase::new(format!("verify_fixture_moat_package/{scenario_name}"));
    let moat_dir = workspace.project.join(".nix-moat");
    let socket = moat_dir.join("server.sock");
    wait_for_server_ready(workspace, container, &socket, SERVER_READY_TIMEOUT);
    assert_cache_published(&moat_dir);
    if let Some(preserved_cache) = preserved_cache {
        assert_moat_devshell_cache_restored(
            &workspace.project,
            preserved_cache,
            "manual teardown and host devshell re-entry must restore the preserved moat devshell cache rather than regenerate it",
        );
    }

    assert_fixture_moat_invocation_succeeded(
        invocation,
        &format!(
            "moat client should forward the fixture moat package in scenario '{scenario_name}'"
        ),
    );
    assert_fixture_moat_invocations_logged(
        workspace,
        container,
        expected_invocations,
        Duration::from_secs(30),
        "moat server must log forwarded fixture moat package invocations in the container",
    );
}

pub(crate) fn assert_fixture_moat_invocation_succeeded(invocation: &MoatInvocation, context: &str) {
    assert_eq!(
        invocation.status,
        0,
        "{context}; expected status: 0; actual status: {}; stdout: {:?}; stderr: {:?}",
        invocation.status,
        output_text(&invocation.stdout),
        output_text(&invocation.stderr)
    );
    let expected_stdout = format!("{FIXTURE_MOAT_OUTPUT}\n");
    let actual_stdout = output_text(&invocation.stdout);
    assert_eq!(
        actual_stdout,
        expected_stdout,
        "{context}; moat client stdout must contain the forwarded fixture moat package output exactly once; expected stdout: {expected_stdout:?}; actual stdout: {actual_stdout:?}; stderr: {:?}",
        output_text(&invocation.stderr)
    );
    let actual_stderr = output_text(&invocation.stderr);
    assert!(
        actual_stderr.is_empty(),
        "{context}; moat client stderr must be empty for a successful forwarded fixture moat package command; expected stderr: \"\"; actual stderr: {actual_stderr:?}"
    );
}

pub(crate) fn assert_fixture_moat_invocations_logged(
    workspace: &TestWorkspace,
    container: &str,
    expected_invocations: usize,
    timeout: Duration,
    context: &str,
) {
    let (logs, counts) =
        wait_for_fixture_moat_invocations(workspace, container, expected_invocations, timeout);
    assert_eq!(
        counts.commands, expected_invocations,
        "{context}; expected forwarded fixture moat package command count: {expected_invocations}; actual command count: {}; container logs: {logs:?}",
        counts.commands
    );
    assert_eq!(
        counts.exits, expected_invocations,
        "{context}; fixture moat package must exit successfully once per forwarded command in the container logs; expected successful child exit count: {expected_invocations}; actual successful child exit count: {}; container logs: {logs:?}",
        counts.exits
    );
    assert_eq!(
        counts.output_lines, 0,
        "{context}; forwarded fixture moat package output must not appear as standalone lines in container logs; expected standalone output line count: 0; actual standalone output line count: {}; container logs: {logs:?}",
        counts.output_lines
    );
}

pub(crate) struct MoatInvocation {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) status: i32,
}

struct MoatCapture {
    stdout: PathBuf,
    stderr: PathBuf,
    status: PathBuf,
}

fn prepare_moat_capture(workspace: &TestWorkspace, capture_name: &str) -> MoatCapture {
    let capture_dir = workspace.root.join("capture");
    fs::create_dir_all(&capture_dir).expect("capture directory should be creatable");
    MoatCapture {
        stdout: capture_dir.join(format!("{capture_name}.stdout")),
        stderr: capture_dir.join(format!("{capture_name}.stderr")),
        status: capture_dir.join(format!("{capture_name}.status")),
    }
}

fn moat_capture_script(moat_args: &[&str], capture: &MoatCapture) -> String {
    let quoted_args = moat_args
        .iter()
        .map(|argument| shell_quote(argument))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "moat {quoted_args} >{stdout} 2>{stderr}\nstatus=$?\nprintf '%s' \"$status\" >{status}\n",
        stdout = shell_quote(path_text(&capture.stdout)),
        stderr = shell_quote(path_text(&capture.stderr)),
        status = shell_quote(path_text(&capture.status)),
    )
}

fn read_moat_capture(capture: &MoatCapture) -> MoatInvocation {
    let status_text = fs::read_to_string(&capture.status)
        .unwrap_or_else(|error| panic!("failed to read moat status {:?}: {error}", capture.status));
    let status = status_text.trim().parse::<i32>().unwrap_or_else(|error| {
        panic!(
            "failed to parse moat exit status from {:?}: {error}; actual: {status_text:?}",
            capture.status
        )
    });
    let stdout = fs::read(&capture.stdout)
        .unwrap_or_else(|error| panic!("failed to read moat stdout {:?}: {error}", capture.stdout));
    let stderr = fs::read(&capture.stderr)
        .unwrap_or_else(|error| panic!("failed to read moat stderr {:?}: {error}", capture.stderr));
    MoatInvocation {
        stdout,
        stderr,
        status,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FixtureInvocationCounts {
    commands: usize,
    exits: usize,
    output_lines: usize,
}

impl FixtureInvocationCounts {
    fn from_logs(logs: &str) -> Self {
        let accepted = format!("accepted '{FIXTURE_MOAT_TOOL}' in '");
        Self {
            commands: logs.lines().filter(|line| line.contains(&accepted)).count(),
            exits: logs
                .lines()
                .filter(|line| line.contains(": exited with status 0"))
                .count(),
            output_lines: log_line_count(logs, FIXTURE_MOAT_OUTPUT),
        }
    }

    fn at_least(self, expected: usize) -> bool {
        self.commands >= expected && self.exits >= expected
    }
}

fn wait_for_fixture_moat_invocations(
    workspace: &TestWorkspace,
    container: &str,
    expected_invocations: usize,
    timeout: Duration,
) -> (String, FixtureInvocationCounts) {
    let _phase = Phase::new("wait_for_moat_invocations");
    let deadline = Instant::now() + timeout;
    loop {
        let logs = workspace.container_logs(container);
        let counts = FixtureInvocationCounts::from_logs(&logs);
        if counts.at_least(expected_invocations) {
            return (logs, counts);
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected_invocations} fixture moat package invocations in container '{container}'; expected at least {expected_invocations} occurrences of \"accepted '{FIXTURE_MOAT_TOOL}' in '\" and \": exited with status 0\"; actual counts: {counts:?}; actual logs: {logs:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) fn wait_for_server_ready(
    workspace: &TestWorkspace,
    container: &str,
    socket: &Path,
    timeout: Duration,
) {
    let _phase = Phase::new("wait_for_server_ready");
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => {
                drop(stream);
                return;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) => {}
            Err(error) => panic!("failed to probe moat server socket {socket:?}: {error}"),
        }

        let running = workspace.inspect_container(container, "{{.State.Running}}");
        if running != "true" {
            let logs = workspace.container_logs(container);
            panic!(
                "moat container '{container}' stopped before server became ready at '{}'; state running={running}; logs: {logs:?}",
                socket.display()
            );
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for moat server at '{}' in container '{container}'; container logs: {:?}",
            socket.display(),
            workspace.container_logs(container)
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn assert_cache_published(moat_dir: &Path) {
    for artifact in CACHE_ARTIFACTS {
        let path = moat_dir.join(artifact);
        assert!(
            path.is_file(),
            "moat devshell cache artifact '{}' should be published",
            path.display()
        );
    }
    let profile_path = moat_dir.join(CACHE_PROFILE_LINK);
    let profile_metadata = fs::symlink_metadata(&profile_path).unwrap_or_else(|error| {
        panic!(
            "moat devshell cache profile link '{}' should be published: {error}",
            profile_path.display()
        )
    });
    assert!(
        profile_metadata.file_type().is_symlink(),
        "moat devshell cache profile '{}' should be a symlink",
        profile_path.display()
    );
}

#[derive(Debug, PartialEq, Eq)]
struct PreservedCacheFile {
    path: PathBuf,
    len: u64,
    mode: u32,
    device: u64,
    inode: u64,
    modified: SystemTime,
    sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
struct PreservedCacheLink {
    path: PathBuf,
    device: u64,
    inode: u64,
    modified: SystemTime,
    target: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MoatDevshellCacheSnapshot {
    files: Vec<PreservedCacheFile>,
    profile: PreservedCacheLink,
}

pub(crate) fn snapshot_moat_devshell_cache(
    project: &Path,
    context: &str,
) -> MoatDevshellCacheSnapshot {
    let _phase = Phase::new("snapshot_moat_devshell_cache");
    let moat_dir = project.join(".nix-moat");
    let mut files = Vec::new();
    for artifact in CACHE_ARTIFACTS {
        let path = moat_dir.join(artifact);
        let metadata = fs::symlink_metadata(&path).unwrap_or_else(|error| {
            panic!(
                "{context}; expected moat devshell cache artifact '{}' to exist: {error}",
                path.display()
            )
        });
        assert!(
            metadata.file_type().is_file(),
            "{context}; expected moat devshell cache artifact '{}' to be a regular file; actual file type: {:?}",
            path.display(),
            metadata.file_type()
        );
        let contents = fs::read(&path).unwrap_or_else(|error| {
            panic!(
                "{context}; failed to read moat devshell cache artifact '{}': {error}",
                path.display()
            )
        });
        let modified = metadata.modified().unwrap_or_else(|error| {
            panic!(
                "{context}; failed to read modification time of cache artifact '{}': {error}",
                path.display()
            )
        });
        files.push(PreservedCacheFile {
            path,
            len: metadata.len(),
            mode: metadata.permissions().mode() & 0o777,
            device: metadata.dev(),
            inode: metadata.ino(),
            modified,
            sha256: sha256_hex(&contents),
        });
    }

    let profile_path = moat_dir.join(CACHE_PROFILE_LINK);
    let profile_metadata = fs::symlink_metadata(&profile_path).unwrap_or_else(|error| {
        panic!(
            "{context}; expected moat devshell cache profile link '{}' to exist: {error}",
            profile_path.display()
        )
    });
    assert!(
        profile_metadata.file_type().is_symlink(),
        "{context}; expected moat devshell cache profile '{}' to be a symlink; actual file type: {:?}",
        profile_path.display(),
        profile_metadata.file_type()
    );
    let profile_modified = profile_metadata.modified().unwrap_or_else(|error| {
        panic!(
            "{context}; failed to read modification time of cache profile link '{}': {error}",
            profile_path.display()
        )
    });
    let profile_target = fs::read_link(&profile_path).unwrap_or_else(|error| {
        panic!(
            "{context}; failed to read moat devshell cache profile link '{}': {error}",
            profile_path.display()
        )
    });
    MoatDevshellCacheSnapshot {
        files,
        profile: PreservedCacheLink {
            path: profile_path,
            device: profile_metadata.dev(),
            inode: profile_metadata.ino(),
            modified: profile_modified,
            target: profile_target,
        },
    }
}

pub(crate) fn assert_moat_devshell_cache_restored(
    project: &Path,
    preserved: &MoatDevshellCacheSnapshot,
    context: &str,
) {
    let restored = snapshot_moat_devshell_cache(project, context);
    assert_eq!(
        restored, *preserved,
        "{context}; expected the preserved moat devshell cache files and profile link to remain untouched rather than be regenerated"
    );
}

#[cfg(test)]
mod tests {
    use super::FixtureInvocationCounts;

    #[test]
    fn fixture_invocation_log_counts_require_commands_and_exits_and_detect_output_lines() {
        let logs = "2026-01-02T03:04:05.123Z INFO moat-server: command 0: accepted 'moat-e2e-moat-tool' in '/project'\n2026-01-02T03:04:06.123Z INFO moat-server: command 0: exited with status 0\n";
        let counts = FixtureInvocationCounts::from_logs(logs);
        assert!(
            counts.at_least(1),
            "input logs: {logs:?}; expected command and exit observations without standalone forwarded output to satisfy at_least(1); actual counts: {counts:?}"
        );
        assert_eq!(
            counts.output_lines, 0,
            "input logs: {logs:?}; expected command line containing moat-e2e-moat-tool not to count as standalone moat-tool output; actual standalone output line count: {}",
            counts.output_lines
        );

        let output_only_logs = "moat-tool\n";
        let output_only_counts = FixtureInvocationCounts::from_logs(output_only_logs);
        assert!(
            !output_only_counts.at_least(1),
            "input logs: {output_only_logs:?}; expected forwarded output alone not to count as a fixture invocation; actual counts: {output_only_counts:?}"
        );
        assert_eq!(
            output_only_counts.output_lines, 1,
            "input logs: {output_only_logs:?}; expected one standalone moat-tool output line; actual standalone output line count: {}",
            output_only_counts.output_lines
        );

        let mixed_logs = "2026-01-02T03:04:05.123Z INFO moat-server: command 0: accepted 'moat-e2e-moat-tool' in '/project'\n2026-01-02T03:04:06.123Z INFO moat-server: command 0: exited with status 0\nmoat-tool\n";
        let mixed_counts = FixtureInvocationCounts::from_logs(mixed_logs);
        assert_eq!(
            mixed_counts.output_lines, 1,
            "input logs: {mixed_logs:?}; expected standalone moat-tool output line count 1 regardless of containing command line; actual standalone output line count: {}",
            mixed_counts.output_lines
        );
    }
}
