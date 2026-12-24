//! Warm-only check: bootstraps, reuses, invalidates, and cascades the layered
//! base store volumes; verifies lock serialization and failure cleanup.

use std::env;
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::fixture::{EvaluatedFixture, materialize_fixture};
use crate::harness::{
    LOCK_ACQUIRED_MARKER_ENV, LOCK_WAITING_MARKER_ENV, Phase, REUSE_ONLY_ENV, StoreLayersLock,
    TestWorkspace, check_prerequisites, unique_name,
};
use crate::layers::{
    BootstrapOutcome, LAYERS, bootstrap_and_check_layers, bootstrap_layers_with_validation,
    create_stale_labeled_volume, ensure_pinned_image_in_workspace, expected_outcomes,
    mark_stale_sentinels, remove_volume, reuse_layers_without_work,
};

pub(crate) const WARM_ONLY_TEST_NAME: &str =
    "warm_only_bootstraps_and_invalidates_layered_store_volumes";

const LOCK_MARKER_TIMEOUT: Duration = Duration::from_secs(60);
const LOCK_BLOCK_OBSERVATION: Duration = Duration::from_secs(1);
const CHILD_COMPLETION_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Copy)]
enum StaleMode {
    Missing,
    StaleLabel,
}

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
            "concurrent warm-only bootstrap with matching keys should wait for the lock, then reuse all base layers without layer work",
        );
        return;
    }

    let _ = bootstrap_layers_with_validation(
        &workspace,
        &fixture,
        "initial warm-only bootstrap should create or rebuild layers and preserve earlier layers",
    );
    let _ = reuse_layers_without_work(
        &workspace,
        &fixture,
        "second warm-only bootstrap with matching keys should reuse all base layers without layer work",
    );

    verify_lock_serializes_second_bootstrap(&workspace, &mut lock);

    exercise_stale_scenario(
        &workspace,
        &fixture,
        0,
        StaleMode::StaleLabel,
        "warm-only check with a stale deps label should rebuild deps, crates, and binaries",
    );
    exercise_stale_scenario(
        &workspace,
        &fixture,
        1,
        StaleMode::Missing,
        "warm-only check with a missing crates volume should rebuild crates and binaries while reusing deps",
    );
    exercise_stale_scenario(
        &workspace,
        &fixture,
        2,
        StaleMode::StaleLabel,
        "warm-only check with a stale binaries label should rebuild only binaries",
    );

    verify_failure_cleanup(&workspace, &fixture);

    let _ = reuse_layers_without_work(
        &workspace,
        &fixture,
        "final warm-only bootstrap after stale scenarios should reuse restored warm base layers without layer work",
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

fn exercise_stale_scenario(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    target_index: usize,
    mode: StaleMode,
    context: &str,
) {
    let _phase = Phase::new(format!("stale_scenario/{}", LAYERS[target_index].name));
    let mut states: Vec<Option<crate::harness::VolumeInfo>> = LAYERS
        .iter()
        .map(|spec| crate::harness::inspect_volume(workspace, spec.volume))
        .collect();
    let target = &LAYERS[target_index];
    match mode {
        StaleMode::Missing => {
            remove_volume(
                workspace,
                target.volume,
                &format!(
                    "{context}; old {} layer volume should be removable",
                    target.name
                ),
            );
            states[target_index] = None;
        }
        StaleMode::StaleLabel => {
            states[target_index] = Some(create_stale_labeled_volume(workspace, target_index));
        }
    }
    let expected = expected_outcomes(fixture, &states);
    for (index, outcome) in expected.iter().enumerate() {
        let expected_outcome = if index < target_index {
            BootstrapOutcome::Reused
        } else {
            BootstrapOutcome::Rebuilt
        };
        assert_eq!(
            *outcome, expected_outcome,
            "{context}; {} layer expected outcome mismatch",
            LAYERS[index].name
        );
    }
    mark_stale_sentinels(&states, &expected);
    let _ = bootstrap_and_check_layers(workspace, fixture, &expected, &states, context);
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
