//! `moat` forwards a command and its arguments to the project's moat server.

use std::env;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

use nix_moat::protocol;

const SOCKET_PATH: &str = ".nix-moat/server.sock";

fn main() -> ExitCode {
    let command: Vec<OsString> = env::args_os().skip(1).collect();
    if command.is_empty() {
        let _ = writeln!(io::stderr(), "usage: moat COMMAND [ARGS...]");
        return ExitCode::from(2);
    }

    match forward(&command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(io::stderr(), "moat: {message}");
            ExitCode::from(1)
        }
    }
}

fn forward(command: &[OsString]) -> Result<(), String> {
    let root = env::var_os("NIX_MOAT_PROJECT_ROOT")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "NIX_MOAT_PROJECT_ROOT is not set".to_owned())?;
    let root = PathBuf::from(root);
    env::set_current_dir(&root).map_err(|error| {
        format!(
            "failed to change working directory to {}: {error}",
            root.display()
        )
    })?;

    let mut stream = UnixStream::connect(SOCKET_PATH)
        .map_err(|error| format!("failed to connect to {SOCKET_PATH}: {error}"))?;
    protocol::write_request(&mut stream, command)
        .map_err(|error| format!("failed to send request: {error}"))?;
    wait_for_server_close(&mut stream)
        .map_err(|error| format!("failed while waiting for server to close: {error}"))?;
    Ok(())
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
