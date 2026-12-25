//! Warm-only check: bootstraps, reuses, and converges the two base store
//! volumes; verifies lock serialization and failure cleanup.

use std::env;
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::fixture::{
    EvaluatedFixture, materialize_fixture, set_controlled_dependency_token,
    set_dependency_warming_failure, set_extra_dependency,
};
use crate::harness::{
    LOCK_ACQUIRED_MARKER_ENV, LOCK_WAITING_MARKER_ENV, Phase, REUSE_ONLY_ENV, StoreLayersLock,
    TestWorkspace, VolumeInfo, check_prerequisites, inspect_volume, unique_name,
};
use crate::layers::{
    BootstrapOutcome, LAYERS, StoreEntryState, VolumeBaseline, VolumeMutationSnapshot,
    assert_store_entries_preserved, assert_volume_store_contents, bootstrap_and_check_layers,
    bootstrap_layers_with_validation, create_matching_labeled_volume, create_stale_labeled_volume,
    ensure_pinned_image_in_workspace, expected_outcomes, mark_stale_sentinels, remove_volume,
    required_layer_store_paths, reuse_layers_without_work, snapshot_volume_for_mutation,
    store_entry_manifest, store_path_in_volume, try_bootstrap_dependency,
};

pub(crate) const WARM_ONLY_TEST_NAME: &str =
    "warm_only_bootstraps_and_invalidates_layered_store_volumes";

const LOCK_MARKER_TIMEOUT: Duration = Duration::from_secs(60);
const LOCK_BLOCK_OBSERVATION: Duration = Duration::from_secs(1);
const CHILD_COMPLETION_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) fn run() {
    let _root_phase = Phase::new("warm_only");
    check_prerequisites("rootless Podman warm-only check");
    let reuse_only = env::var_os(REUSE_ONLY_ENV).is_some();
    let mut lock = Some(StoreLayersLock::acquire());
    let workspace = TestWorkspace::new();
    materialize_fixture(&workspace.project, &[]);
    let fixture = EvaluatedFixture::evaluate(&workspace.project);

    if reuse_only {
        let _ = reuse_layers_without_work(
            &workspace,
            &fixture,
            "concurrent warm-only bootstrap with complete base volumes should wait for the lock, then reuse both without layer work",
        );
        return;
    }

    let _ = bootstrap_layers_with_validation(
        &workspace,
        &fixture,
        "initial warm-only bootstrap should create, update, or reuse both base volumes while preserving existing dependency contents",
    );
    let _ = reuse_layers_without_work(
        &workspace,
        &fixture,
        "second warm-only bootstrap with complete base volumes should reuse both without layer work",
    );

    verify_lock_serializes_second_bootstrap(&workspace, &mut lock);

    exercise_missing_dependency_volume(&workspace, &fixture);
    exercise_additive_dependency_update(&workspace);
    exercise_failed_dependency_update(&workspace, &fixture);
    exercise_stale_binaries_label(&workspace, &fixture);
    exercise_missing_binaries_paths(&workspace, &fixture);

    verify_failure_cleanup(&workspace, &fixture);

    let _ = reuse_layers_without_work(
        &workspace,
        &fixture,
        "final warm-only bootstrap after base volume scenarios should reuse restored warm base volumes without layer work",
    );
}

fn inspect_layer_states(workspace: &TestWorkspace) -> Vec<Option<VolumeInfo>> {
    LAYERS
        .iter()
        .map(|spec| inspect_volume(workspace, spec.volume))
        .collect()
}

