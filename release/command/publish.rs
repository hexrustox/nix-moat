//! Retry-safe publication of a verified release archive.
//!
//! Publication validates the release manifest and archive hash before touching
//! the release host. It creates or resumes an unpublished draft, uploads the
//! archive only when the draft lacks it, verifies the uploaded bytes, and
//! publishes the release only after verification succeeds. Existing assets
//! with different bytes are never overwritten, and already published releases
//! are never modified.

use std::fs;
use std::path::Path;

use nix_moat::{Detail, Failure, quote};

use crate::environment::ReleaseEnvironment;
use crate::host::{ReleaseHost, ReleaseState};
use crate::manifest;
use crate::project::{self, TemporaryDirectory};
use crate::tag::ReleaseTag;
use crate::validate;

/// Validates the release inputs and publishes the verified archive.
pub(crate) fn run(tag_text: &str, archive_path: &Path, cwd: &Path) -> Result<(), Failure> {
    let root = project::discover_root(cwd)?;
    let tag = ReleaseTag::parse(tag_text).map_err(|detail| {
        Failure::invalid(format!("release tag {}", quote(tag_text)))
            .cause(Detail::new(detail))
            .hint("use a release tag such as 'v0.1.0-beta.1' or 'v0.1.0'")
    })?;
    let cargo_version = project::cargo_package_version(&root)?;
    if cargo_version != tag.version() {
        return Err(Failure::invalid(format!("release tag {}", quote(tag_text)))
            .cause(Detail::new(format!(
                "Cargo package version {} does not match tag version {}",
                quote(&cargo_version),
                quote(tag.version())
            )))
            .hint(format!(
                "set the {} package version to {} or publish a matching release tag",
                quote("Cargo.toml"),
                quote(tag.version())
            )));
    }

    let manifest_text = manifest::read_manifest_text(&root)?;
    let manifest = manifest::parse_json(&manifest_text)?;
    manifest::validate_for_release_tag(&manifest, &tag, tag_text, project::SUPPORTED_PLATFORM)?;
    let asset_name = manifest::archive_file_name(tag.version(), project::SUPPORTED_PLATFORM);

    let staging = TemporaryDirectory::create()?;
    let staged_archive = staging.path().join(&asset_name);
    let metadata = fs::metadata(archive_path).map_err(|error| {
        Failure::cannot(
            "read",
            format!("release archive {}", quote(archive_path.display())),
        )
        .cause(error)
    })?;
    if !metadata.is_file() {
        return Err(
            Failure::invalid(format!("release archive {}", quote(archive_path.display())))
                .cause(Detail::new("is not a file")),
        );
    }
    fs::copy(archive_path, &staged_archive).map_err(|error| {
        Failure::cannot(
            "copy",
            format!(
                "release archive {} into publication staging",
                quote(archive_path.display())
            ),
        )
        .cause(error)
    })?;
    let actual_sha256 = manifest::sha256_sri_file(&staged_archive)?;
    if actual_sha256 != manifest.sha256 {
        return Err(Failure::cannot(
            "verify",
            format!("release archive {}", quote(archive_path.display())),
        )
        .cause(Detail::new(format!(
            "archive hash {} does not match manifest hash {}",
            quote(&actual_sha256),
            quote(&manifest.sha256)
        )))
        .hint(
            "rebuild the release archive through the pinned release environment and update the manifest",
        ));
    }

    publish_archive(
        &tag,
        tag_text,
        &asset_name,
        &staged_archive,
        &manifest.sha256,
    )
}

