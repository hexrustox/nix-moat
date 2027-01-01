//! Independent container freshness and moat devshell environment freshness
//! scenarios for the end-to-end rootless Podman check.

use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::{Child, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::fixture::{FIXTURE_WATCH_FILE, nix_eval_raw};
use crate::harness::{
    Phase, TestWorkspace, assert_has_line, assert_success, build_package_image, output_text,
    path_text, shell_quote,
};
use crate::lifecycle::{
    LifecycleWork, MoatDevshellCacheSnapshot, assert_lifecycle_work,
    assert_moat_devshell_cache_restored, nix_develop, run_host_devshell_script,
    snapshot_moat_devshell_cache,
};

const HOST_FRESHNESS_SHELL: &str = "host-freshness";
const HOST_EMPTY_FRESHNESS_SHELL: &str = "host-freshness-empty";
const HOST_ALT_IMAGE_SHELL: &str = "host-freshness-alt-image";
const STATE_PATH: &str = "/tmp/nix-moat-e2e-refresh-state";
const STATE_VALUE: &str = "before-refresh";
const ACCEPTED_REFRESH_LOG: &str = "accepted moat devshell environment refresh";
const FAILED_REFRESH_LOG: &str = "failed to refresh moat devshell environment";
const IMAGE_WITH_BASE_ATTR: &str = ".#packages.x86_64-linux.image-with-base";
const IMAGE_WITH_BASE_TAG_ATTR: &str = ".#packages.x86_64-linux.image-with-base.imageTag";
const LOG_TIMEOUT: Duration = Duration::from_secs(30);
const CHILD_TIMEOUT: Duration = Duration::from_secs(180);

pub(crate) fn verify_independent_freshness_axes(workspace: &TestWorkspace, container: &str) {
    let v2_cache = verify_watch_file_refresh_preserves_state_and_interrupts_active_commands(
        workspace, container,
    );
    verify_failed_cache_regeneration_preserves_old_server(workspace, container, &v2_cache);
    verify_empty_watch_files_refresh_without_container_recreation(workspace, container);
    verify_container_recreation_reuses_valid_cache(workspace, container);
}

fn write_fixture_watch(project: &Path, value: &str, context: &str) {
    let path = project.join(FIXTURE_WATCH_FILE);
    fs::write(&path, format!("{value}\n")).unwrap_or_else(|error| {
        panic!(
            "{context}; expected fixture watch file {} to be writable with value {value:?}: {error}",
            path.display()
        )
    });
}

fn state_write_command(value: &str) -> String {
    format!(
        "moat moat-e2e-state-tool write {} {}\n",
        shell_quote(STATE_PATH),
        shell_quote(value)
    )
}

fn state_read_command() -> String {
    format!(
        "printf 'state=%s\\n' \"$(moat moat-e2e-state-tool read {})\"\n",
        shell_quote(STATE_PATH)
    )
}

fn state_exists_command() -> String {
    format!(
        "printf 'state=%s\\n' \"$(moat moat-e2e-state-tool exists {})\"\n",
        shell_quote(STATE_PATH)
    )
}

fn watched_tool_command() -> &'static str {
    "moat-e2e-watched-tool\n"
}

fn run_freshness_entry(
    workspace: &TestWorkspace,
    shell: &str,
    marker: &str,
    script_tail: &str,
    context: &str,
) -> Output {
    let _phase = Phase::new(format!("freshness_entry/{shell}/{marker}"));
    run_host_devshell_script(workspace, shell, marker, script_tail, context)
}

fn assert_container_same(
    workspace: &TestWorkspace,
    container: &str,
    expected_id: &str,
    context: &str,
) {
    let actual_id = workspace.inspect_container(container, "{{.Id}}");
    assert_eq!(
        actual_id, expected_id,
        "{context}; expected moat container '{container}' to retain id {expected_id}; actual id: {actual_id}"
    );
}

fn assert_container_running(workspace: &TestWorkspace, container: &str, context: &str) {
    let running = workspace.inspect_container(container, "{{.State.Running}}");
    assert_eq!(
        running, "true",
        "{context}; expected moat container '{container}' to be running; actual running: {running}"
    );
}

fn assert_container_recreated(
    workspace: &TestWorkspace,
    container: &str,
    previous_id: &str,
    context: &str,
) {
    let new_id = workspace.inspect_container(container, "{{.Id}}");
    assert_ne!(
        new_id, previous_id,
        "{context}; expected a recreated moat container '{container}' with a new id; previous id: {previous_id}; actual id: {new_id}"
    );
    assert_container_running(workspace, container, context);
}

