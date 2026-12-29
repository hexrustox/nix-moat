//! Shared base Nix store volume descriptors, bootstrapping, additive
//! convergence, copy checks, and Nix store/validity-database verification.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::{CString, OsString};
use std::fmt::Write as _;
use std::fs::{self, Metadata};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use nix_moat::hex_encode;
use sha2::{Digest, Sha256};

use crate::fixture::EvaluatedFixture;
use crate::fuse::FuseComposition;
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
const BINARIES_DEPENDENCY_COPYUP_MARKER: &str = ".nix-moat-e2e-copyup-dependency-entry";
const BINARIES_WARM_MOUNT_PREFIX: &str = "nix-moat-e2e-binaries-warm-mount";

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

fn dump_validity_db_from_state_dir(state_dir: &Path, context: &str) -> Result<Vec<u8>, String> {
    let output = Command::new("nix-store")
        .arg("--dump-db")
        .env("NIX_STATE_DIR", state_dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{context}; failed to run 'nix-store --dump-db': {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{context}; 'nix-store --dump-db' failed; status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        ));
    }
    Ok(output.stdout)
}

fn dump_validity_db_from_db_dir(db_dir: &Path, context: &str) -> Result<Vec<u8>, String> {
    let db_path = db_dir.join("db.sqlite");
    if !db_path.is_file() {
        return Err(format!(
            "{context}; Nix validity database '{}' does not exist",
            db_path.display()
        ));
    }
    let temp_root = std::env::temp_dir().join(unique_name("nix-moat-validity-db-dump"));
    let temp_state = temp_root.join("var/nix");
    let temp_db_dir = temp_state.join("db");
    let snapshot = (|| -> Result<Vec<u8>, String> {
        fs::create_dir_all(&temp_db_dir).map_err(|error| {
            format!(
                "{context}; cannot create temporary validity database directory '{}': {error}",
                temp_db_dir.display()
            )
        })?;
        for file in ["db.sqlite", "schema", "db.sqlite-wal", "db.sqlite-shm"] {
            let source = db_dir.join(file);
            if source.exists() {
                fs::copy(&source, temp_db_dir.join(file)).map_err(|error| {
                    format!(
                        "{context}; cannot copy validity database file '{}' for read-only dump: {error}",
                        source.display()
                    )
                })?;
            }
        }
        dump_validity_db_from_state_dir(&temp_state, context)
    })();
    let _ = fs::remove_dir_all(&temp_root);
    snapshot
}

fn dump_validity_db(volume: &VolumeInfo) -> Vec<u8> {
    let db_path = validity_db_path(volume);
    assert!(
        db_path.is_file(),
        "Nix validity database '{}' should exist before inspecting mutation state",
        db_path.display()
    );
    dump_validity_db_from_db_dir(
        db_path.parent().unwrap_or_else(|| {
            panic!(
                "Nix validity database path '{}' should have a parent directory",
                db_path.display()
            )
        }),
        &format!(
            "failed to dump Nix validity database '{}'",
            db_path.display()
        ),
    )
    .unwrap_or_else(|error| panic!("{error}"))
}

fn parse_validity_db_dump_paths(bytes: &[u8]) -> Result<BTreeSet<String>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| format!("Nix validity database dump is not valid UTF-8: {error}"))?;
    let mut lines = text.lines();
    let mut registered = BTreeSet::new();
    while let Some(path) = lines.next() {
        if path.is_empty() {
            continue;
        }
        if !path.starts_with("/nix/store/") {
            return Err(format!(
                "Nix validity database dump path record is not a Nix store path: {path:?}"
            ));
        }
        let hash = lines
            .next()
            .ok_or_else(|| format!("Nix validity database dump record for '{path}' lacks hash"))?;
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!(
                "Nix validity database dump record for '{path}' has invalid hash {hash:?}"
            ));
        }
        let nar_size = lines.next().ok_or_else(|| {
            format!("Nix validity database dump record for '{path}' lacks nar size")
        })?;
        if nar_size.is_empty() || !nar_size.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!(
                "Nix validity database dump record for '{path}' has invalid nar size {nar_size:?}"
            ));
        }
        let deriver = lines.next().ok_or_else(|| {
            format!("Nix validity database dump record for '{path}' lacks deriver")
        })?;
        if !deriver.is_empty() && !deriver.starts_with("/nix/store/") {
            return Err(format!(
                "Nix validity database dump record for '{path}' has invalid deriver {deriver:?}"
            ));
        }
        let reference_count = lines
            .next()
            .ok_or_else(|| {
                format!("Nix validity database dump record for '{path}' lacks reference count")
            })?
            .parse::<usize>()
            .map_err(|error| {
                format!(
                    "Nix validity database dump record for '{path}' has invalid reference count: {error}"
                )
            })?;
        for _ in 0..reference_count {
            let reference = lines.next().ok_or_else(|| {
                format!(
                    "Nix validity database dump record for '{path}' is missing a listed reference"
                )
            })?;
            if !reference.starts_with("/nix/store/") {
                return Err(format!(
                    "Nix validity database dump record for '{path}' has invalid reference {reference:?}"
                ));
            }
        }
        registered.insert(path.to_owned());
    }
    Ok(registered)
}

