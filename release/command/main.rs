//! Local release command for nix-moat.
//!
//! The release command creates immutable local release commits and tags without
//! pushing or contacting the release host for operations that do not need it.
//! Release tags are `v<version>` for stable releases and
//! `v<version>-beta.1` for beta releases; see `release/README.md`.

use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use nix_moat::Failure;

mod beta;
mod environment;
mod host;
mod manifest;
mod project;
mod promote;
mod tag;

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
    }
}

pub(crate) fn print_state_message(phrase: &str) {
    let _ = writeln!(io::stderr().lock(), "moat-release: {phrase}");
}
