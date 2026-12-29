//! Host-side FUSE composition of read-only Nix store lower layers over a
//! disposable writable upper, its RAII cleanup guard, and the rootless Podman
//! prerequisite canary.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::harness::{
    Phase, TestWorkspace, VolumeInfo, find_executable_on_path, force_remove_temp_container,
    force_remove_temp_volume, inspect_volume_untraced, output_text, path_text, unique_name,
};

const MOUNT_START_TIMEOUT: Duration = Duration::from_secs(15);
const LOWER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const MOUNT_POLL_INTERVAL: Duration = Duration::from_millis(20);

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

/// A running `fuse-overlayfs` mount with its child process.
///
/// Dropping the guard unmounts the composed filesystem and reaps the
/// `fuse-overlayfs` process. Call [`Self::cleanup`] for an explicit error on
/// any cleanup failure.
pub(crate) struct FuseComposition {
    child: Option<Child>,
    mountpoint: PathBuf,
    context: String,
}

impl FuseComposition {
    /// Mounts the ordered read-only lowers over a disposable writable upper
    /// and sibling work directory.
    pub(crate) fn mount(
        lowers: &[&Path],
        upper_dir: &Path,
        work_dir: &Path,
        mountpoint: &Path,
        context: &str,
    ) -> Result<Self, String> {
        let lowered = validate_lowers(lowers, context)?;
        let upper = canonical_directory(upper_dir, "upper", context)?;
        let work = canonical_directory(work_dir, "work", context)?;
        ensure_same_filesystem(&upper, &work, context)?;
        let mountpoint = prepare_mountpoint(mountpoint, context)?;
        let fuse_overlayfs = check_fuse_host_support(context)?;
        let options = overlay_mount_options(&lowered, &upper, &work, context)?;
        let child = Command::new(&fuse_overlayfs)
            .arg("-f")
            .arg("-o")
            .arg(&options)
            .arg(&mountpoint)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                format!(
                    "{context}; cannot start 'fuse-overlayfs' for mountpoint '{}': {error}",
                    mountpoint.display()
                )
            })?;
        let mut composition = Self {
            child: Some(child),
            mountpoint,
            context: context.to_owned(),
        };
        if let Err(error) = composition.wait_for_mount() {
            let cleanup = composition.cleanup();
            return Err(match cleanup {
                Ok(()) => error,
                Err(cleanup_error) => format!("{error}; cleanup failed: {cleanup_error}"),
            });
        }
        Ok(composition)
    }

    /// Mounts the base store with the fixed lower order: binaries first so the
    /// binaries validity database shadows the dependency database, then the
    /// dependency volume, both read-only.
    pub(crate) fn mount_base_store(
        binaries_lower: &Path,
        dependencies_lower: &Path,
        upper_dir: &Path,
        work_dir: &Path,
        mountpoint: &Path,
        context: &str,
    ) -> Result<Self, String> {
        Self::mount(
            &[binaries_lower, dependencies_lower],
            upper_dir,
            work_dir,
            mountpoint,
            context,
        )
    }

    pub(crate) fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    pub(crate) fn process_id(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub(crate) fn is_mounted(&self) -> bool {
        is_path_mounted(&self.mountpoint)
    }

    /// Unmounts the composed filesystem and waits for or terminates the
    /// `fuse-overlayfs` process.
    pub(crate) fn cleanup(&mut self) -> Result<(), String> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let context = self.context.clone();
        let mut failures = Vec::new();

        if is_path_mounted(&self.mountpoint)
            && let Err(error) = unmount_fuse_mount(&self.mountpoint)
        {
            failures.push(error);
        }

        match wait_for_child_exit(&mut child, LOWER_CLEANUP_TIMEOUT) {
            Ok(Some(_status)) => {}
            Ok(None) => {
                if let Err(error) = child.kill()
                    && error.kind() != ErrorKind::InvalidInput
                {
                    failures.push(format!(
                        "{context}; cannot terminate 'fuse-overlayfs' process {}: {error}",
                        child.id()
                    ));
                }
                if let Err(error) = child.wait() {
                    failures.push(format!(
                        "{context}; cannot reap 'fuse-overlayfs' process {}: {error}",
                        child.id()
                    ));
                }
            }
            Err(error) => {
                failures.push(error);
                let _ = child.kill();
                let _ = child.wait();
            }
        }

        if is_path_mounted(&self.mountpoint)
            && let Err(error) = unmount_fuse_mount(&self.mountpoint)
        {
            failures.push(error);
        }
        if is_path_mounted(&self.mountpoint) {
            failures.push(format!(
                "{context}; FUSE mountpoint '{}' remains mounted after cleanup",
                self.mountpoint.display()
            ));
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    fn wait_for_mount(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + MOUNT_START_TIMEOUT;
        loop {
            if is_path_mounted(&self.mountpoint) {
                return Ok(());
            }
            let child = self.child.as_mut().ok_or_else(|| {
                format!(
                    "{}; 'fuse-overlayfs' process is unavailable while waiting for mountpoint '{}'",
                    self.context,
                    self.mountpoint.display()
                )
            })?;
            match child.try_wait() {
                Ok(Some(status)) => {
                    let stderr = child.stderr.take().map_or_else(String::new, |mut stderr| {
                        let mut text = String::new();
                        let _ = stderr.read_to_string(&mut text);
                        text
                    });
                    let stderr_detail = if stderr.trim().is_empty() {
                        String::new()
                    } else {
                        format!("; stderr: {}", stderr.trim())
                    };
                    return Err(format!(
                        "{}; 'fuse-overlayfs' exited with status {:?} before mounting '{}'{}",
                        self.context,
                        status,
                        self.mountpoint.display(),
                        stderr_detail
                    ));
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(format!(
                        "{}; cannot poll 'fuse-overlayfs' process {}: {error}",
                        self.context,
                        child.id()
                    ));
                }
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{}; timed out after {}s waiting for 'fuse-overlayfs' to mount '{}'",
                    self.context,
                    MOUNT_START_TIMEOUT.as_secs(),
                    self.mountpoint.display()
                ));
            }
            thread::sleep(MOUNT_POLL_INTERVAL);
        }
    }
}

