//! `moat` forwards a command to the project's moat server and streams its session.

#[path = "moat/local_terminal.rs"]
mod local_terminal;

#[path = "moat/session.rs"]
mod session;

#[path = "moat/session_io.rs"]
mod session_io;

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{CommandFactory, Parser};
use nix_moat::client_config::{CLIENT_CONFIG_ENV, ClientConfig};
use nix_moat::exit::{exit_code_from_code, mirror_signal, raise_default_signal};
use nix_moat::protocol::{
    self, ClientFrame, ClientFrameWriter, CommandFrame, EnvOverride, ExitStatusFrame, FrameKind,
    FrameReadError, ProtocolError, ServerFrame,
};
use nix_moat::{Detail, Failure, SOCKET_PATH, quote};

use local_terminal::{LocalTerminal, LocalTerminalGuard};
use session::{Session, SessionMode};
use session_io::{PipeSessionIo, SessionIo};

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

    /// Force TTY mode even when standard streams are redirected
    #[arg(short = 't', long = "tty", conflicts_with = "no_tty")]
    tty: bool,

    /// Disable TTY mode even when standard streams are terminals
    #[arg(short = 'T', long = "no-tty")]
    no_tty: bool,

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
    let cli_env_specs = parse_env_specs(&cli.env);
    let cli_env_specs = match cli_env_specs {
        Ok(specs) => specs,
        Err(message) => {
            let mut command = Cli::command();
            command
                .error(clap::error::ErrorKind::ValueValidation, message)
                .exit();
        }
    };
    let client_config = match env::var_os(CLIENT_CONFIG_ENV) {
        Some(value) => match ClientConfig::parse(value.as_bytes()) {
            Ok(config) => config,
            Err(failure) => return finish_with_failure(&failure),
        },
        None => ClientConfig::default(),
    };
    let configured_env_specs = match parse_configured_env_specs(&client_config) {
        Ok(specs) => specs,
        Err(failure) => return finish_with_failure(&failure),
    };
    let env_specs: Vec<EnvSpec> = configured_env_specs
        .into_iter()
        .chain(cli_env_specs)
        .collect();
    let tty = if cli.tty {
        true
    } else if cli.no_tty {
        false
    } else {
        LocalTerminal::interactive()
    };
    let mut env = resolve_env(&env_specs);
    if tty {
        add_implicit_term(&mut env);
    }
    match forward(&cli.command, cli.cwd.as_deref(), env, tty) {
        Ok(ClientOutcome::Status(status)) => finish_with_status(status),
        Ok(ClientOutcome::BrokenPipe) => finish_with_broken_pipe(),
        Err(failure) => finish_with_failure(&failure),
    }
}

fn finish_with_failure(failure: &Failure) -> ExitCode {
    let _ = io::stderr()
        .lock()
        .write_all(&failure.render_cli_line(env!("CARGO_BIN_NAME")));
    ExitCode::from(failure.exit_code())
}

enum ClientOutcome {
    Status(ExitStatusFrame),
    BrokenPipe,
}

fn parse_env_specs(values: &[OsString]) -> Result<Vec<EnvSpec>, String> {
    values.iter().map(parse_env_spec).collect()
}

fn parse_env_spec(value: &OsString) -> Result<EnvSpec, String> {
    EnvSpec::parse(value.as_bytes()).map_err(|reason| {
        format!(
            "invalid value {} for '--env <ENV>': {reason}",
            quote(String::from_utf8_lossy(value.as_bytes()))
        )
    })
}

fn parse_configured_env_specs(config: &ClientConfig) -> Result<Vec<EnvSpec>, Failure> {
    config
        .forward_env()
        .iter()
        .map(|value| {
            EnvSpec::parse(value.as_bytes()).map_err(|reason| {
                Failure::invalid(format!("environment variable {CLIENT_CONFIG_ENV}")).cause(
                    Detail::new(format!(
                        "invalid forwardEnv entry {}: {reason}",
                        quote(value)
                    )),
                )
            })
        })
        .collect()
}

impl EnvSpec {
    fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.is_empty() {
            return Err("environment key is empty");
        }
        if let Some(equal) = bytes.iter().position(|byte| *byte == b'=') {
            let key = &bytes[..equal];
            if key.is_empty() {
                return Err("environment key is empty");
            }
            let env_value = &bytes[equal + 1..];
            if key.contains(&0) || env_value.contains(&0) {
                return Err("environment entry contains NUL byte");
            }
            return Ok(Self::Assignment {
                key: key.to_vec(),
                value: env_value.to_vec(),
            });
        }
        if bytes.contains(&0) {
            return Err("environment entry contains NUL byte");
        }
        if bytes == b"*" {
            return Ok(Self::Prefix { prefix: Vec::new() });
        }
        if let Some(prefix) = bytes.strip_suffix(b"*") {
            return Ok(Self::Prefix {
                prefix: prefix.to_vec(),
            });
        }
        Ok(Self::Copy {
            key: bytes.to_vec(),
        })
    }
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

fn add_implicit_term(overrides: &mut Vec<EnvOverride>) {
    if overrides.iter().any(|entry| entry.key == b"TERM") {
        return;
    }
    let Some(value) = env::var_os("TERM") else {
        return;
    };
    overrides.push(EnvOverride {
        key: b"TERM".to_vec(),
        value: value.as_bytes().to_vec(),
    });
}

