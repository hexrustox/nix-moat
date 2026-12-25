//! Host devshell and manual-teardown lifecycle checks for base-backed moat
//! containers.

use std::time::Duration;

use crate::harness::{
    FIXTURE_MOAT_TOOL, Phase, SERVER_READY_TIMEOUT, TestWorkspace, container_name, output_text,
};
use crate::lifecycle::{
    MoatDevshellCacheSnapshot, assert_fixture_moat_invocations_logged,
    assert_moat_devshell_cache_restored, run_host_entry, run_moat_in_host_shell,
    snapshot_moat_devshell_cache, verify_manual_teardown_recreates_container_in_shell,
    verify_running_container_reuse_in_shell, verify_stopped_container_restart_in_shell,
    wait_for_server_ready,
};

use super::{ALTERNATE_BASE_IMAGE_MARKER, BASE_IMAGE_MARKER};

struct ContainerIdentity {
    id: String,
    image_name: String,
}

impl ContainerIdentity {
    fn inspect(workspace: &TestWorkspace, container: &str) -> Self {
        Self {
            id: workspace.inspect_container(container, "{{.Id}}"),
            image_name: workspace.inspect_container(container, "{{.ImageName}}"),
        }
    }
}

pub(super) fn verify_host_base_shell(
    workspace: &TestWorkspace,
    base_image_ref: &str,
    base_tag: &str,
) {
    let _phase = Phase::new("verify_host_base_shell");
    let container = container_name(&workspace.project);
    workspace.track_temp_container(&container);
    let _ = run_host_entry(
        workspace,
        "host-base",
        "host-base-entry",
        "fixture host-base devshell entry should succeed",
    );
    assert!(
        workspace.container_exists(&container),
        "host-base devshell entry should create the moat container; input: shell 'host-base'; expected container '{container}'; actual: container missing"
    );
    let running = workspace.inspect_container(&container, "{{.State.Running}}");
    assert_eq!(
        running, "true",
        "host-base devshell entry should start the moat container; input: shell 'host-base'; expected running: \"true\"; actual running: {running:?}"
    );
    let image_name = workspace.inspect_container(&container, "{{.ImageName}}");
    assert!(
        image_name.ends_with(base_image_ref),
        "host-base container should use the base-image moat image with nix-moat name and deterministic tag; input: shell 'host-base'; expected ImageName ending with {base_image_ref:?}; actual image name: {image_name:?}"
    );
    assert!(
        !image_name.contains("base-tag")
            && !image_name.contains("nix-moat-e2e-base")
            && !image_name.contains("raw-base")
            && !image_name.contains("alternate-base"),
        "host-base container image should discard base image tags; input: shell 'host-base'; expected: no base image tag; actual image name: {image_name:?}"
    );
    let expected_ref = format!("nix-moat:{base_tag}");
    assert_eq!(
        base_image_ref, expected_ref,
        "fixture base image reference should use the nix-moat name and deterministic tag; input: base tag '{base_tag}'; expected reference: {expected_ref:?}; actual reference: {base_image_ref:?}"
    );

    let socket = workspace.project.join(".nix-moat/server.sock");
    wait_for_server_ready(workspace, &container, &socket, SERVER_READY_TIMEOUT);
    let base_file = workspace.exec_container(
        &container,
        &["cat", "/opt/moat-e2e-base/non-managed.txt"],
        "moat container from a base image should expose non-managed base files",
    );
    let actual_marker = output_text(&base_file.stdout).trim().to_owned();
    assert_eq!(
        actual_marker, BASE_IMAGE_MARKER,
        "moat container from a base image should expose non-managed base file contents; input: base image marker; expected: {BASE_IMAGE_MARKER:?}; actual: {actual_marker:?}"
    );

    let invocation = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "host-base",
        "base",
        &[FIXTURE_MOAT_TOOL],
    );
    assert_eq!(
        invocation.status,
        0,
        "moat client should forward a command to the image-owned moat server above the base image; input: shell 'host-base', command '{FIXTURE_MOAT_TOOL}'; expected status: 0; actual status: {}; stdout: {:?}; stderr: {:?}",
        invocation.status,
        output_text(&invocation.stdout),
        output_text(&invocation.stderr)
    );
    assert_fixture_moat_invocations_logged(
        workspace,
        &container,
        1,
        Duration::from_secs(30),
        "moat client should forward a command to the image-owned moat server above the base image",
    );
}

