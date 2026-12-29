//! Optional read-only host Nix store substitution probing and immutable host
//! state snapshots for warming containers.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::SystemTime;

use crate::harness::{
    Phase, TestWorkspace, find_executable_on_path, force_remove_temp_container, output_text,
    shell_quote, unique_name,
};

use super::{LayerSpec, file_type_name};

pub(super) const HOST_STORE_ROOT: &str = "/nix";
pub(super) const HOST_STORE_CONTAINER_MOUNT: &str = "/host-nix/nix";
pub(super) const HOST_STORE_READ_ONLY_STORE_URL: &str = "local?root=/host-nix&read-only=true";
pub(super) const HOST_STORE_NIX_CONFIG: &str = "extra-experimental-features = read-only-local-store\nextra-substituters = local?root=/host-nix&read-only=true&trusted=true";
pub(crate) const HOST_STORE_DISABLED_ENV: &str = "NIX_MOAT_E2E_DISABLE_HOST_STORE";

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostStoreSubstitution {
    Unprobed,
    Unavailable,
    Available,
}

static HOST_STORE_SUBSTITUTION: OnceLock<Mutex<HostStoreSubstitution>> = OnceLock::new();

fn host_store_substitution_state() -> MutexGuard<'static, HostStoreSubstitution> {
    HOST_STORE_SUBSTITUTION
        .get_or_init(|| Mutex::new(HostStoreSubstitution::Unprobed))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HostStoreEntryState {
    file_type: &'static str,
    len: u64,
    mode: u32,
    inode: u64,
    modified: Option<SystemTime>,
    changed_seconds: i64,
    changed_nanos: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HostStoreStateSnapshot {
    pub(super) entries: BTreeMap<PathBuf, Option<HostStoreEntryState>>,
}

impl HostStoreStateSnapshot {
    pub(super) fn capture() -> Self {
        Self::capture_at(Path::new("/"))
    }

    pub(super) fn capture_at(root: &Path) -> Self {
        // Exclude daemon-owned volatile state that unrelated host Nix clients
        // change even for read-only operations: the validity database WAL/SHM
        // files and their directory metadata, lock/reserved files, and
        // temproots entries.
        let stable_paths = [
            "nix",
            "nix/store",
            "nix/store/.links",
            "nix/var/nix",
            "nix/var/nix/db/db.sqlite",
            "nix/var/nix/db/schema",
            "nix/var/nix/profiles",
            "nix/var/nix/profiles/per-user",
            "nix/var/nix/gcroots",
            "nix/var/nix/gcroots/per-user",
        ];
        let mut entries = BTreeMap::new();
        for path in stable_paths {
            capture_host_entry(&mut entries, &root.join(path));
        }
        Self { entries }
    }
}

fn capture_host_entry(entries: &mut BTreeMap<PathBuf, Option<HostStoreEntryState>>, path: &Path) {
    let state = fs::symlink_metadata(path)
        .ok()
        .map(|metadata| HostStoreEntryState {
            file_type: file_type_name(&metadata),
            len: metadata.len(),
            mode: metadata.permissions().mode() & 0o7777,
            inode: metadata.ino(),
            modified: metadata.modified().ok(),
            changed_seconds: metadata.ctime(),
            changed_nanos: metadata.ctime_nsec(),
        });
    entries.insert(path.to_path_buf(), state);
}

pub(super) fn host_store_substitution(workspace: &TestWorkspace, image_ref: &str) -> bool {
    if env::var_os(HOST_STORE_DISABLED_ENV).is_some() {
        report_host_store_fallback(&format!(
            "disabled by deterministic test toggle {HOST_STORE_DISABLED_ENV}"
        ));
        return false;
    }
    let mut state = host_store_substitution_state();
    if *state == HostStoreSubstitution::Unprobed {
        *state = if probe_host_store_substitution(workspace, image_ref) {
            HostStoreSubstitution::Available
        } else {
            HostStoreSubstitution::Unavailable
        };
    }
    *state == HostStoreSubstitution::Available
}

pub(crate) fn host_store_substitution_was_available() -> bool {
    env::var_os(HOST_STORE_DISABLED_ENV).is_none()
        && *host_store_substitution_state() == HostStoreSubstitution::Available
}

fn probe_host_store_substitution(workspace: &TestWorkspace, image_ref: &str) -> bool {
    let _phase = Phase::new("probe_host_store_substitution");
    let probe_path = match validate_host_store_layout() {
        Ok(probe_path) => probe_path,
        Err(reason) => {
            report_host_store_fallback(&reason);
            return false;
        }
    };
    if let Err(reason) = probe_image_read_only_host_store(workspace, image_ref, &probe_path) {
        report_host_store_fallback(&reason);
        return false;
    }
    true
}

fn report_host_store_fallback(reason: &str) {
    eprintln!(
        "nix-moat e2e host-store substitution unavailable; falling back to configured substituters: {reason}"
    );
}

fn validate_host_store_directory(root: &Path, relative: &str) -> Result<(), String> {
    let path = root.join(relative);
    let metadata = fs::metadata(&path).map_err(|error| {
        format!(
            "host Nix store layout is missing directory '{}': {error}",
            path.display()
        )
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "host Nix store layout path '{}' is not a directory",
            path.display()
        ));
    }
    fs::read_dir(&path).map_err(|error| {
        format!(
            "host Nix store layout directory '{}' is not readable: {error}",
            path.display()
        )
    })?;
    Ok(())
}