fn log_occurrence_count(workspace: &TestWorkspace, container: &str, phrase: &str) -> usize {
    workspace.container_logs(container).matches(phrase).count()
}

fn wait_for_log_occurrence_count(
    workspace: &TestWorkspace,
    container: &str,
    phrase: &str,
    expected: usize,
    context: &str,
) {
    let deadline = Instant::now() + LOG_TIMEOUT;
    loop {
        let logs = workspace.container_logs(container);
        let actual = logs.matches(phrase).count();
        if actual >= expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{context}; expected moat server logs of container '{container}' to contain {phrase:?} at least {expected} times; actual count: {actual}; container logs: {logs:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn remove_if_present(path: &Path, context: &str) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => panic!(
            "{context}; failed to remove stale active-command marker {}: {error}",
            path.display()
        ),
    }
}

fn spawn_host_script(workspace: &TestWorkspace, shell: &str, script: &str, context: &str) -> Child {
    let mut command = nix_develop(workspace, &workspace.project, shell, &["sh", "-c", script]);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.spawn().unwrap_or_else(|error| {
        panic!(
            "{context}; failed to spawn background host devshell entry for shell '{shell}': {error}"
        )
    })
}

fn wait_for_marker_while_child_runs(child: &mut Child, path: &Path, context: &str) {
    let deadline = Instant::now() + CHILD_TIMEOUT;
    loop {
        if path.is_file() {
            return;
        }
        if let Some(status) = child.try_wait().unwrap_or_else(|error| {
            panic!(
                "{context}; failed to poll background host devshell entry while waiting for marker {}: {error}",
                path.display()
            )
        }) {
            panic!(
                "{context}; background host devshell entry exited with status {status:?} before active-command marker {} appeared",
                path.display()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "{context}; timed out after {CHILD_TIMEOUT:?} waiting for active-command marker {}",
                path.display()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_child_with_timeout(mut child: Child, context: &str) -> Output {
    let deadline = Instant::now() + CHILD_TIMEOUT;
    let status = loop {
        match child.try_wait().unwrap_or_else(|error| {
            panic!("{context}; failed to poll background host devshell entry: {error}")
        }) {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "{context}; timed out after {CHILD_TIMEOUT:?} waiting for background host devshell entry to exit"
                );
            }
            None => thread::sleep(Duration::from_millis(50)),
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        pipe.read_to_end(&mut stdout).unwrap_or_else(|error| {
            panic!("{context}; failed to read background host stdout: {error}")
        });
    }
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_end(&mut stderr).unwrap_or_else(|error| {
            panic!("{context}; failed to read background host stderr: {error}")
        });
    }
    Output {
        status,
        stdout,
        stderr,
    }
}

fn append_podman_env_option(project: &Path, name: &str, value: &str, context: &str) {
    let path = project.join("podman-options.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{context}; expected fixture podman options file {} to be readable: {error}",
            path.display()
        )
    });
    let mut options: Vec<String> = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "{context}; expected fixture podman options file {} to contain a JSON string list: {error}; actual: {text:?}",
            path.display()
        )
    });
    options.push("--env".to_owned());
    options.push(format!("{name}={value}"));
    let rendered = serde_json::to_string(&options)
        .unwrap_or_else(|error| panic!("{context}; failed to serialize podman options: {error}"));
    fs::write(&path, format!("{rendered}\n")).unwrap_or_else(|error| {
        panic!(
            "{context}; expected fixture podman options file {} to be writable: {error}",
            path.display()
        )
    });
}

