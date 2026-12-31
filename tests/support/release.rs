//! Shared black-box scaffolding for release-command integration tests.
//!
//! Fixtures build temporary Git repositories, invoke the real `moat-release`
//! binary, and observe Git, filesystem, and fake-boundary call logs without
//! importing production code.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

use super::workspace::{PreparedCommand, Workspace, find_program_on_path};

/// The built `moat-release` executable under test.
pub(crate) const MOAT_RELEASE_BIN: &str = env!("CARGO_BIN_EXE_moat-release");
/// Beta fixture tag.
pub(crate) const BETA_TAG: &str = "v0.1.0-beta.1";
/// Stable fixture tag.
pub(crate) const STABLE_TAG: &str = "v0.1.0";
/// Fixture release archive filename.
pub(crate) const ARCHIVE_FILE_NAME: &str = "nix-moat-0.1.0-x86_64-linux.tar.gz";
/// Beta fixture download URL.
pub(crate) const BETA_URL: &str = "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0-beta.1/nix-moat-0.1.0-x86_64-linux.tar.gz";
/// Stable fixture download URL.
pub(crate) const STABLE_URL: &str = "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0/nix-moat-0.1.0-x86_64-linux.tar.gz";
/// Fixture source fingerprint.
pub(crate) const FIXTURE_FINGERPRINT: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// Fixture archive bytes.
pub(crate) const FIXTURE_ARCHIVE_BYTES: &str = "fixture beta release archive bytes\n";
/// Different fixture asset bytes used for tamper and collision checks.
pub(crate) const DIFFERENT_ASSET_BYTES: &str = "different release asset bytes\n";
/// SRI hash of [`FIXTURE_ARCHIVE_BYTES`].
pub(crate) const FIXTURE_ARCHIVE_SRI: &str = "sha256-iZb0JqR0F01/PG4o3/wqy/X+nrCprPCYqhiX+gzJWxs=";

/// Git environment overrides removed from sandboxed test commands.
pub(crate) const GIT_ENV_VARS: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_PREFIX",
];

/// Resolves the host `sh` executable used by fake-boundary scripts.
///
/// # Panics
///
/// Panics when `sh` is unavailable on the host `PATH`.
pub(crate) fn shell() -> PathBuf {
    find_program_on_path("sh").unwrap_or_else(|| panic!("expected host shell 'sh' on PATH"))
}

/// Creates a Git command without inherited repository overrides.
pub(crate) fn sanitized_git_command() -> Command {
    let mut command = Command::new("git");
    for key in GIT_ENV_VARS {
        command.env_remove(key);
    }
    command
}

