//! Shared release-tag validation for pre-push checks and CI.

use std::path::Path;

use nix_moat::{Detail, Failure, quote};

use crate::environment::ReleaseEnvironment;
use crate::manifest::{self, MANIFEST_RELATIVE_PATH, ReleaseManifest};
use crate::project;
use crate::tag::ReleaseTag;

/// Validates a release tag against a clean checkout of its tagged source.
pub(crate) fn run(
    tag_text: &str,
    explicit_commit: Option<&str>,
    cwd: &Path,
) -> Result<(), Failure> {
    let tag = ReleaseTag::parse(tag_text).map_err(|detail| {
        Failure::invalid(format!("release tag {}", quote(tag_text)))
            .cause(Detail::new(detail))
            .hint("use a release tag such as 'v0.1.0-beta.1' or 'v0.1.0'")
    })?;

    let root = project::discover_root(cwd)?;
    let commit = project::resolve_release_commit(&root, tag_text, explicit_commit)?;
    let snapshot = project::export_commit(&root, &commit, tag_text)?;
    let source_root = snapshot.path();

    let cargo_version = project::cargo_package_version(source_root)?;
    if cargo_version != tag.version() {
        return Err(Failure::invalid(format!("release tag {}", quote(tag_text)))
            .cause(Detail::new(format!(
                "Cargo package version {} does not match tag version {}",
                quote(&cargo_version),
                quote(tag.version())
            )))
            .hint(format!(
                "set the {} package version to {} or choose a matching release tag",
                quote("Cargo.toml"),
                quote(tag.version())
            )));
    }

    let manifest_text = manifest::read_manifest_text(source_root)?;
    let manifest = manifest::parse_json(&manifest_text)?;
    manifest::validate_for_release_tag(&manifest, &tag, tag_text, project::SUPPORTED_PLATFORM)?;

    let environment = ReleaseEnvironment::from_env();
    validate_source_fingerprint(&manifest, source_root, &environment)?;

    crate::print_state_message("building release archive");
    let archive_path =
        environment.build_archive(source_root, tag.version(), project::SUPPORTED_PLATFORM)?;
    let rebuilt_sha256 = manifest::sha256_sri_file(&archive_path)?;
    if rebuilt_sha256 != manifest.sha256 {
        return Err(Failure::cannot(
            "verify",
            format!("rebuild of release tag {}", quote(tag_text)),
        )
        .cause(Detail::new(format!(
            "rebuilt archive hash {} does not match manifest hash {}",
            quote(&rebuilt_sha256),
            quote(&manifest.sha256)
        )))
        .hint("rebuild the release archive through the pinned release environment and update the manifest"));
    }
    Ok(())
}

/// Verifies that the manifest source fingerprint matches `source_root`.
pub(crate) fn validate_source_fingerprint(
    manifest: &ReleaseManifest,
    source_root: &Path,
    environment: &ReleaseEnvironment,
) -> Result<(), Failure> {
    let source_fingerprint = environment.source_fingerprint(source_root)?;
    if !manifest::fingerprint_matches(&manifest.source_fingerprint, &source_fingerprint) {
        return Err(Failure::invalid(format!(
            "release manifest {}",
            quote(MANIFEST_RELATIVE_PATH)
        ))
        .cause(Detail::new(format!(
            "source fingerprint {} does not match manifest fingerprint {}",
            quote(&source_fingerprint),
            quote(&manifest.source_fingerprint)
        )))
        .hint(
            "rebuild the release manifest from the tagged source and review the fingerprint change",
        ));
    }
    Ok(())
}
