//! End-to-end check: overlay the immutable binaries base with a disposable
//! per-run upper, fresh host devshell entry, container reuse, restart, manual
//! teardown, cache restoration, and fixture moat package forwarding.

use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::fixture::{EvaluatedFixture, evaluate_image_ref, materialize_fixture};
use crate::fuse::verify_fuse_composition_prerequisite;
use crate::harness::{
    Phase, StoreLayersLock, TestWorkspace, VolumeInfo, check_fuse_prerequisites,
    check_prerequisites, container_name, create_overlay_upper_work_volume, inspect_volume,
    lock_ignoring_poison, overlay_volume_spec, run_quiet_podman, unique_name,
    verify_rootless_overlay_prerequisite,
};
use crate::layers::{
    BINARIES_LAYER_INDEX, BaseVolumeBaselines, DEPENDENCIES_LAYER_INDEX, IMAGE_PACKAGE_ATTR,
    LAYERS, VolumeBaseline, assert_volume_store_contents_fresh, bootstrap_layers_with_validation,
    build_package_image, load_image_package, required_layer_store_paths,
    snapshot_volume_for_mutation, verification_container_runs, warm_base_volume_baselines,
};
use crate::lifecycle::{
    verify_command_wrapper_host_devshell,
    verify_command_wrapper_regenerates_after_moat_devshell_change,
    verify_fixture_moat_package_and_server, verify_forward_env_delivery, verify_fresh_host_entry,
    verify_invalid_name_command_wrapper_fails_host_entry,
    verify_manual_teardown_recreates_container,
    verify_missing_package_command_wrapper_fails_host_entry,
    verify_mixed_command_wrapper_host_devshell, verify_package_command_wrapper_host_devshell,
    verify_running_container_reuse, verify_stopped_container_restart,
};

pub(crate) fn run() {
    let _root_phase = Phase::new("end_to_end");
    check_prerequisites("rootless Podman end-to-end check");
    check_fuse_prerequisites("rootless Podman end-to-end check");
    // Hold the shared lock while bootstrapping base layers and preparing the
    // disposable overlay upper for this run so concurrent ignored runs
    // serialize.
    let _lock = StoreLayersLock::acquire();
    let workspace = TestWorkspace::new();
    let (run_volume, fixture, image_ref) = materialize_overlay_fixture(&workspace);
    let binaries_volume = LAYERS[BINARIES_LAYER_INDEX].volume;
    let base_volumes =
        prepare_overlay_prerequisite_and_base_volumes(&workspace, &fixture, &image_ref);

    let container = container_name(&workspace.project);
    workspace.track_temp_container(&container);
    assert!(
        !workspace.container_exists(&container),
        "fresh fixture project should not have a pre-existing moat container; unexpected container: '{container}'"
    );
    exercise_lifecycle_scenarios(&workspace, &fixture, &run_volume, &container);
    verify_command_wrapper_host_devshell(&workspace, &container);
    verify_mixed_command_wrapper_host_devshell(&workspace, &container);
    verify_package_command_wrapper_host_devshell(&workspace, &fixture, &container);
    verify_missing_package_command_wrapper_fails_host_entry(&workspace, &container);
    verify_invalid_name_command_wrapper_fails_host_entry(&workspace, &container);
    verify_command_wrapper_regenerates_after_moat_devshell_change(&workspace, &container);

    let dependency_paths = required_layer_store_paths(&fixture, DEPENDENCIES_LAYER_INDEX);
    let binaries_paths = required_layer_store_paths(&fixture, BINARIES_LAYER_INDEX);
    let verifications_before = verification_container_runs();
    run_final_verification_and_cleanup(
        &workspace,
        &fixture,
        [
            BaseVolumeCheck {
                layer_index: DEPENDENCIES_LAYER_INDEX,
                before: &base_volumes.dependency,
                paths: &dependency_paths,
                context: "the end-to-end check must preserve the dependency base volume",
            },
            BaseVolumeCheck {
                layer_index: BINARIES_LAYER_INDEX,
                before: &base_volumes.binaries,
                paths: &binaries_paths,
                context: "the end-to-end check must preserve the binaries base volume",
            },
        ],
    );
    let verifications_run = verification_container_runs() - verifications_before;
    assert!(
        verifications_run >= 2,
        "final post-run base-volume immutability checks should run fresh container verification for both base volumes regardless of the verification memo; expected at least 2 runs; actual: {verifications_run}"
    );

    // Cleanup owns the per-run overlay upper/work volume and moat container
    // through TestWorkspace tracking; drop the workspace explicitly so the
    // success path verifies removal while both base volumes remain.
    verify_cleanup_after_success(
        workspace,
        &run_volume,
        &container,
        [LAYERS[DEPENDENCIES_LAYER_INDEX].volume, binaries_volume],
    );
}