impl Drop for FuseComposition {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("nix-moat e2e FUSE composition cleanup failed: {error}");
        }
    }
}

/// A persistent per-run FUSE composition with its disposable upper/work
/// volume, mountpoint, and RAII cleanup guard.
///
/// Dropping the guard removes tracked containers that bind the composition,
/// unmounts the composed filesystem, reaps `fuse-overlayfs`, and removes its
/// upper/work volume and mountpoint before the workspace removes tracked
/// volumes.
pub(crate) struct PersistentFuseComposition<'a> {
    workspace: &'a TestWorkspace,
    composition: Option<FuseComposition>,
    mountpoint: PathBuf,
    run_volume: String,
    process_id: Option<u32>,
    context: String,
    armed: bool,
}

impl<'a> PersistentFuseComposition<'a> {
    /// Establishes one base-store FUSE composition for the whole run with the
    /// fixed binaries-first lower order and a disposable per-run upper/work
    /// volume.
    pub(crate) fn mount_base_store(
        workspace: &'a TestWorkspace,
        binaries_lower: &Path,
        dependencies_lower: &Path,
        run_volume: &str,
        mountpoint: &Path,
        context: &str,
    ) -> Result<Self, String> {
        if workspace.volume_exists(run_volume) {
            return Err(format!(
                "{context}; disposable per-run FUSE upper/work volume '{run_volume}' should not already exist"
            ));
        }
        workspace.track_temp_volume(run_volume);
        let (_volume, upper_dir, work_dir) =
            create_upper_work_volume(workspace, run_volume, context);
        let composition = match FuseComposition::mount_base_store(
            binaries_lower,
            dependencies_lower,
            &upper_dir,
            &work_dir,
            mountpoint,
            context,
        ) {
            Ok(composition) => composition,
            Err(error) => {
                let cleanup = cleanup_persistent_mount_resources(workspace, run_volume, mountpoint);
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(cleanup_error) => format!("{error}; {cleanup_error}"),
                });
            }
        };
        let mountpoint = composition.mountpoint().to_path_buf();
        let process_id = composition.process_id();
        Ok(Self {
            workspace,
            composition: Some(composition),
            mountpoint,
            run_volume: run_volume.to_owned(),
            process_id,
            context: context.to_owned(),
            armed: true,
        })
    }

    pub(crate) fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    pub(crate) fn run_volume(&self) -> &str {
        &self.run_volume
    }

    pub(crate) fn process_id(&self) -> Option<u32> {
        self.process_id
    }

    /// Asserts the same FUSE mount and `fuse-overlayfs` process remain alive.
    pub(crate) fn assert_persistent(&self, context: &str) {
        let composition = self.composition.as_ref().unwrap_or_else(|| {
            panic!(
                "{context}; persistent FUSE composition for '{}' is no longer active",
                self.mountpoint.display()
            )
        });
        assert!(
            composition.is_mounted(),
            "{context}; persistent FUSE mount '{}' should remain mounted",
            self.mountpoint.display()
        );
        let pid = self.process_id.unwrap_or_else(|| {
            panic!(
                "{context}; persistent FUSE composition for '{}' should have a fuse-overlayfs process ID",
                self.mountpoint.display()
            )
        });
        assert!(
            process_is_fuse_overlayfs_for(pid, &self.mountpoint),
            "{context}; persistent 'fuse-overlayfs' process {pid} for mountpoint '{}' should still be running",
            self.mountpoint.display()
        );
    }

    /// Removes tracked containers that bind the mount, unmounts the composition
    /// and reaps its process, then removes its upper/work volume and mountpoint.
    pub(crate) fn cleanup(&mut self) -> Result<(), String> {
        if !self.armed {
            return Ok(());
        }
        let mut failures = Vec::new();
        self.workspace.cleanup_tracked_containers();
        if let Some(mut composition) = self.composition.take()
            && let Err(error) = composition.cleanup()
        {
            failures.push(error);
        }
        if let Err(error) =
            cleanup_persistent_mount_resources(self.workspace, &self.run_volume, &self.mountpoint)
        {
            failures.push(error);
        }
        if failures.is_empty() {
            self.armed = false;
            Ok(())
        } else {
            Err(format!(
                "{}; per-run FUSE cleanup failed: {}",
                self.context,
                failures.join("; ")
            ))
        }
    }
}

