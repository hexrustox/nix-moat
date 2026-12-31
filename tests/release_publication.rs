//! Black-box checks for retry-safe release publication.
//!
//! Each test prepares a temporary Git repository with a committed release
//! manifest, a fixture archive, and a fake release host that persists release
//! state across command invocations. No Nix build or network access is needed.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;

use support::release::{
    ARCHIVE_FILE_NAME, BETA_TAG, BETA_URL, DIFFERENT_ASSET_BYTES, FIXTURE_ARCHIVE_BYTES,
    FIXTURE_ARCHIVE_SRI, ReleaseState, STABLE_TAG, STABLE_URL, assert_failure_contains,
    assert_success, initialize_repository, install_rejecting_release_environment,
    install_stateful_release_host, manifest, prepare_release_command, read_calls, shell,
};
use support::workspace::Workspace;

#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;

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
        Self::new("0.1.0", &manifest(BETA_URL), Some(BETA_TAG))
    }

    fn stable() -> Self {
        Self::new("0.1.0", &manifest(STABLE_URL), Some(STABLE_TAG))
    }

    fn new(cargo_version: &str, manifest: &Value, tag: Option<&str>) -> Self {
        let workspace = Workspace::new();
        let repo = initialize_repository(
            &workspace,
            cargo_version,
            Some(manifest),
            "release manifest",
            tag,
        );
        let environment_log = workspace.root().join("environment.log");
        let archive_path = workspace.root().join(format!("12345-{ARCHIVE_FILE_NAME}"));
        fs::write(&archive_path, FIXTURE_ARCHIVE_BYTES)
            .expect("fixture archive should be creatable");
        let sh = shell();
        let (host_log, state_dir) = install_stateful_release_host(&workspace, &sh);
        install_rejecting_release_environment(&workspace, &sh, &environment_log);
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
        prepare_release_command(
            &self.workspace,
            &self.repo,
            &["publish", tag, self.archive_path.to_string_lossy().as_ref()],
        )
        .run("run moat-release publish")
    }

    fn run_publish_with_env(&self, tag: &str, name: &str, value: &str) -> Output {
        prepare_release_command(
            &self.workspace,
            &self.repo,
            &["publish", tag, self.archive_path.to_string_lossy().as_ref()],
        )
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
        support::release::release_state(&self.state_dir, tag)
    }

    fn seed_release(
        &self,
        tag: &str,
        is_draft: bool,
        is_prerelease: bool,
        asset: Option<(&str, &[u8])>,
    ) {
        support::release::seed_release_state(&self.state_dir, tag, is_draft, is_prerelease, asset);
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
