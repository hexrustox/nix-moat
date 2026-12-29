//! Host-side FUSE composition of read-only Nix store lower layers over a
//! disposable writable upper, with RAII cleanup guards.

#[path = "fuse/canary.rs"]
mod canary;
#[path = "fuse/mountinfo.rs"]
mod mountinfo;
#[path = "fuse/snapshot.rs"]
mod snapshot;

use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::harness::{
    TempVolume, TestWorkspace, inspect_volume_untraced, output_text, resolve_fuse_host_support,
};

use mountinfo::{
    MOUNT_POLL_INTERVAL, is_path_mounted, process_is_fuse_overlayfs_for, unmount_fuse_mount,
    wait_for_child_exit,
};

pub(crate) use canary::verify_fuse_composition_prerequisite;
pub(crate) use mountinfo::{fuse_overlayfs_processes_under, mounted_paths_under};

const MOUNT_START_TIMEOUT: Duration = Duration::from_secs(15);
const LOWER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// A running `fuse-overlayfs` mount with its child process.
///
/// Dropping the guard unmounts the composed filesystem, reaps the
/// `fuse-overlayfs` process, and removes its mountpoint directory. Call
/// [`Self::cleanup`] for an explicit error on any cleanup failure.
pub(crate) struct FuseComposition {
    child: Option<Child>,
    mountpoint: PathBuf,
    context: String,
    mountpoint_removed: bool,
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
        let fuse_overlayfs = resolve_fuse_host_support(context)?;
        let options = overlay_mount_options(&lowered, &upper, &work, context)?;
        let mountpoint = prepare_mountpoint(mountpoint, context)?;
        let child = match Command::new(&fuse_overlayfs)
            .arg("-f")
            .arg("-o")
            .arg(&options)
            .arg(&mountpoint)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let error = format!(
                    "{context}; cannot start 'fuse-overlayfs' for mountpoint '{}': {error}",
                    mountpoint.display()
                );
                return Err(match remove_mountpoint_directory(&mountpoint, context) {
                    Ok(()) => error,
                    Err(cleanup_error) => format!("{error}; cleanup failed: {cleanup_error}"),
                });
            }
        };
        let mut composition = Self {
            child: Some(child),
            mountpoint,
            context: context.to_owned(),
            mountpoint_removed: false,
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

    /// Unmounts the composed filesystem, waits for or terminates the
    /// `fuse-overlayfs` process, and removes the now-unmounted mountpoint.
    pub(crate) fn cleanup(&mut self) -> Result<(), String> {
        let context = self.context.clone();
        let mut failures = Vec::new();

        if let Some(mut child) = self.child.take() {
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
        } else if !self.mountpoint_removed {
            match remove_mountpoint_directory(&self.mountpoint, &context) {
                Ok(()) => self.mountpoint_removed = true,
                Err(error) => failures.push(error),
            }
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

fn remove_mountpoint_directory(mountpoint: &Path, context: &str) -> Result<(), String> {
    match fs::remove_dir(mountpoint) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "{context}; cannot remove FUSE mountpoint '{}': {error}",
            mountpoint.display()
        )),
    }
}

impl Drop for FuseComposition {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("nix-moat e2e FUSE composition cleanup failed: {error}");
        }
    }
}

/// A disposable Podman volume holding sibling upper and work directories on
/// the same filesystem for a FUSE composition.
pub(crate) struct FuseUpperWorkVolume<'a> {
    volume: TempVolume<'a>,
    pub(crate) upper_dir: PathBuf,
    pub(crate) work_dir: PathBuf,
}

impl<'a> FuseUpperWorkVolume<'a> {
    pub(crate) fn create(
        workspace: &'a TestWorkspace,
        volume_name: &str,
        context: &str,
    ) -> Result<Self, String> {
        if workspace.volume_exists(volume_name) {
            return Err(format!(
                "{context}; disposable per-run FUSE upper/work volume '{volume_name}' should not already exist"
            ));
        }
        let volume = TempVolume::new(workspace, volume_name, "FUSE upper/work");
        let output = workspace.podman(&["volume", "create", volume_name]);
        if !output.status.success() {
            return Err(format!(
                "{context}; FUSE upper/work volume '{volume_name}' should be creatable; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
                output.status,
                output_text(&output.stdout),
                output_text(&output.stderr)
            ));
        }
        let info = inspect_volume_untraced(workspace, volume_name).ok_or_else(|| {
            format!("{context}; upper/work volume '{volume_name}' should exist after creation")
        })?;
        let upper_dir = info.mountpoint.join("upper");
        let work_dir = info.mountpoint.join("work");
        for (label, directory) in [("upper", &upper_dir), ("work", &work_dir)] {
            fs::create_dir(directory).map_err(|error| {
                format!(
                    "{context}; failed to create FUSE {label} directory '{}' for volume '{volume_name}': {error}",
                    directory.display()
                )
            })?;
        }
        Ok(Self {
            volume,
            upper_dir,
            work_dir,
        })
    }

    pub(crate) fn name(&self) -> &str {
        self.volume.name()
    }

    pub(crate) fn cleanup(&mut self) -> Result<(), String> {
        self.volume.cleanup()
    }
}

/// A persistent per-run FUSE composition with its disposable upper/work
/// volume, mountpoint, and RAII cleanup guard.
///
/// Dropping the guard removes tracked containers that bind the composition,
/// unmounts the composed filesystem, reaps `fuse-overlayfs`, removes its
/// mountpoint, and removes its upper/work volume before the workspace removes
/// tracked volumes.
pub(crate) struct PersistentFuseComposition<'a> {
    workspace: &'a TestWorkspace,
    composition: Option<FuseComposition>,
    run_volume: FuseUpperWorkVolume<'a>,
    mountpoint: PathBuf,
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
        let mut run_volume = FuseUpperWorkVolume::create(workspace, run_volume, context)?;
        let composition = match FuseComposition::mount_base_store(
            binaries_lower,
            dependencies_lower,
            &run_volume.upper_dir,
            &run_volume.work_dir,
            mountpoint,
            context,
        ) {
            Ok(composition) => composition,
            Err(error) => {
                let cleanup = run_volume.cleanup();
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(cleanup_error) => format!("{error}; cleanup failed: {cleanup_error}"),
                });
            }
        };
        let mountpoint = composition.mountpoint().to_path_buf();
        let process_id = composition.process_id();
        Ok(Self {
            workspace,
            composition: Some(composition),
            run_volume,
            mountpoint,
            process_id,
            context: context.to_owned(),
            armed: true,
        })
    }

    pub(crate) fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    pub(crate) fn run_volume(&self) -> &str {
        self.run_volume.name()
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
    /// and reaps its process, then removes its upper/work volume.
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
        if let Err(error) = self.run_volume.cleanup() {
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
