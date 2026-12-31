//! Black-box checks for local stable promotion.
//!
//! Each test prepares a temporary Git repository with a committed beta release
//! manifest and injects a fake release host through the command's replaceable
//! seam, so no Nix build or network access is needed.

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
const STABLE_TAG: &str = "v0.1.0";
const ARCHIVE_FILE_NAME: &str = "nix-moat-0.1.0-x86_64-linux.tar.gz";
const BETA_URL: &str = "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0-beta.1/nix-moat-0.1.0-x86_64-linux.tar.gz";
const STABLE_URL: &str = "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0/nix-moat-0.1.0-x86_64-linux.tar.gz";
const FIXTURE_FINGERPRINT: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const FIXTURE_ARCHIVE_BYTES: &str = "fixture beta release archive bytes\n";
const FIXTURE_ARCHIVE_SRI: &str = "sha256-iZb0JqR0F01/PG4o3/wqy/X+nrCprPCYqhiX+gzJWxs=";

struct PromotionFixture {
    workspace: Workspace,
    repo: PathBuf,
    host_log: PathBuf,
    environment_log: PathBuf,
    asset_path: PathBuf,
}

impl PromotionFixture {
    fn new() -> Self {
        let workspace = Workspace::new();
        let sh = find_program_on_path("sh")
            .unwrap_or_else(|| panic!("expected host shell 'sh' on PATH"));
        let repo = workspace.create_project("repo");
        fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"nix-moat\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap_or_else(|error| panic!("input: Cargo.toml; expected written; error: {error}"));
        write_manifest(&repo, &default_manifest());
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
            &["commit", "--quiet", "-m", "beta manifest"],
            "commit fixture repository",
        );
        run_git(&repo, &["tag", BETA_TAG], "create fixture beta tag");

        let host_log = workspace.root().join("host.log");
        let environment_log = workspace.root().join("environment.log");
        let asset_path = workspace.root().join("fixture-asset.tar.gz");
        fs::write(&host_log, "").expect("host log should be creatable");
        fs::write(&environment_log, "").expect("environment log should be creatable");
        fs::write(&asset_path, FIXTURE_ARCHIVE_BYTES).expect("fixture asset should be creatable");
        let host_script = workspace.install_script(
            "release-host",
            &sh,
            r#"printf '%s\n' "$*" >> "${FAKE_RELEASE_HOST_LOG:?}"
if [ "${FAKE_RELEASE_HOST_MISSING:-0}" = "1" ]; then
  printf 'release asset not found\n' >&2
  exit 1
fi
pattern=""
dir=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --pattern)
      pattern="$2"
      shift 2
      ;;
    --dir)
      dir="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done
if [ -z "$pattern" ] || [ -z "$dir" ]; then
  printf 'invalid fake release host arguments\n' >&2
  exit 2
fi
if [ "${FAKE_RELEASE_HOST_NO_WRITE:-0}" = "1" ]; then
  exit 0
fi
cat "${FAKE_RELEASE_ASSET_FILE:?}" > "$dir/$pattern"
"#,
        );
        let environment_script = workspace.install_script(
            "release-environment",
            &sh,
            r#"printf '%s\n' "$*" >> "${FAKE_RELEASE_ENVIRONMENT_LOG:?}"
printf 'unexpected release environment call\n' >&2
exit 7"#,
        );
        workspace.register_command_env("NIX_MOAT_RELEASE_HOST", host_script.as_os_str());
        workspace.register_command_env(
            "NIX_MOAT_RELEASE_ENVIRONMENT",
            environment_script.as_os_str(),
        );
        workspace.register_command_env("FAKE_RELEASE_HOST_LOG", host_log.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_ASSET_FILE", asset_path.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_ENVIRONMENT_LOG", environment_log.as_os_str());
        Self {
            workspace,
            repo,
            host_log,
            environment_log,
            asset_path,
        }
    }

    fn repo(&self) -> &Path {
        &self.repo
    }

    fn run_promote(&self, tag: &str) -> Output {
        self.workspace
            .prepare_command(MOAT_RELEASE_BIN, &self.repo)
            .args(["promote", tag])
            .run("run moat-release promote")
    }

    fn run_promote_with_env(&self, tag: &str, name: &str, value: &str) -> Output {
        self.workspace
            .prepare_command(MOAT_RELEASE_BIN, &self.repo)
            .args(["promote", tag])
            .env(name, value)
            .run("run moat-release promote with environment override")
    }

    fn head(&self) -> String {
        git_stdout(&self.repo, &["rev-parse", "HEAD"], "read fixture HEAD")
            .trim()
            .to_owned()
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

    fn manifest_text(&self) -> String {
        fs::read_to_string(self.manifest_path()).unwrap_or_else(|error| {
            panic!(
                "input: release manifest {:?}; expected readable; actual error: {error}",
                self.manifest_path()
            )
        })
    }

    fn replace_manifest_and_commit(&self, manifest: &Value) {
        write_manifest(&self.repo, manifest);
        run_git(
            &self.repo,
            &["add", "release/manifest.json"],
            "stage updated fixture manifest",
        );
        run_git(
            &self.repo,
            &["commit", "--quiet", "-m", "update fixture manifest"],
            "commit updated fixture manifest",
        );
    }

    fn host_calls(&self) -> Vec<String> {
        read_calls(&self.host_log, "release host")
    }

    fn environment_calls(&self) -> Vec<String> {
        read_calls(&self.environment_log, "release environment")
    }
}

