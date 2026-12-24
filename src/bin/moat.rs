//! `moat` forwards a command and its arguments to the project's moat server.

use std::env;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

use nix_moat::{Detail, Failure, SOCKET_PATH, protocol, quote};

fn main() -> ExitCode {
    match run() {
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

fn run() -> Result<(), Failure> {
    let command: Vec<OsString> = env::args_os().skip(1).collect();
    if command.is_empty() {
        return Err(Failure::invalid("invocation")
            .hint("usage: moat COMMAND [ARGS...]")
            .usage());
    }

    forward(&command)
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
        .map_err(|error| Failure::cannot("wait for server to", "close").cause(error))?;
    Ok(())
}

fn project_root() -> Result<PathBuf, Failure> {
    let root = env::var_os("NIX_MOAT_PROJECT_ROOT").ok_or_else(|| {
        Failure::invalid("environment variable NIX_MOAT_PROJECT_ROOT")
            .cause(Detail::new("value is not set"))
            .hint("enter the host devshell")
    })?;
    if root.is_empty() {
        return Err(
            Failure::invalid("environment variable NIX_MOAT_PROJECT_ROOT")
                .cause(Detail::new("value is empty"))
                .hint("enter the host devshell"),
        );
    }
    Ok(PathBuf::from(root))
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