fn exercise_missing_dependency_volume(workspace: &TestWorkspace, fixture: &EvaluatedFixture) {
    let _phase = Phase::new("missing_dependency_volume");
    let old_dependency = inspect_volume(workspace, LAYERS[0].volume)
        .expect("dependency base volume should exist before missing-volume scenario");
    let binaries_before = inspect_volume(workspace, LAYERS[1].volume)
        .expect("binaries base volume should exist before missing-volume scenario");
    let binaries_baseline = VolumeBaseline {
        snapshot: snapshot_volume_for_mutation(&binaries_before),
        volume: binaries_before.clone(),
    };
    remove_volume(
        workspace,
        LAYERS[0].volume,
        "dependency base volume should be manually removable as its reset mechanism",
    );
    assert!(
        !workspace.volume_exists(LAYERS[0].volume),
        "manually removed dependency volume '{}' should be absent before bootstrap",
        LAYERS[0].volume
    );

    let states = inspect_layer_states(workspace);
    let expected = expected_outcomes(fixture, &states);
    assert_eq!(
        expected[0],
        BootstrapOutcome::Created,
        "missing dependency volume scenario; expected deps outcome: {:?}; actual: {:?}",
        BootstrapOutcome::Created,
        expected[0]
    );
    assert_eq!(
        expected[1],
        BootstrapOutcome::Reused,
        "missing dependency volume scenario; valid binaries should be reused; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Reused,
        expected[1]
    );
    let volumes = bootstrap_and_check_layers(
        workspace,
        fixture,
        &expected,
        &states,
        "warm-only check with a missing dependency volume should create and warm it while reusing the valid binaries volume without layer work",
    );
    assert_ne!(
        volumes[0].created_at, old_dependency.created_at,
        "newly created dependency volume should be a fresh volume incarnation; old CreatedAt: {}, new CreatedAt: {}",
        old_dependency.created_at, volumes[0].created_at
    );
    assert_eq!(
        volumes[0].label, None,
        "newly created dependency volume '{}' must carry no layer key label; actual label: {:?}",
        LAYERS[0].volume, volumes[0].label
    );
    assert_eq!(
        volumes[1].created_at, binaries_before.created_at,
        "dependency volume removal and recreation must not recreate valid binaries volume; before CreatedAt: {}, after CreatedAt: {}",
        binaries_before.created_at, volumes[1].created_at
    );
    assert_eq!(
        snapshot_volume_for_mutation(&volumes[1]),
        binaries_baseline.snapshot,
        "dependency volume removal and recreation must not mutate valid binaries volume Nix store or validity database"
    );
}

fn exercise_additive_dependency_update(workspace: &TestWorkspace) {
    let _phase = Phase::new("additive_dependency_update");
    let dependency_before = inspect_volume(workspace, LAYERS[0].volume)
        .expect("dependency base volume should exist before additive-update scenario");
    let binaries_before = inspect_volume(workspace, LAYERS[1].volume)
        .expect("binaries base volume should exist before additive-update scenario");
    let dependency_entries_before = store_entry_manifest(&dependency_before);
    let binaries_snapshot_before = snapshot_volume_for_mutation(&binaries_before);

    set_extra_dependency(&workspace.project, true);
    let updated_fixture = EvaluatedFixture::evaluate(&workspace.project);
    let controlled_paths = updated_fixture.controlled_dependency_paths.clone();
    for path in &controlled_paths {
        assert!(
            !store_path_in_volume(&dependency_before, path),
            "controlled real Nix dependency path '{path}' should be absent from dependency volume before additive update; host path: {}",
            dependency_before.mountpoint.display()
        );
    }

    let states = inspect_layer_states(workspace);
    let expected = expected_outcomes(&updated_fixture, &states);
    assert_eq!(
        expected[0],
        BootstrapOutcome::Updated,
        "incomplete dependency volume scenario; expected deps outcome: {:?}; actual: {:?}",
        BootstrapOutcome::Updated,
        expected[0]
    );
    assert_eq!(
        expected[1],
        BootstrapOutcome::Reused,
        "additive dependency update scenario; valid binaries should be reused; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Reused,
        expected[1]
    );
    let volumes = bootstrap_and_check_layers(
        workspace,
        &updated_fixture,
        &expected,
        &states,
        "warm-only check with a new controlled dependency path should add missing dependency paths onto the existing volume and reuse valid binaries",
    );
    let dependency_after = &volumes[0];
    assert_eq!(
        dependency_after.created_at, dependency_before.created_at,
        "additive dependency update must preserve dependency volume identity; before CreatedAt: {}, after CreatedAt: {}",
        dependency_before.created_at, dependency_after.created_at
    );
    let dependency_entries_after = store_entry_manifest(dependency_after);
    crate::layers::assert_store_entries_preserved(
        &dependency_entries_before,
        &dependency_entries_after,
        "deps",
        "warm-only check additive dependency update",
    );
    for path in &controlled_paths {
        assert!(
            store_path_in_volume(dependency_after, path),
            "additive dependency update should add controlled real Nix dependency path '{path}' to dependency volume"
        );
    }
    assert_eq!(
        volumes[1].created_at, binaries_before.created_at,
        "additive dependency update must not recreate valid binaries volume; before CreatedAt: {}, after CreatedAt: {}",
        binaries_before.created_at, volumes[1].created_at
    );
    assert_eq!(
        snapshot_volume_for_mutation(&volumes[1]),
        binaries_snapshot_before,
        "additive dependency update must not mutate valid binaries volume Nix store or validity database"
    );

    set_extra_dependency(&workspace.project, false);
    let restored_fixture = EvaluatedFixture::evaluate(&workspace.project);
    let restored = reuse_layers_without_work(
        workspace,
        &restored_fixture,
        "warm-only check after removing the controlled extra dependency requirement should reuse the dependency volume and valid binaries without layer work",
    );
    for path in &controlled_paths {
        assert!(
            store_path_in_volume(&restored[0], path),
            "dependency volume must retain additive controlled store path '{path}' as an old path after the requirement is removed"
        );
    }
}