struct BaseVolumeCheck<'a> {
    layer_index: usize,
    before: &'a VolumeBaseline,
    paths: &'a [&'a str],
    context: &'a str,
}

fn run_final_verification_and_cleanup(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    checks: [BaseVolumeCheck<'_>; 2],
) {
    let _phase = Phase::new("final_verification_and_cleanup");
    let image_use = ImageUseTracker::new();
    let [dependency_check, binaries_check] = checks;
    let dependency_guard = image_use.guard();
    let binaries_guard = image_use.guard();
    thread::scope(|scope| {
        let cleanup_handle = scope.spawn(|| {
            let _cleanup_phase = Phase::new("cleanup");
            workspace.cleanup_tracked_containers();
            workspace.cleanup_tracked_volumes();
            {
                let _wait_phase = Phase::new("wait_for_image_release");
                image_use.wait_until_released();
            }
            workspace.cleanup_tracked_images();
        });
        let dependency_handle = scope.spawn(move || {
            verify_base_volume_fresh_and_unmutated(
                workspace,
                fixture,
                &dependency_check,
                dependency_guard,
            );
        });
        let binaries_handle = scope.spawn(move || {
            verify_base_volume_fresh_and_unmutated(
                workspace,
                fixture,
                &binaries_check,
                binaries_guard,
            );
        });
        join_scoped(dependency_handle);
        join_scoped(binaries_handle);
        join_scoped(cleanup_handle);
    });
}

fn verify_base_volume_fresh_and_unmutated(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    check: &BaseVolumeCheck<'_>,
    image_use_guard: ImageUseGuard,
) {
    let volume_name = LAYERS[check.layer_index].volume;
    let _phase = Phase::new(format!(
        "final_fresh_verify/{}",
        LAYERS[check.layer_index].name
    ));
    let after = assert_volume_store_contents_fresh(
        workspace,
        fixture,
        volume_name,
        check.paths,
        check.context,
    );
    drop(image_use_guard);
    assert_base_volume_unmutated(check.layer_index, check.before, &after, check.context);
}

struct ImageUseTracker {
    remaining: Mutex<usize>,
    released: Condvar,
}

impl ImageUseTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            remaining: Mutex::new(0),
            released: Condvar::new(),
        })
    }

    fn guard(self: &Arc<Self>) -> ImageUseGuard {
        *lock_ignoring_poison(&self.remaining) += 1;
        ImageUseGuard {
            tracker: Arc::clone(self),
        }
    }

    fn wait_until_released(&self) {
        let mut remaining = lock_ignoring_poison(&self.remaining);
        while *remaining > 0 {
            remaining = self
                .released
                .wait(remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

struct ImageUseGuard {
    tracker: Arc<ImageUseTracker>,
}

impl Drop for ImageUseGuard {
    fn drop(&mut self) {
        let mut remaining = lock_ignoring_poison(&self.tracker.remaining);
        *remaining -= 1;
        if *remaining == 0 {
            self.tracker.released.notify_all();
        }
    }
}

fn exercise_lifecycle_scenarios(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    run_volume: &str,
    container: &str,
) {
    let fresh_invocation = verify_fresh_host_entry(
        workspace,
        fixture,
        run_volume,
        container,
        "fresh-fixture-moat-package",
    );
    let container_id = workspace.inspect_container(container, "{{.Id}}");
    verify_fixture_moat_package_and_server(
        workspace,
        container,
        "fresh-fixture-moat-package",
        1,
        None,
        &fresh_invocation,
    );

    verify_forward_env_delivery(workspace, container, &container_id, "forward-env", 2);

    let reuse_invocation = verify_running_container_reuse(
        workspace,
        container,
        &container_id,
        "running-reuse-fixture-moat-package",
    );
    verify_fixture_moat_package_and_server(
        workspace,
        container,
        "running-reuse-fixture-moat-package",
        3,
        None,
        &reuse_invocation,
    );

    let restart_invocation = verify_stopped_container_restart(
        workspace,
        container,
        &container_id,
        "restart-fixture-moat-package",
    );
    verify_fixture_moat_package_and_server(
        workspace,
        container,
        "restart-fixture-moat-package",
        4,
        None,
        &restart_invocation,
    );

    let (preserved_cache, teardown_invocation) = verify_manual_teardown_recreates_container(
        workspace,
        fixture,
        container,
        &container_id,
        run_volume,
        "teardown-restore-fixture-moat-package",
    );
    // The fresh container has fresh logs, so this is its first forwarded
    // command even though it is the fourth moat package invocation overall.
    verify_fixture_moat_package_and_server(
        workspace,
        container,
        "teardown-restore-fixture-moat-package",
        1,
        Some(&preserved_cache),
        &teardown_invocation,
    );
}

fn verify_cleanup_after_success(
    workspace: TestWorkspace,
    run_volume: &str,
    container: &str,
    base_volumes: [&str; 2],
) {
    let real_podman = workspace.real_podman().to_path_buf();
    let workspace_root = workspace.root.clone();
    drop(workspace);

    assert!(
        !workspace_root.exists(),
        "end-to-end check workspace '{}' should be removed after success",
        workspace_root.display()
    );
    let container_status = run_quiet_podman(&real_podman, &["container", "exists", container]);
    assert!(
        container_status
            .as_ref()
            .is_some_and(|status| !status.success()),
        "per-run moat container '{container}' should be removed after end-to-end success; expected: absent; actual podman status: {container_status:?}"
    );
    let run_volume_status = run_quiet_podman(&real_podman, &["volume", "exists", run_volume]);
    assert!(
        run_volume_status
            .as_ref()
            .is_some_and(|status| !status.success()),
        "per-run overlay upper/work volume '{run_volume}' should be removed after end-to-end success; expected: absent; actual podman status: {run_volume_status:?}"
    );
    for volume in base_volumes {
        let base_status = run_quiet_podman(&real_podman, &["volume", "exists", volume]);
        assert!(
            base_status
                .as_ref()
                .is_some_and(std::process::ExitStatus::success),
            "base volume '{volume}' should remain after end-to-end success; expected: present; actual podman status: {base_status:?}"
        );
    }
}

fn materialize_overlay_fixture(workspace: &TestWorkspace) -> (String, EvaluatedFixture, String) {
    let run_volume = unique_name("nix-moat-e2e-run");
    workspace.track_temp_volume(&run_volume);
    let (upper_dir, work_dir) = prepare_overlay_volume(workspace, &run_volume);
    let binaries_volume = LAYERS[BINARIES_LAYER_INDEX].volume;
    let podman_options = vec![
        "--volume".to_owned(),
        overlay_volume_spec(binaries_volume, &upper_dir, &work_dir),
    ];
    materialize_fixture(&workspace.project, &podman_options);
    let (fixture, image_ref) = prepare_fixture_and_pinned_image(workspace);
    (run_volume, fixture, image_ref)
}

fn prepare_fixture_and_pinned_image(workspace: &TestWorkspace) -> (EvaluatedFixture, String) {
    let _phase = Phase::new("prepare_fixture_and_pinned_image");
    let image_ref_context = Phase::context();
    let fixture_context = Phase::context();
    thread::scope(|scope| {
        let image_ref_handle =
            scope.spawn(move || image_ref_context.run(|| evaluate_image_ref(&workspace.project)));
        let _image_phase = Phase::new("ensure_pinned_image");
        let image_path = build_package_image(&workspace.project, IMAGE_PACKAGE_ATTR);
        let image_ref = join_scoped(image_ref_handle);
        let fixture_project = &workspace.project;
        let fixture_image_ref = image_ref.clone();
        let fixture_handle = scope.spawn(move || {
            fixture_context.run(|| {
                EvaluatedFixture::evaluate_with_image_ref(fixture_project, &fixture_image_ref)
            })
        });
        let loaded_image_ref = load_image_package(workspace, &image_ref, &image_path);
        let fixture = join_scoped(fixture_handle);
        (fixture, loaded_image_ref)
    })
}

fn prepare_overlay_volume(workspace: &TestWorkspace, run_volume: &str) -> (PathBuf, PathBuf) {
    let _phase = Phase::new("prepare_overlay_volume");
    assert!(
        !workspace.volume_exists(run_volume),
        "disposable per-run overlay upper/work volume '{run_volume}' should not already exist"
    );
    let (_volume, upper_dir, work_dir) = create_overlay_upper_work_volume(
        workspace,
        run_volume,
        "disposable per-run overlay upper/work volume",
    );
    (upper_dir, work_dir)
}

fn prepare_overlay_prerequisite_and_base_volumes(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    image_ref: &str,
) -> BaseVolumeBaselines {
    let _phase = Phase::new("overlay_prerequisite_and_base_volumes");
    let verifications_before = verification_container_runs();
    let overlay_context = Phase::context();
    let fuse_context = Phase::context();
    let warm_baselines = thread::scope(|scope| {
        let overlay_handle = scope.spawn(move || {
            overlay_context.run(|| {
                verify_rootless_overlay_prerequisite(
                    workspace,
                    image_ref,
                    "rootless Podman end-to-end check",
                );
            });
        });
        let fuse_handle = scope.spawn(move || {
            fuse_context.run(|| {
                verify_fuse_composition_prerequisite(
                    workspace,
                    image_ref,
                    "rootless Podman end-to-end check",
                );
            });
        });
        let baselines = warm_base_volume_baselines(
            workspace,
            fixture,
            "end-to-end warm preflight should confirm complete base volumes before lifecycle work",
        );
        join_scoped(overlay_handle);
        join_scoped(fuse_handle);
        baselines
    });
    if let Some(baselines) = warm_baselines {
        let verifications_run = verification_container_runs() - verifications_before;
        assert_eq!(
            verifications_run, 0,
            "warm end-to-end preflight with complete base volumes must skip full bootstrap store verification; expected container verification runs: 0; actual: {verifications_run}"
        );
        return baselines;
    }
    bootstrap_and_baseline_base_volumes(workspace, fixture)
}

fn join_scoped<T>(handle: thread::ScopedJoinHandle<'_, T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn bootstrap_and_baseline_base_volumes(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) -> BaseVolumeBaselines {
    let _ = bootstrap_layers_with_validation(
        workspace,
        fixture,
        "end-to-end check should bootstrap or reuse both base volumes while preserving existing dependency contents",
    );
    let dependency = base_volume_baseline(
        workspace,
        DEPENDENCIES_LAYER_INDEX,
        "dependency base volume should exist after bootstrap",
    );
    let binaries = base_volume_baseline(
        workspace,
        BINARIES_LAYER_INDEX,
        "binaries base volume should exist after bootstrap",
    );
    BaseVolumeBaselines {
        dependency,
        binaries,
    }
}

fn base_volume_baseline(
    workspace: &TestWorkspace,
    layer_index: usize,
    context: &str,
) -> VolumeBaseline {
    let volume = inspect_volume(workspace, LAYERS[layer_index].volume)
        .unwrap_or_else(|| panic!("{context}; volume '{}' missing", LAYERS[layer_index].volume));
    VolumeBaseline::capture(volume)
}

fn assert_base_volume_unmutated(
    layer_index: usize,
    before: &VolumeBaseline,
    after: &VolumeInfo,
    context: &str,
) {
    assert_eq!(
        after.created_at, before.volume.created_at,
        "{context}; volume '{}' must not be recreated or replaced; before CreatedAt: {}, after CreatedAt: {}",
        LAYERS[layer_index].volume, before.volume.created_at, after.created_at
    );
    assert_eq!(
        after.label, before.volume.label,
        "{context}; volume '{}' label must not change; before label: {:?}, after label: {:?}",
        LAYERS[layer_index].volume, before.volume.label, after.label
    );
    assert_eq!(
        snapshot_volume_for_mutation(after),
        before.snapshot,
        "{context}; volume '{}' Nix store or validity database must not mutate",
        LAYERS[layer_index].volume
    );
}
