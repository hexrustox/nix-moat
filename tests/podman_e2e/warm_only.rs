//! Warm-only check: bootstraps, reuses, and converges the two base store
//! volumes; verifies lock serialization and failure cleanup.

use std::env;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::fixture::{
    EvaluatedFixture, materialize_fixture, set_dependency_warming_failure, set_extra_dependency,
};
use crate::harness::{
    FIXTURE_CONTEXT_ENV, LOCK_ACQUIRED_MARKER_ENV, LOCK_WAITING_MARKER_ENV, Phase, REUSE_ONLY_ENV,
    StoreLayersLock, TestWorkspace, VolumeInfo, check_fuse_prerequisites, check_prerequisites,
    inspect_volume, unique_name,
};
use crate::layers::{
    BINARIES_LAYER_INDEX, BootstrapOutcome, CopyMechanism, DEPENDENCIES_LAYER_INDEX,
    HOST_STORE_DISABLED_ENV, LAYERS, LayerBootstrapEvidence, STALE_SENTINEL, StoreEntryState,
    VolumeBaseline, assert_clean_binaries_delta_layer, assert_layer_volume_contents,
    assert_store_entries_preserved, assert_volume_store_contents_fresh, bootstrap_and_check_layers,
    bootstrap_layers_with_validation, copy_volume, copy_volume_with_injected_reflink_failure,
    create_matching_labeled_volume, create_stale_labeled_volume, ensure_pinned_image,
    expected_outcomes, host_store_substitution_was_available, mark_stale_sentinels,
    probe_image_read_only_host_store, remove_volume, required_layer_store_paths,
    reuse_layers_without_work, reuse_layers_without_work_without_snapshots_or_verification,
    set_binaries_dependency_copyup_injection, set_binaries_warming_failure_injection,
    store_entry_manifest, store_path_in_volume, try_bootstrap_binaries, try_bootstrap_dependency,
    validate_host_store_layout, validate_host_store_layout_at, validity_db_registered_paths,
    validity_db_registered_paths_at_mount, verification_container_runs,
};

pub(crate) const WARM_ONLY_TEST_NAME: &str =
    "warm_only_bootstraps_and_invalidates_layered_store_volumes";

const LOCK_MARKER_TIMEOUT: Duration = Duration::from_secs(60);
const LOCK_BLOCK_OBSERVATION: Duration = Duration::from_secs(1);
const CHILD_COMPLETION_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) fn run() {
    let _root_phase = Phase::new("warm_only");
    check_prerequisites("rootless Podman warm-only check");
    check_fuse_prerequisites("rootless Podman warm-only check");
    let reuse_only = env::var_os(REUSE_ONLY_ENV).is_some();
    let mut lock = Some(StoreLayersLock::acquire());
    let workspace = TestWorkspace::new();

    if reuse_only {
        let fixture = load_fixture_context();
        let _ = reuse_layers_without_work_without_snapshots_or_verification(
            &workspace,
            &fixture,
            "concurrent warm-only bootstrap with complete base volumes should wait for the lock, then reuse both without layer work",
        );
        return;
    }

    materialize_fixture(&workspace.project, &[]);
    let fixture = EvaluatedFixture::evaluate(&workspace.project);
    let initial_volumes = bootstrap_layers_with_validation(
        &workspace,
        &fixture,
        "initial warm-only bootstrap should create, update, or reuse both base volumes while preserving existing dependency contents",
    );
    assert_clean_binaries_delta_layer(
        &initial_volumes[BINARIES_LAYER_INDEX],
        &initial_volumes[DEPENDENCIES_LAYER_INDEX],
        &fixture,
        "initial warm-only bootstrap should materialize a clean binaries delta over the dependency volume",
    );
    let verification_before_reuse = verification_container_runs();
    let _ = reuse_layers_without_work(
        &workspace,
        &fixture,
        "second warm-only bootstrap with complete base volumes should reuse both without layer work",
    );
    assert_eq!(
        verification_container_runs(),
        verification_before_reuse,
        "repeated verification of unchanged base volumes should skip redundant container store verification; expected container verification runs: {verification_before_reuse}; actual: {}",
        verification_container_runs()
    );

    verify_lock_serializes_second_bootstrap(&workspace, &mut lock, &fixture);

    exercise_additive_update_and_stale_binaries(&workspace);
    exercise_missing_dependency_volume(&workspace, &fixture);
    exercise_failed_dependency_update(&workspace, &fixture);
    exercise_missing_binaries_paths_with_failed_rebuild(&workspace, &fixture);
    verify_composed_binaries_validity_db_shadowing(&workspace, &fixture);

    verify_failure_cleanup(&workspace, &fixture);
    verify_copy_mechanisms(&workspace);
    verify_host_store_probe_fallback_paths(&workspace, &fixture);

    let verification_before_final_reuse = verification_container_runs();
    let _ = reuse_layers_without_work(
        &workspace,
        &fixture,
        "final warm-only bootstrap after base volume scenarios should reuse restored warm base volumes without layer work",
    );
    assert_eq!(
        verification_container_runs(),
        verification_before_final_reuse,
        "final reuse of unchanged base volumes should skip redundant container store verification; expected container verification runs: {verification_before_final_reuse}; actual: {}",
        verification_container_runs()
    );
}

fn inspect_layer_states(workspace: &TestWorkspace) -> Vec<Option<VolumeInfo>> {
    LAYERS
        .iter()
        .map(|spec| inspect_volume(workspace, spec.volume))
        .collect()
}

fn existing_volume(workspace: &TestWorkspace, name: &str, context: &str) -> VolumeInfo {
    inspect_volume(workspace, name)
        .unwrap_or_else(|| panic!("{context}; expected volume '{name}' to exist; actual: missing"))
}

