//! Black-box checks for retry-safe release publication.
//!
//! Each test prepares a temporary Git repository with a committed release
//! manifest, a fixture archive, and a fake release host that persists release
//! state across command invocations. No Nix build or network access is needed.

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

#[derive(Debug)]
struct ReleaseState {
    is_draft: bool,
    is_prerelease: bool,
    assets: BTreeMap<String, Vec<u8>>,
}

struct PublicationFixture {
    workspace: Workspace,
    repo: PathBuf,
    host_log: PathBuf,
    environment_log: PathBuf,
    state_dir: PathBuf,
    archive_path: PathBuf,
}

impl PublicationFixture {
    fn beta() -> Self {
        Self::new("0.1.0", &default_manifest(BETA_URL), Some(BETA_TAG))
    }

    fn stable() -> Self {
        Self::new("0.1.0", &default_manifest(STABLE_URL), Some(STABLE_TAG))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the fixture builder installs the complete multi-command fake release host and workspace repository"
    )]
    fn new(cargo_version: &str, manifest: &Value, tag: Option<&str>) -> Self {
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
        if let Some(tag) = tag {
            run_git(&repo, &["tag", tag], "create fixture release tag");
        }

        let host_log = workspace.root().join("host.log");
        let environment_log = workspace.root().join("environment.log");
        let state_dir = workspace.root().join("host-state");
        fs::write(&host_log, "").expect("host log should be creatable");
        fs::write(&environment_log, "").expect("environment log should be creatable");
        fs::create_dir_all(&state_dir).expect("host state directory should be creatable");
        let archive_path = workspace.root().join(format!("12345-{ARCHIVE_FILE_NAME}"));
        fs::write(&archive_path, FIXTURE_ARCHIVE_BYTES)
            .expect("fixture archive should be creatable");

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
printf 'unexpected release environment call\n' >&2
exit 7"#,
        );
        workspace.register_command_env("NIX_MOAT_RELEASE_HOST", host_script.as_os_str());
        workspace.register_command_env(
            "NIX_MOAT_RELEASE_ENVIRONMENT",
            environment_script.as_os_str(),
        );
        workspace.register_command_env("FAKE_RELEASE_HOST_LOG", host_log.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_HOST_STATE", state_dir.as_os_str());
        workspace.register_command_env("FAKE_RELEASE_ENVIRONMENT_LOG", environment_log.as_os_str());
        Self {
            workspace,
            repo,
            host_log,
            environment_log,
            state_dir,
            archive_path,
        }
    }

    fn run_publish(&self, tag: &str) -> Output {
        self.workspace
            .prepare_command(MOAT_RELEASE_BIN, &self.repo)
            .arg("publish")
            .arg(tag)
            .arg(&self.archive_path)
            .run("run moat-release publish")
    }

    fn run_publish_with_env(&self, tag: &str, name: &str, value: &str) -> Output {
        self.workspace
            .prepare_command(MOAT_RELEASE_BIN, &self.repo)
            .arg("publish")
            .arg(tag)
            .arg(&self.archive_path)
            .env(name, value)
            .run("run moat-release publish with environment override")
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
}

fn read_flag(path: &Path) -> bool {
    fs::read_to_string(path)
        .unwrap_or_else(|error| {
            panic!("input: release state flag {path:?}; expected readable; error: {error}")
        })
        .trim()
        == "1"
}

