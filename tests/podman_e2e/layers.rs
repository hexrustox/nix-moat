//! Shared base Nix store volume descriptors, bootstrapping, additive
//! convergence, copy checks, and Nix store/validity-database verification.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use nix_moat::hex_encode;
use sha2::{Digest, Sha256};

use crate::fixture::EvaluatedFixture;
use crate::harness::{
    LAYER_KEY_LABEL, Phase, TestWorkspace, VolumeInfo, assert_reuse_without_layer_work,
    assert_success, find_executable_on_path, force_remove_temp_container, inspect_volume,
    inspect_volume_untraced, output_text, path_text, run_ok, run_quiet_podman, sha256_hex,
    shell_quote, unique_name,
};

pub(crate) const STALE_SENTINEL: &str = "e2e-stale-volume-sentinel";

pub(crate) const IMAGE_PACKAGE_ATTR: &str = ".#packages.x86_64-linux.image";

const HOST_STORE_ROOT: &str = "/nix";
const HOST_STORE_CONTAINER_MOUNT: &str = "/host-nix/nix";
const HOST_STORE_READ_ONLY_STORE_URL: &str = "local?root=/host-nix&read-only=true";
const HOST_STORE_NIX_CONFIG: &str = "extra-experimental-features = read-only-local-store\nextra-substituters = local?root=/host-nix&read-only=true&trusted=true";
pub(crate) const HOST_STORE_DISABLED_ENV: &str = "NIX_MOAT_E2E_DISABLE_HOST_STORE";
const BINARIES_WARMING_FAILURE_MARKER: &str = ".nix-moat-e2e-fail-binaries-warming";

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
struct HostStoreEntryState {
    file_type: &'static str,
    len: u64,
    mode: u32,
    inode: u64,
    modified: Option<SystemTime>,
    changed_seconds: i64,
    changed_nanos: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct HostStoreStateSnapshot {
    entries: BTreeMap<PathBuf, Option<HostStoreEntryState>>,
}

impl HostStoreStateSnapshot {
    fn capture() -> Self {
        Self::capture_at(Path::new("/"))
    }

    fn capture_at(root: &Path) -> Self {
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
    let mut paths = Vec::new();
    for index in 0..=layer_index {
        let layer = fixture.layer(index);
        paths.extend(layer.paths.iter().map(String::as_str));
        paths.push(layer.target.as_str());
    }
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
            LayerKind::Binaries => {
                let key = fixture.required_layer_key(index);
                match state {
                    Some(volume)
                        if volume.label.as_deref() == Some(key)
                            && missing_store_paths(volume, &required).is_empty() =>
                    {
                        BootstrapOutcome::Reused
                    }
                    _ => BootstrapOutcome::Rebuilt,
                }
            }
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

fn validity_db_path(volume: &VolumeInfo) -> PathBuf {
    volume.mountpoint.join("var/nix/db/db.sqlite")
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

fn dump_validity_db(volume: &VolumeInfo) -> Vec<u8> {
    let state_dir = volume.mountpoint.join("var/nix");
    let db_path = validity_db_path(volume);
    assert!(
        db_path.is_file(),
        "Nix validity database '{}' should exist before inspecting mutation state",
        db_path.display()
    );
    let output = Command::new("nix-store")
        .arg("--dump-db")
        .env("NIX_STATE_DIR", &state_dir)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "failed to dump Nix validity database '{}': {error}",
                db_path.display()
            )
        });
    assert_success(
        &output,
        &format!(
            "failed to dump Nix validity database '{}'",
            db_path.display()
        ),
    );
    output.stdout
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
    required_layer_store_paths(fixture, BINARIES_LAYER_INDEX)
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
    fixture: &EvaluatedFixture,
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
    let image_ref = ensure_pinned_image(workspace, fixture);
    let _phase = Phase::new(format!("store_verify/{}", volume.name));
    let volume_mount = format!("{}:/nix", volume.name);
    let mut args: Vec<OsString> = vec![
        "run".into(),
        "--rm".into(),
        "--volume".into(),
        volume_mount.into(),
        image_ref.as_str().into(),
        "nix".into(),
        "store".into(),
        "verify".into(),
        "--no-trust".into(),
    ];
    args.extend(paths_to_verify.iter().map(OsString::from));
    let arg_refs: Vec<&str> = args
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .unwrap_or_else(|| panic!("expected UTF-8 podman argument; actual: {argument:?}"))
        })
        .collect();
    let output = match policy {
        VerificationPolicy::Memoized => workspace.podman(&arg_refs),
        VerificationPolicy::Fresh => workspace.raw_podman(&arg_refs),
    };
    assert_success(
        &output,
        &format!("{context}; `podman {}`", arg_refs.join(" ")),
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
    verify_volume_store_paths(workspace, fixture, volume, paths, context, policy);
}

