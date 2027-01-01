//! Rootless Podman and Nix API checks for the optional base image used to
//! build the moat image.

#[path = "base_image/environment.rs"]
mod environment;
#[path = "base_image/evaluation.rs"]
mod evaluation;
#[path = "base_image/lifecycle.rs"]
mod lifecycle;

use std::path::PathBuf;
use std::sync::{Condvar, Mutex};

use crate::fixture::{materialize_fixture, nix_eval_raw, verify_fixture_checkout_unchanged};
use crate::harness::{
    BoundedTasks, Phase, TestWorkspace, build_package_image, check_prerequisites,
    ensure_shared_store_volume, load_image_package_untraced, lock_ignoring_poison,
    seed_shared_store_source, shared_store_podman_options,
};

const BASE_IMAGE_MARKER: &str = "nix-moat-e2e-base-file";
const ALTERNATE_BASE_IMAGE_MARKER: &str = "nix-moat-e2e-alternate-base-file";
const BASE_STORE_SENTINEL: &str = "/nix/store/00000000000000000000000000000000-moat-base-sentinel";
const MOAT_SSL_CERT_FILE: &str = "/etc/ssl/certs/ca-certificates.crt";
const DEFAULT_IMAGE_ENV: [&str; 3] = [
    "HOME=/root",
    "PATH=/bin",
    "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt",
];
const BASE_IMAGE_ENV: [&str; 4] = [
    "BASE_ONLY=base-env",
    "HOME=/base-home",
    "PATH=/bin:/base-path",
    "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt",
];

fn eval_raw(project: &std::path::Path, attribute: &str) -> String {
    nix_eval_raw(
        project,
        attribute,
        &format!("fixture evaluation of '{attribute}' should succeed"),
    )
}

#[derive(Clone, Copy)]
enum LoadedImage {
    Base,
    Alternate,
}

impl LoadedImage {
    fn index(self) -> usize {
        match self {
            Self::Base => 0,
            Self::Alternate => 1,
        }
    }
}

struct LoadGate {
    loaded: Mutex<[bool; 2]>,
    ready: Condvar,
}

impl LoadGate {
    fn new() -> Self {
        Self {
            loaded: Mutex::new([false; 2]),
            ready: Condvar::new(),
        }
    }

    fn mark_loaded(&self, image: LoadedImage) {
        let mut loaded = lock_ignoring_poison(&self.loaded);
        loaded[image.index()] = true;
        self.ready.notify_all();
    }

    fn wait_until(&self, is_ready: impl Fn(&[bool; 2]) -> bool) {
        let mut loaded = lock_ignoring_poison(&self.loaded);
        while !is_ready(&loaded) {
            loaded = self
                .ready
                .wait(loaded)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn wait_for(&self, image: LoadedImage) {
        self.wait_until(|loaded| loaded[image.index()]);
    }

    fn wait_for_base_and_alternate(&self) {
        self.wait_until(|loaded| loaded.iter().all(|&loaded| loaded));
    }
}

struct LoadCompletion<'a> {
    gate: &'a LoadGate,
    image: LoadedImage,
}

impl<'a> LoadCompletion<'a> {
    fn new(gate: &'a LoadGate, image: LoadedImage) -> Self {
        Self { gate, image }
    }
}

impl Drop for LoadCompletion<'_> {
    fn drop(&mut self) {
        self.gate.mark_loaded(self.image);
    }
}

