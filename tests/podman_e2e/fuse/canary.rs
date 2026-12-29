//! Rootless Podman prerequisite canary for host-side multi-lower FUSE
//! composition, including failure-path resource cleanup.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use super::snapshot::{TreeEntry, snapshot_tree};
use super::{FuseComposition, FuseUpperWorkVolume};
use crate::harness::{
    Phase, TempContainer, TempVolume, TestWorkspace, VolumeInfo, inspect_volume_untraced,
    output_text, path_text, unique_name,
};
use crate::layers::REQUIRED_EMPTY_NIX_STATE_DIRS;

const CANARY_BINARIES_SENTINEL: &str = "binaries-sentinel";
const CANARY_DEPENDENCIES_SENTINEL: &str = "dependencies-sentinel";
const CANARY_ORDER_FILE: &str = "order";
const CANARY_NEW_FILE: &str = "new";
const CANARY_BINARIES_SENTINEL_VALUE: &str = "fuse-canary-binaries-sentinel\n";
const CANARY_DEPENDENCIES_SENTINEL_VALUE: &str = "fuse-canary-dependencies-sentinel\n";
const CANARY_ORDER_BINARIES_VALUE: &str = "binaries-first\n";
const CANARY_ORDER_DEPENDENCIES_VALUE: &str = "dependencies-first\n";
const CANARY_NEW_VALUE: &str = "fuse-canary-new\n";
const CANARY_MODIFIED_VALUE: &str = "fuse-canary-modified\n";
const CANARY_LINKS_PATH: &str = "store/.links";

struct CanaryNames {
    binaries_volume: String,
    dependencies_volume: String,
    run_volume: String,
    container: String,
}

impl CanaryNames {
    fn new() -> Self {
        Self {
            binaries_volume: unique_name("nix-moat-e2e-fuse-canary-binaries"),
            dependencies_volume: unique_name("nix-moat-e2e-fuse-canary-dependencies"),
            run_volume: unique_name("nix-moat-e2e-fuse-canary-run"),
            container: unique_name("nix-moat-e2e-fuse-canary"),
        }
    }
}