fn validate_layer_volume_structure(
    volume: &VolumeInfo,
    fixture: &EvaluatedFixture,
    layer_index: usize,
    context: &str,
    role: &str,
) -> Result<(), String> {
    let spec = &LAYERS[layer_index];
    if spec.kind == LayerKind::Binaries {
        let expected_key = fixture.required_layer_key(layer_index);
        if volume.label.as_deref() != Some(expected_key) {
            return Err(format!(
                "{context}; {} {role} volume '{}' does not carry the expected layer key label '{LAYER_KEY_LABEL}'; expected label: {expected_key:?}; actual label: {:?}",
                spec.name, spec.volume, volume.label
            ));
        }
    }
    let required = required_layer_store_paths(fixture, layer_index);
    let missing = missing_store_paths(volume, &required);
    if !missing.is_empty() {
        return Err(format!(
            "{context}; {} {role} volume '{}' is missing required store paths; expected all required paths present; actual missing paths: {missing:?}",
            spec.name, spec.volume
        ));
    }
    let validity_db = validity_db_path(volume);
    if !validity_db.is_file() {
        return Err(format!(
            "{context}; {} {role} volume '{}' is missing its Nix validity database at '{}'",
            spec.name,
            spec.volume,
            validity_db.display()
        ));
    }
    Ok(())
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
            "{context}; {} layer volume '{}' should contain every required store path before reuse check; missing: {missing:?}",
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
        let marker = bootstrap_layer(workspace, fixture, index, expected[index], &layers, context);
        let volume = inspect_validated_layer_volume(workspace, fixture, index, context);
        assert_dependency_label_unchanged(index, &volume, &states, &expected, context);
        if let Some(marker) = marker {
            marker.assert_copied_to(&volume, LAYERS[index].name, context);
        }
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
    completed_layers: &[LayerEvidence],
    context: &str,
) -> Option<CopyMarker> {
    let spec = &LAYERS[index];
    let marker =
        if expected_outcome == BootstrapOutcome::Rebuilt && spec.kind == LayerKind::Binaries {
            let source_volume = &completed_layers[DEPENDENCIES_LAYER_INDEX].volume;
            Some(CopyMarker::write(
                source_volume,
                LAYERS[DEPENDENCIES_LAYER_INDEX].name,
            ))
        } else {
            None
        };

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
                "{context}; reusing {} layer must not recreate, copy, or rewarm its volume",
                spec.name
            ),
        );
    }
    assert_binaries_rebuild_avoids_export(workspace, spec, expected_outcome, context);
    marker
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
        let marker = bootstrap_layer(workspace, fixture, index, expected[index], &layers, context);
        let volume = assert_layer_volume_contents(workspace, fixture, index, context);
        assert_dependency_label_unchanged(index, &volume, initial_volumes, expected, context);
        if let Some(marker) = marker {
            marker.assert_copied_to(&volume, spec.name, context);
        }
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
            "{context}; rebuilding {} layer should copy directly between volume mountpoints instead of using Podman volume export/import; unexpected invocation starting with {forbidden:?}; podman log: {podman_log:?}",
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