pub(super) fn verify_base_image_manual_teardown_lifecycle(
    workspace: &TestWorkspace,
    base_image_ref: &str,
    alternate_image_ref: &str,
    nix_volume: &str,
) {
    let _phase = Phase::new("verify_base_image_manual_teardown_lifecycle");
    let container = container_name(&workspace.project);
    workspace.track_temp_container(&container);
    assert!(
        workspace.container_exists(&container),
        "existing base-image moat container should exist before changing the base image; input: shell 'host-base' container; expected container '{container}'; actual: container missing"
    );
    let identity = ContainerIdentity::inspect(workspace, &container);
    assert!(
        identity.image_name.ends_with(base_image_ref),
        "existing moat container should run the base-image moat image; input: base image reference {base_image_ref:?}; expected ImageName ending with it; actual image name: {:?}",
        identity.image_name
    );
    let preserved_cache =
        snapshot_moat_devshell_cache(&workspace.project, "before base image change");

    verify_updated_image_running_reuse(workspace, &container, &identity, &preserved_cache);
    verify_updated_image_stopped_restart(workspace, &container, &identity, &preserved_cache);
    verify_manual_teardown_after_base_change(
        workspace,
        &container,
        &identity,
        nix_volume,
        &preserved_cache,
    );
    verify_recreated_container_identity(workspace, &container, &identity, alternate_image_ref);
    let socket = workspace.project.join(".nix-moat/server.sock");
    wait_for_server_ready(workspace, &container, &socket, SERVER_READY_TIMEOUT);
    assert_moat_devshell_cache_restored(
        &workspace.project,
        &preserved_cache,
        "the next host devshell entry after manual teardown must create a container from the updated moat image while preserving the valid moat devshell cache",
    );
    verify_recreated_base_content_and_forwarding(workspace, &container);
}

fn verify_updated_image_running_reuse(
    workspace: &TestWorkspace,
    container: &str,
    identity: &ContainerIdentity,
    preserved_cache: &MoatDevshellCacheSnapshot,
) {
    let _phase = Phase::new("verify_updated_image_running_reuse");
    verify_running_container_reuse_in_shell(
        workspace,
        "host-base-alternate",
        "updated-base-running",
        container,
        &identity.id,
        "entering host devshell with an updated moat image while the existing moat container is running",
    );
    let reused_image_name = workspace.inspect_container(container, "{{.ImageName}}");
    assert_eq!(
        reused_image_name, identity.image_name,
        "existing moat container must keep running the old moat image until manual teardown; input: updated host-base-alternate devshell; expected old image: {:?}; actual image: {reused_image_name:?}",
        identity.image_name
    );
    assert_moat_devshell_cache_restored(
        &workspace.project,
        preserved_cache,
        "entering host devshell with an updated moat image must preserve the existing moat devshell cache",
    );
}

fn verify_updated_image_stopped_restart(
    workspace: &TestWorkspace,
    container: &str,
    identity: &ContainerIdentity,
    preserved_cache: &MoatDevshellCacheSnapshot,
) {
    let _phase = Phase::new("verify_updated_image_stopped_restart");
    verify_stopped_container_restart_in_shell(
        workspace,
        "host-base-alternate",
        "updated-base-restart",
        container,
        &identity.id,
        "entering host devshell with an updated moat image and stopped moat container",
    );
    let restarted_image_name = workspace.inspect_container(container, "{{.ImageName}}");
    assert_eq!(
        restarted_image_name, identity.image_name,
        "restarted moat container must keep running the old moat image until manual teardown; input: updated host-base-alternate devshell with stopped container; expected old image: {:?}; actual image: {restarted_image_name:?}",
        identity.image_name
    );
    let socket = workspace.project.join(".nix-moat/server.sock");
    wait_for_server_ready(workspace, container, &socket, SERVER_READY_TIMEOUT);
    assert_moat_devshell_cache_restored(
        &workspace.project,
        preserved_cache,
        "restarting the existing moat container after entering host devshell with an updated moat image must preserve the existing moat devshell cache",
    );
}

