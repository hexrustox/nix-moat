//! Fixture project materialization and Nix evaluation helpers.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard, OnceLock};

use nix_moat::hex_encode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::harness::{Phase, assert_success, output_text, run_ok};

const IMAGE_TAG_ATTR: &str = ".#packages.x86_64-linux.image.imageTag";
const FIXTURE_MOAT_PACKAGE_PATHS_ATTR: &str = ".#fixtureMoatPackagePaths.x86_64-linux";
const FIXTURE_CHECKOUT_PLACEHOLDER: &str = "@NIX_MOAT_CHECKOUT@";
const FIXTURE_CHECKOUT_STATE_PATH: &str = ".nix-moat/fixture-checkout-state.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EvaluatedFixture {
    pub(crate) image_ref: String,
    pub(crate) fixture_moat_package_paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CheckoutState {
    checkout: PathBuf,
    fingerprint: String,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FixtureEvaluationKey {
    project: PathBuf,
    known_image_ref: Option<String>,
}

impl FixtureEvaluationKey {
    fn new(project: &Path, known_image_ref: Option<&str>) -> Self {
        Self {
            project: project.to_path_buf(),
            known_image_ref: known_image_ref.map(str::to_owned),
        }
    }
}

// Evaluated fixture states are cached only within this process and are keyed
// by the project and any already-known pinned image reference so repeated
// evaluations reuse their result.
static FIXTURE_EVALUATIONS: OnceLock<Mutex<HashMap<FixtureEvaluationKey, EvaluatedFixture>>> =
    OnceLock::new();

fn fixture_evaluation_cache() -> MutexGuard<'static, HashMap<FixtureEvaluationKey, EvaluatedFixture>>
{
    FIXTURE_EVALUATIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn memoized_fixture_evaluation(
    key: FixtureEvaluationKey,
    evaluate: impl FnOnce() -> EvaluatedFixture,
) -> EvaluatedFixture {
    let cached = {
        let cache = fixture_evaluation_cache();
        cache.get(&key).cloned()
    };
    if let Some(fixture) = cached {
        return fixture;
    }
    let fixture = evaluate();
    fixture_evaluation_cache().insert(key, fixture.clone());
    fixture
}

impl EvaluatedFixture {
    pub(crate) fn evaluate_with_image_ref(project: &Path, image_ref: &str) -> Self {
        let _phase = Phase::new("evaluate_fixture");
        evaluate_fixture_cached(project, Some(image_ref))
    }

    pub(crate) fn encode_context(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|error| {
            panic!("evaluated fixture context should encode as JSON: {error}")
        })
    }

    pub(crate) fn decode_context(json: &str) -> Self {
        serde_json::from_str(json).unwrap_or_else(|error| {
            panic!("evaluated fixture context should decode from JSON: {error}")
        })
    }
}

pub(crate) fn evaluate_image_ref(project: &Path) -> String {
    let _phase = Phase::new("evaluate_image_ref");
    let image_tag = nix_eval_raw(
        project,
        IMAGE_TAG_ATTR,
        "fixture pinned moat image tag should be evaluable",
    );
    parse_image_ref(&image_tag).unwrap_or_else(|reason| panic!("{reason}"))
}

fn parse_image_ref(image_tag: &str) -> Result<String, String> {
    if image_tag.is_empty() {
        return Err(format!(
            "fixture pinned moat image tag must be non-empty; actual: {image_tag:?}"
        ));
    }
    Ok(format!("nix-moat:{image_tag}"))
}

struct RawFixture {
    image_tag: Option<String>,
    fixture_moat_package_paths: Vec<String>,
}

fn evaluate_fixture_cached(project: &Path, known_image_ref: Option<&str>) -> EvaluatedFixture {
    verify_fixture_checkout_unchanged(project);
    let key = FixtureEvaluationKey::new(project, known_image_ref);
    memoized_fixture_evaluation(key, || evaluate_fixture(project, known_image_ref))
}

fn evaluate_fixture(project: &Path, image_ref: Option<&str>) -> EvaluatedFixture {
    if let Some(fixture) = evaluate_batch(project, image_ref) {
        return fixture;
    }
    let raw = evaluate_per_attribute(project, image_ref.is_none());
    validate_fixture(raw, image_ref).unwrap_or_else(|reason| panic!("{reason}"))
}

fn evaluate_per_attribute(project: &Path, include_image_tag: bool) -> RawFixture {
    let image_tag = include_image_tag.then(|| {
        nix_eval_raw(
            project,
            IMAGE_TAG_ATTR,
            "fixture pinned moat image tag should be evaluable",
        )
    });
    let fixture_moat_package_paths = nix_eval_json_paths(
        project,
        FIXTURE_MOAT_PACKAGE_PATHS_ATTR,
        "fixture moat package store paths should be evaluable",
    );

    RawFixture {
        image_tag,
        fixture_moat_package_paths,
    }
}

fn evaluate_batch(project: &Path, known_image_ref: Option<&str>) -> Option<EvaluatedFixture> {
    verify_fixture_checkout_unchanged(project);
    let _phase = Phase::new("nix_eval/batch");
    let include_image_tag = known_image_ref.is_none();
    let expression = batch_evaluation_expression(include_image_tag);
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .args(["eval", "--json", "--impure", "--expr", &expression]);
    let output = match command.output() {
        Ok(output) => output,
        Err(error) => {
            eprintln!(
                "nix-moat e2e fixture batch evaluation could not run; falling back to per-attribute evaluation: {error}"
            );
            return None;
        }
    };
    if !output.status.success() {
        eprintln!(
            "nix-moat e2e fixture batch evaluation failed; falling back to per-attribute evaluation: status: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stderr)
        );
        return None;
    }
    let text = output_text(&output.stdout);
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            eprintln!(
                "nix-moat e2e fixture batch evaluation returned invalid JSON; falling back to per-attribute evaluation: {error}; stdout: {text:?}"
            );
            return None;
        }
    };
    let Some(raw) = parse_batch_fixture(value, include_image_tag) else {
        eprintln!(
            "nix-moat e2e fixture batch evaluation returned malformed JSON; falling back to per-attribute evaluation: stdout: {text:?}"
        );
        return None;
    };
    match validate_fixture(raw, known_image_ref) {
        Ok(fixture) => Some(fixture),
        Err(reason) => {
            eprintln!(
                "nix-moat e2e fixture batch evaluation failed a value check; falling back to per-attribute evaluation: {reason}"
            );
            None
        }
    }
}

