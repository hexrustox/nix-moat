//! Local beta release creation.

use std::path::Path;

use nix_moat::{Detail, Failure, quote};

use crate::environment::ReleaseEnvironment;
use crate::manifest::{self, ReleaseManifest};
use crate::project;
use crate::tag::ReleaseTag;

/// Creates a local beta release commit and tag without pushing.
pub(crate) fn run(tag_text: &str, cwd: &Path) -> Result<(), Failure> {
    let root = project::discover_root(cwd)?;
    let tag = ReleaseTag::parse(tag_text).map_err(|detail| {
        Failure::invalid(format!("beta release tag {}", quote(tag_text)))
            .cause(Detail::new(detail))
            .hint("use a beta release tag such as 'v0.1.0-beta.1'")
    })?;
    let version = match &tag {
        ReleaseTag::Beta { version } => version.clone(),
        ReleaseTag::Stable { .. } => {
            return Err(
                Failure::invalid(format!("beta release tag {}", quote(tag_text)))
                    .cause(Detail::new(
                        "stable release tag cannot create a beta release",
                    ))
                    .hint("use a beta release tag such as 'v0.1.0-beta.1'"),
            );
        }
    };

    project::ensure_clean_worktree(&root, "create beta release", tag_text)?;
    let platform = project::host_platform()?;
    if platform != project::SUPPORTED_PLATFORM {
        return Err(Failure::cannot("create beta release", quote(tag_text))
            .cause(Detail::new(format!(
                "unsupported host platform {} (only {} is supported)",
                quote(&platform),
                quote(project::SUPPORTED_PLATFORM)
            )))
            .hint("run the release command on an x86_64-linux host"));
    }

    let cargo_version = project::cargo_package_version(&root)?;
    if cargo_version != version {
        return Err(
            Failure::invalid(format!("beta release tag {}", quote(tag_text)))
                .cause(Detail::new(format!(
                    "Cargo package version {} does not match tag version {}",
                    quote(&cargo_version),
                    quote(&version)
                )))
                .hint(format!(
                    "set the {} package version to {} or choose a matching beta tag",
                    quote("Cargo.toml"),
                    quote(&version)
                )),
        );
    }

    project::ensure_tag_unused(&root, tag_text, &version)?;

    let environment = ReleaseEnvironment::from_env();

    crate::print_state_message("building release archive");
    let archive_path = environment.build_archive(&root, &version, project::SUPPORTED_PLATFORM)?;
    let sha256 = manifest::sha256_sri_file(&archive_path)?;
    let source_fingerprint = environment.source_fingerprint(&root)?;
    let runtime = environment.runtime_requirements(&root, project::SUPPORTED_PLATFORM)?;

    let archive_file_name = manifest::archive_file_name(&version, project::SUPPORTED_PLATFORM);
    let manifest = ReleaseManifest {
        schema_version: 1,
        version,
        target: project::SUPPORTED_PLATFORM.to_owned(),
        url: manifest::download_url(tag_text, &archive_file_name),
        sha256,
        source_fingerprint,
        runtime,
    };
    let manifest_text = manifest::render_json(&manifest)?;
    let commit_message = format!("chore(release): add beta manifest for {tag_text}");
    project::write_commit_and_tag(
        &root,
        &manifest_text,
        "creating beta release",
        &commit_message,
        "create beta tag",
        tag_text,
    )
}
