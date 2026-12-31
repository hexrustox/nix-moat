//! Release command for nix-moat.
//!
//! The release command creates immutable local release commits and tags without
//! pushing or contacting the release host for operations that do not need it.
//! It also validates a built archive, publishes a built beta archive, or
//! publishes verified beta asset bytes to a stable release through a draft
//! release without overwriting existing assets. Release tags are `v<version>`
//! for stable releases and `v<version>-beta.1` for beta releases; see
//! `release/README.md`.

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use nix_moat::Failure;

mod beta;
mod environment;
mod host;
mod manifest;
mod project;
mod promote;
mod publish;
mod tag;
mod validate;

#[derive(Debug, Parser)]
#[command(
    name = "moat-release",
    version,
    about = "Create and validate local nix-moat releases"
)]
struct Cli {
    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Build a beta release, commit its manifest, and create the beta tag without pushing
    Beta(BetaArgs),
    /// Verify a beta release asset, promote the manifest URL, and create the stable tag without pushing
    Promote(PromoteArgs),
    /// Publish a verified release archive through a draft release without overwriting existing assets
    Publish(PublishArgs),
    /// Verify the tested beta asset and publish those identical bytes to a stable release
    PublishStable(PublishStableArgs),
    /// Validate a release tag, its manifest, and an archive rebuilt from its tagged source
    ValidateTag(ValidateTagArgs),
}

#[derive(Debug, Args)]
struct BetaArgs {
    /// Beta release tag in v<version>-beta.1 form
    tag: String,
}

#[derive(Debug, Args)]
struct PromoteArgs {
    /// Stable release tag in v<version> form
    tag: String,
}

#[derive(Debug, Args)]
struct PublishArgs {
    /// Release tag in v<version>-beta.1 or v<version> form
    tag: String,
    /// Verified release archive built through the pinned release environment
    archive: PathBuf,
}

#[derive(Debug, Args)]
struct PublishStableArgs {
    /// Stable release tag in v<version> form
    tag: String,
}

#[derive(Debug, Args)]
struct ValidateTagArgs {
    /// Release tag in v<version>-beta.1 or v<version> form
    tag: String,
    /// Commit or revision to validate instead of the local tag ref
    #[arg(long)]
    commit: Option<String>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            let rendered = failure.render_cli_line("moat-release");
            let _ = io::stderr().lock().write_all(&rendered);
            ExitCode::from(failure.exit_code())
        }
    }
}

fn run(cli: &Cli) -> Result<(), Failure> {
    let cwd = env::current_dir()
        .map_err(|error| Failure::cannot("resolve", "current directory").cause(error))?;
    match &cli.command {
        CliCommand::Beta(args) => beta::run(&args.tag, &cwd),
        CliCommand::Promote(args) => promote::run(&args.tag, &cwd),
        CliCommand::Publish(args) => publish::run(&args.tag, &args.archive, &cwd),
        CliCommand::PublishStable(args) => publish::run_stable(&args.tag, &cwd),
        CliCommand::ValidateTag(args) => validate::run(&args.tag, args.commit.as_deref(), &cwd),
    }
}

pub(crate) fn print_state_message(phrase: &str) {
    let _ = writeln!(io::stderr().lock(), "moat-release: {phrase}");
}
