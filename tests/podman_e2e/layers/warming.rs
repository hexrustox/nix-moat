//! Layer warming in containers, short-lived FUSE delta warming of the binaries
//! layer, clean staging materialization, and safe volume replacement.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::fixture::EvaluatedFixture;
use crate::fuse::FuseComposition;
use crate::harness::{
    LAYER_KEY_LABEL, Phase, TempVolume, TestWorkspace, VolumeInfo, force_remove_temp_container,
    inspect_volume, output_text, path_text, shell_quote, unique_name,
};

use super::host_store::{
    HOST_STORE_CONTAINER_MOUNT, HOST_STORE_NIX_CONFIG, HOST_STORE_ROOT, HostStoreStateSnapshot,
    assert_host_store_mount_read_only, assert_host_store_state_unchanged, host_store_substitution,
};
use super::layout::{
    inspect_binaries_warm_delta, list_directory_names, validate_layer_volume_structure,
};
use super::validity_db::{
    dump_validity_db_from_db_dir, normalize_volume_validity_db, remove_volatile_validity_db_files,
    run_nix_store_init, run_nix_store_load_db,
};
use super::{
    BINARIES_LAYER_INDEX, BootstrapOutcome, DEPENDENCIES_LAYER_INDEX, LayerSpec,
    ensure_pinned_image, layer_spec, required_layer_store_paths, store_path_basename,
};

const BINARIES_WARMING_FAILURE_MARKER: &str = ".nix-moat-e2e-fail-binaries-warming";
const BINARIES_DEPENDENCY_COPYUP_MARKER: &str = ".nix-moat-e2e-copyup-dependency-entry";
const BINARIES_WARM_MOUNT_PREFIX: &str = "nix-moat-e2e-binaries-warm-mount";

pub(crate) fn try_bootstrap_dependency(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) -> Result<BootstrapOutcome, String> {
    let spec = layer_spec(DEPENDENCIES_LAYER_INDEX);
    let _phase = Phase::new(format!("bootstrap_layer/{}", spec.name));
    let state = inspect_volume(workspace, spec.volume);
    let required = required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX);
    if let Some(volume) = &state {
        if super::missing_store_paths(volume, &required).is_empty() {
            return Ok(BootstrapOutcome::Reused);
        }
        let image_ref = ensure_pinned_image(workspace, fixture);
        warm_layer(
            workspace,
            &image_ref,
            spec.volume,
            &format!("Podman volume '{}'", spec.volume),
            spec,
        )?;
        let volume = inspect_volume(workspace, spec.volume).ok_or_else(|| {
            format!(
                "updated {} dependency volume '{}' should exist after warming",
                spec.name, spec.volume
            )
        })?;
        // Dependency warming writes directly to the dependency volume, so Nix
        // can leave SQLite WAL/SHM sidecars, locks, or reserved files in its
        // lower validity database. Normalize it through Nix's dump/init/load
        // path so the dependency lower has only canonical database files and
        // cannot merge stale sidecars or lock state into the composed binaries
        // database view.
        normalize_volume_validity_db(&volume, "normalizing updated dependency validity database")?;
        return Ok(BootstrapOutcome::Updated);
    }

    let image_ref = ensure_pinned_image(workspace, fixture);
    workspace.podman_ok(
        &["volume", "create", spec.volume],
        &format!(
            "missing {} dependency volume '{}' should be creatable",
            spec.name, spec.volume
        ),
    );
    warm_layer(
        workspace,
        &image_ref,
        spec.volume,
        &format!("Podman volume '{}'", spec.volume),
        spec,
    )?;
    let volume = inspect_volume(workspace, spec.volume).ok_or_else(|| {
        format!(
            "created {} dependency volume '{}' should exist after warming",
            spec.name, spec.volume
        )
    })?;
    normalize_volume_validity_db(&volume, "normalizing created dependency validity database")?;
    Ok(BootstrapOutcome::Created)
}

pub(crate) fn set_binaries_warming_failure_injection(project: &Path, enabled: bool) {
    set_marker_file(
        project,
        BINARIES_WARMING_FAILURE_MARKER,
        "binaries warming failure",
        enabled,
    );
}