fn exercise_failed_dependency_update(workspace: &TestWorkspace, fixture: &EvaluatedFixture) {
    let _phase = Phase::new("failed_dependency_update");
    let dependency_before = inspect_volume(workspace, LAYERS[0].volume)
        .expect("dependency base volume should exist before failed-update scenario");
    let binaries_before = inspect_volume(workspace, LAYERS[1].volume)
        .expect("binaries base volume should exist before failed-update scenario");
    let dependency_entries_before = store_entry_manifest(&dependency_before);
    let binaries_snapshot_before = snapshot_volume_for_mutation(&binaries_before);

    let failing_fixture = prepare_failed_dependency_update(workspace, &dependency_before);
    run_failing_dependency_bootstrap(workspace, &failing_fixture);
    assert_dependency_failure_retained(
        workspace,
        fixture,
        &failing_fixture,
        &dependency_before,
        &dependency_entries_before,
        &binaries_before,
        &binaries_snapshot_before,
    );
    retry_failed_dependency_update(
        workspace,
        &failing_fixture.controlled_dependency_paths,
        &dependency_before,
        &binaries_before,
        &binaries_snapshot_before,
    );
}

fn prepare_failed_dependency_update(
    workspace: &TestWorkspace,
    dependency_before: &VolumeInfo,
) -> EvaluatedFixture {
    let failed_controlled_token = unique_name("failed-controlled-dependency");
    set_controlled_dependency_token(&workspace.project, &failed_controlled_token);
    set_extra_dependency(&workspace.project, true);
    set_dependency_warming_failure(&workspace.project, true);
    let failing_fixture = EvaluatedFixture::evaluate(&workspace.project);
    for path in &failing_fixture.controlled_dependency_paths {
        assert!(
            !store_path_in_volume(dependency_before, path),
            "failed dependency update scenario precondition; new controlled real Nix dependency path '{path}' should be absent from dependency volume before failure; host path: {}",
            dependency_before.mountpoint.display()
        );
    }
    let states = inspect_layer_states(workspace);
    let expected = expected_outcomes(&failing_fixture, &states);
    assert_eq!(
        expected[0],
        BootstrapOutcome::Updated,
        "failed dependency update scenario precondition; existing dependency volume should be incomplete and require in-place warming; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Updated,
        expected[0]
    );
    assert_eq!(
        expected[1],
        BootstrapOutcome::Reused,
        "failed dependency update scenario precondition; valid binaries should be reusable; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Reused,
        expected[1]
    );
    failing_fixture
}