pub(crate) fn run() {
    // Workflow: this single rootless Podman workflow checks the base-image
    // evaluation contract, builds and inspects resulting moat images, verifies
    // container environment and filesystem isolation, and exercises automatic
    // container recreation with cache reuse after a base image change plus
    // manual teardown of the base-backed container.
    let _root_phase = Phase::new("base_image");
    check_prerequisites("rootless Podman base image check");
    let workspace = TestWorkspace::new();
    ensure_shared_store_volume(&workspace);
    let podman_options = shared_store_podman_options();
    let nixpkgs_source = materialize_fixture(&workspace.project, &podman_options);

    let evaluation = evaluation::evaluate_base_image_values(&workspace.project);
    let packages = evaluation::build_base_image_packages(&workspace.project);

    evaluation::verify_default_image_unchanged(&evaluation);
    evaluation::verify_moat_devshell_fragments(&workspace.project);
    evaluation::verify_host_shell_hook_delegates_path(&workspace.project);
    evaluation::verify_command_wrapper_compilation(&workspace.project);
    evaluation::verify_invalid_moat_arguments_fail_evaluation(&workspace.project);
    evaluation::verify_invalid_plain_string_arguments_fail_evaluation(&workspace.project);
    evaluation::verify_plain_string_argument_validation_is_lazy(&workspace.project);
    evaluation::verify_log_level_configs(&workspace.project);
    evaluation::verify_log_level_devshell_exports(&workspace.project);
    evaluation::verify_invalid_log_level_arguments_fail_evaluation(&workspace.project);
    evaluation::verify_log_level_validation_is_lazy(&workspace.project);
    evaluation::verify_command_wrapper_configs(&workspace.project);
    evaluation::verify_invalid_command_wrappers_fail_evaluation(&workspace.project);
    evaluation::verify_invalid_image_values_fail_evaluation(&workspace.project);
    evaluation::verify_invalid_image_validation_is_lazy(&workspace.project);
    let (base_tag, alternate_tag) = verify_base_image_tags(&evaluation.base_image_tags);
    evaluation::verify_invalid_base_archives_fail_build(&workspace.project);

    let managed_store_collision = evaluation.managed_store_collision.as_str();
    assert!(
        managed_store_collision.starts_with("/nix/store/"),
        "fixture managed store collision should be a Nix store path; input: fixture output; expected: '/nix/store/' prefix; actual: {managed_store_collision:?}"
    );

    let default_image_ref = evaluation.fixture.image_ref.as_str();
    let base_image_ref = format!("nix-moat:{base_tag}");
    let alternate_image_ref = format!("nix-moat:{alternate_tag}");
    let default_image_path = packages.image.as_str();
    let base_image_path = packages.image_with_base.as_str();
    let alternate_image_path = packages.image_with_alternate_base.as_str();
    let path_base_image_path = packages.base_image.as_str();

    let workspace = &workspace;
    let base_image_ref = base_image_ref.as_str();
    let alternate_image_ref = alternate_image_ref.as_str();
    let nixpkgs_source = nixpkgs_source.as_str();
    let load_gate = LoadGate::new();
    // Load the fixture moat image and seed the shared store before any fixture
    // moat container starts, then let the remaining scenarios run in parallel.
    let loaded_base_image_ref =
        load_image_package_untraced(workspace, base_image_ref, base_image_path);
    verify_fixture_checkout_unchanged(&workspace.project);
    seed_shared_store_source(workspace, &loaded_base_image_ref, nixpkgs_source);
    load_gate.mark_loaded(LoadedImage::Base);
    let loaded_base_ref = loaded_base_image_ref.as_str();
    let load_gate = &load_gate;
    let mut tasks = BoundedTasks::<()>::new();

    // Submit main, alternate, lifecycle, and deterministic build before the
    // remaining independent scenarios. The lifecycle and deterministic build
    // tasks wait for the load gates; because the worker queue is FIFO, the
    // load tasks they depend on are already popped on every CPU count, so
    // waiting cannot starve them or deadlock.
    tasks.push(move || {
        verify_main_base_image_scenario(
            workspace,
            loaded_base_ref,
            base_tag,
            managed_store_collision,
        );
    });
    tasks.push(move || {
        verify_alternate_image_scenario(
            workspace,
            alternate_image_ref,
            alternate_image_path,
            load_gate,
        );
    });
    tasks.push(move || {
        verify_lifecycle_scenario(
            workspace,
            base_image_ref,
            base_tag,
            alternate_image_ref,
            load_gate,
        );
    });
    tasks.push(move || {
        verify_deterministic_moat_image_build_scenario(workspace, base_image_path, load_gate);
    });
    tasks.push(move || {
        environment::verify_default_image_environment(
            workspace,
            default_image_ref,
            default_image_path,
        );
    });

    for variant in environment::BASE_IMAGE_ENV_VARIANTS {
        let tag = variant.tag(&evaluation.base_image_tags);
        let image_path = variant.package(&packages);
        tasks.push(move || {
            environment::verify_base_image_env_variant(workspace, variant, tag, image_path);
        });
    }

    tasks.run();
    verify_path_base_image(&workspace.project, path_base_image_path);
}

