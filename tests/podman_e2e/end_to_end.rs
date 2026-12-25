//! End-to-end check: fresh host devshell entry, container reuse, restart,
//! manual teardown, cache restoration, and fixture moat package forwarding.

use std::os::unix::ffi::OsStrExt;

use nix_moat::hex_encode;
use sha2::{Digest, Sha256};

use crate::fixture::{EvaluatedFixture, materialize_fixture};
use crate::harness::{
    Phase, StoreLayersLock, TestWorkspace, check_prerequisites, inspect_volume, unique_name,
};
use crate::layers::{
    LAYERS, VolumeBaseline, all_layer_store_paths, assert_volume_store_contents,
    bootstrap_layers_with_validation, layer_store_paths_up_to, prepare_private_store_copy,
    snapshot_volume_for_mutation,
};
use crate::lifecycle::{
    verify_fixture_moat_package_and_server, verify_fresh_host_entry,
    verify_manual_teardown_recreates_container, verify_running_container_reuse,
    verify_stopped_container_restart,
};

pub(crate) fn run() {
    let _root_phase = Phase::new("end_to_end");
    check_prerequisites("rootless Podman end-to-end check");
    // Hold the shared lock while bootstrapping base layers and copying the
    // binaries layer for this run so concurrent ignored runs serialize.
    let _lock = StoreLayersLock::acquire();
    let workspace = TestWorkspace::new();
    let run_volume = unique_name("nix-moat-e2e-run");
    workspace.track_temp_volume(&run_volume);
    let podman_options = vec!["--volume".to_owned(), format!("{run_volume}:/nix")];
    materialize_fixture(&workspace.project, &podman_options);
    let fixture = EvaluatedFixture::evaluate(&workspace.project);
    let _ = bootstrap_layers_with_validation(
        &workspace,
        &fixture,
        "end-to-end check should bootstrap or reuse both base volumes while preserving existing dependency contents",
    );

    let dependency_index = 0;
    let binaries_index = LAYERS.len() - 1;
    let base_dependency_before = base_volume_baseline(
        &workspace,
        dependency_index,
        "dependency base volume should exist after bootstrap",
    );
    let base_binaries_before = base_volume_baseline(
        &workspace,
        binaries_index,
        "binaries base volume should exist after bootstrap",
    );
    prepare_private_store_copy(&workspace, &fixture, &run_volume);

    let container = container_name(&workspace.project);
    workspace.track_temp_container(&container);
    assert!(
        !workspace.container_exists(&container),
        "fresh fixture project should not have a pre-existing moat container; unexpected container: '{container}'"
    );
    verify_fresh_host_entry(&workspace, &fixture, &run_volume, &container);
    let container_id = workspace.inspect_container(&container, "{{.Id}}");
    verify_fixture_moat_package_and_server(
        &workspace,
        &container,
        "fresh-fixture-moat-package",
        1,
        None,
    );

    verify_running_container_reuse(&workspace, &container, &container_id);
    verify_fixture_moat_package_and_server(
        &workspace,
        &container,
        "running-reuse-fixture-moat-package",
        2,
        None,
    );

    verify_stopped_container_restart(&workspace, &container, &container_id);
    verify_fixture_moat_package_and_server(
        &workspace,
        &container,
        "restart-fixture-moat-package",
        3,
        None,
    );

    let preserved_cache = verify_manual_teardown_recreates_container(
        &workspace,
        &fixture,
        &container,
        &container_id,
        &run_volume,
    );
    // The fresh container has fresh logs, so this is its first forwarded
    // command even though it is the fourth moat package invocation overall.
    verify_fixture_moat_package_and_server(
        &workspace,
        &container,
        "teardown-restore-fixture-moat-package",
        1,
        Some(&preserved_cache),
    );

    let dependency_paths = layer_store_paths_up_to(&fixture, dependency_index);
    assert_base_volume_unmutated(
        &workspace,
        &fixture,
        dependency_index,
        &base_dependency_before,
        &dependency_paths,
        "the end-to-end check must preserve the dependency base volume",
    );
    let binaries_paths = all_layer_store_paths(&fixture);
    assert_base_volume_unmutated(
        &workspace,
        &fixture,
        binaries_index,
        &base_binaries_before,
        &binaries_paths,
        "the end-to-end check must preserve the binaries base volume",
    );
}

fn base_volume_baseline(
    workspace: &TestWorkspace,
    layer_index: usize,
    context: &str,
) -> VolumeBaseline {
    let volume = inspect_volume(workspace, LAYERS[layer_index].volume)
        .unwrap_or_else(|| panic!("{context}; volume '{}' missing", LAYERS[layer_index].volume));
    VolumeBaseline {
        snapshot: snapshot_volume_for_mutation(&volume),
        volume,
    }
}

fn assert_base_volume_unmutated(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    layer_index: usize,
    before: &VolumeBaseline,
    paths: &[&str],
    context: &str,
) {
    let after = assert_volume_store_contents(
        workspace,
        fixture,
        LAYERS[layer_index].volume,
        paths,
        context,
    );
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
        snapshot_volume_for_mutation(&after),
        before.snapshot,
        "{context}; volume '{}' Nix store or validity database must not mutate",
        LAYERS[layer_index].volume
    );
}

fn container_name(project: &std::path::Path) -> String {
    let name = project
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed =
        sanitized.trim_start_matches(|character: char| !character.is_ascii_alphanumeric());
    let basename = if trimmed.is_empty() {
        "project"
    } else {
        trimmed
    };
    let digest = Sha256::digest(project.as_os_str().as_bytes());
    let mut id = hex_encode(&digest);
    id.truncate(12);
    format!("nix-moat-{basename}-{id}")
}
