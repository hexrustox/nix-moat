//! Black-box checks for shared release-tag validation.
//!
//! Each test prepares a temporary Git repository with a committed release
//! manifest and injects a deterministic fixture release environment and a fake
//! release host through the command's replaceable seams, so no Nix rebuild or
//! network access is needed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::{Value, json};

use support::process::StdinInput;
use support::release::{
    BETA_TAG, BETA_URL, FIXTURE_ARCHIVE_SRI, FIXTURE_FINGERPRINT, GIT_ENV_VARS, MOAT_RELEASE_BIN,
    STABLE_TAG, STABLE_URL, add_bare_remote, assert_failure_contains, assert_success, git_stdout,
    initialize_repository, install_archive_release_environment, install_rejecting_release_host,
    manifest, prepare_release_command, read_calls, remote_refs, run_git, shell, write_manifest,
};
use support::workspace::Workspace;

#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;

const OTHER_ARCHIVE_SRI: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

struct ValidationFixture {
    workspace: Workspace,
    repo: PathBuf,
    environment_log: PathBuf,
    host_log: PathBuf,
    archive_path: PathBuf,
}

impl ValidationFixture {
    fn beta() -> Self {
        Self::new("0.1.0", &manifest(BETA_URL), BETA_TAG)
    }

    fn new(cargo_version: &str, manifest: &Value, tag: &str) -> Self {
        let workspace = Workspace::new();
        let repo = initialize_repository(
            &workspace,
            cargo_version,
            Some(manifest),
            "release manifest",
            Some(tag),
        );
        let environment_log = workspace.root().join("environment.log");
        let host_log = workspace.root().join("host.log");
        let archive_path = workspace.root().join("fixture-archive.tar.gz");
        let sh = shell();
        install_archive_release_environment(
            &workspace,
            &sh,
            &environment_log,
            &archive_path,
            FIXTURE_FINGERPRINT,
        );
        install_rejecting_release_host(&workspace, &sh, &host_log);
        Self {
            workspace,
            repo,
            environment_log,
            host_log,
            archive_path,
        }
    }

    fn repo(&self) -> &Path {
        &self.repo
    }

    fn head(&self) -> String {
        git_stdout(&self.repo, &["rev-parse", "HEAD"], "read fixture HEAD")
            .trim()
            .to_owned()
    }

    fn manifest_path(&self) -> PathBuf {
        self.repo.join("release/manifest.json")
    }

    fn manifest_text(&self) -> String {
        fs::read_to_string(self.manifest_path()).unwrap_or_else(|error| {
            panic!(
                "input: release manifest {:?}; expected readable; actual error: {error}",
                self.manifest_path()
            )
        })
    }

    fn environment_calls(&self) -> Vec<String> {
        read_calls(&self.environment_log, "release environment")
    }

    fn host_calls(&self) -> Vec<String> {
        read_calls(&self.host_log, "release host")
    }

    fn run_validate(&self, tag: &str) -> Output {
        self.run_release(&["validate-tag", tag])
    }

    fn run_validate_commit(&self, tag: &str, commit: &str) -> Output {
        self.run_release(&["validate-tag", tag, "--commit", commit])
    }

    fn run_release(&self, args: &[&str]) -> Output {
        prepare_release_command(&self.workspace, &self.repo, args)
            .run(&format!("run moat-release {args:?}"))
    }

    fn install_recorded_tool(&self, name: &str, log_name: &str, body: &str) -> PathBuf {
        let log = self.workspace.root().join(log_name);
        fs::write(&log, "").expect("tool log should be creatable");
        let env_var = format!(
            "FAKE_{}_LOG",
            name.to_ascii_uppercase().replace(['-', '.'], "_")
        );
        self.workspace
            .register_command_env(env_var.as_str(), log.as_os_str());
        let script_body = format!("printf '%s\\n' \"$*\" >> \"${{{env_var}:?}}\"\n{body}");
        self.workspace.install_tool(name, &shell(), &script_body);
        log
    }

