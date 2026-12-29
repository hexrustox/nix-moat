//! Container lifecycle, host devshell re-entry, moat client forwarding, and
//! moat devshell cache observations for the end-to-end check.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::fixture::EvaluatedFixture;
use crate::harness::{
    FIXTURE_FORWARDED_ENV, FIXTURE_MOAT_OUTPUT, FIXTURE_MOAT_TOOL, HOST_SHELL, Phase,
    SERVER_READY_TIMEOUT, TestWorkspace, VolumeInfo, assert_has_line,
    assert_nix_store_invocation_count, assert_podman_subcommand_count, inspect_volume,
    inspect_volume_untraced, log_line_count, output_text, output_value, path_text,
    run_interactive_pty, run_ok, sha256_hex, shell_quote,
};
use crate::layers::{
    BINARIES_LAYER_INDEX, DEPENDENCIES_LAYER_INDEX, LAYERS, all_layer_store_paths,
    podman_image_exists, required_layer_store_paths, store_entry_package_name, store_path_basename,
    store_path_in_volume, validity_db_registered_paths, validity_db_registered_paths_from_dump,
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

fn upper_store_entry_names(run_volume: &VolumeInfo) -> BTreeSet<String> {
    let store_dir = run_volume.mountpoint.join("upper").join("store");
    match fs::read_dir(&store_dir) {
        Ok(entries) => entries
            .map(|entry| {
                let entry = entry.unwrap_or_else(|error| {
                    panic!(
                        "failed to read entry in per-run FUSE upper store directory '{}': {error}",
                        store_dir.display()
                    )
                });
                entry.file_name().into_string().unwrap_or_else(|name| {
                    panic!("expected UTF-8 per-run FUSE upper store entry name; actual: {name:?}")
                })
            })
            .collect(),
        Err(error) if error.kind() == ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => panic!(
            "failed to read per-run FUSE upper store directory '{}': {error}",
            store_dir.display()
        ),
    }
}

fn verify_merged_composed_store(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    container: &str,
    paths: &[&str],
    context: &str,
) {
    let _phase = Phase::new("verify_merged_composed_store");
    // Keep the cheap FUSE-store checks here; the final post-run fresh
    // verification of both immutable base volumes is the authoritative full
    // Nix store integrity proof.
    let dependency_volume = inspect_volume_untraced(workspace, LAYERS[DEPENDENCIES_LAYER_INDEX].volume)
        .unwrap_or_else(|| {
            panic!(
                "{context}; dependency base volume '{}' should exist while verifying composed store in container '{container}'",
                LAYERS[DEPENDENCIES_LAYER_INDEX].volume
            )
        });
    let binaries_volume = inspect_volume_untraced(workspace, LAYERS[BINARIES_LAYER_INDEX].volume)
        .unwrap_or_else(|| {
            panic!(
                "{context}; binaries base volume '{}' should exist while verifying composed store in container '{container}'",
                LAYERS[BINARIES_LAYER_INDEX].volume
            )
        });
    let dependency_registered = validity_db_registered_paths(&dependency_volume);
    let binaries_registered = validity_db_registered_paths(&binaries_volume);
    let dependency_paths = required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX);
    let binaries_paths = required_layer_store_paths(fixture, BINARIES_LAYER_INDEX);
    let binaries_target = fixture.layer(BINARIES_LAYER_INDEX).target.as_str();
    assert!(
        !dependency_registered.contains(binaries_target),
        "{context}; dependency validity database in '{}' must not register binaries layer target '{binaries_target}', so a visible registration identifies the binaries database shadowing it",
        dependency_volume.name
    );
    for store_path in dependency_paths.iter().chain(binaries_paths.iter()) {
        assert!(
            binaries_registered.contains(*store_path),
            "{context}; binaries validity database in '{}' should register store path '{store_path}' for the composed view",
            binaries_volume.name
        );
    }

    let mut script = String::from("set -eu\ntest -f /nix/var/nix/db/db.sqlite\n");
    for store_path in paths {
        let _ = writeln!(script, "test -e {}", shell_quote(store_path));
    }
    script.push_str("nix-store --dump-db\n");
    let output = workspace.exec_container(
        container,
        &["sh", "-c", &script],
        &format!(
            "{context}; merged composed store inside container '{container}' should expose a visible Nix validity database and every expected store path"
        ),
    );
    let visible = validity_db_registered_paths_from_dump(&output.stdout, context);
    for store_path in dependency_paths.iter().chain(binaries_paths.iter()) {
        assert!(
            visible.contains(*store_path),
            "{context}; running container '{container}' visible validity database should register store path '{store_path}' from both composed base layers; if the dependency database shadowed the binaries database, binaries registrations would be missing; registered count: {}",
            visible.len()
        );
    }
    assert!(
        visible.contains(binaries_target),
        "{context}; running container '{container}' visible validity database should expose binaries target '{binaries_target}', proving the binaries validity database shadows the dependency validity database while both layers' paths are registered"
    );
}