pub(crate) fn fixture_batch_expression_fields(include_image_tag: bool) -> String {
    let image_tag = if include_image_tag {
        format!("imageTag = {}; ", nix_attribute_expression(IMAGE_TAG_ATTR))
    } else {
        String::new()
    };
    format!(
        "{image_tag}fixtureMoatPackagePaths = {};",
        nix_attribute_expression(FIXTURE_MOAT_PACKAGE_PATHS_ATTR),
    )
}

fn batch_evaluation_expression(include_image_tag: bool) -> String {
    flake_evaluation_expression(&fixture_batch_expression_fields(include_image_tag))
}

pub(crate) fn flake_evaluation_expression(fields: &str) -> String {
    format!("let f = builtins.getFlake (toString ./.); in {{ {fields} }}")
}

pub(crate) fn nix_attribute_expression(attribute: &str) -> String {
    let path = attribute.strip_prefix(".#").unwrap_or_else(|| {
        panic!("fixture attribute should start with '.#'; actual: {attribute:?}")
    });
    path.split('.').fold("f".to_owned(), |selection, segment| {
        let segment = serde_json::to_string(segment)
            .expect("fixture attribute segment should serialize as a JSON string");
        format!("(builtins.getAttr {segment} {selection})")
    })
}

fn parse_batch_fixture(value: Value, include_image_tag: bool) -> Option<RawFixture> {
    let Value::Object(mut object) = value else {
        return None;
    };
    parse_batch_fixture_fields(&mut object, include_image_tag)
}

pub(crate) fn parse_fixture_batch_fields(
    object: &mut serde_json::Map<String, Value>,
) -> Result<EvaluatedFixture, String> {
    let raw = parse_batch_fixture_fields(object, true).ok_or_else(|| {
        "fixture evaluation should return fixture values in the expected JSON shape".to_owned()
    })?;
    validate_fixture(raw, None)
}

fn parse_batch_fixture_fields(
    object: &mut serde_json::Map<String, Value>,
    include_image_tag: bool,
) -> Option<RawFixture> {
    let image_tag = if include_image_tag {
        Some(take_string(object, "imageTag")?)
    } else {
        None
    };
    let fixture_moat_package_paths = take_string_list(object, "fixtureMoatPackagePaths")?;
    Some(RawFixture {
        image_tag,
        fixture_moat_package_paths,
    })
}

fn take_string(object: &mut serde_json::Map<String, Value>, key: &str) -> Option<String> {
    match object.remove(key)? {
        Value::String(value) => Some(value),
        _ => None,
    }
}

fn take_string_list(object: &mut serde_json::Map<String, Value>, key: &str) -> Option<Vec<String>> {
    let Value::Array(values) = object.remove(key)? else {
        return None;
    };
    values
        .into_iter()
        .map(|value| match value {
            Value::String(value) => Some(value),
            _ => None,
        })
        .collect()
}

fn validate_fixture(
    raw: RawFixture,
    known_image_ref: Option<&str>,
) -> Result<EvaluatedFixture, String> {
    let image_ref = match (known_image_ref, raw.image_tag) {
        (Some(image_ref), _) => image_ref.to_owned(),
        (None, Some(image_tag)) => parse_image_ref(&image_tag)?,
        (None, None) => {
            return Err("fixture pinned moat image reference should be evaluated".to_owned());
        }
    };
    validate_store_paths(
        &raw.fixture_moat_package_paths,
        "fixture moat package store paths should be evaluable",
    )?;
    if raw.fixture_moat_package_paths.is_empty() {
        return Err("fixture moat package store paths must be non-empty".to_owned());
    }
    Ok(EvaluatedFixture {
        image_ref,
        fixture_moat_package_paths: raw.fixture_moat_package_paths,
    })
}