/// Proves that host-side multi-lower FUSE composition and rootless Podman
/// binding of the composed directory work before lifecycle checks run, and
/// that cleanup removes all canary resources on both success and failure paths.
pub(crate) fn verify_fuse_composition_prerequisite(
    workspace: &TestWorkspace,
    image_ref: &str,
    requirement: &str,
) {
    let _phase = Phase::new("fuse_prerequisite");
    let names = CanaryNames::new();
    let context = format!("{requirement}; FUSE prerequisite canary");
    let mut resources = FuseCanaryResources::new(workspace, requirement, &names);
    let (binaries_lower, dependencies_lower) = setup_canary_lowers(workspace, requirement, &names);
    let upper_work = FuseUpperWorkVolume::create(workspace, &names.run_volume, &context)
        .unwrap_or_else(|error| panic!("{error}"));
    let upper_dir = upper_work.upper_dir.clone();
    let work_dir = upper_work.work_dir.clone();
    resources.set_upper_work(upper_work);
    let canary_mountpoint = workspace.root.join("fuse-canary-mount");
    let composition = FuseComposition::mount_base_store(
        &binaries_lower.mountpoint,
        &dependencies_lower.mountpoint,
        &upper_dir,
        &work_dir,
        &canary_mountpoint,
        &context,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let composition_pid = composition.process_id();
    let mountpoint = composition.mountpoint().to_path_buf();
    resources.set_composition(composition);
    assert_canary_host_visibility(&mountpoint, requirement);
    let observation = run_canary_workload(
        workspace,
        image_ref,
        requirement,
        &names.container,
        &mountpoint,
        &binaries_lower,
        &dependencies_lower,
        &upper_dir,
    );

    resources
        .cleanup()
        .unwrap_or_else(|error| panic!("{requirement}; {error}"));
    assert_canary_success(requirement, &observation, &mountpoint, composition_pid);
    verify_canary_failure_cleanup(workspace, image_ref, requirement);
}

#[expect(
    clippy::too_many_lines,
    reason = "canary failure cleanup setup, injection, and cleanup assertions share one diagnostic flow"
)]
fn verify_canary_failure_cleanup(workspace: &TestWorkspace, image_ref: &str, requirement: &str) {
    let _phase = Phase::new("fuse_prerequisite_failure_cleanup");
    let names = CanaryNames::new();
    let context = format!("{requirement}; FUSE prerequisite canary failure cleanup");
    let (result, observed_pid, observed_mountpoint): (
        Result<(), String>,
        Option<u32>,
        Option<PathBuf>,
    ) = {
        let mut resources = FuseCanaryResources::new(workspace, requirement, &names);
        let (binaries_lower, dependencies_lower) =
            setup_canary_lowers(workspace, requirement, &names);
        let upper_work = FuseUpperWorkVolume::create(workspace, &names.run_volume, &context)
            .unwrap_or_else(|error| panic!("{error}"));
        let upper_dir = upper_work.upper_dir.clone();
        let work_dir = upper_work.work_dir.clone();
        resources.set_upper_work(upper_work);
        let mountpoint_path = workspace
            .root
            .join(unique_name("nix-moat-e2e-fuse-canary-failure-mount"));
        let composition = FuseComposition::mount_base_store(
            &binaries_lower.mountpoint,
            &dependencies_lower.mountpoint,
            &upper_dir,
            &work_dir,
            &mountpoint_path,
            &context,
        )
        .unwrap_or_else(|error| panic!("{error}"));
        let observed_pid = composition.process_id();
        let mountpoint = composition.mountpoint().to_path_buf();
        resources.set_composition(composition);
        let volume_mount = format!("{}:/probe", path_text(&mountpoint));
        workspace.podman_ok(
            &[
                "create",
                "--name",
                &names.container,
                "--volume",
                &volume_mount,
                image_ref,
                "true",
            ],
            &format!("{context}; canary container should be creatable"),
        );
        (
            Err("injected FUSE prerequisite canary failure".to_owned()),
            observed_pid,
            Some(mountpoint),
        )
    };
    assert_eq!(
        result,
        Err("injected FUSE prerequisite canary failure".to_owned()),
        "{context}; injected canary failure should return through resource cleanup"
    );
    assert!(
        !workspace.container_exists(&names.container),
        "{context}; canary container '{}' should be removed after an injected failure",
        names.container
    );
    for volume in [
        &names.binaries_volume,
        &names.dependencies_volume,
        &names.run_volume,
    ] {
        assert!(
            !workspace.volume_exists(volume),
            "{context}; canary volume '{volume}' should be removed after an injected failure"
        );
    }
    let mountpoint = observed_mountpoint.unwrap_or_else(|| {
        panic!("{context}; failure scenario should establish a canary mountpoint before failing")
    });
    assert!(
        !mountpoint.exists(),
        "{context}; canary mountpoint '{}' should be removed after an injected failure",
        mountpoint.display()
    );
    assert!(
        !super::is_path_mounted(&mountpoint),
        "{context}; canary mountpoint '{}' should be unmounted after an injected failure",
        mountpoint.display()
    );
    if let Some(pid) = observed_pid {
        assert!(
            !Path::new("/proc").join(pid.to_string()).exists(),
            "{context}; canary 'fuse-overlayfs' process {pid} should be gone after an injected failure"
        );
    }
    let mounts = super::mounted_paths_under(&workspace.root);
    assert!(
        mounts.is_empty(),
        "{context}; canary mounts under workspace '{}' should be gone after an injected failure; actual mounts: {mounts:?}",
        workspace.root.display()
    );
    let processes = super::fuse_overlayfs_processes_under(&workspace.root);
    assert!(
        processes.is_empty(),
        "{context}; canary 'fuse-overlayfs' processes under workspace '{}' should be gone after an injected failure; actual processes: {processes:?}",
        workspace.root.display()
    );
}

struct FuseCanaryResources<'a> {
    requirement: &'a str,
    container: TempContainer<'a>,
    lower_volumes: Vec<TempVolume<'a>>,
    run_volume: Option<FuseUpperWorkVolume<'a>>,
    composition: Option<FuseComposition>,
    armed: bool,
}