pub(crate) fn validity_db_registered_paths(volume: &VolumeInfo) -> BTreeSet<String> {
    let dump = dump_validity_db(volume);
    parse_validity_db_dump_paths(&dump).unwrap_or_else(|error| {
        panic!(
            "failed to parse Nix validity database dump for volume '{}': {error}",
            volume.name
        )
    })
}

pub(crate) fn validity_db_registered_paths_at_mount(
    mountpoint: &Path,
    context: &str,
) -> BTreeSet<String> {
    let dump = dump_validity_db_from_db_dir(&mountpoint.join("var/nix/db"), context)
        .unwrap_or_else(|reason| panic!("{reason}"));
    parse_validity_db_dump_paths(&dump)
        .unwrap_or_else(|error| panic!("{context}; cannot parse validity database dump: {error}"))
}

pub(crate) fn validity_db_registered_paths_from_dump(
    dump: &[u8],
    context: &str,
) -> BTreeSet<String> {
    parse_validity_db_dump_paths(dump)
        .unwrap_or_else(|error| panic!("{context}; cannot parse validity database dump: {error}"))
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
    for file in ["db.sqlite", "schema", "db.sqlite-wal", "db.sqlite-shm"] {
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

fn is_valid_store_entry_name(name: &str) -> bool {
    const NIX_BASE32: &str = "0123456789abcdfghijklmnpqrsvwxyz";
    let Some((hash, entry_name)) = name.split_once('-') else {
        return false;
    };
    hash.len() == 32
        && hash
            .bytes()
            .all(|byte| NIX_BASE32.contains(char::from(byte)))
        && !entry_name.is_empty()
}

fn list_directory_names(directory: &Path, context: &str) -> Result<BTreeSet<String>, String> {
    let entries = fs::read_dir(directory).map_err(|error| {
        format!(
            "{context}; cannot read directory '{}': {error}",
            directory.display()
        )
    })?;
    let mut names = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "{context}; cannot read entry in directory '{}': {error}",
                directory.display()
            )
        })?;
        let name = entry.file_name().into_string().map_err(|name| {
            format!(
                "{context}; directory '{}' contains non-UTF-8 entry name {name:?}",
                directory.display()
            )
        })?;
        names.insert(name);
    }
    Ok(names)
}

fn list_xattr_names(path: &Path, context: &str) -> Result<Vec<String>, String> {
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        format!(
            "{context}; path '{}' contains an interior NUL byte",
            path.display()
        )
    })?;
    // SAFETY: `c_path` is a valid NUL-terminated path. A null buffer with size
    // 0 asks `llistxattr` only for the required attribute-name buffer size.
    let size = unsafe { libc::llistxattr(c_path.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOTSUP) {
            return Ok(Vec::new());
        }
        return Err(format!(
            "{context}; cannot list extended attributes of '{}': {error}",
            path.display()
        ));
    }
    let size = usize::try_from(size).map_err(|error| {
        format!(
            "{context}; extended attribute list size for '{}' is invalid: {error}",
            path.display()
        )
    })?;
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut buffer = vec![0_u8; size];
    // SAFETY: `buffer` is writable for `buffer.len()` bytes and `c_path` is a
    // valid NUL-terminated path.
    let read = unsafe {
        libc::llistxattr(
            c_path.as_ptr(),
            buffer.as_mut_ptr().cast::<libc::c_char>(),
            buffer.len(),
        )
    };
    if read < 0 {
        return Err(format!(
            "{context}; cannot list extended attributes of '{}': {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    let read = usize::try_from(read).map_err(|error| {
        format!(
            "{context}; extended attribute list length for '{}' is invalid: {error}",
            path.display()
        )
    })?;
    Ok(buffer[..read]
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect())
}