pub(crate) fn try_bootstrap_dependency(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) -> Result<BootstrapOutcome, String> {
    let spec = &LAYERS[DEPENDENCIES_LAYER_INDEX];
    let _phase = Phase::new(format!("bootstrap_layer/{}", spec.name));
    let state = inspect_volume(workspace, spec.volume);
    let required = required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX);
    if let Some(volume) = &state {
        if missing_store_paths(volume, &required).is_empty() {
            return Ok(BootstrapOutcome::Reused);
        }
        let image_ref = ensure_pinned_image(workspace, fixture);
        warm_layer(workspace, &image_ref, spec.volume, spec)?;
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
    warm_layer(workspace, &image_ref, spec.volume, spec)?;
    Ok(BootstrapOutcome::Created)
}

fn bootstrap_binaries(workspace: &TestWorkspace, fixture: &EvaluatedFixture) -> BootstrapOutcome {
    try_bootstrap_binaries(workspace, fixture).unwrap_or_else(|failure| panic!("{failure}"))
}

pub(crate) fn try_bootstrap_binaries(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) -> Result<BootstrapOutcome, String> {
    let spec = &LAYERS[BINARIES_LAYER_INDEX];
    let _phase = Phase::new(format!("bootstrap_layer/{}", spec.name));
    let state = inspect_volume(workspace, spec.volume);
    let key = fixture.required_layer_key(BINARIES_LAYER_INDEX);
    let required = required_layer_store_paths(fixture, BINARIES_LAYER_INDEX);
    if let Some(volume) = &state
        && volume.label.as_deref() == Some(key)
        && missing_store_paths(volume, &required).is_empty()
    {
        return Ok(BootstrapOutcome::Reused);
    }

    let image_ref = ensure_pinned_image(workspace, fixture);
    let staging = unique_name(&format!("{}-staging", spec.volume));
    workspace.track_temp_volume(&staging);
    let label = format!("{LAYER_KEY_LABEL}={key}");
    workspace.podman_ok(
        &["volume", "create", "--label", &label, &staging],
        &format!("staging {} layer volume should be creatable", spec.name),
    );
    let _ = copy_volume(workspace, LAYERS[DEPENDENCIES_LAYER_INDEX].volume, &staging);
    if let Err(failure) = warm_layer(workspace, &image_ref, &staging, spec) {
        let remove_output = workspace.podman(&["volume", "rm", "--force", &staging]);
        if !workspace.volume_exists(&staging) {
            workspace.untrack_temp_volume(&staging);
        }
        return Err(format!(
            "{failure}; removing failed {} staging volume '{staging}' status: {:?}, stderr: {:?}",
            spec.name,
            remove_output.status,
            output_text(&remove_output.stderr)
        ));
    }
    if state.is_some() {
        workspace.podman_ok(
            &["volume", "rm", spec.volume],
            &format!(
                "stale or incomplete {} layer volume should be removed",
                spec.name
            ),
        );
    }
    workspace.podman_ok(
        &["volume", "rename", &staging, spec.volume],
        &format!(
            "warmed {} layer volume should replace the base volume name",
            spec.name
        ),
    );
    Ok(BootstrapOutcome::Rebuilt)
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

fn host_store_substitution(workspace: &TestWorkspace, image_ref: &str) -> bool {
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

fn assert_host_store_mount_read_only(mounts: &[crate::harness::ContainerMount], container: &str) {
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

pub(crate) fn set_binaries_warming_failure_injection(project: &Path, enabled: bool) {
    let _phase = Phase::new(format!("set_binaries_warming_failure_injection/{enabled}"));
    let path = project.join(BINARIES_WARMING_FAILURE_MARKER);
    if enabled {
        fs::write(&path, b"enabled\n").unwrap_or_else(|error| {
            panic!("failed to write binaries warming failure marker {path:?}: {error}")
        });
    } else if path.exists() {
        fs::remove_file(&path).unwrap_or_else(|error| {
            panic!("failed to remove binaries warming failure marker {path:?}: {error}")
        });
    }
}

fn warm_layer(
    workspace: &TestWorkspace,
    image_ref: &str,
    volume: &str,
    spec: &LayerSpec,
) -> Result<(), String> {
    let _phase = Phase::new(format!("warm_layer/{}", spec.name));
    let container = unique_name(&format!("nix-moat-e2e-warm-{}", spec.name));
    workspace.track_temp_container(&container);

    let host_store_before = HostStoreStateSnapshot::capture();
    let host_store = host_store_substitution(workspace, image_ref);

    let project_text = path_text(&workspace.project);
    let volume_mount = format!("{volume}:/nix");
    let project_mount = format!("{project_text}:{project_text}:rw");
    let failure_injection = if spec.kind == LayerKind::Binaries {
        let marker = workspace.project.join(BINARIES_WARMING_FAILURE_MARKER);
        format!(
            "if [ -e {} ]; then echo 'intentional binaries warming failure' >&2; exit 1; fi\n",
            shell_quote(path_text(&marker))
        )
    } else {
        String::new()
    };
    let script = format!(
        "set -eu\n{failure_injection}nix flake archive --json . >/dev/null\nnix build --no-link --no-write-lock-file {}",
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
            assert_host_store_state_unchanged(&host_store_before, &host_store_after, spec, volume);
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
    assert_host_store_state_unchanged(&host_store_before, &host_store_after, spec, volume);

    if !output.status.success() {
        return Err(format!(
            "cannot warm {} layer in Podman volume '{volume}' from pinned moat image '{image_ref}': archiving fixture flake inputs and running `nix build {}` failed; warming a cold layer requires network access or configured substituters; status: {:?}; stdout: {:?}; stderr: {:?}; podman rm status: {:?}",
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

fn assert_host_store_state_unchanged(
    host_store_before: &HostStoreStateSnapshot,
    host_store_after: &HostStoreStateSnapshot,
    spec: &LayerSpec,
    volume: &str,
) {
    assert_eq!(
        host_store_after, host_store_before,
        "warming {} layer in Podman volume '{volume}' with optional read-only host-store substitution must not write the host Nix store or stable Nix state paths (daemon-owned volatile state such as 'db.sqlite-wal', 'db.sqlite-shm', and '/nix/var/nix/temproots' is excluded); host state before: {:?}; after: {:?}",
        spec.name, host_store_before.entries, host_store_after.entries
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyMechanism {
    Reflink,
    Normal,
}

impl CopyMechanism {
    fn name(self) -> &'static str {
        match self {
            Self::Reflink => "reflink",
            Self::Normal => "normal-copy",
        }
    }

    fn cp_flag(self) -> &'static str {
        match self {
            Self::Reflink => "--reflink=always",
            Self::Normal => "--reflink=never",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopyOutcome {
    pub(crate) mechanism: CopyMechanism,
    pub(crate) probe_supported: bool,
}

struct ReflinkProbe {
    supported: bool,
    diagnostics: String,
}

fn probe_reflink_support(destination_mountpoint: &Path, context: &str) -> ReflinkProbe {
    let probe_name = unique_name(".nix-moat-e2e-reflink-probe");
    let probe_source = destination_mountpoint.join(format!("{probe_name}-source"));
    let probe_target = destination_mountpoint.join(format!("{probe_name}-target"));
    let _source_guard = RemoveFileOnDrop::new(probe_source.clone());
    let _target_guard = RemoveFileOnDrop::new(probe_target.clone());
    fs::write(&probe_source, b"reflink probe\n").unwrap_or_else(|error| {
        panic!(
            "{context}; cannot write reflink probe file '{}' in destination volume mountpoint '{}': {error}",
            probe_source.display(),
            destination_mountpoint.display()
        )
    });
    let output = Command::new("cp")
        .args(["--reflink=always", "--"])
        .arg(&probe_source)
        .arg(&probe_target)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "{context}; cannot run `cp --reflink=always` to probe destination volume mountpoint '{}': {error}",
                destination_mountpoint.display()
            )
        });
    let diagnostics = format!(
        "reflink probe: `cp --reflink=always -- '{}' '{}'`; probe status: {:?}; probe stdout: {:?}; probe stderr: {:?}",
        probe_source.display(),
        probe_target.display(),
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr),
    );
    ReflinkProbe {
        supported: output.status.success(),
        diagnostics,
    }
}

fn volume_filesystem_device(volume: &VolumeInfo, role: &str, context: &str) -> u64 {
    fs::metadata(&volume.mountpoint)
        .unwrap_or_else(|error| {
            panic!(
                "{context}; cannot inspect {role} volume '{}' mountpoint '{}': {error}",
                volume.name,
                volume.mountpoint.display()
            )
        })
        .dev()
}

pub(crate) fn copy_volume(
    workspace: &TestWorkspace,
    source: &str,
    destination: &str,
) -> CopyOutcome {
    copy_volume_impl(workspace, source, destination, false)
}

pub(crate) fn copy_volume_with_injected_reflink_failure(
    workspace: &TestWorkspace,
    source: &str,
    destination: &str,
) -> CopyOutcome {
    copy_volume_impl(workspace, source, destination, true)
}

struct CopyPlan {
    source: String,
    destination: String,
    destination_mountpoint: PathBuf,
    source_root: PathBuf,
    destination_root: PathBuf,
    mechanism: CopyMechanism,
    probe_supported: bool,
    probe_diagnostics: String,
    context: String,
}

impl CopyPlan {
    fn outcome(&self, mechanism: CopyMechanism) -> CopyOutcome {
        report_copy_mechanism(&self.source, &self.destination, mechanism);
        CopyOutcome {
            mechanism,
            probe_supported: self.probe_supported,
        }
    }
}

fn copy_volume_impl(
    workspace: &TestWorkspace,
    source: &str,
    destination: &str,
    inject_reflink_failure: bool,
) -> CopyOutcome {
    let _phase = Phase::new(format!("copy_volume/{source}->{destination}"));
    let plan = inspect_copy_plan(workspace, source, destination);
    if inject_reflink_failure && plan.mechanism == CopyMechanism::Reflink {
        let partial_path = plan
            .destination_root
            .join(".nix-moat-e2e-injected-partial-copy");
        fs::write(&partial_path, b"partial reflink copy\n").unwrap_or_else(|error| {
            panic!(
                "{}; failed to write injected partial copy file '{}': {error}",
                plan.context,
                partial_path.display()
            )
        });
        return fallback_to_normal_copy(
            &plan,
            &plan.context,
            &format!(
                "injected copy-time reflink failure after probe success; mechanism: '{}'; command: `cp -a {} -- '{}' '{}'`; diagnostic: {}",
                plan.mechanism.name(),
                plan.mechanism.cp_flag(),
                plan.source_root.display(),
                plan.destination_root.display(),
                plan.probe_diagnostics,
            ),
        );
    }
    match run_copy_command(&plan, plan.mechanism) {
        Ok(output) if output.status.success() => plan.outcome(plan.mechanism),
        Ok(output) => {
            let failure = format!(
                "direct copy failed; mechanism: '{}'; command: `cp -a {} -- '{}' '{}'`; status: {:?}; stdout: {:?}; stderr: {:?}; {}",
                plan.mechanism.name(),
                plan.mechanism.cp_flag(),
                plan.source_root.display(),
                plan.destination_root.display(),
                output.status,
                output_text(&output.stdout),
                output_text(&output.stderr),
                plan.probe_diagnostics,
            );
            handle_copy_failure(&plan, &failure)
        }
        Err(error) => {
            let failure = format!(
                "failed to start direct copy; mechanism: '{}'; command: `cp -a {} -- '{}' '{}'`; error: {error}; {}",
                plan.mechanism.name(),
                plan.mechanism.cp_flag(),
                plan.source_root.display(),
                plan.destination_root.display(),
                plan.probe_diagnostics,
            );
            handle_copy_failure(&plan, &failure)
        }
    }
}

fn inspect_copy_plan(workspace: &TestWorkspace, source: &str, destination: &str) -> CopyPlan {
    let context = format!(
        "cannot copy Podman volume '{source}' to '{destination}' with a direct reflink-aware copy"
    );
    let source_volume = inspect_volume(workspace, source).unwrap_or_else(|| {
        panic!("{context}; source volume '{source}' should exist before copying")
    });
    let destination_volume = inspect_volume(workspace, destination).unwrap_or_else(|| {
        panic!("{context}; destination volume '{destination}' should exist before copying")
    });
    let source_device = volume_filesystem_device(&source_volume, "source", &context);
    let destination_device = volume_filesystem_device(&destination_volume, "destination", &context);
    let (mechanism, probe_supported, probe_diagnostics) = if source_device == destination_device {
        let probe = probe_reflink_support(&destination_volume.mountpoint, &context);
        let mechanism = if probe.supported {
            CopyMechanism::Reflink
        } else {
            CopyMechanism::Normal
        };
        (mechanism, probe.supported, probe.diagnostics)
    } else {
        (
            CopyMechanism::Normal,
            false,
            format!(
                "reflink probe skipped because source and destination volume mountpoints are on different filesystems; source device: {source_device}; destination device: {destination_device}"
            ),
        )
    };
    CopyPlan {
        source: source.to_owned(),
        destination: destination.to_owned(),
        destination_mountpoint: destination_volume.mountpoint.clone(),
        source_root: source_volume.mountpoint.join("."),
        destination_root: destination_volume.mountpoint.join("."),
        mechanism,
        probe_supported,
        probe_diagnostics,
        context,
    }
}

fn run_copy_command(
    plan: &CopyPlan,
    mechanism: CopyMechanism,
) -> std::io::Result<std::process::Output> {
    Command::new("cp")
        .args(["-a", mechanism.cp_flag(), "--"])
        .arg(&plan.source_root)
        .arg(&plan.destination_root)
        .stdin(Stdio::null())
        .output()
}

fn handle_copy_failure(plan: &CopyPlan, failure: &str) -> CopyOutcome {
    if plan.mechanism == CopyMechanism::Reflink {
        fallback_to_normal_copy(plan, &plan.context, failure)
    } else {
        best_effort_clean_mountpoint(&plan.destination_mountpoint);
        panic!(
            "{}; {failure}; destination volume '{}' was cleaned after the failed copy",
            plan.context, plan.destination
        );
    }
}

fn fallback_to_normal_copy(plan: &CopyPlan, context: &str, reflink_failure: &str) -> CopyOutcome {
    eprintln!(
        "nix-moat e2e copy: reflink copy from volume '{}' to '{}' failed; cleaning destination and retrying a normal copy: {reflink_failure}",
        plan.source, plan.destination
    );
    clean_mountpoint(&plan.destination_mountpoint, context);
    let normal = CopyMechanism::Normal;
    match run_copy_command(plan, normal) {
        Ok(output) if output.status.success() => plan.outcome(normal),
        Ok(output) => {
            let failure = format!(
                "normal-copy fallback failed; mechanism: '{}'; command: `cp -a {} -- '{}' '{}'`; status: {:?}; stdout: {:?}; stderr: {:?}",
                normal.name(),
                normal.cp_flag(),
                plan.source_root.display(),
                plan.destination_root.display(),
                output.status,
                output_text(&output.stdout),
                output_text(&output.stderr),
            );
            best_effort_clean_mountpoint(&plan.destination_mountpoint);
            panic!(
                "{context}; reflink copy failed ({reflink_failure}); {failure}; destination volume '{}' was cleaned after the failed fallback",
                plan.destination
            );
        }
        Err(error) => {
            best_effort_clean_mountpoint(&plan.destination_mountpoint);
            panic!(
                "{context}; reflink copy failed ({reflink_failure}); failed to start normal-copy fallback; command: `cp -a {} -- '{}' '{}'`; error: {error}; destination volume '{}' was cleaned after the failed fallback",
                normal.cp_flag(),
                plan.source_root.display(),
                plan.destination_root.display(),
                plan.destination
            );
        }
    }
}

fn report_copy_mechanism(source: &str, destination: &str, mechanism: CopyMechanism) {
    eprintln!(
        "nix-moat e2e copy: copied volume '{source}' to '{destination}' using {}",
        mechanism.name()
    );
}

fn clean_mountpoint(mountpoint: &Path, context: &str) {
    let entries = fs::read_dir(mountpoint).unwrap_or_else(|error| {
        panic!(
            "{context}; failed to read destination volume mountpoint '{}' for cleanup: {error}",
            mountpoint.display()
        )
    });
    for entry in entries {
        let entry = entry.unwrap_or_else(|error| {
            panic!(
                "{context}; failed to read destination volume mountpoint '{}' entry for cleanup: {error}",
                mountpoint.display()
            )
        });
        let path = entry.path();
        let file_type = entry.file_type().unwrap_or_else(|error| {
            panic!(
                "{context}; failed to inspect destination cleanup entry '{}': {error}",
                path.display()
            )
        });
        let result = if file_type.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        result.unwrap_or_else(|error| {
            panic!(
                "{context}; failed to remove destination cleanup entry '{}': {error}",
                path.display()
            )
        });
    }
}

fn best_effort_clean_mountpoint(mountpoint: &Path) {
    if let Ok(entries) = fs::read_dir(mountpoint) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(file_type) = entry.file_type() {
                if file_type.is_dir() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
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

struct CopyMarker {
    source_path: PathBuf,
    file_name: String,
    content: String,
}

impl CopyMarker {
    fn write(source_volume: &VolumeInfo, source_name: &str) -> Self {
        let file_name = format!("e2e-copy-{source_name}-sentinel");
        let content = format!("{source_name} untouched\n");
        let source_path = source_volume.mountpoint.join(&file_name);
        fs::write(&source_path, &content).unwrap_or_else(|error| {
            panic!("failed to mark {source_name} volume before copying at {source_path:?}: {error}")
        });
        Self {
            source_path,
            file_name,
            content,
        }
    }

    fn assert_copied_to(&self, target_volume: &VolumeInfo, target_layer: &str, context: &str) {
        let target_path = target_volume.mountpoint.join(&self.file_name);
        let _target_guard = RemoveFileOnDrop::new(target_path.clone());
        let source_contents = fs::read_to_string(&self.source_path).unwrap_or_else(|error| {
            panic!(
                "{context}; failed to read copy marker '{}': {error}",
                self.source_path.display()
            )
        });
        assert_eq!(
            source_contents,
            self.content,
            "{context}; rebuilding {target_layer} must not remove or change files in the copied source volume; marker '{}'",
            self.source_path.display()
        );
        let target_contents = fs::read_to_string(&target_path).unwrap_or_else(|error| {
            panic!(
                "{context}; {target_layer} volume should be copied from the dependency volume and contain marker '{}': {error}",
                target_path.display()
            )
        });
        assert_eq!(
            target_contents,
            self.content,
            "{context}; {target_layer} volume should copy the dependency volume contents; marker '{}'",
            target_path.display()
        );
    }
}

impl Drop for CopyMarker {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.source_path);
    }
}

struct RemoveFileOnDrop {
    path: PathBuf,
}

impl RemoveFileOnDrop {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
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