impl Drop for PersistentFuseComposition<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Err(error) = self.cleanup()
        {
            eprintln!("nix-moat e2e persistent FUSE composition cleanup failed: {error}");
        }
    }
}

fn cleanup_persistent_mount_resources(
    workspace: &TestWorkspace,
    run_volume: &str,
    mountpoint: &Path,
) -> Result<(), String> {
    let mut failures = Vec::new();
    if workspace.volume_exists(run_volume) {
        let output = workspace.podman(&["volume", "rm", "--force", run_volume]);
        if workspace.volume_exists(run_volume) {
            failures.push(format!(
                "per-run FUSE upper/work volume '{run_volume}' remains after cleanup; podman rm status: {:?}, stderr: {:?}",
                output.status,
                output_text(&output.stderr)
            ));
        }
    }
    if !workspace.volume_exists(run_volume) {
        workspace.untrack_temp_volume(run_volume);
    }
    match fs::remove_dir(mountpoint) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => failures.push(format!(
            "cannot remove per-run FUSE mountpoint '{}' after cleanup: {error}",
            mountpoint.display()
        )),
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

fn process_is_fuse_overlayfs_for(pid: u32, mountpoint: &Path) -> bool {
    let Ok(cmdline) = fs::read(Path::new("/proc").join(pid.to_string()).join("cmdline")) else {
        return false;
    };
    let arguments: Vec<String> = cmdline
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(|argument| String::from_utf8_lossy(argument).into_owned())
        .collect();
    let is_fuse_overlayfs = arguments
        .first()
        .is_some_and(|program| program.contains("fuse-overlayfs"));
    let mountpoint_text = mountpoint.to_string_lossy();
    is_fuse_overlayfs
        && arguments
            .iter()
            .any(|argument| argument.contains(mountpoint_text.as_ref()))
}

/// Creates a Podman volume holding sibling upper and work directories on the
/// same filesystem for a disposable FUSE composition.
pub(crate) fn create_upper_work_volume(
    workspace: &TestWorkspace,
    volume: &str,
    context: &str,
) -> (VolumeInfo, PathBuf, PathBuf) {
    workspace.podman_ok(
        &["volume", "create", volume],
        &format!("{context}; upper/work volume '{volume}' should be creatable"),
    );
    let info = inspect_volume_untraced(workspace, volume).unwrap_or_else(|| {
        panic!("{context}; upper/work volume '{volume}' should exist after creation")
    });
    let upper_dir = info.mountpoint.join("upper");
    let work_dir = info.mountpoint.join("work");
    for (label, directory) in [("upper", &upper_dir), ("work", &work_dir)] {
        fs::create_dir(directory).unwrap_or_else(|error| {
            panic!(
                "{context}; failed to create FUSE {label} directory '{}' for volume '{volume}': {error}",
                directory.display()
            )
        });
    }
    (info, upper_dir, work_dir)
}

/// Proves that host-side multi-lower FUSE composition and rootless Podman
/// binding of the composed directory work before lifecycle checks run.
pub(crate) fn verify_fuse_composition_prerequisite(
    workspace: &TestWorkspace,
    image_ref: &str,
    requirement: &str,
) {
    let _phase = Phase::new("fuse_prerequisite");
    let binaries_volume = unique_name("nix-moat-e2e-fuse-canary-binaries");
    let dependencies_volume = unique_name("nix-moat-e2e-fuse-canary-dependencies");
    let run_volume = unique_name("nix-moat-e2e-fuse-canary-run");
    let container = unique_name("nix-moat-e2e-fuse-canary");
    let mut resources = FuseCanaryResources::new(
        workspace,
        requirement,
        &container,
        [&binaries_volume, &dependencies_volume, &run_volume],
    );
    let (binaries_lower, dependencies_lower) = setup_canary_lowers(
        workspace,
        requirement,
        &binaries_volume,
        &dependencies_volume,
    );
    let (_run_info, upper_dir, work_dir) = create_upper_work_volume(
        workspace,
        &run_volume,
        &format!("{requirement}; FUSE prerequisite canary"),
    );
    let composition = FuseComposition::mount_base_store(
        &binaries_lower.mountpoint,
        &dependencies_lower.mountpoint,
        &upper_dir,
        &work_dir,
        &workspace.root.join("fuse-canary-mount"),
        &format!("{requirement}; FUSE prerequisite canary"),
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
        &container,
        &mountpoint,
        &binaries_lower,
        &dependencies_lower,
        &upper_dir,
    );

    resources
        .cleanup()
        .unwrap_or_else(|error| panic!("{requirement}; {error}"));
    fs::remove_dir(&mountpoint).unwrap_or_else(|error| {
        panic!(
            "{requirement}; failed to remove FUSE prerequisite canary mountpoint '{}': {error}",
            mountpoint.display()
        )
    });
    assert_canary_success(requirement, &observation, &mountpoint, composition_pid);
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
    binaries_volume: &str,
    dependencies_volume: &str,
) -> (VolumeInfo, VolumeInfo) {
    let binaries_lower =
        create_canary_lower_volume(workspace, binaries_volume, "binaries", requirement);
    let dependencies_lower =
        create_canary_lower_volume(workspace, dependencies_volume, "dependencies", requirement);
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
    (binaries_lower, dependencies_lower)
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
    let script = format!(
        "set -eu\n\
         test \"$(cat /probe/{CANARY_BINARIES_SENTINEL})\" = \"{}\"\n\
         test \"$(cat /probe/{CANARY_DEPENDENCIES_SENTINEL})\" = \"{}\"\n\
         test \"$(cat /probe/{CANARY_ORDER_FILE})\" = \"{}\"\n\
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
        !is_path_mounted(mountpoint),
        "{requirement}; FUSE prerequisite canary mountpoint '{}' should be unmounted after cleanup",
        mountpoint.display()
    );
    if let Some(pid) = composition_pid {
        assert!(
            !Path::new("/proc").join(pid.to_string()).exists(),
            "{requirement}; FUSE prerequisite canary 'fuse-overlayfs' process {pid} should be gone after cleanup"
        );
    }
}

struct FuseCanaryResources<'a> {
    workspace: &'a TestWorkspace,
    requirement: &'a str,
    container: String,
    volumes: Vec<String>,
    composition: Option<FuseComposition>,
    armed: bool,
}