pub(crate) fn verify_composed_store_state(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    container: &str,
    run_volume: &str,
    context: &str,
) {
    let _phase = Phase::new("verify_composed_store_state");
    let run_volume_info = inspect_volume(workspace, run_volume).unwrap_or_else(|| {
        panic!(
            "{context}; per-run FUSE upper/work volume '{run_volume}' should exist while checking container '{container}'"
        )
    });
    let upper_entries = upper_store_entry_names(&run_volume_info);
    for store_path in &fixture.fixture_moat_package_paths {
        let basename = store_path_basename(store_path);
        assert!(
            upper_entries.contains(basename),
            "{context}; per-run FUSE upper in volume '{run_volume}' should retain fixture project package '{store_path}'; actual upper store entries: {upper_entries:?}"
        );
    }
    let mut physical_paths = all_layer_store_paths(fixture);
    physical_paths.extend(
        fixture
            .fixture_moat_package_paths
            .iter()
            .map(String::as_str),
    );
    verify_merged_composed_store(workspace, fixture, container, &physical_paths, context);
}

#[expect(
    clippy::too_many_lines,
    reason = "fresh host entry checks both base layers, mount specification, and disposable upper contents in one scenario"
)]
pub(crate) fn verify_fresh_host_entry(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    run_volume: &str,
    mountpoint: &Path,
    container: &str,
    capture_name: &str,
) -> MoatInvocation {
    let _phase = Phase::new("verify_fresh_host_entry");
    let run_volume_before = inspect_volume(workspace, run_volume).unwrap_or_else(|| {
        panic!("per-run FUSE upper/work volume '{run_volume}' should exist before fresh host entry")
    });
    let upper_entries_before = upper_store_entry_names(&run_volume_before);
    let dependency_volume_name = LAYERS[DEPENDENCIES_LAYER_INDEX].volume;
    let binaries_volume_name = LAYERS[BINARIES_LAYER_INDEX].volume;
    let dependency_before = inspect_volume(workspace, dependency_volume_name).unwrap_or_else(|| {
        panic!(
            "immutable dependency base volume '{dependency_volume_name}' should exist before fresh host entry"
        )
    });
    let binaries_before = inspect_volume(workspace, binaries_volume_name).unwrap_or_else(|| {
        panic!(
            "immutable binaries base volume '{binaries_volume_name}' should exist before fresh host entry"
        )
    });
    let warmed_paths = all_layer_store_paths(fixture);
    let dependency_paths = required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX);
    let binaries_paths = required_layer_store_paths(fixture, BINARIES_LAYER_INDEX);
    for store_path in &warmed_paths {
        let basename = store_path_basename(store_path);
        assert!(
            !upper_entries_before.contains(basename),
            "pre-run per-run FUSE upper should be clean and must not contain warmed layer path '{store_path}'; actual upper store entries: {upper_entries_before:?}"
        );
    }
    for store_path in &dependency_paths {
        assert!(
            store_path_in_volume(&dependency_before, store_path),
            "immutable dependency base lower '{dependency_volume_name}' should contain warmed dependency layer path '{store_path}' before fresh host entry"
        );
    }
    for store_path in &binaries_paths {
        assert!(
            store_path_in_volume(&binaries_before, store_path),
            "immutable binaries base lower '{binaries_volume_name}' should contain warmed binaries layer path '{store_path}' before fresh host entry"
        );
    }
    for store_path in &fixture.fixture_moat_package_paths {
        let basename = store_path_basename(store_path);
        assert!(
            !upper_entries_before.contains(basename),
            "fixture moat package '{store_path}' should not be pre-populated in the per-run FUSE upper before fresh host entry; actual upper store entries: {upper_entries_before:?}"
        );
        assert!(
            !store_path_in_volume(&dependency_before, store_path),
            "fixture moat package '{store_path}' should not be present in the immutable dependency base lower before fresh host entry"
        );
        assert!(
            !store_path_in_volume(&binaries_before, store_path),
            "fixture moat package '{store_path}' should not be present in the immutable binaries base lower before fresh host entry"
        );
    }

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
    let podman_log = workspace.podman_log();
    let expected_volume_option = format!("--volume {}:/nix", mountpoint.display());
    assert!(
        podman_log.lines().any(|line| {
            line.starts_with("create ")
                && line.contains(&expected_volume_option)
                && !line.contains(":O,")
                && !line.contains("upperdir=")
                && !line.contains("workdir=")
        }),
        "fresh host devshell entry should bind-mount the per-run FUSE composition host directory '{}' read-write at /nix without Podman single-volume overlay options; expected create invocation containing {:?}; podman log: {podman_log:?}",
        mountpoint.display(),
        expected_volume_option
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
    assert_container_spec(workspace, fixture, container, mountpoint);
    let socket = workspace.project.join(".nix-moat/server.sock");
    wait_for_server_ready(workspace, container, &socket, SERVER_READY_TIMEOUT);
    verify_fresh_entry_store_usage(
        workspace,
        fixture,
        container,
        run_volume,
        &upper_entries_before,
        &warmed_paths,
    );
    invocation
}

