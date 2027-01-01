//! End-to-end check: fresh host devshell entry, container reuse, restart,
//! manual teardown, cache restoration, command wrappers, and fixture moat
//! package forwarding against the shared persistent Nix store volume.

use std::thread;

use crate::fixture::{
    EvaluatedFixture, evaluate_image_ref, materialize_fixture, verify_fixture_checkout_unchanged,
};
use crate::freshness::verify_independent_freshness_axes;
use crate::harness::{
    IMAGE_PACKAGE_ATTR, Phase, TestWorkspace, build_package_image, check_prerequisites,
    container_name, ensure_shared_store_volume, load_image_package, run_quiet_podman,
    seed_shared_store_source, shared_store_podman_options,
};
use crate::lifecycle::{
    verify_command_wrapper_host_devshell,
    verify_contributed_command_wrapper_change_uses_existing_cache,
    verify_fixture_moat_package_and_server, verify_forward_env_delivery, verify_fresh_host_entry,
    verify_manual_teardown_recreates_container, verify_mixed_command_wrapper_host_devshell,
    verify_moat_devshell_name_change_requires_manual_refresh,
    verify_package_command_wrapper_host_devshell, verify_running_container_reuse,
    verify_stopped_container_restart,
};

pub(crate) fn run() {
    let _root_phase = Phase::new("end_to_end");
    check_prerequisites("rootless Podman end-to-end check");
    let workspace = TestWorkspace::new();
    ensure_shared_store_volume(&workspace);
    let podman_options = shared_store_podman_options();
    let nixpkgs_source = materialize_fixture(&workspace.project, &podman_options);
    let fixture = prepare_fixture_and_pinned_image(&workspace, &nixpkgs_source);

    let container = container_name(&workspace.project);
    workspace.track_temp_container(&container);
    assert!(
        !workspace.container_exists(&container),
        "fresh fixture project should not have a pre-existing moat container; unexpected container: '{container}'"
    );
    exercise_lifecycle_scenarios(&workspace, &fixture, &container);
    verify_command_wrapper_host_devshell(&workspace, &container);
    verify_mixed_command_wrapper_host_devshell(&workspace, &container);
    verify_package_command_wrapper_host_devshell(&workspace, &container);
    verify_contributed_command_wrapper_change_uses_existing_cache(&workspace, &container);
    verify_moat_devshell_name_change_requires_manual_refresh(&workspace, &container);
    verify_independent_freshness_axes(&workspace, &container);

    // Cleanup owns the per-run moat container through TestWorkspace tracking;
    // drop the workspace explicitly so the success path verifies removal.
    verify_cleanup_after_success(workspace, &container);
}

fn exercise_lifecycle_scenarios(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    container: &str,
) {
    let fresh_invocation =
        verify_fresh_host_entry(workspace, fixture, container, "fresh-fixture-moat-package");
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

fn verify_cleanup_after_success(workspace: TestWorkspace, container: &str) {
    let _phase = Phase::new("verify_cleanup_after_success");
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
}

fn prepare_fixture_and_pinned_image(
    workspace: &TestWorkspace,
    nixpkgs_source: &str,
) -> EvaluatedFixture {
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
        verify_fixture_checkout_unchanged(&workspace.project);
        seed_shared_store_source(workspace, &loaded_image_ref, nixpkgs_source);
        fixture
    })
}

fn join_scoped<T>(handle: thread::ScopedJoinHandle<'_, T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}