pub(crate) fn nix_eval_raw(project: &Path, attribute: &str, context: &str) -> String {
    let _phase = Phase::new(format!("nix_eval/{attribute}"));
    let output = run_nix(project, &["eval", "--raw", attribute]);
    assert_success(&output, context);
    output_text(&output.stdout).trim().to_owned()
}

pub(crate) fn nix_eval_json_paths(project: &Path, attribute: &str, context: &str) -> Vec<String> {
    let _phase = Phase::new(format!("nix_eval/{attribute}"));
    let output = run_nix(project, &["eval", "--json", attribute]);
    assert_success(&output, context);
    let text = output_text(&output.stdout);
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("{context}; invalid JSON {text:?}: {error}"))
}

pub(crate) fn run_nix(project: &Path, args: &[&str]) -> Output {
    verify_fixture_checkout_unchanged(project);
    Command::new("nix")
        .current_dir(project)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn `nix {}`: {error}", args.join(" ")))
}

fn validate_store_paths(paths: &[String], context: &str) -> Result<(), String> {
    for path in paths {
        if !path.starts_with("/nix/store/") {
            return Err(format!(
                "{context}; expected Nix store path; actual: {path:?}"
            ));
        }
    }
    Ok(())
}

fn encode_fixture_checkout_path(checkout: &Path) -> String {
    // Percent-encode everything except unreserved URI characters and path
    // separators so the result is safe in both a Nix string and a flake URL.
    let mut encoded = String::new();
    for &byte in checkout.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    encoded
}

fn read_only_mount_options(path: &Path) -> [String; 2] {
    let path = path
        .to_str()
        .unwrap_or_else(|| panic!("fixture mount path should be UTF-8; actual: {path:?}"));
    ["--volume".to_owned(), format!("{path}:{path}:ro")]
}

fn render_fixture_flake(template: &str, checkout: &Path) -> Result<String, String> {
    if !template.contains(FIXTURE_CHECKOUT_PLACEHOLDER) {
        return Err(format!(
            "fixture flake template should contain checkout placeholder '{FIXTURE_CHECKOUT_PLACEHOLDER}'"
        ));
    }
    let checkout = encode_fixture_checkout_path(checkout);
    let rendered = template.replace(FIXTURE_CHECKOUT_PLACEHOLDER, &checkout);
    if rendered.contains(FIXTURE_CHECKOUT_PLACEHOLDER) {
        return Err(format!(
            "fixture flake template rendering left unresolved placeholder '{FIXTURE_CHECKOUT_PLACEHOLDER}'"
        ));
    }
    Ok(rendered)
}

fn update_checkout_hash(hasher: &mut Sha256, bytes: &[u8]) {
    let length =
        u64::try_from(bytes.len()).expect("checkout fingerprint segment length should fit in u64");
    hasher.update(length.to_le_bytes());
    hasher.update(bytes);
}

fn hash_checkout_path(hasher: &mut Sha256, path: &Path) -> Result<(), String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            update_checkout_hash(hasher, b"missing");
            return Ok(());
        }
        Err(error) => {
            return Err(format!("cannot inspect checkout path {path:?}: {error}"));
        }
    };
    if metadata.file_type().is_symlink() {
        update_checkout_hash(hasher, b"symlink");
        let target = fs::read_link(path)
            .map_err(|error| format!("cannot read checkout symlink {path:?}: {error}"))?;
        update_checkout_hash(hasher, target.as_os_str().as_bytes());
    } else if metadata.file_type().is_file() {
        update_checkout_hash(hasher, b"file");
        let kind = if metadata.permissions().mode() & 0o111 != 0 {
            &b"executable"[..]
        } else {
            &b"regular"[..]
        };
        update_checkout_hash(hasher, kind);
        let contents = fs::read(path)
            .map_err(|error| format!("cannot read checkout file {path:?}: {error}"))?;
        update_checkout_hash(hasher, &contents);
    } else if metadata.file_type().is_dir() {
        update_checkout_hash(hasher, b"directory");
    } else {
        update_checkout_hash(hasher, b"other");
    }
    Ok(())
}

fn sanitized_git_command() -> Command {
    let mut command = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CEILING_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        command.env_remove(key);
    }
    command
}

fn hash_tracked_checkout_files(hasher: &mut Sha256, checkout: &Path) -> Result<(), String> {
    let output = sanitized_git_command()
        .current_dir(checkout)
        .args(["ls-files", "-z"])
        .output()
        .map_err(|error| format!("cannot list tracked checkout files in {checkout:?}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cannot list tracked checkout files in {checkout:?}: git ls-files exited with {:?}: {}",
            output.status,
            output_text(&output.stderr)
        ));
    }
    update_checkout_hash(hasher, b"tracked-files");
    for tracked_path in output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        update_checkout_hash(hasher, tracked_path);
        let path = checkout.join(OsStr::from_bytes(tracked_path));
        hash_checkout_path(hasher, &path)?;
    }
    Ok(())
}

