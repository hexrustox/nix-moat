//! Black-box checks for shared release-tag validation.
//!
//! Each test prepares a temporary Git repository with a committed release
//! manifest and injects a deterministic fixture release environment and a fake
//! release host through the command's replaceable seams, so no Nix rebuild or
//! network access is needed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

use support::process::StdinInput;
use support::workspace::{Workspace, find_program_on_path};

#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;

const MOAT_RELEASE_BIN: &str = env!("CARGO_BIN_EXE_moat-release");
const BETA_TAG: &str = "v0.1.0-beta.1";
const STABLE_TAG: &str = "v0.1.0";
const BETA_URL: &str = "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0-beta.1/nix-moat-0.1.0-x86_64-linux.tar.gz";
const STABLE_URL: &str = "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0/nix-moat-0.1.0-x86_64-linux.tar.gz";
const FIXTURE_FINGERPRINT: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const FIXTURE_ARCHIVE_SRI: &str = "sha256-iZb0JqR0F01/PG4o3/wqy/X+nrCprPCYqhiX+gzJWxs=";
const OTHER_ARCHIVE_SRI: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const GIT_ENV_VARS: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_PREFIX",
];

struct ValidationFixture {
    workspace: Workspace,
    repo: PathBuf,
    environment_log: PathBuf,
    host_log: PathBuf,
    archive_path: PathBuf,
}

impl ValidationFixture {
    fn beta() -> Self {
        Self::new("0.1.0", &default_beta_manifest(), BETA_TAG)
    }

    fn new(cargo_version: &str, manifest: &Value, tag: &str) -> Self {
        let workspace = Workspace::new();
        let sh = find_program_on_path("sh")
            .unwrap_or_else(|| panic!("expected host shell 'sh' on PATH"));
        let repo = workspace.create_project("repo");
        fs::write(
            repo.join("Cargo.toml"),
            format!(
                "[package]\nname = \"nix-moat\"\nversion = \"{cargo_version}\"\nedition = \"2024\"\n"
            ),
        )
        .unwrap_or_else(|error| panic!("input: Cargo.toml; expected written; error: {error}"));
        write_manifest(&repo, manifest);
        run_git(
            &repo,
            &["init", "--quiet"],
            "initialize fixture Git repository",
        );
        run_git(
            &repo,
            &["config", "user.name", "Release Test"],
            "configure Git user name",
        );
        run_git(
            &repo,
            &["config", "user.email", "release@example.invalid"],
            "configure Git user email",
        );
        run_git(
            &repo,
            &["add", "Cargo.toml", "release/manifest.json"],
            "stage fixture repository",
        );
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "release manifest"],
            "commit fixture repository",
        );
        run_git(&repo, &["tag", tag], "create fixture release tag");

        let environment_log = workspace.root().join("environment.log");
        let host_log = workspace.root().join("host.log");
        fs::write(&environment_log, "").expect("environment log should be creatable");
        fs::write(&host_log, "").expect("host log should be creatable");
        let archive_path = workspace.root().join("fixture-archive.tar.gz");
        let environment_script = workspace.install_script(
            "release-environment",
            &sh,
            r#"printf '%s\n' "$*" >> "${FAKE_RELEASE_ENVIRONMENT_LOG:?}"
case "$1" in
  build-archive)
    printf 'fixture beta release archive bytes\n' > "${FAKE_RELEASE_ARCHIVE:?}"
    printf '%s\n' "${FAKE_RELEASE_ARCHIVE:?}"
    ;;
  baseline)
    printf '%s\n' '{"target":"x86_64-linux","glibcVersion":"2.42","libgccVersion":"15.3.0","runtimeSonames":["libc.so.6","libgcc_s.so.1"]}'
    ;;
  source-fingerprint)
    printf '%s\n' "${FAKE_RELEASE_FINGERPRINT:?}"
    ;;
  *)
    printf 'unexpected release environment subcommand: %s\n' "$1" >&2
    exit 2
    ;;
esac"#,
        );
        let host_script = workspace.install_script(
            "release-host",
            &sh,
            "printf '%s\\n' \"$*\" >> \"${FAKE_RELEASE_HOST_LOG:?}\"\nexit 1",
        );
        workspace.register_command_env(
            "NIX_MOAT_RELEASE_ENVIRONMENT",
            environment_script.as_os_str(),
        );
        workspace.register_command_env("NIX_MOAT_RELEASE_HOST", host_script.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_ENVIRONMENT_LOG", environment_log.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_ARCHIVE", archive_path.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_FINGERPRINT", FIXTURE_FINGERPRINT);
        workspace.register_command_env("FAKE_RELEASE_HOST_LOG", host_log.as_os_str());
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
        let mut command = self
            .workspace
            .prepare_command(MOAT_RELEASE_BIN, &self.repo)
            .args(args)
            .build();
        for key in GIT_ENV_VARS {
            command.env_remove(key);
        }
        command.output().unwrap_or_else(|error| {
            panic!("input: args {args:?}; expected moat-release to spawn; error: {error}")
        })
    }

    fn install_recorded_tool(&self, name: &str, log_name: &str, body: &str) -> PathBuf {
        let sh = find_program_on_path("sh")
            .unwrap_or_else(|| panic!("expected host shell 'sh' on PATH"));
        let log = self.workspace.root().join(log_name);
        fs::write(&log, "").expect("tool log should be creatable");
        let env_var = format!(
            "FAKE_{}_LOG",
            name.to_ascii_uppercase().replace(['-', '.'], "_")
        );
        self.workspace
            .register_command_env(env_var.as_str(), log.as_os_str());
        let script_body = format!("printf '%s\\n' \"$*\" >> \"${{{env_var}:?}}\"\n{body}");
        self.workspace.install_tool(name, &sh, &script_body);
        log
    }

    fn install_pre_push_tools(&self) -> (PathBuf, PathBuf) {
        let task_log = self.install_recorded_tool("task", "task.log", "");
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
        (task_log, moat_release_log)
    }

    fn run_pre_push(&self, refs: &str) -> Output {
        let sh = find_program_on_path("sh")
            .unwrap_or_else(|| panic!("expected host shell 'sh' on PATH"));
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("release/pre-push.sh");
        let mut command = self.workspace.prepare_command(sh, &self.repo).arg(script);
        for key in GIT_ENV_VARS {
            command = command.env_remove(key);
        }
        command.run_with_stdin(
            StdinInput::Bytes(refs.as_bytes().to_vec()),
            "run release pre-push script",
        )
    }
}

