//! Black-box checks for the local beta release command.
//!
//! Each test prepares a temporary Git repository and injects a deterministic
//! fixture release environment and a fake release host through the command's
//! replaceable seams, so no Nix rebuild or network access is needed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

use support::workspace::{Workspace, find_program_on_path};

#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;

const MOAT_RELEASE_BIN: &str = env!("CARGO_BIN_EXE_moat-release");
const BETA_TAG: &str = "v0.1.0-beta.1";
const FIXTURE_FINGERPRINT: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const FIXTURE_ARCHIVE_BYTES: &str = "fixture beta release archive bytes\n";

struct ReleaseFixture {
    workspace: Workspace,
    repo: PathBuf,
    environment_log: PathBuf,
    host_log: PathBuf,
    archive_path: PathBuf,
}

impl ReleaseFixture {
    fn new(cargo_version: &str) -> Self {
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
        run_git(&repo, &["add", "Cargo.toml"], "stage fixture Cargo.toml");
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "initial"],
            "commit fixture repository",
        );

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

    fn run_beta(&self, tag: &str) -> Output {
        self.workspace
            .prepare_command(MOAT_RELEASE_BIN, &self.repo)
            .args(["beta", tag])
            .run("run moat-release beta")
    }

    fn run_beta_with_environment(&self, tag: &str, environment_script: &Path) -> Output {
        self.workspace
            .prepare_command(MOAT_RELEASE_BIN, &self.repo)
            .args(["beta", tag])
            .env("NIX_MOAT_RELEASE_ENVIRONMENT", environment_script)
            .run("run moat-release beta with overridden environment")
    }

    fn install_tool(&self, name: &str, body: &str) -> PathBuf {
        let sh = find_program_on_path("sh")
            .unwrap_or_else(|| panic!("expected host shell 'sh' on PATH"));
        self.workspace.install_tool(name, &sh, body)
    }

    fn commit_count(&self) -> usize {
        git_stdout(
            &self.repo,
            &["rev-list", "--count", "HEAD"],
            "count fixture commits",
        )
        .trim()
        .parse()
        .unwrap_or_else(|error| panic!("input: commit count; expected integer; error: {error}"))
    }

    fn head(&self) -> String {
        git_stdout(&self.repo, &["rev-parse", "HEAD"], "read fixture HEAD")
            .trim()
            .to_owned()
    }

    fn tags(&self) -> Vec<String> {
        git_stdout(&self.repo, &["tag", "--list"], "list fixture tags")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn tag_commit(&self, tag: &str) -> Option<String> {
        let output = sanitized_git_command()
            .current_dir(&self.repo)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/tags/{tag}"),
            ])
            .output()
            .unwrap_or_else(|error| {
                panic!("input: tag {tag:?}; expected git output; error: {error}")
            });
        if output.status.success() {
            Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            None
        }
    }

    fn manifest_path(&self) -> PathBuf {
        self.repo.join("release/manifest.json")
    }

    fn environment_calls(&self) -> Vec<String> {
        read_calls(&self.environment_log, "release environment")
    }

    fn host_calls(&self) -> Vec<String> {
        read_calls(&self.host_log, "release host")
    }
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

