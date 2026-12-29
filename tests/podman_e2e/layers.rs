//! Shared base Nix store volume descriptors, bootstrapping, additive
//! convergence, clean FUSE delta materialization, and Nix store/validity-database
//! verification.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use nix_moat::hex_encode;
use sha2::{Digest, Sha256};

use crate::fixture::EvaluatedFixture;
use crate::harness::{
    LAYER_KEY_LABEL, Phase, TestWorkspace, VolumeInfo, assert_reuse_without_layer_work,
    assert_success, inspect_volume, inspect_volume_untraced, output_text, path_text, run_ok,
    run_quiet_podman, sha256_hex, unique_name,
};

#[path = "layers/host_store.rs"]
mod host_store;
#[path = "layers/layout.rs"]
mod layout;
#[path = "layers/validity_db.rs"]
mod validity_db;
#[path = "layers/warming.rs"]
mod warming;

pub(super) use host_store::HostStoreStateSnapshot;
pub(crate) use host_store::{
    HOST_STORE_DISABLED_ENV, host_store_substitution_was_available,
    probe_image_read_only_host_store, validate_host_store_layout, validate_host_store_layout_at,
};
pub(crate) use layout::{REQUIRED_EMPTY_NIX_STATE_DIRS, assert_clean_binaries_delta_layer};
use layout::{
    validate_binaries_validity_db, validate_clean_binaries_layout, validate_layer_volume_structure,
};
use validity_db::{VALIDITY_DB_SNAPSHOT_FILES, dump_validity_db, validity_db_path};
pub(crate) use validity_db::{
    validity_db_registered_paths, validity_db_registered_paths_at_mount,
    validity_db_registered_paths_from_dump,
};
pub(crate) use warming::{
    set_binaries_dependency_copyup_injection, set_binaries_warming_failure_injection,
    try_bootstrap_binaries, try_bootstrap_dependency,
};

pub(crate) const STALE_SENTINEL: &str = "e2e-stale-volume-sentinel";

pub(crate) const IMAGE_PACKAGE_ATTR: &str = ".#packages.x86_64-linux.image";

fn file_type_name(metadata: &Metadata) -> &'static str {
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        "directory"
    } else if file_type.is_file() {
        "file"
    } else if file_type.is_symlink() {
        "symlink"
    } else {
        "other"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayerKind {
    Dependencies,
    Binaries,
}

pub(crate) const DEPENDENCIES_LAYER_INDEX: usize = 0;
pub(crate) const BINARIES_LAYER_INDEX: usize = 1;

pub(crate) struct LayerSpec {
    pub(crate) name: &'static str,
    pub(crate) kind: LayerKind,
    pub(crate) volume: &'static str,
    pub(crate) key_attr: Option<&'static str>,
    pub(crate) paths_attr: &'static str,
    pub(crate) target_attr: &'static str,
}

pub(crate) fn layer_spec(layer_index: usize) -> &'static LayerSpec {
    &LAYERS[layer_index]
}