#[expect(
    clippy::too_many_lines,
    reason = "one lifecycle workflow covers baseline watch refresh, environment and tool updates, state preservation, and active-command interruption"
)]
fn verify_watch_file_refresh_preserves_state_and_interrupts_active_commands(
    workspace: &TestWorkspace,
    container: &str,
) -> MoatDevshellCacheSnapshot {
    let _phase =
        Phase::new("verify_watch_file_refresh_preserves_state_and_interrupts_active_commands");
    let project = &workspace.project;
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let baseline_context = "entering the freshness host devshell for the baseline watch file";
    let accepted_before_baseline = log_occurrence_count(workspace, container, ACCEPTED_REFRESH_LOG);
    write_fixture_watch(project, "version-one", baseline_context);
    let baseline_script = format!(
        "{}{}{}",
        watched_tool_command(),
        state_write_command(STATE_VALUE),
        state_read_command()
    );
    let baseline = run_freshness_entry(
        workspace,
        HOST_FRESHNESS_SHELL,
        "freshness-baseline",
        &baseline_script,
        &format!("{baseline_context}; host devshell entry should succeed"),
    );
    let baseline_stdout = output_text(&baseline.stdout);
    assert_has_line(
        &baseline_stdout,
        "watched-tool:version-one env:version-one",
        &format!(
            "{baseline_context}; forwarded command should observe the initial watched tool and environment; actual stdout: {baseline_stdout:?}"
        ),
    );
    assert_has_line(
        &baseline_stdout,
        "state=before-refresh",
        &format!(
            "{baseline_context}; forwarded command should read the state file written inside the container; actual stdout: {baseline_stdout:?}"
        ),
    );
    assert_lifecycle_work(workspace, baseline_context, LifecycleWork::NONE);
    assert_container_same(workspace, container, &container_id, baseline_context);
    assert_container_running(workspace, container, baseline_context);
    wait_for_log_occurrence_count(
        workspace,
        container,
        ACCEPTED_REFRESH_LOG,
        accepted_before_baseline + 1,
        baseline_context,
    );
    let baseline_cache = snapshot_moat_devshell_cache(project, baseline_context);

    let active_started = project.join(".nix-moat/e2e-active-started");
    let active_terminated = project.join(".nix-moat/e2e-active-terminated");
    let active_context = "refreshing the running server while a forwarded command is active";
    remove_if_present(&active_started, active_context);
    remove_if_present(&active_terminated, active_context);
    let active_script = format!(
        "moat moat-e2e-active-tool {} {}\n",
        shell_quote(path_text(&active_started)),
        shell_quote(path_text(&active_terminated))
    );
    let mut active_entry = spawn_host_script(
        workspace,
        HOST_FRESHNESS_SHELL,
        &active_script,
        active_context,
    );
    wait_for_marker_while_child_runs(&mut active_entry, &active_started, active_context);
    assert_container_same(workspace, container, &container_id, active_context);

    let accepted_before_update = log_occurrence_count(workspace, container, ACCEPTED_REFRESH_LOG);
    write_fixture_watch(project, "version-two", active_context);
    let update_script = format!("{}{}", watched_tool_command(), state_read_command());
    let update_context =
        "entering the host devshell after a watch-file change while a forwarded command is active";
    let update = run_freshness_entry(
        workspace,
        HOST_FRESHNESS_SHELL,
        "freshness-watch-update",
        &update_script,
        &format!("{update_context}; host devshell entry should succeed"),
    );
    let update_stdout = output_text(&update.stdout);
    assert_has_line(
        &update_stdout,
        "watched-tool:version-two env:version-two",
        &format!(
            "{update_context}; forwarded commands should observe the refreshed watched tool and environment; actual stdout: {update_stdout:?}"
        ),
    );
    assert_has_line(
        &update_stdout,
        "state=before-refresh",
        &format!(
            "{update_context}; watch-file refresh must preserve files written inside the container; actual stdout: {update_stdout:?}"
        ),
    );
    assert_lifecycle_work(workspace, update_context, LifecycleWork::NONE);
    assert_container_same(workspace, container, &container_id, update_context);
    assert_container_running(workspace, container, update_context);
    wait_for_log_occurrence_count(
        workspace,
        container,
        ACCEPTED_REFRESH_LOG,
        accepted_before_update + 1,
        update_context,
    );
    let updated_cache = snapshot_moat_devshell_cache(project, update_context);
    assert_ne!(
        updated_cache, baseline_cache,
        "{update_context}; watch-file change must regenerate the moat devshell cache while preserving the container"
    );
    let active_output = wait_child_with_timeout(active_entry, update_context);
    assert_success(
        &active_output,
        &format!(
            "{update_context}; active forwarded command should be interrupted through existing shutdown cleanup and exit successfully"
        ),
    );
    let terminated = fs::read_to_string(&active_terminated).unwrap_or_else(|error| {
        panic!(
            "{update_context}; active forwarded command should write its shutdown marker at {}: {error}",
            active_terminated.display()
        )
    });
    assert_eq!(
        terminated.trim(),
        "term",
        "{update_context}; active forwarded command should receive existing shutdown cleanup TERM signal; actual marker: {terminated:?}"
    );
    updated_cache
}