fn hash_directory(hasher: &mut Sha256, root: &Path, relative: &Path) -> Result<(), String> {
    let directory = root.join(relative);
    let metadata = fs::symlink_metadata(&directory)
        .map_err(|error| format!("cannot inspect checkout directory {directory:?}: {error}"))?;
    if !metadata.file_type().is_dir() {
        return Err(format!(
            "checkout directory should be a directory; actual: {directory:?}"
        ));
    }
    let mut entries = fs::read_dir(&directory)
        .map_err(|error| format!("cannot read checkout directory {directory:?}: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot read checkout directory {directory:?}: {error}"))?;
    entries.sort_by(|left, right| {
        left.file_name()
            .as_bytes()
            .cmp(right.file_name().as_bytes())
    });
    for entry in entries {
        let name = entry.file_name();
        if name.as_bytes() == b".git" {
            continue;
        }
        let relative = relative.join(&name);
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot inspect checkout path {path:?}: {error}"))?;
        update_checkout_hash(hasher, relative.as_os_str().as_bytes());
        if metadata.file_type().is_dir() {
            update_checkout_hash(hasher, b"directory");
            hash_directory(hasher, root, &relative)?;
        } else {
            hash_checkout_path(hasher, &path)?;
        }
    }
    Ok(())
}

impl CheckoutState {
    fn capture(checkout: &Path) -> Result<Self, String> {
        let mut hasher = Sha256::new();
        hash_tracked_checkout_files(&mut hasher, checkout)?;
        update_checkout_hash(&mut hasher, b"dev-directory");
        hash_directory(&mut hasher, checkout, Path::new("dev"))?;
        Ok(Self {
            checkout: checkout.to_path_buf(),
            fingerprint: hex_encode(&hasher.finalize()),
        })
    }

    fn verify_unchanged(&self) -> Result<(), String> {
        let actual = Self::capture(&self.checkout)?;
        if actual.fingerprint != self.fingerprint {
            return Err(format!(
                "fixture checkout changed after lock generation: checkout {:?} no longer matches the locked fixture inputs; expected fingerprint '{}', actual fingerprint '{}'; rerun the check to regenerate the fixture state",
                self.checkout, self.fingerprint, actual.fingerprint
            ));
        }
        Ok(())
    }
}

fn fixture_checkout_state_path(project: &Path) -> PathBuf {
    project.join(FIXTURE_CHECKOUT_STATE_PATH)
}

fn write_fixture_checkout_state(project: &Path, state: &CheckoutState) {
    let path = fixture_checkout_state_path(project);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap_or_else(|error| {
            panic!("fixture checkout state directory {parent:?} should be creatable: {error}")
        });
    }
    let mut json =
        serde_json::to_string(state).expect("fixture checkout state should serialize as JSON");
    json.push('\n');
    fs::write(&path, json).unwrap_or_else(|error| {
        panic!("fixture checkout state {path:?} should be writable: {error}")
    });
}

fn read_fixture_checkout_state(project: &Path) -> Result<CheckoutState, String> {
    let path = fixture_checkout_state_path(project);
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read fixture checkout state {path:?}: {error}"))?;
    serde_json::from_str(&text)
        .map_err(|error| format!("cannot parse fixture checkout state {path:?}: {error}"))
}

pub(crate) fn verify_fixture_checkout_unchanged(project: &Path) {
    let state = read_fixture_checkout_state(project)
        .unwrap_or_else(|reason| panic!("fixture checkout verification failed: {reason}"));
    state
        .verify_unchanged()
        .unwrap_or_else(|reason| panic!("{reason}"));
}

fn checkout_git_common_dir(checkout: &Path) -> PathBuf {
    let mut command = sanitized_git_command();
    command
        .current_dir(checkout)
        .args(["rev-parse", "--git-common-dir"]);
    let output = run_ok(
        &mut command,
        &format!(
            "fixture checkout resolution failed: cannot resolve git common directory for checkout {checkout:?}"
        ),
    );
    let reported = output_text(&output.stdout).trim().to_owned();
    let common_dir = if Path::new(&reported).is_absolute() {
        PathBuf::from(&reported)
    } else {
        checkout.join(&reported)
    };
    fs::canonicalize(&common_dir).unwrap_or_else(|error| {
        panic!(
            "fixture checkout resolution failed: cannot resolve git common directory {common_dir:?} for checkout {checkout:?}: {error}"
        )
    })
}

fn resolve_nixpkgs_source(checkout: &Path) -> String {
    let _phase = Phase::new("resolve_nixpkgs_source");
    let expression = "(builtins.getFlake (toString ./dev)).inputs.nixpkgs.outPath";
    let mut command = Command::new("nix");
    command
        .current_dir(checkout)
        .args(["eval", "--raw", "--impure", "--expr", expression]);
    let output = run_ok(
        &mut command,
        &format!(
            "fixture nixpkgs source resolution failed: pinned nixpkgs source should resolve on the host from the dev flake input for checkout {checkout:?}; fetching a cold source requires network access or configured substituters"
        ),
    );
    let source = output_text(&output.stdout).trim().to_owned();
    assert!(
        source.starts_with("/nix/store/") && Path::new(&source).is_dir(),
        "fixture nixpkgs source resolution failed: pinned nixpkgs source should be an existing Nix store directory; actual: {source:?}"
    );
    source
}

