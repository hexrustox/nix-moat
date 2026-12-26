//! `moat-ctl` manages the host-side lifecycle of a project's moat container.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions, TryLockError};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use nix_moat::{
    Detail, Failure, MOAT_DIR,
    ctl_config::{CTL_CONFIG_ENV, CtlConfig},
    ensure_gitignore, ensure_moat_dir,
    fingerprint::Fingerprint,
    hex_encode,
    launcher_config::{LAUNCHER_CONFIG_ENV, LauncherConfig},
    moat_dev_shell_fingerprint::MoatDevShellFingerprint,
    quote, spawn_failure,
    startup_handshake::{
        self, HandshakeOutcome, ReceiveError, STARTUP_HANDSHAKE_LABEL, STARTUP_HANDSHAKE_VERSION,
        STARTUP_SOCKET_PATH,
    },
    watch_files::WatchFiles,
};

const LAUNCHER_PATH: &str = "/bin/moat-launcher";
const MOAT_DEV_SHELL_FINGERPRINT_LABEL: &str = "nix-moat.moat-devshell-fingerprint";
const OPTIONS_FINGERPRINT_LABEL: &str = "nix-moat.options-fingerprint";
const CONTAINER_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

struct Config {
    reference: OsString,
    store_path: PathBuf,
    derivation: OsString,
    watch_files: Vec<OsString>,
    moat_dev_shell_name: String,
    podman_create_options: Vec<OsString>,
}

struct Fingerprints {
    moat_dev_shell_fingerprint: MoatDevShellFingerprint,
    options: String,
}

impl Config {
    fn image_ref(&self) -> String {
        self.reference.to_string_lossy().into_owned()
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            let rendered = failure.render_cli_line(env!("CARGO_BIN_NAME"));
            let _ = io::stderr().lock().write_all(rendered.as_bytes());
            ExitCode::from(failure.exit_code())
        }
    }
}

fn print_state_message(phrase: &str) {
    print_message(env!("CARGO_BIN_NAME"), phrase);
}

fn print_relayed_launcher_state(phrase: &str) {
    print_message("moat-launcher", phrase);
}

fn print_message(tool: &str, phrase: &str) {
    let rendered = format!("{tool}: {phrase}\n");
    let _ = io::stderr().lock().write_all(rendered.as_bytes());
}

fn run() -> Result<(), Failure> {
    let config = parse_config()?;
    validate_podman_create_options(&config.podman_create_options)?;
    let root = discover_project_root()?;
    let watch_files = WatchFiles::new(&config.watch_files)?;
    let fingerprints = Fingerprints {
        moat_dev_shell_fingerprint: watch_files.fingerprint(&root, &config.moat_dev_shell_name)?,
        options: podman_create_options_fingerprint(&config.podman_create_options)?,
    };
    let launcher_config = build_launcher_config(
        &config.moat_dev_shell_name,
        &config.watch_files,
        &fingerprints.moat_dev_shell_fingerprint,
    )?;
    let container = container_name(&root);
    ensure_container(&config, &root, &container, &fingerprints, &launcher_config)?;
    print_assignments(&root, &container)
}