/// Verifies the stable release inputs and publishes the tested beta asset bytes.
pub(crate) fn run_stable(tag_text: &str, cwd: &Path) -> Result<(), Failure> {
    let root = project::discover_root(cwd)?;
    let tag = ReleaseTag::parse(tag_text).map_err(|detail| {
        Failure::invalid(format!("stable release tag {}", quote(tag_text)))
            .cause(Detail::new(detail))
            .hint("use a stable release tag such as 'v0.1.0'")
    })?;
    let version = match &tag {
        ReleaseTag::Stable { version } => version.clone(),
        ReleaseTag::Beta { .. } => {
            return Err(
                Failure::invalid(format!("stable release tag {}", quote(tag_text)))
                    .cause(Detail::new(
                        "beta release tag cannot publish a stable release",
                    ))
                    .hint("use a stable release tag such as 'v0.1.0'"),
            );
        }
    };

    let cargo_version = project::cargo_package_version(&root)?;
    if cargo_version != version {
        return Err(
            Failure::invalid(format!("stable release tag {}", quote(tag_text)))
                .cause(Detail::new(format!(
                    "Cargo package version {} does not match tag version {}",
                    quote(&cargo_version),
                    quote(&version)
                )))
                .hint(format!(
                    "set the {} package version to {} or choose a matching stable tag",
                    quote("Cargo.toml"),
                    quote(&version)
                )),
        );
    }

    let manifest_text = manifest::read_manifest_text(&root)?;
    let manifest = manifest::parse_json(&manifest_text)?;
    manifest::validate_for_release_tag(&manifest, &tag, tag_text, project::SUPPORTED_PLATFORM)?;
    let archive_file_name = manifest::archive_file_name(&version, project::SUPPORTED_PLATFORM);

    let environment = ReleaseEnvironment::from_env();
    validate::validate_source_fingerprint(&manifest, &root, &environment)?;

    let beta_tag = format!("v{version}-beta.1");
    let staging = TemporaryDirectory::create()?;
    let host = ReleaseHost::from_env();
    crate::print_state_message("downloading beta release asset");
    let downloaded_path = host.download_asset(&beta_tag, &archive_file_name, staging.path())?;
    let downloaded_bytes = fs::read(&downloaded_path).map_err(|error| {
        Failure::cannot(
            "read",
            format!(
                "downloaded beta release asset {}",
                quote(downloaded_path.display())
            ),
        )
        .cause(error)
        .hint("publish the beta release asset before publishing the stable release")
    })?;
    let actual_sha256 = manifest::sha256_sri_bytes(&downloaded_bytes);
    if actual_sha256 != manifest.sha256 {
        return Err(Failure::cannot(
            "verify",
            format!("beta release asset {}", quote(&archive_file_name)),
        )
        .cause(Detail::new(format!(
            "downloaded hash {} does not match manifest hash {}",
            quote(&actual_sha256),
            quote(&manifest.sha256)
        )))
        .hint("the published beta asset does not match the pinned release manifest"));
    }

    publish_archive(
        &tag,
        tag_text,
        &archive_file_name,
        &downloaded_path,
        &manifest.sha256,
    )
}

fn publish_archive(
    tag: &ReleaseTag,
    tag_text: &str,
    asset_name: &str,
    archive_path: &Path,
    expected_sha256: &str,
) -> Result<(), Failure> {
    let prerelease = matches!(tag, ReleaseTag::Beta { .. });
    let host = ReleaseHost::from_env();
    match host.release_state(tag_text)? {
        None => {
            crate::print_state_message("creating draft release");
            host.create_draft(tag_text, prerelease)?;
            crate::print_state_message("uploading release asset");
            host.upload_asset(tag_text, asset_name, archive_path)?;
            verify_published_asset(&host, tag_text, asset_name, expected_sha256)?;
            crate::print_state_message("publishing release");
            host.publish_release(tag_text, prerelease)?;
        }
        Some(state) => {
            validate_release_channel(tag, tag_text, prerelease, &state)?;
            let asset_present = state.asset_names.iter().any(|name| name == asset_name);
            if asset_present {
                verify_published_asset(&host, tag_text, asset_name, expected_sha256)?;
                if state.is_draft {
                    crate::print_state_message("publishing release");
                    host.publish_release(tag_text, prerelease)?;
                }
            } else if state.is_draft {
                crate::print_state_message("uploading release asset");
                host.upload_asset(tag_text, asset_name, archive_path)?;
                verify_published_asset(&host, tag_text, asset_name, expected_sha256)?;
                crate::print_state_message("publishing release");
                host.publish_release(tag_text, prerelease)?;
            } else {
                return Err(
                    Failure::cannot("publish", format!("release {}", quote(tag_text)))
                        .cause(Detail::new(format!(
                            "published release does not contain asset {}",
                            quote(asset_name)
                        )))
                        .hint(
                            "inspect the published release; publication never modifies a published release",
                        ),
                );
            }
        }
    }
    Ok(())
}

fn validate_release_channel(
    tag: &ReleaseTag,
    tag_text: &str,
    prerelease: bool,
    state: &ReleaseState,
) -> Result<(), Failure> {
    if state.is_prerelease != prerelease {
        return Err(Failure::invalid(format!(
            "existing release {}",
            quote(tag_text)
        ))
        .cause(Detail::new(format!(
            "prerelease flag is {} but {} tag requires {}",
            state.is_prerelease,
            tag.channel(),
            prerelease
        )))
        .hint("inspect the existing release; publication never changes an existing release channel"));
    }
    Ok(())
}

fn verify_published_asset(
    host: &ReleaseHost,
    tag_text: &str,
    asset_name: &str,
    expected_sha256: &str,
) -> Result<(), Failure> {
    let temporary = TemporaryDirectory::create()?;
    let downloaded =
        host.download_asset_for_verification(tag_text, asset_name, temporary.path())?;
    let actual_sha256 = manifest::sha256_sri_file(&downloaded)?;
    if actual_sha256 != expected_sha256 {
        return Err(Failure::cannot(
            "verify",
            format!(
                "release asset {} for tag {}",
                quote(asset_name),
                quote(tag_text)
            ),
        )
        .cause(Detail::new(format!(
            "downloaded hash {} does not match manifest hash {}",
            quote(&actual_sha256),
            quote(expected_sha256)
        )))
        .hint(
            "existing release assets are never overwritten; bump the Cargo package version and publish a new release",
        ));
    }
    Ok(())
}
