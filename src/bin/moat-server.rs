//! `moat-server` owns the socket under `.nix-moat/` in the project root and runs forwarded commands.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ChildStdin, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use nix_moat::protocol::{
    self, CommandFrame, ErrorFrame, ExitStatusFrame, ForwardErrorKind, FrameWriter,
};
use nix_moat::{
    MOAT_DIR, SOCKET_PATH, ensure_gitignore, ensure_moat_dir,
    startup_handshake::notify_server_ready,
};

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
    notify_server_ready();
    serve(&listener)
}

fn serve(listener: &UnixListener) -> io::Result<()> {
    loop {
        match listener.accept() {
            Ok((stream, _address)) => {
                if let Err(error) = spawn_connection(stream) {
                    log(format_args!("failed to start connection handler: {error}"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn spawn_connection(stream: UnixStream) -> io::Result<()> {
    thread::Builder::new()
        .name("moat-connection".to_owned())
        .spawn(move || handle_connection(stream))
        .map(|_handle| ())
}

fn handle_connection(mut stream: UnixStream) {
    let write_stream = match stream.try_clone() {
        Ok(write_stream) => write_stream,
        Err(error) => {
            log(format_args!("failed to prepare connection: {error}"));
            return;
        }
    };
    let writer = Arc::new(FrameWriter::new(write_stream));
    if !perform_handshake(&mut stream, &writer) {
        return;
    }

    let frame = match protocol::read_frame(&mut stream) {
        Ok(Some(frame)) => frame,
        Ok(None) => return,
        Err(error) => {
            log(format_args!("rejected request: {error}"));
            return;
        }
    };
    if frame.kind != protocol::KIND_COMMAND {
        log(format_args!(
            "rejected request: malformed frame: expected command frame, received kind 0x{:02x}",
            frame.kind
        ));
        return;
    }
    let command = match CommandFrame::decode(&frame.payload) {
        Ok(command) => command,
        Err(error) => {
            log(format_args!("rejected request: {error}"));
            return;
        }
    };
    execute_forwarded_command(stream, &writer, &command);
}

fn perform_handshake(stream: &mut UnixStream, writer: &FrameWriter<UnixStream>) -> bool {
    let frame = match protocol::read_frame(stream) {
        Ok(Some(frame)) => frame,
        Ok(None) => return false,
        Err(error) => {
            log(format_args!("rejected request: {error}"));
            return false;
        }
    };
    if frame.kind != protocol::KIND_CLIENT_HELLO {
        log(format_args!(
            "rejected request: malformed frame: expected client magic/version frame, received kind 0x{:02x}",
            frame.kind
        ));
        return false;
    }
    let client_version = match protocol::decode_client_hello(&frame.payload) {
        Ok(version) => version,
        Err(error) => {
            log(format_args!("rejected request: {error}"));
            return false;
        }
    };
    if client_version != protocol::PROTOCOL_VERSION {
        let _ = writer.send(
            protocol::KIND_SERVER_HELLO,
            &protocol::encode_server_hello(protocol::PROTOCOL_VERSION),
        );
        log(format_args!(
            "rejected request: client protocol version {client_version} does not match server version {}",
            protocol::PROTOCOL_VERSION
        ));
        return false;
    }
    if let Err(error) = writer.send(
        protocol::KIND_SERVER_HELLO,
        &protocol::encode_server_hello(protocol::PROTOCOL_VERSION),
    ) {
        log(format_args!("failed to send server hello: {error}"));
        return false;
    }
    true
}

fn execute_forwarded_command(
    stream: UnixStream,
    writer: &Arc<FrameWriter<UnixStream>>,
    command: &CommandFrame,
) {
    log_command(&command.argv);
    let program = OsStr::from_bytes(&command.argv[0]);
    let cwd = Path::new(OsStr::from_bytes(&command.cwd));
    if let Err(error) = check_cwd(cwd) {
        log(format_args!(
            "failed to change directory to '{}': {error}",
            cwd.display()
        ));
        send_forward_error(writer, ForwardErrorKind::Chdir, error.to_string());
        return;
    }

    let mut child_command = Command::new(program);
    for argument in &command.argv[1..] {
        child_command.arg(OsStr::from_bytes(argument));
    }
    child_command.current_dir(cwd);
    for entry in &command.env {
        child_command.env(
            OsStr::from_bytes(&entry.key),
            OsStr::from_bytes(&entry.value),
        );
    }
    child_command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match child_command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let kind = if error.kind() == io::ErrorKind::NotFound {
                ForwardErrorKind::SpawnNotFound
            } else {
                ForwardErrorKind::SpawnOther
            };
            log(format_args!("failed to spawn command: {error}"));
            send_forward_error(writer, kind, error.to_string());
            return;
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stdout_thread = child.stdout.take().and_then(|stdout| {
        spawn_pipe_forwarder(
            stdout,
            protocol::KIND_STDOUT_DATA,
            Arc::clone(writer),
            Arc::clone(&stop),
        )
    });
    let stderr_thread = child.stderr.take().and_then(|stderr| {
        spawn_pipe_forwarder(
            stderr,
            protocol::KIND_STDERR_DATA,
            Arc::clone(writer),
            Arc::clone(&stop),
        )
    });
    spawn_input_reader(stream, child.stdin.take(), Arc::clone(&stop));

    let status = child.wait();
    if let Some(handle) = stdout_thread {
        let _ = handle.join();
    }
    if let Some(handle) = stderr_thread {
        let _ = handle.join();
    }
    stop.store(true, Ordering::Release);

    match status {
        Ok(status) => {
            log(format_args!("child exited: {status}"));
            let exit_frame = exit_status_frame(status);
            if let Err(error) = writer.send(protocol::KIND_EXIT_STATUS, &exit_frame.encode()) {
                log(format_args!("failed to send exit status: {error}"));
            }
        }
        Err(error) => {
            log(format_args!("failed to wait for child: {error}"));
            send_forward_error(writer, ForwardErrorKind::Runtime, error.to_string());
        }
    }
}

fn check_cwd(path: &Path) -> io::Result<()> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `c_path` is a valid NUL-terminated path and `access` only reads it.
    let accessible = unsafe { libc::access(c_path.as_ptr(), libc::X_OK) };
    if accessible == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn send_forward_error(writer: &FrameWriter<UnixStream>, kind: ForwardErrorKind, message: String) {
    let frame = ErrorFrame { kind, message };
    if let Err(error) = writer.send(protocol::KIND_ERROR, &frame.encode()) {
        log(format_args!("failed to send error frame: {error}"));
    }
}

fn exit_status_frame(status: ExitStatus) -> ExitStatusFrame {
    if let Some(code) = status.code() {
        ExitStatusFrame::Code(u32::try_from(code).unwrap_or_default())
    } else if let Some(signal) = status.signal() {
        ExitStatusFrame::Signal(u32::try_from(signal).unwrap_or_default())
    } else {
        ExitStatusFrame::Code(1)
    }
}

fn spawn_pipe_forwarder<R: Read + Send + 'static>(
    mut pipe: R,
    kind: u8,
    writer: Arc<FrameWriter<UnixStream>>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    let result = thread::Builder::new()
        .name(format!("moat-output-{kind:02x}"))
        .spawn(move || {
            let mut buffer = vec![0_u8; protocol::MAX_FRAME_PAYLOAD_BYTES];
            let mut connected = true;
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => return,
                    Ok(bytes_read) => {
                        if stop.load(Ordering::Acquire) {
                            continue;
                        }
                        if connected && writer.send(kind, &buffer[..bytes_read]).is_err() {
                            connected = false;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        });
    match result {
        Ok(handle) => Some(handle),
        Err(error) => {
            log(format_args!("failed to start output forwarding: {error}"));
            None
        }
    }
}

fn spawn_input_reader(mut stream: UnixStream, stdin: Option<ChildStdin>, stop: Arc<AtomicBool>) {
    let result = thread::Builder::new()
        .name("moat-command-stdin".to_owned())
        .spawn(move || {
            let mut child_stdin = stdin;
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let frame = match protocol::read_frame(&mut stream) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => return,
                    Err(error) => {
                        log(format_args!("rejected frame during command: {error}"));
                        return;
                    }
                };
                if stop.load(Ordering::Acquire) {
                    return;
                }
                match frame.kind {
                    protocol::KIND_STDIN_DATA => {
                        if let Some(pipe) = child_stdin.as_mut()
                            && pipe
                                .write_all(&frame.payload)
                                .and_then(|()| pipe.flush())
                                .is_err()
                        {
                            child_stdin = None;
                        }
                    }
                    protocol::KIND_STDIN_EOF => {
                        if frame.payload.is_empty() {
                            child_stdin = None;
                        } else {
                            log(format_args!(
                                "rejected frame during command: malformed frame: stdin EOF payload is not empty"
                            ));
                            return;
                        }
                    }
                    protocol::KIND_SIGNAL => {
                        if let Err(error) = protocol::decode_signal(&frame.payload) {
                            log(format_args!("rejected frame during command: {error}"));
                            return;
                        }
                    }
                    protocol::KIND_PONG | protocol::KIND_CREDIT => {}
                    kind => {
                        log(format_args!(
                            "rejected frame during command: malformed frame: unexpected frame kind 0x{kind:02x}"
                        ));
                        return;
                    }
                }
            }
        });
    if let Err(error) = result {
        log(format_args!("failed to start stdin reader: {error}"));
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

static LOG_LOCK: Mutex<()> = Mutex::new(());

fn log(arguments: fmt::Arguments<'_>) {
    let line = format!("{arguments}\n");
    let _guard = LOG_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(line.as_bytes());
}
