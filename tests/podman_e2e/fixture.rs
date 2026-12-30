//! Fixture project materialization and Nix evaluation helpers.

use std::collections::HashMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::{Phase, assert_success, output_text, run_ok};

const IMAGE_TAG_ATTR: &str = ".#packages.x86_64-linux.image.imageTag";
const FIXTURE_MOAT_PACKAGE_PATHS_ATTR: &str = ".#fixtureMoatPackagePaths.x86_64-linux";
const FIXTURE_CHECKOUT_PLACEHOLDER: &str = "@NIX_MOAT_CHECKOUT@";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EvaluatedFixture {
    pub(crate) image_ref: String,
    pub(crate) fixture_moat_package_paths: Vec<String>,
}

pub(crate) struct MaterializedFixture {
    pub(crate) nixpkgs_source: String,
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

fn find_unresolved_placeholder(text: &str) -> Option<&str> {
    let mut remaining = text;
    while let Some(open) = remaining.find('@') {
        let after_open = &remaining[open + 1..];
        let close = after_open.find('@')?;
        let token = &after_open[..close];
        if !token.is_empty()
            && token
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return Some(&remaining[open..open + close + 2]);
        }
        remaining = &after_open[close + 1..];
    }
    None
}

fn render_fixture_flake(template: &str, checkout: &Path) -> Result<String, String> {
    if !template.contains(FIXTURE_CHECKOUT_PLACEHOLDER) {
        return Err(format!(
            "fixture flake template should contain checkout placeholder '{FIXTURE_CHECKOUT_PLACEHOLDER}'"
        ));
    }
    let checkout = encode_fixture_checkout_path(checkout);
    let rendered = template.replace(FIXTURE_CHECKOUT_PLACEHOLDER, &checkout);
    if let Some(placeholder) = find_unresolved_placeholder(&rendered) {
        return Err(format!(
            "fixture flake template rendering left unresolved placeholder '{placeholder}'"
        ));
    }
    Ok(rendered)
}

fn checkout_git_common_dir(checkout: &Path) -> PathBuf {
    let mut command = Command::new("git");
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

pub(crate) fn materialize_fixture(
    project: &Path,
    podman_options: &[String],
) -> MaterializedFixture {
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
    MaterializedFixture { nixpkgs_source }
}

pub(crate) fn run_git(project: &Path, args: &[&str], context: &str) {
    let mut command = Command::new("git");
    command.current_dir(project).args(args);
    let _ = run_ok(&mut command, context);
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        EvaluatedFixture, FixtureEvaluationKey, fixture_evaluation_cache,
        memoized_fixture_evaluation, read_only_mount_options, render_fixture_flake,
    };
    use crate::harness::unique_name;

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
    fn render_fixture_flake_fails_when_a_placeholder_remains() {
        let template = r#"{
  nix-moat.url = "git+file://@NIX_MOAT_CHECKOUT@";
  other.url = "path:@UNRESOLVED_PLACEHOLDER@/other";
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
            error.contains("@UNRESOLVED_PLACEHOLDER@"),
            "input: template with unresolved placeholder @UNRESOLVED_PLACEHOLDER@ and checkout {checkout:?}; expected error identifying placeholder; actual error: {error:?}"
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