pub(crate) fn materialize_fixture(project: &Path, podman_options: &[String]) -> String {
    let _phase = Phase::new("materialize_fixture");
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let (checkout, git_common_dir) = {
        let _phase = Phase::new("resolve_checkout");
        let checkout = fs::canonicalize(&repository).unwrap_or_else(|error| {
            panic!("fixture checkout resolution failed for {repository:?}: {error}")
        });
        let git_common_dir = checkout_git_common_dir(&checkout);
        (checkout, git_common_dir)
    };
    let nixpkgs_source = resolve_nixpkgs_source(&checkout);

    let template_path = checkout.join("tests/e2e/fixture/flake.nix");
    let rendered = {
        let _phase = Phase::new("render_fixture_flake");
        let template = fs::read_to_string(&template_path).unwrap_or_else(|error| {
            panic!("fixture template rendering failed: cannot read {template_path:?}: {error}")
        });
        render_fixture_flake(&template, &checkout).unwrap_or_else(|reason| {
            panic!("fixture template rendering failed for checkout {checkout:?}: {reason}")
        })
    };

    let mut fixture_podman_options = podman_options.to_vec();
    fixture_podman_options.extend(read_only_mount_options(&checkout));
    // A linked worktree keeps its Git metadata in a common directory outside
    // the checkout, so mount that read-only too for container-side git inputs.
    if !git_common_dir.starts_with(&checkout) {
        fixture_podman_options.extend(read_only_mount_options(&git_common_dir));
    }

    fs::write(project.join("flake.nix"), rendered).unwrap_or_else(|error| {
        panic!("fixture template rendering failed: cannot write rendered flake.nix: {error}")
    });
    let podman_options_json = serde_json::to_string(&fixture_podman_options)
        .expect("fixture podman options should serialize as JSON");
    fs::write(
        project.join("podman-options.json"),
        format!("{podman_options_json}\n"),
    )
    .expect("fixture podman-options.json should be writable");
    fs::write(project.join(".gitignore"), ".nix-moat/\n")
        .expect("fixture .gitignore should be writable");

    run_git(project, &["init", "-q"], "git init should succeed");
    run_git(
        project,
        &["config", "user.email", "e2e@example.invalid"],
        "git config user.email should succeed",
    );
    run_git(
        project,
        &["config", "user.name", "nix-moat e2e"],
        "git config user.name should succeed",
    );
    run_git(
        project,
        &["add", "-A"],
        "git add for fixture files should succeed",
    );
    run_git(
        project,
        &["commit", "-q", "-m", "fixture"],
        "initial fixture commit should succeed",
    );

    let checkout_state_before_lock = CheckoutState::capture(&checkout).unwrap_or_else(|reason| {
        panic!("fixture locking failed: cannot fingerprint checkout {checkout:?}: {reason}")
    });
    let mut lock_command = Command::new("nix");
    lock_command
        .current_dir(project)
        .args(["flake", "lock", "--allow-dirty-locks"]);
    {
        let _lock_phase = Phase::new("lock_fixture");
        run_ok(
            &mut lock_command,
            "fixture locking failed: fixture flake.lock should be generated from the mounted nix-moat checkout and its dev flake's pinned nixpkgs input; generating a cold lock requires network access or configured substituters",
        );
    }
    let checkout_state = CheckoutState::capture(&checkout).unwrap_or_else(|reason| {
        panic!("fixture locking failed: cannot fingerprint checkout {checkout:?}: {reason}")
    });
    assert_eq!(
        checkout_state, checkout_state_before_lock,
        "fixture locking failed: checkout {checkout:?} changed while generating the fixture lock; rerun the check to regenerate the fixture state"
    );
    run_git(
        project,
        &["add", "flake.lock"],
        "git add for fixture flake.lock should succeed",
    );
    run_git(
        project,
        &["commit", "-q", "-m", "lock"],
        "fixture lock commit should succeed",
    );
    write_fixture_checkout_state(project, &checkout_state);
    nixpkgs_source
}