fn verify_failed_cache_regeneration_preserves_old_server(
    workspace: &TestWorkspace,
    container: &str,
    v2_cache: &MoatDevshellCacheSnapshot,
) {
    let _phase = Phase::new("verify_failed_cache_regeneration_preserves_old_server");
    let project = &workspace.project;
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let failure_context =
        "entering the host devshell with a watch-file change that fails cache regeneration";
    let accepted_before_failure = log_occurrence_count(workspace, container, ACCEPTED_REFRESH_LOG);
    let failure_before_failure = log_occurrence_count(workspace, container, FAILED_REFRESH_LOG);
    write_fixture_watch(project, "broken", failure_context);
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        project,
        HOST_FRESHNESS_SHELL,
        &["sh", "-c", "printf 'unexpected-host-command\\n'"],
    );
    let failed = command.output().unwrap_or_else(|error| {
        panic!("{failure_context}; failed to spawn host devshell entry: {error}")
    });
    assert!(
        !failed.status.success(),
        "{failure_context}; expected host devshell entry to fail; actual status: {:?}; stdout: {:?}; stderr: {:?}",
        failed.status,
        output_text(&failed.stdout),
        output_text(&failed.stderr)
    );
    let failed_stderr = output_text(&failed.stderr);
    assert!(
        failed_stderr.contains("moat-ctl: cannot refresh moat devshell environment"),
        "{failure_context}; expected host error reporting the failed server refresh; actual stderr: {failed_stderr:?}"
    );
    assert!(
        failed_stderr.contains("fixture watched input is broken"),
        "{failure_context}; expected failed cache regeneration to report the broken watched input; actual stderr: {failed_stderr:?}"
    );
    assert_container_same(workspace, container, &container_id, failure_context);
    assert_container_running(workspace, container, failure_context);
    assert_moat_devshell_cache_restored(
        project,
        v2_cache,
        &format!("{failure_context}; failed cache regeneration must preserve the existing cache"),
    );
    wait_for_log_occurrence_count(
        workspace,
        container,
        FAILED_REFRESH_LOG,
        failure_before_failure + 1,
        failure_context,
    );
    assert_eq!(
        log_occurrence_count(workspace, container, ACCEPTED_REFRESH_LOG),
        accepted_before_failure,
        "{failure_context}; failed cache regeneration must not log an accepted refresh"
    );

    let restore_context =
        "entering the host devshell after restoring the watch file loaded by the old server";
    write_fixture_watch(project, "version-two", restore_context);
    let script = format!("{}{}", watched_tool_command(), state_read_command());
    let restored = run_freshness_entry(
        workspace,
        HOST_FRESHNESS_SHELL,
        "freshness-after-failed-refresh",
        &script,
        &format!("{restore_context}; host devshell entry should succeed"),
    );
    let restored_stdout = output_text(&restored.stdout);
    assert_has_line(
        &restored_stdout,
        "watched-tool:version-two env:version-two",
        &format!(
            "{restore_context}; old server should keep serving the previously loaded environment; actual stdout: {restored_stdout:?}"
        ),
    );
    assert_has_line(
        &restored_stdout,
        "state=before-refresh",
        &format!(
            "{restore_context}; old server should retain the container state; actual stdout: {restored_stdout:?}"
        ),
    );
    assert_lifecycle_work(workspace, restore_context, LifecycleWork::NONE);
    assert_container_same(workspace, container, &container_id, restore_context);
    assert_container_running(workspace, container, restore_context);
    assert_moat_devshell_cache_restored(
        project,
        v2_cache,
        &format!(
            "{restore_context}; matching old server fingerprint must not regenerate the cache"
        ),
    );
    assert_eq!(
        log_occurrence_count(workspace, container, ACCEPTED_REFRESH_LOG),
        accepted_before_failure,
        "{restore_context}; matching old server fingerprint must be a silent no-op"
    );
}