    fn install_pre_push_tools(&self) -> (PathBuf, PathBuf, PathBuf) {
        let task_env_log = self.workspace.root().join("task-env.log");
        fs::write(&task_env_log, "").expect("task env log should be creatable");
        self.workspace
            .register_command_env("FAKE_TASK_ENV_LOG", task_env_log.as_os_str());
        let task_log = self.install_recorded_tool(
            "task",
            "task.log",
            "printf '%s\\n' \"${NIX_MOAT_SKIP_RELEASE_ARCHIVE_TESTS-}\" >> \"${FAKE_TASK_ENV_LOG:?}\"",
        );
        let moat_release_log = self.install_recorded_tool(
            "moat-release",
            "moat-release.log",
            "exec \"${REAL_MOAT_RELEASE_BIN:?}\" \"$@\"",
        );
        self.workspace
            .register_command_env("REAL_MOAT_RELEASE_BIN", MOAT_RELEASE_BIN);
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("release/pre-push.sh");
        assert!(
            script.is_file(),
            "input: pre-push script {script:?}; expected existing entry script"
        );
        (task_log, task_env_log, moat_release_log)
    }

    fn run_pre_push(&self, refs: &str) -> Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("release/pre-push.sh");
        let mut command = self
            .workspace
            .prepare_command(shell(), &self.repo)
            .arg(script);
        for key in GIT_ENV_VARS {
            command = command.env_remove(key);
        }
        command.run_with_stdin(
            StdinInput::Bytes(refs.as_bytes().to_vec()),
            "run release pre-push script",
        )
    }
}