fn assert_binaries_snapshot_matches_baseline(
    evidence: &LayerBootstrapEvidence,
    baseline: &VolumeBaseline,
    context: &str,
) {
    let binaries = &evidence.layers[BINARIES_LAYER_INDEX];
    let binaries_snapshot = binaries.snapshot.as_ref().unwrap_or_else(|| {
        panic!(
            "{context}; reusing valid binaries volume should return its captured mutation snapshot; expected: snapshot present; actual: missing"
        )
    });
    assert_eq!(
        binaries_snapshot, &baseline.snapshot,
        "{context}; expected binaries volume mutation snapshot: {:?}; actual: {:?}",
        baseline.snapshot, binaries_snapshot
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "additive dependency convergence scenario stays in one test flow with shared diagnostics"
)]
fn exercise_additive_update_and_stale_binaries(workspace: &TestWorkspace) {
    let _phase = Phase::new("additive_dependency_update_and_stale_binaries");
    let dependency_before = existing_volume(
        workspace,
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume,
        "additive dependency update precondition",
    );

    let mut states = inspect_layer_states(workspace);
    states[BINARIES_LAYER_INDEX] =
        Some(create_stale_labeled_volume(workspace, BINARIES_LAYER_INDEX));
    set_extra_dependency(&workspace.project, true);
    let updated_fixture = EvaluatedFixture::evaluate(&workspace.project);
    let controlled_paths = &updated_fixture.controlled_dependency_paths;
    for path in controlled_paths {
        assert!(
            !store_path_in_volume(&dependency_before, path),
            "additive dependency update precondition; controlled real Nix dependency path '{path}' should be absent from dependency volume before update; host path: {}",
            dependency_before.mountpoint.display()
        );
    }

    let expected = expected_outcomes(&updated_fixture, &states);
    assert_eq!(
        expected[DEPENDENCIES_LAYER_INDEX],
        BootstrapOutcome::Updated,
        "additive dependency update scenario; expected dependency outcome: {:?}; actual: {:?}",
        BootstrapOutcome::Updated,
        expected[DEPENDENCIES_LAYER_INDEX]
    );
    assert_eq!(
        expected[BINARIES_LAYER_INDEX],
        BootstrapOutcome::Rebuilt,
        "additive dependency update with stale binaries scenario; expected binaries outcome: {:?}; actual: {:?}",
        BootstrapOutcome::Rebuilt,
        expected[BINARIES_LAYER_INDEX]
    );
    mark_stale_sentinels(&states, &expected);
    let verifications_before = verification_container_runs();
    let evidence = bootstrap_and_check_layers(
        workspace,
        &updated_fixture,
        &expected,
        &states,
        "warm-only check with an additive dependency update and stale binaries should update dependencies in place and rebuild binaries from the converged dependency volume",
    );
    let verifications_run = verification_container_runs() - verifications_before;
    assert!(
        verifications_run >= 2,
        "additive dependency update and binaries replacement should invalidate verification memo for both changed volumes; expected at least 2 container verification runs; actual: {verifications_run}"
    );

    let dependency_after = &evidence.layers[DEPENDENCIES_LAYER_INDEX].volume;
    let binaries_after = &evidence.layers[BINARIES_LAYER_INDEX].volume;
    assert_clean_binaries_delta_layer(
        binaries_after,
        dependency_after,
        &updated_fixture,
        "additive dependency update and stale binaries rebuild should materialize a clean binaries delta",
    );
    assert_eq!(
        dependency_after.created_at, dependency_before.created_at,
        "additive dependency update must preserve dependency volume identity; before CreatedAt: {}, after CreatedAt: {}",
        dependency_before.created_at, dependency_after.created_at
    );
    let expected_binary_key = updated_fixture.required_layer_key(BINARIES_LAYER_INDEX);
    assert_eq!(
        binaries_after.label.as_deref(),
        Some(expected_binary_key),
        "rebuilt binaries volume should carry the evaluated binaries layer key label; expected: {expected_binary_key:?}; actual: {:?}",
        binaries_after.label
    );
    for path in controlled_paths {
        assert!(
            store_path_in_volume(dependency_after, path),
            "additive dependency update should add controlled real Nix dependency path '{path}' to the dependency volume"
        );
        assert!(
            !store_path_in_volume(binaries_after, path),
            "rebuilding binaries after an additive dependency update must keep controlled dependency path '{path}' out of the binaries delta volume"
        );
        assert!(
            validity_db_registered_paths(binaries_after).contains(path),
            "rebuilding binaries after an additive dependency update should register controlled dependency path '{path}' in the binaries validity database"
        );
    }

    set_extra_dependency(&workspace.project, false);
    let restored_fixture = EvaluatedFixture::evaluate(&workspace.project);
    let restored = reuse_layers_without_work(
        workspace,
        &restored_fixture,
        "warm-only check after removing the controlled extra dependency requirement should reuse the dependency volume and valid binaries without layer work",
    );
    for path in &updated_fixture.controlled_dependency_paths {
        assert!(
            store_path_in_volume(&restored[DEPENDENCIES_LAYER_INDEX], path),
            "dependency volume must retain additive controlled store path '{path}' as an old path after the requirement is removed"
        );
        assert!(
            !store_path_in_volume(&restored[BINARIES_LAYER_INDEX], path),
            "binaries delta volume must not retain controlled dependency store path '{path}' after the requirement is removed"
        );
        assert!(
            validity_db_registered_paths(&restored[BINARIES_LAYER_INDEX]).contains(path),
            "binaries validity database must retain registration of controlled dependency store path '{path}' after the requirement is removed"
        );
    }
}