fn run_git(repo: &Path, args: &[&str], context: &str) -> Output {
    let output = sanitized_git_command()
        .current_dir(repo)
        .args(args)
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

#[test]
fn dirty_worktree_fails_without_commit_tag_or_build() {
    type FixturePreparation = fn(&ReleaseFixture);
    let cases: [(&str, FixturePreparation); 2] = [
        ("modified tracked file", |fixture| {
            fs::write(fixture.repo().join("Cargo.toml"), "changed\n")
                .expect("fixture Cargo.toml should be writable");
        }),
        ("untracked file", |fixture| {
            fs::write(fixture.repo().join("untracked.txt"), "new\n")
                .expect("fixture untracked file should be writable");
        }),
    ];
    for (case, prepare) in cases {
        let fixture = ReleaseFixture::new("0.1.0");
        let original_head = fixture.head();
        prepare(&fixture);

        let output = fixture.run_beta(BETA_TAG);

        assert_failure_contains(
            &output,
            &["moat-release:", "create beta release", "worktree"],
            &format!("input: {case}; expected dirty worktree rejection"),
        );
        assert_eq!(
            fixture.head(),
            original_head,
            "input: {case}; expected no new commit; actual HEAD: {}",
            fixture.head()
        );
        assert_eq!(
            fixture.commit_count(),
            1,
            "input: {case}; expected original commit count; actual: {}",
            fixture.commit_count()
        );
        assert!(
            fixture.tags().is_empty(),
            "input: {case}; expected no tags; actual tags: {:?}",
            fixture.tags()
        );
        assert!(
            !fixture.manifest_path().exists(),
            "input: {case}; expected no release manifest written; actual path exists: {:?}",
            fixture.manifest_path()
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no archive build; actual calls: {:?}",
            fixture.environment_calls()
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "manifest fields, commit contents, tag immutability, no-push, and no-host checks belong to one end-to-end beta creation check"
)]
fn beta_creation_writes_manifest_commits_and_tags_without_pushing_or_contacting_host() {
    let fixture = ReleaseFixture::new("0.1.0");
    let original_head = fixture.head();
    let remote = fixture.workspace.root().join("remote.git");
    run_git(
        fixture.workspace.root(),
        &[
            "init",
            "--bare",
            "--quiet",
            remote.to_string_lossy().as_ref(),
        ],
        "create bare release remote",
    );
    run_git(
        fixture.repo(),
        &["remote", "add", "origin", remote.to_string_lossy().as_ref()],
        "configure release remote",
    );

    let output = fixture.run_beta(BETA_TAG);

    assert!(
        output.status.success(),
        "input: clean 0.1.0 repository and beta tag {BETA_TAG:?}; expected successful beta creation; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest_text = fs::read_to_string(fixture.manifest_path()).unwrap_or_else(|error| {
        panic!("input: release/manifest.json; expected readable; actual error: {error}")
    });
    let manifest: Value = serde_json::from_str(&manifest_text).unwrap_or_else(|error| {
        panic!("input: release/manifest.json; expected valid JSON; actual: {manifest_text:?}; error: {error}")
    });
    let expected_manifest = json!({
        "schemaVersion": 1,
        "version": "0.1.0",
        "target": "x86_64-linux",
        "url": "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0-beta.1/nix-moat-0.1.0-x86_64-linux.tar.gz",
        "sha256": "sha256-iZb0JqR0F01/PG4o3/wqy/X+nrCprPCYqhiX+gzJWxs=",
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
    });
    assert_eq!(
        manifest, expected_manifest,
        "input: fixture beta manifest; expected schema fields with beta URL, fixture archive SRI, fingerprint, and baseline runtime requirements; actual: {manifest:?}"
    );
    assert!(
        fixture.archive_path.is_file(),
        "input: fixture archive {FIXTURE_ARCHIVE_BYTES:?}; expected fake environment to produce archive; actual path: {:?}",
        fixture.archive_path
    );

    let new_head = fixture.head();
    assert_ne!(
        new_head, original_head,
        "input: beta creation; expected a new manifest commit; actual HEAD: {new_head}"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_git(
                fixture.repo(),
                &["rev-parse", "HEAD^"],
                "read beta commit parent"
            )
            .stdout
        )
        .trim(),
        original_head,
        "input: beta manifest commit; expected parent to be original HEAD {original_head}; actual HEAD: {new_head}"
    );
    let changed_files = git_stdout(
        fixture.repo(),
        &["show", "--name-only", "--pretty=format:", "HEAD"],
        "list beta commit files",
    );
    let changed_files: Vec<&str> = changed_files
        .lines()
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        changed_files,
        vec!["release/manifest.json"],
        "input: beta manifest commit; expected commit to contain only release/manifest.json; actual files: {changed_files:?}"
    );
    let commit_subject = git_stdout(
        fixture.repo(),
        &["show", "-s", "--format=%s", "HEAD"],
        "read beta commit subject",
    );
    assert_eq!(
        commit_subject.trim(),
        format!("chore(release): add beta manifest for {BETA_TAG}"),
        "input: beta manifest commit; expected release commit subject; actual: {commit_subject:?}"
    );
    assert_eq!(
        fixture.tags(),
        vec![BETA_TAG.to_owned()],
        "input: beta creation; expected only the beta tag; actual tags: {:?}",
        fixture.tags()
    );
    assert_eq!(
        fixture.tag_commit(BETA_TAG).as_deref(),
        Some(new_head.as_str()),
        "input: beta tag {BETA_TAG:?}; expected tag to point at manifest commit {new_head}; actual: {:?}",
        fixture.tag_commit(BETA_TAG)
    );
    assert_eq!(
        git_stdout(
            fixture.repo(),
            &["status", "--porcelain", "--untracked-files=all"],
            "check clean beta worktree"
        ),
        "",
        "input: beta creation; expected clean worktree after commit"
    );

    let remote_refs = git_stdout(
        fixture.workspace.root(),
        &[
            "--git-dir",
            remote.to_string_lossy().as_ref(),
            "for-each-ref",
        ],
        "list remote refs after beta creation",
    );
    assert_eq!(
        remote_refs, "",
        "input: beta creation; expected nothing pushed to remote; actual remote refs: {remote_refs:?}"
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: beta creation; expected no release host contact; actual host calls: {:?}",
        fixture.host_calls()
    );
    let environment_calls = fixture.environment_calls();
    for expected_subcommand in ["build-archive", "baseline", "source-fingerprint"] {
        assert!(
            environment_calls
                .iter()
                .any(|call| call.starts_with(expected_subcommand)),
            "input: beta creation; expected release environment {expected_subcommand:?} call; actual calls: {environment_calls:?}"
        );
    }
}