impl<'a> FuseCanaryResources<'a> {
    fn new(workspace: &'a TestWorkspace, requirement: &'a str, names: &CanaryNames) -> Self {
        let container = TempContainer::new(workspace, &names.container, "FUSE prerequisite canary");
        let lower_volumes = [&names.binaries_volume, &names.dependencies_volume]
            .into_iter()
            .map(|volume| TempVolume::new(workspace, volume, "FUSE prerequisite canary"))
            .collect();
        Self {
            requirement,
            container,
            lower_volumes,
            run_volume: None,
            composition: None,
            armed: true,
        }
    }

    fn set_upper_work(&mut self, upper_work: FuseUpperWorkVolume<'a>) {
        self.run_volume = Some(upper_work);
    }

    fn set_composition(&mut self, composition: FuseComposition) {
        self.composition = Some(composition);
    }

    fn cleanup(&mut self) -> Result<(), String> {
        if !self.armed {
            return Ok(());
        }
        let mut failures = Vec::new();
        if let Err(error) = self.container.cleanup() {
            failures.push(error);
        }
        if let Some(mut composition) = self.composition.take()
            && let Err(error) = composition.cleanup()
        {
            failures.push(error);
        }
        if let Some(mut run_volume) = self.run_volume.take()
            && let Err(error) = run_volume.cleanup()
        {
            failures.push(error);
        }
        for volume in &mut self.lower_volumes {
            if let Err(error) = volume.cleanup() {
                failures.push(error);
            }
        }
        if failures.is_empty() {
            self.armed = false;
            Ok(())
        } else {
            Err(format!(
                "{}; FUSE prerequisite canary cleanup failed: {}",
                self.requirement,
                failures.join("; ")
            ))
        }
    }
}

impl Drop for FuseCanaryResources<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Err(error) = self.cleanup()
        {
            eprintln!("nix-moat e2e FUSE prerequisite canary cleanup failed: {error}");
        }
    }
}

struct CanaryObservation {
    output: Output,
    upper_new: Option<String>,
    upper_binaries_sentinel: Option<String>,
    upper_dependencies_sentinel_exists: bool,
    binaries_lower_before: BTreeMap<PathBuf, TreeEntry>,
    binaries_lower_after: BTreeMap<PathBuf, TreeEntry>,
    dependencies_lower_before: BTreeMap<PathBuf, TreeEntry>,
    dependencies_lower_after: BTreeMap<PathBuf, TreeEntry>,
}

fn setup_canary_lowers(
    workspace: &TestWorkspace,
    requirement: &str,
    names: &CanaryNames,
) -> (VolumeInfo, VolumeInfo) {
    let binaries_lower =
        create_canary_lower_volume(workspace, &names.binaries_volume, "binaries", requirement);
    let dependencies_lower = create_canary_lower_volume(
        workspace,
        &names.dependencies_volume,
        "dependencies",
        requirement,
    );
    write_canary_lower_file(
        &binaries_lower.mountpoint.join(CANARY_BINARIES_SENTINEL),
        CANARY_BINARIES_SENTINEL_VALUE,
        requirement,
    );
    write_canary_lower_file(
        &binaries_lower.mountpoint.join(CANARY_ORDER_FILE),
        CANARY_ORDER_BINARIES_VALUE,
        requirement,
    );
    write_canary_lower_file(
        &dependencies_lower
            .mountpoint
            .join(CANARY_DEPENDENCIES_SENTINEL),
        CANARY_DEPENDENCIES_SENTINEL_VALUE,
        requirement,
    );
    write_canary_lower_file(
        &dependencies_lower.mountpoint.join(CANARY_ORDER_FILE),
        CANARY_ORDER_DEPENDENCIES_VALUE,
        requirement,
    );
    create_canary_empty_directories(&binaries_lower.mountpoint, requirement);
    (binaries_lower, dependencies_lower)
}

fn canary_empty_directories() -> impl Iterator<Item = &'static str> {
    std::iter::once(CANARY_LINKS_PATH).chain(REQUIRED_EMPTY_NIX_STATE_DIRS)
}