fn verify_empty_watch_files_refresh_without_container_recreation(
    workspace: &TestWorkspace,
    container: &str,
) {
    let _phase = Phase::new("verify_empty_watch_files_refresh_without_container_recreation");
    let project = &workspace.project;
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let first_context =
        "entering the host devshell with no watch files while the server is current";
    let cache_before = snapshot_moat_devshell_cache(project, first_context);
    let accepted_before_first = log_occurrence_count(workspace, container, ACCEPTED_REFRESH_LOG);
    let script = format!("{}{}", watched_tool_command(), state_read_command());
    let first = run_freshness_entry(
        workspace,
        HOST_EMPTY_FRESHNESS_SHELL,
        "freshness-empty-first",
        &script,
        &format!("{first_context}; host devshell entry should succeed"),
    );
    let first_stdout = output_text(&first.stdout);
    assert_has_line(
        &first_stdout,
        "watched-tool:version-two env:version-two",
        &format!(
            "{first_context}; empty watch files should refresh the running server environment; actual stdout: {first_stdout:?}"
        ),
    );
    assert_has_line(
        &first_stdout,
        "state=before-refresh",
        &format!(
            "{first_context}; empty watch files must not recreate the container; actual stdout: {first_stdout:?}"
        ),
    );
    assert_lifecycle_work(workspace, first_context, LifecycleWork::NONE);
    assert_container_same(workspace, container, &container_id, first_context);
    assert_container_running(workspace, container, first_context);
    wait_for_log_occurrence_count(
        workspace,
        container,
        ACCEPTED_REFRESH_LOG,
        accepted_before_first + 1,
        first_context,
    );
    let cache_after_first = snapshot_moat_devshell_cache(project, first_context);
    assert_ne!(
        cache_after_first, cache_before,
        "{first_context}; empty watch files must regenerate the cache on every entry"
    );

    let second_context =
        "entering the host devshell with no watch files after an unwatched source change";
    let accepted_before_second = log_occurrence_count(workspace, container, ACCEPTED_REFRESH_LOG);
    write_fixture_watch(project, "version-three", second_context);
    let second_script = format!("{}{}", watched_tool_command(), state_read_command());
    let second = run_freshness_entry(
        workspace,
        HOST_EMPTY_FRESHNESS_SHELL,
        "freshness-empty-second",
        &second_script,
        &format!("{second_context}; host devshell entry should succeed"),
    );
    let second_stdout = output_text(&second.stdout);
    assert_has_line(
        &second_stdout,
        "watched-tool:version-three env:version-three",
        &format!(
            "{second_context}; empty watch files should refresh the running server environment with the new source; actual stdout: {second_stdout:?}"
        ),
    );
    assert_has_line(
        &second_stdout,
        "state=before-refresh",
        &format!(
            "{second_context}; empty watch files must not recreate the container; actual stdout: {second_stdout:?}"
        ),
    );
    assert_lifecycle_work(workspace, second_context, LifecycleWork::NONE);
    assert_container_same(workspace, container, &container_id, second_context);
    assert_container_running(workspace, container, second_context);
    wait_for_log_occurrence_count(
        workspace,
        container,
        ACCEPTED_REFRESH_LOG,
        accepted_before_second + 1,
        second_context,
    );
    let cache_after_second = snapshot_moat_devshell_cache(project, second_context);
    assert_ne!(
        cache_after_second, cache_after_first,
        "{second_context}; empty watch files must regenerate the cache again on a later entry"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "one lifecycle workflow covers valid cache regeneration, Podman creation option recreation, and moat image recreation"
)]
fn verify_container_recreation_reuses_valid_cache(workspace: &TestWorkspace, container: &str) {
    let _phase = Phase::new("verify_container_recreation_reuses_valid_cache");
    let project = &workspace.project;
    let script = format!("{}{}", watched_tool_command(), state_read_command());
    let state_exists_script = format!("{}{}", watched_tool_command(), state_exists_command());

    let baseline_context = "entering the host devshell to establish a valid active cache";
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let accepted_before_baseline = log_occurrence_count(workspace, container, ACCEPTED_REFRESH_LOG);
    let baseline = run_freshness_entry(
        workspace,
        HOST_FRESHNESS_SHELL,
        "freshness-active-baseline",
        &script,
        &format!("{baseline_context}; host devshell entry should succeed"),
    );
    let baseline_stdout = output_text(&baseline.stdout);
    assert_has_line(
        &baseline_stdout,
        "watched-tool:version-three env:version-three",
        &format!(
            "{baseline_context}; forwarded command should observe the current watched tool and environment; actual stdout: {baseline_stdout:?}"
        ),
    );
    assert_has_line(
        &baseline_stdout,
        "state=before-refresh",
        &format!(
            "{baseline_context}; previous empty-watch refresh must have preserved container state; actual stdout: {baseline_stdout:?}"
        ),
    );
    assert_lifecycle_work(workspace, baseline_context, LifecycleWork::NONE);
    assert_container_same(workspace, container, &container_id, baseline_context);
    assert_container_running(workspace, container, baseline_context);
    wait_for_log_occurrence_count(
        workspace,
        container,
        ACCEPTED_REFRESH_LOG,
        accepted_before_baseline + 1,
        baseline_context,
    );
    let valid_cache = snapshot_moat_devshell_cache(project, baseline_context);

    let podman_context = "changing Podman creation options while the moat devshell cache is valid";
    let old_label = workspace.inspect_container(
        container,
        "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
    );
    append_podman_env_option(
        project,
        "MOAT_E2E_PODMAN_OPTION",
        "podman-option-changed",
        podman_context,
    );
    let podman_entry = run_freshness_entry(
        workspace,
        HOST_FRESHNESS_SHELL,
        "freshness-podman-option-change",
        &state_exists_script,
        &format!("{podman_context}; host devshell entry should succeed"),
    );
    let podman_stdout = output_text(&podman_entry.stdout);
    assert_has_line(
        &podman_stdout,
        "watched-tool:version-three env:version-three",
        &format!(
            "{podman_context}; recreated container should restore the valid cache without needing Nix evaluation; actual stdout: {podman_stdout:?}"
        ),
    );
    assert_has_line(
        &podman_stdout,
        "state=absent",
        &format!(
            "{podman_context}; container recreation must discard container filesystem state; actual stdout: {podman_stdout:?}"
        ),
    );
    assert_lifecycle_work(workspace, podman_context, LifecycleWork::CREATE_FROM_IMAGE);
    assert_container_recreated(workspace, container, &container_id, podman_context);
    assert_moat_devshell_cache_restored(
        project,
        &valid_cache,
        &format!(
            "{podman_context}; Podman creation option recreation must restore rather than regenerate the valid cache"
        ),
    );
    let podman_option_value = workspace.container_env(container, "MOAT_E2E_PODMAN_OPTION");
    assert_eq!(
        podman_option_value.as_deref(),
        Some("podman-option-changed"),
        "{podman_context}; recreated container should use the changed Podman creation option; actual value: {podman_option_value:?}"
    );
    let new_label = workspace.inspect_container(
        container,
        "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
    );
    assert_ne!(
        new_label, old_label,
        "{podman_context}; recreated container should record the new container fingerprint label; old label: {old_label:?}; new label: {new_label:?}"
    );

    let image_context = "changing the moat image while the moat devshell cache is valid";
    let _image_path = build_package_image(project, IMAGE_WITH_BASE_ATTR);
    let image_tag = nix_eval_raw(
        project,
        IMAGE_WITH_BASE_TAG_ATTR,
        &format!("{image_context}; alternate fixture moat image tag should be evaluable"),
    );
    let image_ref = format!("nix-moat:{image_tag}");
    workspace.track_image_for_cleanup(&image_ref);
    let image_container_id = workspace.inspect_container(container, "{{.Id}}");
    let image_entry = run_freshness_entry(
        workspace,
        HOST_ALT_IMAGE_SHELL,
        "freshness-image-change",
        &state_exists_script,
        &format!("{image_context}; host devshell entry should succeed"),
    );
    let image_stdout = output_text(&image_entry.stdout);
    assert_has_line(
        &image_stdout,
        "watched-tool:version-three env:version-three",
        &format!(
            "{image_context}; recreated container should restore the valid cache without needing Nix evaluation; actual stdout: {image_stdout:?}"
        ),
    );
    assert_has_line(
        &image_stdout,
        "state=absent",
        &format!(
            "{image_context}; container recreation must discard container filesystem state; actual stdout: {image_stdout:?}"
        ),
    );
    assert_lifecycle_work(workspace, image_context, LifecycleWork::CREATE_FROM_IMAGE);
    assert_container_recreated(workspace, container, &image_container_id, image_context);
    assert_moat_devshell_cache_restored(
        project,
        &valid_cache,
        &format!(
            "{image_context}; moat image recreation must restore rather than regenerate the valid cache"
        ),
    );
    let image_name = workspace.inspect_container(container, "{{.ImageName}}");
    assert!(
        image_name.ends_with(&image_ref),
        "{image_context}; recreated container should use the changed fixture moat image; expected ImageName ending with {image_ref:?}; actual: {image_name:?}"
    );
}
