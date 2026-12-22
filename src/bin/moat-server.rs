//! `moat-server` owns `.nix-moat/` in the project root and runs forwarded commands.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use nix_moat::{MOAT_DIR, SOCKET_PATH, protocol};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log(format_args!("{error}"));
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    let moat_dir = Path::new(MOAT_DIR);
    ensure_moat_dir(moat_dir)?;
    ensure_gitignore(&moat_dir.join(".gitignore"))?;

    let socket_path = Path::new(SOCKET_PATH);
    match fs::remove_file(socket_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let listener = UnixListener::bind(socket_path)?;
    fs::set_permissions(socket_path, Permissions::from_mode(0o600))?;

    loop {
        match listener.accept() {
            Ok((mut stream, _address)) => handle_connection(&mut stream),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn ensure_moat_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            fs::set_permissions(path, Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::metadata(path)?.is_dir() {
                fs::set_permissions(path, Permissions::from_mode(0o700))?;
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    ".nix-moat exists but is not a directory",
                ))
            }
        }
        Err(error) => Err(error),
    }
}

fn ensure_gitignore(path: &Path) -> io::Result<()> {
    let existing = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };

    if existing
        .split(|byte| *byte == b'\n')
        .any(|line| line == b"*" || line == b"*\r")
    {
        return Ok(());
    }

    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        file.write_all(b"\n")?;
    }
    file.write_all(b"*\n")?;
    Ok(())
}

fn handle_connection(stream: &mut UnixStream) {
    match protocol::read_request(stream) {
        Ok(Some(argv)) => execute_command(&argv),
        Ok(None) => {}
        Err(error) => log(format_args!("rejected request: {error}")),
    }
}

fn execute_command(argv: &[Vec<u8>]) {
    log_command(argv);
    let Some((program, arguments)) = argv.split_first() else {
        log(format_args!("cannot execute empty command"));
        return;
    };

    let mut command = Command::new(OsStr::from_bytes(program));
    for argument in arguments {
        command.arg(OsStr::from_bytes(argument));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    match command.spawn() {
        Ok(mut child) => match child.wait() {
            Ok(status) => log(format_args!("child exited: {status}")),
            Err(error) => log(format_args!("failed to wait for child: {error}")),
        },
        Err(error) => log(format_args!("failed to spawn command: {error}")),
    }
}

fn log_command(argv: &[Vec<u8>]) {
    let mut line = String::new();
    for (index, argument) in argv.iter().enumerate() {
        if index > 0 {
            line.push(' ');
        }
        line.push_str(&String::from_utf8_lossy(argument));
    }
    log(format_args!("command: {line}"));
}

fn log(arguments: fmt::Arguments<'_>) {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_fmt(arguments);
    let _ = stderr.write_all(b"\n");
}