fn verify_main_base_image_scenario(
    workspace: &TestWorkspace,
    loaded_ref: &str,
    base_tag: &str,
    managed_store_collision: &str,
) {
    environment::verify_image_config_and_tags(
        workspace,
        loaded_ref,
        base_tag,
        &BASE_IMAGE_ENV,
        "resulting base-backed moat image should inherit sanitized base Env with nix-moat's managed SSL_CERT_FILE and ignore base configuration",
    );
    environment::verify_image_filesystem_and_store(workspace, loaded_ref, managed_store_collision);
    environment::verify_container_environment(
        workspace,
        loaded_ref,
        "base",
        &[
            ("BASE_ONLY", "base-env"),
            ("HOME", "/base-home"),
            ("PATH", "/bin:/base-path"),
            ("SSL_CERT_FILE", MOAT_SSL_CERT_FILE),
        ],
    );
}

fn verify_alternate_image_scenario(
    workspace: &TestWorkspace,
    alternate_image_ref: &str,
    image_path: &str,
    load_gate: &LoadGate,
) {
    let loaded_alternate_ref = {
        let _completion = LoadCompletion::new(load_gate, LoadedImage::Alternate);
        load_image_package_untraced(workspace, alternate_image_ref, image_path)
    };
    assert!(
        loaded_alternate_ref.ends_with(alternate_image_ref),
        "alternate-base moat image should load under the nix-moat name and deterministic tag; expected reference ending with {alternate_image_ref:?}; actual reference: {loaded_alternate_ref:?}"
    );
}

fn verify_lifecycle_scenario(
    workspace: &TestWorkspace,
    base_image_ref: &str,
    base_tag: &str,
    alternate_image_ref: &str,
    load_gate: &LoadGate,
) {
    load_gate.wait_for_base_and_alternate();
    lifecycle::verify_host_base_shell(workspace, base_image_ref, base_tag);
    lifecycle::verify_base_image_manual_teardown_lifecycle(
        workspace,
        base_image_ref,
        alternate_image_ref,
    );
}

fn verify_deterministic_moat_image_build_scenario(
    workspace: &TestWorkspace,
    image_path: &str,
    load_gate: &LoadGate,
) {
    load_gate.wait_for(LoadedImage::Base);
    evaluation::verify_moat_image_build_is_deterministic(
        workspace,
        image_path,
        ".#packages.x86_64-linux.image-with-base",
    );
}

fn verify_base_image_tags(tags: &evaluation::BaseImageTags) -> (&str, &str) {
    let base_tag = tags.derivation.as_str();
    let alternate_tag = tags.alternate_derivation.as_str();
    assert!(
        !base_tag.is_empty(),
        "base image moat image tag should be non-empty; input: fixture base image; expected: non-empty tag; actual: {base_tag:?}"
    );
    assert_ne!(
        base_tag, "base-tag",
        "base image tags must be discarded when building the moat image; input: base image tag 'base-tag'; expected: resulting tag other than 'base-tag'; actual: {base_tag:?}"
    );
    assert_ne!(
        base_tag, alternate_tag,
        "changing the base image should change the resulting moat image tag; input: base versus alternate base image; expected: different tags; actual derivation tag: {base_tag:?}; alternate tag: {alternate_tag:?}"
    );
    (base_tag, alternate_tag)
}

fn verify_path_base_image(project: &std::path::Path, base_image_path: &str) {
    let path_tag = evaluation::materialize_and_evaluate_base_path(project, base_image_path);
    assert!(
        !path_tag.is_empty(),
        "path base image moat image tag should be non-empty; input: base image archive path; expected: non-empty tag; actual: {path_tag:?}"
    );
    let path_image_path =
        build_package_image(project, ".#packages.x86_64-linux.image-with-base-path");
    assert!(
        PathBuf::from(&path_image_path).is_file(),
        "path base image moat image should build to a file; input: fixture archive path; expected: existing file; actual: {path_image_path:?}"
    );
}