fn run_failing_dependency_bootstrap(workspace: &TestWorkspace, failing_fixture: &EvaluatedFixture) {
    workspace.reset_podman_log();
    let failure = match try_bootstrap_dependency(workspace, failing_fixture) {
        Ok(outcome) => panic!(
            "failed dependency update scenario; expected dependency bootstrap to fail deterministically during warming; actual outcome: {outcome:?}"
        ),
        Err(failure) => failure,
    };
    assert!(
        failure.contains("cannot warm deps layer")
            && failure.contains(LAYERS[0].target_attr)
            && failure.contains("intentional dependency warming failure"),
        "failed dependency update scenario; dependency warming should fail through the fixture-controlled `layer-dependencies` build failure; expected failure to name warming deps layer, target attribute {:?}, and injected failure; actual failure: {failure:?}",
        LAYERS[0].target_attr,
    );

    let podman_log = workspace.podman_log();
    let warm_containers: Vec<&str> = podman_log
        .lines()
        .filter_map(|line| line.strip_prefix("run --name "))
        .filter_map(|rest| rest.split_whitespace().next())
        .collect();
    assert_eq!(
        warm_containers.len(),
        1,
        "failed dependency update scenario; failed warming attempt should start exactly one warming container; actual containers: {warm_containers:?}; podman log: {podman_log:?}"
    );
    for container in &warm_containers {
        assert!(
            !workspace.container_exists(container),
            "failed dependency update scenario; temporary warming container '{container}' should be cleaned up after the failed attempt; podman log: {podman_log:?}"
        );
    }
    for line in podman_log.lines() {
        assert!(
            !line.starts_with("volume create ") && !line.starts_with("volume rm "),
            "failed dependency update scenario; failed in-place dependency update must not create or remove temporary dependency volumes; unexpected podman invocation: {line:?}; podman log: {podman_log:?}"
        );
    }
}

fn assert_dependency_failure_retained(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    failing_fixture: &EvaluatedFixture,
    dependency_before: &VolumeInfo,
    dependency_entries_before: &std::collections::BTreeMap<String, StoreEntryState>,
    binaries_before: &VolumeInfo,
    binaries_snapshot_before: &VolumeMutationSnapshot,
) {
    let dependency_failed = inspect_volume(workspace, LAYERS[0].volume).unwrap_or_else(|| {
        panic!(
            "failed dependency update scenario; existing dependency volume '{}' should remain in place after failure",
            LAYERS[0].volume
        )
    });
    assert_eq!(
        dependency_failed.created_at, dependency_before.created_at,
        "failed dependency update scenario; failed update must not remove or recreate the existing dependency volume; before CreatedAt: {}, after CreatedAt: {}",
        dependency_before.created_at, dependency_failed.created_at
    );
    assert_eq!(
        dependency_failed.label, dependency_before.label,
        "failed dependency update scenario; failed update must not label the dependency volume; before label: {:?}, after label: {:?}",
        dependency_before.label, dependency_failed.label
    );
    let dependency_entries_failed = store_entry_manifest(&dependency_failed);
    assert_store_entries_preserved(
        dependency_entries_before,
        &dependency_entries_failed,
        "deps",
        "failed dependency update scenario",
    );
    let previous_required_paths = required_layer_store_paths(fixture, 0);
    let _ = assert_volume_store_contents(
        workspace,
        fixture,
        LAYERS[0].volume,
        &previous_required_paths,
        "failed dependency update scenario; previously valid required dependency paths should remain present and verifiable after failure",
    );
    let failed_states = inspect_layer_states(workspace);
    let failed_expected = expected_outcomes(failing_fixture, &failed_states);
    assert_eq!(
        failed_expected[0],
        BootstrapOutcome::Updated,
        "failed dependency update scenario; dependency volume should remain incomplete after failure regardless of harmless valid partial additions; expected: {:?}; actual: {:?}; required paths: {:?}",
        BootstrapOutcome::Updated,
        failed_expected[0],
        required_layer_store_paths(failing_fixture, 0),
    );

    let binaries_failed = inspect_volume(workspace, LAYERS[1].volume)
        .expect("binaries base volume should exist after failed dependency update");
    assert_eq!(
        binaries_failed.created_at, binaries_before.created_at,
        "failed dependency update scenario; failed update must not recreate binaries volume; before CreatedAt: {}, after CreatedAt: {}",
        binaries_before.created_at, binaries_failed.created_at
    );
    assert_eq!(
        binaries_failed.label, binaries_before.label,
        "failed dependency update scenario; failed update must not change binaries volume label; before label: {:?}, after label: {:?}",
        binaries_before.label, binaries_failed.label
    );
    assert_eq!(
        snapshot_volume_for_mutation(&binaries_failed),
        *binaries_snapshot_before,
        "failed dependency update scenario; failed update must not replace or mutate the binaries volume Nix store or validity database"
    );
}