fn exercise_missing_dependency_volume(workspace: &TestWorkspace, fixture: &EvaluatedFixture) {
    let _phase = Phase::new("missing_dependency_volume");
    let old_dependency = existing_volume(
        workspace,
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume,
        "missing dependency volume precondition",
    );
    let binaries_before = existing_volume(
        workspace,
        LAYERS[BINARIES_LAYER_INDEX].volume,
        "missing dependency volume precondition",
    );
    let binaries_baseline = VolumeBaseline::capture(binaries_before);
    remove_volume(
        workspace,
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume,
        "dependency base volume should be manually removable as its reset mechanism",
    );
    assert!(
        !workspace.volume_exists(LAYERS[DEPENDENCIES_LAYER_INDEX].volume),
        "manually removed dependency volume '{}' should be absent before bootstrap",
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume
    );

    let states = inspect_layer_states(workspace);
    let expected = expected_outcomes(fixture, &states);
    assert_eq!(
        expected[DEPENDENCIES_LAYER_INDEX],
        BootstrapOutcome::Created,
        "missing dependency volume scenario; expected deps outcome: {:?}; actual: {:?}",
        BootstrapOutcome::Created,
        expected[DEPENDENCIES_LAYER_INDEX]
    );
    assert_eq!(
        expected[BINARIES_LAYER_INDEX],
        BootstrapOutcome::Reused,
        "missing dependency volume scenario; valid binaries should be reused; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Reused,
        expected[BINARIES_LAYER_INDEX]
    );
    let verifications_before = verification_container_runs();
    let evidence = bootstrap_and_check_layers(
        workspace,
        fixture,
        &expected,
        &states,
        "warm-only check with a missing dependency volume should create and warm it while reusing the valid binaries volume without layer work",
    );
    let dependency_after = &evidence.layers[DEPENDENCIES_LAYER_INDEX].volume;
    let binaries_after = &evidence.layers[BINARIES_LAYER_INDEX].volume;
    assert_clean_binaries_delta_layer(
        binaries_after,
        dependency_after,
        fixture,
        "missing dependency recreation should keep the reused binaries volume a clean delta",
    );
    let verifications_run = verification_container_runs() - verifications_before;
    assert_eq!(
        verifications_run, 1,
        "recreated dependency volume should require fresh verification while unchanged binaries reuse skips verification; expected container verification runs: 1; actual: {verifications_run}"
    );
    assert_ne!(
        dependency_after.created_at, old_dependency.created_at,
        "newly created dependency volume should be a fresh volume incarnation; old CreatedAt: {}, new CreatedAt: {}",
        old_dependency.created_at, dependency_after.created_at
    );
    assert_eq!(
        dependency_after.label, None,
        "newly created dependency volume '{}' must carry no layer key label; actual label: {:?}",
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume, dependency_after.label
    );
    assert_eq!(
        binaries_after.created_at, binaries_baseline.volume.created_at,
        "dependency volume removal and recreation must not recreate valid binaries volume; before CreatedAt: {}, after CreatedAt: {}",
        binaries_baseline.volume.created_at, binaries_after.created_at
    );
    assert_binaries_snapshot_matches_baseline(
        &evidence,
        &binaries_baseline,
        "dependency volume removal and recreation must not mutate valid binaries volume Nix store or validity database",
    );
}

fn exercise_failed_dependency_update(workspace: &TestWorkspace, fixture: &EvaluatedFixture) {
    let _phase = Phase::new("failed_dependency_update");
    let dependency_before = existing_volume(
        workspace,
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume,
        "failed dependency update precondition",
    );
    let binaries_before = existing_volume(
        workspace,
        LAYERS[BINARIES_LAYER_INDEX].volume,
        "failed dependency update precondition",
    );
    let dependency_entries_before = store_entry_manifest(&dependency_before);
    let binaries_baseline = VolumeBaseline::capture(binaries_before);

    let failing_fixture = prepare_failed_dependency_update(workspace, &dependency_before);
    run_failing_dependency_bootstrap(workspace, &failing_fixture);
    verify_failed_dependency_update_retention(
        workspace,
        fixture,
        &failing_fixture,
        &dependency_before,
        &dependency_entries_before,
        &binaries_baseline,
    );
    retry_failed_dependency_update_and_restore_reuse(
        workspace,
        &failing_fixture,
        &dependency_before,
        &binaries_baseline,
    );
}

fn prepare_failed_dependency_update(
    workspace: &TestWorkspace,
    dependency_before: &VolumeInfo,
) -> EvaluatedFixture {
    set_extra_dependency(&workspace.project, true);
    set_dependency_warming_failure(&workspace.project, true);
    let failing_fixture = EvaluatedFixture::evaluate(&workspace.project);
    for path in &failing_fixture.controlled_dependency_paths {
        assert!(
            !store_path_in_volume(dependency_before, path),
            "failed dependency update scenario precondition; controlled real Nix dependency path '{path}' should be absent from dependency volume before failure; host path: {}",
            dependency_before.mountpoint.display()
        );
    }
    let states = inspect_layer_states(workspace);
    let expected = expected_outcomes(&failing_fixture, &states);
    assert_eq!(
        expected[DEPENDENCIES_LAYER_INDEX],
        BootstrapOutcome::Updated,
        "failed dependency update scenario precondition; existing dependency volume should be incomplete and require in-place warming; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Updated,
        expected[DEPENDENCIES_LAYER_INDEX]
    );
    assert_eq!(
        expected[BINARIES_LAYER_INDEX],
        BootstrapOutcome::Rebuilt,
        "failed dependency update scenario precondition; enabling the dependency warming failure marker changes the dependency target path, so binaries would need rebuilding only after dependency convergence; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Rebuilt,
        expected[BINARIES_LAYER_INDEX]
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
            && failure.contains(LAYERS[DEPENDENCIES_LAYER_INDEX].target_attr)
            && failure.contains("intentional dependency warming failure"),
        "failed dependency update scenario; dependency warming should fail through the fixture-controlled `layer-dependencies` build failure; expected failure to name warming deps layer, target attribute {:?}, and injected failure; actual failure: {failure:?}",
        LAYERS[DEPENDENCIES_LAYER_INDEX].target_attr,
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

fn verify_failed_dependency_update_retention(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    failing_fixture: &EvaluatedFixture,
    dependency_before: &VolumeInfo,
    dependency_entries_before: &std::collections::BTreeMap<String, StoreEntryState>,
    binaries_baseline: &VolumeBaseline,
) {
    let dependency_failed = existing_volume(
        workspace,
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume,
        "failed dependency update scenario; existing dependency volume should remain in place after failure",
    );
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
        LAYERS[DEPENDENCIES_LAYER_INDEX].name,
        "failed dependency update scenario",
    );
    let previous_required_paths = required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX);
    let verifications_before = verification_container_runs();
    let _ = assert_volume_store_contents_fresh(
        workspace,
        fixture,
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume,
        &previous_required_paths,
        "failed dependency update scenario; previously valid required dependency paths should remain present and freshly verifiable after failure",
    );
    assert!(
        verification_container_runs() > verifications_before,
        "post-failure verifiability check should run fresh container store verification even if memoized verification exists; expected verification runs > {verifications_before}; actual: {}",
        verification_container_runs()
    );
    let failed_states = inspect_layer_states(workspace);
    let failed_expected = expected_outcomes(failing_fixture, &failed_states);
    assert_eq!(
        failed_expected[DEPENDENCIES_LAYER_INDEX],
        BootstrapOutcome::Updated,
        "failed dependency update scenario; dependency volume should remain incomplete after failure regardless of harmless valid partial additions; expected: {:?}; actual: {:?}; required paths: {:?}",
        BootstrapOutcome::Updated,
        failed_expected[DEPENDENCIES_LAYER_INDEX],
        required_layer_store_paths(failing_fixture, DEPENDENCIES_LAYER_INDEX),
    );
    assert_eq!(
        failed_expected[BINARIES_LAYER_INDEX],
        BootstrapOutcome::Rebuilt,
        "failed dependency update scenario; the failure fixture changes the dependency target path, so binaries remains untested for rebuild while dependency warming fails first; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Rebuilt,
        failed_expected[BINARIES_LAYER_INDEX]
    );

    let binaries_failed = existing_volume(
        workspace,
        LAYERS[BINARIES_LAYER_INDEX].volume,
        "failed dependency update scenario; binaries base volume should exist after failed dependency update",
    );
    assert_eq!(
        binaries_failed.created_at, binaries_baseline.volume.created_at,
        "failed dependency update scenario; failed update must not recreate binaries volume; before CreatedAt: {}, after CreatedAt: {}",
        binaries_baseline.volume.created_at, binaries_failed.created_at
    );
    assert_eq!(
        binaries_failed.label, binaries_baseline.volume.label,
        "failed dependency update scenario; failed update must not change binaries volume label; before label: {:?}, after label: {:?}",
        binaries_baseline.volume.label, binaries_failed.label
    );
    let binaries_failed_baseline = VolumeBaseline::capture(binaries_failed);
    assert_eq!(
        binaries_failed_baseline.snapshot, binaries_baseline.snapshot,
        "failed dependency update scenario; failed update must not replace or mutate the binaries volume Nix store or validity database"
    );
}