fn validate_no_whiteouts_or_overlay_xattrs(
    root: &Path,
    role: &str,
    context: &str,
) -> Result<(), String> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|error| {
            format!(
                "{context}; cannot inspect {role} directory '{}': {error}",
                directory.display()
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "{context}; cannot inspect entry in {role} directory '{}': {error}",
                    directory.display()
                )
            })?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".wh.") {
                return Err(format!(
                    "{context}; {role} at '{}' contains whiteout entry '{name}'",
                    root.display()
                ));
            }
            for xattr in list_xattr_names(&path, context)? {
                if xattr.contains("overlay") || xattr.contains("fuseoverlayfs") {
                    return Err(format!(
                        "{context}; {role} at '{}' contains overlay extended attribute '{xattr}' on '{}'",
                        root.display(),
                        path.display()
                    ));
                }
            }
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                format!(
                    "{context}; cannot inspect {role} entry '{}': {error}",
                    path.display()
                )
            })?;
            if metadata.file_type().is_char_device() {
                return Err(format!(
                    "{context}; {role} at '{}' contains whiteout device entry '{}'",
                    root.display(),
                    path.display()
                ));
            }
            if metadata.is_dir() {
                pending.push(path);
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "clean delta layout checks stay together so diagnostics share one validation flow"
)]
fn validate_clean_binaries_layout(
    volume: &VolumeInfo,
    fixture: &EvaluatedFixture,
    context: &str,
) -> Result<(), String> {
    let root = &volume.mountpoint;
    let root_names = list_directory_names(root, context)?;
    let unexpected_root: Vec<&str> = root_names
        .iter()
        .map(String::as_str)
        .filter(|name| !matches!(*name, "store" | "var"))
        .collect();
    if !unexpected_root.is_empty() {
        return Err(format!(
            "{context}; clean binaries volume '{}' contains unexpected root entries {unexpected_root:?}; expected only 'store' and 'var'",
            volume.name
        ));
    }
    let store = root.join("store");
    if !store.is_dir() {
        return Err(format!(
            "{context}; clean binaries volume '{}' is missing its store directory '{}'",
            volume.name,
            store.display()
        ));
    }
    let store_names = list_directory_names(&store, context)?;
    let links = store.join(".links");
    if !links.is_dir() {
        return Err(format!(
            "{context}; clean binaries volume '{}' is missing its empty '.links' directory '{}'",
            volume.name,
            links.display()
        ));
    }
    if fs::read_dir(&links)
        .map_err(|error| {
            format!(
                "{context}; cannot read '.links' directory '{}': {error}",
                links.display()
            )
        })?
        .next()
        .is_some()
    {
        return Err(format!(
            "{context}; clean binaries volume '{}' should have an empty '.links' directory; actual '{}' is not empty",
            volume.name,
            links.display()
        ));
    }
    let dependency_required: BTreeSet<String> =
        required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX)
            .into_iter()
            .map(|path| store_path_basename(path).to_owned())
            .collect();
    for name in &store_names {
        if name == ".links" {
            continue;
        }
        if name.starts_with(".wh.") {
            return Err(format!(
                "{context}; clean binaries volume '{}' store contains whiteout entry '{name}'",
                volume.name
            ));
        }
        if !is_valid_store_entry_name(name) {
            return Err(format!(
                "{context}; clean binaries volume '{}' store contains unrelated entry '{name}'",
                volume.name
            ));
        }
        if dependency_required.contains(name) {
            return Err(format!(
                "{context}; clean binaries volume '{}' store contains dependency store entry '{name}'; binaries layer must contain only its own delta",
                volume.name
            ));
        }
    }

    let var = root.join("var");
    if !var.is_dir() {
        return Err(format!(
            "{context}; clean binaries volume '{}' is missing its state directory '{}'",
            volume.name,
            var.display()
        ));
    }
    let var_expected: BTreeSet<String> = ["nix".to_owned()].into_iter().collect();
    let var_names = list_directory_names(&var, context)?;
    if var_names != var_expected {
        return Err(format!(
            "{context}; clean binaries volume '{}' has unexpected entries under '{}'; expected {var_expected:?}; actual {var_names:?}",
            volume.name,
            var.display()
        ));
    }
    let nix = var.join("nix");
    let nix_expected: BTreeSet<String> = ["db", "gcroots", "profiles", "temproots"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let nix_names = list_directory_names(&nix, context)?;
    if nix_names != nix_expected {
        return Err(format!(
            "{context}; clean binaries volume '{}' has unexpected entries under '{}'; expected {nix_expected:?}; actual {nix_names:?}",
            volume.name,
            nix.display()
        ));
    }
    let db = nix.join("db");
    let db_expected: BTreeSet<String> = ["db.sqlite", "schema"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let db_names = list_directory_names(&db, context)?;
    if db_names != db_expected {
        return Err(format!(
            "{context}; clean binaries volume '{}' has unexpected entries under '{}'; expected {db_expected:?}; actual {db_names:?} (locks, SQLite sidecars, and unrelated files must be excluded)",
            volume.name,
            db.display()
        ));
    }
    for file in ["db.sqlite", "schema"] {
        let path = db.join(file);
        if !path.is_file() {
            return Err(format!(
                "{context}; clean binaries volume '{}' is missing validity database file '{}'",
                volume.name,
                path.display()
            ));
        }
    }
    for (parent, child) in [("profiles", "per-user"), ("gcroots", "per-user")] {
        let parent_path = nix.join(parent);
        let parent_names = list_directory_names(&parent_path, context)?;
        let expected: BTreeSet<String> = [child.to_owned()].into_iter().collect();
        if parent_names != expected {
            return Err(format!(
                "{context}; clean binaries volume '{}' has unexpected entries under '{}'; expected {expected:?}; actual {parent_names:?}",
                volume.name,
                parent_path.display()
            ));
        }
        let child_path = parent_path.join(child);
        if !child_path.is_dir() || !list_directory_names(&child_path, context)?.is_empty() {
            return Err(format!(
                "{context}; clean binaries volume '{}' should contain an empty directory '{}'",
                volume.name,
                child_path.display()
            ));
        }
    }
    let temproots = nix.join("temproots");
    if !temproots.is_dir() || !list_directory_names(&temproots, context)?.is_empty() {
        return Err(format!(
            "{context}; clean binaries volume '{}' should contain an empty 'temproots' directory '{}'",
            volume.name,
            temproots.display()
        ));
    }
    validate_no_whiteouts_or_overlay_xattrs(root, "clean binaries volume", context)?;
    Ok(())
}

fn validate_binaries_validity_db(
    volume: &VolumeInfo,
    fixture: &EvaluatedFixture,
    context: &str,
) -> Result<(), String> {
    let db_path = validity_db_path(volume);
    if !db_path.is_file() {
        return Err(format!(
            "{context}; binaries volume '{}' is missing its Nix validity database at '{}'",
            volume.name,
            db_path.display()
        ));
    }
    let dump = dump_validity_db_from_db_dir(
        &volume.mountpoint.join("var/nix/db"),
        &format!(
            "{context}; binaries volume '{}' validity database dump failed",
            volume.name
        ),
    )?;
    let registered = parse_validity_db_dump_paths(&dump)
        .map_err(|error| format!("{context}; binaries volume '{}': {error}", volume.name))?;
    let mut missing = Vec::new();
    for path in required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX) {
        if !registered.contains(path) {
            missing.push(format!("dependency path '{path}'"));
        }
    }
    for path in required_layer_store_paths(fixture, BINARIES_LAYER_INDEX) {
        if !registered.contains(path) {
            missing.push(format!("binaries path '{path}'"));
        }
    }
    let store = volume.mountpoint.join("store");
    let store_names = list_directory_names(&store, context)?;
    for name in &store_names {
        if name == ".links" {
            continue;
        }
        let store_path = format!("/nix/store/{name}");
        if !registered.contains(&store_path) {
            missing.push(format!("physical delta entry '{store_path}'"));
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "{context}; binaries volume '{}' validity database is missing required registrations; missing: {missing:?}",
            volume.name
        ));
    }
    Ok(())
}

