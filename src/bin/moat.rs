//! `moat` forwards a command to the project's moat server and streams its session.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use clap::{CommandFactory, Parser};
use nix_moat::protocol::{
    self, CommandFrame, EnvOverride, ErrorFrame, ExitStatusFrame, ForwardErrorKind, FrameWriter,
    ProtocolError,
};
use nix_moat::{Detail, Failure, SOCKET_PATH, quote};

#[derive(Debug, Parser)]
#[command(
    name = "moat",
    version,
    about = "Forward commands to the project's moat server"
)]
struct Cli {
    /// Set or copy environment variables for the forwarded command
    #[arg(
        short = 'e',
        long = "env",
        value_name = "ENV",
        action = clap::ArgAction::Append
    )]
    env: Vec<OsString>,

    /// Working directory for the forwarded command (defaults to the current directory)
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,

    /// Command and arguments to forward verbatim
    #[arg(
        value_name = "COMMAND",
        required = true,
        num_args = 1..,
        trailing_var_arg = true
    )]
    command: Vec<OsString>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EnvSpec {
    Assignment { key: Vec<u8>, value: Vec<u8> },
    Copy { key: Vec<u8> },
    Prefix { prefix: Vec<u8> },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let env_specs = parse_env_specs(&cli.env);
    let env_specs = match env_specs {
        Ok(specs) => specs,
        Err(message) => {
            let mut command = Cli::command();
            command
                .error(clap::error::ErrorKind::ValueValidation, message)
                .exit();
        }
    };
    let env = resolve_env(&env_specs);
    match forward(&cli.command, cli.cwd.as_deref(), env) {
        Ok(status) => finish_with_status(status),
        Err(failure) => {
            let _ = io::stderr()
                .lock()
                .write_all(failure.render_cli_line(env!("CARGO_BIN_NAME")).as_bytes());
            ExitCode::from(failure.exit_code())
        }
    }
}

fn parse_env_specs(values: &[OsString]) -> Result<Vec<EnvSpec>, String> {
    values.iter().map(parse_env_spec).collect()
}

fn parse_env_spec(value: &OsString) -> Result<EnvSpec, String> {
    let bytes = value.as_bytes();
    let invalid = |reason: &str| {
        format!(
            "invalid value '{}' for '--env <ENV>': {reason}",
            String::from_utf8_lossy(bytes)
        )
    };
    if bytes.is_empty() {
        return Err(invalid("environment key is empty"));
    }
    if let Some(equal) = bytes.iter().position(|byte| *byte == b'=') {
        let key = &bytes[..equal];
        if key.is_empty() {
            return Err(invalid("environment key is empty"));
        }
        let env_value = &bytes[equal + 1..];
        if key.contains(&0) || env_value.contains(&0) {
            return Err(invalid("environment entry contains NUL byte"));
        }
        return Ok(EnvSpec::Assignment {
            key: key.to_vec(),
            value: env_value.to_vec(),
        });
    }
    if bytes.contains(&0) {
        return Err(invalid("environment entry contains NUL byte"));
    }
    if bytes == b"*" {
        return Ok(EnvSpec::Prefix { prefix: Vec::new() });
    }
    if let Some(prefix) = bytes.strip_suffix(b"*") {
        return Ok(EnvSpec::Prefix {
            prefix: prefix.to_vec(),
        });
    }
    Ok(EnvSpec::Copy {
        key: bytes.to_vec(),
    })
}

fn resolve_env(specs: &[EnvSpec]) -> Vec<EnvOverride> {
    let mut overrides: Vec<EnvOverride> = Vec::new();
    for spec in specs {
        match spec {
            EnvSpec::Assignment { key, value } => {
                set_env_override(&mut overrides, key.clone(), value.clone());
            }
            EnvSpec::Copy { key } => {
                if let Some(value) = env::var_os(OsStr::from_bytes(key)) {
                    set_env_override(&mut overrides, key.clone(), value.as_bytes().to_vec());
                }
            }
            EnvSpec::Prefix { prefix } => {
                let mut matches: Vec<(Vec<u8>, Vec<u8>)> = env::vars_os()
                    .filter_map(|(name, value)| {
                        let name = name.as_bytes();
                        if prefix.is_empty() || name.starts_with(prefix) {
                            Some((name.to_vec(), value.as_bytes().to_vec()))
                        } else {
                            None
                        }
                    })
                    .collect();
                matches.sort_by(|left, right| left.0.cmp(&right.0));
                for (key, value) in matches {
                    set_env_override(&mut overrides, key, value);
                }
            }
        }
    }
    overrides
}

fn set_env_override(overrides: &mut Vec<EnvOverride>, key: Vec<u8>, value: Vec<u8>) {
    if let Some(existing) = overrides.iter_mut().find(|entry| entry.key == key) {
        existing.value = value;
    } else {
        overrides.push(EnvOverride { key, value });
    }
}

