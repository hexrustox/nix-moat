//! Local stable promotion from a verified beta release asset.

use std::fs;
use std::path::Path;

use nix_moat::{Detail, Failure, quote};

use crate::host::ReleaseHost;
use crate::manifest;
use crate::project::{self, TemporaryDirectory};
use crate::tag::ReleaseTag;

/// Promotes a verified beta manifest to a local stable release commit and tag.
pub(crate) fn run(tag_text: &str, cwd: &Path) -> Result<(), Failure> {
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
                        "beta release tag cannot create a stable release",
                    ))
                    .hint("use a stable release tag such as 'v0.1.0'"),
            );
        }
    };

    project::ensure_clean_worktree(&root, "promote stable release", tag_text)?;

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

    project::ensure_stable_tag_unused(&root, tag_text)?;

    let manifest_text = manifest::read_manifest_text(&root)?;
    let manifest = manifest::parse_json(&manifest_text)?;
    let archive_file_name = manifest::archive_file_name(&version, project::SUPPORTED_PLATFORM);
    let beta_tag =
        manifest::validate_beta_manifest(&manifest, &version, project::SUPPORTED_PLATFORM)?;

    let temporary_directory = TemporaryDirectory::create()?;
    let host = ReleaseHost::from_env();
    crate::print_state_message("downloading beta release asset");
    let downloaded_path =
        host.download_asset(&beta_tag, &archive_file_name, temporary_directory.path())?;
    let downloaded_bytes = fs::read(&downloaded_path).map_err(|error| {
        Failure::cannot(
            "read",
            format!(
                "downloaded beta release asset {}",
                quote(downloaded_path.display())
            ),
        )
        .cause(error)
        .hint("set NIX_MOAT_RELEASE_HOST to a release host that downloads the beta asset")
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

    let stable_url = manifest::download_url(tag_text, &archive_file_name);
    let updated_manifest_text = manifest::replace_url(&manifest_text, &manifest.url, &stable_url)?;
    let commit_message = format!("chore(release): promote stable manifest for {tag_text}");
    project::write_commit_and_tag(
        &root,
        &updated_manifest_text,
        "creating stable release",
        &commit_message,
        "create stable tag",
        tag_text,
    )
}