pub(crate) fn run_git(project: &Path, args: &[&str], context: &str) {
    let mut command = sanitized_git_command();
    command.current_dir(project).args(args);
    let _ = run_ok(&mut command, context);
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        CheckoutState, EvaluatedFixture, FixtureEvaluationKey, fixture_evaluation_cache,
        memoized_fixture_evaluation, read_only_mount_options, render_fixture_flake, run_git,
    };
    use crate::harness::unique_name;

    struct TempCheckout {
        path: PathBuf,
    }

    impl TempCheckout {
        fn new() -> Self {
            let path = std::env::temp_dir().join(unique_name("nix-moat-checkout-state"));
            fs::create_dir_all(path.join("dev"))
                .expect("test checkout dev directory should be creatable");
            fs::write(path.join("flake.nix"), "{ outputs = { self }: {}; }\n")
                .expect("test checkout flake should be writable");
            fs::write(path.join("tracked.txt"), "tracked\n")
                .expect("test checkout tracked file should be writable");
            fs::write(path.join("dev/flake.nix"), "{ outputs = { self }: {}; }\n")
                .expect("test checkout dev flake should be writable");
            run_git(
                &path,
                &["init", "-q"],
                "test checkout git init should succeed",
            );
            run_git(
                &path,
                &["config", "user.email", "e2e@example.invalid"],
                "test checkout git config user.email should succeed",
            );
            run_git(
                &path,
                &["config", "user.name", "nix-moat e2e"],
                "test checkout git config user.name should succeed",
            );
            run_git(
                &path,
                &["add", "-A"],
                "test checkout git add should succeed",
            );
            run_git(
                &path,
                &["commit", "-q", "-m", "initial"],
                "test checkout initial commit should succeed",
            );
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempCheckout {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct FixtureCacheProjectGuard {
        path: PathBuf,
    }

    impl FixtureCacheProjectGuard {
        fn new() -> Self {
            let path = std::env::temp_dir().join(unique_name("nix-moat-fixture-cache"));
            fs::create_dir_all(&path).expect("fixture cache test project should be creatable");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for FixtureCacheProjectGuard {
        fn drop(&mut self) {
            let mut cache = fixture_evaluation_cache();
            cache.retain(|key, _| key.project != self.path);
            drop(cache);
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn fixture_template_uses_checkout_dev_flake_nixpkgs_input() {
        let template = include_str!("../e2e/fixture/flake.nix");
        let checkout = Path::new("/srv/nix-moat");

        let rendered = render_fixture_flake(template, checkout)
            .unwrap_or_else(|reason| panic!("input: committed fixture flake template and checkout {checkout:?}; expected: successful render; actual error: {reason}"));
        let expected_lines = [
            r#"nix-moat.url = "git+file:///srv/nix-moat";"#,
            r#"dev.url = "path:/srv/nix-moat/dev";"#,
            r#"nixpkgs.follows = "dev/nixpkgs";"#,
        ];
        for expected in expected_lines {
            assert!(
                rendered.contains(expected),
                "input: committed fixture flake template and checkout {checkout:?}; expected rendered flake to contain {expected:?}; actual rendered flake: {rendered:?}"
            );
        }
        assert!(
            !rendered.contains("nixpkgs.url"),
            "input: committed fixture flake template and checkout {checkout:?}; expected no top-level nixpkgs URL; actual rendered flake: {rendered:?}"
        );
    }

    #[test]
    fn fixture_template_selects_local_compilation_with_its_own_rust_overlay() {
        let template = include_str!("../e2e/fixture/flake.nix");
        for required in [
            r#"rust-overlay.follows = "dev/rust-overlay";"#,
            "localCompile = true;",
            "rustOverlay = rust-overlay.overlays.default;",
        ] {
            assert!(
                template.contains(required),
                "input: committed fixture flake template; expected template to contain {required:?}; actual template: {template:?}"
            );
        }
        assert!(
            !template.contains("nix-moat.inputs.rust-overlay"),
            "input: committed fixture flake template; expected fixture to use its own overlay input rather than the root flake overlay; actual template: {template:?}"
        );
    }

    #[test]
    fn render_fixture_flake_replaces_every_placeholder_with_concrete_inputs() {
        let template = r#"{
  inputs = {
    nix-moat.url = "git+file://@NIX_MOAT_CHECKOUT@";
    dev.url = "path:@NIX_MOAT_CHECKOUT@/dev";
  };
}"#;
        let checkout = Path::new("/srv/nix-moat");

        let rendered = render_fixture_flake(template, checkout)
            .unwrap_or_else(|reason| panic!("input: template with checkout placeholder; expected: successful render; actual error: {reason}"));
        let expected = r#"{
  inputs = {
    nix-moat.url = "git+file:///srv/nix-moat";
    dev.url = "path:/srv/nix-moat/dev";
  };
}"#;
        assert_eq!(
            rendered, expected,
            "input: template with two checkout placeholders and checkout {checkout:?}; expected rendered concrete inputs: {expected:?}; actual: {rendered:?}"
        );
    }

    #[test]
    fn render_fixture_flake_percent_encodes_unusual_checkout_path() {
        let template = "url = \"git+file://@NIX_MOAT_CHECKOUT@\";";
        let checkout = Path::new("/srv/nix moat/project#1%");

        let rendered = render_fixture_flake(template, checkout)
            .unwrap_or_else(|reason| panic!("input: checkout path {checkout:?}; expected: successful render; actual error: {reason}"));
        let expected = "url = \"git+file:///srv/nix%20moat/project%231%25\";";
        assert_eq!(
            rendered, expected,
            "input: checkout path {checkout:?}; expected encoded flake URL: {expected:?}; actual: {rendered:?}"
        );
    }

    #[test]
    fn render_fixture_flake_encodes_nix_string_metacharacters_and_placeholder_text() {
        let template = "url = \"git+file://@NIX_MOAT_CHECKOUT@\";";
        let checkout = Path::new(r#"/srv/nix"moat/${env}/back\slash/@NIX_MOAT_CHECKOUT@"#);

        let rendered = render_fixture_flake(template, checkout)
            .unwrap_or_else(|reason| panic!("input: checkout path {checkout:?}; expected: successful render; actual error: {reason}"));
        let expected = "url = \"git+file:///srv/nix%22moat/%24%7Benv%7D/back%5Cslash/%40NIX_MOAT_CHECKOUT%40\";";
        assert_eq!(
            rendered, expected,
            "input: checkout path {checkout:?}; expected Nix-string-safe encoded URL: {expected:?}; actual: {rendered:?}"
        );
    }

    #[test]
    fn render_fixture_flake_fails_when_template_lacks_checkout_placeholder() {
        let template = r#"{
  nix-moat.url = "git+file://@UNRESOLVED_PLACEHOLDER@";
}"#;
        let checkout = Path::new("/srv/nix-moat");

        let result = render_fixture_flake(template, checkout);
        let error = match result {
            Ok(rendered) => panic!(
                "input: template with unresolved placeholder @UNRESOLVED_PLACEHOLDER@ and checkout {checkout:?}; expected: Err; actual: Ok({rendered:?})"
            ),
            Err(error) => error,
        };
        assert!(
            error.contains("@NIX_MOAT_CHECKOUT@"),
            "input: template lacking the checkout placeholder and checkout {checkout:?}; expected error identifying expected placeholder; actual error: {error:?}"
        );
    }

    #[test]
    fn checkout_state_detects_tracked_change_after_clean_lock() {
        let checkout = TempCheckout::new();
        let state = CheckoutState::capture(checkout.path()).unwrap_or_else(|reason| {
            panic!(
                "input: clean checkout {:?}; expected: fingerprint capture succeeds; actual error: {reason}",
                checkout.path()
            )
        });
        state.verify_unchanged().unwrap_or_else(|reason| {
            panic!(
                "input: unchanged clean checkout {:?}; expected: verification succeeds; actual error: {reason}",
                checkout.path()
            )
        });
        fs::write(checkout.path().join("tracked.txt"), "changed\n")
            .expect("test checkout tracked file should be writable");

        let error = match state.verify_unchanged() {
            Ok(()) => panic!(
                "input: clean-locked checkout with later tracked change outside dev/; expected: verification error; actual: Ok(())"
            ),
            Err(error) => error,
        };
        assert!(
            error.contains("changed after lock generation") && error.contains("rerun the check"),
            "input: clean-locked checkout with later tracked change outside dev/; expected error explaining rerun; actual error: {error:?}"
        );
    }

    #[test]
    fn checkout_state_detects_tracked_change_after_dirty_lock() {
        let checkout = TempCheckout::new();
        fs::write(checkout.path().join("tracked.txt"), "dirty at lock\n")
            .expect("test checkout tracked file should be writable");
        let state = CheckoutState::capture(checkout.path()).unwrap_or_else(|reason| {
            panic!(
                "input: dirty checkout {:?}; expected: fingerprint capture succeeds; actual error: {reason}",
                checkout.path()
            )
        });
        state.verify_unchanged().unwrap_or_else(|reason| {
            panic!(
                "input: unchanged dirty checkout {:?}; expected: verification succeeds; actual error: {reason}",
                checkout.path()
            )
        });
        fs::write(checkout.path().join("tracked.txt"), "changed again\n")
            .expect("test checkout tracked file should be writable");

        let error = match state.verify_unchanged() {
            Ok(()) => panic!(
                "input: dirty-locked checkout with later tracked change; expected: verification error; actual: Ok(())"
            ),
            Err(error) => error,
        };
        assert!(
            error.contains("changed after lock generation") && error.contains("rerun the check"),
            "input: dirty-locked checkout with later tracked change; expected error explaining rerun; actual error: {error:?}"
        );
    }

    #[test]
    fn checkout_state_detects_new_staged_file_outside_dev() {
        let checkout = TempCheckout::new();
        let state = CheckoutState::capture(checkout.path()).unwrap_or_else(|reason| {
            panic!(
                "input: clean checkout {:?}; expected: fingerprint capture succeeds; actual error: {reason}",
                checkout.path()
            )
        });
        fs::write(checkout.path().join("new-source.txt"), "new\n")
            .expect("test checkout new file should be writable");
        run_git(
            checkout.path(),
            &["add", "new-source.txt"],
            "test checkout git add new file should succeed",
        );

        let error = match state.verify_unchanged() {
            Ok(()) => panic!(
                "input: clean-locked checkout with new staged file outside dev/; expected: verification error; actual: Ok(())"
            ),
            Err(error) => error,
        };
        assert!(
            error.contains("changed after lock generation"),
            "input: clean-locked checkout with new staged file outside dev/; expected change error; actual error: {error:?}"
        );
    }

    #[test]
    fn checkout_state_ignores_untracked_file_outside_dev() {
        let checkout = TempCheckout::new();
        let state = CheckoutState::capture(checkout.path()).unwrap_or_else(|reason| {
            panic!(
                "input: clean checkout {:?}; expected: fingerprint capture succeeds; actual error: {reason}",
                checkout.path()
            )
        });
        fs::write(checkout.path().join("untracked.txt"), "untracked\n")
            .expect("test checkout untracked file should be writable");

        state.verify_unchanged().unwrap_or_else(|reason| {
            panic!(
                "input: checkout with untracked file outside dev/; expected: verification succeeds; actual error: {reason}"
            )
        });
    }

    #[test]
    fn checkout_state_detects_dev_directory_change() {
        let checkout = TempCheckout::new();
        let state = CheckoutState::capture(checkout.path()).unwrap_or_else(|reason| {
            panic!(
                "input: clean checkout {:?}; expected: fingerprint capture succeeds; actual error: {reason}",
                checkout.path()
            )
        });
        fs::write(checkout.path().join("dev/extra.txt"), "extra\n")
            .expect("test checkout dev extra file should be writable");

        let error = match state.verify_unchanged() {
            Ok(()) => panic!(
                "input: checkout with new file under dev/; expected: verification error; actual: Ok(())"
            ),
            Err(error) => error,
        };
        assert!(
            error.contains("changed after lock generation"),
            "input: checkout with new file under dev/; expected change error; actual error: {error:?}"
        );
    }

    #[test]
    fn read_only_mount_options_mount_checkout_at_same_path_read_only() {
        let checkout = Path::new("/srv/nix moat/checkout");

        let options = read_only_mount_options(checkout);
        let expected = [
            "--volume".to_owned(),
            "/srv/nix moat/checkout:/srv/nix moat/checkout:ro".to_owned(),
        ];
        assert_eq!(
            options, expected,
            "input: checkout path {checkout:?}; expected read-only same-path bind mount options: {expected:?}; actual: {options:?}"
        );
    }

    #[test]
    fn evaluated_fixture_context_round_trips() {
        let fixture = EvaluatedFixture {
            image_ref: "localhost/fixture:image".to_owned(),
            fixture_moat_package_paths: vec![
                "/nix/store/44444444444444444444444444444444-moat-package".to_owned(),
            ],
        };

        let encoded = fixture.encode_context();
        let decoded = EvaluatedFixture::decode_context(&encoded);
        assert_eq!(
            decoded, fixture,
            "evaluated fixture context should round-trip; input: {encoded:?}; expected: {fixture:?}; actual: {decoded:?}"
        );
    }

    #[test]
    fn fixture_evaluation_reuses_results_per_known_image_ref_within_process() {
        let project = FixtureCacheProjectGuard::new();
        let project_path = project.path();
        let evaluations = AtomicUsize::new(0);
        let evaluate = || {
            let evaluation = evaluations.fetch_add(1, Ordering::SeqCst) + 1;
            EvaluatedFixture {
                image_ref: format!("evaluated-{evaluation}"),
                fixture_moat_package_paths: Vec::new(),
            }
        };
        let evaluate_cached = |known_image_ref: Option<&str>| {
            memoized_fixture_evaluation(
                FixtureEvaluationKey::new(project_path, known_image_ref),
                evaluate,
            )
        };

        // Workflow: walk through the base state and known image reference states,
        // then return to earlier states within one check process to verify caching.
        let base = evaluate_cached(None);
        assert_eq!(
            base.image_ref, "evaluated-1",
            "input: initial base fixture state; expected image_ref: 'evaluated-1'; actual image_ref: {:?}",
            base.image_ref
        );
        let base_again = evaluate_cached(None);
        assert_eq!(
            base_again.image_ref, "evaluated-1",
            "input: repeated base fixture state; expected image_ref: 'evaluated-1'; actual image_ref: {:?}",
            base_again.image_ref
        );
        let base_evaluations = evaluations.load(Ordering::SeqCst);
        assert_eq!(
            base_evaluations, 1,
            "input: repeated base fixture state; expected evaluation count: 1; actual evaluation count: {base_evaluations}"
        );

        let known_image = evaluate_cached(Some("localhost/fixture:image"));
        assert_eq!(
            known_image.image_ref, "evaluated-2",
            "input: known image reference fixture state; expected image_ref: 'evaluated-2'; actual image_ref: {:?}",
            known_image.image_ref
        );
        let known_image_again = evaluate_cached(Some("localhost/fixture:image"));
        assert_eq!(
            known_image_again.image_ref, "evaluated-2",
            "input: repeated known image reference fixture state; expected image_ref: 'evaluated-2'; actual image_ref: {:?}",
            known_image_again.image_ref
        );

        let other_image = evaluate_cached(Some("localhost/fixture:other-image"));
        assert_eq!(
            other_image.image_ref, "evaluated-3",
            "input: alternate known image reference fixture state; expected image_ref: 'evaluated-3'; actual image_ref: {:?}",
            other_image.image_ref
        );

        let restored_base = evaluate_cached(None);
        assert_eq!(
            restored_base.image_ref, "evaluated-1",
            "input: returning to base fixture state; expected image_ref: 'evaluated-1'; actual image_ref: {:?}",
            restored_base.image_ref
        );
        let distinct_evaluations = evaluations.load(Ordering::SeqCst);
        assert_eq!(
            distinct_evaluations, 3,
            "input: base, known image reference, and alternate known image reference states; expected evaluation count: 3; actual evaluation count: {distinct_evaluations}"
        );
    }
}