/// Runs `git` in `repo`, panicking with context on failure.
///
/// # Panics
///
/// Panics when `git` cannot spawn or exits unsuccessfully.
pub(crate) fn run_git(repo: &Path, args: &[&str], context: &str) -> Output {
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

/// Runs `git` in `repo` and returns lossy UTF-8 stdout.
pub(crate) fn git_stdout(repo: &Path, args: &[&str], context: &str) -> String {
    let output = run_git(repo, args, context);
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Writes the fixture `Cargo.toml` with `version`.
pub(crate) fn write_cargo_toml(repo: &Path, version: &str) {
    fs::write(
        repo.join("Cargo.toml"),
        format!("[package]\nname = \"nix-moat\"\nversion = \"{version}\"\nedition = \"2024\"\n"),
    )
    .unwrap_or_else(|error| panic!("input: Cargo.toml; expected written; error: {error}"));
}

/// Writes a fixture manifest to `release/manifest.json`.
pub(crate) fn write_manifest(repo: &Path, manifest: &Value) {
    let mut text = serde_json::to_string_pretty(manifest)
        .unwrap_or_else(|error| panic!("input: manifest; expected JSON; error: {error}"));
    text.push('\n');
    fs::create_dir_all(repo.join("release")).expect("release directory should be creatable");
    fs::write(repo.join("release/manifest.json"), text)
        .expect("fixture release manifest should be writable");
}

/// Returns the default fixture manifest for `url`.
pub(crate) fn manifest(url: &str) -> Value {
    json!({
        "schemaVersion": 1,
        "version": "0.1.0",
        "target": "x86_64-linux",
        "url": url,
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

/// Creates and commits a fixture repository, optionally tagging it.
///
/// # Panics
///
/// Panics when fixture files cannot be written or Git commands fail.
pub(crate) fn initialize_repository(
    workspace: &Workspace,
    cargo_version: &str,
    manifest: Option<&Value>,
    commit_message: &str,
    tag: Option<&str>,
) -> PathBuf {
    let repo = workspace.create_project("repo");
    write_cargo_toml(&repo, cargo_version);
    if let Some(manifest) = manifest {
        write_manifest(&repo, manifest);
    }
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
    let files: &[&str] = if manifest.is_some() {
        &["Cargo.toml", "release/manifest.json"]
    } else {
        &["Cargo.toml"]
    };
    let mut add_args = vec!["add"];
    add_args.extend_from_slice(files);
    run_git(&repo, &add_args, "stage fixture repository");
    run_git(
        &repo,
        &["commit", "--quiet", "-m", commit_message],
        "commit fixture repository",
    );
    if let Some(tag) = tag {
        run_git(&repo, &["tag", tag], "create fixture release tag");
    }
    repo
}

/// Replaces and commits the fixture manifest.
pub(crate) fn replace_manifest_and_commit(repo: &Path, manifest: &Value) {
    write_manifest(repo, manifest);
    run_git(
        repo,
        &["add", "release/manifest.json"],
        "stage updated fixture manifest",
    );
    run_git(
        repo,
        &["commit", "--quiet", "-m", "update fixture manifest"],
        "commit updated fixture manifest",
    );
}

/// Returns the current commit id of `HEAD` in `repo`.
pub(crate) fn head(repo: &Path) -> String {
    git_stdout(repo, &["rev-parse", "HEAD"], "read fixture HEAD")
        .trim()
        .to_owned()
}

/// Returns the commit count reachable from `HEAD` in `repo`.
pub(crate) fn commit_count(repo: &Path) -> usize {
    git_stdout(
        repo,
        &["rev-list", "--count", "HEAD"],
        "count fixture commits",
    )
    .trim()
    .parse()
    .unwrap_or_else(|error| panic!("input: commit count; expected integer; error: {error}"))
}

/// Lists fixture tags.
pub(crate) fn tags(repo: &Path) -> Vec<String> {
    git_stdout(repo, &["tag", "--list"], "list fixture tags")
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Returns the commit id a fixture tag points at, if present.
pub(crate) fn tag_commit(repo: &Path, tag: &str) -> Option<String> {
    let output = sanitized_git_command()
        .current_dir(repo)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/tags/{tag}"),
        ])
        .output()
        .unwrap_or_else(|error| panic!("input: tag {tag:?}; expected git output; error: {error}"));
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        None
    }
}

/// Creates a bare remote and configures it as `origin` for `repo`.
pub(crate) fn add_bare_remote(workspace: &Workspace, repo: &Path) -> PathBuf {
    let remote = workspace.root().join("remote.git");
    run_git(
        workspace.root(),
        &[
            "init",
            "--bare",
            "--quiet",
            remote.to_string_lossy().as_ref(),
        ],
        "create bare release remote",
    );
    run_git(
        repo,
        &["remote", "add", "origin", remote.to_string_lossy().as_ref()],
        "configure release remote",
    );
    remote
}

/// Lists refs in the bare remote at `remote`.
pub(crate) fn remote_refs(remote: &Path) -> String {
    let output = sanitized_git_command()
        .args([
            "--git-dir",
            remote.to_string_lossy().as_ref(),
            "for-each-ref",
        ])
        .output()
        .unwrap_or_else(|error| {
            panic!("input: remote {remote:?}; expected git output; error: {error}")
        });
    assert!(
        output.status.success(),
        "list remote refs; expected success; actual status: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Reads a fake-tool call log, one call per line.
pub(crate) fn read_calls(path: &Path, tool: &str) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_else(|error| {
            panic!("input: {tool} log {path:?}; expected readable; error: {error}")
        })
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Asserts that a command succeeded with diagnostic output.
pub(crate) fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected success; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Asserts that a command failed with expected stderr fragments and message shape.
pub(crate) fn assert_failure_contains(output: &Output, expected: &[&str], context: &str) {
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

/// Builds a `moat-release` command in `repo` with Git environment overrides removed.
pub(crate) fn prepare_release_command<'a>(
    workspace: &'a Workspace,
    repo: &Path,
    args: &[&str],
) -> PreparedCommand<'a> {
    let mut command = workspace
        .prepare_command(MOAT_RELEASE_BIN, repo)
        .args(args.iter().copied());
    for key in GIT_ENV_VARS {
        command = command.env_remove(key);
    }
    command
}

const ARCHIVE_RELEASE_ENVIRONMENT_SCRIPT: &str = r#"printf '%s\n' "$*" >> "${FAKE_RELEASE_ENVIRONMENT_LOG:?}"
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
esac"#;

/// Installs the fixture release environment supporting archive, baseline, and fingerprint calls.
pub(crate) fn install_archive_release_environment(
    workspace: &Workspace,
    sh: &Path,
    environment_log: &Path,
    archive_path: &Path,
    fingerprint: &str,
) {
    fs::write(environment_log, "").expect("environment log should be creatable");
    let script = workspace.install_script(
        "release-environment",
        sh,
        ARCHIVE_RELEASE_ENVIRONMENT_SCRIPT,
    );
    workspace.register_command_env("NIX_MOAT_RELEASE_ENVIRONMENT", script.as_os_str());
    workspace.register_command_env("FAKE_RELEASE_ENVIRONMENT_LOG", environment_log.as_os_str());
    workspace.register_command_env("FAKE_RELEASE_ARCHIVE", archive_path.as_os_str());
    workspace.register_command_env("FAKE_RELEASE_FINGERPRINT", fingerprint);
}

const SOURCE_FINGERPRINT_ENVIRONMENT_SCRIPT: &str = r#"printf '%s\n' "$*" >> "${FAKE_RELEASE_ENVIRONMENT_LOG:?}"
case "$1" in
  source-fingerprint)
    printf '%s\n' "${FAKE_RELEASE_FINGERPRINT:?}"
    ;;
  build-archive|baseline)
    printf 'unexpected release environment archive build or baseline call\n' >&2
    exit 7
    ;;
  *)
    printf 'unexpected release environment subcommand: %s\n' "$1" >&2
    exit 2
    ;;
esac"#;

/// Installs a fixture release environment that only supports source fingerprint calls.
pub(crate) fn install_source_fingerprint_release_environment(
    workspace: &Workspace,
    sh: &Path,
    environment_log: &Path,
    fingerprint: &str,
) {
    fs::write(environment_log, "").expect("environment log should be creatable");
    let script = workspace.install_script(
        "release-environment",
        sh,
        SOURCE_FINGERPRINT_ENVIRONMENT_SCRIPT,
    );
    workspace.register_command_env("NIX_MOAT_RELEASE_ENVIRONMENT", script.as_os_str());
    workspace.register_command_env("FAKE_RELEASE_ENVIRONMENT_LOG", environment_log.as_os_str());
    workspace.register_command_env("FAKE_RELEASE_FINGERPRINT", fingerprint);
}

/// Installs a fixture release environment that fails and logs any unexpected call.
pub(crate) fn install_rejecting_release_environment(
    workspace: &Workspace,
    sh: &Path,
    environment_log: &Path,
) {
    fs::write(environment_log, "").expect("environment log should be creatable");
    let script = workspace.install_script(
        "release-environment",
        sh,
        r#"printf '%s\n' "$*" >> "${FAKE_RELEASE_ENVIRONMENT_LOG:?}"
printf 'unexpected release environment call\n' >&2
exit 7"#,
    );
    workspace.register_command_env("NIX_MOAT_RELEASE_ENVIRONMENT", script.as_os_str());
    workspace.register_command_env("FAKE_RELEASE_ENVIRONMENT_LOG", environment_log.as_os_str());
}

/// Installs a fixture release host that logs calls and fails.
pub(crate) fn install_rejecting_release_host(workspace: &Workspace, sh: &Path, host_log: &Path) {
    fs::write(host_log, "").expect("host log should be creatable");
    let script = workspace.install_script(
        "release-host",
        sh,
        "printf '%s\\n' \"$*\" >> \"${FAKE_RELEASE_HOST_LOG:?}\"\nexit 1",
    );
    workspace.register_command_env("NIX_MOAT_RELEASE_HOST", script.as_os_str());
    workspace.register_command_env("FAKE_RELEASE_HOST_LOG", host_log.as_os_str());
}

const STATEFUL_RELEASE_HOST_SCRIPT: &str = r#"printf '%s\n' "$*" >> "${FAKE_RELEASE_HOST_LOG:?}"
state="${FAKE_RELEASE_HOST_STATE:?}"
if [ "$1" != "release" ]; then
  printf 'unexpected release host command: %s\n' "$1" >&2
  exit 2
fi
shift
action="$1"
shift
case "$action" in
  view)
    tag="$1"
    dir="$state/releases/$tag"
    if [ ! -f "$dir/draft" ]; then
      printf 'release not found\n' >&2
      exit 1
    fi
    if [ "$(cat "$dir/draft")" = "1" ]; then draft=true; else draft=false; fi
    if [ "$(cat "$dir/prerelease")" = "1" ]; then prerelease=true; else prerelease=false; fi
    printf '{"isDraft":%s,"isPrerelease":%s,"assets":[' "$draft" "$prerelease"
    first=1
    if [ -d "$dir/assets" ]; then
      for asset in "$dir/assets"/*; do
        [ -e "$asset" ] || continue
        name="${asset##*/}"
        if [ "$first" = "1" ]; then first=0; else printf ','; fi
        printf '{"name":"%s"}' "$name"
      done
    fi
    printf ']}\n'
    ;;
  create)
    tag="$1"
    shift
    dir="$state/releases/$tag"
    if [ -e "$dir" ]; then
      printf 'release already exists\n' >&2
      exit 1
    fi
    prerelease=0
    for arg in "$@"; do
      case "$arg" in
        --prerelease|--prerelease=true) prerelease=1 ;;
      esac
    done
    mkdir -p "$dir/assets"
    printf '1\n' > "$dir/draft"
    printf '%s\n' "$prerelease" > "$dir/prerelease"
    ;;
  upload)
    tag="$1"
    file="$2"
    dir="$state/releases/$tag"
    if [ ! -f "$dir/draft" ]; then
      printf 'release not found\n' >&2
      exit 1
    fi
    if [ "${FAKE_RELEASE_HOST_FAIL_UPLOAD:-0}" = "1" ]; then
      printf 'simulated upload failure\n' >&2
      exit 1
    fi
    name="${file##*/}"
    if [ -e "$dir/assets/$name" ]; then
      printf 'release asset already exists\n' >&2
      exit 1
    fi
    if [ "${FAKE_RELEASE_HOST_CORRUPT_UPLOAD:-0}" = "1" ]; then
      printf 'corrupted upload bytes\n' > "$dir/assets/$name"
    else
      cat "$file" > "$dir/assets/$name"
    fi
    ;;
  download)
    tag="$1"
    shift
    pattern=""
    output_dir=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --pattern) pattern="$2"; shift 2 ;;
        --dir) output_dir="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    source="$state/releases/$tag/assets/$pattern"
    if [ ! -f "$source" ]; then
      printf 'release asset not found\n' >&2
      exit 1
    fi
    mkdir -p "$output_dir"
    if [ "${FAKE_RELEASE_HOST_CORRUPT_DOWNLOAD:-0}" = "1" ]; then
      printf 'corrupted download bytes\n' > "$output_dir/$pattern"
    else
      cat "$source" > "$output_dir/$pattern"
    fi
    ;;
  edit)
    tag="$1"
    shift
    dir="$state/releases/$tag"
    if [ ! -f "$dir/draft" ]; then
      printf 'release not found\n' >&2
      exit 1
    fi
    if [ "${FAKE_RELEASE_HOST_FAIL_PUBLISH:-0}" = "1" ]; then
      printf 'simulated publish failure\n' >&2
      exit 1
    fi
    for arg in "$@"; do
      case "$arg" in
        --draft=false) printf '0\n' > "$dir/draft" ;;
        --draft=true) printf '1\n' > "$dir/draft" ;;
        --prerelease=true) printf '1\n' > "$dir/prerelease" ;;
        --prerelease=false) printf '0\n' > "$dir/prerelease" ;;
      esac
    done
    ;;
  *)
    printf 'unexpected release host action: %s\n' "$action" >&2
    exit 2
    ;;