fn verify_fresh_entry_store_usage(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    container: &str,
    run_volume: &str,
    upper_entries_before: &BTreeSet<String>,
    warmed_paths: &[&str],
) {
    let _phase = Phase::new("verify_fresh_entry_store_usage");
    let run_volume_after = inspect_volume(workspace, run_volume).unwrap_or_else(|| {
        panic!("per-run FUSE upper/work volume '{run_volume}' should exist after fresh host entry")
    });
    let upper_entries_after = upper_store_entry_names(&run_volume_after);
    let dependency_volume_name = LAYERS[DEPENDENCIES_LAYER_INDEX].volume;
    let binaries_volume_name = LAYERS[BINARIES_LAYER_INDEX].volume;
    let dependency_after = inspect_volume(workspace, dependency_volume_name).unwrap_or_else(|| {
        panic!(
            "immutable dependency base volume '{dependency_volume_name}' should exist after fresh host entry"
        )
    });
    let binaries_after = inspect_volume(workspace, binaries_volume_name).unwrap_or_else(|| {
        panic!(
            "immutable binaries base volume '{binaries_volume_name}' should exist after fresh host entry"
        )
    });

    for store_path in warmed_paths {
        let basename = store_path_basename(store_path);
        assert!(
            !upper_entries_after.contains(basename),
            "fresh host entry must not rewrite, rebuild, or copy up pre-populated warmed layer store path '{store_path}' into the per-run FUSE upper; actual upper store entries: {upper_entries_after:?}"
        );
    }
    for store_path in required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX) {
        assert!(
            store_path_in_volume(&dependency_after, store_path),
            "fresh host entry should keep warmed dependency path '{store_path}' in the immutable dependency base lower '{dependency_volume_name}'"
        );
    }
    for store_path in required_layer_store_paths(fixture, BINARIES_LAYER_INDEX) {
        assert!(
            store_path_in_volume(&binaries_after, store_path),
            "fresh host entry should keep warmed binaries path '{store_path}' in the immutable binaries base lower '{binaries_volume_name}'"
        );
    }

    let fixture_package_paths = &fixture.fixture_moat_package_paths;
    for store_path in fixture_package_paths {
        let basename = store_path_basename(store_path);
        assert!(
            !store_path_in_volume(&dependency_after, store_path),
            "fixture moat package '{store_path}' should appear only in the per-run FUSE upper, not in the immutable dependency base lower '{dependency_volume_name}'"
        );
        assert!(
            !store_path_in_volume(&binaries_after, store_path),
            "fixture moat package '{store_path}' should appear only in the per-run FUSE upper, not in the immutable binaries base lower '{binaries_volume_name}'"
        );
        assert!(
            upper_entries_after.contains(basename),
            "fresh host entry should build fixture moat package '{store_path}' into the per-run FUSE upper; actual upper store entries: {upper_entries_after:?}"
        );
    }

    let warmed_package_names: BTreeSet<&str> = warmed_paths
        .iter()
        .filter_map(|path| store_entry_package_name(store_path_basename(path)))
        .filter(|name| *name != "source")
        .collect();
    let added_entries: Vec<&str> = upper_entries_after
        .iter()
        .filter(|name| !upper_entries_before.contains(*name))
        .map(String::as_str)
        .collect();
    for entry_name in &added_entries {
        if let Some(package_name) = store_entry_package_name(entry_name)
            && warmed_package_names.contains(package_name)
        {
            panic!(
                "fresh host entry must only build fixture project packages, not new warmed dependency or project binary store entries; unexpected added upper entry '{entry_name}' for warmed package '{package_name}'; added entries: {added_entries:?}"
            );
        }
    }

    let mut all_paths = warmed_paths.to_vec();
    all_paths.extend(fixture_package_paths.iter().map(String::as_str));
    verify_merged_composed_store(
        workspace,
        fixture,
        container,
        &all_paths,
        "fresh host entry should keep warmed dependencies and project binaries in the immutable base layers while building fixture project packages only in the per-run FUSE upper",
    );
}