pub(crate) fn validate_host_store_layout() -> Result<String, String> {
    validate_host_store_layout_at(Path::new(HOST_STORE_ROOT))
}

pub(crate) fn validate_host_store_layout_at(root: &Path) -> Result<String, String> {
    validate_host_store_directory(root, "store/.links")?;
    for relative in ["var/nix/db/db.sqlite", "var/nix/db/schema"] {
        let path = root.join(relative);
        let metadata = fs::metadata(&path).map_err(|error| {
            format!(
                "host Nix store layout is missing file '{}': {error}",
                path.display()
            )
        })?;
        if !metadata.is_file() {
            return Err(format!(
                "host Nix store layout path '{}' is not a file",
                path.display()
            ));
        }
        fs::File::open(&path).map_err(|error| {
            format!(
                "host Nix store layout file '{}' is not readable: {error}",
                path.display()
            )
        })?;
    }
    for relative in [
        "var/nix/profiles/per-user",
        "var/nix/temproots",
        "var/nix/gcroots/per-user",
    ] {
        validate_host_store_directory(root, relative)?;
    }
    find_host_store_probe_path()
}

fn find_host_store_probe_path() -> Result<String, String> {
    let nix = find_executable_on_path("nix").ok_or_else(|| {
        "cannot find 'nix' on PATH to select a valid host store path for the capability probe"
            .to_owned()
    })?;
    let canonical = fs::canonicalize(&nix).map_err(|error| {
        format!(
            "cannot resolve host 'nix' executable '{}' to select a valid host store path for the capability probe: {error}",
            nix.display()
        )
    })?;
    let store_root = Path::new("/nix/store");
    let entry = canonical
        .ancestors()
        .find(|path| path.parent() == Some(store_root))
        .ok_or_else(|| {
            format!(
                "host 'nix' executable '{}' is not inside '/nix/store'; cannot select a valid host store path for the capability probe",
                canonical.display()
            )
        })?;
    entry.to_str().map(str::to_owned).ok_or_else(|| {
        format!(
            "host Nix store probe path '{}' is not valid UTF-8",
            entry.display()
        )
    })
}