fn forward(
    command: &[OsString],
    requested_cwd: Option<&Path>,
    env: Vec<EnvOverride>,
) -> Result<ExitStatusFrame, Failure> {
    let host_cwd = env::current_dir()
        .map_err(|error| Failure::cannot("read", "current working directory").cause(error))?;
    let command_cwd = resolve_command_cwd(&host_cwd, requested_cwd);
    let root = project_root()?;
    env::set_current_dir(&root).map_err(|error| {
        Failure::cannot("change working directory to", quote(root.display())).cause(error)
    })?;

    let command_frame = CommandFrame {
        argv: command
            .iter()
            .map(|argument| argument.as_bytes().to_vec())
            .collect(),
        cwd: command_cwd.as_os_str().as_bytes().to_vec(),
        env,
    };
    let command_payload = command_frame
        .encode()
        .map_err(|error| Failure::cannot("encode", "command frame").cause(error))?;

    let mut stream = UnixStream::connect(SOCKET_PATH).map_err(|error| {
        Failure::cannot("connect to socket", quote(SOCKET_PATH))
            .cause(error)
            .hint("start the moat devshell to launch the server")
    })?;
    let write_stream = stream
        .try_clone()
        .map_err(|error| Failure::cannot("prepare", "server connection").cause(error))?;
    let writer = Arc::new(FrameWriter::new(write_stream));

    writer
        .send(
            protocol::KIND_CLIENT_HELLO,
            &protocol::encode_client_hello(protocol::PROTOCOL_VERSION),
        )
        .map_err(|error| incompatible_server(format!("cannot send client hello: {error}")))?;
    perform_handshake(&mut stream, protocol::PROTOCOL_VERSION)?;

    writer
        .send(protocol::KIND_COMMAND, &command_payload)
        .map_err(|error| Failure::cannot("send", "command frame").cause(error))?;

    let stop = Arc::new(AtomicBool::new(false));
    spawn_stdin_forwarder(Arc::clone(&writer), Arc::clone(&stop))?;
    read_session(&stream, &writer, &stop, &command_frame.argv, &command_cwd)
}

fn resolve_command_cwd(host_cwd: &Path, requested: Option<&Path>) -> PathBuf {
    let Some(requested) = requested else {
        return host_cwd.to_path_buf();
    };
    if requested.is_absolute() {
        return requested.to_path_buf();
    }
    let mut resolved = PathBuf::new();
    for component in host_cwd.components().chain(requested.components()) {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => resolved.push(part),
        }
    }
    resolved
}

fn perform_handshake(stream: &mut UnixStream, client_version: u32) -> Result<(), Failure> {
    let frame = match protocol::read_frame(stream) {
        Ok(Some(frame)) => frame,
        Ok(None) => {
            return Err(incompatible_server(
                "server closed without a valid protocol hello".to_owned(),
            ));
        }
        Err(ProtocolError::Io(error)) => {
            return Err(incompatible_server(format!(
                "cannot read server hello: {error}"
            )));
        }
        Err(error) => {
            return Err(incompatible_server(format!(
                "invalid server hello: {error}"
            )));
        }
    };
    match frame.kind {
        protocol::KIND_SERVER_HELLO => {
            let server_version = protocol::decode_server_hello(&frame.payload)
                .map_err(|error| incompatible_server(format!("invalid server hello: {error}")))?;
            if server_version != client_version {
                return Err(incompatible_server(format!(
                    "server protocol version {server_version} does not match client version {client_version}"
                )));
            }
            Ok(())
        }
        protocol::KIND_ERROR => {
            let error = ErrorFrame::decode(&frame.payload).map_err(|error| {
                incompatible_server(format!("invalid server handshake error: {error}"))
            })?;
            Err(incompatible_server(format!(
                "server rejected handshake: {}",
                error.message
            )))
        }
        kind => Err(incompatible_server(format!(
            "unexpected frame kind 0x{kind:02x} during handshake"
        ))),
    }
}

fn incompatible_server(cause: String) -> Failure {
    Failure::cannot(
        "start",
        format!("session with incompatible server {}", quote(SOCKET_PATH)),
    )
    .cause(Detail::new(cause))
    .hint("perform manual teardown to update the moat server")
}