pub(crate) fn set_binaries_dependency_copyup_injection(project: &Path, enabled: bool) {
    set_marker_file(
        project,
        BINARIES_DEPENDENCY_COPYUP_MARKER,
        "binaries dependency copy-up",
        enabled,
    );
}

fn set_marker_file(project: &Path, file_name: &str, description: &str, enabled: bool) {
    let _phase = Phase::new(format!("set_marker/{file_name}/{enabled}"));
    let path = project.join(file_name);
    if enabled {
        fs::write(&path, b"enabled\n").unwrap_or_else(|error| {
            panic!("failed to write {description} marker {path:?}: {error}")
        });
    } else if path.exists() {
        fs::remove_file(&path).unwrap_or_else(|error| {
            panic!("failed to remove {description} marker {path:?}: {error}")
        });
    }
}

fn copy_store_entry_sanitized(
    source: &Path,
    destination: &Path,
    context: &str,
) -> Result<(), String> {
    let metadata = fs::symlink_metadata(source).map_err(|error| {
        format!(
            "{context}; cannot inspect delta store entry '{}': {error}",
            source.display()
        )
    })?;
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        fs::create_dir(destination).map_err(|error| {
            format!(
                "{context}; cannot create staged store directory '{}': {error}",
                destination.display()
            )
        })?;
        let entries = fs::read_dir(source).map_err(|error| {
            format!(
                "{context}; cannot read delta store directory '{}': {error}",
                source.display()
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "{context}; cannot read entry in delta store directory '{}': {error}",
                    source.display()
                )
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".wh.") {
                continue;
            }
            let child_path = entry.path();
            let child_metadata = fs::symlink_metadata(&child_path).map_err(|error| {
                format!(
                    "{context}; cannot inspect delta store entry '{}': {error}",
                    child_path.display()
                )
            })?;
            if child_metadata.file_type().is_char_device() && child_metadata.rdev() == 0 {
                continue;
            }
            copy_store_entry_sanitized(&child_path, &destination.join(entry.file_name()), context)?;
        }
        let mode = metadata.permissions().mode() & 0o7777;
        fs::set_permissions(destination, fs::Permissions::from_mode(mode)).map_err(|error| {
            format!(
                "{context}; cannot set permissions on staged store directory '{}': {error}",
                destination.display()
            )
        })?;
    } else if file_type.is_file() {
        fs::copy(source, destination).map_err(|error| {
            format!(
                "{context}; cannot copy delta store file '{}' to '{}': {error}",
                source.display(),
                destination.display()
            )
        })?;
        let mode = metadata.permissions().mode() & 0o7777;
        fs::set_permissions(destination, fs::Permissions::from_mode(mode)).map_err(|error| {
            format!(
                "{context}; cannot set permissions on staged store file '{}': {error}",
                destination.display()
            )
        })?;
    } else if file_type.is_symlink() {
        let target = fs::read_link(source).map_err(|error| {
            format!(
                "{context}; cannot read delta store symlink '{}': {error}",
                source.display()
            )
        })?;
        symlink(&target, destination).map_err(|error| {
            format!(
                "{context}; cannot create staged store symlink '{}': {error}",
                destination.display()
            )
        })?;
    } else {
        return Err(format!(
            "{context}; unsupported delta store entry type at '{}'",
            source.display()
        ));
    }
    Ok(())
}

fn materialize_clean_binaries_staging(
    staging: &VolumeInfo,
    upper_root: &Path,
    dependency_root: &Path,
    accepted: &BTreeSet<String>,
    db_dump: &[u8],
    context: &str,
) -> Result<(), String> {
    let root = &staging.mountpoint;
    let existing = list_directory_names(root, context)?;
    if !existing.is_empty() {
        return Err(format!(
            "{context}; staging volume '{}' should be empty before materialization; actual entries: {existing:?}",
            staging.name
        ));
    }
    fs::create_dir_all(root.join("store")).map_err(|error| {
        format!(
            "{context}; cannot create staging store directory '{}': {error}",
            root.join("store").display()
        )
    })?;
    fs::create_dir_all(root.join("var/nix")).map_err(|error| {
        format!(
            "{context}; cannot create staging state directory '{}': {error}",
            root.join("var/nix").display()
        )
    })?;
    run_nix_store_init(root, &format!("staging volume '{}'", staging.name), context)?;
    for name in accepted {
        let upper_source = upper_root.join("store").join(name);
        let source = if fs::symlink_metadata(&upper_source).is_ok() {
            upper_source
        } else {
            dependency_root.join("store").join(name)
        };
        let destination = root.join("store").join(name);
        copy_store_entry_sanitized(&source, &destination, context)?;
    }
    run_nix_store_load_db(
        root,
        db_dump,
        &format!("staging volume '{}'", staging.name),
        context,
    )?;
    remove_volatile_validity_db_files(root, context)?;
    Ok(())
}

