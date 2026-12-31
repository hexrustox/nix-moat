//! Black-box checks for stable publication from a tested beta asset.
//!
//! Each test prepares a temporary Git repository with a committed stable
//! release manifest, a fake release environment, and a fake stateful release
//! host that persists release state across command invocations. No Nix build
//! or network access is needed.

use std::collections::BTreeMap;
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
const DIFFERENT_ASSET_BYTES: &str = "different release asset bytes\n";
const FIXTURE_ARCHIVE_SRI: &str = "sha256-iZb0JqR0F01/PG4o3/wqy/X+nrCprPCYqhiX+gzJWxs=";

#[derive(Debug, PartialEq, Eq)]
struct ReleaseState {
    is_draft: bool,
    is_prerelease: bool,
    assets: BTreeMap<String, Vec<u8>>,
}

struct StableFixture {
    workspace: Workspace,
    repo: PathBuf,
    host_log: PathBuf,
    environment_log: PathBuf,
    state_dir: PathBuf,
}

impl StableFixture {
    #[expect(
        clippy::too_many_lines,
        reason = "the fixture builder installs the complete multi-command fake release host and environment"
    )]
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
            &["commit", "--quiet", "-m", "stable release manifest"],
            "commit fixture repository",
        );
        run_git(&repo, &["tag", tag], "create fixture release tag");

        let host_log = workspace.root().join("host.log");
        let environment_log = workspace.root().join("environment.log");
        let state_dir = workspace.root().join("host-state");
        fs::write(&host_log, "").expect("host log should be creatable");
        fs::write(&environment_log, "").expect("environment log should be creatable");
        fs::create_dir_all(&state_dir).expect("host state directory should be creatable");

        let host_script = workspace.install_script(
            "release-host",
            &sh,
            r#"printf '%s\n' "$*" >> "${FAKE_RELEASE_HOST_LOG:?}"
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
esac"#,
        );
        let environment_script = workspace.install_script(
            "release-environment",
            &sh,
            r#"printf '%s\n' "$*" >> "${FAKE_RELEASE_ENVIRONMENT_LOG:?}"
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
esac"#,
        );
        workspace.register_command_env("NIX_MOAT_RELEASE_HOST", host_script.as_os_str());
        workspace.register_command_env(
            "NIX_MOAT_RELEASE_ENVIRONMENT",
            environment_script.as_os_str(),
        );
        workspace.register_command_env("FAKE_RELEASE_HOST_LOG", host_log.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_HOST_STATE", state_dir.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_ENVIRONMENT_LOG", environment_log.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_FINGERPRINT", FIXTURE_FINGERPRINT);
        Self {
            workspace,
            repo,
            host_log,
            environment_log,
            state_dir,
        }
    }

    fn stable() -> Self {
        Self::new("0.1.0", &default_stable_manifest(), STABLE_TAG)
    }

    fn run_publish_stable(&self, tag: &str) -> Output {
        self.workspace
            .prepare_command(MOAT_RELEASE_BIN, &self.repo)
            .args(["publish-stable", tag])
            .run("run moat-release publish-stable")
    }

    fn run_publish_stable_with_env(&self, tag: &str, name: &str, value: &str) -> Output {
        self.workspace
            .prepare_command(MOAT_RELEASE_BIN, &self.repo)
            .args(["publish-stable", tag])
            .env(name, value)
            .run("run moat-release publish-stable with environment override")
    }

    fn clear_host_log(&self) {
        fs::write(&self.host_log, "").expect("host log should be truncatable");
    }

    fn host_calls(&self) -> Vec<String> {
        read_calls(&self.host_log, "release host")
    }

    fn environment_calls(&self) -> Vec<String> {
        read_calls(&self.environment_log, "release environment")
    }

    fn release_state(&self, tag: &str) -> Option<ReleaseState> {
        let directory = self.state_dir.join("releases").join(tag);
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

    fn seed_release(
        &self,
        tag: &str,
        is_draft: bool,
        is_prerelease: bool,
        asset: Option<(&str, &[u8])>,
    ) {
        let directory = self.state_dir.join("releases").join(tag);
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

    fn seed_beta(&self, asset: Option<(&str, &[u8])>) {
        self.seed_release(BETA_TAG, false, true, asset);
    }
}

fn read_flag(path: &Path) -> bool {
    fs::read_to_string(path)
        .unwrap_or_else(|error| {
            panic!("input: release state flag {path:?}; expected readable; error: {error}")
        })
        .trim()
        == "1"
}

fn default_stable_manifest() -> Value {
    json!({
        "schemaVersion": 1,
        "version": "0.1.0",
        "target": "x86_64-linux",
        "url": STABLE_URL,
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

fn read_calls(path: &Path, tool: &str) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_else(|error| {
            panic!("input: {tool} log {path:?}; expected readable; error: {error}")
        })
        .lines()
        .map(str::to_owned)
        .collect()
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
fn stable_publication_copies_verified_beta_asset_to_public_release_without_rebuild() {
    let fixture = StableFixture::stable();
    fixture.seed_beta(Some((ARCHIVE_FILE_NAME, FIXTURE_ARCHIVE_BYTES.as_bytes())));
    let beta_before = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: seeded beta release; expected release state"));

    let output = fixture.run_publish_stable(STABLE_TAG);

    assert_success(
        &output,
        "input: stable tag with verified beta asset; expected stable publication to succeed",
    );
    let stable_state = fixture
        .release_state(STABLE_TAG)
        .unwrap_or_else(|| panic!("input: published stable release; expected release state"));
    assert!(
        !stable_state.is_draft && !stable_state.is_prerelease,
        "input: published stable release; expected public non-prerelease; actual isDraft: {}, isPrerelease: {}",
        stable_state.is_draft,
        stable_state.is_prerelease
    );
    assert_eq!(
        stable_state.assets,
        BTreeMap::from([(
            ARCHIVE_FILE_NAME.to_owned(),
            FIXTURE_ARCHIVE_BYTES.as_bytes().to_vec()
        )]),
        "input: published stable release; expected exactly the verified beta asset bytes"
    );
    let beta_after = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: beta release after stable publication; expected state"));
    assert_eq!(
        beta_after, beta_before,
        "input: beta release; expected stable publication to leave beta release untouched"
    );
    let environment_calls = fixture.environment_calls();
    assert!(
        environment_calls
            .iter()
            .any(|call| call.starts_with("source-fingerprint ")),
        "input: stable publication; expected shared source fingerprint verification; actual calls: {environment_calls:?}"
    );
    assert!(
        !environment_calls
            .iter()
            .any(|call| call.starts_with("build-archive")),
        "input: stable publication; expected no archive rebuild through the release environment; actual calls: {environment_calls:?}"
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        6,
        "input: stable publication; expected beta download, stable view, draft create, upload, verify download, and publish; actual calls: {host_calls:?}"
    );
    assert!(
        host_calls[0].starts_with(&format!("release download {BETA_TAG}"))
            && host_calls[0].contains(&format!("--pattern {ARCHIVE_FILE_NAME}")),
        "input: stable publication first host call; expected beta asset download; actual: {:?}",
        host_calls[0]
    );
    assert!(
        host_calls[1].starts_with(&format!("release view {STABLE_TAG}")),
        "input: stable publication second host call; expected stable release state inspection; actual: {:?}",
        host_calls[1]
    );
    assert!(
        host_calls[2].starts_with(&format!("release create {STABLE_TAG}"))
            && host_calls[2].contains("--draft")
            && !host_calls[2].contains("--prerelease"),
        "input: stable publication draft creation; expected draft non-prerelease for stable tag; actual: {:?}",
        host_calls[2]
    );
    assert!(
        host_calls[3].starts_with(&format!("release upload {STABLE_TAG} "))
            && host_calls[3].ends_with(&format!("/{ARCHIVE_FILE_NAME}"))
            && !host_calls[3].contains("--clobber"),
        "input: stable publication upload; expected non-clobbering upload of beta asset bytes; actual: {:?}",
        host_calls[3]
    );
    assert!(
        host_calls[4].starts_with(&format!("release download {STABLE_TAG}"))
            && host_calls[4].contains(&format!("--pattern {ARCHIVE_FILE_NAME}")),
        "input: stable publication upload verification; expected stable asset verification download; actual: {:?}",
        host_calls[4]
    );
    assert!(
        host_calls[5].starts_with(&format!("release edit {STABLE_TAG}"))
            && host_calls[5].contains("--draft=false")
            && host_calls[5].contains("--prerelease=false"),
        "input: stable publication finalization; expected public non-prerelease stable release; actual: {:?}",
        host_calls[5]
    );
}

#[test]
fn missing_beta_asset_prevents_stable_publication() {
    for (case, seed_beta_release) in [
        ("missing beta release", false),
        ("beta release missing asset", true),
    ] {
        let fixture = StableFixture::stable();
        if seed_beta_release {
            fixture.seed_beta(None);
        }
        let beta_before = fixture.release_state(BETA_TAG);

        let output = fixture.run_publish_stable(STABLE_TAG);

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
            &format!("input: {case}; expected missing beta asset rejection"),
        );
        assert_eq!(
            fixture.release_state(STABLE_TAG),
            None,
            "input: {case}; expected no stable release created; actual state: {:?}",
            fixture.release_state(STABLE_TAG)
        );
        assert_eq!(
            fixture.release_state(BETA_TAG),
            beta_before,
            "input: {case}; expected beta release unchanged"
        );
        let host_calls = fixture.host_calls();
        assert_eq!(
            host_calls.len(),
            1,
            "input: {case}; expected only the beta asset download attempt; actual calls: {host_calls:?}"
        );
        assert!(
            host_calls[0].starts_with(&format!("release download {BETA_TAG}"))
                && host_calls[0].contains(&format!("--pattern {ARCHIVE_FILE_NAME}")),
            "input: {case}; expected attempt to download the beta asset; actual calls: {host_calls:?}"
        );
        assert!(
            !fixture
                .environment_calls()
                .iter()
                .any(|call| call.starts_with("build-archive")),
            "input: {case}; expected no archive rebuild; actual environment calls: {:?}",
            fixture.environment_calls()
        );
    }
}

#[test]
fn altered_beta_asset_prevents_stable_publication() {
    let fixture = StableFixture::stable();
    fixture.seed_beta(Some((ARCHIVE_FILE_NAME, DIFFERENT_ASSET_BYTES.as_bytes())));
    let beta_before = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: seeded beta release; expected release state"));

    let output = fixture.run_publish_stable(STABLE_TAG);

    assert_failure_contains(
        &output,
        &[
            "moat-release:",
            "cannot verify",
            "beta release asset",
            ARCHIVE_FILE_NAME,
            "downloaded hash",
            "does not match manifest hash",
            "pinned release manifest",
        ],
        "input: altered beta asset bytes; expected hash mismatch before stable publication",
    );
    assert_eq!(
        fixture.release_state(STABLE_TAG),
        None,
        "input: altered beta asset; expected no stable release created; actual state: {:?}",
        fixture.release_state(STABLE_TAG)
    );
    assert_eq!(
        fixture.release_state(BETA_TAG),
        Some(beta_before),
        "input: altered beta asset; expected beta release unchanged"
    );
    assert_eq!(
        fixture
            .release_state(BETA_TAG)
            .and_then(|state| state.assets.get(ARCHIVE_FILE_NAME).cloned()),
        Some(DIFFERENT_ASSET_BYTES.as_bytes().to_vec()),
        "input: altered beta asset; expected beta bytes preserved"
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        1,
        "input: altered beta asset; expected only beta asset download before verification failure; actual calls: {host_calls:?}"
    );
    assert!(
        host_calls[0].starts_with(&format!("release download {BETA_TAG}")),
        "input: altered beta asset; expected beta asset download; actual calls: {host_calls:?}"
    );
    assert!(
        !fixture
            .environment_calls()
            .iter()
            .any(|call| call.starts_with("build-archive")),
        "input: altered beta asset; expected no archive rebuild; actual environment calls: {:?}",
        fixture.environment_calls()
    );
}

#[test]
fn existing_stable_different_asset_is_not_overwritten_or_published() {
    for (case, is_draft) in [("draft release", true), ("published release", false)] {
        let fixture = StableFixture::stable();
        fixture.seed_beta(Some((ARCHIVE_FILE_NAME, FIXTURE_ARCHIVE_BYTES.as_bytes())));
        fixture.seed_release(
            STABLE_TAG,
            is_draft,
            false,
            Some((ARCHIVE_FILE_NAME, DIFFERENT_ASSET_BYTES.as_bytes())),
        );
        let beta_before = fixture.release_state(BETA_TAG);
        let stable_before = fixture.release_state(STABLE_TAG);

        let output = fixture.run_publish_stable(STABLE_TAG);

        assert_failure_contains(
            &output,
            &[
                "moat-release:",
                "cannot verify",
                "release asset",
                ARCHIVE_FILE_NAME,
                STABLE_TAG,
                "does not match manifest hash",
                "never overwritten",
            ],
            &format!("input: stable {case} with different asset bytes; expected refusal"),
        );
        assert_eq!(
            fixture.release_state(STABLE_TAG),
            stable_before,
            "input: stable {case}; expected existing release state and bytes unchanged"
        );
        assert_eq!(
            fixture.release_state(BETA_TAG),
            beta_before,
            "input: stable {case}; expected beta release unchanged"
        );
        let host_calls = fixture.host_calls();
        assert_eq!(
            host_calls.len(),
            3,
            "input: stable {case}; expected beta download, stable view, and stable verification download only; actual calls: {host_calls:?}"
        );
        assert!(
            host_calls[0].starts_with(&format!("release download {BETA_TAG}"))
                && host_calls[1].starts_with(&format!("release view {STABLE_TAG}"))
                && host_calls[2].starts_with(&format!("release download {STABLE_TAG}")),
            "input: stable {case}; expected no create, upload, or edit; actual calls: {host_calls:?}"
        );
        assert!(
            !fixture
                .environment_calls()
                .iter()
                .any(|call| call.starts_with("build-archive")),
            "input: stable {case}; expected no archive rebuild; actual environment calls: {:?}",
            fixture.environment_calls()
        );
    }
}

#[test]
fn existing_stable_draft_with_matching_asset_resumes_without_reuploading() {
    let fixture = StableFixture::stable();
    fixture.seed_beta(Some((ARCHIVE_FILE_NAME, FIXTURE_ARCHIVE_BYTES.as_bytes())));
    fixture.seed_release(
        STABLE_TAG,
        true,
        false,
        Some((ARCHIVE_FILE_NAME, FIXTURE_ARCHIVE_BYTES.as_bytes())),
    );
    let beta_before = fixture.release_state(BETA_TAG);

    let output = fixture.run_publish_stable(STABLE_TAG);

    assert_success(
        &output,
        "input: stable draft with matching asset; expected resume and publication",
    );
    let stable_state = fixture
        .release_state(STABLE_TAG)
        .unwrap_or_else(|| panic!("input: resumed stable release; expected release state"));
    assert!(
        !stable_state.is_draft && !stable_state.is_prerelease,
        "input: resumed stable release; expected public non-prerelease; actual isDraft: {}, isPrerelease: {}",
        stable_state.is_draft,
        stable_state.is_prerelease
    );
    assert_eq!(
        stable_state
            .assets
            .get(ARCHIVE_FILE_NAME)
            .map(Vec::as_slice),
        Some(FIXTURE_ARCHIVE_BYTES.as_bytes()),
        "input: resumed stable release; expected matching asset bytes preserved"
    );
    assert_eq!(
        fixture.release_state(BETA_TAG),
        beta_before,
        "input: resumed stable release; expected beta release unchanged"
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        4,
        "input: resumed stable draft; expected beta download, stable view, verification download, and publish; actual calls: {host_calls:?}"
    );
    assert!(
        !host_calls.iter().any(
            |call| call.starts_with(&format!("release create {STABLE_TAG}"))
                || call.starts_with(&format!("release upload {STABLE_TAG}"))
        ),
        "input: resumed stable draft; expected no draft creation or reupload; actual calls: {host_calls:?}"
    );
    assert!(
        host_calls[3].starts_with(&format!("release edit {STABLE_TAG}"))
            && host_calls[3].contains("--draft=false")
            && host_calls[3].contains("--prerelease=false"),
        "input: resumed stable draft; expected public non-prerelease finalization; actual calls: {host_calls:?}"
    );
}

#[test]
fn failed_stable_upload_leaves_unpublished_draft_and_retry_publishes_verified_bytes() {
    let fixture = StableFixture::stable();
    fixture.seed_beta(Some((ARCHIVE_FILE_NAME, FIXTURE_ARCHIVE_BYTES.as_bytes())));
    fixture.seed_release(STABLE_TAG, true, false, None);
    let beta_before = fixture.release_state(BETA_TAG);

    let failed =
        fixture.run_publish_stable_with_env(STABLE_TAG, "FAKE_RELEASE_HOST_FAIL_UPLOAD", "1");

    assert_failure_contains(
        &failed,
        &[
            "moat-release:",
            "cannot upload",
            "release asset",
            ARCHIVE_FILE_NAME,
            STABLE_TAG,
            "simulated upload failure",
            "retry publication",
        ],
        "input: failing stable upload; expected upload failure",
    );
    let failed_state = fixture
        .release_state(STABLE_TAG)
        .unwrap_or_else(|| panic!("input: failed stable upload; expected draft release state"));
    assert!(
        failed_state.is_draft && !failed_state.is_prerelease && failed_state.assets.is_empty(),
        "input: failed stable upload; expected unpublished draft with no asset; actual: {failed_state:?}"
    );
    assert_eq!(
        fixture.release_state(BETA_TAG),
        beta_before,
        "input: failed stable upload; expected beta release unchanged"
    );
    assert!(
        !fixture
            .host_calls()
            .iter()
            .any(|call| call.starts_with(&format!("release edit {STABLE_TAG}"))),
        "input: failed stable upload; expected no publication attempt; actual calls: {:?}",
        fixture.host_calls()
    );

    fixture.clear_host_log();
    let retry = fixture.run_publish_stable(STABLE_TAG);

    assert_success(
        &retry,
        "input: retry after failed stable upload; expected draft resume and publication",
    );
    let stable_state = fixture
        .release_state(STABLE_TAG)
        .unwrap_or_else(|| panic!("input: retried stable release; expected release state"));
    assert!(
        !stable_state.is_draft && !stable_state.is_prerelease,
        "input: retried stable release; expected public non-prerelease; actual isDraft: {}, isPrerelease: {}",
        stable_state.is_draft,
        stable_state.is_prerelease
    );
    assert_eq!(
        stable_state
            .assets
            .get(ARCHIVE_FILE_NAME)
            .map(Vec::as_slice),
        Some(FIXTURE_ARCHIVE_BYTES.as_bytes()),
        "input: retried stable release; expected verified beta bytes published"
    );
    assert_eq!(
        fixture.release_state(BETA_TAG),
        beta_before,
        "input: retried stable release; expected beta release unchanged"
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        5,
        "input: retry after failed stable upload; expected beta download, stable view, upload, verification download, and publish; actual calls: {host_calls:?}"
    );
    assert!(
        !host_calls
            .iter()
            .any(|call| call.starts_with(&format!("release create {STABLE_TAG}"))),
        "input: retry after failed stable upload; expected existing draft reused; actual calls: {host_calls:?}"
    );
    assert!(
        host_calls[2].starts_with(&format!("release upload {STABLE_TAG} "))
            && host_calls[2].ends_with(&format!("/{ARCHIVE_FILE_NAME}")),
        "input: retry after failed stable upload; expected upload under archive asset filename; actual calls: {host_calls:?}"
    );
}

#[test]
fn verified_published_stable_release_is_idempotent_on_retry() {
    let fixture = StableFixture::stable();
    fixture.seed_beta(Some((ARCHIVE_FILE_NAME, FIXTURE_ARCHIVE_BYTES.as_bytes())));
    fixture.seed_release(
        STABLE_TAG,
        false,
        false,
        Some((ARCHIVE_FILE_NAME, FIXTURE_ARCHIVE_BYTES.as_bytes())),
    );
    let beta_before = fixture.release_state(BETA_TAG);
    let stable_before = fixture.release_state(STABLE_TAG);

    let output = fixture.run_publish_stable(STABLE_TAG);

    assert_success(
        &output,
        "input: retry of already published stable release with matching asset; expected idempotent success",
    );
    assert_eq!(
        fixture.release_state(STABLE_TAG),
        stable_before,
        "input: idempotent stable retry; expected stable release unchanged"
    );
    assert_eq!(
        fixture.release_state(BETA_TAG),
        beta_before,
        "input: idempotent stable retry; expected beta release unchanged"
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        3,
        "input: idempotent stable retry; expected beta download, stable view, and verification download only; actual calls: {host_calls:?}"
    );
    assert!(
        !host_calls.iter().any(
            |call| call.starts_with(&format!("release create {STABLE_TAG}"))
                || call.starts_with(&format!("release upload {STABLE_TAG}"))
                || call.starts_with(&format!("release edit {STABLE_TAG}"))
        ),
        "input: idempotent stable retry; expected no release mutation; actual calls: {host_calls:?}"
    );
}

#[test]
fn malformed_or_beta_tags_and_mismatched_cargo_version_fail_before_host_or_build() {
    for (case, tag, expected) in [
        (
            "malformed stable tag",
            "0.1.0",
            &["invalid stable release tag", "0.1.0", "expected", "v0.1.0"][..],
        ),
        (
            "beta tag passed to stable publication",
            BETA_TAG,
            &[
                "invalid stable release tag",
                BETA_TAG,
                "beta release tag cannot publish a stable release",
                "v0.1.0",
            ][..],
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
        let fixture = StableFixture::stable();

        let output = fixture.run_publish_stable(tag);

        assert_failure_contains(
            &output,
            expected,
            &format!("input: {case}; expected stable tag prerequisite rejection"),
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
        assert_eq!(
            fixture.release_state(STABLE_TAG),
            None,
            "input: {case}; expected no stable release created"
        );
    }
}

#[test]
fn mismatched_manifest_and_source_fingerprint_fail_before_host_or_build() {
    let mut beta_url_manifest = default_stable_manifest();
    beta_url_manifest["url"] = json!(BETA_URL);
    let fixture = StableFixture::new("0.1.0", &beta_url_manifest, STABLE_TAG);

    let output = fixture.run_publish_stable(STABLE_TAG);

    assert_failure_contains(
        &output,
        &[
            "invalid release manifest",
            "manifest URL channel",
            "beta",
            STABLE_TAG,
        ],
        "input: stable tag with beta manifest URL; expected shared manifest validation rejection",
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: stable tag with beta manifest URL; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
    assert!(
        fixture.environment_calls().is_empty(),
        "input: stable tag with beta manifest URL; expected no release environment call; actual calls: {:?}",
        fixture.environment_calls()
    );

    let fixture = StableFixture::stable();
    let mismatched_fingerprint = "f".repeat(64);
    let output = fixture.run_publish_stable_with_env(
        STABLE_TAG,
        "FAKE_RELEASE_FINGERPRINT",
        &mismatched_fingerprint,
    );

    assert_failure_contains(
        &output,
        &[
            "invalid release manifest",
            "source fingerprint",
            FIXTURE_FINGERPRINT,
            &mismatched_fingerprint,
            "does not match",
        ],
        "input: mismatched source fingerprint; expected shared fingerprint rejection",
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: mismatched source fingerprint; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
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
            .any(|call| call.starts_with("build-archive")),
        "input: mismatched source fingerprint; expected no archive rebuild; actual calls: {environment_calls:?}"
    );
    assert_eq!(
        fixture.release_state(STABLE_TAG),
        None,
        "input: mismatched source fingerprint; expected no stable release created"
    );
}