fn retry_failed_dependency_update_and_restore_reuse(
    workspace: &TestWorkspace,
    failing_fixture: &EvaluatedFixture,
    dependency_before: &VolumeInfo,
    binaries_baseline: &VolumeBaseline,
) {
    set_dependency_warming_failure(&workspace.project, false);
    let retry_fixture = EvaluatedFixture::evaluate(&workspace.project);
    assert_retry_preconditions(&retry_fixture, failing_fixture, workspace);
    let _ = retry_dependency_with_host_store_disabled(workspace, &retry_fixture, dependency_before);
    assert_converged_retry_reuse(
        workspace,
        &retry_fixture,
        dependency_before,
        binaries_baseline,
    );
    restore_extra_dependency_and_check_retained_paths(workspace, failing_fixture);
}

fn assert_retry_preconditions(
    retry_fixture: &EvaluatedFixture,
    failing_fixture: &EvaluatedFixture,
    workspace: &TestWorkspace,
) {
    assert_eq!(
        retry_fixture.controlled_dependency_paths, failing_fixture.controlled_dependency_paths,
        "failed dependency update retry precondition; retry fixture should keep the same controlled dependency paths; expected: {:?}; actual: {:?}",
        failing_fixture.controlled_dependency_paths, retry_fixture.controlled_dependency_paths
    );
    let retry_states = inspect_layer_states(workspace);
    let retry_expected = expected_outcomes(retry_fixture, &retry_states);
    assert_eq!(
        retry_expected[DEPENDENCIES_LAYER_INDEX],
        BootstrapOutcome::Updated,
        "failed dependency update retry precondition; dependency volume should still need missing required paths added; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Updated,
        retry_expected[DEPENDENCIES_LAYER_INDEX]
    );
    assert_eq!(
        retry_expected[BINARIES_LAYER_INDEX],
        BootstrapOutcome::Reused,
        "failed dependency update retry precondition; valid binaries should be reused; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Reused,
        retry_expected[BINARIES_LAYER_INDEX]
    );
}

fn retry_dependency_with_host_store_disabled(
    workspace: &TestWorkspace,
    retry_fixture: &EvaluatedFixture,
    dependency_before: &VolumeInfo,
) -> VolumeInfo {
    workspace.reset_podman_log();
    {
        let _disabled_host_store = DisableHostStoreEnv::set();
        let outcome = match try_bootstrap_dependency(workspace, retry_fixture) {
            Ok(outcome) => outcome,
            Err(failure) => panic!(
                "retrying failed dependency update with host-store substitution disabled should fall back to configured substituters and succeed; actual failure: {failure}"
            ),
        };
        assert_eq!(
            outcome,
            BootstrapOutcome::Updated,
            "retrying failed dependency update with host-store substitution disabled; expected dependency outcome: {:?}; actual: {:?}",
            BootstrapOutcome::Updated,
            outcome
        );
    }
    assert_fallback_warming_cleanup(workspace);

    let verifications_before = verification_container_runs();
    let dependency_retried = assert_layer_volume_contents(
        workspace,
        retry_fixture,
        DEPENDENCIES_LAYER_INDEX,
        "retrying failed dependency update should converge the dependency volume and pass full store and validity database verification",
    );
    assert!(
        verification_container_runs() > verifications_before,
        "retrying failed dependency update should verify the mutated dependency volume state again; expected verification runs > {verifications_before}; actual: {}",
        verification_container_runs()
    );
    assert_eq!(
        dependency_retried.created_at, dependency_before.created_at,
        "retrying failed dependency update must converge on the same dependency volume identity; before CreatedAt: {}, after CreatedAt: {}",
        dependency_before.created_at, dependency_retried.created_at
    );
    for path in &required_layer_store_paths(retry_fixture, DEPENDENCIES_LAYER_INDEX) {
        assert!(
            store_path_in_volume(&dependency_retried, path),
            "retrying failed dependency update should add required dependency path '{path}' to the same dependency volume"
        );
    }
    dependency_retried
}

fn assert_fallback_warming_cleanup(workspace: &TestWorkspace) {
    let podman_log = workspace.podman_log();
    let warm_containers: Vec<&str> = podman_log
        .lines()
        .filter_map(|line| line.strip_prefix("run --name "))
        .filter_map(|rest| rest.split_whitespace().next())
        .collect();
    assert_eq!(
        warm_containers.len(),
        1,
        "retrying failed dependency update with host-store substitution disabled should start exactly one warming container; actual containers: {warm_containers:?}; podman log: {podman_log:?}"
    );
    for container in &warm_containers {
        assert!(
            !workspace.container_exists(container),
            "retrying failed dependency update with host-store substitution disabled should clean up temporary warming container '{container}'"
        );
    }
    for line in podman_log.lines().filter(|line| line.starts_with("run ")) {
        assert!(
            !line.contains("/nix:/host-nix/nix:ro"),
            "retrying failed dependency update with host-store substitution disabled must not mount the host Nix store read-only; unexpected podman invocation: {line:?}; podman log: {podman_log:?}"
        );
    }
}