fn forward(
    command: &[OsString],
    requested_cwd: Option<&Path>,
    env: Vec<EnvOverride>,
    tty: bool,
) -> Result<ClientOutcome, Failure> {
    let host_cwd = env::current_dir()
        .map_err(|error| Failure::cannot("read", "current working directory").cause(error))?;
    let command_cwd = resolve_command_cwd(&host_cwd, requested_cwd);
    let root = project_root()?;
    env::set_current_dir(&root).map_err(|error| {
        Failure::cannot("change working directory to", quote(root.display())).cause(error)
    })?;

    let program = command
        .first()
        .map_or(&[][..], |argument| argument.as_bytes());
    let initial_size = if tty {
        LocalTerminal::window_size().unwrap_or_default()
    } else {
        protocol::WindowSize::default()
    };
    let command_frame = ClientFrame::Command(CommandFrame {
        argv: command
            .iter()
            .map(|argument| argument.as_bytes().to_vec())
            .collect(),
        cwd: command_cwd.as_os_str().as_bytes().to_vec(),
        env,
        tty,
        initial_size,
    });
    command_frame
        .validate()
        .map_err(|error| Failure::cannot("encode", "command frame").cause(error))?;

    let mut stream = UnixStream::connect(SOCKET_PATH).map_err(|error| {
        Failure::cannot("connect to socket", quote(SOCKET_PATH))
            .cause(error)
            .hint("start the host devshell to launch the moat server")
    })?;
    let write_stream = stream
        .try_clone()
        .map_err(|error| Failure::cannot("prepare", "moat server connection").cause(error))?;
    let writer = Arc::new(ClientFrameWriter::new(write_stream));

    writer
        .send(&ClientFrame::Hello {
            version: protocol::PROTOCOL_VERSION,
        })
        .map_err(|error| protocol_failure("send", "moat client hello", error))?;
    perform_handshake(&mut stream, protocol::PROTOCOL_VERSION)?;

    let signal_watchers = session::install_signal_watchers()?;
    if let Err(error) = writer.send(&command_frame) {
        signal_watchers.deactivate();
        return Err(protocol_failure("send", "command frame", error));
    }

    let local_terminal = Arc::new(LocalTerminal::new());
    // Keep the guard in this scope so restoration happens after the session
    // drains its output writers and before diagnostics or signal re-raise.
    let _terminal_guard = LocalTerminalGuard::new(Arc::clone(&local_terminal));
    if tty && let Err(error) = local_terminal.enter_raw() {
        signal_watchers.deactivate();
        return Err(Failure::cannot("configure", "local terminal").cause(error));
    }

    let io: Arc<dyn SessionIo> = Arc::new(PipeSessionIo::new());
    let mode = if tty {
        SessionMode::Tty
    } else {
        SessionMode::Stream
    };
    let session = Session::start(
        stream,
        writer,
        signal_watchers,
        io,
        mode,
        Arc::clone(&local_terminal),
    )?;
    session.run(program, &command_cwd)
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
    let frame = match protocol::read_server_frame_with_context(stream) {
        Ok(Some(frame)) => frame,
        Ok(None) => {
            return Err(incompatible_server(
                "moat server closed without a valid protocol hello".to_owned(),
            ));
        }
        Err(FrameReadError::Framing(ProtocolError::Io(error))) => {
            return Err(Failure::cannot("receive", "moat server hello").cause(error));
        }
        Err(FrameReadError::Framing(error)) => {
            return Err(incompatible_server(format!(
                "moat server protocol hello is invalid: {error}"
            )));
        }
        Err(FrameReadError::InvalidFrame { kind, error }) => {
            let cause = match kind {
                FrameKind::ServerHello => {
                    format!("moat server protocol hello is invalid: {error}")
                }
                FrameKind::Error => format!("moat server handshake error is invalid: {error}"),
                kind => format!(
                    "unexpected frame kind 0x{:02x} during handshake",
                    kind.wire_kind()
                ),
            };
            return Err(incompatible_server(cause));
        }
    };
    match frame {
        ServerFrame::Hello {
            version: server_version,
        } => {
            if server_version != client_version {
                return Err(incompatible_server(format!(
                    "moat server protocol version {server_version} does not match moat client version {client_version}"
                )));
            }
            Ok(())
        }
        ServerFrame::Error(error) => Err(incompatible_server(format!(
            "moat server rejected handshake: {}",
            error.message
        ))),
        frame => Err(incompatible_server(format!(
            "unexpected frame kind 0x{:02x} during handshake",
            frame.kind().wire_kind()
        ))),
    }
}

fn incompatible_server(cause: String) -> Failure {
    Failure::cannot(
        "start",
        format!(
            "session with incompatible moat server {}",
            quote(SOCKET_PATH)
        ),
    )
    .cause(Detail::new(cause))
    .hint("perform manual teardown to update the moat server")
}

fn protocol_failure(action: &str, object: impl Into<String>, error: ProtocolError) -> Failure {
    let failure = Failure::cannot(action, object);
    match error {
        ProtocolError::Io(error) => failure.cause(error),
        error => failure.cause(error),
    }
}

fn finish_with_status(status: ExitStatusFrame) -> ExitCode {
    match status {
        ExitStatusFrame::Code(code) => exit_code_from_code(code),
        ExitStatusFrame::Signal(signal) => {
            if let Ok(signal) = i32::try_from(signal) {
                mirror_signal(signal);
            }
            ExitCode::from(1)
        }
    }
}

fn finish_with_broken_pipe() -> ExitCode {
    raise_default_signal(libc::SIGPIPE);
    ExitCode::from(1)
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