impl<'a> FuseCanaryResources<'a> {
    fn new<const N: usize>(
        workspace: &'a TestWorkspace,
        requirement: &'a str,
        container: &str,
        volumes: [&str; N],
    ) -> Self {
        workspace.track_temp_container(container);
        for volume in volumes {
            workspace.track_temp_volume(volume);
        }
        Self {
            workspace,
            requirement,
            container: container.to_owned(),
            volumes: volumes.into_iter().map(str::to_owned).collect(),
            composition: None,
            armed: true,
        }
    }

    fn set_composition(&mut self, composition: FuseComposition) {
        self.composition = Some(composition);
    }

    fn cleanup(&mut self) -> Result<(), String> {
        if !self.armed {
            return Ok(());
        }
        let requirement = self.requirement;
        let mut failures = Vec::new();
        let remove_container = force_remove_temp_container(self.workspace, &self.container);
        if self.workspace.container_exists(&self.container) {
            failures.push(format!(
                "FUSE prerequisite canary container '{}' should be removed after the prerequisite check; podman rm status: {:?}, stderr: {:?}",
                self.container,
                remove_container.status,
                output_text(&remove_container.stderr)
            ));
        }
        if let Some(mut composition) = self.composition.take()
            && let Err(error) = composition.cleanup()
        {
            failures.push(error);
        }
        for volume in &self.volumes {
            let remove = force_remove_temp_volume(self.workspace, volume);
            if self.workspace.volume_exists(volume) {
                failures.push(format!(
                    "FUSE prerequisite canary volume '{volume}' should be removed after the prerequisite check; podman rm status: {:?}, stderr: {:?}",
                    remove.status,
                    output_text(&remove.stderr)
                ));
            }
        }
        if failures.is_empty() {
            self.armed = false;
            Ok(())
        } else {
            Err(format!(
                "{requirement}; FUSE prerequisite canary cleanup failed: {}",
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

#[derive(Debug, PartialEq, Eq)]
enum TreeEntry {
    Directory,
    File(Vec<u8>),
}

fn snapshot_tree(root: &Path) -> Result<BTreeMap<PathBuf, TreeEntry>, String> {
    let mut entries = BTreeMap::new();
    snapshot_tree_into(root, Path::new(""), &mut entries)?;
    Ok(entries)
}

fn snapshot_tree_into(
    root: &Path,
    relative: &Path,
    entries: &mut BTreeMap<PathBuf, TreeEntry>,
) -> Result<(), String> {
    let directory = root.join(relative);
    let children = fs::read_dir(&directory).map_err(|error| {
        format!(
            "cannot read FUSE prerequisite canary directory '{}': {error}",
            directory.display()
        )
    })?;
    for child in children {
        let child = child.map_err(|error| {
            format!(
                "cannot read entry in FUSE prerequisite canary directory '{}': {error}",
                directory.display()
            )
        })?;
        let child_relative = relative.join(child.file_name());
        let metadata = fs::symlink_metadata(child.path()).map_err(|error| {
            format!(
                "cannot inspect FUSE prerequisite canary entry '{}': {error}",
                child.path().display()
            )
        })?;
        if metadata.is_dir() {
            entries.insert(child_relative.clone(), TreeEntry::Directory);
            snapshot_tree_into(root, &child_relative, entries)?;
        } else if metadata.is_file() {
            let bytes = fs::read(child.path()).map_err(|error| {
                format!(
                    "cannot read FUSE prerequisite canary file '{}': {error}",
                    child.path().display()
                )
            })?;
            entries.insert(child_relative, TreeEntry::File(bytes));
        } else {
            return Err(format!(
                "unsupported entry type in FUSE prerequisite canary directory '{}'",
                child.path().display()
            ));
        }
    }
    Ok(())
}

fn write_canary_lower_file(path: &Path, contents: &str, requirement: &str) {
    fs::write(path, contents).unwrap_or_else(|error| {
        panic!(
            "{requirement}; failed to write FUSE prerequisite canary lower file '{}': {error}",
            path.display()
        )
    });
}

fn validate_lowers(lowers: &[&Path], context: &str) -> Result<Vec<PathBuf>, String> {
    if lowers.is_empty() {
        return Err(format!(
            "{context}; FUSE composition requires at least one read-only lower directory"
        ));
    }
    lowers
        .iter()
        .map(|lower| canonical_directory(lower, "lower", context))
        .collect()
}

fn ensure_same_filesystem(upper: &Path, work: &Path, context: &str) -> Result<(), String> {
    let upper_metadata = fs::metadata(upper).map_err(|error| {
        format!(
            "{context}; cannot inspect FUSE upper directory '{}': {error}",
            upper.display()
        )
    })?;
    let work_metadata = fs::metadata(work).map_err(|error| {
        format!(
            "{context}; cannot inspect FUSE work directory '{}': {error}",
            work.display()
        )
    })?;
    if upper_metadata.dev() != work_metadata.dev() {
        return Err(format!(
            "{context}; FUSE upper directory '{}' and work directory '{}' must be on the same filesystem",
            upper.display(),
            work.display()
        ));
    }
    Ok(())
}

fn prepare_mountpoint(mountpoint: &Path, context: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(mountpoint).map_err(|error| {
        format!(
            "{context}; cannot create FUSE mountpoint '{}': {error}",
            mountpoint.display()
        )
    })?;
    let mountpoint = fs::canonicalize(mountpoint).map_err(|error| {
        format!(
            "{context}; cannot canonicalize FUSE mountpoint '{}': {error}",
            mountpoint.display()
        )
    })?;
    if is_path_mounted(&mountpoint) {
        return Err(format!(
            "{context}; FUSE mountpoint '{}' is already mounted",
            mountpoint.display()
        ));
    }
    let mut entries = fs::read_dir(&mountpoint).map_err(|error| {
        format!(
            "{context}; cannot read FUSE mountpoint '{}': {error}",
            mountpoint.display()
        )
    })?;
    if entries.next().is_some() {
        return Err(format!(
            "{context}; FUSE mountpoint '{}' should be empty before mounting",
            mountpoint.display()
        ));
    }
    Ok(mountpoint)
}

fn check_fuse_host_support(context: &str) -> Result<PathBuf, String> {
    let fuse_overlayfs = find_executable_on_path("fuse-overlayfs").ok_or_else(|| {
        format!(
            "{context}; cannot find 'fuse-overlayfs' on PATH; install fuse-overlayfs as a host prerequisite; there is no automatic copy fallback"
        )
    })?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .map_err(|error| {
            format!(
                "{context}; cannot open '/dev/fuse' read-write: {error}; host-side FUSE composition requires a usable '/dev/fuse' device with no automatic copy fallback"
            )
        })?;
    Ok(fuse_overlayfs)
}

fn overlay_mount_options(
    lowers: &[PathBuf],
    upper: &Path,
    work: &Path,
    context: &str,
) -> Result<String, String> {
    let lower_text = lowers
        .iter()
        .map(|path| fuse_path_text(path, context))
        .collect::<Result<Vec<_>, _>>()?
        .join(":");
    Ok(format!(
        "lowerdir={lower_text},upperdir={},workdir={}",
        fuse_path_text(upper, context)?,
        fuse_path_text(work, context)?,
    ))
}

fn canonical_directory(path: &Path, role: &str, context: &str) -> Result<PathBuf, String> {
    let metadata = fs::metadata(path).map_err(|error| {
        format!(
            "{context}; cannot inspect FUSE {role} directory '{}': {error}",
            path.display()
        )
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "{context}; FUSE {role} path '{}' is not a directory",
            path.display()
        ));
    }
    fs::canonicalize(path).map_err(|error| {
        format!(
            "{context}; cannot canonicalize FUSE {role} directory '{}': {error}",
            path.display()
        )
    })
}

fn fuse_path_text<'a>(path: &'a Path, context: &str) -> Result<&'a str, String> {
    path.to_str().ok_or_else(|| {
        format!(
            "{context}; FUSE path '{}' is not valid UTF-8",
            path.display()
        )
    })
}

fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> Result<Option<ExitStatus>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {}
            Err(error) => {
                return Err(format!(
                    "cannot poll 'fuse-overlayfs' process {}: {error}",
                    child.id()
                ));
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(MOUNT_POLL_INTERVAL);
    }
}

fn unmount_fuse_mount(mountpoint: &Path) -> Result<(), String> {
    if !is_path_mounted(mountpoint) {
        return Ok(());
    }
    let mountpoint_text = mountpoint.to_str().ok_or_else(|| {
        format!(
            "cannot unmount FUSE mountpoint '{}': path is not valid UTF-8",
            mountpoint.display()
        )
    })?;
    let mut attempts = Vec::new();
    if let Some(fusermount) =
        find_executable_on_path("fusermount3").or_else(|| find_executable_on_path("fusermount"))
    {
        for args in [
            vec!["-u", mountpoint_text],
            vec!["-u", "-z", mountpoint_text],
        ] {
            if try_unmount_command(&fusermount, &args, mountpoint, &mut attempts) {
                return Ok(());
            }
        }
    }
    if let Some(umount) = find_executable_on_path("umount") {
        for args in [vec!["-l", mountpoint_text], vec![mountpoint_text]] {
            if try_unmount_command(&umount, &args, mountpoint, &mut attempts) {
                return Ok(());
            }
        }
    }
    if is_path_mounted(mountpoint) {
        Err(format!(
            "cannot unmount FUSE mountpoint '{}'; attempts: {}",
            mountpoint.display(),
            attempts.join("; ")
        ))
    } else {
        Ok(())
    }
}

fn try_unmount_command(
    program: &Path,
    args: &[&str],
    mountpoint: &Path,
    attempts: &mut Vec<String>,
) -> bool {
    match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => {
            if !is_path_mounted(mountpoint) {
                return true;
            }
            attempts.push(format!(
                "'{}' {} exited with status {:?}, stderr: {:?}",
                program.display(),
                args.join(" "),
                output.status,
                output_text(&output.stderr)
            ));
        }
        Err(error) => {
            attempts.push(format!(
                "failed to run '{}' {}: {error}",
                program.display(),
                args.join(" ")
            ));
        }
    }
    false
}