fn default_manifest() -> Value {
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
#[expect(
    clippy::too_many_lines,
    reason = "URL-only update, preserved manifest fields, commit/tag shape, no-push, no-rebuild, and host interaction belong to one end-to-end promotion check"
)]
fn promotion_changes_only_manifest_url_commits_and_tags_locally_without_rebuilding_or_pushing() {
    let fixture = PromotionFixture::new();
    let original_head = fixture.head();
    let original_manifest_text = fixture.manifest_text();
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

    let output = fixture.run_promote(STABLE_TAG);

    assert!(
        output.status.success(),
        "input: clean 0.1.0 beta manifest repository and stable tag {STABLE_TAG:?}; expected successful promotion; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let updated_manifest_text = fixture.manifest_text();
    let expected_manifest_text = original_manifest_text.replacen(BETA_URL, STABLE_URL, 1);
    assert_ne!(
        updated_manifest_text, original_manifest_text,
        "input: stable promotion; expected release manifest URL to change"
    );
    assert_eq!(
        updated_manifest_text, expected_manifest_text,
        "input: stable promotion; expected only the manifest URL to change; actual manifest: {updated_manifest_text:?}"
    );
    let manifest: Value = serde_json::from_str(&updated_manifest_text).unwrap_or_else(|error| {
        panic!("input: promoted manifest; expected valid JSON; actual: {updated_manifest_text:?}; error: {error}")
    });
    let mut expected_manifest = default_manifest();
    expected_manifest["url"] = json!(STABLE_URL);
    assert_eq!(
        manifest, expected_manifest,
        "input: promoted manifest; expected stable URL with preserved version, hash, fingerprint, and runtime requirements; actual: {manifest:?}"
    );

    let new_head = fixture.head();
    assert_ne!(
        new_head, original_head,
        "input: stable promotion; expected a new manifest commit; actual HEAD: {new_head}"
    );
    assert_eq!(
        git_stdout(
            fixture.repo(),
            &["rev-parse", "HEAD^"],
            "read stable promotion commit parent"
        )
        .trim(),
        original_head,
        "input: stable promotion commit; expected parent to be original HEAD {original_head}; actual HEAD: {new_head}"
    );
    let changed_files = git_stdout(
        fixture.repo(),
        &["show", "--name-only", "--pretty=format:", "HEAD"],
        "list stable promotion commit files",
    );
    let changed_files: Vec<&str> = changed_files
        .lines()
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        changed_files,
        vec!["release/manifest.json"],
        "input: stable promotion commit; expected commit to contain only release/manifest.json; actual files: {changed_files:?}"
    );
    let commit_subject = git_stdout(
        fixture.repo(),
        &["show", "-s", "--format=%s", "HEAD"],
        "read stable promotion commit subject",
    );
    assert_eq!(
        commit_subject.trim(),
        format!("chore(release): promote stable manifest for {STABLE_TAG}"),
        "input: stable promotion commit; expected release commit subject; actual: {commit_subject:?}"
    );
    assert_eq!(
        fixture.tags(),
        vec![STABLE_TAG.to_owned(), BETA_TAG.to_owned()],
        "input: stable promotion; expected beta and new stable tags; actual tags: {:?}",
        fixture.tags()
    );
    assert_eq!(
        fixture.tag_commit(BETA_TAG).as_deref(),
        Some(original_head.as_str()),
        "input: beta tag {BETA_TAG:?}; expected unchanged at original commit; actual: {:?}",
        fixture.tag_commit(BETA_TAG)
    );
    assert_eq!(
        fixture.tag_commit(STABLE_TAG).as_deref(),
        Some(new_head.as_str()),
        "input: stable tag {STABLE_TAG:?}; expected tag at manifest commit {new_head}; actual: {:?}",
        fixture.tag_commit(STABLE_TAG)
    );
    assert_eq!(
        git_stdout(
            fixture.repo(),
            &["status", "--porcelain", "--untracked-files=all"],
            "check clean promoted worktree"
        ),
        "",
        "input: stable promotion; expected clean worktree after commit"
    );
    let remote_refs = git_stdout(
        fixture.workspace.root(),
        &[
            "--git-dir",
            remote.to_string_lossy().as_ref(),
            "for-each-ref",
        ],
        "list remote refs after stable promotion",
    );
    assert_eq!(
        remote_refs, "",
        "input: stable promotion; expected nothing pushed to remote; actual remote refs: {remote_refs:?}"
    );
    assert_eq!(
        fs::read(&fixture.asset_path).expect("fixture asset should remain readable"),
        FIXTURE_ARCHIVE_BYTES.as_bytes(),
        "input: stable promotion; expected tested beta bytes to remain unchanged"
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        1,
        "input: stable promotion; expected one release host download call; actual calls: {host_calls:?}"
    );
    assert!(
        host_calls[0].contains("release download")
            && host_calls[0].contains(BETA_TAG)
            && host_calls[0].contains(ARCHIVE_FILE_NAME),
        "input: stable promotion; expected release host call to download beta asset {ARCHIVE_FILE_NAME:?} for {BETA_TAG:?}; actual calls: {host_calls:?}"
    );
    assert!(
        fixture.environment_calls().is_empty(),
        "input: stable promotion; expected no release environment rebuild; actual calls: {:?}",
        fixture.environment_calls()
    );
}