esac"#;

/// Installs the stateful fake release host and returns its log and state directories.
pub(crate) fn install_stateful_release_host(
    workspace: &Workspace,
    sh: &Path,
) -> (PathBuf, PathBuf) {
    let host_log = workspace.root().join("host.log");
    let state_dir = workspace.root().join("host-state");
    fs::write(&host_log, "").expect("host log should be creatable");
    fs::create_dir_all(&state_dir).expect("host state directory should be creatable");
    let script = workspace.install_script("release-host", sh, STATEFUL_RELEASE_HOST_SCRIPT);
    workspace.register_command_env("NIX_MOAT_RELEASE_HOST", script.as_os_str());
    workspace.register_command_env("FAKE_RELEASE_HOST_LOG", host_log.as_os_str());
    workspace.register_command_env("FAKE_RELEASE_HOST_STATE", state_dir.as_os_str());
    (host_log, state_dir)
}

/// Current fake release state observed in a fixture state directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseState {
    pub(crate) is_draft: bool,
    pub(crate) is_prerelease: bool,
    pub(crate) assets: BTreeMap<String, Vec<u8>>,
}

fn read_flag(path: &Path) -> bool {
    fs::read_to_string(path)
        .unwrap_or_else(|error| {
            panic!("input: release state flag {path:?}; expected readable; error: {error}")
        })
        .trim()
        == "1"
}

