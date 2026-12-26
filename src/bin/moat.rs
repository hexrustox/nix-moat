//! `moat` forwards a command and its arguments to the project's moat server.

use std::env;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use nix_moat::{Detail, Failure, SOCKET_PATH, protocol, quote};

#[derive(Debug, Parser)]
#[command(
    name = "moat",
    version,
    about = "Forward commands to the project's moat server"
)]
struct Cli {
    /// Command and arguments to forward verbatim
    #[arg(
        value_name = "COMMAND",
        required = true,
        num_args = 1..,
        trailing_var_arg = true
    )]
    command: Vec<OsString>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match forward(&cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            let _ = writeln!(
                io::stderr().lock(),
                "{}",
                failure.render_cli(env!("CARGO_BIN_NAME"))
            );
            ExitCode::from(failure.exit_code())
        }
    }
}

fn forward(command: &[OsString]) -> Result<(), Failure> {
    let root = project_root()?;
    env::set_current_dir(&root).map_err(|error| {
        Failure::cannot("change working directory to", quote(root.display())).cause(error)
    })?;

    let mut stream = UnixStream::connect(SOCKET_PATH).map_err(|error| {
        Failure::cannot("connect to socket", quote(SOCKET_PATH))
            .cause(error)
            .hint("start the moat devshell to launch the server")
    })?;
    protocol::write_request(&mut stream, command)
        .map_err(|error| Failure::cannot("send", "request").cause(error))?;
    wait_for_server_close(&mut stream)
        .map_err(|error| Failure::cannot("wait for", "server to close").cause(error))?;
    Ok(())
}

fn project_root() -> Result<PathBuf, Failure> {
    let cause = match env::var_os("NIX_MOAT_PROJECT_ROOT") {
        Some(root) if !root.is_empty() => return Ok(PathBuf::from(root)),
        Some(_) => "value is empty",
        None => "value is not set",
    };
    Err(
        Failure::invalid("environment variable NIX_MOAT_PROJECT_ROOT")
            .cause(Detail::new(cause))
            .hint("enter the host devshell"),
    )
}

fn wait_for_server_close(stream: &mut UnixStream) -> io::Result<()> {
    let mut buffer = [0_u8; 64];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}