fn default_manifest(url: &str) -> Value {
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
fn publishing_missing_beta_release_creates_draft_uploads_verifies_and_publishes() {
    let fixture = PublicationFixture::beta();

    let output = fixture.run_publish(BETA_TAG);

    assert_success(
        &output,
        "input: beta tag with no existing release; expected publication to succeed",
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: published beta release; expected release state"));
    assert!(
        !state.is_draft,
        "input: published beta release; expected release to be public; actual isDraft: {}",
        state.is_draft
    );
    assert!(
        state.is_prerelease,
        "input: published beta release; expected prerelease flag; actual isPrerelease: {}",
        state.is_prerelease
    );
    assert_eq!(
        state.assets,
        BTreeMap::from([(
            ARCHIVE_FILE_NAME.to_owned(),
            FIXTURE_ARCHIVE_BYTES.as_bytes().to_vec()
        )]),
        "input: published beta release; expected exactly the manifest archive asset with built bytes"
    );
    assert_eq!(
        read_calls_path(&fixture.archive_path),
        FIXTURE_ARCHIVE_BYTES.as_bytes(),
        "input: source fixture archive; expected publication to leave it unchanged"
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        5,
        "input: beta publication; expected view, create, upload, verify download, and publish host calls; actual calls: {host_calls:?}"
    );
    assert!(
        host_calls[0].starts_with(&format!("release view {BETA_TAG}")),
        "input: beta publication first host call; expected release view for {BETA_TAG}; actual: {:?}",
        host_calls[0]
    );
    assert!(
        host_calls[1].starts_with(&format!("release create {BETA_TAG}"))
            && host_calls[1].contains("--draft")
            && host_calls[1].contains("--prerelease")
            && host_calls[1].contains("--verify-tag"),
        "input: beta publication draft creation; expected a draft prerelease for the existing tag; actual: {:?}",
        host_calls[1]
    );
    assert!(
        host_calls[2].starts_with(&format!("release upload {BETA_TAG} "))
            && host_calls[2].ends_with(&format!("/{ARCHIVE_FILE_NAME}"))
            && !host_calls[2].contains("--clobber"),
        "input: beta publication asset upload; expected non-clobbering upload under asset filename {ARCHIVE_FILE_NAME:?}; actual: {:?}",
        host_calls[2]
    );
    assert!(
        host_calls[3].starts_with(&format!("release download {BETA_TAG}"))
            && host_calls[3].contains(&format!("--pattern {ARCHIVE_FILE_NAME}")),
        "input: beta publication upload verification; expected host download of the uploaded asset; actual: {:?}",
        host_calls[3]
    );
    assert!(
        host_calls[4].starts_with(&format!("release edit {BETA_TAG}"))
            && host_calls[4].contains("--draft=false")
            && host_calls[4].contains("--prerelease=true"),
        "input: beta publication finalization; expected draft prerelease publication; actual: {:?}",
        host_calls[4]
    );
    assert!(
        fixture.environment_calls().is_empty(),
        "input: beta publication; expected no release environment rebuild; actual calls: {:?}",
        fixture.environment_calls()
    );
}

fn read_calls_path(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|error| {
        panic!("input: fixture archive {path:?}; expected readable; error: {error}")
    })
}

#[test]
fn partial_draft_with_matching_asset_resumes_and_publishes_without_reuploading() {
    let fixture = PublicationFixture::beta();
    fixture.seed_release(
        BETA_TAG,
        true,
        true,
        Some((ARCHIVE_FILE_NAME, FIXTURE_ARCHIVE_BYTES.as_bytes())),
    );

    let output = fixture.run_publish(BETA_TAG);

    assert_success(
        &output,
        "input: draft beta release whose asset already matches the manifest; expected resume and publication",
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: resumed beta release; expected release state"));
    assert!(
        !state.is_draft && state.is_prerelease,
        "input: resumed beta release; expected published prerelease; actual isDraft: {}, isPrerelease: {}",
        state.is_draft,
        state.is_prerelease
    );
    assert_eq!(
        state.assets.get(ARCHIVE_FILE_NAME).map(Vec::as_slice),
        Some(FIXTURE_ARCHIVE_BYTES.as_bytes()),
        "input: resumed beta release; expected matching asset bytes preserved"
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        3,
        "input: resume with existing matching asset; expected view, verify download, and publish calls; actual calls: {host_calls:?}"
    );
    assert!(
        host_calls[0].starts_with(&format!("release view {BETA_TAG}")),
        "input: resume first host call; expected release view; actual: {:?}",
        host_calls[0]
    );
    assert!(
        host_calls[1].starts_with(&format!("release download {BETA_TAG}")),
        "input: resume second host call; expected existing asset verification download; actual: {:?}",
        host_calls[1]
    );
    assert!(
        host_calls[2].starts_with(&format!("release edit {BETA_TAG}"))
            && host_calls[2].contains("--draft=false"),
        "input: resume final host call; expected publication of existing draft; actual: {:?}",
        host_calls[2]
    );
    assert!(
        !host_calls
            .iter()
            .any(|call| call.starts_with("release create") || call.starts_with("release upload")),
        "input: resume with existing matching asset; expected no draft creation or reupload; actual calls: {host_calls:?}"
    );
}

#[test]
fn partial_draft_without_asset_uploads_and_publishes_without_recreating_draft() {
    let fixture = PublicationFixture::beta();
    fixture.seed_release(BETA_TAG, true, true, None);

    let output = fixture.run_publish(BETA_TAG);

    assert_success(
        &output,
        "input: draft beta release missing the archive asset; expected upload, verification, and publication",
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: resumed beta release; expected release state"));
    assert!(
        !state.is_draft && state.is_prerelease,
        "input: resumed beta release; expected published prerelease; actual isDraft: {}, isPrerelease: {}",
        state.is_draft,
        state.is_prerelease
    );
    assert_eq!(
        state.assets.get(ARCHIVE_FILE_NAME).map(Vec::as_slice),
        Some(FIXTURE_ARCHIVE_BYTES.as_bytes()),
        "input: resumed beta release; expected uploaded archive asset bytes"
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        4,
        "input: resume missing asset; expected view, upload, verification download, and publish calls; actual calls: {host_calls:?}"
    );
    assert!(
        host_calls[1].starts_with(&format!("release upload {BETA_TAG} ")),
        "input: resume missing asset second call; expected upload; actual: {:?}",
        host_calls[1]
    );
    assert!(
        !host_calls
            .iter()
            .any(|call| call.starts_with("release create")),
        "input: resume missing asset; expected existing draft reused; actual calls: {host_calls:?}"
    );
}

#[test]
fn existing_different_asset_aborts_without_overwriting_or_publishing() {
    for (case, is_draft) in [("draft release", true), ("published release", false)] {
        let fixture = PublicationFixture::beta();
        fixture.seed_release(
            BETA_TAG,
            is_draft,
            true,
            Some((ARCHIVE_FILE_NAME, DIFFERENT_ASSET_BYTES.as_bytes())),
        );

        let output = fixture.run_publish(BETA_TAG);

        assert_failure_contains(
            &output,
            &[
                "moat-release:",
                "cannot verify",
                "release asset",
                ARCHIVE_FILE_NAME,
                BETA_TAG,
                "does not match manifest hash",
                "never overwritten",
            ],
            &format!(
                "input: {case} with different asset bytes; expected refusal without overwrite"
            ),
        );
        let state = fixture
            .release_state(BETA_TAG)
            .unwrap_or_else(|| panic!("input: {case}; expected release state to remain"));
        assert_eq!(
            (state.is_draft, state.is_prerelease),
            (is_draft, true),
            "input: {case}; expected release publication state unchanged"
        );
        assert_eq!(
            state.assets.get(ARCHIVE_FILE_NAME).map(Vec::as_slice),
            Some(DIFFERENT_ASSET_BYTES.as_bytes()),
            "input: {case}; expected existing different asset bytes preserved"
        );
        let host_calls = fixture.host_calls();
        assert_eq!(
            host_calls.len(),
            2,
            "input: {case}; expected view and verification download only; actual calls: {host_calls:?}"
        );
        assert!(
            host_calls[0].starts_with(&format!("release view {BETA_TAG}"))
                && host_calls[1].starts_with(&format!("release download {BETA_TAG}")),
            "input: {case}; expected no upload, creation, or publication; actual calls: {host_calls:?}"
        );
    }
}

#[test]
fn failed_upload_leaves_unpublished_draft_and_retry_publishes() {
    let fixture = PublicationFixture::beta();

    let failed = fixture.run_publish_with_env(BETA_TAG, "FAKE_RELEASE_HOST_FAIL_UPLOAD", "1");

    assert_failure_contains(
        &failed,
        &[
            "moat-release:",
            "cannot upload",
            "release asset",
            ARCHIVE_FILE_NAME,
            BETA_TAG,
            "simulated upload failure",
        ],
        "input: failing asset upload; expected upload failure",
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: failed upload; expected unpublished draft to exist"));
    assert!(
        state.is_draft,
        "input: failed upload; expected draft to remain unpublished; actual isDraft: {}",
        state.is_draft
    );
    assert!(
        state.assets.is_empty(),
        "input: failed upload; expected no uploaded assets; actual assets: {:?}",
        state.assets.keys().collect::<Vec<_>>()
    );
    assert!(
        !fixture
            .host_calls()
            .iter()
            .any(|call| call.starts_with("release edit")),
        "input: failed upload; expected no publication attempt; actual calls: {:?}",
        fixture.host_calls()
    );

    fixture.clear_host_log();
    let retry = fixture.run_publish(BETA_TAG);

    assert_success(
        &retry,
        "input: retry after failed upload; expected draft resume and publication",
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: retried release; expected release state"));
    assert!(
        !state.is_draft && state.is_prerelease,
        "input: retried release; expected public prerelease; actual isDraft: {}, isPrerelease: {}",
        state.is_draft,
        state.is_prerelease
    );
    assert_eq!(
        state.assets.get(ARCHIVE_FILE_NAME).map(Vec::as_slice),
        Some(FIXTURE_ARCHIVE_BYTES.as_bytes()),
        "input: retried release; expected uploaded archive bytes"
    );
    let host_calls = fixture.host_calls();
    assert!(
        !host_calls
            .iter()
            .any(|call| call.starts_with("release create")),
        "input: retry after failed upload; expected existing draft reused; actual calls: {host_calls:?}"
    );
}

#[test]
fn failed_publication_leaves_unpublished_draft_with_asset_and_retry_publishes_without_reupload() {
    let fixture = PublicationFixture::beta();

    let failed = fixture.run_publish_with_env(BETA_TAG, "FAKE_RELEASE_HOST_FAIL_PUBLISH", "1");

    assert_failure_contains(
        &failed,
        &[
            "moat-release:",
            "cannot publish",
            "release",
            BETA_TAG,
            "simulated publish failure",
        ],
        "input: failing release publication; expected publish failure",
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: failed publication; expected draft release to exist"));
    assert!(
        state.is_draft && state.is_prerelease,
        "input: failed publication; expected draft prerelease to remain unpublished; actual isDraft: {}, isPrerelease: {}",
        state.is_draft,
        state.is_prerelease
    );
    assert_eq!(
        state.assets.get(ARCHIVE_FILE_NAME).map(Vec::as_slice),
        Some(FIXTURE_ARCHIVE_BYTES.as_bytes()),
        "input: failed publication; expected verified asset to remain in draft"
    );

    fixture.clear_host_log();
    let retry = fixture.run_publish(BETA_TAG);

    assert_success(
        &retry,
        "input: retry after failed publication; expected draft publication to succeed",
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: retried release; expected release state"));
    assert!(
        !state.is_draft && state.is_prerelease,
        "input: retried release; expected public prerelease; actual isDraft: {}, isPrerelease: {}",
        state.is_draft,
        state.is_prerelease
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        3,
        "input: retry after failed publication; expected view, verify download, and publish calls; actual calls: {host_calls:?}"
    );
    assert!(
        !host_calls
            .iter()
            .any(|call| call.starts_with("release upload") || call.starts_with("release create")),
        "input: retry after failed publication; expected no reupload or draft recreation; actual calls: {host_calls:?}"
    );
}

#[test]
fn corrupted_upload_is_not_published_and_retry_never_overwrites_it() {
    let fixture = PublicationFixture::beta();

    let failed = fixture.run_publish_with_env(BETA_TAG, "FAKE_RELEASE_HOST_CORRUPT_UPLOAD", "1");

    assert_failure_contains(
        &failed,
        &[
            "moat-release:",
            "cannot verify",
            "release asset",
            ARCHIVE_FILE_NAME,
            "does not match manifest hash",
        ],
        "input: corrupted uploaded asset; expected verification failure before publication",
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: corrupted upload; expected draft release to remain"));
    assert!(
        state.is_draft,
        "input: corrupted upload; expected draft to remain unpublished; actual isDraft: {}",
        state.is_draft
    );
    assert_eq!(
        state.assets.get(ARCHIVE_FILE_NAME).map(Vec::as_slice),
        Some(b"corrupted upload bytes\n".as_slice()),
        "input: corrupted upload; expected uploaded bytes preserved in draft"
    );
    assert!(
        !fixture
            .host_calls()
            .iter()
            .any(|call| call.starts_with("release edit")),
        "input: corrupted upload; expected no publication attempt; actual calls: {:?}",
        fixture.host_calls()
    );

    fixture.clear_host_log();
    let retry = fixture.run_publish(BETA_TAG);

    assert_failure_contains(
        &retry,
        &[
            "cannot verify",
            "release asset",
            ARCHIVE_FILE_NAME,
            "does not match manifest hash",
            "never overwritten",
        ],
        "input: retry over corrupted draft asset; expected refusal without overwrite",
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: retry over corrupted asset; expected draft release"));
    assert!(
        state.is_draft,
        "input: retry over corrupted asset; expected draft to remain unpublished"
    );
    assert_eq!(
        state.assets.get(ARCHIVE_FILE_NAME).map(Vec::as_slice),
        Some(b"corrupted upload bytes\n".as_slice()),
        "input: retry over corrupted asset; expected corrupted bytes preserved without overwrite"
    );
    assert!(
        !fixture
            .host_calls()
            .iter()
            .any(|call| call.starts_with("release upload") || call.starts_with("release edit")),
        "input: retry over corrupted asset; expected no upload or publication; actual calls: {:?}",
        fixture.host_calls()
    );
}

#[test]
fn verified_published_release_is_idempotent_on_retry() {
    let fixture = PublicationFixture::beta();
    assert_success(
        &fixture.run_publish(BETA_TAG),
        "input: first beta publication; expected success",
    );
    fixture.clear_host_log();

    let retry = fixture.run_publish(BETA_TAG);

    assert_success(
        &retry,
        "input: retry of already published beta release with matching asset; expected idempotent success",
    );
    let host_calls = fixture.host_calls();
    assert_eq!(
        host_calls.len(),
        2,
        "input: idempotent retry; expected view and verification download only; actual calls: {host_calls:?}"
    );
    assert!(
        !host_calls
            .iter()
            .any(|call| call.starts_with("release create")
                || call.starts_with("release upload")
                || call.starts_with("release edit")),
        "input: idempotent retry; expected no release mutation; actual calls: {host_calls:?}"
    );
    let state = fixture
        .release_state(BETA_TAG)
        .unwrap_or_else(|| panic!("input: idempotent retry; expected release state"));
    assert!(
        !state.is_draft && state.is_prerelease,
        "input: idempotent retry; expected public prerelease unchanged"
    );
    assert_eq!(
        state.assets.get(ARCHIVE_FILE_NAME).map(Vec::as_slice),
        Some(FIXTURE_ARCHIVE_BYTES.as_bytes()),
        "input: idempotent retry; expected asset bytes unchanged"
    );
}

#[test]
fn invalid_publication_inputs_fail_before_release_host_contact() {
    let fixture = PublicationFixture::beta();
    fs::write(&fixture.archive_path, DIFFERENT_ASSET_BYTES)
        .expect("fixture archive should be writable");

    let output = fixture.run_publish(BETA_TAG);

    assert_failure_contains(
        &output,
        &[
            "moat-release:",
            "cannot verify",
            "release archive",
            "archive hash",
            "does not match manifest hash",
            FIXTURE_ARCHIVE_SRI,
        ],
        "input: archive bytes differing from manifest; expected pre-host hash rejection",
    );
    assert!(
        fixture.host_calls().is_empty(),
        "input: archive hash mismatch; expected no release host contact; actual calls: {:?}",
        fixture.host_calls()
    );
    assert!(
        fixture.release_state(BETA_TAG).is_none(),
        "input: archive hash mismatch; expected no release created"
    );

    for (case, tag, expected) in [
        (
            "malformed beta tag",
            "v0.1.0-beta.2",
            &["invalid release tag", "v0.1.0-beta.2", "expected"][..],
        ),
        (
            "stable tag with beta manifest URL",
            STABLE_TAG,
            &[
                "invalid release manifest",
                "manifest URL channel",
                "beta",
                STABLE_TAG,
            ][..],
        ),
    ] {
        let fixture = PublicationFixture::beta();
        let output = fixture.run_publish(tag);

        assert_failure_contains(
            &output,
            expected,
            &format!("input: {case}; expected pre-host validation rejection"),
        );
        assert!(
            fixture.host_calls().is_empty(),
            "input: {case}; expected no release host contact; actual calls: {:?}",
            fixture.host_calls()
        );
        assert!(
            fixture.environment_calls().is_empty(),
            "input: {case}; expected no release environment contact; actual calls: {:?}",
            fixture.environment_calls()
        );
    }
}

#[test]
fn stable_tag_publishes_a_non_prerelease_release() {
    let fixture = PublicationFixture::stable();

    let output = fixture.run_publish(STABLE_TAG);

    assert_success(
        &output,
        "input: stable tag with no existing release; expected publication to succeed",
    );
    let state = fixture
        .release_state(STABLE_TAG)
        .unwrap_or_else(|| panic!("input: published stable release; expected release state"));
    assert!(
        !state.is_draft && !state.is_prerelease,
        "input: published stable release; expected public non-prerelease; actual isDraft: {}, isPrerelease: {}",
        state.is_draft,
        state.is_prerelease
    );
    let host_calls = fixture.host_calls();
    assert!(
        host_calls[1].starts_with(&format!("release create {STABLE_TAG}"))
            && host_calls[1].contains("--draft")
            && !host_calls[1].contains("--prerelease"),
        "input: stable publication draft creation; expected draft without prerelease flag; actual: {:?}",
        host_calls[1]
    );
    assert!(
        host_calls[4].contains("--draft=false") && host_calls[4].contains("--prerelease=false"),
        "input: stable publication finalization; expected non-prerelease publication; actual: {:?}",
        host_calls[4]
    );
}