fn retry_failed_dependency_update(
    workspace: &TestWorkspace,
    failing_controlled_paths: &[String],
    dependency_before: &VolumeInfo,
    binaries_before: &VolumeInfo,
    binaries_snapshot_before: &VolumeMutationSnapshot,
) {
    set_dependency_warming_failure(&workspace.project, false);
    let retry_fixture = EvaluatedFixture::evaluate(&workspace.project);
    assert_eq!(
        retry_fixture.controlled_dependency_paths, failing_controlled_paths,
        "failed dependency update retry precondition; retry fixture should keep the same controlled dependency paths; expected: {:?}; actual: {:?}",
        failing_controlled_paths, retry_fixture.controlled_dependency_paths
    );
    let retry_states = inspect_layer_states(workspace);
    let retry_expected = expected_outcomes(&retry_fixture, &retry_states);
    assert_eq!(
        retry_expected[0],
        BootstrapOutcome::Updated,
        "failed dependency update retry precondition; dependency volume should still need missing required paths added; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Updated,
        retry_expected[0]
    );
    assert_eq!(
        retry_expected[1],
        BootstrapOutcome::Reused,
        "failed dependency update retry precondition; valid binaries should be reused; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Reused,
        retry_expected[1]
    );
    let volumes = bootstrap_and_check_layers(
        workspace,
        &retry_fixture,
        &retry_expected,
        &retry_states,
        "retrying failed dependency update should add missing required paths to the same dependency volume and pass full store and validity database verification",
    );
    assert_eq!(
        volumes[0].created_at, dependency_before.created_at,
        "retrying failed dependency update must converge on the same dependency volume identity; before CreatedAt: {}, after CreatedAt: {}",
        dependency_before.created_at, volumes[0].created_at
    );
    let retry_required_paths = required_layer_store_paths(&retry_fixture, 0);
    for path in &retry_required_paths {
        assert!(
            store_path_in_volume(&volumes[0], path),
            "retrying failed dependency update should add required dependency path '{path}' to the same dependency volume"
        );
    }
    assert_eq!(
        volumes[1].created_at, binaries_before.created_at,
        "retrying failed dependency update must not recreate valid binaries volume; before CreatedAt: {}, after CreatedAt: {}",
        binaries_before.created_at, volumes[1].created_at
    );
    assert_eq!(
        snapshot_volume_for_mutation(&volumes[1]),
        *binaries_snapshot_before,
        "retrying failed dependency update must not mutate valid binaries volume Nix store or validity database"
    );

    set_extra_dependency(&workspace.project, false);
    let restored_fixture = EvaluatedFixture::evaluate(&workspace.project);
    let restored = reuse_layers_without_work(
        workspace,
        &restored_fixture,
        "warm-only check after failed dependency update and retry should reuse both base volumes without layer work",
    );
    for path in failing_controlled_paths {
        assert!(
            store_path_in_volume(&restored[0], path),
            "retrying failed dependency update should retain controlled dependency path '{path}' in the dependency volume after the extra requirement is removed"
        );
    }
}

fn exercise_stale_binaries_label(workspace: &TestWorkspace, fixture: &EvaluatedFixture) {
    let _phase = Phase::new("stale_binaries_label");
    let mut states = inspect_layer_states(workspace);
    states[1] = Some(create_stale_labeled_volume(workspace, 1));
    let expected = expected_outcomes(fixture, &states);
    assert_eq!(
        expected[0],
        BootstrapOutcome::Reused,
        "stale binaries label scenario; dependency volume should be reused; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Reused,
        expected[0]
    );
    assert_eq!(
        expected[1],
        BootstrapOutcome::Rebuilt,
        "stale binaries label scenario; expected binaries outcome: {:?}; actual: {:?}",
        BootstrapOutcome::Rebuilt,
        expected[1]
    );
    mark_stale_sentinels(&states, &expected);
    let _ = bootstrap_and_check_layers(
        workspace,
        fixture,
        &expected,
        &states,
        "warm-only check with a stale binaries label should rebuild only binaries from the converged dependency volume while preserving the dependency volume",
    );
}