#[test]
fn unsupported_host_platform_fails_without_commit_tag_or_build() {
    for (case, system, machine) in [
        ("aarch64 Linux", "Linux", "aarch64"),
        ("x86_64 Darwin", "Darwin", "x86_64"),
    ] {
        let fixture = ReleaseFixture::new("0.1.0");
        let original_head = fixture.head();
        fixture.install_tool(
            "uname",
            &format!(
                r#"case "$1" in
  -s) printf '%s\n' '{system}' ;;
  -m) printf '%s\n' '{machine}' ;;
  *) exit 2 ;;
esac"#
            ),
        );

        let output = fixture.run_beta(BETA_TAG);

        assert_failure_contains(
            &output,
            &[
                "moat-release:",
                "create beta release",
                "unsupported host platform",
            ],
            &format!("input: {case} host platform; expected platform rejection"),
        );
        assert_eq!(
            fixture.head(),
            original_head,
            "input: {case}; expected no new commit; actual HEAD: {}",
            fixture.head()
        );
        assert_eq!(
            fixture.commit_count(),
            1,
            "input: {case}; expected original commit count; actual: {}",
            fixture.commit_count()
        );
        assert!(
            fixture.tags().is_empty(),
            "input: {case}; expected no tags; actual tags: {:?}",
            fixture.tags()
        );
        assert!(
            !fixture.manifest_path().exists(),
            "input: {case}; expected no release manifest written; actual path exists: {:?}",
            fixture.manifest_path()
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no archive build; actual calls: {:?}",
            fixture.environment_calls()
        );
    }
}