fn build_launcher_config(
    moat_dev_shell_name: &str,
    watch_files: &[OsString],
    moat_dev_shell_fingerprint: &MoatDevShellFingerprint,
) -> Result<LauncherConfig, Failure> {
    let watch_files = watch_files
        .iter()
        .map(|watch_file| {
            watch_file.to_str().map(str::to_owned).ok_or_else(|| {
                Failure::invalid(format!(
                    "watch file {}",
                    quote(watch_file.to_string_lossy())
                ))
                .cause(Detail::new("is not valid UTF-8 for launcher configuration"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    LauncherConfig::new(
        moat_dev_shell_name.to_owned(),
        moat_dev_shell_fingerprint.clone(),
        watch_files,
    )
}

fn parse_config() -> Result<Config, Failure> {
    let value = env::var_os(CTL_CONFIG_ENV).ok_or_else(|| {
        Failure::invalid(format!("environment variable {CTL_CONFIG_ENV}"))
            .cause(Detail::new("value is not set"))
            .hint("enter the host devshell")
    })?;
    let config = CtlConfig::parse(value.as_bytes())
        .map_err(|failure| failure.hint("enter the host devshell"))?;

    // SAFETY: `moat-ctl` is single-threaded while reading its startup
    // configuration, so no other code accesses the process environment.
    unsafe {
        env::remove_var(CTL_CONFIG_ENV);
    }

    Ok(Config {
        reference: OsString::from(config.image_ref()),
        store_path: PathBuf::from(config.image_path()),
        derivation: OsString::from(config.image_drv()),
        watch_files: config.watch_files().iter().map(OsString::from).collect(),
        moat_dev_shell_name: config.moat_dev_shell_name().to_owned(),
        podman_create_options: config
            .podman_create_options()
            .iter()
            .map(OsString::from)
            .collect(),
    })
}

fn validate_podman_create_options(options: &[OsString]) -> Result<(), Failure> {
    for option in options {
        let bytes = option.as_os_str().as_bytes();
        for forbidden in ["--name", "--rm", "--replace"] {
            let forbidden_bytes = forbidden.as_bytes();
            if bytes == forbidden_bytes
                || bytes
                    .strip_prefix(forbidden_bytes)
                    .is_some_and(|rest| rest.starts_with(b"="))
            {
                return Err(Failure::invalid(format!(
                    "podman create option {}",
                    quote(option.to_string_lossy())
                ))
                .cause(Detail::new(
                    "is not allowed because nix-moat manages container identity and persistence",
                )));
            }
        }
    }
    Ok(())
}

fn podman_create_options_fingerprint(options: &[OsString]) -> Result<String, Failure> {
    let mut fingerprint = Fingerprint::new();
    let count = u32::try_from(options.len()).map_err(|_| {
        Failure::cannot("fingerprint", "podman create options")
            .cause(Detail::new("too many options for the 32-bit length prefix"))
    })?;
    fingerprint.write_bytes(&count.to_le_bytes())?;
    for option in options {
        fingerprint.write_length_prefixed(option.as_bytes())?;
    }
    Ok(fingerprint.finish())
}

fn discover_project_root() -> Result<PathBuf, Failure> {
    let current = env::current_dir()
        .map_err(|error| Failure::cannot("read", "current directory").cause(error))?;
    let canonical = fs::canonicalize(&current).map_err(|error| {
        Failure::cannot(
            "resolve",
            format!("current directory {}", quote(current.display())),
        )
        .cause(error)
    })?;

    for ancestor in canonical.ancestors() {
        if ancestor.join("flake.nix").is_file() {
            return Ok(ancestor.to_path_buf());
        }
    }

    Err(Failure::cannot(
        "find",
        format!(
            "flake.nix in {} or any parent directory",
            quote(canonical.display())
        ),
    ))
}

fn container_name(root: &Path) -> String {
    format!("nix-moat-{}-{}", sanitized_basename(root), project_id(root))
}

fn project_id(root: &Path) -> String {
    let digest = Sha256::digest(root.as_os_str().as_bytes());
    let mut id = hex_encode(&digest);
    id.truncate(12);
    id
}

fn sanitized_basename(root: &Path) -> String {
    let name = root
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed =
        sanitized.trim_start_matches(|character: char| !character.is_ascii_alphanumeric());
    if trimmed.is_empty() {
        "project".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[derive(Clone, Copy)]
enum LifecycleDecision {
    Create,
    Recreate { running: bool },
    Start { handshake: HandshakeMode },
    NoAction,
}

#[derive(Clone, Copy)]
enum HandshakeMode {
    Required,
    None,
}

fn ensure_container(
    config: &Config,
    root: &Path,
    container: &str,
    fingerprints: &Fingerprints,
    launcher_config: &LauncherConfig,
) -> Result<(), Failure> {
    let decision = decide_lifecycle(container, fingerprints)?;
    StartTransaction {
        config,
        root,
        container,
        fingerprints,
        launcher_config,
    }
    .run(decision)
}

fn decide_lifecycle(
    container: &str,
    fingerprints: &Fingerprints,
) -> Result<LifecycleDecision, Failure> {
    let exists = podman(&[
        OsStr::new("container"),
        OsStr::new("exists"),
        OsStr::new(container),
    ])?;
    if exists.status.success() {
        return decide_existing_container(container, fingerprints);
    }
    if exists.status.code() != Some(1) {
        return Err(Failure::cannot(
            "check",
            format!("whether container {} exists", quote(container)),
        )
        .command_failure("podman", &exists));
    }
    Ok(LifecycleDecision::Create)
}

fn decide_existing_container(
    container: &str,
    fingerprints: &Fingerprints,
) -> Result<LifecycleDecision, Failure> {
    let running = inspect_running(container)?;
    let current = match &fingerprints.moat_dev_shell_fingerprint {
        MoatDevShellFingerprint::Empty => false,
        MoatDevShellFingerprint::Active(moat_dev_shell_fingerprint) => {
            let current_moat_dev_shell_fingerprint =
                inspect_label(container, MOAT_DEV_SHELL_FINGERPRINT_LABEL)?;
            let current_options = inspect_label(container, OPTIONS_FINGERPRINT_LABEL)?;
            current_moat_dev_shell_fingerprint == *moat_dev_shell_fingerprint
                && current_options == fingerprints.options
        }
    };
    if !current {
        return Ok(LifecycleDecision::Recreate { running });
    }
    if running {
        return Ok(LifecycleDecision::NoAction);
    }
    let handshake_version = inspect_label(container, STARTUP_HANDSHAKE_LABEL)?;
    let handshake = if handshake_version == STARTUP_HANDSHAKE_VERSION {
        HandshakeMode::Required
    } else {
        HandshakeMode::None
    };
    Ok(LifecycleDecision::Start { handshake })
}

struct StartTransaction<'a> {
    config: &'a Config,
    root: &'a Path,
    container: &'a str,
    fingerprints: &'a Fingerprints,
    launcher_config: &'a LauncherConfig,
}

impl StartTransaction<'_> {
    fn run(&self, decision: LifecycleDecision) -> Result<(), Failure> {
        match decision {
            LifecycleDecision::NoAction => Ok(()),
            LifecycleDecision::Create => self.start_and_wait(
                &format!("creating moat container {}", quote(self.container)),
                HandshakeMode::Required,
                || self.create(),
            ),
            LifecycleDecision::Recreate { running } => self.start_and_wait(
                &format!("recreating moat container {}", quote(self.container)),
                HandshakeMode::Required,
                || self.recreate(running),
            ),
            LifecycleDecision::Start { handshake } => self.start_and_wait(
                &format!("starting moat container {}", quote(self.container)),
                handshake,
                || self.start_existing(),
            ),
        }
    }

    fn start_and_wait(
        &self,
        state_message: &str,
        handshake: HandshakeMode,
        mutate: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let startup = match handshake {
            HandshakeMode::Required => Some(StartupSocket::acquire(self.root)?),
            HandshakeMode::None => None,
        };
        print_state_message(state_message);
        mutate()?;

        let Some(startup) = startup else {
            return Ok(());
        };
        self.wait_for_server(&startup)
    }

    fn wait_for_server(&self, startup: &StartupSocket) -> Result<(), Failure> {
        print_state_message("waiting for moat server");
        let mut wait = ServerStartWait::start(self.container)?;
        wait.wait_for_ready(startup.listener())
    }

    fn create(&self) -> Result<(), Failure> {
        realize_image(self.config)?;
        load_image(self.config)?;

        let volume = format!("{}:{}:rw", self.root.display(), self.root.display());
        let moat_dev_shell_fingerprint_label = match &self.fingerprints.moat_dev_shell_fingerprint {
            MoatDevShellFingerprint::Active(fingerprint) => {
                Some(format!("{MOAT_DEV_SHELL_FINGERPRINT_LABEL}={fingerprint}"))
            }
            MoatDevShellFingerprint::Empty => None,
        };
        let options_label = format!("{OPTIONS_FINGERPRINT_LABEL}={}", self.fingerprints.options);
        let handshake_label = format!("{STARTUP_HANDSHAKE_LABEL}={STARTUP_HANDSHAKE_VERSION}");
        let launcher_environment =
            format!("{LAUNCHER_CONFIG_ENV}={}", self.launcher_config.to_json()?);
        let mut arguments = vec![
            OsStr::new("create"),
            OsStr::new("--name"),
            OsStr::new(self.container),
            OsStr::new("--init"),
            OsStr::new("--workdir"),
            self.root.as_os_str(),
            OsStr::new("--volume"),
            OsStr::new(&volume),
        ];
        arguments.extend(
            self.config
                .podman_create_options
                .iter()
                .map(OsString::as_os_str),
        );
        if let Some(label) = &moat_dev_shell_fingerprint_label {
            arguments.push(OsStr::new("--label"));
            arguments.push(OsStr::new(label));
        }
        arguments.extend([
            OsStr::new("--label"),
            OsStr::new(&options_label),
            OsStr::new("--label"),
            OsStr::new(&handshake_label),
            OsStr::new("--env"),
            OsStr::new(&launcher_environment),
            self.config.reference.as_os_str(),
            OsStr::new(LAUNCHER_PATH),
        ]);
        let create = podman(&arguments)?;
        if !create.status.success() {
            return Err(Failure::cannot(
                "create",
                format!(
                    "container {} from image {}",
                    quote(self.container),
                    quote(self.config.image_ref())
                ),
            )
            .command_failure("podman", &create));
        }

        let start = podman(&[OsStr::new("start"), OsStr::new(self.container)])?;
        if !start.status.success() {
            return Err(Failure::cannot(
                "start",
                format!("newly created container {}", quote(self.container)),
            )
            .command_failure("podman", &start));
        }
        Ok(())
    }

    fn recreate(&self, running: bool) -> Result<(), Failure> {
        if running {
            stop_container(self.container)?;
        }
        remove_container(self.container)?;
        self.create()
    }

    fn start_existing(&self) -> Result<(), Failure> {
        let start = podman(&[OsStr::new("start"), OsStr::new(self.container)])?;
        if !start.status.success() {
            return Err(Failure::cannot(
                "start",
                format!("existing container {}", quote(self.container)),
            )
            .command_failure("podman", &start));
        }
        Ok(())
    }
}

struct StartupSocket {
    listener: UnixListener,
    moat_dir: File,
    socket_path: PathBuf,
    temp_path: Option<PathBuf>,
    owns_socket_path: bool,
}

impl StartupSocket {
    fn acquire(root: &Path) -> Result<Self, Failure> {
        let moat_dir = root.join(MOAT_DIR);
        ensure_moat_dir(&moat_dir)
            .map_err(|error| Failure::cannot("prepare", quote(moat_dir.display())).cause(error))?;
        let gitignore = moat_dir.join(".gitignore");
        ensure_gitignore(&gitignore)
            .map_err(|error| Failure::cannot("prepare", quote(gitignore.display())).cause(error))?;
        let moat_dir_file = File::open(&moat_dir).map_err(|error| {
            Failure::cannot(
                "open",
                format!("startup handshake directory {}", quote(moat_dir.display())),
            )
            .cause(error)
        })?;
        match moat_dir_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(concurrent_ctl_failure()),
            Err(TryLockError::Error(error)) => {
                return Err(Failure::cannot(
                    "lock",
                    format!("startup handshake directory {}", quote(moat_dir.display())),
                )
                .cause(error));
            }
        }

        let socket_base = format!("/proc/self/fd/{}", moat_dir_file.as_raw_fd());
        let socket_path = PathBuf::from(format!("{socket_base}/startup.sock"));
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let temp_path = PathBuf::from(format!(
            "{socket_base}/startup.sock.{}.{nonce}",
            std::process::id()
        ));
        let listener = UnixListener::bind(&temp_path)
            .map_err(|error| startup_socket_failure("bind").cause(error))?;
        let mut guard = Self {
            listener,
            moat_dir: moat_dir_file,
            socket_path,
            temp_path: Some(temp_path.clone()),
            owns_socket_path: false,
        };
        fs::set_permissions(&temp_path, Permissions::from_mode(0o600))
            .map_err(|error| startup_socket_failure("secure").cause(error))?;

        loop {
            match fs::hard_link(&temp_path, &guard.socket_path) {
                Ok(()) => {
                    guard.owns_socket_path = true;
                    if let Some(temp_path) = guard.temp_path.take() {
                        let _ = fs::remove_file(temp_path);
                    }
                    guard
                        .moat_dir
                        .unlock()
                        .map_err(|error| startup_socket_failure("unlock").cause(error))?;
                    return Ok(guard);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    match probe_existing_socket(&guard.socket_path)? {
                        ExistingSocket::Active => return Err(concurrent_ctl_failure()),
                        ExistingSocket::Absent => {}
                        ExistingSocket::Stale => match fs::remove_file(&guard.socket_path) {
                            Ok(()) => {}
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => {
                                return Err(startup_socket_failure("remove").cause(error));
                            }
                        },
                    }
                }
                Err(error) => {
                    return Err(startup_socket_failure("publish").cause(error));
                }
            }
        }
    }

    fn listener(&self) -> &UnixListener {
        &self.listener
    }
}

struct ServerStartWait<'a> {
    container: &'a str,
    container_wait: ContainerWait,
}

impl<'a> ServerStartWait<'a> {
    fn start(container: &'a str) -> Result<Self, Failure> {
        Ok(Self {
            container,
            container_wait: ContainerWait::spawn(container)?,
        })
    }

    fn wait_for_ready(&mut self, listener: &UnixListener) -> Result<(), Failure> {
        listener
            .set_nonblocking(true)
            .map_err(|error| startup_socket_failure("configure").cause(error))?;
        loop {
            if let Some(exit_status) = self.container_wait.try_container_exit()? {
                return Err(container_exit_failure(self.container, exit_status));
            }
            let (stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(CONTAINER_WAIT_POLL_INTERVAL);
                    continue;
                }
                Err(error) => {
                    return Err(startup_socket_failure("accept").cause(error));
                }
            };
            let outcome = self.receive_while_watching_container(stream)?;
            match outcome {
                HandshakeOutcome::Ignored => {}
                HandshakeOutcome::State { phrase } => print_relayed_launcher_state(&phrase),
                HandshakeOutcome::Ready => {
                    self.container_wait.terminate()?;
                    return Ok(());
                }
                HandshakeOutcome::Invalid { reason } => {
                    return Err(handshake_failure("verify").cause(Detail::new(reason)));
                }
            }
        }
    }

    fn receive_while_watching_container(
        &mut self,
        stream: UnixStream,
    ) -> Result<HandshakeOutcome, Failure> {
        let (sender, receiver) = mpsc::channel();
        let reader = thread::spawn(move || {
            let _ = sender.send(startup_handshake::receive(stream));
        });
        loop {
            match receiver.recv_timeout(CONTAINER_WAIT_POLL_INTERVAL) {
                Ok(result) => {
                    let _ = reader.join();
                    return result.map_err(receive_failure);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = reader.join();
                    return Err(receive_failure(ReceiveError::Read(io::Error::other(
                        "startup handshake reader stopped without a result",
                    ))));
                }
            }
            if let Some(exit_status) = self.container_wait.try_container_exit()? {
                drop(reader);
                return Err(container_exit_failure(self.container, exit_status));
            }
        }
    }
}

struct ContainerWait {
    child: Option<Child>,
}

impl ContainerWait {
    fn spawn(container: &str) -> Result<Self, Failure> {
        let child = Command::new("podman")
            .args([OsStr::new("wait"), OsStr::new(container)])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| wait_failure().cause(error))?;
        Ok(Self { child: Some(child) })
    }

    fn try_container_exit(&mut self) -> Result<Option<i32>, Failure> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        match child.try_wait() {
            Ok(None) => return Ok(None),
            Ok(Some(_)) => {}
            Err(error) => {
                return Err(wait_failure().cause(error));
            }
        }
        let Some(child) = self.child.take() else {
            return Ok(None);
        };
        let output = child
            .wait_with_output()
            .map_err(|error| wait_failure().cause(error))?;
        if !output.status.success() {
            return Err(wait_failure().command_failure("podman", &output));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let status_text = stdout.trim();
        let exit_status = status_text.parse::<i32>().map_err(|_| {
            wait_failure().cause(Detail::new(format!(
                "{} reported invalid container exit status {}",
                quote("podman"),
                quote(status_text)
            )))
        })?;
        Ok(Some(exit_status))
    }

    fn stop_child(&mut self) -> io::Result<()> {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            child.wait()?;
        }
        Ok(())
    }

    fn terminate(&mut self) -> Result<(), Failure> {
        self.stop_child()
            .map_err(|error| wait_failure().cause(error))
    }
}

impl Drop for ContainerWait {
    fn drop(&mut self) {
        let _ = self.stop_child();
    }
}

fn wait_failure() -> Failure {
    Failure::cannot("wait", "for moat server")
}

fn receive_failure(error: ReceiveError) -> Failure {
    match error {
        ReceiveError::ConfigureTimeout(error) => startup_socket_failure("prepare").cause(error),
        ReceiveError::Read(error) => handshake_failure("read").cause(error),
    }
}

fn container_exit_failure(container: &str, exit_status: i32) -> Failure {
    wait_failure()
        .cause(Detail::new(format!(
            "container {} exited with status {exit_status} before the server-start handshake",
            quote(container)
        )))
        .hint(format!(
            "inspect container logs with {}",
            quote(format!("podman logs {container}"))
        ))
}

impl Drop for StartupSocket {
    fn drop(&mut self) {
        if self.owns_socket_path {
            let _ = fs::remove_file(&self.socket_path);
        }
        if let Some(temp_path) = &self.temp_path {
            let _ = fs::remove_file(temp_path);
        }
    }
}

fn startup_socket_failure(action: &str) -> Failure {
    Failure::cannot(
        action,
        format!("startup handshake socket {}", quote(STARTUP_SOCKET_PATH)),
    )
}

fn handshake_failure(action: &str) -> Failure {
    Failure::cannot(
        action,
        format!(
            "server-start handshake from socket {}",
            quote(STARTUP_SOCKET_PATH)
        ),
    )
}

fn concurrent_ctl_failure() -> Failure {
    startup_socket_failure("acquire").cause(Detail::new("another moat-ctl is already waiting"))
}

enum ExistingSocket {
    Active,
    Stale,
    Absent,
}

fn probe_existing_socket(socket_path: &Path) -> Result<ExistingSocket, Failure> {
    let metadata = match fs::symlink_metadata(socket_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ExistingSocket::Absent);
        }
        Err(error) => {
            return Err(startup_socket_failure("inspect").cause(error));
        }
    };
    if !metadata.file_type().is_socket() {
        return Err(startup_socket_failure("acquire")
            .cause(Detail::new("path exists but is not a Unix socket")));
    }

    match UnixStream::connect(socket_path) {
        Ok(_probe) => Ok(ExistingSocket::Active),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Ok(ExistingSocket::Stale),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ExistingSocket::Absent),
        Err(error) => Err(startup_socket_failure("probe").cause(error)),
    }
}