pub(crate) fn assert_clean_binaries_delta_layer(
    binaries: &VolumeInfo,
    dependency: &VolumeInfo,
    fixture: &EvaluatedFixture,
    context: &str,
) {
    validate_layer_volume_structure(binaries, fixture, BINARIES_LAYER_INDEX, context, "layer")
        .unwrap_or_else(|reason| panic!("{reason}"));
    let own_binaries: BTreeSet<&str> = required_layer_store_paths(fixture, BINARIES_LAYER_INDEX)
        .into_iter()
        .map(store_path_basename)
        .collect();
    let dependency_store = dependency.mountpoint.join("store");
    let binaries_store = binaries.mountpoint.join("store");
    let dependency_names = list_directory_names(&dependency_store, context)
        .unwrap_or_else(|reason| panic!("{reason}"));
    let binaries_names =
        list_directory_names(&binaries_store, context).unwrap_or_else(|reason| panic!("{reason}"));
    let overlap: Vec<&String> = dependency_names
        .iter()
        .filter(|name| *name != ".links" && binaries_names.contains(*name))
        .filter(|name| !own_binaries.contains(name.as_str()))
        .collect();
    assert!(
        overlap.is_empty(),
        "{context}; binaries volume '{}' must contain only its owned delta store entries and no dependency-layer entries; unexpected overlap with dependency volume '{}': {overlap:?}",
        binaries.name,
        dependency.name
    );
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
            "{context}; {} {role} volume '{}' is missing required own-layer store paths; expected all required paths present; actual missing paths: {missing:?}",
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
    if spec.kind == LayerKind::Binaries {
        validate_clean_binaries_layout(volume, fixture, context)?;
        validate_binaries_validity_db(volume, fixture, context)?;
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
        let marker = bootstrap_layer(workspace, fixture, index, expected[index], &layers, context);
        let volume = inspect_validated_layer_volume(workspace, fixture, index, context);
        assert_dependency_label_unchanged(index, &volume, &states, &expected, context);
        if let Some(marker) = marker {
            marker.assert_not_copied_to(&volume, LAYERS[index].name, context);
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
            marker.assert_not_copied_to(&volume, spec.name, context);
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

fn bootstrap_binaries(workspace: &TestWorkspace, fixture: &EvaluatedFixture) -> BootstrapOutcome {
    try_bootstrap_binaries(workspace, fixture).unwrap_or_else(|failure| panic!("{failure}"))
}

#[expect(
    clippy::too_many_lines,
    reason = "delta entry validation keeps dependency, whiteout, and ownership diagnostics in one pass"
)]
fn inspect_binaries_warm_delta(
    upper_root: &Path,
    dependency_root: &Path,
    own_paths: &[&str],
    context: &str,
) -> Result<BTreeSet<String>, String> {
    let root_names = list_directory_names(upper_root, context)?;
    let unexpected_root: Vec<&str> = root_names
        .iter()
        .map(String::as_str)
        .filter(|name| !matches!(*name, "store" | "var"))
        .collect();
    if !unexpected_root.is_empty() {
        return Err(format!(
            "{context}; binary warming upper volume contains unexpected root entries {unexpected_root:?}; expected only 'store' and 'var'"
        ));
    }
    let upper_store = upper_root.join("store");
    if !upper_store.is_dir() {
        return Err(format!(
            "{context}; binaries warming upper volume is missing its store directory '{}'",
            upper_store.display()
        ));
    }
    let dependency_store = dependency_root.join("store");
    let dependency_names = list_directory_names(&dependency_store, context)?;
    let dependency_entries: BTreeSet<String> = dependency_names
        .into_iter()
        .filter(|name| name != ".links")
        .collect();
    let store_names = list_directory_names(&upper_store, context)?;
    let mut accepted = BTreeSet::new();
    for name in &store_names {
        if name == ".links" {
            if !upper_store.join(".links").is_dir() {
                return Err(format!(
                    "{context}; binaries warming delta '.links' entry '{}' is not a directory",
                    upper_store.join(".links").display()
                ));
            }
            continue;
        }
        if name.starts_with(".wh.") {
            return Err(format!(
                "{context}; binaries warming delta contains unexpected whiteout entry '{name}' in its store directory; refusing to publish layer"
            ));
        }
        let entry_path = upper_store.join(name);
        let metadata = fs::symlink_metadata(&entry_path).map_err(|error| {
            format!(
                "{context}; cannot inspect binaries warming delta store entry '{}': {error}",
                entry_path.display()
            )
        })?;
        let file_type = metadata.file_type();
        if file_type.is_char_device() && metadata.rdev() == 0 {
            if dependency_entries.contains(name) {
                return Err(format!(
                    "{context}; binaries warming delta unexpectedly copied up, duplicated, or modified existing dependency store entry '{name}' with a whiteout; refusing to publish layer"
                ));
            }
            continue;
        }
        if !is_valid_store_entry_name(name) {
            return Err(format!(
                "{context}; binaries warming delta store contains unrelated entry '{name}'; refusing to publish layer"
            ));
        }
        if dependency_entries.contains(name) {
            return Err(format!(
                "{context}; binaries warming delta unexpectedly copied up, duplicated, or modified existing dependency store entry '{name}'; refusing to publish layer"
            ));
        }
        if !file_type.is_dir() && !file_type.is_file() && !file_type.is_symlink() {
            return Err(format!(
                "{context}; binaries warming delta store entry '{}' has unsupported file type; refusing to publish layer",
                entry_path.display()
            ));
        }
        accepted.insert(name.clone());
    }
    let missing_own: Vec<&str> = own_paths
        .iter()
        .copied()
        .filter(|path| !accepted.contains(store_path_basename(path)))
        .collect();
    let mut unavailable_own = Vec::new();
    for path in missing_own {
        let basename = store_path_basename(path);
        if dependency_entries.contains(basename) {
            let dependency_entry = dependency_store.join(basename);
            let metadata = fs::symlink_metadata(&dependency_entry).map_err(|error| {
                format!(
                    "{context}; cannot inspect owned binaries-layer path '{path}' already present in the dependency lower at '{}': {error}",
                    dependency_entry.display()
                )
            })?;
            let file_type = metadata.file_type();
            if !file_type.is_dir() && !file_type.is_file() && !file_type.is_symlink() {
                return Err(format!(
                    "{context}; owned binaries-layer path '{path}' in the dependency lower at '{}' has unsupported file type",
                    dependency_entry.display()
                ));
            }
            accepted.insert(basename.to_owned());
        } else {
            unavailable_own.push(path);
        }
    }
    if !unavailable_own.is_empty() {
        return Err(format!(
            "{context}; binaries warming delta is missing required owned-layer store paths {unavailable_own:?}; accepted delta entries: {accepted:?}"
        ));
    }
    Ok(accepted)
}

fn remove_empty_mountpoint(mountpoint: &Path, context: &str) -> Result<(), String> {
    match fs::remove_dir(mountpoint) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "{context}; cannot remove FUSE mountpoint '{}': {error}",
            mountpoint.display()
        )),
    }
}