#[test]
fn dirty_worktree_fails_without_commit_tag_or_host_contact() {
    type FixturePreparation = fn(&PromotionFixture);
    let cases: [(&str, FixturePreparation); 2] = [
        ("modified tracked file", |fixture| {
            fs::write(
                fixture.repo().join("release/manifest.json"),
                format!("{}\n", fixture.manifest_text()),
            )
            .expect("fixture manifest should be writable");
        }),
        ("untracked file", |fixture| {
            fs::write(fixture.repo().join("untracked.txt"), "new\n")
                .expect("fixture untracked file should be writable");
        }),
    ];
    for (case, prepare) in cases {
        let fixture = PromotionFixture::new();
        let original_head = fixture.head();
        let original_manifest = fixture.manifest_text();
        prepare(&fixture);

        let output = fixture.run_promote(STABLE_TAG);

        assert_failure_contains(
            &output,
            &["moat-release:", "promote stable release", "worktree"],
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
        assert_eq!(
            fixture.tags(),
            vec![BETA_TAG.to_owned()],
            "input: {case}; expected only original beta tag; actual tags: {:?}",
            fixture.tags()
        );
        assert_eq!(
            fixture.manifest_text(),
            if case == "modified tracked file" {
                format!("{original_manifest}\n")
            } else {
                original_manifest
            },
            "input: {case}; expected no promotion manifest rewrite"
        );
        assert!(
            fixture.host_calls().is_empty(),
            "input: {case}; expected no release host contact; actual calls: {:?}",
            fixture.host_calls()
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no release environment call; actual calls: {:?}",
            fixture.environment_calls()
        );
    }
}

#[test]
fn existing_stable_tag_is_never_moved_or_reused() {
    let fixture = PromotionFixture::new();
    let original_head = fixture.head();
    let original_manifest = fixture.manifest_text();
    run_git(
        fixture.repo(),
        &["tag", STABLE_TAG],
        "create existing stable fixture tag",
    );

    let output = fixture.run_promote(STABLE_TAG);

    assert_failure_contains(
        &output,
        &[
            "moat-release:",
            "promote stable release",
            "already exists",
            "immutable",
            "bump the Cargo package version",
        ],
        "input: existing stable tag; expected immutable tag refusal",
    );
    assert_eq!(
        fixture.head(),
        original_head,
        "input: existing stable tag; expected no new commit; actual HEAD: {}",
        fixture.head()
    );
    assert_eq!(
        fixture.commit_count(),
        1,
        "input: existing stable tag; expected original commit count; actual: {}",
        fixture.commit_count()
    );
    assert_eq!(
        fixture.tags(),
        vec![STABLE_TAG.to_owned(), BETA_TAG.to_owned()],
        "input: existing stable tag; expected tags unchanged; actual tags: {:?}",
        fixture.tags()
    );
    assert_eq!(
        fixture.tag_commit(STABLE_TAG).as_deref(),
        Some(original_head.as_str()),
        "input: existing stable tag; expected tag to remain at original commit; actual: {:?}",
        fixture.tag_commit(STABLE_TAG)
    );
    assert_eq!(
        fixture.manifest_text(),
        original_manifest,
        "input: existing stable tag; expected manifest unchanged"
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: existing stable tag; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
}

#[test]
fn missing_beta_asset_fails_before_commit_or_tag() {
    let fixture = PromotionFixture::new();
    let original_head = fixture.head();
    let original_manifest = fixture.manifest_text();

    let output = fixture.run_promote_with_env(STABLE_TAG, "FAKE_RELEASE_HOST_MISSING", "1");

    assert_failure_contains(
        &output,
        &[
            "moat-release:",
            "cannot download",
            "beta release asset",
            ARCHIVE_FILE_NAME,
            BETA_TAG,
            "release asset not found",
            "publish the beta release asset",
        ],
        "input: missing beta release asset; expected host download failure",
    );
    assert_eq!(
        fixture.head(),
        original_head,
        "input: missing beta asset; expected no new commit; actual HEAD: {}",
        fixture.head()
    );
    assert_eq!(
        fixture.commit_count(),
        1,
        "input: missing beta asset; expected original commit count; actual: {}",
        fixture.commit_count()
    );
    assert_eq!(
        fixture.tags(),
        vec![BETA_TAG.to_owned()],
        "input: missing beta asset; expected no stable tag; actual tags: {:?}",
        fixture.tags()
    );
    assert_eq!(
        fixture.tag_commit(STABLE_TAG),
        None,
        "input: missing beta asset; expected no stable tag"
    );
    assert_eq!(
        fixture.manifest_text(),
        original_manifest,
        "input: missing beta asset; expected manifest unchanged"
    );
    assert_eq!(
        fixture.host_calls().len(),
        1,
        "input: missing beta asset; expected one host download attempt; actual calls: {:?}",
        fixture.host_calls()
    );
    assert!(
        fixture.environment_calls().is_empty(),
        "input: missing beta asset; expected no release environment call; actual calls: {:?}",
        fixture.environment_calls()
    );
}

#[test]
fn altered_beta_asset_bytes_fail_hash_verification_before_commit_or_tag() {
    let fixture = PromotionFixture::new();
    let original_head = fixture.head();
    let original_manifest = fixture.manifest_text();
    fs::write(&fixture.asset_path, "altered beta release archive bytes\n")
        .expect("fixture asset should be writable");

    let output = fixture.run_promote(STABLE_TAG);

    assert_failure_contains(
        &output,
        &[
            "moat-release:",
            "cannot verify",
            "beta release asset",
            ARCHIVE_FILE_NAME,
            "downloaded hash",
            "does not match manifest hash",
            "does not match the pinned release manifest",
        ],
        "input: altered beta asset bytes; expected hash mismatch rejection",
    );
    assert_eq!(
        fixture.head(),
        original_head,
        "input: altered beta asset; expected no new commit; actual HEAD: {}",
        fixture.head()
    );
    assert_eq!(
        fixture.commit_count(),
        1,
        "input: altered beta asset; expected original commit count; actual: {}",
        fixture.commit_count()
    );
    assert_eq!(
        fixture.tags(),
        vec![BETA_TAG.to_owned()],
        "input: altered beta asset; expected no stable tag; actual tags: {:?}",
        fixture.tags()
    );
    assert_eq!(
        fixture.tag_commit(STABLE_TAG),
        None,
        "input: altered beta asset; expected no stable tag"
    );
    assert_eq!(
        fixture.manifest_text(),
        original_manifest,
        "input: altered beta asset; expected manifest unchanged"
    );
    assert_eq!(
        fixture.host_calls().len(),
        1,
        "input: altered beta asset; expected one host download attempt; actual calls: {:?}",
        fixture.host_calls()
    );
}

type ManifestMutationCase = (&'static str, fn(&mut Value), &'static [&'static str]);

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "all tag and manifest prerequisite rejection cases and their no-host/no-commit invariants stay together"
)]
fn mismatched_tags_and_manifest_fail_before_host_contact_or_commit() {
    for (case, tag, expected) in [
        (
            "beta tag passed to promote",
            BETA_TAG,
            &[
                "invalid stable release tag",
                "beta release tag cannot create a stable release",
                "v0.1.0",
            ][..],
        ),
        (
            "malformed stable tag",
            "0.1.0",
            &["invalid stable release tag", "expected", "v0.1.0"][..],
        ),
        (
            "stable tag version does not match Cargo version",
            "v0.2.0",
            &[
                "invalid stable release tag",
                "Cargo package version",
                "0.1.0",
                "0.2.0",
            ][..],
        ),
    ] {
        let fixture = PromotionFixture::new();
        let original_head = fixture.head();
        let original_manifest = fixture.manifest_text();

        let output = fixture.run_promote(tag);

        assert_failure_contains(
            &output,
            expected,
            &format!("input: {case}; expected prerequisite rejection"),
        );
        assert_eq!(
            fixture.head(),
            original_head,
            "input: {case}; expected no new commit; actual HEAD: {}",
            fixture.head()
        );
        assert_eq!(
            fixture.tags(),
            vec![BETA_TAG.to_owned()],
            "input: {case}; expected no stable tag; actual tags: {:?}",
            fixture.tags()
        );
        assert_eq!(
            fixture.manifest_text(),
            original_manifest,
            "input: {case}; expected manifest unchanged"
        );
        assert!(
            fixture.host_calls().is_empty(),
            "input: {case}; expected no release host contact; actual calls: {:?}",
            fixture.host_calls()
        );
    }

    let manifest_cases: [ManifestMutationCase; 3] = [
        (
            "manifest URL already uses stable channel",
            |manifest: &mut Value| {
                manifest["url"] = json!(STABLE_URL);
            },
            &[
                "invalid release manifest",
                "URL tag",
                STABLE_TAG,
                "already a stable release tag",
            ][..],
        ),
        (
            "manifest version does not match stable tag",
            |manifest: &mut Value| {
                manifest["version"] = json!("0.1.1");
            },
            &[
                "invalid release manifest",
                "manifest version",
                "0.1.1",
                "stable tag version",
                "0.1.0",
            ][..],
        ),
        (
            "manifest archive filename does not match version",
            |manifest: &mut Value| {
                manifest["url"] = json!(
                    "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0-beta.1/wrong.tar.gz"
                );
            },
            &[
                "invalid release manifest",
                "URL archive filename",
                "wrong.tar.gz",
                ARCHIVE_FILE_NAME,
            ][..],
        ),
    ];
    for (case, mutate, expected) in manifest_cases {
        let fixture = PromotionFixture::new();
        let mut manifest = default_manifest();
        mutate(&mut manifest);
        fixture.replace_manifest_and_commit(&manifest);
        let original_head = fixture.head();

        let output = fixture.run_promote(STABLE_TAG);

        assert_failure_contains(
            &output,
            expected,
            &format!("input: {case}; expected manifest consistency rejection"),
        );
        assert_eq!(
            fixture.head(),
            original_head,
            "input: {case}; expected no new commit; actual HEAD: {}",
            fixture.head()
        );
        assert_eq!(
            fixture.commit_count(),
            2,
            "input: {case}; expected only fixture commits; actual: {}",
            fixture.commit_count()
        );
        assert_eq!(
            fixture.tags(),
            vec![BETA_TAG.to_owned()],
            "input: {case}; expected no stable tag; actual tags: {:?}",
            fixture.tags()
        );
        assert!(
            fixture.host_calls().is_empty(),
            "input: {case}; expected no release host contact; actual calls: {:?}",
            fixture.host_calls()
        );
    }
}

#[test]
fn missing_manifest_fails_before_host_contact_or_commit() {
    let fixture = PromotionFixture::new();
    run_git(
        fixture.repo(),
        &["rm", "--quiet", "release/manifest.json"],
        "remove fixture manifest",
    );
    run_git(
        fixture.repo(),
        &["commit", "--quiet", "-m", "remove manifest"],
        "commit manifest removal",
    );
    let original_head = fixture.head();

    let output = fixture.run_promote(STABLE_TAG);

    assert_failure_contains(
        &output,
        &[
            "moat-release:",
            "cannot read",
            "release manifest",
            "release/manifest.json",
        ],
        "input: missing release manifest; expected read failure",
    );
    assert_eq!(
        fixture.head(),
        original_head,
        "input: missing manifest; expected no new commit; actual HEAD: {}",
        fixture.head()
    );
    assert_eq!(
        fixture.commit_count(),
        2,
        "input: missing manifest; expected fixture commits only; actual: {}",
        fixture.commit_count()
    );
    assert_eq!(
        fixture.tags(),
        vec![BETA_TAG.to_owned()],
        "input: missing manifest; expected no stable tag; actual tags: {:?}",
        fixture.tags()
    );
    assert_eq!(
        fixture.tag_commit(STABLE_TAG),
        None,
        "input: missing manifest; expected no stable tag"
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: missing manifest; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
}

#[test]
fn release_host_boundary_failures_leave_repository_unchanged() {
    let fixture = PromotionFixture::new();
    let original_head = fixture.head();
    let original_manifest = fixture.manifest_text();
    let missing_host = fixture.workspace.root().join("missing-release-host");
    let missing_host_text = missing_host.to_string_lossy().into_owned();

    let output =
        fixture.run_promote_with_env(STABLE_TAG, "NIX_MOAT_RELEASE_HOST", &missing_host_text);

    assert_failure_contains(
        &output,
        &["moat-release:", "cannot run", &missing_host_text],
        "input: missing release host executable; expected boundary failure",
    );
    assert_eq!(
        fixture.head(),
        original_head,
        "input: missing host executable; expected no new commit; actual HEAD: {}",
        fixture.head()
    );
    assert_eq!(
        fixture.tags(),
        vec![BETA_TAG.to_owned()],
        "input: missing host executable; expected no stable tag; actual tags: {:?}",
        fixture.tags()
    );
    assert_eq!(
        fixture.manifest_text(),
        original_manifest,
        "input: missing host executable; expected manifest unchanged"
    );
    assert!(fixture.host_calls().is_empty(), "missing host cannot log");

    let fixture = PromotionFixture::new();
    let original_head = fixture.head();
    let original_manifest = fixture.manifest_text();
    let output = fixture.run_promote_with_env(STABLE_TAG, "FAKE_RELEASE_HOST_NO_WRITE", "1");

    assert_failure_contains(
        &output,
        &[
            "moat-release:",
            "cannot read",
            "downloaded beta release asset",
            ARCHIVE_FILE_NAME,
        ],
        "input: release host exiting without writing asset; expected read failure",
    );
    assert_eq!(
        fixture.head(),
        original_head,
        "input: host without asset output; expected no new commit; actual HEAD: {}",
        fixture.head()
    );
    assert_eq!(
        fixture.tags(),
        vec![BETA_TAG.to_owned()],
        "input: host without asset output; expected no stable tag; actual tags: {:?}",
        fixture.tags()
    );
    assert_eq!(
        fixture.manifest_text(),
        original_manifest,
        "input: host without asset output; expected manifest unchanged"
    );
    assert_eq!(
        fixture.host_calls().len(),
        1,
        "input: host without asset output; expected one host call; actual calls: {:?}",
        fixture.host_calls()
    );
}