fn inspect_running(container: &str) -> Result<bool, Failure> {
    let inspect = inspect(container, "{{.State.Running}}")?;
    Ok(String::from_utf8_lossy(&inspect.stdout).trim() == "true")
}

fn inspect_label(container: &str, label: &str) -> Result<String, Failure> {
    let format = format!("{{{{index .Config.Labels \"{label}\"}}}}");
    let inspect = inspect(container, &format)?;
    Ok(String::from_utf8_lossy(&inspect.stdout).trim().to_owned())
}

fn inspect(container: &str, format: &str) -> Result<Output, Failure> {
    let inspect = podman(&[
        OsStr::new("inspect"),
        OsStr::new("--format"),
        OsStr::new(format),
        OsStr::new(container),
    ])?;
    if !inspect.status.success() {
        return Err(
            Failure::cannot("inspect", format!("container {}", quote(container)))
                .command_failure("podman", &inspect),
        );
    }
    Ok(inspect)
}

fn stop_container(container: &str) -> Result<(), Failure> {
    let stop = podman(&[OsStr::new("stop"), OsStr::new(container)])?;
    if !stop.status.success() {
        return Err(
            Failure::cannot("stop", format!("outdated container {}", quote(container)))
                .command_failure("podman", &stop),
        );
    }
    Ok(())
}