struct BinariesWarmArtifacts<'a> {
    workspace: &'a TestWorkspace,
    spec: &'static LayerSpec,
    staging: TempVolume<'a>,
    upper: TempVolume<'a>,
    work: TempVolume<'a>,
    upper_mountpoint: PathBuf,
    work_mountpoint: PathBuf,
    composition: Option<FuseComposition>,
}

impl<'a> BinariesWarmArtifacts<'a> {
    fn create(
        workspace: &'a TestWorkspace,
        spec: &'static LayerSpec,
        key: &str,
    ) -> Result<Self, String> {
        let staging_name = unique_name(&format!("{}-staging", spec.volume));
        let staging = TempVolume::new(workspace, &staging_name, format!("{} staging", spec.name));
        let label = format!("{LAYER_KEY_LABEL}={key}");
        let output = workspace.podman(&["volume", "create", "--label", &label, &staging_name]);
        if !output.status.success() {
            return Err(format!(
                "staging {} layer volume should be creatable; `podman volume create --label {label} {staging_name}`; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
                spec.name,
                output.status,
                output_text(&output.stdout),
                output_text(&output.stderr)
            ));
        }
        let upper_name = unique_name(&format!("{}-upper", spec.volume));
        let upper = TempVolume::new(workspace, &upper_name, format!("{} upper", spec.name));
        let output = workspace.podman(&["volume", "create", &upper_name]);
        if !output.status.success() {
            return Err(format!(
                "temporary upper volume for {} layer warming should be creatable; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
                spec.name,
                output.status,
                output_text(&output.stdout),
                output_text(&output.stderr)
            ));
        }
        let upper_info = inspect_volume(workspace, &upper_name).ok_or_else(|| {
            format!(
                "temporary upper volume '{upper_name}' for {} layer warming should exist after creation",
                spec.name
            )
        })?;
        let work_name = unique_name(&format!("{}-work", spec.volume));
        let work = TempVolume::new(workspace, &work_name, format!("{} work", spec.name));
        let output = workspace.podman(&["volume", "create", &work_name]);
        if !output.status.success() {
            return Err(format!(
                "temporary work volume for {} layer warming should be creatable; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
                spec.name,
                output.status,
                output_text(&output.stdout),
                output_text(&output.stderr)
            ));
        }
        let work_info = inspect_volume(workspace, &work_name).ok_or_else(|| {
            format!(
                "temporary work volume '{work_name}' for {} layer warming should exist after creation",
                spec.name
            )
        })?;
        Ok(Self {
            workspace,
            spec,
            staging,
            upper,
            work,
            upper_mountpoint: upper_info.mountpoint,
            work_mountpoint: work_info.mountpoint,
            composition: None,
        })
    }

    fn staging_name(&self) -> &str {
        self.staging.name()
    }

    fn upper_name(&self) -> &str {
        self.upper.name()
    }

    fn work_name(&self) -> &str {
        self.work.name()
    }

    fn mount_delta(&mut self, dependency: &VolumeInfo, context: &str) -> Result<PathBuf, String> {
        let mountpoint = self
            .workspace
            .root
            .join(unique_name(BINARIES_WARM_MOUNT_PREFIX));
        let mounted = FuseComposition::mount(
            &[&dependency.mountpoint],
            &self.upper_mountpoint,
            &self.work_mountpoint,
            &mountpoint,
            context,
        )?;
        let mountpoint = mounted.mountpoint().to_path_buf();
        self.composition = Some(mounted);
        Ok(mountpoint)
    }

    fn cleanup_composition(&mut self) -> Result<(), String> {
        if let Some(mut mounted) = self.composition.take() {
            mounted.cleanup()?;
        }
        Ok(())
    }