fn default_beta_manifest() -> Value {
    json!({
        "schemaVersion": 1,
        "version": "0.1.0",
        "target": "x86_64-linux",
        "url": BETA_URL,
        "sha256": FIXTURE_ARCHIVE_SRI,
        "sourceFingerprint": FIXTURE_FINGERPRINT,
        "runtime": {
            "minimumVersions": {
                "glibc": "2.42",
                "libgcc": "15.3.0"
            },
            "requiredSonames": [
                "libc.so.6",
                "libgcc_s.so.1"
            ]
        }
    })
}

fn write_manifest(repo: &Path, manifest: &Value) {
    let mut text = serde_json::to_string_pretty(manifest)
        .unwrap_or_else(|error| panic!("input: manifest; expected JSON; error: {error}"));
    text.push('\n');
    fs::create_dir_all(repo.join("release")).expect("release directory should be creatable");
    fs::write(repo.join("release/manifest.json"), text)
        .expect("fixture release manifest should be writable");
}

fn run_git(repo: &Path, args: &[&str], context: &str) -> Output {
    let mut command = Command::new("git");
    command.current_dir(repo).args(args);
    for key in GIT_ENV_VARS {
        command.env_remove(key);
    }
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{context}; expected git to spawn; error: {error}"));
    assert!(
        output.status.success(),
        "{context}; expected success; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_stdout(repo: &Path, args: &[&str], context: &str) -> String {
    let output = run_git(repo, args, context);
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn read_calls(path: &Path, tool: &str) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_else(|error| {
            panic!("input: {tool} log {path:?}; expected readable; error: {error}")
        })
        .lines()
        .map(str::to_owned)
        .collect()
}

fn assert_failure_contains(output: &Output, expected: &[&str], context: &str) {
    assert!(
        !output.status.success(),
        "{context}; expected failure; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for fragment in expected {
        assert!(
            stderr.contains(fragment),
            "{context}; expected stderr containing {fragment:?}; actual stderr: {stderr:?}"
        );
    }
    for line in stderr.lines() {
        if let Some(start) = line.find("moat-release:") {
            assert!(
                !line[start..].trim_end().ends_with('.'),
                "{context}; expected no trailing period in error message; actual line: {line:?}"
            );
        }
    }
}

fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected success; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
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
        let mut manifest = default_beta_manifest();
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
    let mut manifest = default_beta_manifest();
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
                let mut manifest = default_beta_manifest();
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
            default_beta_manifest(),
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
                let mut manifest = default_beta_manifest();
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
                let mut manifest = default_beta_manifest();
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
                let mut manifest = default_beta_manifest();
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
    let mut manifest = default_beta_manifest();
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
    let mut manifest = default_beta_manifest();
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
    let mut dirty_manifest = default_beta_manifest();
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
    let mut manifest = default_beta_manifest();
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
fn pre_push_routes_release_tags_through_validation_without_running_check_or_pushing() {
    let fixture = ValidationFixture::beta();
    let (task_log, moat_release_log) = fixture.install_pre_push_tools();
    let remote = fixture.workspace.root().join("remote.git");
    run_git(
        fixture.workspace.root(),
        &[
            "init",
            "--bare",
            "--quiet",
            remote.to_string_lossy().as_ref(),
        ],
        "create bare pre-push remote",
    );
    run_git(
        fixture.repo(),
        &["remote", "add", "origin", remote.to_string_lossy().as_ref()],
        "configure pre-push remote",
    );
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
    let remote_refs = git_stdout(
        fixture.workspace.root(),
        &[
            "--git-dir",
            remote.to_string_lossy().as_ref(),
            "for-each-ref",
        ],
        "list remote refs after pre-push routing",
    );
    assert_eq!(
        remote_refs, "",
        "input: release tag push; expected pre-push not to push; actual remote refs: {remote_refs:?}"
    );
}

#[test]
fn pre_push_runs_check_for_ordinary_branch_push_without_rebuilding_release_archive() {
    let fixture = ValidationFixture::beta();
    let (task_log, moat_release_log) = fixture.install_pre_push_tools();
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
        let (task_log, _moat_release_log) = fixture.install_pre_push_tools();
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