fn verify_manual_teardown_after_base_change(
    workspace: &TestWorkspace,
    container: &str,
    identity: &ContainerIdentity,
    nix_volume: &str,
    preserved_cache: &MoatDevshellCacheSnapshot,
) {
    let _phase = Phase::new("verify_manual_teardown_after_base_change");
    let teardown_cache = verify_manual_teardown_recreates_container_in_shell(
        workspace,
        "host-base-alternate",
        "updated-base-teardown",
        container,
        &identity.id,
        "entering host devshell with an updated moat image after manual teardown",
    );
    assert_eq!(
        teardown_cache, *preserved_cache,
        "manual teardown must preserve the moat devshell cache from before the base image change; input: existing cache; expected preserved snapshot: {preserved_cache:?}; actual cache snapshot: {teardown_cache:?}"
    );
    assert!(
        workspace.volume_exists(nix_volume),
        "manual teardown must remove only the moat container and keep the persistent Nix volume; input: volume '{nix_volume}'; expected: volume exists; actual: volume missing"
    );
}

fn verify_recreated_container_identity(
    workspace: &TestWorkspace,
    container: &str,
    old_identity: &ContainerIdentity,
    alternate_image_ref: &str,
) {
    let _phase = Phase::new("verify_recreated_container_identity");
    let recreated = ContainerIdentity::inspect(workspace, container);
    assert!(
        recreated.image_name.ends_with(alternate_image_ref),
        "after manual teardown the host devshell must create a container from the updated moat image with nix-moat name and deterministic tag; input: updated host-base-alternate devshell; expected ImageName ending with {alternate_image_ref:?}; actual image name: {:?}",
        recreated.image_name
    );
    assert_ne!(
        recreated.image_name, old_identity.image_name,
        "after manual teardown the new moat container must use the updated moat image instead of the old image; expected old image: {:?}; actual new image: {:?}",
        old_identity.image_name, recreated.image_name
    );
    assert!(
        !recreated.image_name.contains("nix-moat-e2e-base")
            && !recreated.image_name.contains("base-tag")
            && !recreated.image_name.contains("alternate-base-tag")
            && !recreated.image_name.contains("raw-base"),
        "the updated moat container must discard base image tags; input: updated base image; expected: no base image tag; actual image name: {:?}",
        recreated.image_name
    );
}

fn verify_recreated_base_content_and_forwarding(workspace: &TestWorkspace, container: &str) {
    let _phase = Phase::new("verify_recreated_base_content_and_forwarding");
    let base_file = workspace.exec_container(
        container,
        &["cat", "/opt/moat-e2e-base/non-managed.txt"],
        "the new moat container from the updated moat image should expose the updated base image content",
    );
    let actual_marker = output_text(&base_file.stdout).trim().to_owned();
    assert_eq!(
        actual_marker, ALTERNATE_BASE_IMAGE_MARKER,
        "the new moat container from the updated moat image should expose the updated non-managed base file; input: alternate base image marker; expected: {ALTERNATE_BASE_IMAGE_MARKER:?}; actual: {actual_marker:?}"
    );
    let invocation = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "host-base-alternate",
        "updated-base",
        &[FIXTURE_MOAT_TOOL],
    );
    assert_eq!(
        invocation.status,
        0,
        "moat client should forward a command to the image-owned moat server in a container recreated from the updated moat image; input: shell 'host-base-alternate', command '{FIXTURE_MOAT_TOOL}'; expected status: 0; actual status: {}; stdout: {:?}; stderr: {:?}",
        invocation.status,
        output_text(&invocation.stdout),
        output_text(&invocation.stderr)
    );
    assert_fixture_moat_invocations_logged(
        workspace,
        container,
        1,
        Duration::from_secs(30),
        "moat client should forward a command to the image-owned moat server in a container recreated from the updated moat image",
    );
}