fn assert_converged_retry_reuse(
    workspace: &TestWorkspace,
    retry_fixture: &EvaluatedFixture,
    dependency_before: &VolumeInfo,
    binaries_baseline: &VolumeBaseline,
) {
    let states_after_retry = inspect_layer_states(workspace);
    let converged_expected = [BootstrapOutcome::Reused, BootstrapOutcome::Reused];
    let verifications_before_reuse = verification_container_runs();
    let evidence = bootstrap_and_check_layers(
        workspace,
        retry_fixture,
        &converged_expected,
        &states_after_retry,
        "a full bootstrap after retrying the failed dependency update should reuse both converged base volumes without layer work",
    );
    assert_eq!(
        verification_container_runs(),
        verifications_before_reuse,
        "reusing converged volumes after failed dependency update retry should skip redundant container verification; expected: {verifications_before_reuse}; actual: {}",
        verification_container_runs()
    );
    assert_eq!(
        evidence.layers[DEPENDENCIES_LAYER_INDEX].volume.created_at, dependency_before.created_at,
        "retrying failed dependency update must keep the converged dependency volume identity; before CreatedAt: {}, after CreatedAt: {}",
        dependency_before.created_at, evidence.layers[DEPENDENCIES_LAYER_INDEX].volume.created_at
    );
    assert_eq!(
        evidence.layers[BINARIES_LAYER_INDEX].volume.created_at,
        binaries_baseline.volume.created_at,
        "retrying failed dependency update must not recreate valid binaries volume; before CreatedAt: {}, after CreatedAt: {}",
        binaries_baseline.volume.created_at,
        evidence.layers[BINARIES_LAYER_INDEX].volume.created_at
    );
    assert_binaries_snapshot_matches_baseline(
        &evidence,
        binaries_baseline,
        "retrying failed dependency update must not mutate valid binaries volume Nix store or validity database",
    );
}

fn restore_extra_dependency_and_check_retained_paths(
    workspace: &TestWorkspace,
    failing_fixture: &EvaluatedFixture,
) {
    set_extra_dependency(&workspace.project, false);
    let restored_fixture = EvaluatedFixture::evaluate(&workspace.project);
    let restored = reuse_layers_without_work(
        workspace,
        &restored_fixture,
        "warm-only check after failed dependency update and retry should reuse both base volumes without layer work",
    );
    for path in &failing_fixture.controlled_dependency_paths {
        assert!(
            store_path_in_volume(&restored[DEPENDENCIES_LAYER_INDEX], path),
            "retrying failed dependency update should retain controlled dependency path '{path}' in the dependency volume after the extra requirement is removed"
        );
    }
}

struct MissingBinariesScenario {
    states: Vec<Option<VolumeInfo>>,
    expected: Vec<BootstrapOutcome>,
    stale_binaries: VolumeInfo,
    dependency_baseline: VolumeBaseline,
}

fn exercise_missing_binaries_paths_with_failed_rebuild(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) {
    let _phase = Phase::new("missing_binaries_paths_and_failed_rebuild");
    let scenario = prepare_missing_binaries_scenario(workspace, fixture);
    let failure = run_failed_binaries_rebuild(workspace, fixture);
    assert_failed_binaries_rebuild_preserved_base(workspace, &scenario, &failure);
    let copyup_failure = run_dependency_copyup_rejected_binaries_rebuild(workspace, fixture);
    assert_failed_binaries_rebuild_preserved_base(workspace, &scenario, &copyup_failure);
    assert_successful_binaries_rebuild(workspace, fixture, &scenario);
}

fn run_dependency_copyup_rejected_binaries_rebuild(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) -> String {
    set_binaries_dependency_copyup_injection(&workspace.project, true);
    workspace.reset_podman_log();
    let verifications_before_failure = verification_container_runs();
    let outcome = try_bootstrap_binaries(workspace, fixture);
    set_binaries_dependency_copyup_injection(&workspace.project, false);
    let failure = match outcome {
        Ok(outcome) => panic!(
            "unexpected dependency copy-up scenario; expected binaries bootstrap to fail after warming detects an existing dependency store entry in the delta upper; actual outcome: {outcome:?}"
        ),
        Err(failure) => failure,
    };
    assert!(
        failure.contains(
            "unexpectedly copied up, duplicated, or modified existing dependency store entry"
        ) && failure.contains("refusing to publish layer")
            && failure.contains("removing failed binaries staging volume"),
        "unexpected dependency copy-up scenario; binaries warming should fail when the delta upper contains an existing dependency store entry and clean up its artifacts; actual failure: {failure:?}"
    );
    assert_eq!(
        verification_container_runs(),
        verifications_before_failure,
        "rejected dependency copy-up must not run store verification on the unpublishable staging volume; expected verification runs: {verifications_before_failure}; actual: {}",
        verification_container_runs()
    );
    failure
}

fn prepare_missing_binaries_scenario(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) -> MissingBinariesScenario {
    let mut states = inspect_layer_states(workspace);
    states[BINARIES_LAYER_INDEX] = Some(create_matching_labeled_volume(
        workspace,
        fixture,
        BINARIES_LAYER_INDEX,
    ));
    let stale_binaries = states[BINARIES_LAYER_INDEX]
        .as_ref()
        .unwrap_or_else(|| {
            panic!(
                "missing binaries paths scenario precondition; expected matching-label binaries volume to exist; actual: missing"
            )
        })
        .clone();
    let expected_key = fixture.required_layer_key(BINARIES_LAYER_INDEX);
    assert_eq!(
        stale_binaries.label.as_deref(),
        Some(expected_key),
        "missing binaries paths scenario precondition; expected matching label {expected_key:?}; actual label: {:?}",
        stale_binaries.label
    );

    let required = required_layer_store_paths(fixture, BINARIES_LAYER_INDEX);
    for path in &required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX) {
        assert!(
            !required.contains(path),
            "binaries layer required store paths must be its own delta paths, not dependency store path '{path}'; actual required paths: {required:?}"
        );
    }
    assert!(
        required
            .iter()
            .any(|path| !store_path_in_volume(&stale_binaries, path)),
        "missing binaries paths scenario precondition; matching-label volume should lack at least one required path; checked paths: {required:?}"
    );
    let expected = expected_outcomes(fixture, &states);
    assert_eq!(
        expected[DEPENDENCIES_LAYER_INDEX],
        BootstrapOutcome::Reused,
        "missing binaries paths scenario; dependency volume should be reused; expected: {:?}; actual: {:?}",
        BootstrapOutcome::Reused,
        expected[DEPENDENCIES_LAYER_INDEX]
    );
    assert_eq!(
        expected[BINARIES_LAYER_INDEX],
        BootstrapOutcome::Rebuilt,
        "matching-label binaries volume missing required paths; expected outcome: {:?}; actual: {:?}",
        BootstrapOutcome::Rebuilt,
        expected[BINARIES_LAYER_INDEX]
    );
    mark_stale_sentinels(&states, &expected);
    let dependency_before = existing_volume(
        workspace,
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume,
        "missing binaries paths scenario precondition",
    );
    let dependency_baseline = VolumeBaseline::capture(dependency_before);
    MissingBinariesScenario {
        states,
        expected,
        stale_binaries,
        dependency_baseline,
    }
}

