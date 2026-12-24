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
    LAYERS, VolumeBaseline, assert_layer_volume_contents, bootstrap_layers_with_validation,
    prepare_private_store_copy, snapshot_volume_for_mutation,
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
        "end-to-end check should bootstrap or reuse layered base volumes and preserve earlier layers",
    );

    let binaries_index = LAYERS.len() - 1;
    let base_binaries_volume = inspect_volume(&workspace, LAYERS[binaries_index].volume)
        .expect("binaries base layer volume should exist after bootstrap");
    let base_binaries_before = VolumeBaseline {
        snapshot: snapshot_volume_for_mutation(&base_binaries_volume),
        volume: base_binaries_volume,
    };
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

    let base_binaries_after = assert_layer_volume_contents(
        &workspace,
        &fixture,
        binaries_index,
        "end-to-end check must preserve the binaries base layer volume",
    );
    assert_eq!(
        base_binaries_after.created_at, base_binaries_before.volume.created_at,
        "the end-to-end check must not recreate or replace the binaries base layer volume; before CreatedAt: {}, after CreatedAt: {}",
        base_binaries_before.volume.created_at, base_binaries_after.created_at
    );
    assert_eq!(
        snapshot_volume_for_mutation(&base_binaries_after),
        base_binaries_before.snapshot,
        "the end-to-end check must not mutate the binaries base layer volume Nix store or validity database"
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