#[test]
fn mismatched_or_malformed_beta_tags_fail_without_commit_tag_or_build() {
    for (case, cargo_version, tag, expected) in [
        (
            "cargo version behind tag",
            "0.1.0",
            "v0.2.0-beta.1",
            &["Cargo package version", "0.1.0", "0.2.0"][..],
        ),
        (
            "cargo version ahead of tag",
            "0.2.0",
            "v0.1.0-beta.1",
            &["Cargo package version", "0.1.0", "0.2.0"][..],
        ),
        (
            "missing v prefix",
            "0.1.0",
            "0.1.0-beta.1",
            &["beta release tag", "expected"][..],
        ),
        (
            "multiple beta revision suffix",
            "0.1.0",
            "v0.1.0-beta.2",
            &["beta release tag", "expected"][..],
        ),
        (
            "stable tag passed to beta command",
            "0.1.0",
            "v0.1.0",
            &["stable release tag", "beta release tag"][..],
        ),
    ] {
        let fixture = ReleaseFixture::new(cargo_version);
        let original_head = fixture.head();

        let output = fixture.run_beta(tag);

        assert_failure_contains(
            &output,
            expected,
            &format!("input: {case} ({tag:?} with Cargo {cargo_version}); expected tag rejection"),
        );
        assert_eq!(
            fixture.head(),
            original_head,
            "input: {case}; expected no new commit; actual HEAD: {}",
            fixture.head()
        );
        assert_eq!(
            fixture.commit_count(),
            1,
            "input: {case}; expected original commit count; actual: {}",
            fixture.commit_count()
        );
        assert!(
            fixture.tags().is_empty(),
            "input: {case}; expected no tags; actual tags: {:?}",
            fixture.tags()
        );
        assert!(
            !fixture.manifest_path().exists(),
            "input: {case}; expected no release manifest written; actual path exists: {:?}",
            fixture.manifest_path()
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no archive build; actual calls: {:?}",
            fixture.environment_calls()
        );
    }
}

#[test]
fn existing_release_tags_are_never_moved_or_reused() {
    for (case, existing_tag) in [
        ("requested beta tag already exists", "v0.1.0-beta.1"),
        ("stable tag already uses version", "v0.1.0"),
        ("other beta tag already uses version", "v0.1.0-beta.2"),
    ] {
        let fixture = ReleaseFixture::new("0.1.0");
        let original_head = fixture.head();
        run_git(
            fixture.repo(),
            &["tag", existing_tag],
            "create existing fixture release tag",
        );

        let output = fixture.run_beta(BETA_TAG);

        assert_failure_contains(
            &output,
            &[
                "create beta release",
                "already exists",
                "bump the Cargo package version",
            ],
            &format!("input: {case}; expected existing tag refusal"),
        );
        assert_eq!(
            fixture.head(),
            original_head,
            "input: {case}; expected no new commit; actual HEAD: {}",
            fixture.head()
        );
        assert_eq!(
            fixture.commit_count(),
            1,
            "input: {case}; expected original commit count; actual: {}",
            fixture.commit_count()
        );
        assert_eq!(
            fixture.tags(),
            vec![existing_tag.to_owned()],
            "input: {case}; expected existing tags unchanged; actual tags: {:?}",
            fixture.tags()
        );
        assert_eq!(
            fixture.tag_commit(existing_tag).as_deref(),
            Some(original_head.as_str()),
            "input: {case}; expected existing tag to remain at original commit; actual: {:?}",
            fixture.tag_commit(existing_tag)
        );
        assert!(
            !fixture.manifest_path().exists(),
            "input: {case}; expected no release manifest written; actual path exists: {:?}",
            fixture.manifest_path()
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no archive build; actual calls: {:?}",
            fixture.environment_calls()
        );
    }
}

