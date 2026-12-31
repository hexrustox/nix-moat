//! Local beta release creation.

use std::io::{self, Write};
use std::path::Path;

use nix_moat::{Detail, Failure, quote};

use crate::environment::ReleaseEnvironment;
use crate::manifest::{self, MANIFEST_RELATIVE_PATH, ReleaseManifest};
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

    project::ensure_clean_worktree(&root, tag_text)?;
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
                    "set the Cargo.toml package version to {} or choose a matching beta tag",
                    quote(&version)
                )),
        );
    }

    project::ensure_tag_unused(&root, tag_text, &version)?;

    let original_head = rev_parse_head(&root)?;
    let original_manifest = manifest::read_optional_manifest(&root)?;
    let environment = ReleaseEnvironment::from_env();

    print_state_message("building release archive");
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

    print_state_message("creating beta release");
    if let Err(failure) = manifest::write_manifest(&root, &manifest_text) {
        let _ = manifest::restore_manifest(&root, original_manifest.as_deref());
        return Err(failure);
    }
    if let Err(failure) = commit_manifest(&root, tag_text) {
        let _ = project::git(
            &root,
            &["reset", "--quiet", "HEAD", "--", MANIFEST_RELATIVE_PATH],
        );
        let _ = manifest::restore_manifest(&root, original_manifest.as_deref());
        return Err(failure);
    }
    let new_head = match rev_parse_head(&root) {
        Ok(head) => head,
        Err(failure) => {
            rollback_commit(&root, &original_head);
            return Err(failure);
        }
    };
    if let Err(failure) = create_tag(&root, tag_text, &new_head) {
        rollback_commit(&root, &original_head);
        return Err(failure);
    }
    Ok(())
}

fn rev_parse_head(root: &Path) -> Result<String, Failure> {
    let output = project::git(root, &["rev-parse", "HEAD"])?;
    if !output.status.success() {
        return Err(
            Failure::cannot("resolve", "current Git commit").command_failure("git", &output)
        );
    }
    let stdout = String::from_utf8(output.stdout).map_err(|_| {
        Failure::invalid("current Git commit").cause(Detail::new(
            "'git rev-parse HEAD' returned non-UTF-8 output",
        ))
    })?;
    let head = stdout.trim();
    if head.is_empty() {
        return Err(Failure::invalid("current Git commit").cause(Detail::new(
            "'git rev-parse HEAD' returned an empty commit id",
        )));
    }
    Ok(head.to_owned())
}

fn commit_manifest(root: &Path, tag: &str) -> Result<(), Failure> {
    let add = project::git(root, &["add", "--", MANIFEST_RELATIVE_PATH])?;
    if !add.status.success() {
        return Err(Failure::cannot("stage", "release manifest").command_failure("git", &add));
    }
    let message = format!("chore(release): add beta manifest for {tag}");
    let commit = project::git(
        root,
        &[
            "commit",
            "--quiet",
            "-m",
            &message,
            "--",
            MANIFEST_RELATIVE_PATH,
        ],
    )?;
    if !commit.status.success() {
        return Err(Failure::cannot("commit", "release manifest").command_failure("git", &commit));
    }
    Ok(())
}

fn create_tag(root: &Path, tag: &str, commit: &str) -> Result<(), Failure> {
    let output = project::git(root, &["tag", tag, commit])?;
    if !output.status.success() {
        return Err(Failure::cannot("create beta tag", quote(tag)).command_failure("git", &output));
    }
    Ok(())
}

fn rollback_commit(root: &Path, original_head: &str) {
    let _ = project::git(root, &["reset", "--hard", "--quiet", original_head]);
}

fn print_state_message(phrase: &str) {
    let _ = writeln!(io::stderr().lock(), "moat-release: {phrase}");
}