fn is_path_mounted(path: &Path) -> bool {
    let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    mountinfo.lines().any(|line| {
        line.split_whitespace()
            .nth(4)
            .map(unescape_mountinfo_path)
            .is_some_and(|mountpoint| mountpoint == target)
    })
}

/// Returns mounted filesystem paths at or under `root`.
pub(crate) fn mounted_paths_under(root: &Path) -> Vec<PathBuf> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    mountinfo
        .lines()
        .filter_map(|line| line.split_whitespace().nth(4))
        .map(unescape_mountinfo_path)
        .filter(|mountpoint| mountpoint.starts_with(&root))
        .collect()
}

/// Returns running `fuse-overlayfs` process IDs whose arguments reference a
/// path under `root`.
pub(crate) fn fuse_overlayfs_processes_under(root: &Path) -> Vec<u32> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root_text = root.to_string_lossy();
    let Ok(processes) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for process in processes.flatten() {
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(cmdline) = fs::read(process.path().join("cmdline")) else {
            continue;
        };
        let arguments: Vec<String> = cmdline
            .split(|byte| *byte == 0)
            .filter(|argument| !argument.is_empty())
            .map(|argument| String::from_utf8_lossy(argument).into_owned())
            .collect();
        let is_fuse_overlayfs = arguments
            .first()
            .is_some_and(|program| program.contains("fuse-overlayfs"));
        let references_root = arguments
            .iter()
            .any(|argument| argument.contains(root_text.as_ref()));
        if is_fuse_overlayfs && references_root {
            pids.push(pid);
        }
    }
    pids
}

fn unescape_mountinfo_path(value: &str) -> PathBuf {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..index + 4]
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'7'))
        {
            let digits = &bytes[index + 1..index + 4];
            let octal = u32::from(digits[0] - b'0') * 64
                + u32::from(digits[1] - b'0') * 8
                + u32::from(digits[2] - b'0');
            if let Ok(byte) = u8::try_from(octal) {
                decoded.push(byte);
                index += 4;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    PathBuf::from(OsString::from(
        String::from_utf8_lossy(&decoded).into_owned(),
    ))
}