fn cleanup_binaries_warm_temporary_artifacts(
    workspace: &TestWorkspace,
    spec: &LayerSpec,
    upper: &str,
    work: &str,
    mountpoint: &Path,
    composition: &mut Option<FuseComposition>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    if let Some(mut mounted) = composition.take()
        && let Err(error) = mounted.cleanup()
    {
        failures.push(error);
    }
    if let Err(error) = remove_empty_mountpoint(
        mountpoint,
        &format!("cannot clean up {} warming artifacts", spec.name),
    ) {
        failures.push(error);
    }
    for (role, volume) in [("upper", upper), ("work", work)] {
        if workspace.volume_exists(volume) {
            let output = workspace.podman(&["volume", "rm", "--force", volume]);
            if workspace.volume_exists(volume) {
                failures.push(format!(
                    "cannot remove temporary {role} volume '{volume}' after {} warming; podman rm status: {:?}, stderr: {:?}",
                    spec.name,
                    output.status,
                    output_text(&output.stderr)
                ));
            } else {
                workspace.untrack_temp_volume(volume);
            }
        } else {
            workspace.untrack_temp_volume(volume);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

fn cleanup_failed_binaries_warm(
    workspace: &TestWorkspace,
    spec: &LayerSpec,
    staging: &str,
    upper: &str,
    work: &str,
    mountpoint: &Path,
    composition: &mut Option<FuseComposition>,
) -> String {
    let mut failures = Vec::new();
    if let Some(mut mounted) = composition.take()
        && let Err(error) = mounted.cleanup()
    {
        failures.push(error);
    }
    if let Err(error) = remove_empty_mountpoint(
        mountpoint,
        &format!("cannot clean up failed {} warming artifacts", spec.name),
    ) {
        failures.push(error);
    }
    let staging_output = if workspace.volume_exists(staging) {
        Some(workspace.podman(&["volume", "rm", "--force", staging]))
    } else {
        None
    };
    let staging_removed = !workspace.volume_exists(staging);
    if staging_removed {
        workspace.untrack_temp_volume(staging);
    } else {
        failures.push(format!(
            "failed {} staging volume '{staging}' remains after cleanup",
            spec.name
        ));
    }
    let mut message = format!(
        "removing failed {} staging volume '{staging}' status: {:?}, stderr: {:?}",
        spec.name,
        staging_output.as_ref().map(|output| &output.status),
        staging_output
            .as_ref()
            .map(|output| output_text(&output.stderr))
    );
    for (role, volume) in [("upper", upper), ("work", work)] {
        let output = if workspace.volume_exists(volume) {
            Some(workspace.podman(&["volume", "rm", "--force", volume]))
        } else {
            None
        };
        if workspace.volume_exists(volume) {
            failures.push(format!(
                "failed {} {role} volume '{volume}' remains after cleanup",
                spec.name
            ));
        } else {
            workspace.untrack_temp_volume(volume);
        }
        let _ = write!(
            message,
            "; removing failed {} {role} volume '{volume}' status: {:?}, stderr: {:?}",
            spec.name,
            output.as_ref().map(|output| &output.status),
            output.as_ref().map(|output| output_text(&output.stderr))
        );
    }
    if failures.is_empty() {
        message
    } else {
        format!("{message}; cleanup failures: {}", failures.join("; "))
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

fn run_nix_store_init(root: &Path, description: &str, context: &str) -> Result<(), String> {
    let state_dir = root.join("var/nix");
    let store_dir = root.join("store");
    let output = Command::new("nix-store")
        .arg("--init")
        .env("NIX_STATE_DIR", &state_dir)
        .env("NIX_STORE_DIR", &store_dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            format!("{context}; failed to initialize Nix store layout in {description}: {error}")
        })?;
    if !output.status.success() {
        return Err(format!(
            "{context}; 'nix-store --init' failed in {description}; status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        ));
    }
    Ok(())
}

fn run_nix_store_load_db(
    root: &Path,
    db_dump: &[u8],
    description: &str,
    context: &str,
) -> Result<(), String> {
    let state_dir = root.join("var/nix");
    let mut child = Command::new("nix-store")
        .arg("--load-db")
        .env("NIX_STATE_DIR", &state_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            format!("{context}; failed to start 'nix-store --load-db' for {description}: {error}")
        })?;
    let mut stdin = child.stdin.take().ok_or_else(|| {
        format!("{context}; 'nix-store --load-db' stdin is unavailable for {description}")
    })?;
    stdin.write_all(db_dump).map_err(|error| {
        format!(
            "{context}; cannot write validity database dump to 'nix-store --load-db' for {description}: {error}"
        )
    })?;
    drop(stdin);
    let output = child.wait_with_output().map_err(|error| {
        format!("{context}; failed waiting for 'nix-store --load-db' for {description}: {error}")
    })?;
    if !output.status.success() {
        return Err(format!(
            "{context}; 'nix-store --load-db' failed for {description}; status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        ));
    }
    Ok(())
}

fn remove_volatile_validity_db_files(root: &Path, context: &str) -> Result<(), String> {
    for relative in [
        "var/nix/db/big-lock",
        "var/nix/db/reserved",
        "var/nix/db/db.sqlite-wal",
        "var/nix/db/db.sqlite-shm",
    ] {
        let path = root.join(relative);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "{context}; cannot remove volatile Nix state file '{}': {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

fn normalize_volume_validity_db(volume: &VolumeInfo, context: &str) -> Result<(), String> {
    let db_dump = dump_validity_db_from_db_dir(&volume.mountpoint.join("var/nix/db"), context)?;
    let temp_root = std::env::temp_dir().join(unique_name("nix-moat-normalize-db"));
    let result = (|| -> Result<(), String> {
        fs::create_dir_all(temp_root.join("store"))
            .and_then(|()| fs::create_dir_all(temp_root.join("var/nix")))
            .map_err(|error| {
                format!(
                    "{context}; cannot create temporary validity database root '{}': {error}",
                    temp_root.display()
                )
            })?;
        run_nix_store_init(&temp_root, "temporary validity database", context)?;
        run_nix_store_load_db(&temp_root, &db_dump, "temporary validity database", context)?;
        remove_volatile_validity_db_files(&temp_root, context)?;
        let volume_db_dir = volume.mountpoint.join("var/nix/db");
        for file in ["db.sqlite", "schema"] {
            let source = temp_root.join("var/nix/db").join(file);
            let destination = volume_db_dir.join(file);
            let temp_destination =
                volume_db_dir.join(format!(".{file}.nix-moat-normalize-{}", unique_name("tmp")));
            fs::copy(&source, &temp_destination).map_err(|error| {
                format!(
                    "{context}; cannot stage normalized validity database file '{}': {error}",
                    destination.display()
                )
            })?;
            fs::rename(&temp_destination, &destination).map_err(|error| {
                format!(
                    "{context}; cannot replace validity database file '{}' with normalized copy: {error}",
                    destination.display()
                )
            })?;
        }
        for file in ["big-lock", "reserved", "db.sqlite-wal", "db.sqlite-shm"] {
            let path = volume_db_dir.join(file);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "{context}; cannot remove volatile dependency validity database file '{}': {error}",
                        path.display()
                    ));
                }
            }
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&temp_root);
    result
}

fn materialize_clean_binaries_staging(
    staging: &VolumeInfo,
    upper: &VolumeInfo,
    dependency: &VolumeInfo,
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
        let upper_source = upper.mountpoint.join("store").join(name);
        let source = if fs::symlink_metadata(&upper_source).is_ok() {
            upper_source
        } else {
            dependency.mountpoint.join("store").join(name)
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

#[expect(
    clippy::too_many_lines,
    reason = "warming lifecycle keeps staging, FUSE delta, cleanup, and promotion ordering explicit"
)]
pub(crate) fn try_bootstrap_binaries(
    workspace: &TestWorkspace,
    fixture: &EvaluatedFixture,
) -> Result<BootstrapOutcome, String> {
    let spec = &LAYERS[BINARIES_LAYER_INDEX];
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

    let dependency_spec = &LAYERS[DEPENDENCIES_LAYER_INDEX];
    let dependency = inspect_volume(workspace, dependency_spec.volume).ok_or_else(|| {
        format!(
            "cannot warm {} layer: dependency layer volume '{}' is missing",
            spec.name, dependency_spec.volume
        )
    })?;
    let image_ref = ensure_pinned_image(workspace, fixture);
    let staging = unique_name(&format!("{}-staging", spec.volume));
    workspace.track_temp_volume(&staging);
    let label = format!("{LAYER_KEY_LABEL}={key}");
    workspace.podman_ok(
        &["volume", "create", "--label", &label, &staging],
        &format!("staging {} layer volume should be creatable", spec.name),
    );
    let upper = unique_name(&format!("{}-upper", spec.volume));
    workspace.track_temp_volume(&upper);
    workspace.podman_ok(
        &["volume", "create", &upper],
        &format!(
            "temporary upper volume for {} layer warming should be creatable",
            spec.name
        ),
    );
    let work = unique_name(&format!("{}-work", spec.volume));
    workspace.track_temp_volume(&work);
    workspace.podman_ok(
        &["volume", "create", &work],
        &format!(
            "temporary work volume for {} layer warming should be creatable",
            spec.name
        ),
    );
    let upper_info = inspect_volume(workspace, &upper).ok_or_else(|| {
        format!(
            "temporary upper volume '{upper}' for {} layer warming should exist after creation",
            spec.name
        )
    })?;
    let work_info = inspect_volume(workspace, &work).ok_or_else(|| {
        format!(
            "temporary work volume '{work}' for {} layer warming should exist after creation",
            spec.name
        )
    })?;
    let mountpoint = workspace.root.join(unique_name(BINARIES_WARM_MOUNT_PREFIX));
    let mut composition: Option<FuseComposition> = None;
    let warm_result = (|| -> Result<(), String> {
        let context = format!(
            "cannot compose short-lived FUSE delta for {} layer over dependency volume '{}'",
            spec.name, dependency_spec.volume
        );
        let mounted = FuseComposition::mount(
            &[&dependency.mountpoint],
            &upper_info.mountpoint,
            &work_info.mountpoint,
            &mountpoint,
            &context,
        )?;
        composition = Some(mounted);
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
            let dependency_target = fixture.layer(DEPENDENCIES_LAYER_INDEX).target.as_str();
            let dependency_entry = store_path_basename(dependency_target);
            let source = dependency.mountpoint.join("store").join(dependency_entry);
            let destination = upper_info.mountpoint.join("store").join(dependency_entry);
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
            &upper_info.mountpoint,
            &dependency.mountpoint,
            &own_paths,
            &format!(
                "binaries warming delta in temporary upper volume '{upper}' for layer '{}'",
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
        if let Some(mut mounted) = composition.take() {
            mounted.cleanup()?;
        }
        remove_empty_mountpoint(&mountpoint, &context)?;
        let staging_info = inspect_volume(workspace, &staging).ok_or_else(|| {
            format!(
                "staging volume '{staging}' for {} layer warming should exist before materialization",
                spec.name
            )
        })?;
        materialize_clean_binaries_staging(
            &staging_info,
            &upper_info,
            &dependency,
            &accepted,
            &db_dump,
            &format!(
                "cannot materialize clean staging volume '{staging}' for {} layer",
                spec.name
            ),
        )?;
        let materialized = inspect_volume(workspace, &staging).ok_or_else(|| {
            format!(
                "staging volume '{staging}' should exist after materializing {} layer",
                spec.name
            )
        })?;
        validate_layer_volume_structure(
            &materialized,
            fixture,
            BINARIES_LAYER_INDEX,
            &format!(
                "materialized clean staging volume '{staging}' for {} layer",
                spec.name
            ),
            "staging",
        )?;
        Ok(())
    })();

    if let Err(failure) = warm_result {
        let cleanup = cleanup_failed_binaries_warm(
            workspace,
            spec,
            &staging,
            &upper,
            &work,
            &mountpoint,
            &mut composition,
        );
        return Err(format!("{failure}; {cleanup}"));
    }

    if let Err(cleanup) = cleanup_binaries_warm_temporary_artifacts(
        workspace,
        spec,
        &upper,
        &work,
        &mountpoint,
        &mut composition,
    ) {
        let failure = format!(
            "cannot clean up temporary warming artifacts after warming {} layer: {cleanup}",
            spec.name
        );
        let staging_cleanup = cleanup_failed_binaries_warm(
            workspace,
            spec,
            &staging,
            &upper,
            &work,
            &mountpoint,
            &mut composition,
        );
        return Err(format!("{failure}; {staging_cleanup}"));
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
    workspace.untrack_temp_volume(&staging);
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
    let failure_injection = if spec.kind == LayerKind::Binaries {
        let marker = workspace.project.join(BINARIES_WARMING_FAILURE_MARKER);
        format!(
            "if [ -e {} ]; then echo 'intentional binaries warming failure' >&2; exit 1; fi\n",
            shell_quote(path_text(&marker))
        )
    } else {
        String::new()
    };
    let build_dir_option = if spec.kind == LayerKind::Binaries {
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

fn assert_host_store_state_unchanged(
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

    fn assert_not_copied_to(&self, target_volume: &VolumeInfo, target_layer: &str, context: &str) {
        let target_path = target_volume.mountpoint.join(&self.file_name);
        let source_contents = fs::read_to_string(&self.source_path).unwrap_or_else(|error| {
            panic!(
                "{context}; failed to read dependency layer marker '{}': {error}",
                self.source_path.display()
            )
        });
        assert_eq!(
            source_contents,
            self.content,
            "{context}; rebuilding {target_layer} must not remove or change files in the dependency source volume; marker '{}'",
            self.source_path.display()
        );
        assert!(
            !target_path.exists(),
            "{context}; {target_layer} delta volume must not copy unrelated dependency volume file '{}' into clean staging; unexpected path: {}",
            self.source_path.display(),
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