fn run_failed_binaries_rebuild(workspace: &TestWorkspace, fixture: &EvaluatedFixture) -> String {
    set_binaries_warming_failure_injection(&workspace.project, true);
    workspace.reset_podman_log();
    let verifications_before_failure = verification_container_runs();
    let failure = match try_bootstrap_binaries(workspace, fixture) {
        Ok(outcome) => panic!(
            "failed binaries rebuild scenario; expected binaries bootstrap to fail deterministically during warming; actual outcome: {outcome:?}"
        ),
        Err(failure) => failure,
    };
    set_binaries_warming_failure_injection(&workspace.project, false);
    assert!(
        failure.contains("cannot warm binaries layer")
            && failure.contains(LAYERS[BINARIES_LAYER_INDEX].target_attr)
            && failure.contains("intentional binaries warming failure")
            && failure.contains("removing failed binaries staging volume")
            && failure.contains("upper")
            && failure.contains("work"),
        "failed binaries rebuild scenario; binaries warming should fail through the deterministic injection over the FUSE delta; expected failure to name warming binaries layer, target attribute {:?}, injected failure, and staging/upper/work cleanup; actual failure: {failure:?}",
        LAYERS[BINARIES_LAYER_INDEX].target_attr,
    );
    assert_eq!(
        verification_container_runs(),
        verifications_before_failure,
        "failed binaries rebuild should not run store verification on the half-built staging volume; expected verification runs: {verifications_before_failure}; actual: {}",
        verification_container_runs()
    );
    failure
}