pub(crate) fn assert_container_spec(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    container: &str,
    mountpoint: &Path,
) {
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

    let expected_source = mountpoint.to_string_lossy().into_owned();
    let mounts = workspace.inspect_container_mounts(container);
    let nix_mounts: Vec<_> = mounts
        .iter()
        .filter(|mount| mount.destination == "/nix")
        .collect();
    assert_eq!(
        nix_mounts.len(),
        1,
        "container '{container}' must have exactly one /nix mount for the composed FUSE directory; actual mounts: {mounts:?}"
    );
    let nix_mount = nix_mounts[0];
    let uses_overlay_option = nix_mount.options.iter().any(|option| {
        option == "O"
            || option.starts_with("lowerdir=")
            || option.starts_with("upperdir=")
            || option.starts_with("workdir=")
    });
    assert!(
        nix_mount.mount_type == "bind"
            && nix_mount.source == expected_source
            && nix_mount.read_write
            && !uses_overlay_option,
        "container '{container}' must bind-mount the per-run FUSE composition host directory '{expected_source}' at /nix read-write without Podman single-volume overlay options; expected mount type 'bind', source '{expected_source}', read-write, and no overlay options; actual /nix mount: {nix_mount:?}; all mounts: {mounts:?}"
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
    mountpoint: &Path,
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
    assert_container_spec(workspace, fixture, container, mountpoint);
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

#[expect(
    clippy::too_many_lines,
    reason = "the smoke workflow checks both --command and interactive host devshell wrapper behavior"
)]
pub(crate) fn verify_command_wrapper_host_devshell(workspace: &TestWorkspace, container: &str) {
    let _phase = Phase::new("verify_command_wrapper_host_devshell");
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let script = r#"
printf 'wrapper_dir=%s\n' "$NIX_MOAT_COMMAND_WRAPPER_DIR"
printf 'moat_path=%s\n' "$(command -v moat)"
printf 'moat_ctl_path=%s\n' "$(command -v moat-ctl)"
printf 'moat_tool_path=%s\n' "$(command -v moat-e2e-moat-tool)"
printf 'args_tool_path=%s\n' "$(command -v moat-e2e-args-tool)"
printf 'options_tool_path=%s\n' "$(command -v moat-e2e-options-tool)"
path_before_eval=$PATH
eval "$shellHook"
eval "$shellHook"
path_after_eval=$PATH
if [ "$path_before_eval" = "$path_after_eval" ]; then
  printf 'path_dedup=same\n'
else
  printf 'path_dedup=changed\n'
fi
moat-e2e-moat-tool
args_status=0
moat-e2e-args-tool "one two" "it's" || args_status=$?
printf 'args_status=%s\n' "$args_status"
moat-e2e-exit-tool
exit_status=$?
printf 'exit_status=%s\n' "$exit_status"
moat-e2e-options-tool "option arg one" "it's"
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
        "host-wrappers devshell should enter via nix develop --command and run wrappers",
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
    let expected_wrappers_root = workspace.project.join(".nix-moat/command-wrappers");
    assert!(
        wrapper_dir.starts_with(&expected_wrappers_root) && wrapper_dir.ends_with("bin"),
        "NIX_MOAT_COMMAND_WRAPPER_DIR should point to the generated bin directory under .nix-moat/command-wrappers; expected root: {expected_wrappers_root:?}; actual: {wrapper_dir:?}"
    );
    for wrapper in [
        "moat-e2e-moat-tool",
        "moat-e2e-args-tool",
        "moat-e2e-exit-tool",
        "moat-e2e-options-tool",
        "moat",
        "moat-ctl",
    ] {
        let path = wrapper_dir.join(wrapper);
        assert!(
            path.is_file(),
            "generated wrapper {path:?} should exist after host-wrappers devshell entry"
        );
    }
    let wrapper_dir_text = wrapper_dir.to_string_lossy().into_owned();
    let moat_path = value_for("moat_path");
    assert!(
        moat_path.starts_with("/nix/store/")
            && !moat_path.starts_with(&wrapper_dir_text)
            && !moat_path.contains("nix-moat-e2e-host-reserved-package"),
        "built-in moat must shadow both a reserved wrapper named moat and the colliding host package; expected /nix/store built-in path outside wrapper directory {wrapper_dir:?} and host package; actual: {moat_path:?}"
    );
    let moat_ctl_path = value_for("moat_ctl_path");
    assert!(
        moat_ctl_path.starts_with("/nix/store/")
            && !moat_ctl_path.starts_with(&wrapper_dir_text)
            && !moat_ctl_path.contains("nix-moat-e2e-host-reserved-package"),
        "built-in moat-ctl must remain selected from PATH ahead of reserved wrappers and the colliding host package; expected /nix/store built-in path outside wrapper directory {wrapper_dir:?} and host package; actual: {moat_ctl_path:?}"
    );
    assert_eq!(
        value_for("moat_tool_path"),
        wrapper_dir.join("moat-e2e-moat-tool").to_string_lossy(),
        "command wrapper must shadow the same-named host package on PATH"
    );
    assert_eq!(
        value_for("args_tool_path"),
        wrapper_dir.join("moat-e2e-args-tool").to_string_lossy(),
        "command wrapper must be selected on PATH for its declared command"
    );
    assert_eq!(
        value_for("options_tool_path"),
        wrapper_dir.join("moat-e2e-options-tool").to_string_lossy(),
        "command wrapper with moat client options must be selected on PATH for its declared command"
    );
    let options_script = fs::read_to_string(wrapper_dir.join("moat-e2e-options-tool"))
        .unwrap_or_else(|error| {
            panic!("options command wrapper script should be readable: {error}")
        });
    assert!(
        options_script.ends_with(
            " '--cwd' '/tmp' '-e' 'MOAT_E2E_WRAPPER_ENV=from-wrapper-options' 'moat-e2e-options-tool' \"$@\"\n"
        ),
        "command wrapper script must place moat client options before fixed command tokens and forward caller arguments; actual script: {options_script:?}"
    );
    assert_has_line(
        &stdout,
        "path_dedup=same",
        "re-evaluating the managed host shellHook must deduplicate the wrapper directory on PATH",
    );
    assert_has_line(
        &stdout,
        "moat-tool",
        "wrapped fixture moat package should run inside the moat devshell and not select the host package",
    );
    assert!(
        !stdout.lines().any(|line| line == "host-tool"),
        "wrapper invocation must not run the colliding host package output; actual stdout: {stdout:?}"
    );
    assert_has_line(
        &stdout,
        "args:one two it's",
        "wrapper must forward arguments verbatim to the moat devshell command",
    );
    assert_has_line(
        &stdout,
        "args_status=0",
        "wrapped command should exit successfully",
    );
    assert_has_line(
        &stdout,
        "failing",
        "wrapped command output should be forwarded",
    );
    assert_has_line(
        &stdout,
        "exit_status=7",
        "wrapper must preserve the wrapped command exit status",
    );
    assert_has_line(
        &stdout,
        "options-pwd:/tmp",
        "wrapper must pass moat client options before the command so --cwd changes the command working directory",
    );
    assert_has_line(
        &stdout,
        "options-env:from-wrapper-options",
        "wrapper must pass moat client options before the command so -e overrides the command environment",
    );
    assert_has_line(
        &stdout,
        "options-args:option arg one it's",
        "wrapper must forward caller arguments verbatim after fixed command tokens",
    );
    assert_has_line(
        &stdout,
        "options_status=0",
        "wrapper with moat client options should exit successfully",
    );
    assert!(
        workspace
            .podman_log()
            .lines()
            .all(|line| line != "exec" && !line.starts_with("exec ")),
        "explicit wrapper generation must not invoke podman exec; podman log: {:?}",
        workspace.podman_log()
    );

    workspace.reset_tool_logs();
    let interactive_script = "printf 'interactive-entry-start\\n'\nmoat-e2e-moat-tool\nmoat-e2e-args-tool 'interactive arg'\nmoat-e2e-options-tool 'interactive opt'\nprintf 'interactive_options_status=%s\\n' \"$?\"\nmoat-e2e-exit-tool\nprintf 'interactive_exit_status=%s\\n' \"$?\"\nexit\n";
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
    assert!(
        stdout.lines().any(|line| line.trim() == "moat-tool"),
        "generated wrapper should work in an interactive host devshell entry; actual stdout: {stdout:?}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.trim() == "args:interactive arg"),
        "generated wrapper should forward arguments in an interactive host devshell entry; actual stdout: {stdout:?}"
    );
    assert!(
        stdout.lines().any(|line| line.trim() == "options-pwd:/tmp"),
        "generated wrapper should apply moat client options in an interactive host devshell entry; actual stdout: {stdout:?}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.trim() == "options-env:from-wrapper-options"),
        "generated wrapper should apply environment options in an interactive host devshell entry; actual stdout: {stdout:?}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.trim() == "options-args:interactive opt"),
        "generated wrapper should forward arguments with options in an interactive host devshell entry; actual stdout: {stdout:?}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.trim() == "interactive_options_status=0"),
        "generated wrapper with options should preserve success status in an interactive host devshell entry; actual stdout: {stdout:?}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.trim() == "interactive_exit_status=7"),
        "generated wrapper should preserve command exit status in an interactive host devshell entry; actual stdout: {stdout:?}"
    );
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
printf 'wrapper_dir=%s\n' "$NIX_MOAT_COMMAND_WRAPPER_DIR"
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
        "host-mixed-wrappers devshell should enter via nix develop --command and resolve mixed wrappers",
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
    let expected_wrappers_root = workspace.project.join(".nix-moat/command-wrappers");
    assert!(
        wrapper_dir.starts_with(&expected_wrappers_root) && wrapper_dir.ends_with("bin"),
        "NIX_MOAT_COMMAND_WRAPPER_DIR should point to the mixed wrapper bin directory under .nix-moat/command-wrappers; expected root: {expected_wrappers_root:?}; actual: {wrapper_dir:?}"
    );
    for wrapper in ["moat-e2e-moat-tool", "moat-e2e-args-tool"] {
        let path = wrapper_dir.join(wrapper);
        assert!(
            path.is_file(),
            "mixed command wrapper {path:?} should exist after host-mixed-wrappers devshell entry"
        );
    }
    assert_eq!(
        value_for("moat_tool_path"),
        wrapper_dir.join("moat-e2e-moat-tool").to_string_lossy(),
        "a first explicit wrapper must shadow both a later package wrapper and a same-named host package on PATH"
    );
    assert_eq!(
        value_for("args_tool_path"),
        wrapper_dir.join("moat-e2e-args-tool").to_string_lossy(),
        "a package wrapper declared before an explicit duplicate must be selected on PATH ahead of the host package"
    );
    assert_has_line(
        &stdout,
        "args:mixed one",
        "an explicit wrapper before a package entry must win the duplicate name and forward arguments",
    );
    assert_has_line(
        &stdout,
        "args:mixed two",
        "a package wrapper before an explicit duplicate must win the name and forward arguments",
    );
    assert!(
        !stdout
            .lines()
            .any(|line| line == "moat-tool" || line == "host-tool" || line == "host-args-tool"),
        "mixed wrapper collisions must not execute package-shadowed or host-package commands; actual stdout: {stdout:?}"
    );
    let podman_log = workspace.podman_log();
    let exec_count = podman_log
        .lines()
        .filter(|line| line.starts_with("exec "))
        .count();
    assert_eq!(
        exec_count, 2,
        "one host-mixed-wrappers entry should inspect each of two package entries with podman exec; actual podman log: {podman_log:?}"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "the package wrapper workflow checks discovery, skipped entries, PATH shadowing, forwarding, and Podman inspection"
)]
pub(crate) fn verify_package_command_wrapper_host_devshell(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    container: &str,
) {
    let _phase = Phase::new("verify_package_command_wrapper_host_devshell");
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    let script = r#"
printf 'wrapper_dir=%s\n' "$NIX_MOAT_COMMAND_WRAPPER_DIR"
printf 'moat_tool_path=%s\n' "$(command -v moat-e2e-moat-tool)"
printf 'inventory_tool_path=%s\n' "$(command -v moat-e2e-inventory-tool)"
printf 'inventory_link_path=%s\n' "$(command -v moat-e2e-inventory-link)"
if command -v moat-e2e-not-executable >/dev/null 2>&1; then
  printf 'not_exec_visible=yes\n'
else
  printf 'not_exec_visible=no\n'
fi
moat-e2e-moat-tool
moat-e2e-args-tool "package arg" "it's"
args_status=$?
printf 'args_status=%s\n' "$args_status"
moat-e2e-inventory-tool
moat-e2e-inventory-link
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
        "host-package-wrappers devshell should enter via nix develop --command and run package wrappers",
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
    let expected_wrappers_root = workspace.project.join(".nix-moat/command-wrappers");
    assert!(
        wrapper_dir.starts_with(&expected_wrappers_root) && wrapper_dir.ends_with("bin"),
        "NIX_MOAT_COMMAND_WRAPPER_DIR should point to the package wrapper bin directory under .nix-moat/command-wrappers; expected root: {expected_wrappers_root:?}; actual: {wrapper_dir:?}"
    );
    for wrapper in [
        "moat-e2e-moat-tool",
        "moat-e2e-args-tool",
        "moat-e2e-exit-tool",
        "moat-e2e-inventory-tool",
        "moat-e2e-inventory-link",
    ] {
        let path = wrapper_dir.join(wrapper);
        assert!(
            path.is_file(),
            "package command wrapper {path:?} should exist after host-package-wrappers devshell entry"
        );
    }
    for skipped in [
        "moat-e2e-not-executable",
        "moat-e2e-broken-link",
        "ignored-dir",
    ] {
        let path = wrapper_dir.join(skipped);
        assert!(
            !path.exists(),
            "non-executable, broken symlink, or directory bin entry must not become a package command wrapper: {path:?}"
        );
    }
    let wrapper_dir_text = wrapper_dir.to_string_lossy().into_owned();
    for key in [
        "moat_tool_path",
        "inventory_tool_path",
        "inventory_link_path",
    ] {
        let selected = value_for(key);
        assert!(
            selected.starts_with(&wrapper_dir_text),
            "{key} must select the generated package wrapper from {wrapper_dir:?}; actual: {selected:?}"
        );
    }
    let wrapper_script = fs::read_to_string(wrapper_dir.join("moat-e2e-moat-tool"))
        .unwrap_or_else(|error| panic!("package wrapper script should be readable: {error}"));
    assert!(
        wrapper_script.starts_with("#!/bin/sh\nexec '")
            && wrapper_script.ends_with("' 'moat-e2e-moat-tool' \"$@\"\n"),
        "package wrapper script must exec the absolute moat client with the discovered command and forward \"$@\"; actual script: {wrapper_script:?}"
    );
    assert_has_line(
        &stdout,
        "moat-tool",
        "package wrapper for the fixture moat package should run inside the moat devshell",
    );
    assert_has_line(
        &stdout,
        "args:package arg it's",
        "package wrapper must forward arguments verbatim to the wrapped command",
    );
    assert_has_line(
        &stdout,
        "args_status=0",
        "package wrapper command should exit successfully",
    );
    assert_has_line(
        &stdout,
        "not_exec_visible=no",
        "non-executable bin entries must not expose a command wrapper on PATH",
    );
    let inventory_lines = stdout
        .lines()
        .filter(|line| line.trim() == "inventory-tool")
        .count();
    assert_eq!(
        inventory_lines, 2,
        "package wrapper for the inventory executable and its symlink should both run inside the moat devshell; actual stdout: {stdout:?}"
    );
    assert_has_line(
        &stdout,
        "exit_status=7",
        "package wrapper must preserve the wrapped command exit status",
    );
    assert!(
        !stdout.lines().any(|line| line.trim() == "host-tool"),
        "package wrapper must shadow the colliding host package output; actual stdout: {stdout:?}"
    );

    let podman_log = workspace.podman_log();
    let exec_count = podman_log
        .lines()
        .filter(|line| line.starts_with("exec "))
        .count();
    assert_eq!(
        exec_count, 4,
        "one host-package-wrappers entry should inspect each of four package entries with podman exec; actual podman log: {podman_log:?}"
    );
    let package_path = fixture
        .fixture_moat_package_paths
        .first()
        .unwrap_or_else(|| panic!("fixture moat package paths should include the fixture package"));
    assert!(
        podman_log
            .lines()
            .any(|line| line.starts_with("exec ") && line.ends_with(package_path)),
        "podman exec package inspection must pass the package bin output store path {package_path:?} verbatim; actual podman log: {podman_log:?}"
    );
}