pub(crate) fn probe_image_read_only_host_store(
    workspace: &TestWorkspace,
    image_ref: &str,
    probe_path: &str,
) -> Result<(), String> {
    let container = unique_name("nix-moat-e2e-host-store-probe");
    workspace.track_temp_container(&container);
    let host_mount = format!("{HOST_STORE_ROOT}:{HOST_STORE_CONTAINER_MOUNT}:ro");
    let nix_config = format!("NIX_CONFIG={HOST_STORE_NIX_CONFIG}");
    let script = format!(
        "set -eu\nprintf 'SUBSTITUTERS=%s\\n' \"$(nix config show substituters)\"\nnix path-info --store {} {} >/dev/null\n",
        shell_quote(HOST_STORE_READ_ONLY_STORE_URL),
        shell_quote(probe_path),
    );
    let output = workspace
        .podman_command(&[
            "run",
            "--name",
            &container,
            "--volume",
            &host_mount,
            "--env",
            &nix_config,
            image_ref,
            "sh",
            "-c",
            &script,
        ])
        .stdin(Stdio::null())
        .output();
    let remove_output = force_remove_temp_container(workspace, &container);
    let removed = !workspace.container_exists(&container);
    let output = output.map_err(|error| {
        format!(
            "failed to run host-store capability probe container from pinned image '{image_ref}': {error}"
        )
    })?;
    if !output.status.success() {
        return Err(format!(
            "host-store capability probe from pinned image '{}' could not query the host Nix store read-only; expected exit status 0; actual status: {:?}, stdout: {:?}, stderr: {:?}",
            image_ref,
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        ));
    }
    validate_probe_substituters(&output_text(&output.stdout), image_ref)?;
    if !removed {
        return Err(format!(
            "host-store capability probe container '{}' should be removable after probing host-store support; podman rm status: {:?}, stderr: {:?}",
            container,
            remove_output.status,
            output_text(&remove_output.stderr)
        ));
    }
    Ok(())
}

fn validate_probe_substituters(probe_stdout: &str, image_ref: &str) -> Result<(), String> {
    let line = probe_stdout
        .lines()
        .find_map(|line| line.strip_prefix("SUBSTITUTERS="))
        .ok_or_else(|| {
            format!(
                "host-store capability probe from pinned image '{image_ref}' did not report configured substituters; actual stdout: {probe_stdout:?}"
            )
        })?;
    let substituters: Vec<&str> = line.split_whitespace().collect();
    let has_local = substituters.iter().any(|substituter| {
        substituter.contains("local")
            && substituter.contains("root=/host-nix")
            && substituter.contains("read-only=true")
    });
    let has_configured = substituters
        .iter()
        .any(|substituter| !substituter.contains("local") && substituter.contains("://"));
    if !has_local || !has_configured {
        return Err(format!(
            "host-store capability probe from pinned image '{image_ref}' should keep configured substituters active alongside the read-only host local store; expected local root=/host-nix plus a non-local configured substituter; actual substituters: {substituters:?}"
        ));
    }
    Ok(())
}

pub(super) fn assert_host_store_mount_read_only(
    mounts: &[crate::harness::ContainerMount],
    container: &str,
) {
    let host_mount = mounts.iter().any(|mount| {
        mount.mount_type == "bind"
            && mount.source == HOST_STORE_ROOT
            && mount.destination == HOST_STORE_CONTAINER_MOUNT
            && !mount.read_write
    });
    assert!(
        host_mount,
        "warming container '{container}' should mount host Nix store '{HOST_STORE_ROOT}' read-only at '{HOST_STORE_CONTAINER_MOUNT}' when optional host-store substitution is enabled; actual mounts: {mounts:?}"
    );
}

pub(super) fn assert_host_store_state_unchanged(
    host_store_before: &HostStoreStateSnapshot,
    host_store_after: &HostStoreStateSnapshot,
    spec: &LayerSpec,
    mount_description: &str,
) {
    assert_eq!(
        host_store_after, host_store_before,
        "warming {} layer through {mount_description} with optional read-only host-store substitution must not write the host Nix store or stable Nix state paths (daemon-owned volatile state such as 'db.sqlite-wal', 'db.sqlite-shm', and '/nix/var/nix/temproots' is excluded); host state before: {:?}; after: {:?}",
        spec.name, host_store_before.entries, host_store_after.entries
    );
}
