//! Black-box checks for stable publication from a tested beta asset.
//!
//! Each test prepares a temporary Git repository with a committed stable
//! release manifest, a fake release environment, and a fake stateful release
//! host that persists release state across command invocations. No Nix build
//! or network access is needed.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Output;

use serde_json::{Value, json};

use support::release::{
    ARCHIVE_FILE_NAME, BETA_TAG, BETA_URL, DIFFERENT_ASSET_BYTES, FIXTURE_ARCHIVE_BYTES,
    FIXTURE_FINGERPRINT, ReleaseState, STABLE_TAG, STABLE_URL, assert_failure_contains,
    assert_success, initialize_repository, install_source_fingerprint_release_environment,
    install_stateful_release_host, manifest, prepare_release_command, read_calls, shell,
};
use support::workspace::Workspace;

#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;

struct StableFixture {
    workspace: Workspace,
    repo: PathBuf,
    host_log: PathBuf,
    environment_log: PathBuf,
    state_dir: PathBuf,
}

impl StableFixture {
    fn new(cargo_version: &str, manifest: &Value, tag: &str) -> Self {
        let workspace = Workspace::new();
        let repo = initialize_repository(
            &workspace,
            cargo_version,
            Some(manifest),
            "stable release manifest",
            Some(tag),
        );
        let environment_log = workspace.root().join("environment.log");
        let sh = shell();
        let (host_log, state_dir) = install_stateful_release_host(&workspace, &sh);
        install_source_fingerprint_release_environment(
            &workspace,
            &sh,
            &environment_log,
            FIXTURE_FINGERPRINT,
        );
        Self {
            workspace,
            repo,
            host_log,
            environment_log,
            state_dir,
        }
    }

    fn stable() -> Self {
        Self::new("0.1.0", &manifest(STABLE_URL), STABLE_TAG)
    }

    fn run_publish_stable(&self, tag: &str) -> Output {
        prepare_release_command(&self.workspace, &self.repo, &["publish-stable", tag])
            .run("run moat-release publish-stable")
    }

    fn run_publish_stable_with_env(&self, tag: &str, name: &str, value: &str) -> Output {
        prepare_release_command(&self.workspace, &self.repo, &["publish-stable", tag])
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

    fn seed_beta(&self, asset: Option<(&str, &[u8])>) {
        self.seed_release(BETA_TAG, false, true, asset);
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
    let mut beta_url_manifest = manifest(STABLE_URL);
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
