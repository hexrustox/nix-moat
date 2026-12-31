//! Local stable promotion from a verified beta release asset.

use std::env;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use nix_moat::{Detail, Failure, quote};

use crate::host::ReleaseHost;
use crate::manifest::{self, MANIFEST_RELATIVE_PATH, ReleaseManifest};
use crate::project;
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
                    "set the Cargo.toml package version to {} or choose a matching stable tag",
                    quote(&version)
                )),
        );
    }

    project::ensure_stable_tag_unused(&root, tag_text)?;

    let manifest_text = manifest::read_manifest_text(&root)?;
    let manifest = manifest::parse_json(&manifest_text)?;
    let archive_file_name = manifest::archive_file_name(&version, project::SUPPORTED_PLATFORM);
    let beta_tag = validate_beta_manifest(&manifest, &version, &archive_file_name)?;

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
    let original_head = project::rev_parse_head(&root)?;
    let original_manifest = manifest::read_optional_manifest(&root)?;

    crate::print_state_message("creating stable release");
    if let Err(failure) = manifest::write_manifest(&root, &updated_manifest_text) {
        let _ = manifest::restore_manifest(&root, original_manifest.as_deref());
        return Err(failure);
    }
    let commit_message = format!("chore(release): promote stable manifest for {tag_text}");
    if let Err(failure) = project::commit_manifest(&root, &commit_message) {
        let _ = project::git(
            &root,
            &["reset", "--quiet", "HEAD", "--", MANIFEST_RELATIVE_PATH],
        );
        let _ = manifest::restore_manifest(&root, original_manifest.as_deref());
        return Err(failure);
    }
    let new_head = match project::rev_parse_head(&root) {
        Ok(head) => head,
        Err(failure) => {
            project::rollback_commit(&root, &original_head);
            return Err(failure);
        }
    };
    if let Err(failure) = project::create_tag(&root, "create stable tag", tag_text, &new_head) {
        project::rollback_commit(&root, &original_head);
        return Err(failure);
    }
    Ok(())
}

fn validate_beta_manifest(
    manifest: &ReleaseManifest,
    version: &str,
    archive_file_name: &str,
) -> Result<String, Failure> {
    let invalid = |detail: String| {
        Failure::invalid(format!(
            "release manifest {}",
            quote(MANIFEST_RELATIVE_PATH)
        ))
        .cause(Detail::new(detail))
        .hint("create and commit the beta release manifest before promoting the stable release")
    };
    if manifest.schema_version != 1 {
        return Err(invalid(format!(
            "unsupported schema version {}",
            manifest.schema_version
        )));
    }
    if manifest.version != version {
        return Err(invalid(format!(
            "manifest version {} does not match stable tag version {}",
            quote(&manifest.version),
            quote(version)
        )));
    }
    if manifest.target != project::SUPPORTED_PLATFORM {
        return Err(invalid(format!(
            "manifest target {} does not match supported target {}",
            quote(&manifest.target),
            quote(project::SUPPORTED_PLATFORM)
        )));
    }
    let Some((url_tag, url_archive)) = manifest::split_download_url(&manifest.url) else {
        return Err(invalid(format!(
            "URL {} is not a GitHub release download URL for a release tag and archive",
            quote(&manifest.url)
        )));
    };
    if url_archive != archive_file_name {
        return Err(invalid(format!(
            "URL archive filename {} does not match expected archive filename {}",
            quote(url_archive),
            quote(archive_file_name)
        )));
    }
    let expected_beta_tag = format!("v{version}-beta.1");
    match ReleaseTag::parse(url_tag) {
        Ok(ReleaseTag::Beta {
            version: beta_version,
        }) if beta_version == version && url_tag == expected_beta_tag => {}
        Ok(ReleaseTag::Stable { .. }) => {
            return Err(invalid(format!(
                "URL tag {} is already a stable release tag",
                quote(url_tag)
            )));
        }
        Ok(ReleaseTag::Beta { .. }) => {
            return Err(invalid(format!(
                "URL beta tag {} does not match stable release version {}",
                quote(url_tag),
                quote(version)
            )));
        }
        Err(_) => {
            return Err(invalid(format!(
                "URL tag {} is not a valid release tag",
                quote(url_tag)
            )));
        }
    }
    Ok(expected_beta_tag)
}

struct TemporaryDirectory {
    path: PathBuf,
}

impl TemporaryDirectory {
    fn create() -> Result<Self, Failure> {
        let base = env::temp_dir();
        let process_id = std::process::id();
        for attempt in 0..1_000_u32 {
            let path = base.join(format!("moat-release-{process_id}-{attempt}"));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(Failure::cannot(
                        "create",
                        format!("temporary directory in {}", quote(base.display())),
                    )
                    .cause(error));
                }
            }
        }
        Err(
            Failure::cannot("create", "temporary directory").cause(Detail::new(
                "too many existing temporary directories for this process",
            )),
        )
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