pub(crate) fn verify_missing_package_command_wrapper_fails_host_entry(
    workspace: &TestWorkspace,
    container: &str,
) {
    let _phase = Phase::new("verify_missing_package_command_wrapper_fails_host_entry");
    let wrappers_root = workspace.project.join(".nix-moat/command-wrappers");
    let wrappers_before = directory_entry_names(&wrappers_root);
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        "host-missing-package-wrapper",
        &["sh", "-c", "printf 'should-not-run\\n'"],
    );
    let output = command.output().unwrap_or_else(|error| {
        panic!("failed to run nix develop for host-missing-package-wrapper: {error}")
    });
    assert!(
        !output.status.success(),
        "host-missing-package-wrapper devshell entry should fail when a package output is missing in the moat container; expected: nonzero exit status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );
    let stderr = output_text(&output.stderr);
    assert!(
        stderr.contains("moat-ctl: cannot inspect package '/nix/store/")
            && stderr.contains("-nix-moat-e2e-missing-package-wrapper")
            && stderr.contains("store path does not exist in the moat container"),
        "missing package wrapper failure should name the package store path and missing store path cause; actual stderr: {stderr:?}"
    );
    assert!(
        !output_text(&output.stdout).contains("should-not-run"),
        "host devshell entry must not run shell commands when package wrapper generation fails; actual stdout: {:?}",
        output_text(&output.stdout)
    );
    assert_eq!(
        directory_entry_names(&wrappers_root),
        wrappers_before,
        "missing package wrapper failure must not publish or stage partial wrapper directories"
    );
    assert_container_running(
        workspace,
        container,
        "missing package wrapper failure",
        "the existing moat container must remain running",
    );
}