fn exercise_missing_binaries_paths(workspace: &TestWorkspace, fixture: &EvaluatedFixture) {
    let _phase = Phase::new("missing_binaries_paths");
    let mut states = inspect_layer_states(workspace);
    states[1] = Some(create_matching_labeled_volume(workspace, fixture, 1));
    let binaries = states[1]
        .as_ref()
        .expect("matching-label binaries volume should exist");
    let expected_key = fixture
        .layer(1)
        .key
        .as_deref()
        .expect("binaries layer should expose a key");
    assert_eq!(
        binaries.label.as_deref(),
        Some(expected_key),
        "missing binaries paths scenario precondition; expected matching label {expected_key:?}; actual label: {:?}",
        binaries.label
    );
    let required = required_layer_store_paths(fixture, 1);
    assert!(
        required
            .iter()
            .any(|path| !store_path_in_volume(binaries, path)),
        "missing binaries paths scenario precondition; matching-label volume should lack at least one required binary path; checked paths: {required:?}"
    );
    let expected = expected_outcomes(fixture, &states);
    assert_eq!(
        expected[0],
        BootstrapOutcome::Reused,
        "missing binaries paths scenario; dependency volume should be reused; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Reused,
        expected[0]
    );
    assert_eq!(
        expected[1],
        BootstrapOutcome::Rebuilt,
        "matching-label binaries volume missing required paths; expected outcome: {:?}; actual: {:?}",
        BootstrapOutcome::Rebuilt,
        expected[1]
    );
    mark_stale_sentinels(&states, &expected);
    let _ = bootstrap_and_check_layers(
        workspace,
        fixture,
        &expected,
        &states,
        "warm-only check with a matching binaries label but missing required paths should rebuild binaries from the converged dependency volume",
    );
}