fn spawn_stdin_forwarder(
    writer: Arc<FrameWriter<UnixStream>>,
    stop: Arc<AtomicBool>,
) -> Result<(), Failure> {
    thread::Builder::new()
        .name("moat-stdin".to_owned())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buffer = vec![0_u8; protocol::MAX_FRAME_PAYLOAD_BYTES];
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                match stdin.read(&mut buffer) {
                    Ok(0) => {
                        if !stop.load(Ordering::Acquire) {
                            let _ = writer.send(protocol::KIND_STDIN_EOF, &[]);
                        }
                        return;
                    }
                    Ok(bytes_read) => {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        if writer
                            .send(protocol::KIND_STDIN_DATA, &buffer[..bytes_read])
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        })
        .map(|_| ())
        .map_err(|error| Failure::cannot("start", "stdin forwarding").cause(error))
}

fn read_session(
    stream: &UnixStream,
    writer: &Arc<FrameWriter<UnixStream>>,
    stop: &AtomicBool,
    argv: &[Vec<u8>],
    requested_cwd: &Path,
) -> Result<ExitStatusFrame, Failure> {
    let mut reader = stream;
    loop {
        let frame = match protocol::read_frame(&mut reader) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                stop.store(true, Ordering::Release);
                return Err(Failure::cannot("receive", "exit status from server")
                    .cause(Detail::new("connection closed before exit status")));
            }
            Err(ProtocolError::Io(error)) => {
                stop.store(true, Ordering::Release);
                return Err(Failure::cannot("receive", "response from server").cause(error));
            }
            Err(error) => {
                stop.store(true, Ordering::Release);
                return Err(Failure::cannot("interpret", "server response").cause(error));
            }
        };

        match frame.kind {
            protocol::KIND_STDOUT_DATA => {
                write_stream(&mut io::stdout().lock(), &frame.payload, "stdout")?;
            }
            protocol::KIND_STDERR_DATA => {
                write_stream(&mut io::stderr().lock(), &frame.payload, "stderr")?;
            }
            protocol::KIND_EXIT_STATUS => {
                stop.store(true, Ordering::Release);
                return ExitStatusFrame::decode(&frame.payload).map_err(|error| {
                    Failure::cannot("interpret", "exit status from server").cause(error)
                });
            }
            protocol::KIND_ERROR => {
                stop.store(true, Ordering::Release);
                let error = ErrorFrame::decode(&frame.payload).map_err(|error| {
                    Failure::cannot("interpret", "error response from server").cause(error)
                })?;
                return Err(failure_from_server(error, argv, requested_cwd));
            }
            protocol::KIND_PROBE => {
                if !frame.payload.is_empty() {
                    stop.store(true, Ordering::Release);
                    return Err(Failure::cannot("interpret", "probe from server")
                        .cause(Detail::new("probe frame payload is not empty")));
                }
                let _ = writer.send(protocol::KIND_PONG, &[]);
            }
            kind => {
                stop.store(true, Ordering::Release);
                return Err(Failure::cannot("interpret", "frame from server")
                    .cause(Detail::new(format!("unexpected frame kind 0x{kind:02x}"))));
            }
        }
    }
}

fn write_stream<W: Write>(stream: &mut W, payload: &[u8], name: &str) -> Result<(), Failure> {
    stream
        .write_all(payload)
        .and_then(|()| stream.flush())
        .map_err(|error| Failure::cannot("write", name).cause(error))
}

fn failure_from_server(error: ErrorFrame, argv: &[Vec<u8>], requested_cwd: &Path) -> Failure {
    let program = argv.first().map_or_else(String::new, |argument| {
        String::from_utf8_lossy(argument).into_owned()
    });
    match error.kind {
        ForwardErrorKind::Runtime => {
            Failure::cannot("run", quote(program)).cause(Detail::new(error.message))
        }
        ForwardErrorKind::Chdir => Failure::cannot(
            "change working directory to",
            quote(requested_cwd.display()),
        )
        .cause(Detail::new(error.message)),
        ForwardErrorKind::SpawnNotFound => Failure::cannot("run", quote(program))
            .cause(Detail::new(error.message))
            .with_exit_code(127),
        ForwardErrorKind::SpawnOther => Failure::cannot("run", quote(program))
            .cause(Detail::new(error.message))
            .with_exit_code(126),
    }
}

fn finish_with_status(status: ExitStatusFrame) -> ExitCode {
    match status {
        ExitStatusFrame::Code(code) => match u8::try_from(code) {
            Ok(code) => ExitCode::from(code),
            Err(_) => ExitCode::from(1),
        },
        ExitStatusFrame::Signal(signal) => {
            mirror_signal(signal);
            ExitCode::from(1)
        }
    }
}

fn mirror_signal(signal: u32) {
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    let Ok(signal) = i32::try_from(signal) else {
        return;
    };
    if signal <= 0 {
        return;
    }
    // SAFETY: `signal` is a positive signal number received from the child
    // exit status and is restored to its default disposition before raising.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
    }
    // SAFETY: `signal` is the same valid positive signal number raised in the
    // current process to mirror child signal termination.
    unsafe {
        libc::raise(signal);
    }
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