#[expect(
    clippy::too_many_lines,
    reason = "failed rebuild assertions share one diagnostic flow over base volumes and cleanup artifacts"
)]
fn assert_failed_binaries_rebuild_preserved_base(
    workspace: &TestWorkspace,
    scenario: &MissingBinariesScenario,
    failure: &str,
) {
    assert!(
        failure.contains("removing failed binaries staging volume"),
        "failed binaries rebuild should report staging cleanup; actual failure: {failure:?}"
    );
    let podman_log = workspace.podman_log();
    let failures_staging: Vec<&str> = podman_log
        .lines()
        .filter_map(|line| line.strip_prefix("volume create --label "))
        .filter_map(|rest| rest.split_whitespace().last())
        .collect();
    assert_eq!(
        failures_staging.len(),
        1,
        "failed binaries rebuild should create exactly one staging volume; actual staging volumes: {failures_staging:?}; podman log: {podman_log:?}"
    );
    let staging = failures_staging[0];
    assert!(
        !workspace.volume_exists(staging),
        "failed binaries rebuild should remove its temporary staging volume '{staging}' instead of leaving partial output; podman log: {podman_log:?}"
    );
    let created_volumes: Vec<&str> = podman_log
        .lines()
        .filter_map(|line| line.strip_prefix("volume create "))
        .filter_map(|rest| rest.split_whitespace().last())
        .collect();
    for volume in &created_volumes {
        assert!(
            !workspace.volume_exists(volume),
            "failed binaries rebuild should remove every temporary warming artifact volume '{volume}'; created volumes: {created_volumes:?}; podman log: {podman_log:?}"
        );
    }
    assert!(
        created_volumes
            .iter()
            .any(|volume| volume.contains("-upper-"))
            && created_volumes
                .iter()
                .any(|volume| volume.contains("-work-")),
        "failed binaries rebuild should create temporary upper and work volumes for the short-lived FUSE composition; created volumes: {created_volumes:?}; podman log: {podman_log:?}"
    );
    assert!(
        crate::fuse::fuse_overlayfs_processes_under(&workspace.root).is_empty(),
        "failed binaries rebuild should leave no running 'fuse-overlayfs' process for its temporary warm mount; processes: {:?}",
        crate::fuse::fuse_overlayfs_processes_under(&workspace.root)
    );
    assert!(
        crate::fuse::mounted_paths_under(&workspace.root).is_empty(),
        "failed binaries rebuild should leave no FUSE mount under the test workspace; mounts: {:?}",
        crate::fuse::mounted_paths_under(&workspace.root)
    );

    let binaries_after_failure = existing_volume(
        workspace,
        LAYERS[BINARIES_LAYER_INDEX].volume,
        "failed binaries rebuild scenario; original binaries base should remain after failed replacement",
    );
    assert_eq!(
        binaries_after_failure.created_at, scenario.stale_binaries.created_at,
        "failed binaries rebuild must not remove or replace the existing binaries base volume; before CreatedAt: {}, after CreatedAt: {}",
        scenario.stale_binaries.created_at, binaries_after_failure.created_at
    );
    assert_eq!(
        binaries_after_failure.label, scenario.stale_binaries.label,
        "failed binaries rebuild must not change the existing binaries base label; before: {:?}; after: {:?}",
        scenario.stale_binaries.label, binaries_after_failure.label
    );
    assert!(
        binaries_after_failure
            .mountpoint
            .join(STALE_SENTINEL)
            .is_file(),
        "failed binaries rebuild must leave the original matching-label binaries base volume and its stale sentinel in place"
    );
    let mut base_entries: Vec<String> = fs::read_dir(&binaries_after_failure.mountpoint)
        .unwrap_or_else(|error| {
            panic!(
                "failed binaries rebuild scenario; should read base binaries mountpoint '{}': {error}",
                binaries_after_failure.mountpoint.display()
            )
        })
        .map(|entry| {
            entry
                .unwrap_or_else(|error| panic!("failed to read base binaries entry: {error}"))
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    base_entries.sort();
    assert_eq!(
        base_entries,
        vec![STALE_SENTINEL.to_owned()],
        "failed binaries rebuild must not copy partial staged contents or replace the base volume before warming succeeds; actual base entry names: {base_entries:?}"
    );
    let dependency_after_failure = existing_volume(
        workspace,
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume,
        "failed binaries rebuild scenario; dependency base should remain unchanged after failed binaries build",
    );
    let dependency_after_failure_baseline = VolumeBaseline::capture(dependency_after_failure);
    assert_eq!(
        dependency_after_failure_baseline.snapshot, scenario.dependency_baseline.snapshot,
        "failed binaries rebuild must not mutate the converged dependency source volume"
    );
}

fn assert_successful_binaries_rebuild(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    scenario: &MissingBinariesScenario,
) {
    let verifications_before_success = verification_container_runs();
    let volumes = bootstrap_and_check_layers(
        workspace,
        fixture,
        &scenario.expected,
        &scenario.states,
        "warm-only check with a matching binaries label but missing required paths should rebuild binaries from the converged dependency volume after a failed attempt preserves the base",
    )
    .into_volumes();
    let verifications_run = verification_container_runs() - verifications_before_success;
    assert_eq!(
        verifications_run, 1,
        "successful binaries replacement after failed attempt should verify the new binaries volume state once while unchanged dependency reuse skips verification; expected container verification runs: 1; actual: {verifications_run}"
    );
    assert_ne!(
        volumes[BINARIES_LAYER_INDEX].created_at, scenario.stale_binaries.created_at,
        "successful binaries rebuild should replace the stale matching-label volume with a fresh incarnation; old CreatedAt: {}, new CreatedAt: {}",
        scenario.stale_binaries.created_at, volumes[BINARIES_LAYER_INDEX].created_at
    );
    let expected_key = fixture.required_layer_key(BINARIES_LAYER_INDEX);
    assert_eq!(
        volumes[BINARIES_LAYER_INDEX].label.as_deref(),
        Some(expected_key),
        "successful binaries rebuild should carry the evaluated binaries key label; expected: {expected_key:?}; actual: {:?}",
        volumes[BINARIES_LAYER_INDEX].label
    );
    assert_clean_binaries_delta_layer(
        &volumes[BINARIES_LAYER_INDEX],
        &volumes[DEPENDENCIES_LAYER_INDEX],
        fixture,
        "successful binaries rebuild after failed attempt should publish a clean delta layer",
    );
}

fn verify_copy_mechanisms(workspace: &TestWorkspace) {
    let _phase = Phase::new("verify_copy_mechanisms");
    let source_name = unique_name("nix-moat-e2e-copy-source");
    let destination_name = unique_name("nix-moat-e2e-copy-destination");
    let fallback_name = unique_name("nix-moat-e2e-copy-fallback-destination");
    for name in [&source_name, &destination_name, &fallback_name] {
        workspace.track_temp_volume(name);
        workspace.podman_ok(
            &["volume", "create", name],
            "copy mechanism scenario temporary volume should be creatable",
        );
    }
    let source = existing_volume(workspace, &source_name, "copy mechanism scenario");
    let destination = existing_volume(workspace, &destination_name, "copy mechanism scenario");
    let fallback = existing_volume(workspace, &fallback_name, "copy mechanism scenario");
    fs::write(source.mountpoint.join("payload.txt"), b"copy payload\n")
        .unwrap_or_else(|error| panic!("failed to write copy marker payload: {error}"));
    fs::create_dir(source.mountpoint.join("nested"))
        .unwrap_or_else(|error| panic!("failed to create nested copy marker directory: {error}"));
    fs::write(
        source.mountpoint.join("nested").join("child.txt"),
        b"nested copy payload\n",
    )
    .unwrap_or_else(|error| panic!("failed to write nested copy marker payload: {error}"));

    let outcome = copy_volume(workspace, &source_name, &destination_name);
    let expected_mechanism = if outcome.probe_supported {
        CopyMechanism::Reflink
    } else {
        CopyMechanism::Normal
    };
    assert_eq!(
        outcome.mechanism, expected_mechanism,
        "copy mechanism should use reflink when the destination probe supports it and fall back to normal copy otherwise; probe supported: {}; expected mechanism: {:?}; actual: {:?}",
        outcome.probe_supported, expected_mechanism, outcome.mechanism
    );
    assert_eq!(
        fs::read(destination.mountpoint.join("payload.txt")).ok(),
        Some(b"copy payload\n".to_vec()),
        "copy mechanism scenario should copy payload contents to the destination volume"
    );
    assert_eq!(
        fs::read(destination.mountpoint.join("nested").join("child.txt")).ok(),
        Some(b"nested copy payload\n".to_vec()),
        "copy mechanism scenario should copy nested contents to the destination volume"
    );

    let fallback_outcome =
        copy_volume_with_injected_reflink_failure(workspace, &source_name, &fallback_name);
    assert_eq!(
        fallback_outcome.mechanism,
        CopyMechanism::Normal,
        "copy-time failure after successful reflink probe should retry with normal copy; actual mechanism: {:?}",
        fallback_outcome.mechanism
    );
    assert_eq!(
        fs::read(fallback.mountpoint.join("payload.txt")).ok(),
        Some(b"copy payload\n".to_vec()),
        "normal copy fallback should copy payload contents after cleaning partial reflink output"
    );
    assert!(
        !fallback
            .mountpoint
            .join(".nix-moat-e2e-injected-partial-copy")
            .exists(),
        "normal copy fallback should clean partial destination contents from the failed reflink attempt"
    );
    assert_eq!(
        fs::read(source.mountpoint.join("payload.txt")).ok(),
        Some(b"copy payload\n".to_vec()),
        "copy fallback should leave source volume payload unchanged"
    );
}

fn verify_composed_binaries_validity_db_shadowing(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) {
    let _phase = Phase::new("verify_composed_binaries_validity_db_shadowing");
    let context = "composed clean binaries delta validation";
    let binaries = existing_volume(
        workspace,
        LAYERS[BINARIES_LAYER_INDEX].volume,
        "composed clean binaries delta validation",
    );
    let dependency = existing_volume(
        workspace,
        LAYERS[DEPENDENCIES_LAYER_INDEX].volume,
        "composed clean binaries delta validation",
    );
    let run_volume = unique_name("nix-moat-e2e-shadow-run");
    workspace.track_temp_volume(&run_volume);
    let (_run_info, upper_dir, work_dir) =
        crate::fuse::create_upper_work_volume(workspace, &run_volume, context);
    let mountpoint = workspace
        .root
        .join(unique_name("nix-moat-e2e-shadow-mount"));
    let mut composition = crate::fuse::FuseComposition::mount_base_store(
        &binaries.mountpoint,
        &dependency.mountpoint,
        &upper_dir,
        &work_dir,
        &mountpoint,
        context,
    )
    .unwrap_or_else(|reason| panic!("{reason}"));

    let mut all_paths = required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX);
    all_paths.extend(required_layer_store_paths(fixture, BINARIES_LAYER_INDEX));
    for store_path in &all_paths {
        let relative = store_path.strip_prefix("/nix/").unwrap_or_else(|| {
            panic!("{context}; expected store path under /nix; actual: {store_path:?}")
        });
        let host_path = mountpoint.join(relative);
        assert!(
            host_path.exists(),
            "{context}; composed binaries-first/dependency-second FUSE mount should expose store path '{store_path}' at '{}'",
            host_path.display()
        );
    }
    let registered = validity_db_registered_paths_at_mount(&mountpoint, context);
    for store_path in &all_paths {
        assert!(
            registered.contains(*store_path),
            "{context}; binaries validity database shadowing the dependency database in the composed view should register store path '{store_path}'; registered count: {}",
            registered.len()
        );
    }
    let binaries_target = fixture.layer(BINARIES_LAYER_INDEX).target.as_str();
    assert!(
        registered.contains(binaries_target),
        "{context}; composed view should expose the binaries validity database registration for binaries target '{binaries_target}' instead of being shadowed by the dependency database"
    );

    composition
        .cleanup()
        .unwrap_or_else(|reason| panic!("{context}; {reason}"));
    fs::remove_dir(&mountpoint).unwrap_or_else(|error| {
        panic!(
            "{context}; failed to remove composed validation mountpoint '{}': {error}",
            mountpoint.display()
        )
    });
    let _ = workspace.podman(&["volume", "rm", "--force", &run_volume]);
    assert!(
        !workspace.volume_exists(&run_volume),
        "{context}; temporary composition upper/work volume '{run_volume}' should be removed after validation"
    );
    workspace.untrack_temp_volume(&run_volume);
}

fn verify_host_store_probe_fallback_paths(workspace: &TestWorkspace, fixture: &EvaluatedFixture) {
    let _phase = Phase::new("verify_host_store_probe_fallback_paths");
    let image_ref = ensure_pinned_image(workspace, fixture);
    let missing_root = workspace.root.join("missing-host-store-layout");
    match validate_host_store_layout_at(&missing_root) {
        Ok(probe_path) => panic!(
            "host-store layout validation should reject missing root '{}'; actual probe path: {probe_path:?}",
            missing_root.display()
        ),
        Err(reason) => assert!(
            reason.contains("missing directory") && reason.contains("store/.links"),
            "host-store layout validation failure should identify the missing layout directory; expected reason to contain 'missing directory' and 'store/.links'; actual: {reason:?}"
        ),
    }

    match probe_image_read_only_host_store(
        workspace,
        &image_ref,
        "/nix/store/nix-moat-e2e-missing-host-probe-path",
    ) {
        Ok(()) => panic!(
            "host-store image capability probe should fail for a missing host store path; actual: success"
        ),
        Err(reason) => assert!(
            reason.contains("could not query the host Nix store read-only")
                && reason.contains("actual status"),
            "host-store image probe failure should diagnose the failed container query; expected reason to name read-only query failure and status; actual: {reason:?}"
        ),
    }

    match validate_host_store_layout() {
        Ok(probe_path) => {
            if !host_store_substitution_was_available() {
                probe_image_read_only_host_store(workspace, &image_ref, &probe_path)
                    .unwrap_or_else(|reason| {
                        panic!(
                            "supported host-store layout and pinned image should probe successfully with local plus configured substituters; actual failure: {reason}"
                        )
                    });
            }
        }
        Err(reason) => {
            eprintln!(
                "nix-moat e2e host-store enabled-path probe check skipped because the host layout is unavailable: {reason}"
            );
        }
    }
}

struct DisableHostStoreEnv;

impl DisableHostStoreEnv {
    fn set() -> Self {
        // SAFETY: the ignored Podman checks serialize via StoreLayersLock, and
        // the warm-only check holds it while toggling the harness environment
        // for this deterministic host-store fallback scenario.
        unsafe {
            env::set_var(HOST_STORE_DISABLED_ENV, "1");
        }
        Self
    }
}

impl Drop for DisableHostStoreEnv {
    fn drop(&mut self) {
        // SAFETY: same serialization as `set`; only the harness reads this
        // environment variable.
        unsafe {
            env::remove_var(HOST_STORE_DISABLED_ENV);
        }
    }
}

fn load_fixture_context() -> EvaluatedFixture {
    let context_path = env::var_os(FIXTURE_CONTEXT_ENV).unwrap_or_else(|| {
        panic!(
            "reuse-only warm-only process requires an evaluated fixture context path in '{FIXTURE_CONTEXT_ENV}'"
        )
    });
    let context_path = PathBuf::from(context_path);
    let encoded = fs::read_to_string(&context_path).unwrap_or_else(|error| {
        panic!(
            "reuse-only warm-only process cannot read evaluated fixture context '{}': {error}",
            context_path.display()
        )
    });
    EvaluatedFixture::decode_context(&encoded)
}

fn verify_lock_serializes_second_bootstrap(
    workspace: &TestWorkspace,
    lock: &mut Option<StoreLayersLock>,
    fixture: &EvaluatedFixture,
) {
    let _phase = Phase::new("verify_lock_serializes_second_bootstrap");
    let probe_dir = workspace.root.join("lock-probe");
    fs::create_dir_all(&probe_dir).expect("lock probe directory should be creatable");
    let waiting_path = probe_dir.join("waiting");
    let acquired_path = probe_dir.join("acquired");
    let fixture_context_path = probe_dir.join("fixture-context.json");
    let child_stdout_path = probe_dir.join("child.stdout");
    let child_stderr_path = probe_dir.join("child.stderr");
    fs::write(&fixture_context_path, fixture.encode_context())
        .expect("concurrent warm-only evaluated fixture context should be writable");
    let executable = env::current_exe().expect("current test executable should be resolvable");
    let child_stdout = File::create(&child_stdout_path)
        .expect("concurrent warm-only stdout capture file should be creatable");
    let child_stderr = File::create(&child_stderr_path)
        .expect("concurrent warm-only stderr capture file should be creatable");
    let mut child = Command::new(executable)
        .args(["--ignored", "--exact", WARM_ONLY_TEST_NAME, "--nocapture"])
        .env(REUSE_ONLY_ENV, "1")
        .env(FIXTURE_CONTEXT_ENV, &fixture_context_path)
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
    let image_ref = ensure_pinned_image(workspace, fixture);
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