pub(crate) fn verify_invalid_name_command_wrapper_fails_host_entry(
    workspace: &TestWorkspace,
    container: &str,
) {
    let _phase = Phase::new("verify_invalid_name_command_wrapper_fails_host_entry");
    let wrappers_root = workspace.project.join(".nix-moat/command-wrappers");
    let wrappers_before = directory_entry_names(&wrappers_root);
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        "host-invalid-name-wrapper",
        &["sh", "-c", "printf 'should-not-run\\n'"],
    );
    let output = command.output().unwrap_or_else(|error| {
        panic!("failed to run nix develop for host-invalid-name-wrapper: {error}")
    });
    assert!(
        !output.status.success(),
        "host-invalid-name-wrapper devshell entry should fail when a package bin contains an invalid wrapper name; expected: nonzero exit status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );
    let stderr = output_text(&output.stderr);
    assert!(
        stderr
            .contains("moat-ctl: invalid command wrapper name 'bad name' for package '/nix/store/")
            && stderr.contains("-nix-moat-e2e-invalid-name-package")
            && stderr.contains("must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'"),
        "invalid discovered wrapper name failure should name the invalid entry, package store path, and required pattern; actual stderr: {stderr:?}"
    );
    assert!(
        !output_text(&output.stdout).contains("should-not-run"),
        "host devshell entry must not run shell commands when invalid discovered wrapper name generation fails; actual stdout: {:?}",
        output_text(&output.stdout)
    );
    assert_eq!(
        directory_entry_names(&wrappers_root),
        wrappers_before,
        "invalid discovered wrapper name failure must not publish or stage partial wrapper directories"
    );
    assert_container_running(
        workspace,
        container,
        "invalid discovered wrapper name failure",
        "the existing moat container must remain running",
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "one later host devshell entry checks automatic container recreation, wrapper regeneration, preserved directories, and updated command behavior"
)]
pub(crate) fn verify_command_wrapper_regenerates_after_moat_devshell_change(
    workspace: &TestWorkspace,
    container: &str,
) {
    let _phase = Phase::new("verify_command_wrapper_regenerates_after_moat_devshell_change");
    let wrappers_root = workspace.project.join(".nix-moat/command-wrappers");
    let old_wrapper_dirs = directory_entry_names(&wrappers_root);
    let old_container_id = workspace.inspect_container(container, "{{.Id}}");
    let script = r#"
printf 'wrapper_dir=%s\n' "$NIX_MOAT_COMMAND_WRAPPER_DIR"
printf 'moat_tool_path=%s\n' "$(command -v moat-e2e-moat-tool)"
printf 'alt_tool_path=%s\n' "$(command -v moat-e2e-alt-tool)"
printf 'options_tool_path=%s\n' "$(command -v moat-e2e-options-tool)"
moat-e2e-moat-tool
moat-e2e-alt-tool
moat-e2e-args-tool "after change"
moat-e2e-options-tool "alt option arg"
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
        "host-wrappers-alt devshell should enter after a moat devshell change and regenerate wrappers",
    );
    assert_lifecycle_work(
        workspace,
        "host-wrappers-alt devshell entry after moat devshell change",
        LifecycleWork::CREATE_FROM_IMAGE,
    );
    let new_container_id = workspace.inspect_container(container, "{{.Id}}");
    assert_ne!(
        new_container_id, old_container_id,
        "changing the moat devshell name should automatically recreate the moat container without manual teardown; expected a new container id different from {old_container_id}; actual: {new_container_id}"
    );
    assert_container_running(
        workspace,
        container,
        "host-wrappers-alt devshell entry after moat devshell change",
        "new moat container must be running",
    );
    let launcher_config = workspace
        .container_env(container, "NIX_MOAT_LAUNCHER_CONFIG")
        .unwrap_or_else(|| panic!("recreated moat container should record launcher configuration"));
    assert!(
        launcher_config.contains(r#""moatDevShellName":"moat-alt""#),
        "recreated moat container launcher configuration should select the changed moat devshell name; actual launcher configuration: {launcher_config:?}"
    );

    let stdout = output_text(&output.stdout);
    let value_for = |key: &str| output_value(&output, key, "host-wrappers-alt");
    let wrapper_dir = PathBuf::from(value_for("wrapper_dir"));
    assert!(
        wrapper_dir.starts_with(&wrappers_root) && wrapper_dir.ends_with("bin"),
        "NIX_MOAT_COMMAND_WRAPPER_DIR should point to the regenerated wrapper bin directory under .nix-moat/command-wrappers; expected root: {wrappers_root:?}; actual: {wrapper_dir:?}"
    );
    let new_hash_dir = wrapper_dir
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or_else(|| {
            panic!(
                "regenerated wrapper bin directory {wrapper_dir:?} should have a UTF-8 hash parent"
            )
        });
    assert!(
        !old_wrapper_dirs.iter().any(|name| name == new_hash_dir),
        "changed moat devshell and wrapper configuration must publish a new content-addressed wrapper directory; previous directories: {old_wrapper_dirs:?}; actual hash directory: {new_hash_dir:?}"
    );
    for old_wrapper_dir in &old_wrapper_dirs {
        assert!(
            wrappers_root.join(old_wrapper_dir).is_dir(),
            "regenerating wrappers after a moat devshell change must leave old wrapper directory {old_wrapper_dir:?} untouched"
        );
    }
    for wrapper in [
        "moat-e2e-moat-tool",
        "moat-e2e-alt-tool",
        "moat-e2e-args-tool",
        "moat-e2e-options-tool",
    ] {
        let path = wrapper_dir.join(wrapper);
        assert!(
            path.is_file(),
            "regenerated command wrapper {path:?} should exist after host-wrappers-alt devshell entry"
        );
    }
    let wrapper_dir_text = wrapper_dir.to_string_lossy().into_owned();
    for key in ["moat_tool_path", "alt_tool_path", "options_tool_path"] {
        let selected = value_for(key);
        assert!(
            selected.starts_with(&wrapper_dir_text),
            "{key} must select a regenerated wrapper from {wrapper_dir:?}; actual: {selected:?}"
        );
    }
    let options_script = fs::read_to_string(wrapper_dir.join("moat-e2e-options-tool"))
        .unwrap_or_else(|error| {
            panic!("regenerated options wrapper script should be readable: {error}")
        });
    assert!(
        options_script.ends_with(
            " '--cwd' '/tmp' '-e' 'MOAT_E2E_WRAPPER_ENV=after-change' 'moat-e2e-options-tool' \"$@\"\n"
        ),
        "regenerated command wrapper script must reflect the changed options configuration; actual script: {options_script:?}"
    );
    let updated_tool_lines = stdout
        .lines()
        .filter(|line| line.trim() == "moat-tool-alt")
        .count();
    assert_eq!(
        updated_tool_lines, 2,
        "wrappers should execute commands from the changed moat devshell after regeneration; expected 2 'moat-tool-alt' lines; actual stdout: {stdout:?}"
    );
    assert!(
        !stdout.lines().any(|line| line.trim() == "moat-tool"),
        "regenerated wrappers must not execute the previous moat devshell command output; actual stdout: {stdout:?}"
    );
    assert_has_line(
        &stdout,
        "args:after change",
        "regenerated wrapper should forward arguments after a moat devshell change",
    );
    assert_has_line(
        &stdout,
        "options-pwd:/tmp",
        "regenerated wrapper should apply moat client options after a moat devshell change",
    );
    assert_has_line(
        &stdout,
        "options-env:after-change",
        "regenerated wrapper should apply changed environment options after a moat devshell change",
    );
    assert_has_line(
        &stdout,
        "options-args:alt option arg",
        "regenerated wrapper should forward arguments with options after a moat devshell change",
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