fn remove_container(container: &str) -> Result<(), Failure> {
    let remove = podman(&[OsStr::new("rm"), OsStr::new(container)])?;
    if !remove.status.success() {
        return Err(
            Failure::cannot("remove", format!("outdated container {}", quote(container)))
                .command_failure("podman", &remove),
        );
    }
    Ok(())
}

fn realize_image(config: &Config) -> Result<(), Failure> {
    let output = run_tool(
        "nix-store",
        &[OsStr::new("--realise"), config.derivation.as_os_str()],
    )
    .map_err(|error| spawn_failure("nix-store", error))?;
    if !output.status.success() {
        return Err(Failure::cannot(
            "realize",
            format!(
                "pinned image {} from {}",
                quote(config.image_ref()),
                quote(config.derivation.to_string_lossy())
            ),
        )
        .command_failure("nix-store", &output));
    }
    Ok(())
}

fn load_image(config: &Config) -> Result<(), Failure> {
    let output = podman(&[
        OsStr::new("load"),
        OsStr::new("-i"),
        config.store_path.as_os_str(),
    ])?;
    if !output.status.success() {
        return Err(Failure::cannot(
            "load",
            format!("pinned image {} into Podman", quote(config.image_ref())),
        )
        .command_failure("podman", &output));
    }
    Ok(())
}