/// Reads the fake release state for `tag`.
pub(crate) fn release_state(state_dir: &Path, tag: &str) -> Option<ReleaseState> {
    let directory = state_dir.join("releases").join(tag);
    let draft = directory.join("draft");
    if !draft.is_file() {
        return None;
    }
    let is_draft = read_flag(&draft);
    let is_prerelease = read_flag(&directory.join("prerelease"));
    let mut assets = BTreeMap::new();
    let assets_directory = directory.join("assets");
    if let Ok(entries) = fs::read_dir(&assets_directory) {
        for entry in entries {
            let entry = entry.unwrap_or_else(|error| {
                panic!(
                    "input: release state {assets_directory:?}; expected readable asset entry; error: {error}"
                )
            });
            let name = entry.file_name().to_string_lossy().into_owned();
            let bytes = fs::read(entry.path()).unwrap_or_else(|error| {
                panic!(
                    "input: release asset {:?}; expected readable; error: {error}",
                    entry.path()
                )
            });
            assets.insert(name, bytes);
        }
    }
    Some(ReleaseState {
        is_draft,
        is_prerelease,
        assets,
    })
}

/// Seeds fake release state for `tag`.
pub(crate) fn seed_release_state(
    state_dir: &Path,
    tag: &str,
    is_draft: bool,
    is_prerelease: bool,
    asset: Option<(&str, &[u8])>,
) {
    let directory = state_dir.join("releases").join(tag);
    fs::create_dir_all(directory.join("assets"))
        .expect("fixture release state directory should be creatable");
    fs::write(
        directory.join("draft"),
        if is_draft { "1\n" } else { "0\n" },
    )
    .expect("fixture draft state should be writable");
    fs::write(
        directory.join("prerelease"),
        if is_prerelease { "1\n" } else { "0\n" },
    )
    .expect("fixture prerelease state should be writable");
    if let Some((name, bytes)) = asset {
        fs::write(directory.join("assets").join(name), bytes)
            .expect("fixture release asset should be writable");
    }
}