    fn cleanup_temporary_artifacts(&mut self) -> Result<(), String> {
        let mut failures = Vec::new();
        if let Err(error) = self.cleanup_composition() {
            failures.push(error);
        }
        if let Err(error) = self.upper.cleanup() {
            failures.push(error);
        }
        if let Err(error) = self.work.cleanup() {
            failures.push(error);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    fn cleanup_failed(&mut self) -> String {
        let staging_name = self.staging_name().to_owned();
        let upper_name = self.upper_name().to_owned();
        let work_name = self.work_name().to_owned();
        let mut failures = Vec::new();
        if let Err(error) = self.cleanup_composition() {
            failures.push(error);
        }
        if let Err(error) = self.staging.cleanup() {
            failures.push(error);
        }
        if let Err(error) = self.upper.cleanup() {
            failures.push(error);
        }
        if let Err(error) = self.work.cleanup() {
            failures.push(error);
        }
        let mut message = format!(
            "removing failed {} staging volume '{staging_name}'",
            self.spec.name
        );
        let _ = write!(
            message,
            "; removing failed {} upper volume '{upper_name}'; removing failed {} work volume '{work_name}'",
            self.spec.name, self.spec.name
        );
        if failures.is_empty() {
            message
        } else {
            format!("{message}; cleanup failures: {}", failures.join("; "))
        }
    }
}

fn rename_volume(
    workspace: &TestWorkspace,
    from: &str,
    to: &str,
    context: &str,
) -> Result<(), String> {
    let output = workspace.podman(&["volume", "rename", from, to]);
    if !output.status.success() {
        return Err(format!(
            "{context}; `podman volume rename {from} {to}`; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        ));
    }
    if !workspace.volume_exists(to) {
        return Err(format!(
            "{context}; volume '{to}' should exist after renaming volume '{from}'"
        ));
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "warming lifecycle keeps staging, FUSE delta, cleanup, and promotion ordering explicit"
)]
pub(crate) fn try_bootstrap_binaries(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) -> Result<BootstrapOutcome, String> {
    let spec = layer_spec(BINARIES_LAYER_INDEX);
    let _phase = Phase::new(format!("bootstrap_layer/{}", spec.name));
    let state = inspect_volume(workspace, spec.volume);
    let key = fixture.required_layer_key(BINARIES_LAYER_INDEX);
    if let Some(volume) = &state
        && validate_layer_volume_structure(
            volume,
            fixture,
            BINARIES_LAYER_INDEX,
            "binaries layer reuse check",
            "candidate",
        )
        .is_ok()
    {
        return Ok(BootstrapOutcome::Reused);
    }

    let dependency_spec = layer_spec(DEPENDENCIES_LAYER_INDEX);
    let dependency = inspect_volume(workspace, dependency_spec.volume).ok_or_else(|| {
        format!(
            "cannot warm {} layer: dependency layer volume '{}' is missing",
            spec.name, dependency_spec.volume
        )
    })?;
    let image_ref = ensure_pinned_image(workspace, fixture);
    let mut artifacts = BinariesWarmArtifacts::create(workspace, spec, key)?;
    let warm_result = (|| -> Result<(), String> {
        let context = format!(
            "cannot compose short-lived FUSE delta for {} layer over dependency volume '{}'",
            spec.name, dependency_spec.volume
        );
        let mountpoint = artifacts.mount_delta(&dependency, &context)?;
        warm_layer(
            workspace,
            &image_ref,
            path_text(&mountpoint),
            &format!("FUSE composition '{}'", mountpoint.display()),
            spec,
        )?;
        if workspace
            .project
            .join(BINARIES_DEPENDENCY_COPYUP_MARKER)
            .exists()
        {
            let dependency_target = fixture.layer_target(DEPENDENCIES_LAYER_INDEX);
            let dependency_entry = store_path_basename(dependency_target);
            let source = dependency.mountpoint.join("store").join(dependency_entry);
            let destination = artifacts
                .upper_mountpoint
                .join("store")
                .join(dependency_entry);
            copy_store_entry_sanitized(
                &source,
                &destination,
                &format!(
                    "unexpected dependency copy-up injection for {} layer",
                    spec.name
                ),
            )?;
        }
        let own_paths = required_layer_store_paths(fixture, BINARIES_LAYER_INDEX);
        let accepted = inspect_binaries_warm_delta(
            &artifacts.upper_mountpoint,
            &dependency.mountpoint,
            &own_paths,
            &format!(
                "binaries warming delta in temporary upper volume '{}' for layer '{}'",
                artifacts.upper_name(),
                spec.name
            ),
        )?;
        let db_dump = dump_validity_db_from_db_dir(
            &mountpoint.join("var/nix/db"),
            &format!(
                "cannot dump composed validity database for {} layer warming over FUSE mount '{}'",
                spec.name,
                mountpoint.display()
            ),
        )?;
        artifacts.cleanup_composition()?;
        let staging_name = artifacts.staging_name().to_owned();
        let staging_info = inspect_volume(workspace, &staging_name).ok_or_else(|| {
            format!(
                "staging volume '{staging_name}' for {} layer warming should exist before materialization",
                spec.name
            )
        })?;
        materialize_clean_binaries_staging(
            &staging_info,
            &artifacts.upper_mountpoint,
            &dependency.mountpoint,
            &accepted,
            &db_dump,
            &format!(
                "cannot materialize clean staging volume '{staging_name}' for {} layer",
                spec.name
            ),
        )?;
        let materialized = inspect_volume(workspace, &staging_name).ok_or_else(|| {
            format!(
                "staging volume '{staging_name}' should exist after materializing {} layer",
                spec.name
            )
        })?;
        validate_layer_volume_structure(
            &materialized,
            fixture,
            BINARIES_LAYER_INDEX,
            &format!(
                "materialized clean staging volume '{staging_name}' for {} layer",
                spec.name
            ),
            "staging",
        )?;
        Ok(())
    })();

    if let Err(failure) = warm_result {
        let cleanup = artifacts.cleanup_failed();
        return Err(format!("{failure}; {cleanup}"));
    }

    if let Err(cleanup) = artifacts.cleanup_temporary_artifacts() {
        let failure = format!(
            "cannot clean up temporary warming artifacts after warming {} layer: {cleanup}",
            spec.name
        );
        let staging_cleanup = artifacts.cleanup_failed();
        return Err(format!("{failure}; {staging_cleanup}"));
    }

    promote_binaries_staging(workspace, spec, &mut artifacts, state.is_some())
}

fn promote_binaries_staging(
    workspace: &TestWorkspace,
    spec: &LayerSpec,
    artifacts: &mut BinariesWarmArtifacts<'_>,
    had_existing: bool,
) -> Result<BootstrapOutcome, String> {
    let staging_name = artifacts.staging_name().to_owned();
    let mut backup = if had_existing {
        let backup_name = unique_name(&format!("{}-backup", spec.volume));
        let backup = TempVolume::new(
            workspace,
            &backup_name,
            format!("{} replaced backup", spec.name),
        );
        rename_volume(
            workspace,
            spec.volume,
            &backup_name,
            &format!(
                "stale or incomplete {} layer volume '{}' should be moved aside for replacement",
                spec.name, spec.volume
            ),
        )
        .map_err(|error| format!("{error}; {}", artifacts.cleanup_failed()))?;
        Some(backup)
    } else {
        None
    };

    if let Err(error) = rename_volume(
        workspace,
        &staging_name,
        spec.volume,
        &format!(
            "warmed {} layer volume should replace the base volume name '{}'",
            spec.name, spec.volume
        ),
    ) {
        let mut message = error;
        if let Some(backup) = backup.as_mut() {
            let backup_name = backup.name().to_owned();
            match rename_volume(
                workspace,
                &backup_name,
                spec.volume,
                &format!(
                    "previous {} layer volume '{backup_name}' should be restored to '{}'",
                    spec.name, spec.volume
                ),
            ) {
                Ok(()) => backup.disarm(),
                Err(restore_error) => {
                    let _ = write!(
                        message,
                        "; restoring previous {} layer volume '{backup_name}' to '{}' failed: {restore_error}",
                        spec.name, spec.volume
                    );
                }
            }
        }
        let cleanup = artifacts.cleanup_failed();
        return Err(format!("{message}; {cleanup}"));
    }
    artifacts.staging.disarm();

    if let Some(mut backup) = backup {
        let backup_name = backup.name().to_owned();
        if let Err(error) = backup.cleanup() {
            return Err(format!(
                "warmed {} layer volume was published as '{}' but removing replaced backup volume '{backup_name}' failed: {error}",
                spec.name, spec.volume
            ));
        }
    }
    Ok(BootstrapOutcome::Rebuilt)
}

fn warm_layer(
    workspace: &TestWorkspace,
    image_ref: &str,
    store_mount: &str,
    mount_description: &str,
    spec: &LayerSpec,
) -> Result<(), String> {
    let _phase = Phase::new(format!("warm_layer/{}", spec.name));
    let container = unique_name(&format!("nix-moat-e2e-warm-{}", spec.name));
    workspace.track_temp_container(&container);

    let host_store_before = HostStoreStateSnapshot::capture();
    let host_store = host_store_substitution(workspace, image_ref);

    let project_text = path_text(&workspace.project);
    let volume_mount = format!("{store_mount}:/nix");
    let project_mount = format!("{project_text}:{project_text}:rw");
    let failure_injection = if spec.kind == super::LayerKind::Binaries {
        let marker = workspace.project.join(BINARIES_WARMING_FAILURE_MARKER);
        format!(
            "if [ -e {} ]; then echo 'intentional binaries warming failure' >&2; exit 1; fi\n",
            shell_quote(path_text(&marker))
        )
    } else {
        String::new()
    };
    // Keep Nix build trees outside the composed `/nix` store so the
    // short-lived FUSE upper receives only built store entries and database
    // changes instead of build-directory metadata or copy-up of dependency
    // state directories.
    let build_dir_option = if spec.kind == super::LayerKind::Binaries {
        "--option build-dir /tmp "
    } else {
        ""
    };
    let script = format!(
        "set -eu\n{failure_injection}nix flake archive --json . >/dev/null\nnix build {build_dir_option}--no-link --no-write-lock-file {}",
        spec.target_attr
    );
    let mut args: Vec<&str> = vec![
        "run",
        "--name",
        &container,
        "--volume",
        &volume_mount,
        "--volume",
        &project_mount,
    ];
    let host_mount;
    let nix_config;
    if host_store {
        host_mount = format!("{HOST_STORE_ROOT}:{HOST_STORE_CONTAINER_MOUNT}:ro");
        nix_config = format!("NIX_CONFIG={HOST_STORE_NIX_CONFIG}");
        args.extend(["--volume", &host_mount, "--env", &nix_config]);
    }
    args.extend(["--workdir", project_text, image_ref, "sh", "-c", &script]);
    let mut command = workspace.podman_command(&args);
    command.stdin(Stdio::null());
    let output = match command.output() {
        Ok(output) => output,
        Err(error) => {
            let _ = force_remove_temp_container(workspace, &container);
            let host_store_after = HostStoreStateSnapshot::capture();
            assert_host_store_state_unchanged(
                &host_store_before,
                &host_store_after,
                spec,
                mount_description,
            );
            return Err(format!(
                "failed to start warming container '{container}' from pinned moat image '{image_ref}': {error}"
            ));
        }
    };

    let host_mounts = if output.status.success() && host_store {
        Some(workspace.inspect_container_mounts(&container))
    } else {
        None
    };
    let host_store_after = HostStoreStateSnapshot::capture();
    let remove_output = force_remove_temp_container(workspace, &container);
    let remove_succeeded = remove_output.status.success();
    assert_host_store_state_unchanged(
        &host_store_before,
        &host_store_after,
        spec,
        mount_description,
    );

    if !output.status.success() {
        return Err(format!(
            "cannot warm {} layer through store mount '{store_mount}' ({mount_description}) from pinned moat image '{image_ref}': archiving fixture flake inputs and running `nix build {}` failed; warming a cold layer requires network access or configured substituters; status: {:?}; stdout: {:?}; stderr: {:?}; podman rm status: {:?}",
            spec.name,
            spec.target_attr,
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr),
            remove_output.status
        ));
    }
    if !remove_succeeded {
        return Err(format!(
            "temporary warming container '{container}' should be removable after warming {} layer; status: {:?}, stderr: {:?}",
            spec.name,
            remove_output.status,
            output_text(&remove_output.stderr)
        ));
    }
    if let Some(mounts) = host_mounts {
        assert_host_store_mount_read_only(&mounts, &container);
    }
    Ok(())
}