fn podman(arguments: &[&OsStr]) -> Result<Output, Failure> {
    run_tool("podman", arguments).map_err(|error| spawn_failure("podman", error))
}

fn run_tool(program: &str, arguments: &[&OsStr]) -> io::Result<Output> {
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
}

fn print_assignments(root: &Path, container: &str) -> Result<(), Failure> {
    let mut output = Vec::new();
    output.extend_from_slice(b"export NIX_MOAT_PROJECT_ROOT=");
    output.extend_from_slice(&shell_quote(root.as_os_str().as_bytes()));
    output.push(b'\n');
    output.extend_from_slice(b"export NIX_MOAT_CONTAINER=");
    output.extend_from_slice(&shell_quote(container.as_bytes()));
    output.push(b'\n');

    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&output)
        .and_then(|()| stdout.flush())
        .map_err(|error| Failure::cannot("write", "exported assignments").cause(error))
}

fn shell_quote(bytes: &[u8]) -> Vec<u8> {
    let mut quoted = Vec::with_capacity(bytes.len() + 2);
    quoted.push(b'\'');
    for &byte in bytes {
        if byte == b'\'' {
            quoted.extend_from_slice(b"'\\''");
        } else {
            quoted.push(byte);
        }
    }
    quoted.push(b'\'');
    quoted
}