fn create_canary_empty_directories(root: &Path, requirement: &str) {
    for relative in canary_empty_directories() {
        let directory = root.join(relative);
        fs::create_dir_all(&directory).unwrap_or_else(|error| {
            panic!(
                "{requirement}; failed to create FUSE prerequisite canary empty directory '{}': {error}",
                directory.display()
            )
        });
    }
}

fn create_canary_lower_volume(
    workspace: &TestWorkspace,
    volume: &str,
    role: &str,
    requirement: &str,
) -> VolumeInfo {
    workspace.podman_ok(
        &["volume", "create", volume],
        &format!("{requirement}; FUSE prerequisite canary {role} lower volume should be creatable"),
    );
    inspect_volume_untraced(workspace, volume).unwrap_or_else(|| {
        panic!(
            "{requirement}; FUSE prerequisite canary {role} lower volume '{volume}' should exist after creation"
        )
    })
}

fn assert_canary_host_visibility(mountpoint: &Path, requirement: &str) {
    assert_eq!(
        fs::read_to_string(mountpoint.join(CANARY_BINARIES_SENTINEL))
            .ok()
            .as_deref(),
        Some(CANARY_BINARIES_SENTINEL_VALUE),
        "{requirement}; FUSE prerequisite canary should expose the binaries lower through the composed directory"
    );
    assert_eq!(
        fs::read_to_string(mountpoint.join(CANARY_DEPENDENCIES_SENTINEL))
            .ok()
            .as_deref(),
        Some(CANARY_DEPENDENCIES_SENTINEL_VALUE),
        "{requirement}; FUSE prerequisite canary should expose the dependencies lower through the composed directory"
    );
    assert_eq!(
        fs::read_to_string(mountpoint.join(CANARY_ORDER_FILE))
            .ok()
            .as_deref(),
        Some(CANARY_ORDER_BINARIES_VALUE),
        "{requirement}; FUSE prerequisite canary should compose lowers in the fixed order binaries first, then dependencies"
    );
    for relative in canary_empty_directories() {
        let directory = mountpoint.join(relative);
        assert!(
            directory.is_dir(),
            "{requirement}; FUSE prerequisite canary should expose required empty directory '{relative}' through the composed directory at '{}'",
            directory.display()
        );
        let mut entries = fs::read_dir(&directory).unwrap_or_else(|error| {
            panic!(
                "{requirement}; cannot read required empty directory '{}' through the composed directory: {error}",
                directory.display()
            )
        });
        assert!(
            entries.next().is_none(),
            "{requirement}; required Nix state directory '{relative}' should be empty through the composed directory"
        );
    }
}

#[expect(clippy::too_many_arguments)] // Canary setup paths are grouped for a single diagnostic context.
fn run_canary_workload(
    workspace: &TestWorkspace,
    image_ref: &str,
    requirement: &str,
    container: &str,
    mountpoint: &Path,
    binaries_lower: &VolumeInfo,
    dependencies_lower: &VolumeInfo,
    upper_dir: &Path,
) -> CanaryObservation {
    let binaries_lower_before = snapshot_tree(&binaries_lower.mountpoint)
        .unwrap_or_else(|error| panic!("{requirement}; {error}"));
    let dependencies_lower_before = snapshot_tree(&dependencies_lower.mountpoint)
        .unwrap_or_else(|error| panic!("{requirement}; {error}"));

    let mount_text = path_text(mountpoint);
    let mut directories_checks = String::new();
    for relative in canary_empty_directories() {
        let _ = writeln!(
            directories_checks,
            "test -d /probe/{relative}\ntest -z \"$(ls -A /probe/{relative})\""
        );
    }
    let script = format!(
        "set -eu\n\
         test \"$(cat /probe/{CANARY_BINARIES_SENTINEL})\" = \"{}\"\n\
         test \"$(cat /probe/{CANARY_DEPENDENCIES_SENTINEL})\" = \"{}\"\n\
         test \"$(cat /probe/{CANARY_ORDER_FILE})\" = \"{}\"\n\
         {directories_checks}\
         printf '{}' > /probe/{CANARY_NEW_FILE}\n\
         printf '{}' > /probe/{CANARY_BINARIES_SENTINEL}\n",
        CANARY_BINARIES_SENTINEL_VALUE.trim_end(),
        CANARY_DEPENDENCIES_SENTINEL_VALUE.trim_end(),
        CANARY_ORDER_BINARIES_VALUE.trim_end(),
        CANARY_NEW_VALUE,
        CANARY_MODIFIED_VALUE,
    );
    let output = workspace.podman(&[
        "run",
        "--name",
        container,
        "--volume",
        &format!("{mount_text}:/probe"),
        image_ref,
        "sh",
        "-c",
        &script,
    ]);
    let upper_new = fs::read_to_string(upper_dir.join(CANARY_NEW_FILE)).ok();
    let upper_binaries_sentinel = fs::read_to_string(upper_dir.join(CANARY_BINARIES_SENTINEL)).ok();
    let upper_dependencies_sentinel_exists = upper_dir.join(CANARY_DEPENDENCIES_SENTINEL).exists();
    let binaries_lower_after = snapshot_tree(&binaries_lower.mountpoint)
        .unwrap_or_else(|error| panic!("{requirement}; {error}"));
    let dependencies_lower_after = snapshot_tree(&dependencies_lower.mountpoint)
        .unwrap_or_else(|error| panic!("{requirement}; {error}"));
    CanaryObservation {
        output,
        upper_new,
        upper_binaries_sentinel,
        upper_dependencies_sentinel_exists,
        binaries_lower_before,
        binaries_lower_after,
        dependencies_lower_before,
        dependencies_lower_after,
    }
}