fn verify_lock_serializes_second_bootstrap(
    workspace: &TestWorkspace,
    lock: &mut Option<StoreLayersLock>,
) {
    let _phase = Phase::new("verify_lock_serializes_second_bootstrap");
    let probe_dir = workspace.root.join("lock-probe");
    fs::create_dir_all(&probe_dir).expect("lock probe directory should be creatable");
    let waiting_path = probe_dir.join("waiting");
    let acquired_path = probe_dir.join("acquired");
    let child_stdout_path = probe_dir.join("child.stdout");
    let child_stderr_path = probe_dir.join("child.stderr");
    let executable = env::current_exe().expect("current test executable should be resolvable");
    let child_stdout = File::create(&child_stdout_path)
        .expect("concurrent warm-only stdout capture file should be creatable");
    let child_stderr = File::create(&child_stderr_path)
        .expect("concurrent warm-only stderr capture file should be creatable");
    let mut child = Command::new(executable)
        .args(["--ignored", "--exact", WARM_ONLY_TEST_NAME, "--nocapture"])
        .env(REUSE_ONLY_ENV, "1")
        .env(LOCK_WAITING_MARKER_ENV, &waiting_path)
        .env(LOCK_ACQUIRED_MARKER_ENV, &acquired_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(child_stdout))
        .stderr(Stdio::from(child_stderr))
        .spawn()
        .expect("concurrent warm-only test process should spawn");

    wait_for_lock_marker(
        &waiting_path,
        &mut child,
        &child_stdout_path,
        &child_stderr_path,
        "concurrent warm-only process should reach the store-layer lock",
    );

    let observe_until = Instant::now() + LOCK_BLOCK_OBSERVATION;
    {
        let _observe_phase = Phase::new("observe_lock_blocking");
        loop {
            assert!(
                !acquired_path.exists(),
                "concurrent warm-only process must block on the store-layer lock while the first bootstrap holds it; stdout: {:?}; stderr: {:?}",
                read_lossy(&child_stdout_path),
                read_lossy(&child_stderr_path)
            );
            if let Some(status) = child
                .try_wait()
                .expect("concurrent warm-only process status should be readable")
            {
                panic!(
                    "concurrent warm-only process exited before the lock was released; status: {status:?}; stdout: {:?}; stderr: {:?}",
                    read_lossy(&child_stdout_path),
                    read_lossy(&child_stderr_path)
                );
            }
            if Instant::now() >= observe_until {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    {
        let _wait_phase = Phase::new("wait_for_child_completion");
        drop(lock.take());
        let deadline = Instant::now() + CHILD_COMPLETION_TIMEOUT;
        let status = loop {
            if let Some(status) = child
                .try_wait()
                .expect("concurrent warm-only process status should be readable")
            {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for concurrent warm-only process to finish after lock release; stdout: {:?}; stderr: {:?}",
                read_lossy(&child_stdout_path),
                read_lossy(&child_stderr_path)
            );
            thread::sleep(Duration::from_millis(50));
        };
        assert!(
            status.success(),
            "concurrent warm-only process should succeed after the lock is released; status: {status:?}; stdout: {:?}; stderr: {:?}",
            read_lossy(&child_stdout_path),
            read_lossy(&child_stderr_path)
        );
    }
    assert!(
        acquired_path.exists(),
        "concurrent warm-only process should acquire the store-layer lock after it is released"
    );
    *lock = Some(StoreLayersLock::acquire());
}

fn wait_for_lock_marker(
    marker: &Path,
    child: &mut std::process::Child,
    child_stdout_path: &Path,
    child_stderr_path: &Path,
    context: &str,
) {
    let _phase = Phase::new("wait_for_lock_marker");
    let deadline = Instant::now() + LOCK_MARKER_TIMEOUT;
    loop {
        if marker.exists() {
            return;
        }
        if let Some(status) = child
            .try_wait()
            .expect("concurrent warm-only process status should be readable")
        {
            panic!(
                "{context}; process exited before reaching the lock; status: {status:?}; stdout: {:?}; stderr: {:?}",
                read_lossy(child_stdout_path),
                read_lossy(child_stderr_path)
            );
        }
        assert!(
            Instant::now() < deadline,
            "{context}; marker '{}' did not appear; stdout: {:?}; stderr: {:?}",
            marker.display(),
            read_lossy(child_stdout_path),
            read_lossy(child_stderr_path)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn read_lossy(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| format!("<failed to read {path:?}: {error}>"))
}

fn verify_failure_cleanup(workspace: &TestWorkspace, fixture: &EvaluatedFixture) {
    let _phase = Phase::new("verify_failure_cleanup");
    let leaking_workspace = TestWorkspace::new();
    let root = leaking_workspace.root.clone();
    let container = unique_name("nix-moat-e2e-failure-container");
    let temp_volume = unique_name("nix-moat-e2e-failure-volume");
    leaking_workspace.track_temp_container(&container);
    leaking_workspace.track_temp_volume(&temp_volume);
    let image_ref = ensure_pinned_image_in_workspace(workspace, fixture);
    let closure_container = container.clone();
    let closure_temp_volume = temp_volume.clone();

    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        leaking_workspace.podman_ok(
            &["volume", "create", &closure_temp_volume],
            "failure-cleanup temporary volume should be creatable",
        );
        leaking_workspace.podman_ok(
            &["create", "--name", &closure_container, &image_ref, "true"],
            "failure-cleanup temporary container should be creatable",
        );
        fs::write(
            leaking_workspace.project.join("temporary-marker"),
            "temporary\n",
        )
        .expect("temporary project file should be writable");
        panic!("intentional panic to verify temporary resource cleanup");
    }));
    std::panic::set_hook(previous_hook);

    assert!(
        result.is_err(),
        "failure-cleanup scenario should panic to trigger Drop cleanup"
    );
    assert!(
        !root.exists(),
        "temporary project workspace '{}' should be removed after failure",
        root.display()
    );
    assert!(
        !workspace.container_exists(&container),
        "temporary container '{container}' should be removed after failure"
    );
    assert!(
        !workspace.volume_exists(&temp_volume),
        "temporary volume '{temp_volume}' should be removed after failure"
    );
}