#[test]
fn replacement_beta_requires_a_new_cargo_version() {
    let fixture = ReleaseFixture::new("0.1.0");
    let initial_head = fixture.head();
    let first_output = fixture.run_beta(BETA_TAG);
    assert!(
        first_output.status.success(),
        "input: first beta release; expected success; actual status: {:?}, stderr: {:?}",
        first_output.status,
        String::from_utf8_lossy(&first_output.stderr)
    );
    let first_beta_commit = fixture.head();
    assert_ne!(
        first_beta_commit, initial_head,
        "first beta must commit its manifest"
    );

    let retry_output = fixture.run_beta(BETA_TAG);
    assert_failure_contains(
        &retry_output,
        &["already exists", "bump the Cargo package version"],
        "input: second beta for the same version; expected refusal",
    );
    assert_eq!(
        fixture.head(),
        first_beta_commit,
        "input: refused replacement beta; expected HEAD unchanged; actual: {}",
        fixture.head()
    );
    assert_eq!(
        fixture.tag_commit(BETA_TAG).as_deref(),
        Some(first_beta_commit.as_str()),
        "input: refused replacement beta; expected beta tag unchanged; actual: {:?}",
        fixture.tag_commit(BETA_TAG)
    );
    assert_eq!(
        fixture.commit_count(),
        2,
        "input: refused replacement beta; expected no extra commit; actual: {}",
        fixture.commit_count()
    );

    fs::write(
        fixture.repo().join("Cargo.toml"),
        "[package]\nname = \"nix-moat\"\nversion = \"0.1.1\"\nedition = \"2024\"\n",
    )
    .expect("fixture Cargo.toml should be writable for version bump");
    run_git(fixture.repo(), &["add", "Cargo.toml"], "stage version bump");
    run_git(
        fixture.repo(),
        &["commit", "--quiet", "-m", "bump version"],
        "commit version bump",
    );
    let bumped_head = fixture.head();

    let new_version_output = fixture.run_beta("v0.1.1-beta.1");
    assert!(
        new_version_output.status.success(),
        "input: beta release for new version 0.1.1; expected success; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        new_version_output.status,
        String::from_utf8_lossy(&new_version_output.stdout),
        String::from_utf8_lossy(&new_version_output.stderr)
    );
    let second_beta_commit = fixture.head();
    assert_ne!(
        second_beta_commit, bumped_head,
        "input: new-version beta release; expected manifest commit"
    );
    assert_eq!(
        fixture.tags(),
        vec!["v0.1.0-beta.1".to_owned(), "v0.1.1-beta.1".to_owned()],
        "input: new-version beta release; expected old and new tags; actual tags: {:?}",
        fixture.tags()
    );
    assert_eq!(
        fixture.tag_commit(BETA_TAG).as_deref(),
        Some(first_beta_commit.as_str()),
        "input: new-version beta release; expected old beta tag immovable; actual: {:?}",
        fixture.tag_commit(BETA_TAG)
    );
    assert_eq!(
        fixture.tag_commit("v0.1.1-beta.1").as_deref(),
        Some(second_beta_commit.as_str()),
        "input: new-version beta release; expected new tag at new manifest commit; actual: {:?}",
        fixture.tag_commit("v0.1.1-beta.1")
    );
    let manifest_text = fs::read_to_string(fixture.manifest_path())
        .expect("new-version manifest should be readable");
    let manifest: Value = serde_json::from_str(&manifest_text).unwrap_or_else(|error| {
        panic!("expected valid manifest JSON; actual: {manifest_text:?}; error: {error}")
    });
    assert_eq!(
        manifest["version"], "0.1.1",
        "input: new-version beta manifest; expected version 0.1.1; actual: {manifest:?}"
    );
    assert_eq!(
        manifest["url"],
        "https://github.com/hexrustox/nix-moat/releases/download/v0.1.1-beta.1/nix-moat-0.1.1-x86_64-linux.tar.gz",
        "input: new-version beta manifest; expected new tag URL; actual: {manifest:?}"
    );
}

#[test]
fn archive_build_failure_leaves_repository_unchanged() {
    let fixture = ReleaseFixture::new("0.1.0");
    let original_head = fixture.head();
    let sh =
        find_program_on_path("sh").unwrap_or_else(|| panic!("expected host shell 'sh' on PATH"));
    let failing_environment = fixture.workspace.install_script(
        "failing-release-environment",
        &sh,
        "printf 'archive build failed\\n' >&2\nexit 7",
    );

    let output = fixture.run_beta_with_environment(BETA_TAG, &failing_environment);

    assert_failure_contains(
        &output,
        &[
            "cannot build release archive",
            "exited with status 7",
            "archive build failed",
        ],
        "input: failing release environment; expected build failure diagnostic",
    );
    assert_eq!(
        fixture.head(),
        original_head,
        "input: failed archive build; expected no new commit; actual HEAD: {}",
        fixture.head()
    );
    assert_eq!(
        fixture.commit_count(),
        1,
        "input: failed archive build; expected original commit count; actual: {}",
        fixture.commit_count()
    );
    assert!(
        fixture.tags().is_empty(),
        "input: failed archive build; expected no tags; actual tags: {:?}",
        fixture.tags()
    );
    assert!(
        !fixture.manifest_path().exists(),
        "input: failed archive build; expected no release manifest; actual path exists: {:?}",
        fixture.manifest_path()
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: failed archive build; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
}