fn assert_canary_success(
    requirement: &str,
    observation: &CanaryObservation,
    mountpoint: &Path,
    composition_pid: Option<u32>,
) {
    assert!(
        observation.output.status.success(),
        "{requirement} requires host-side FUSE composition with 'fuse-overlayfs' and a usable '/dev/fuse' plus rootless Podman bind mounting of the composed directory; FUSE prerequisite canary failed; unsupported host-side FUSE composition is an explicit prerequisite failure with no copy fallback; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        observation.output.status,
        output_text(&observation.output.stdout),
        output_text(&observation.output.stderr)
    );
    assert_eq!(
        observation.upper_new.as_deref(),
        Some(CANARY_NEW_VALUE),
        "{requirement}; FUSE prerequisite canary should write new files only into the per-run upper directory; actual upper content: {:?}",
        observation.upper_new
    );
    assert_eq!(
        observation.upper_binaries_sentinel.as_deref(),
        Some(CANARY_MODIFIED_VALUE),
        "{requirement}; FUSE prerequisite canary should copy up modified lower files into the per-run upper directory; actual upper content: {:?}",
        observation.upper_binaries_sentinel
    );
    assert!(
        !observation.upper_dependencies_sentinel_exists,
        "{requirement}; FUSE prerequisite canary should not copy up unchanged dependencies lower files into the per-run upper directory"
    );
    assert_eq!(
        observation.binaries_lower_after, observation.binaries_lower_before,
        "{requirement}; FUSE prerequisite canary must leave the binaries lower volume unchanged"
    );
    assert_eq!(
        observation.dependencies_lower_after, observation.dependencies_lower_before,
        "{requirement}; FUSE prerequisite canary must leave the dependencies lower volume unchanged"
    );
    assert!(
        !super::is_path_mounted(mountpoint),
        "{requirement}; FUSE prerequisite canary mountpoint '{}' should be unmounted after cleanup",
        mountpoint.display()
    );
    assert!(
        !mountpoint.exists(),
        "{requirement}; FUSE prerequisite canary mountpoint '{}' should be removed after cleanup",
        mountpoint.display()
    );
    if let Some(pid) = composition_pid {
        assert!(
            !Path::new("/proc").join(pid.to_string()).exists(),
            "{requirement}; FUSE prerequisite canary 'fuse-overlayfs' process {pid} should be gone after cleanup"
        );
    }
}

fn write_canary_lower_file(path: &Path, contents: &str, requirement: &str) {
    fs::write(path, contents).unwrap_or_else(|error| {
        panic!(
            "{requirement}; failed to write FUSE prerequisite canary lower file '{}': {error}",
            path.display()
        )
    });
}