#[test]
fn matching_beta_rebuild_is_accepted_without_contacting_release_host() {
    let fixture = ValidationFixture::beta();
    let original_head = fixture.head();
    let original_manifest = fixture.manifest_text();

    let output = fixture.run_validate(BETA_TAG);

    assert_success(
        &output,
        "input: matching beta tag and manifest; expected validation to accept the rebuilt archive",
    );
    assert_eq!(
        fixture.head(),
        original_head,
        "input: validated beta tag; expected repository HEAD unchanged"
    );
    assert_eq!(
        fixture.manifest_text(),
        original_manifest,
        "input: validated beta tag; expected release manifest unchanged"
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: validated beta tag; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
    let environment_calls = fixture.environment_calls();
    assert!(
        environment_calls
            .iter()
            .any(|call| call.starts_with("source-fingerprint ")),
        "input: validated beta tag; expected source fingerprint computation; actual calls: {environment_calls:?}"
    );
    assert!(
        environment_calls
            .iter()
            .any(|call| call.starts_with("build-archive ")),
        "input: validated beta tag; expected archive rebuild; actual calls: {environment_calls:?}"
    );
    assert!(
        fixture.archive_path.is_file(),
        "input: rebuilt archive {:?}; expected fixture environment to produce it",
        fixture.archive_path
    );
}

#[test]
fn malformed_release_tags_are_rejected_before_rebuild_or_host_contact() {
    for (case, tag) in [
        ("missing v prefix", "0.1.0"),
        ("multiple beta revision suffix", "v0.1.0-beta.2"),
        ("missing beta revision", "v0.1.0-beta"),
        ("non-beta prerelease channel", "v0.1.0-rc.1"),
        ("too few version parts", "v0.1"),
        ("leading zero version part", "v01.0.0"),
    ] {
        let fixture = ValidationFixture::beta();

        let output = fixture.run_validate(tag);

        assert_failure_contains(
            &output,
            &[
                "invalid release tag",
                tag,
                "expected",
                "v0.1.0-beta.1",
                "v0.1.0",
            ],
            &format!("input: {case} tag {tag:?}; expected malformed tag rejection"),
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no release environment call; actual calls: {:?}",
            fixture.environment_calls()
        );
        assert!(
            fixture.host_calls().is_empty(),
            "input: {case}; expected no release host contact; actual calls: {:?}",
            fixture.host_calls()
        );
    }
}

#[test]
fn wrong_cargo_version_is_rejected_before_rebuild_or_host_contact() {
    for (case, cargo_version, tag) in [
        ("cargo version behind tag", "0.1.0", "v0.2.0-beta.1"),
        ("cargo version ahead of tag", "0.2.0", BETA_TAG),
    ] {
        let tag_version = if tag == BETA_TAG { "0.1.0" } else { "0.2.0" };
        let mut manifest = manifest(BETA_URL);
        manifest["version"] = json!(tag_version);
        manifest["url"] = json!(format!(
            "https://github.com/hexrustox/nix-moat/releases/download/{tag}/nix-moat-{tag_version}-x86_64-linux.tar.gz"
        ));
        let fixture = ValidationFixture::new(cargo_version, &manifest, tag);

        let output = fixture.run_validate(tag);

        assert_failure_contains(
            &output,
            &[
                "invalid release tag",
                "Cargo package version",
                cargo_version,
                tag_version,
            ],
            &format!("input: {case}; expected Cargo version mismatch rejection"),
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no release environment call; actual calls: {:?}",
            fixture.environment_calls()
        );
        assert!(
            fixture.host_calls().is_empty(),
            "input: {case}; expected no release host contact; actual calls: {:?}",
            fixture.host_calls()
        );
    }
}

#[test]
fn matching_stable_rebuild_is_accepted_without_contacting_release_host() {
    let mut manifest = manifest(BETA_URL);
    manifest["url"] = json!(STABLE_URL);
    let fixture = ValidationFixture::new("0.1.0", &manifest, STABLE_TAG);
    let original_manifest = fixture.manifest_text();

    let output = fixture.run_validate(STABLE_TAG);

    assert_success(
        &output,
        "input: matching stable tag, manifest, and rebuilt archive; expected validation acceptance",
    );
    assert_eq!(
        fixture.manifest_text(),
        original_manifest,
        "input: validated stable tag; expected manifest unchanged"
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: validated stable tag; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
    let environment_calls = fixture.environment_calls();
    let snapshot = environment_calls_root(&environment_calls);
    assert!(
        environment_calls.contains(&format!("build-archive {snapshot} 0.1.0 x86_64-linux")),
        "input: validated stable tag; expected archive rebuild for version 0.1.0 and x86_64-linux; actual calls: {environment_calls:?}"
    );
}

fn environment_calls_root(calls: &[String]) -> String {
    calls
        .iter()
        .find_map(|call| call.strip_prefix("build-archive "))
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| {
            panic!("input: environment calls {calls:?}; expected build-archive call")
        })
        .to_owned()
}

#[test]
fn mismatched_manifest_version_channel_and_url_are_rejected_before_rebuild() {
    let cases: [(&str, Value, &str, &[&str]); 5] = [
        (
            "beta tag with stable URL",
            {
                let mut manifest = manifest(BETA_URL);
                manifest["url"] = json!(STABLE_URL);
                manifest
            },
            BETA_TAG,
            &[
                "invalid release manifest",
                "manifest URL channel",
                "stable",
                BETA_TAG,
            ],
        ),
        (
            "stable tag with beta URL",
            manifest(BETA_URL),
            STABLE_TAG,
            &[
                "invalid release manifest",
                "manifest URL channel",
                "beta",
                STABLE_TAG,
            ],
        ),
        (
            "manifest version does not match tag",
            {
                let mut manifest = manifest(BETA_URL);
                manifest["version"] = json!("0.2.0");
                manifest
            },
            BETA_TAG,
            &[
                "invalid release manifest",
                "manifest version",
                "0.2.0",
                "0.1.0",
            ],
        ),
        (
            "URL archive filename does not match version",
            {
                let mut manifest = manifest(BETA_URL);
                manifest["url"] = json!(
                    "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0-beta.1/wrong.tar.gz"
                );
                manifest
            },
            BETA_TAG,
            &[
                "invalid release manifest",
                "URL archive filename",
                "wrong.tar.gz",
                "nix-moat-0.1.0-x86_64-linux.tar.gz",
            ],
        ),
        (
            "URL tag version does not match manifest version",
            {
                let mut manifest = manifest(BETA_URL);
                manifest["url"] = json!(
                    "https://github.com/hexrustox/nix-moat/releases/download/v0.2.0-beta.1/nix-moat-0.1.0-x86_64-linux.tar.gz"
                );
                manifest
            },
            BETA_TAG,
            &[
                "invalid release manifest",
                "manifest URL tag",
                "0.2.0",
                "0.1.0",
            ],
        ),
    ];
    for (case, manifest, tag, expected) in cases {
        let fixture = ValidationFixture::new("0.1.0", &manifest, tag);

        let output = fixture.run_validate(tag);

        assert_failure_contains(
            &output,
            expected,
            &format!("input: {case}; expected manifest consistency rejection"),
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no release environment call; actual calls: {:?}",
            fixture.environment_calls()
        );
        assert!(
            fixture.host_calls().is_empty(),
            "input: {case}; expected no release host contact; actual calls: {:?}",
            fixture.host_calls()
        );
    }
}

#[test]
fn mismatched_source_fingerprint_is_rejected_before_archive_rebuild() {
    let mut manifest = manifest(BETA_URL);
    let mismatched_fingerprint = "f".repeat(64);
    manifest["sourceFingerprint"] = json!(mismatched_fingerprint);
    let fixture = ValidationFixture::new("0.1.0", &manifest, BETA_TAG);

    let output = fixture.run_validate(BETA_TAG);

    assert_failure_contains(
        &output,
        &[
            "invalid release manifest",
            "source fingerprint",
            FIXTURE_FINGERPRINT,
            &mismatched_fingerprint,
            "does not match",
        ],
        "input: mismatched source fingerprint; expected fingerprint rejection",
    );
    let environment_calls = fixture.environment_calls();
    assert!(
        environment_calls
            .iter()
            .any(|call| call.starts_with("source-fingerprint ")),
        "input: mismatched source fingerprint; expected fingerprint computation; actual calls: {environment_calls:?}"
    );
    assert!(
        !environment_calls
            .iter()
            .any(|call| call.starts_with("build-archive ")),
        "input: mismatched source fingerprint; expected no archive rebuild; actual calls: {environment_calls:?}"
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: mismatched source fingerprint; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
}

#[test]
fn mismatched_rebuilt_archive_hash_is_rejected_without_host_contact() {
    let mut manifest = manifest(BETA_URL);
    manifest["sha256"] = json!(OTHER_ARCHIVE_SRI);
    let fixture = ValidationFixture::new("0.1.0", &manifest, BETA_TAG);

    let output = fixture.run_validate(BETA_TAG);

    assert_failure_contains(
        &output,
        &[
            "cannot verify",
            "rebuild of release tag",
            BETA_TAG,
            "rebuilt archive hash",
            FIXTURE_ARCHIVE_SRI,
            OTHER_ARCHIVE_SRI,
            "does not match manifest hash",
        ],
        "input: rebuilt archive hash differs from manifest; expected hash mismatch rejection",
    );
    assert!(
        fixture
            .environment_calls()
            .iter()
            .any(|call| call.starts_with("build-archive ")),
        "input: mismatched rebuilt hash; expected archive rebuild attempt; actual calls: {:?}",
        fixture.environment_calls()
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: mismatched rebuilt hash; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
}

#[test]
fn validation_uses_tagged_commit_instead_of_dirty_worktree_or_newer_head() {
    let fixture = ValidationFixture::beta();
    fs::write(
        fixture.repo().join("Cargo.toml"),
        "[package]\nname = \"nix-moat\"\nversion = \"9.9.9\"\nedition = \"2024\"\n",
    )
    .expect("fixture Cargo.toml should be writable");
    let mut dirty_manifest = manifest(BETA_URL);
    dirty_manifest["version"] = json!("9.9.9");
    dirty_manifest["url"] = json!(
        "https://github.com/hexrustox/nix-moat/releases/download/v9.9.9-beta.1/nix-moat-9.9.9-x86_64-linux.tar.gz"
    );
    write_manifest(fixture.repo(), &dirty_manifest);
    fs::write(fixture.repo().join("untracked.txt"), "untracked\n")
        .expect("fixture untracked file should be writable");

    let output = fixture.run_validate(BETA_TAG);

    assert_success(
        &output,
        "input: dirty worktree with tagged commit intact; expected validation of tagged commit",
    );
    let source_call = fixture
        .environment_calls()
        .into_iter()
        .find(|call| call.starts_with("source-fingerprint "))
        .unwrap_or_else(|| panic!("expected source-fingerprint environment call"));
    let snapshot = source_call
        .strip_prefix("source-fingerprint ")
        .expect("source-fingerprint call should carry snapshot path");
    assert_ne!(
        snapshot,
        fixture.repo().to_string_lossy(),
        "input: validated release tag; expected release environment to inspect a clean tagged snapshot rather than the working tree"
    );
}

#[test]
fn explicit_commit_selects_that_commit_instead_of_the_local_tag_ref() {
    let fixture = ValidationFixture::beta();
    fs::write(
        fixture.repo().join("Cargo.toml"),
        "[package]\nname = \"nix-moat\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
    )
    .expect("fixture Cargo.toml should be writable");
    let mut manifest = manifest(BETA_URL);
    manifest["version"] = json!("0.2.0");
    manifest["url"] = json!(
        "https://github.com/hexrustox/nix-moat/releases/download/v0.2.0-beta.1/nix-moat-0.2.0-x86_64-linux.tar.gz"
    );
    write_manifest(fixture.repo(), &manifest);
    run_git(
        fixture.repo(),
        &["add", "Cargo.toml", "release/manifest.json"],
        "stage fixture version bump",
    );
    run_git(
        fixture.repo(),
        &["commit", "--quiet", "-m", "bump fixture version"],
        "commit fixture version bump",
    );
    let later_head = fixture.head();

    let output = fixture.run_validate_commit(BETA_TAG, &later_head);

    assert_failure_contains(
        &output,
        &[
            "invalid release tag",
            "Cargo package version",
            "0.2.0",
            "0.1.0",
        ],
        "input: explicit commit with Cargo 0.2.0 and beta tag v0.1.0-beta.1; expected selected commit validation failure",
    );
    assert!(
        fixture.environment_calls().is_empty(),
        "input: mismatched Cargo version in explicit commit; expected no release environment call; actual calls: {:?}",
        fixture.environment_calls()
    );
}

#[test]
fn missing_local_tag_ref_is_rejected_without_falling_back_to_head() {
    let fixture = ValidationFixture::beta();

    let output = fixture.run_validate("v0.2.0-beta.1");

    assert_failure_contains(
        &output,
        &[
            "cannot resolve",
            "local tag ref for release tag 'v0.2.0-beta.1'",
            "'--commit'",
            "create the local release tag",
        ],
        "input: valid-form tag without a local tag ref; expected resolution failure instead of HEAD fallback",
    );
    assert!(
        fixture.environment_calls().is_empty(),
        "input: missing local tag ref; expected no release environment call; actual calls: {:?}",
        fixture.environment_calls()
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: missing local tag ref; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
}

#[test]
fn explicit_commit_validates_without_a_local_tag_ref() {
    let fixture = ValidationFixture::beta();
    let head = fixture.head();
    run_git(
        fixture.repo(),
        &["tag", "--delete", BETA_TAG],
        "remove fixture beta tag",
    );

    let output = fixture.run_validate_commit(BETA_TAG, &head);

    assert_success(
        &output,
        "input: explicit commit without local tag ref; expected CI/pre-push validation path to succeed",
    );
    assert!(
        fixture
            .environment_calls()
            .iter()
            .any(|call| call.starts_with("build-archive ")),
        "input: explicit commit without local tag; expected archive rebuild; actual calls: {:?}",
        fixture.environment_calls()
    );
}

#[test]
fn manifest_without_optional_schema_version_and_target_is_accepted() {
    let mut manifest = manifest(BETA_URL);
    let Some(object) = manifest.as_object_mut() else {
        panic!("input: beta manifest; expected object; actual: {manifest:?}");
    };
    object.remove("schemaVersion");
    object.remove("target");
    let fixture = ValidationFixture::new("0.1.0", &manifest, BETA_TAG);

    let output = fixture.run_validate(BETA_TAG);

    assert_success(
        &output,
        "input: manifest without optional schemaVersion and target; expected Rust reader defaults to match Nix",
    );
}

#[test]
fn malformed_near_miss_sri_hashes_are_rejected_before_rebuild() {
    let malformed_hashes = [
        ("short digest", "sha256-a".to_owned()),
        ("bad padding", "sha256-AAAA====".to_owned()),
        ("short base64 length", format!("sha256-{}=", "A".repeat(42))),
        (
            "non-canonical final base64 character",
            format!("sha256-{}B=", "A".repeat(42)),
        ),
    ];
    for (case, malformed_hash) in malformed_hashes {
        let mut manifest = manifest(BETA_URL);
        manifest["sha256"] = json!(malformed_hash);
        let fixture = ValidationFixture::new("0.1.0", &manifest, BETA_TAG);

        let output = fixture.run_validate(BETA_TAG);

        let expected = [
            "invalid release manifest",
            "sha256",
            "SRI SHA-256",
            malformed_hash.as_str(),
        ];
        assert_failure_contains(
            &output,
            &expected,
            &format!(
                "input: malformed manifest sha256 {malformed_hash:?} ({case}); expected strict SRI rejection"
            ),
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no release environment call; actual calls: {:?}",
            fixture.environment_calls()
        );
        assert!(
            fixture.host_calls().is_empty(),
            "input: {case}; expected no release host contact; actual calls: {:?}",
            fixture.host_calls()
        );
    }
}

#[test]
fn pre_push_routes_release_tags_through_validation_without_running_check_or_pushing() {
    let fixture = ValidationFixture::beta();
    let (task_log, task_env_log, moat_release_log) = fixture.install_pre_push_tools();
    let remote = add_bare_remote(&fixture.workspace, fixture.repo());
    let head = fixture.head();
    let zeros = "0".repeat(40);
    let refs = format!("refs/tags/{BETA_TAG} {head} refs/tags/{BETA_TAG} {zeros}\n");

    let output = fixture.run_pre_push(&refs);

    assert_success(
        &output,
        "input: release tag push refs; expected shared validation to accept the tag",
    );
    assert!(
        read_calls(&task_log, "task").is_empty(),
        "input: release tag push; expected ordinary check not to run; actual task calls: {:?}",
        read_calls(&task_log, "task")
    );
    assert!(
        read_calls(&task_env_log, "task environment").is_empty(),
        "input: release tag push; expected no task environment invocation; actual calls: {:?}",
        read_calls(&task_env_log, "task environment")
    );
    let moat_release_calls = read_calls(&moat_release_log, "moat-release");
    assert_eq!(
        moat_release_calls,
        vec![format!("validate-tag {BETA_TAG} --commit {head}")],
        "input: release tag push; expected pre-push to call shared validate-tag for the pushed commit; actual calls: {moat_release_calls:?}"
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: release tag push; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
    assert!(
        fixture
            .environment_calls()
            .iter()
            .any(|call| call.starts_with("build-archive ")),
        "input: release tag push; expected release archive rebuild; actual calls: {:?}",
        fixture.environment_calls()
    );
    let refs = remote_refs(&remote);
    assert_eq!(
        refs, "",
        "input: release tag push; expected pre-push not to push; actual remote refs: {refs:?}"
    );
}

#[test]
fn pre_push_runs_check_for_ordinary_branch_push_without_rebuilding_release_archive() {
    let fixture = ValidationFixture::beta();
    let (task_log, task_env_log, moat_release_log) = fixture.install_pre_push_tools();
    let original_head = fixture.head();
    let zeros = "0".repeat(40);
    let refs = format!("refs/heads/main {original_head} refs/heads/main {zeros}\n");

    let output = fixture.run_pre_push(&refs);

    assert_success(
        &output,
        "input: ordinary branch push refs; expected existing check path",
    );
    assert_eq!(
        read_calls(&task_log, "task"),
        vec!["check"],
        "input: ordinary branch push; expected existing task check behavior"
    );
    assert_eq!(
        read_calls(&task_env_log, "task environment"),
        vec!["1"],
        "input: ordinary branch push; expected task check to skip release-archive-building tests"
    );
    assert!(
        read_calls(&moat_release_log, "moat-release").is_empty(),
        "input: ordinary branch push; expected no release tag validation; actual calls: {:?}",
        read_calls(&moat_release_log, "moat-release")
    );
    assert!(
        fixture.environment_calls().is_empty(),
        "input: ordinary branch push; expected no release environment call or archive rebuild; actual calls: {:?}",
        fixture.environment_calls()
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: ordinary branch push; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
    assert!(
        !fixture.archive_path.exists(),
        "input: ordinary branch push; expected no rebuilt release archive; actual archive path exists: {:?}",
        fixture.archive_path
    );
    assert_eq!(
        fixture.head(),
        original_head,
        "input: ordinary branch push; expected repository HEAD unchanged"
    );
}

#[test]
fn pre_push_rejects_malformed_release_like_tags_without_check_or_host_contact() {
    for tag in ["v0.1.0-beta.2", "v0.1.0-beta"] {
        let fixture = ValidationFixture::beta();
        let (task_log, task_env_log, _moat_release_log) = fixture.install_pre_push_tools();
        let head = fixture.head();
        let zeros = "0".repeat(40);
        let refs = format!("refs/tags/{tag} {head} refs/tags/{tag} {zeros}\n");

        let output = fixture.run_pre_push(&refs);

        assert_failure_contains(
            &output,
            &["invalid release tag", tag, "expected"],
            &format!("input: malformed release-like tag {tag:?} push; expected rejection"),
        );
        assert!(
            read_calls(&task_log, "task").is_empty(),
            "input: malformed release-like tag {tag:?}; expected no ordinary check; actual task calls: {:?}",
            read_calls(&task_log, "task")
        );
        assert!(
            read_calls(&task_env_log, "task environment").is_empty(),
            "input: malformed release-like tag {tag:?}; expected no task environment invocation; actual calls: {:?}",
            read_calls(&task_env_log, "task environment")
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: malformed release-like tag {tag:?}; expected no release environment call; actual calls: {:?}",
            fixture.environment_calls()
        );
        assert!(
            fixture.host_calls().is_empty(),
            "input: malformed release-like tag {tag:?}; expected no release host contact; actual calls: {:?}",
            fixture.host_calls()
        );
    }
}