pub(crate) const LAYERS: [LayerSpec; 2] = [
    LayerSpec {
        name: "deps",
        kind: LayerKind::Dependencies,
        volume: "nix-moat-e2e-test-store-deps",
        key_attr: None,
        paths_attr: ".#layerPaths.x86_64-linux.dependencies",
        target_attr: ".#packages.x86_64-linux.layer-dependencies",
    },
    LayerSpec {
        name: "binaries",
        kind: LayerKind::Binaries,
        volume: "nix-moat-e2e-test-store-binaries",
        key_attr: Some(".#layerKeys.x86_64-linux.binaries"),
        paths_attr: ".#layerPaths.x86_64-linux.binaries",
        target_attr: ".#packages.x86_64-linux.layer-binaries",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootstrapOutcome {
    Reused,
    Created,
    Updated,
    Rebuilt,
}

pub(crate) struct LayerEvidence {
    pub(crate) volume: VolumeInfo,
    pub(crate) snapshot: Option<VolumeMutationSnapshot>,
}

pub(crate) struct LayerBootstrapEvidence {
    pub(crate) layers: Vec<LayerEvidence>,
}

impl LayerBootstrapEvidence {
    pub(crate) fn into_volumes(self) -> Vec<VolumeInfo> {
        self.layers.into_iter().map(|layer| layer.volume).collect()
    }
}

pub(crate) fn store_path_in_volume(volume: &VolumeInfo, store_path: &str) -> bool {
    let relative = store_path
        .strip_prefix("/nix/")
        .unwrap_or_else(|| panic!("expected store path under /nix; actual: {store_path:?}"));
    volume.mountpoint.join(relative).exists()
}

fn missing_store_paths<'a>(volume: &VolumeInfo, paths: &'a [&'a str]) -> Vec<&'a str> {
    paths
        .iter()
        .copied()
        .filter(|path| !store_path_in_volume(volume, path))
        .collect()
}

pub(crate) fn required_layer_store_paths(
    fixture: &EvaluatedFixture,
    layer_index: usize,
) -> Vec<&str> {
    let layer = fixture.layer(layer_index);
    let mut paths: Vec<&str> = layer.paths.iter().map(String::as_str).collect();
    paths.push(layer.target.as_str());
    paths
}

pub(crate) fn expected_outcomes(
    fixture: &EvaluatedFixture,
    states: &[Option<VolumeInfo>],
) -> Vec<BootstrapOutcome> {
    let mut outcomes: Vec<BootstrapOutcome> = Vec::with_capacity(LAYERS.len());
    for (index, spec) in LAYERS.iter().enumerate() {
        let state = states.get(index).and_then(|state| state.as_ref());
        let required = required_layer_store_paths(fixture, index);
        let outcome = match spec.kind {
            LayerKind::Dependencies => match state {
                None => BootstrapOutcome::Created,
                Some(volume) if missing_store_paths(volume, &required).is_empty() => {
                    BootstrapOutcome::Reused
                }
                Some(_) => BootstrapOutcome::Updated,
            },
            LayerKind::Binaries => match state {
                Some(volume)
                    if validate_layer_volume_structure(
                        volume,
                        fixture,
                        index,
                        "binaries layer reuse check",
                        "candidate",
                    )
                    .is_ok() =>
                {
                    BootstrapOutcome::Reused
                }
                _ => BootstrapOutcome::Rebuilt,
            },
        };
        outcomes.push(outcome);
    }
    outcomes
}

pub(crate) fn mark_stale_sentinels(states: &[Option<VolumeInfo>], expected: &[BootstrapOutcome]) {
    for (index, volume) in states.iter().enumerate() {
        if expected[index] == BootstrapOutcome::Rebuilt
            && let Some(volume) = volume
        {
            mark_stale_volume(volume, LAYERS[index].name);
        }
    }
}

fn mark_stale_volume(volume: &VolumeInfo, layer_name: &str) {
    let sentinel = volume.mountpoint.join(STALE_SENTINEL);
    fs::write(&sentinel, "stale\n").unwrap_or_else(|error| {
        panic!("failed to mark stale {layer_name} volume at {sentinel:?}: {error}")
    });
}

fn assert_stale_volume_replaced(old: &VolumeInfo, new: &VolumeInfo, layer_name: &str) {
    assert_ne!(
        new.created_at, old.created_at,
        "stale or incomplete {layer_name} volume should be removed and recreated in place; old CreatedAt: {}, new CreatedAt: {}",
        old.created_at, new.created_at
    );
    let sentinel = new.mountpoint.join(STALE_SENTINEL);
    assert!(
        !sentinel.exists(),
        "recreated {layer_name} volume should not retain contents of the stale or incomplete volume; unexpected sentinel: {}",
        sentinel.display()
    );
}

impl VolumeBaseline {
    pub(crate) fn capture(volume: VolumeInfo) -> Self {
        let snapshot = snapshot_volume_for_mutation(&volume);
        Self { volume, snapshot }
    }
}

pub(crate) struct VolumeBaseline {
    pub(crate) volume: VolumeInfo,
    pub(crate) snapshot: VolumeMutationSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VolumeBaselineChange {
    Recreated {
        old_created_at: String,
        new_created_at: String,
    },
    Mutated,
}

fn created_at_mismatch(baseline: &VolumeInfo, observed: &VolumeInfo) -> Option<(String, String)> {
    (observed.created_at != baseline.created_at)
        .then(|| (baseline.created_at.clone(), observed.created_at.clone()))
}

fn volume_baseline_change(
    baseline: &VolumeBaseline,
    observed: &VolumeBaseline,
) -> Option<VolumeBaselineChange> {
    if let Some((old_created_at, new_created_at)) =
        created_at_mismatch(&baseline.volume, &observed.volume)
    {
        return Some(VolumeBaselineChange::Recreated {
            old_created_at,
            new_created_at,
        });
    }
    (observed.snapshot != baseline.snapshot).then_some(VolumeBaselineChange::Mutated)
}

fn assert_volume_identity_preserved(
    baseline: &VolumeInfo,
    observed: &VolumeInfo,
    description: &str,
    context: &str,
) {
    if let Some((old_created_at, new_created_at)) = created_at_mismatch(baseline, observed) {
        panic!(
            "{context}; {description} should not be recreated; old CreatedAt: {old_created_at}, new CreatedAt: {new_created_at}"
        );
    }
}

fn assert_volume_baseline_preserved(
    baseline: &VolumeBaseline,
    observed: &VolumeBaseline,
    description: &str,
    context: &str,
) {
    match volume_baseline_change(baseline, observed) {
        None => {}
        Some(VolumeBaselineChange::Recreated {
            old_created_at,
            new_created_at,
        }) => panic!(
            "{context}; {description} should not be recreated; old CreatedAt: {old_created_at}, new CreatedAt: {new_created_at}"
        ),
        Some(VolumeBaselineChange::Mutated) => panic!(
            "{context}; {description} Nix store or validity database changed; expected snapshot: {:?}; actual snapshot: {:?}",
            baseline.snapshot, observed.snapshot
        ),
    }
}

pub(crate) struct BaseVolumeBaselines {
    pub(crate) dependency: VolumeBaseline,
    pub(crate) binaries: VolumeBaseline,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) struct StoreEntryState {
    file_type: &'static str,
    len: u64,
    mode: u32,
    modified: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VolumeMutationSnapshot {
    store_entries: BTreeMap<String, StoreEntryState>,
    validity_db_dump_sha256: String,
}

fn read_store_entry_manifest(volume: &VolumeInfo) -> BTreeMap<String, StoreEntryState> {
    let store_dir = volume.mountpoint.join("store");
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(&store_dir).unwrap_or_else(|error| {
        panic!(
            "failed to read Nix store directory '{}': {error}",
            store_dir.display()
        )
    }) {
        let entry = entry
            .unwrap_or_else(|error| panic!("failed to read Nix store entry in volume: {error}"));
        let name = entry
            .file_name()
            .into_string()
            .unwrap_or_else(|name| panic!("expected UTF-8 Nix store entry name; actual: {name:?}"));
        let metadata = fs::symlink_metadata(entry.path()).unwrap_or_else(|error| {
            panic!(
                "failed to inspect Nix store entry '{}': {error}",
                entry.path().display()
            )
        });
        let file_type = file_type_name(&metadata);
        let modified = metadata.modified().unwrap_or_else(|error| {
            panic!(
                "failed to read modification time of store entry '{}': {error}",
                entry.path().display()
            )
        });
        entries.insert(
            name,
            StoreEntryState {
                file_type,
                len: metadata.len(),
                mode: metadata.permissions().mode() & 0o7777,
                modified,
            },
        );
    }
    entries
}

pub(crate) fn store_entry_manifest(volume: &VolumeInfo) -> BTreeMap<String, StoreEntryState> {
    let _phase = Phase::new("store_entry_manifest");
    read_store_entry_manifest(volume)
}

pub(crate) fn assert_store_entries_preserved(
    before: &BTreeMap<String, StoreEntryState>,
    after: &BTreeMap<String, StoreEntryState>,
    layer_name: &str,
    context: &str,
) {
    for (name, expected) in before {
        let actual = after.get(name).unwrap_or_else(|| {
            panic!(
                "{context}; additive update of {layer_name} volume must retain old store entry '{name}'"
            )
        });
        assert_eq!(
            actual, expected,
            "{context}; additive update of {layer_name} volume must not change old store entry '{name}'"
        );
    }
}

pub(crate) fn snapshot_volume_for_mutation(volume: &VolumeInfo) -> VolumeMutationSnapshot {
    let _phase = Phase::new(format!("snapshot_volume/{}", volume.name));
    let store_entries = store_entry_manifest(volume);
    let db_dump = {
        let _dump_phase = Phase::new("dump_validity_db");
        dump_validity_db(volume)
    };
    VolumeMutationSnapshot {
        store_entries,
        validity_db_dump_sha256: sha256_hex(&db_dump),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct VolumeVerificationKey {
    volume_name: String,
    created_at: String,
    mountpoint: PathBuf,
    mutation_digest: String,
}

struct VerificationMemo {
    verified_paths: BTreeMap<VolumeVerificationKey, BTreeSet<String>>,
    container_verification_runs: usize,
}

static VERIFICATION_MEMO: OnceLock<Mutex<VerificationMemo>> = OnceLock::new();

fn verification_memo() -> MutexGuard<'static, VerificationMemo> {
    VERIFICATION_MEMO
        .get_or_init(|| {
            Mutex::new(VerificationMemo {
                verified_paths: BTreeMap::new(),
                container_verification_runs: 0,
            })
        })
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn verification_container_runs() -> usize {
    verification_memo().container_verification_runs
}

fn update_digest_str(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_le_bytes());
    hasher.update(value.as_bytes());
}

fn volume_mutation_digest(volume: &VolumeInfo) -> String {
    let entries = read_store_entry_manifest(volume);
    let db_dump = dump_validity_db(volume);
    let mut hasher = Sha256::new();
    hasher.update(entries.len().to_le_bytes());
    for (name, entry) in &entries {
        update_digest_str(&mut hasher, name);
        update_digest_str(&mut hasher, entry.file_type);
        hasher.update(entry.len.to_le_bytes());
        hasher.update(entry.mode.to_le_bytes());
        match entry.modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => {
                hasher.update([0]);
                hasher.update(duration.as_secs().to_le_bytes());
                hasher.update(duration.subsec_nanos().to_le_bytes());
            }
            Err(error) => {
                let duration = error.duration();
                hasher.update([1]);
                hasher.update(duration.as_secs().to_le_bytes());
                hasher.update(duration.subsec_nanos().to_le_bytes());
            }
        }
    }
    hasher.update(db_dump.len().to_le_bytes());
    hasher.update(&db_dump);
    hex_encode(&hasher.finalize())
}

fn volume_verification_key(volume: &VolumeInfo) -> VolumeVerificationKey {
    VolumeVerificationKey {
        volume_name: volume.name.clone(),
        created_at: volume.created_at.clone(),
        mountpoint: volume.mountpoint.clone(),
        mutation_digest: volume_mutation_digest(volume),
    }
}

fn unverified_volume_paths<'a>(key: &VolumeVerificationKey, paths: &[&'a str]) -> Vec<&'a str> {
    let memo = verification_memo();
    match memo.verified_paths.get(key) {
        Some(verified) => paths
            .iter()
            .copied()
            .filter(|store_path| !verified.contains(*store_path))
            .collect(),
        None => paths.to_vec(),
    }
}

fn remember_volume_verification(key: VolumeVerificationKey, paths: &[&str]) {
    let mut memo = verification_memo();
    memo.verified_paths
        .entry(key)
        .or_default()
        .extend(paths.iter().map(|store_path| (*store_path).to_owned()));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerificationPolicy {
    Memoized,
    Fresh,
}

pub(crate) fn all_layer_store_paths(fixture: &EvaluatedFixture) -> Vec<&str> {
    let mut paths = required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX);
    paths.extend(required_layer_store_paths(fixture, BINARIES_LAYER_INDEX));
    paths
}

pub(crate) fn store_path_basename(path: &str) -> &str {
    path.strip_prefix("/nix/store/")
        .unwrap_or_else(|| panic!("expected Nix store path under /nix/store/; actual: {path:?}"))
}

pub(crate) fn store_entry_package_name(entry_name: &str) -> Option<&str> {
    let name = entry_name.strip_suffix(".drv").unwrap_or(entry_name);
    name.split_once('-').map(|(_, package_name)| package_name)
}

fn assert_store_paths_in_volume(
    volume: &VolumeInfo,
    volume_name: &str,
    paths: &[&str],
    context: &str,
) {
    let _phase = Phase::new(format!("store_path_checks/{volume_name}"));
    for store_path in paths {
        let relative = store_path.strip_prefix("/nix/").unwrap_or_else(|| {
            panic!("{context}; expected store path under /nix; actual: {store_path:?}")
        });
        let host_path = volume.mountpoint.join(relative);
        assert!(
            host_path.exists(),
            "{context}; layer volume '{volume_name}' should contain store path '{store_path}' at '{}'; actual: missing",
            host_path.display()
        );
    }
}

fn verify_volume_store_paths(
    workspace: &TestWorkspace,
    volume: &VolumeInfo,
    paths: &[&str],
    context: &str,
    policy: VerificationPolicy,
) {
    let key = volume_verification_key(volume);
    let paths_to_verify = match policy {
        VerificationPolicy::Memoized => unverified_volume_paths(&key, paths),
        VerificationPolicy::Fresh => paths.to_vec(),
    };
    if paths_to_verify.is_empty() {
        return;
    }
    let _phase = Phase::new(format!("store_verify/{}", volume.name));
    let root = workspace.root.join(unique_name(&format!(
        "nix-moat-store-verify-{}",
        volume.name
    )));
    let root_db = root.join("nix/var/nix/db");
    fs::create_dir_all(&root_db).unwrap_or_else(|error| {
        panic!(
            "{context}; cannot create temporary verification store root '{}': {error}",
            root_db.display()
        )
    });
    let link = root.join("nix/store");
    symlink(volume.mountpoint.join("store"), &link).unwrap_or_else(|error| {
        panic!(
            "{context}; cannot link verification store root '{}' to volume store '{}': {error}",
            link.display(),
            volume.mountpoint.join("store").display()
        )
    });
    let volume_db = volume.mountpoint.join("var/nix/db");
    for file in VALIDITY_DB_SNAPSHOT_FILES {
        let source = volume_db.join(file);
        if source.exists() {
            fs::copy(&source, root_db.join(file)).unwrap_or_else(|error| {
                panic!(
                    "{context}; cannot copy validity database file '{}' for verification: {error}",
                    source.display()
                )
            });
        }
    }
    let store_uri = format!("local?root={}", path_text(&root));
    let mut args: Vec<OsString> = vec![
        "store".into(),
        "verify".into(),
        "--store".into(),
        store_uri.into(),
        "--no-trust".into(),
    ];
    args.extend(paths_to_verify.iter().map(|path| OsString::from(*path)));
    let output = Command::new("nix")
        .args(&args)
        .env("NIX_IGNORE_SYMLINK_STORE", "1")
        .stdin(Stdio::null())
        .output();
    let _ = fs::remove_dir_all(&root);
    let output = output.unwrap_or_else(|error| {
        panic!(
            "{context}; failed to run host 'nix store verify' for volume '{}': {error}",
            volume.name
        )
    });
    let arg_texts: Vec<String> = args
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    assert_success(
        &output,
        &format!(
            "{context}; `nix {}` verifying volume '{}'",
            arg_texts.join(" "),
            volume.name
        ),
    );
    verification_memo().container_verification_runs += 1;
    remember_volume_verification(key, paths);
}

pub(crate) fn assert_volume_store_contents_fresh(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    volume_name: &str,
    paths: &[&str],
    context: &str,
) -> VolumeInfo {
    assert_volume_store_contents_with_policy(
        workspace,
        fixture,
        volume_name,
        paths,
        context,
        VerificationPolicy::Fresh,
    )
}

fn assert_volume_store_contents_with_policy(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    volume_name: &str,
    paths: &[&str],
    context: &str,
    policy: VerificationPolicy,
) -> VolumeInfo {
    let volume = match policy {
        VerificationPolicy::Memoized => inspect_volume(workspace, volume_name),
        VerificationPolicy::Fresh => inspect_volume_untraced(workspace, volume_name),
    }
    .unwrap_or_else(|| panic!("{context}; volume '{volume_name}' should exist"));
    assert_inspected_volume_contents(workspace, fixture, &volume, paths, context, policy);
    volume
}

fn layer_index_for_volume(volume_name: &str) -> Option<usize> {
    LAYERS.iter().position(|spec| spec.volume == volume_name)
}

fn assert_inspected_volume_contents(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    volume: &VolumeInfo,
    paths: &[&str],
    context: &str,
    policy: VerificationPolicy,
) {
    let volume_name = volume.name.as_str();
    let _phase = Phase::new(format!("check_volume/{volume_name}"));
    assert_store_paths_in_volume(volume, volume_name, paths, context);
    let validity_db = validity_db_path(volume);
    assert!(
        validity_db.is_file(),
        "{context}; volume '{volume_name}' should include the Nix store validity database at '{}'; actual: missing",
        validity_db.display()
    );
    if let Some(layer_index) = layer_index_for_volume(volume_name)
        && LAYERS[layer_index].kind == LayerKind::Binaries
    {
        validate_clean_binaries_layout(volume, fixture, context)
            .unwrap_or_else(|reason| panic!("{reason}"));
        validate_binaries_validity_db(volume, fixture, context)
            .unwrap_or_else(|reason| panic!("{reason}"));
    }
    verify_volume_store_paths(workspace, volume, paths, context, policy);
}

fn inspect_validated_layer_volume(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    layer_index: usize,
    context: &str,
) -> VolumeInfo {
    let spec = &LAYERS[layer_index];
    let _phase = Phase::new(format!("check_layer/{}", spec.name));
    let existing = inspect_volume(workspace, spec.volume).unwrap_or_else(|| {
        panic!(
            "{context}; {} layer volume '{}' should exist after bootstrap",
            spec.name, spec.volume
        )
    });
    validate_layer_volume_structure(&existing, fixture, layer_index, context, "layer")
        .unwrap_or_else(|reason| panic!("{reason}"));
    existing
}

pub(crate) fn assert_layer_volume_contents(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    layer_index: usize,
    context: &str,
) -> VolumeInfo {
    let existing = inspect_validated_layer_volume(workspace, fixture, layer_index, context);
    let paths = required_layer_store_paths(fixture, layer_index);
    assert_inspected_volume_contents(
        workspace,
        fixture,
        &existing,
        &paths,
        context,
        VerificationPolicy::Memoized,
    );
    existing
}

pub(crate) fn warm_base_volume_baselines(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    context: &str,
) -> Option<BaseVolumeBaselines> {
    let _phase = Phase::new("warm_base_preflight");
    let mut volumes = Vec::with_capacity(LAYERS.len());
    for (index, spec) in LAYERS.iter().enumerate() {
        let Some(volume) = inspect_volume_untraced(workspace, spec.volume) else {
            report_warm_preflight_fallback(&format!(
                "{context}; {} base volume '{}' is missing",
                spec.name, spec.volume
            ));
            return None;
        };
        if let Err(reason) =
            validate_layer_volume_structure(&volume, fixture, index, context, "base")
        {
            report_warm_preflight_fallback(&reason);
            return None;
        }
        volumes.push(volume);
    }
    let mut volumes = volumes.into_iter();
    let dependency = VolumeBaseline::capture(volumes.next().unwrap_or_else(|| {
        panic!("{context}; warm preflight should have inspected the dependency base volume")
    }));
    let binaries = VolumeBaseline::capture(volumes.next().unwrap_or_else(|| {
        panic!("{context}; warm preflight should have inspected the binaries base volume")
    }));
    Some(BaseVolumeBaselines {
        dependency,
        binaries,
    })
}

fn report_warm_preflight_fallback(reason: &str) {
    eprintln!(
        "nix-moat e2e warm preflight unavailable; falling back to full bootstrap validation: {reason}"
    );
}

pub(crate) fn bootstrap_layers_with_validation(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    context: &str,
) -> Vec<VolumeInfo> {
    let _phase = Phase::new("bootstrap_layers");
    let states: Vec<Option<VolumeInfo>> = LAYERS
        .iter()
        .map(|spec| inspect_volume(workspace, spec.volume))
        .collect();
    let expected = expected_outcomes(fixture, &states);
    mark_stale_sentinels(&states, &expected);
    bootstrap_and_check_layers(workspace, fixture, &expected, &states, context).into_volumes()
}

fn reuse_layer_expectations(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    context: &str,
) -> (Vec<Option<VolumeInfo>>, Vec<BootstrapOutcome>) {
    let states: Vec<Option<VolumeInfo>> = LAYERS
        .iter()
        .map(|spec| inspect_volume(workspace, spec.volume))
        .collect();
    let mut expected = Vec::with_capacity(LAYERS.len());
    for (index, spec) in LAYERS.iter().enumerate() {
        let volume = states[index].as_ref().unwrap_or_else(|| {
            panic!(
                "{context}; {} layer volume '{}' should exist before reuse check",
                spec.name, spec.volume
            )
        });
        let required = required_layer_store_paths(fixture, index);
        let missing = missing_store_paths(volume, &required);
        assert!(
            missing.is_empty(),
            "{context}; {} layer volume '{}' should contain every required own-layer store path before reuse check; missing: {missing:?}",
            spec.name,
            spec.volume
        );
        if spec.kind == LayerKind::Binaries {
            let expected_key = fixture.required_layer_key(index);
            assert_eq!(
                volume.label.as_deref(),
                Some(expected_key),
                "{context}; {} layer volume '{}' should carry matching key label '{LAYER_KEY_LABEL}'; actual label: {:?}",
                spec.name,
                spec.volume,
                volume.label
            );
        }
        validate_layer_volume_structure(volume, fixture, index, context, "reused")
            .unwrap_or_else(|reason| panic!("{reason}"));
        expected.push(BootstrapOutcome::Reused);
    }
    (states, expected)
}

pub(crate) fn reuse_layers_without_work(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    context: &str,
) -> Vec<VolumeInfo> {
    let _phase = Phase::new("reuse_layers");
    let (states, expected) = reuse_layer_expectations(workspace, fixture, context);
    bootstrap_and_check_layers(workspace, fixture, &expected, &states, context).into_volumes()
}

pub(crate) fn reuse_layers_without_work_without_snapshots_or_verification(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    context: &str,
) -> Vec<VolumeInfo> {
    let _phase = Phase::new("reuse_layers");
    let (states, expected) = reuse_layer_expectations(workspace, fixture, context);
    assert_layer_collection_lengths(&expected, &states, context);
    let mut layers: Vec<LayerEvidence> = Vec::with_capacity(LAYERS.len());
    for index in 0..LAYERS.len() {
        bootstrap_layer(workspace, fixture, index, expected[index], context);
        let volume = inspect_validated_layer_volume(workspace, fixture, index, context);
        assert_dependency_label_unchanged(index, &volume, &states, &expected, context);
        assert_reused_volume_identity(index, &volume, &states, &expected, context);
        layers.push(LayerEvidence {
            volume,
            snapshot: None,
        });
    }
    LayerBootstrapEvidence { layers }.into_volumes()
}

fn assert_layer_collection_lengths(
    expected: &[BootstrapOutcome],
    initial_volumes: &[Option<VolumeInfo>],
    context: &str,
) {
    let layer_count = LAYERS.len();
    assert_eq!(
        expected.len(),
        layer_count,
        "{context}; expected outcome count should match layer count; expected: {layer_count}; actual: {}",
        expected.len()
    );
    assert_eq!(
        initial_volumes.len(),
        layer_count,
        "{context}; initial volume count should match layer count; expected: {layer_count}; actual: {}",
        initial_volumes.len()
    );
}

fn bootstrap_layer(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    index: usize,
    expected_outcome: BootstrapOutcome,
    context: &str,
) {
    let spec = &LAYERS[index];
    workspace.reset_podman_log();
    let outcome = match spec.kind {
        LayerKind::Dependencies => bootstrap_dependency(workspace, fixture),
        LayerKind::Binaries => bootstrap_binaries(workspace, fixture),
    };
    assert_eq!(
        outcome, expected_outcome,
        "{context}; {} layer bootstrap outcome; expected: {:?}; actual: {:?}",
        spec.name, expected_outcome, outcome
    );
    if expected_outcome == BootstrapOutcome::Reused {
        assert_reuse_without_layer_work(
            workspace,
            &format!(
                "{context}; reusing {} layer must not recreate, replace, or rewarm its volume",
                spec.name
            ),
        );
    }
    assert_binaries_rebuild_avoids_export(workspace, spec, expected_outcome, context);
}

pub(crate) fn bootstrap_and_check_layers(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    expected: &[BootstrapOutcome],
    initial_volumes: &[Option<VolumeInfo>],
    context: &str,
) -> LayerBootstrapEvidence {
    let layer_count = LAYERS.len();
    assert_layer_collection_lengths(expected, initial_volumes, context);
    let pre_baselines = pre_bootstrap_baselines(expected, initial_volumes);
    let mut layers: Vec<LayerEvidence> = Vec::with_capacity(layer_count);

    for index in 0..layer_count {
        let spec = &LAYERS[index];
        bootstrap_layer(workspace, fixture, index, expected[index], context);
        let volume = assert_layer_volume_contents(workspace, fixture, index, context);
        assert_dependency_label_unchanged(index, &volume, initial_volumes, expected, context);
        let after_snapshot = assert_layer_outcome_preserved(
            index,
            &volume,
            expected[index],
            pre_baselines[index].as_ref(),
            initial_volumes[index].as_ref(),
            context,
        );
        if spec.kind == LayerKind::Binaries && expected[index] == BootstrapOutcome::Rebuilt {
            assert_earlier_layers_unmutated(workspace, index, &layers, spec.name, context);
        }
        let needs_baseline = index + 1 < layer_count;
        let snapshot = after_snapshot.or_else(|| {
            if needs_baseline {
                Some(snapshot_volume_for_mutation(&volume))
            } else {
                None
            }
        });
        layers.push(LayerEvidence { volume, snapshot });
    }
    LayerBootstrapEvidence { layers }
}

fn assert_binaries_rebuild_avoids_export(
    workspace: &TestWorkspace,
    spec: &LayerSpec,
    expected: BootstrapOutcome,
    context: &str,
) {
    if spec.kind != LayerKind::Binaries || expected != BootstrapOutcome::Rebuilt {
        return;
    }
    let podman_log = workspace.podman_log();
    for forbidden in ["volume export ", "volume import "] {
        assert!(
            !podman_log.lines().any(|line| line.starts_with(forbidden)),
            "{context}; rebuilding {} layer should materialize its clean delta directly from temporary FUSE warming volumes instead of using Podman volume export/import; unexpected invocation starting with {forbidden:?}; podman log: {podman_log:?}",
            spec.name
        );
    }
}

fn assert_reused_volume_identity(
    index: usize,
    volume: &VolumeInfo,
    initial_volumes: &[Option<VolumeInfo>],
    expected: &[BootstrapOutcome],
    context: &str,
) {
    if expected[index] != BootstrapOutcome::Reused {
        return;
    }
    let initial = initial_volumes[index].as_ref().unwrap_or_else(|| {
        panic!(
            "{context}; reused {} layer should have existed before bootstrap",
            LAYERS[index].name
        )
    });
    assert_volume_identity_preserved(
        initial,
        volume,
        &format!("reusing {} volume", LAYERS[index].name),
        context,
    );
}

fn pre_bootstrap_baselines(
    expected: &[BootstrapOutcome],
    initial_volumes: &[Option<VolumeInfo>],
) -> Vec<Option<VolumeBaseline>> {
    (0..LAYERS.len())
        .map(|index| {
            if matches!(
                expected[index],
                BootstrapOutcome::Reused | BootstrapOutcome::Updated
            ) {
                initial_volumes[index].clone().map(VolumeBaseline::capture)
            } else {
                None
            }
        })
        .collect()
}

fn assert_dependency_label_unchanged(
    index: usize,
    volume: &VolumeInfo,
    initial_volumes: &[Option<VolumeInfo>],
    expected: &[BootstrapOutcome],
    context: &str,
) {
    let spec = &LAYERS[index];
    if spec.kind != LayerKind::Dependencies {
        return;
    }
    if expected[index] == BootstrapOutcome::Created {
        assert_eq!(
            volume.label, None,
            "{context}; newly created {} dependency volume '{}' must not carry a layer key label; actual label: {:?}",
            spec.name, spec.volume, volume.label
        );
    }
    if let Some(initial) = initial_volumes[index].as_ref() {
        assert_eq!(
            volume.label, initial.label,
            "{context}; dependency volume '{}' label must not be added or changed by bootstrap; before: {:?}; after: {:?}",
            spec.volume, initial.label, volume.label
        );
    }
}

fn assert_layer_outcome_preserved(
    index: usize,
    volume: &VolumeInfo,
    outcome: BootstrapOutcome,
    before: Option<&VolumeBaseline>,
    initial: Option<&VolumeInfo>,
    context: &str,
) -> Option<VolumeMutationSnapshot> {
    let spec = &LAYERS[index];
    match outcome {
        BootstrapOutcome::Rebuilt => {
            if let Some(old) = initial {
                assert_stale_volume_replaced(old, volume, spec.name);
            }
            None
        }
        BootstrapOutcome::Reused => Some(assert_reused_layer_unmutated(
            volume, before, spec.name, context,
        )),
        BootstrapOutcome::Updated => {
            let before = before.unwrap_or_else(|| {
                panic!(
                    "{context}; updated {} layer should have existed before bootstrap with a snapshot baseline",
                    spec.name
                )
            });
            assert_eq!(
                volume.created_at, before.volume.created_at,
                "{context}; additive update of {} volume must not recreate it; old CreatedAt: {}, new CreatedAt: {}",
                spec.name, before.volume.created_at, volume.created_at
            );
            let after_entries = store_entry_manifest(volume);
            assert_store_entries_preserved(
                &before.snapshot.store_entries,
                &after_entries,
                spec.name,
                context,
            );
            None
        }
        BootstrapOutcome::Created => {
            assert!(
                initial.is_none(),
                "{context}; {} layer should have been missing before being created",
                spec.name
            );
            None
        }
    }
}

fn assert_reused_layer_unmutated(
    volume: &VolumeInfo,
    before: Option<&VolumeBaseline>,
    layer_name: &str,
    context: &str,
) -> VolumeMutationSnapshot {
    let before = before.unwrap_or_else(|| {
        panic!(
            "{context}; reused {layer_name} layer should have existed before bootstrap with a snapshot baseline"
        )
    });
    let observed = VolumeBaseline {
        volume: volume.clone(),
        snapshot: snapshot_volume_for_mutation(volume),
    };
    assert_volume_baseline_preserved(
        before,
        &observed,
        &format!("reusing {layer_name} layer"),
        context,
    );
    observed.snapshot
}

fn assert_earlier_layers_unmutated(
    workspace: &TestWorkspace,
    rebuilt_index: usize,
    earlier_layers: &[LayerEvidence],
    rebuilt_name: &str,
    context: &str,
) {
    for earlier_index in 0..rebuilt_index {
        let spec = &LAYERS[earlier_index];
        let earlier_name = spec.name;
        let earlier = &earlier_layers[earlier_index];
        let earlier_snapshot = earlier.snapshot.as_ref().unwrap_or_else(|| {
            panic!(
                "{context}; earlier {earlier_name} layer should have a baseline before verifying {rebuilt_name}"
            )
        });
        let baseline = VolumeBaseline {
            volume: earlier.volume.clone(),
            snapshot: earlier_snapshot.clone(),
        };
        let earlier_context = format!(
            "{context}; rebuilding {rebuilt_name} layer must not mutate {earlier_name} layer"
        );
        let observed = inspect_volume(workspace, spec.volume).unwrap_or_else(|| {
            panic!(
                "{earlier_context}; {earlier_name} layer volume '{}' should exist after bootstrap",
                spec.volume
            )
        });
        let observed = VolumeBaseline::capture(observed);
        assert_earlier_layer_matches_baseline(&baseline, &observed, &earlier_context);
    }
}

fn assert_earlier_layer_matches_baseline(
    baseline: &VolumeBaseline,
    observed: &VolumeBaseline,
    context: &str,
) {
    assert_volume_baseline_preserved(baseline, observed, "earlier volume", context);
}

fn bootstrap_dependency(workspace: &TestWorkspace, fixture: &EvaluatedFixture) -> BootstrapOutcome {
    try_bootstrap_dependency(workspace, fixture).unwrap_or_else(|failure| panic!("{failure}"))
}

fn bootstrap_binaries(workspace: &TestWorkspace, fixture: &EvaluatedFixture) -> BootstrapOutcome {
    try_bootstrap_binaries(workspace, fixture).unwrap_or_else(|failure| panic!("{failure}"))
}

pub(crate) fn ensure_pinned_image(workspace: &TestWorkspace, fixture: &EvaluatedFixture) -> String {
    let _phase = Phase::new("ensure_pinned_image");
    if podman_image_loaded(workspace, &fixture.image_ref) {
        return loaded_image_reference(workspace, &fixture.image_ref);
    }
    let image_path = build_package_image(&workspace.project, IMAGE_PACKAGE_ATTR);
    load_image_package(workspace, &fixture.image_ref, &image_path)
}

fn package_build_command(project: &Path, attributes: &[&str]) -> Command {
    let mut command = Command::new("nix");
    command.current_dir(project).args([
        "build",
        "--no-link",
        "--print-out-paths",
        "--no-write-lock-file",
    ]);
    command.args(attributes);
    command
}

pub(crate) fn build_package_image(project: &Path, attribute: &str) -> String {
    let _phase = Phase::new(format!("build_package/{attribute}"));
    let mut command = package_build_command(project, &[attribute]);
    let output = run_ok(
        &mut command,
        &format!(
            "package '{attribute}' should build; a cold build requires network access or configured substituters"
        ),
    );
    let path = output_text(&output.stdout).trim().to_owned();
    assert!(
        !path.is_empty() && PathBuf::from(&path).is_file(),
        "built package '{attribute}' should be a file; expected: existing file path; actual: {path:?}"
    );
    path
}

pub(crate) fn build_package_images<const N: usize>(
    project: &Path,
    attributes: [&str; N],
) -> [String; N] {
    let _phase = Phase::new("build_packages");
    let attribute_list = attributes
        .iter()
        .map(|attribute| format!("'{attribute}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut command = package_build_command(project, &attributes);
    let context = format!(
        "packages {attribute_list} should build; a cold build requires network access or configured substituters"
    );
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{context}; failed to spawn command: {error}"));
    if !output.status.success() {
        // A batched Nix build reports only the group, losing the per-attribute
        // build context and file-path diagnostics from `build_package_image`.
        // Fall back to individual builds in submission order on the failure
        // path only, so success stays a single multi-attribute build.
        eprintln!(
            "nix-moat e2e multi-attribute package build failed; falling back to per-attribute builds: status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        );
        return std::array::from_fn(|index| build_package_image(project, attributes[index]));
    }
    let stdout = output_text(&output.stdout);
    let paths = stdout
        .lines()
        .map(str::trim)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(
        paths.len(),
        N,
        "multi-attribute package build should print one output path per package; input: packages {attribute_list}; expected: {N} output paths in installable order; actual stdout: {stdout:?}"
    );
    let paths: [String; N] = paths.try_into().unwrap_or_else(|actual: Vec<String>| {
        panic!(
            "multi-attribute package build should map one output path per package; expected: {N} output paths in installable order; actual paths: {actual:?}"
        )
    });
    for (attribute, path) in attributes.iter().zip(&paths) {
        assert!(
            PathBuf::from(path).is_file(),
            "built package '{attribute}' should be a file; expected: existing file path; actual: {path:?}"
        );
    }
    paths
}

pub(crate) fn load_image_package(
    workspace: &TestWorkspace,
    canonical_ref: &str,
    image_path: &str,
) -> String {
    load_image_package_with(workspace, canonical_ref, image_path, false)
}

pub(crate) fn load_image_package_untraced(
    workspace: &TestWorkspace,
    canonical_ref: &str,
    image_path: &str,
) -> String {
    load_image_package_with(workspace, canonical_ref, image_path, true)
}

fn load_image_package_with(
    workspace: &TestWorkspace,
    canonical_ref: &str,
    image_path: &str,
    untraced: bool,
) -> String {
    let _phase = Phase::new("load_image");
    workspace.track_image_for_cleanup(canonical_ref);
    let context = format!(
        "pinned fixture moat image '{canonical_ref}' should load into Podman from '{image_path}'"
    );
    if untraced {
        workspace.raw_podman_ok(&["load", "-i", image_path], &context);
    } else {
        workspace.podman_ok(&["load", "-i", image_path], &context);
    }
    let loaded = loaded_image_reference(workspace, canonical_ref);
    assert!(
        podman_image_loaded(workspace, canonical_ref),
        "pinned fixture moat image '{canonical_ref}' should be loaded after `podman load -i '{image_path}'`; expected: loaded reference, actual: loaded reference '{loaded}'"
    );
    loaded
}

pub(crate) fn podman_image_exists(workspace: &TestWorkspace, reference: &str) -> bool {
    // Invoke Podman directly rather than through the logging wrapper so
    // image-presence checks do not perturb observed invocation logs.
    run_quiet_podman(workspace.real_podman(), &["image", "exists", reference])
        .is_some_and(|status| status.success())
}

fn podman_image_loaded(workspace: &TestWorkspace, canonical_ref: &str) -> bool {
    podman_image_exists(workspace, canonical_ref)
        || podman_image_exists(workspace, &format!("localhost/{canonical_ref}"))
}

fn loaded_image_reference(workspace: &TestWorkspace, canonical_ref: &str) -> String {
    if podman_image_exists(workspace, canonical_ref) {
        canonical_ref.to_owned()
    } else {
        let local_ref = format!("localhost/{canonical_ref}");
        assert!(
            podman_image_exists(workspace, &local_ref),
            "pinned fixture moat image should be loaded in Podman; expected reference: '{canonical_ref}' or '{local_ref}'; actual: neither is loaded"
        );
        local_ref
    }
}

pub(crate) fn remove_volume(workspace: &TestWorkspace, volume: &str, context: &str) {
    workspace.podman_ok(&["volume", "rm", volume], context);
}

fn create_labeled_volume(
    workspace: &TestWorkspace,
    layer_index: usize,
    label: &str,
    context: &str,
) -> VolumeInfo {
    let spec = &LAYERS[layer_index];
    remove_volume(
        workspace,
        spec.volume,
        &format!(
            "{} layer volume should be removable before {context}",
            spec.name
        ),
    );
    workspace.podman_ok(
        &["volume", "create", "--label", label, spec.volume],
        &format!(
            "{} layer volume should be creatable for {context}",
            spec.name
        ),
    );
    inspect_volume(workspace, spec.volume).unwrap_or_else(|| {
        panic!(
            "{} layer volume '{}' should exist after creation for {context}",
            spec.name, spec.volume
        )
    })
}

pub(crate) fn create_stale_labeled_volume(
    workspace: &TestWorkspace,
    layer_index: usize,
) -> VolumeInfo {
    let stale_label = format!(
        "{LAYER_KEY_LABEL}=stale-{}-{}",
        LAYERS[layer_index].name,
        unique_name("label")
    );
    create_labeled_volume(workspace, layer_index, &stale_label, "stale-label scenario")
}

pub(crate) fn create_matching_labeled_volume(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
    layer_index: usize,
) -> VolumeInfo {
    let key = fixture.required_layer_key(layer_index);
    let label = format!("{LAYER_KEY_LABEL}={key}");
    create_labeled_volume(
        workspace,
        layer_index,
        &label,
        "missing-required-paths scenario",
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::time::UNIX_EPOCH;

    use super::{
        HostStoreStateSnapshot, StoreEntryState, VolumeBaseline, VolumeBaselineChange, VolumeInfo,
        VolumeMutationSnapshot, volume_baseline_change,
    };

    struct TempHostStore {
        root: PathBuf,
    }

    impl TempHostStore {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("nix-moat-test-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            for relative in [
                "nix/store/.links",
                "nix/var/nix/db",
                "nix/var/nix/profiles/per-user",
                "nix/var/nix/temproots",
                "nix/var/nix/gcroots/per-user",
            ] {
                fs::create_dir_all(root.join(relative)).unwrap_or_else(|error| {
                    panic!(
                        "failed to create temporary host store directory '{}': {error}",
                        root.join(relative).display()
                    )
                });
            }
            fs::write(root.join("nix/var/nix/db/db.sqlite"), b"validity database")
                .expect("temporary host validity database should be writable");
            fs::write(root.join("nix/var/nix/db/schema"), b"10")
                .expect("temporary host validity database schema should be writable");
            fs::write(root.join("nix/var/nix/db/db.sqlite-wal"), b"wal")
                .expect("temporary host validity database WAL should be writable");
            fs::write(root.join("nix/var/nix/db/db.sqlite-shm"), b"shm")
                .expect("temporary host validity database SHM should be writable");
            fs::write(root.join("nix/var/nix/temproots/1234"), b"temp root")
                .expect("temporary host temp root should be writable");
            Self { root }
        }
    }

    impl Drop for TempHostStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn host_store_snapshot_ignores_daemon_owned_volatile_state() {
        let store = TempHostStore::new("host-store-snapshot-volatile");
        let before = HostStoreStateSnapshot::capture_at(&store.root);

        let _ = fs::remove_file(store.root.join("nix/var/nix/db/db.sqlite-shm"));
        fs::write(
            store.root.join("nix/var/nix/db/db.sqlite-shm"),
            b"recreated shared memory",
        )
        .expect("temporary host validity database SHM should be recreatable");
        fs::write(
            store.root.join("nix/var/nix/db/db.sqlite-wal"),
            b"updated write ahead log",
        )
        .expect("temporary host validity database WAL should be writable");
        fs::write(store.root.join("nix/var/nix/db/big-lock"), b"")
            .expect("temporary host validity database lock should be writable");
        let _ = fs::remove_file(store.root.join("nix/var/nix/temproots/1234"));
        fs::write(
            store.root.join("nix/var/nix/temproots/5678"),
            b"new temp root",
        )
        .expect("temporary host temp root should be creatable");

        let after = HostStoreStateSnapshot::capture_at(&store.root);
        assert_eq!(
            after,
            before,
            "input: daemon-owned volatile changes under host store root '{}'; expected: unchanged snapshot; actual before: {:?}; after: {:?}",
            store.root.display(),
            before.entries,
            after.entries
        );
    }

    #[test]
    fn host_store_snapshot_detects_stable_validity_database_changes() {
        let store = TempHostStore::new("host-store-snapshot-stable");
        let before = HostStoreStateSnapshot::capture_at(&store.root);
        fs::write(
            store.root.join("nix/var/nix/db/db.sqlite"),
            b"modified validity database",
        )
        .expect("temporary host validity database should be writable");
        let after = HostStoreStateSnapshot::capture_at(&store.root);
        assert_ne!(
            after,
            before,
            "input: stable host validity database change under host store root '{}'; expected: changed snapshot; actual before: {:?}; after: {:?}",
            store.root.display(),
            before.entries,
            after.entries
        );
    }

    fn baseline_volume(created_at: &str) -> VolumeInfo {
        VolumeInfo {
            name: "nix-moat-e2e-test-store-deps".to_owned(),
            label: None,
            created_at: created_at.to_owned(),
            mountpoint: PathBuf::from("/volumes/deps"),
        }
    }

    fn snapshot_with(store_len: u64, validity_db_sha256: &str) -> VolumeMutationSnapshot {
        let mut store_entries = BTreeMap::new();
        store_entries.insert(
            "abc123-dependency".to_owned(),
            StoreEntryState {
                file_type: "directory",
                len: store_len,
                mode: 0o755,
                modified: UNIX_EPOCH,
            },
        );
        VolumeMutationSnapshot {
            store_entries,
            validity_db_dump_sha256: validity_db_sha256.to_owned(),
        }
    }

    fn volume_baseline(
        created_at: &str,
        store_len: u64,
        validity_db_sha256: &str,
    ) -> VolumeBaseline {
        VolumeBaseline {
            volume: baseline_volume(created_at),
            snapshot: snapshot_with(store_len, validity_db_sha256),
        }
    }

    #[test]
    fn earlier_layer_matches_captured_baseline() {
        let baseline = volume_baseline("2026-01-01T00:00:00Z", 10, "db-sha-1");
        let observed = volume_baseline("2026-01-01T00:00:00Z", 10, "db-sha-1");
        let change = volume_baseline_change(&baseline, &observed);
        assert_eq!(
            change, None,
            "input: independently constructed unchanged deps layer baseline and observed state; expected: no baseline change; actual: {change:?}"
        );
    }

    #[test]
    fn earlier_layer_rejects_changed_identity() {
        let baseline = volume_baseline("2026-01-01T00:00:00Z", 10, "db-sha-1");
        let observed = volume_baseline("2026-01-02T00:00:00Z", 10, "db-sha-1");
        let expected = Some(VolumeBaselineChange::Recreated {
            old_created_at: "2026-01-01T00:00:00Z".to_owned(),
            new_created_at: "2026-01-02T00:00:00Z".to_owned(),
        });
        let change = volume_baseline_change(&baseline, &observed);
        assert_eq!(
            change, expected,
            "input: observed deps layer volume recreated with new CreatedAt; expected: {expected:?}; actual: {change:?}"
        );
    }

    #[test]
    fn earlier_layer_rejects_changed_store_entries() {
        let baseline = volume_baseline("2026-01-01T00:00:00Z", 10, "db-sha-1");
        let observed = volume_baseline("2026-01-01T00:00:00Z", 11, "db-sha-1");
        let expected = Some(VolumeBaselineChange::Mutated);
        let change = volume_baseline_change(&baseline, &observed);
        assert_eq!(
            change, expected,
            "input: observed deps layer store entry length changed; expected: {expected:?}; actual: {change:?}"
        );
    }

    #[test]
    fn earlier_layer_rejects_changed_validity_database() {
        let baseline = volume_baseline("2026-01-01T00:00:00Z", 10, "db-sha-1");
        let observed = volume_baseline("2026-01-01T00:00:00Z", 10, "db-sha-2");
        let expected = Some(VolumeBaselineChange::Mutated);
        let change = volume_baseline_change(&baseline, &observed);
        assert_eq!(
            change, expected,
            "input: observed deps layer validity database sha256 changed; expected: {expected:?}; actual: {change:?}"
        );
    }
}
