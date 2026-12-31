//! Git checkout inspection, Cargo version reading, and host platform checks.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use nix_moat::{Detail, Failure, quote, spawn_failure};

use crate::manifest;

pub(crate) const SUPPORTED_PLATFORM: &str = "x86_64-linux";

/// Discovers the Git worktree root containing `cwd`.
pub(crate) fn discover_root(cwd: &Path) -> Result<PathBuf, Failure> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| spawn_failure("git", error))?;
    if !output.status.success() {
        return Err(Failure::cannot("resolve", "Git worktree root")
            .command_failure("git", &output)
            .hint("run 'moat-release' inside a nix-moat Git checkout"));
    }
    let stdout = String::from_utf8(output.stdout).map_err(|_| {
        Failure::invalid("Git worktree root")
            .cause(Detail::new("'git rev-parse' returned non-UTF-8 output"))
    })?;
    let root = stdout.trim();
    if root.is_empty() || root.contains(['\n', '\r']) {
        return Err(Failure::invalid("Git worktree root").cause(Detail::new(
            "'git rev-parse' returned an empty or multiline path",
        )));
    }
    Ok(PathBuf::from(root))
}

/// Runs `git` in `root` without interactive input.
pub(crate) fn git(root: &Path, args: &[&str]) -> Result<Output, Failure> {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| spawn_failure("git", error))
}

/// Ensures the worktree has no modified or untracked changes.
pub(crate) fn ensure_clean_worktree(
    root: &Path,
    operation: &str,
    tag: &str,
) -> Result<(), Failure> {
    let output = git(root, &["status", "--porcelain", "--untracked-files=all"])?;
    if !output.status.success() {
        return Err(
            Failure::cannot("inspect", "Git worktree status").command_failure("git", &output)
        );
    }
    if !output.stdout.is_empty() {
        return Err(Failure::cannot(operation, quote(tag))
            .cause(Detail::new("worktree has modified or untracked changes"))
            .hint("commit or stash all changes and run the command again"));
    }
    Ok(())
}

/// Reads the `[package]` version from the checkout's `Cargo.toml`.
pub(crate) fn cargo_package_version(root: &Path) -> Result<String, Failure> {
    let path = root.join("Cargo.toml");
    let text = fs::read_to_string(&path)
        .map_err(|error| Failure::cannot("read", quote("Cargo.toml")).cause(error))?;
    parse_cargo_package_version(&text).ok_or_else(|| {
        Failure::invalid(format!("Cargo manifest {}", quote("Cargo.toml")))
            .cause(Detail::new("missing [package] version"))
    })
}

fn parse_cargo_package_version(text: &str) -> Option<String> {
    let mut in_package = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        if key.trim() != "version" {
            continue;
        }
        let value = value.trim();
        let value = value.strip_prefix('"')?;
        let version = value.split('"').next()?;
        if !version.is_empty() {
            return Some(version.to_owned());
        }
    }
    None
}

/// Returns the normalized `<system>-<machine>` host platform.
pub(crate) fn host_platform() -> Result<String, Failure> {
    let system = uname("-s")?;
    let machine = uname("-m")?;
    Ok(format!(
        "{}-{}",
        machine.to_ascii_lowercase(),
        system.to_ascii_lowercase()
    ))
}

fn uname(flag: &str) -> Result<String, Failure> {
    let output = Command::new("uname")
        .arg(flag)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| spawn_failure("uname", error))?;
    if !output.status.success() {
        return Err(Failure::cannot("inspect", "host platform").command_failure("uname", &output));
    }
    let stdout = String::from_utf8(output.stdout).map_err(|_| {
        Failure::invalid("host platform").cause(Detail::new("'uname' returned non-UTF-8 output"))
    })?;
    let value = stdout.trim();
    if value.is_empty() || value.contains(['\n', '\r']) {
        return Err(Failure::invalid("host platform")
            .cause(Detail::new("'uname' returned an empty or multiline value")));
    }
    Ok(value.to_owned())
}

/// Ensures no immutable release tag already uses the requested tag or version.
pub(crate) fn ensure_tag_unused(root: &Path, tag: &str, version: &str) -> Result<(), Failure> {
    let existing = list_tags(root)?;
    let stable_tag = format!("v{version}");
    let beta_prefix = format!("v{version}-beta");
    let conflicting = existing.iter().find(|existing| {
        *existing == tag || *existing == &stable_tag || existing.starts_with(&beta_prefix)
    });
    if let Some(existing) = conflicting {
        let detail = if existing == tag {
            format!("tag {} already exists", quote(existing))
        } else {
            format!(
                "release tag {} already exists for version {}",
                quote(existing),
                quote(version)
            )
        };
        return Err(Failure::cannot("create beta release", quote(tag))
            .cause(Detail::new(detail))
            .hint("bump the Cargo package version to create a new beta release"));
    }
    Ok(())
}

/// Ensures the requested stable tag has not already been created.
pub(crate) fn ensure_stable_tag_unused(root: &Path, tag: &str) -> Result<(), Failure> {
    let existing = list_tags(root)?;
    if existing.iter().any(|existing| existing == tag) {
        return Err(Failure::cannot("promote stable release", quote(tag))
            .cause(Detail::new(format!("tag {} already exists", quote(tag))))
            .hint("release tags are immutable; bump the Cargo package version to create a new stable release"));
    }
    Ok(())
}

fn list_tags(root: &Path) -> Result<Vec<String>, Failure> {
    let output = git(root, &["tag", "--list"])?;
    if !output.status.success() {
        return Err(Failure::cannot("list", "Git tags").command_failure("git", &output));
    }
    let stdout = String::from_utf8(output.stdout).map_err(|_| {
        Failure::invalid("Git tags")
            .cause(Detail::new("'git tag --list' returned non-UTF-8 output"))
    })?;
    Ok(stdout.lines().map(|line| line.trim().to_owned()).collect())
}

/// Resolves the current commit id of `HEAD`.
pub(crate) fn rev_parse_head(root: &Path) -> Result<String, Failure> {
    let output = git(root, &["rev-parse", "HEAD"])?;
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

/// Stages and commits only the release manifest with `message`.
pub(crate) fn commit_manifest(root: &Path, message: &str) -> Result<(), Failure> {
    let add = git(root, &["add", "--", manifest::MANIFEST_RELATIVE_PATH])?;
    if !add.status.success() {
        return Err(Failure::cannot("stage", "release manifest").command_failure("git", &add));
    }
    let commit = git(
        root,
        &[
            "commit",
            "--quiet",
            "-m",
            message,
            "--",
            manifest::MANIFEST_RELATIVE_PATH,
        ],
    )?;
    if !commit.status.success() {
        return Err(Failure::cannot("commit", "release manifest").command_failure("git", &commit));
    }
    Ok(())
}

/// Creates local tag `tag` at `commit`.
pub(crate) fn create_tag(
    root: &Path,
    operation: &str,
    tag: &str,
    commit: &str,
) -> Result<(), Failure> {
    let output = git(root, &["tag", tag, commit])?;
    if !output.status.success() {
        return Err(Failure::cannot(operation, quote(tag)).command_failure("git", &output));
    }
    Ok(())
}

/// Resets the current branch back to `original_head` after a failed release commit.
pub(crate) fn rollback_commit(root: &Path, original_head: &str) {
    let _ = git(root, &["reset", "--hard", "--quiet", original_head]);
}
