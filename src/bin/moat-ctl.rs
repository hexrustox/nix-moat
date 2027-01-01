//! `moat-ctl` manages the host-side lifecycle of a project's moat container.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs::{self, File, Permissions, TryLockError};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};
use nix_moat::{
    Detail, Failure, MOAT_DIR, SOCKET_PATH,
    container_fingerprint::{CONTAINER_FINGERPRINT_LABEL, ContainerFingerprint},
    ctl_config::CtlConfig,
    devshell_cache::{DevshellCache, DevshellCacheFreshness},
    ensure_gitignore, ensure_moat_dir,
    exit::exit_code_from_status,
    forwarding,
    host_path::{HostBinPath, compute_host_path, render_path_export},
    launcher_config::LauncherConfig,
    moat_dev_shell_fingerprint::MoatDevShellFingerprint,
    owned_environment::{HOST_DEVSHELL_HINT, OwnedEnvironment, OwnedVariable, Owner},
    podman,
    project_identity::{
        ContainerName, ProjectIdentity, resolve_management_container, resolve_management_identity,
        resolve_shell_hook,
    },
    protocol::{
        self, ClientFrame, ClientFrameWriter, ControlOutcome, ControlRequestFrame, FrameReadError,
        ProtocolError, ServerFrame,
    },
    quote, server_start_wait, shell_quote, spawn_failure,
    startup_handshake::{
        HandshakeOutcome, STARTUP_HANDSHAKE_LABEL, STARTUP_HANDSHAKE_VERSION, STARTUP_SOCKET_PATH,
        startup_socket_failure,
    },
    watch_files::WatchFiles,
};

const LAUNCHER_PATH: &str = "/bin/moat-launcher";

#[derive(Debug, Parser)]
#[command(
    name = "moat-ctl",
    version,
    about = "Host-side lifecycle manager for a project's moat container"
)]
struct Cli {
    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Ensure the moat container is current and running and print host devshell assignments for the project root, container, and PATH
    ShellHook,
    /// Print direnv watch commands for the configured watch files
    DirenvWatchFiles,
    /// Ensure the moat container is current, running, and ready without printing exports
    Start,
    /// Report the project identity, moat container state, and freshness
    Status,
    /// Stop a running moat container while preserving it and the moat devshell cache
    Stop,
    /// Stop a running moat container and reconcile it toward the configured desired state
    Restart,
    /// Stream logs from the moat container
    #[command(alias = "logs")]
    Log(LogArgs),
    /// Remove the moat container while preserving the moat devshell cache
    Teardown,
}

#[derive(Debug, Args)]
struct LogArgs {
    /// Follow log output as new lines are produced
    #[arg(short = 'f', long = "follow")]
    follow: bool,
    /// Maximum number of trailing lines to show
    #[arg(long, value_name = "N")]
    tail: Option<u32>,
}

struct Config {
    reference: OsString,
    store_path: PathBuf,
    derivation: OsString,
    watch_files: Vec<OsString>,
    moat_dev_shell_name: String,
    host_bin_paths: Vec<HostBinPath>,
    podman_create_options: Vec<OsString>,
}

impl Config {
    fn image_ref(&self) -> String {
        self.reference.to_string_lossy().into_owned()
    }
}

fn main() -> ExitCode {
    let environment = OwnedEnvironment::capture(Owner::MoatCtl);
    let cli = Cli::parse();
    match cli.command {
        CliCommand::ShellHook => finish_command(run_host_devshell(&environment)),
        CliCommand::DirenvWatchFiles => finish_command(run_direnv_watch_files(&environment)),
        CliCommand::Start => finish_command(run_start(&environment)),
        CliCommand::Status => finish_command(run_status(&environment)),
        CliCommand::Stop => finish_command(run_stop(&environment)),
        CliCommand::Restart => finish_command(run_restart(&environment)),
        CliCommand::Log(args) => match run_log(&environment, &args) {
            Ok(status) => exit_code_from_status(status),
            Err(failure) => render_failure(&failure),
        },
        CliCommand::Teardown => finish_command(run_teardown(&environment)),
    }
}

fn finish_command(result: Result<(), Failure>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => render_failure(&failure),
    }
}

fn render_failure(failure: &Failure) -> ExitCode {
    let rendered = failure.render_cli_line(env!("CARGO_BIN_NAME"));
    let _ = io::stderr().lock().write_all(&rendered);
    ExitCode::from(failure.exit_code())
}

fn write_stdout(output: &[u8], object: &str) -> Result<(), Failure> {
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(output)
        .and_then(|()| stdout.flush())
        .map_err(|error| Failure::cannot("write", object).cause(error))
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

#[derive(Clone, Copy)]
enum ManagementContainerState {
    Absent,
    Stopped,
    Running,
}

impl ManagementContainerState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Stopped => "stopped",
            Self::Running => "running",
        }
    }
}

fn run_log(environment: &OwnedEnvironment, args: &LogArgs) -> Result<ExitStatus, Failure> {
    let container = resolve_management_container(environment)?;
    podman::logs(
        container.as_str(),
        &podman::LogsOptions {
            follow: args.follow,
            tail: args.tail,
        },
    )
}

fn inspect_management_container(
    container: &ContainerName,
) -> Result<ManagementContainerState, Failure> {
    let exists = podman::container_exists(container.as_str()).map_err(|error| {
        error.into_failure(
            "check",
            format!("whether moat container {} exists", quote(container)),
        )
    })?;
    if !exists {
        return Ok(ManagementContainerState::Absent);
    }
    let running = podman::container_running(container.as_str())
        .map_err(|error| inspect_failure(container, error))?;
    Ok(if running {
        ManagementContainerState::Running
    } else {
        ManagementContainerState::Stopped
    })
}

fn run_stop(environment: &OwnedEnvironment) -> Result<(), Failure> {
    let container = resolve_management_container(environment)?;
    match inspect_management_container(&container)? {
        ManagementContainerState::Absent | ManagementContainerState::Stopped => Ok(()),
        ManagementContainerState::Running => stop_management_container(&container),
    }
}

fn run_teardown(environment: &OwnedEnvironment) -> Result<(), Failure> {
    let container = resolve_management_container(environment)?;
    match inspect_management_container(&container)? {
        ManagementContainerState::Absent => Ok(()),
        ManagementContainerState::Stopped => remove_management_container(&container),
        ManagementContainerState::Running => {
            stop_management_container(&container)?;
            remove_management_container(&container)
        }
    }
}

#[derive(Clone, Copy)]
enum ContainerKind {
    Managed,
    Outdated,
}

impl ContainerKind {
    fn describe(self, container: &ContainerName) -> String {
        match self {
            Self::Managed => format!("moat container {}", quote(container)),
            Self::Outdated => format!("outdated moat container {}", quote(container)),
        }
    }
}

fn stop_management_container(container: &ContainerName) -> Result<(), Failure> {
    print_state_message(&format!("stopping moat container {}", quote(container)));
    stop_container(container, ContainerKind::Managed)
}

fn remove_management_container(container: &ContainerName) -> Result<(), Failure> {
    print_state_message(&format!("removing moat container {}", quote(container)));
    remove_container(container, ContainerKind::Managed)
}

fn stop_container(container: &ContainerName, kind: ContainerKind) -> Result<(), Failure> {
    podman::stop(container.as_str())
        .map_err(|error| error.into_failure("stop", kind.describe(container)))
}

fn remove_container(container: &ContainerName, kind: ContainerKind) -> Result<(), Failure> {
    podman::remove(container.as_str())
        .map_err(|error| error.into_failure("remove", kind.describe(container)))
}

fn run_host_devshell(environment: &OwnedEnvironment) -> Result<(), Failure> {
    let config = load_control_config(environment)?;
    let identity = resolve_shell_hook(env::current_dir)?;
    ensure_prepared_container(&config, identity.project_root(), identity.container())?;
    print_assignments(&identity, &config)
}

fn run_direnv_watch_files(environment: &OwnedEnvironment) -> Result<(), Failure> {
    let config = load_control_config(environment)?;
    let identity = resolve_required_identity(environment)?;
    let watch_files = WatchFiles::new(&config.watch_files)?;
    let mut output = Vec::new();
    if !watch_files.paths().is_empty() {
        output.extend_from_slice(b"watch_file");
        for watch_file in watch_files.paths() {
            output.push(b' ');
            let path = identity.project_root().join(watch_file);
            output.extend_from_slice(&shell_quote(path.as_os_str().as_bytes()));
        }
        output.push(b'\n');
    }
    write_stdout(&output, "direnv watch-file output")
}

fn resolve_required_identity(environment: &OwnedEnvironment) -> Result<ProjectIdentity, Failure> {
    resolve_management_identity(environment)
}

fn run_start(environment: &OwnedEnvironment) -> Result<(), Failure> {
    let config = load_control_config(environment)?;
    let identity = resolve_required_identity(environment)?;
    ensure_prepared_container(&config, identity.project_root(), identity.container())
}

fn run_restart(environment: &OwnedEnvironment) -> Result<(), Failure> {
    let config = load_control_config(environment)?;
    let identity = resolve_required_identity(environment)?;
    let prepared = prepare_container(&config, identity.project_root())?;
    restart_container(
        &config,
        identity.project_root(),
        identity.container(),
        &prepared,
    )
}

fn run_status(environment: &OwnedEnvironment) -> Result<(), Failure> {
    let config = load_control_config(environment)?;
    let identity = resolve_required_identity(environment)?;
    let devshell_fingerprint = compute_fingerprint(&config, identity.project_root())?;
    let container_fingerprint = compute_container_fingerprint(&config)?;
    let container = identity.container();
    let state = inspect_management_container(container)?;
    let container_freshness = match state {
        ManagementContainerState::Absent => None,
        ManagementContainerState::Stopped | ManagementContainerState::Running => Some(
            if container_is_current(container, &container_fingerprint)? {
                "current"
            } else {
                "stale"
            },
        ),
    };
    let cache = DevshellCache::new(identity.project_root().join(MOAT_DIR));
    let devshell_cache_freshness = match cache.freshness(&devshell_fingerprint) {
        DevshellCacheFreshness::Absent => None,
        DevshellCacheFreshness::Current => Some("current"),
        DevshellCacheFreshness::Stale => Some("stale"),
    };
    let mut output = String::new();
    let _ = writeln!(
        output,
        "project_root: {}",
        identity.project_root().display()
    );
    let _ = writeln!(output, "container: {container}");
    let _ = writeln!(output, "state: {}", state.as_str());
    if let Some(freshness) = container_freshness {
        let _ = writeln!(output, "container-freshness: {freshness}");
    }
    if let Some(freshness) = devshell_cache_freshness {
        let _ = writeln!(output, "devshell-cache-freshness: {freshness}");
    }
    write_stdout(output.as_bytes(), "status output")
}

fn load_control_config(environment: &OwnedEnvironment) -> Result<Config, Failure> {
    let config = parse_config(environment)?;
    validate_podman_create_options(&config.podman_create_options)?;
    Ok(config)
}

fn compute_fingerprint(config: &Config, root: &Path) -> Result<MoatDevShellFingerprint, Failure> {
    WatchFiles::new(&config.watch_files)?.fingerprint(root)
}

fn compute_container_fingerprint(config: &Config) -> Result<ContainerFingerprint, Failure> {
    ContainerFingerprint::compute(
        config.derivation.as_os_str(),
        config.store_path.as_os_str(),
        &config.podman_create_options,
    )
}

struct PreparedContainer {
    container_fingerprint: ContainerFingerprint,
    devshell_fingerprint: MoatDevShellFingerprint,
    launcher_config: LauncherConfig,
}

fn prepare_container(config: &Config, root: &Path) -> Result<PreparedContainer, Failure> {
    let devshell_fingerprint = compute_fingerprint(config, root)?;
    let container_fingerprint = compute_container_fingerprint(config)?;
    let launcher_config = build_launcher_config(
        &config.moat_dev_shell_name,
        &config.watch_files,
        &devshell_fingerprint,
    )?;
    Ok(PreparedContainer {
        container_fingerprint,
        devshell_fingerprint,
        launcher_config,
    })
}

fn ensure_prepared_container(
    config: &Config,
    root: &Path,
    container: &ContainerName,
) -> Result<(), Failure> {
    let prepared = prepare_container(config, root)?;
    ensure_container(config, root, container, &prepared)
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

fn parse_config(environment: &OwnedEnvironment) -> Result<Config, Failure> {
    let value = environment
        .required(OwnedVariable::CtlConfig)
        .map_err(|failure| failure.into_failure().hint(HOST_DEVSHELL_HINT))?;
    let config =
        CtlConfig::parse(value.as_bytes()).map_err(|failure| failure.hint(HOST_DEVSHELL_HINT))?;

    Ok(Config {
        reference: OsString::from(config.image_ref()),
        store_path: PathBuf::from(config.image_path()),
        derivation: OsString::from(config.image_drv()),
        watch_files: config.watch_files().iter().map(OsString::from).collect(),
        moat_dev_shell_name: config.moat_dev_shell_name().to_owned(),
        host_bin_paths: config.host_bin_paths().to_vec(),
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
                    "is not allowed because nix-moat manages moat container identity and persistence",
                )));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct LifecycleDecision {
    stop_running_first: bool,
    action: LifecycleAction,
}

#[derive(Clone, Copy)]
enum LifecycleAction {
    Create,
    Recreate { running: bool },
    Start { handshake: HandshakeMode },
    ReconcileServer,
}

#[derive(Clone, Copy)]
enum HandshakeMode {
    Required,
    None,
}

fn ensure_container(
    config: &Config,
    root: &Path,
    container: &ContainerName,
    prepared: &PreparedContainer,
) -> Result<(), Failure> {
    let decision = decide_lifecycle(container, &prepared.container_fingerprint)?;
    run_lifecycle(config, root, container, prepared, decision)
}

fn restart_container(
    config: &Config,
    root: &Path,
    container: &ContainerName,
    prepared: &PreparedContainer,
) -> Result<(), Failure> {
    let decision = decide_restart_lifecycle(container, &prepared.container_fingerprint)?;
    run_lifecycle(config, root, container, prepared, decision)
}

fn run_lifecycle(
    config: &Config,
    root: &Path,
    container: &ContainerName,
    prepared: &PreparedContainer,
    decision: LifecycleDecision,
) -> Result<(), Failure> {
    StartTransaction {
        config,
        root,
        container,
        container_fingerprint: &prepared.container_fingerprint,
        devshell_fingerprint: &prepared.devshell_fingerprint,
        launcher_config: &prepared.launcher_config,
    }
    .run(decision)
}

fn decide_lifecycle(
    container: &ContainerName,
    container_fingerprint: &ContainerFingerprint,
) -> Result<LifecycleDecision, Failure> {
    match inspect_management_container(container)? {
        ManagementContainerState::Absent => Ok(LifecycleDecision {
            stop_running_first: false,
            action: LifecycleAction::Create,
        }),
        ManagementContainerState::Stopped => Ok(LifecycleDecision {
            stop_running_first: false,
            action: decide_existing_action(container, container_fingerprint, false)?,
        }),
        ManagementContainerState::Running => {
            if container_is_current(container, container_fingerprint)? {
                Ok(LifecycleDecision {
                    stop_running_first: false,
                    action: LifecycleAction::ReconcileServer,
                })
            } else {
                Ok(LifecycleDecision {
                    stop_running_first: false,
                    action: LifecycleAction::Recreate { running: true },
                })
            }
        }
    }
}

fn decide_restart_lifecycle(
    container: &ContainerName,
    container_fingerprint: &ContainerFingerprint,
) -> Result<LifecycleDecision, Failure> {
    match inspect_management_container(container)? {
        ManagementContainerState::Absent => Ok(LifecycleDecision {
            stop_running_first: false,
            action: LifecycleAction::Create,
        }),
        ManagementContainerState::Stopped => Ok(LifecycleDecision {
            stop_running_first: false,
            action: decide_existing_action(container, container_fingerprint, false)?,
        }),
        ManagementContainerState::Running => Ok(LifecycleDecision {
            stop_running_first: true,
            action: decide_existing_action(container, container_fingerprint, false)?,
        }),
    }
}

fn decide_existing_action(
    container: &ContainerName,
    container_fingerprint: &ContainerFingerprint,
    running: bool,
) -> Result<LifecycleAction, Failure> {
    if !container_is_current(container, container_fingerprint)? {
        return Ok(LifecycleAction::Recreate { running });
    }
    let handshake_version = inspect_label(container, STARTUP_HANDSHAKE_LABEL)?;
    let handshake = if handshake_version.as_deref() == Some(STARTUP_HANDSHAKE_VERSION) {
        HandshakeMode::Required
    } else {
        HandshakeMode::None
    };
    Ok(LifecycleAction::Start { handshake })
}

fn container_is_current(
    container: &ContainerName,
    container_fingerprint: &ContainerFingerprint,
) -> Result<bool, Failure> {
    let recorded = inspect_label(container, CONTAINER_FINGERPRINT_LABEL)?;
    Ok(recorded.as_deref() == Some(container_fingerprint.as_str()))
}

fn inspect_failure(container: &ContainerName, error: podman::Error) -> Failure {
    error.into_failure("inspect", format!("moat container {}", quote(container)))
}

fn inspect_label(container: &ContainerName, label: &str) -> Result<Option<String>, Failure> {
    podman::container_label(container.as_str(), label)
        .map_err(|error| inspect_failure(container, error))
}

struct StartTransaction<'a> {
    config: &'a Config,
    root: &'a Path,
    container: &'a ContainerName,
    container_fingerprint: &'a ContainerFingerprint,
    devshell_fingerprint: &'a MoatDevShellFingerprint,
    launcher_config: &'a LauncherConfig,
}

impl StartTransaction<'_> {
    fn run(&self, decision: LifecycleDecision) -> Result<(), Failure> {
        let startup = StartupSocket::acquire(self.root)?;
        self.launcher_config.write_to_project_root(self.root)?;
        if decision.stop_running_first {
            stop_management_container(self.container)?;
        }

        match decision.action {
            LifecycleAction::ReconcileServer => self.reconcile_server(&startup),
            LifecycleAction::Create => self.mutate_and_wait(
                &format!("creating moat container {}", quote(self.container)),
                Some(&startup),
                || self.create(),
            ),
            LifecycleAction::Recreate { running } => self.mutate_and_wait(
                &format!("recreating moat container {}", quote(self.container)),
                Some(&startup),
                || self.recreate(running),
            ),
            LifecycleAction::Start { handshake } => {
                let wait = matches!(handshake, HandshakeMode::Required).then_some(&startup);
                self.mutate_and_wait(
                    &format!("starting moat container {}", quote(self.container)),
                    wait,
                    || self.start_existing(),
                )
            }
        }
    }

    fn reconcile_server(&self, startup: &StartupSocket) -> Result<(), Failure> {
        let (outcome, ready) =
            request_server_reconcile(self.root, startup.listener(), self.devshell_fingerprint)?;
        match outcome {
            ControlOutcome::Current => Ok(()),
            ControlOutcome::RefreshAccepted => {
                print_state_message("waiting for moat server");
                if ready {
                    return Ok(());
                }
                server_start_wait::wait_for_server_start(
                    self.container.as_str(),
                    startup.listener(),
                    print_relayed_launcher_state,
                )
            }
            ControlOutcome::Failed { message } => Err(refresh_failure(message)),
        }
    }

    fn mutate_and_wait(
        &self,
        state_message: &str,
        startup: Option<&StartupSocket>,
        mutate: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        print_state_message(state_message);
        mutate()?;

        let Some(startup) = startup else {
            return Ok(());
        };
        self.wait_for_server(startup)
    }

    fn wait_for_server(&self, startup: &StartupSocket) -> Result<(), Failure> {
        print_state_message("waiting for moat server");
        server_start_wait::wait_for_server_start(
            self.container.as_str(),
            startup.listener(),
            print_relayed_launcher_state,
        )
    }

    fn create(&self) -> Result<(), Failure> {
        realize_image(self.config)?;
        podman::load_image(&self.config.store_path).map_err(|error| {
            error.into_failure(
                "load",
                format!(
                    "pinned image {} into Podman",
                    quote(self.config.image_ref())
                ),
            )
        })?;

        let labels = vec![
            (
                CONTAINER_FINGERPRINT_LABEL.to_owned(),
                self.container_fingerprint.as_str().to_owned(),
            ),
            (
                STARTUP_HANDSHAKE_LABEL.to_owned(),
                STARTUP_HANDSHAKE_VERSION.to_owned(),
            ),
        ];
        let environment: Vec<(String, String)> = Vec::new();
        podman::create(&podman::CreateRequest {
            container: self.container.as_str(),
            project_root: self.root,
            extra_options: &self.config.podman_create_options,
            labels: &labels,
            environment: &environment,
            image: self.config.reference.as_os_str(),
            launcher: OsStr::new(LAUNCHER_PATH),
        })
        .map_err(|error| {
            error.into_failure(
                "create",
                format!(
                    "moat container {} from image {}",
                    quote(self.container),
                    quote(self.config.image_ref())
                ),
            )
        })?;

        podman::start(self.container.as_str()).map_err(|error| {
            error.into_failure(
                "start",
                format!("newly created moat container {}", quote(self.container)),
            )
        })?;
        Ok(())
    }

    fn recreate(&self, running: bool) -> Result<(), Failure> {
        if running {
            stop_container(self.container, ContainerKind::Outdated)?;
        }
        remove_container(self.container, ContainerKind::Outdated)?;
        self.create()
    }

    fn start_existing(&self) -> Result<(), Failure> {
        podman::start(self.container.as_str()).map_err(|error| {
            error.into_failure(
                "start",
                format!("existing moat container {}", quote(self.container)),
            )
        })?;
        Ok(())
    }
}

fn request_server_reconcile(
    root: &Path,
    listener: &UnixListener,
    desired_fingerprint: &MoatDevShellFingerprint,
) -> Result<(ControlOutcome, bool), Failure> {
    let mut stream = UnixStream::connect(root.join(SOCKET_PATH)).map_err(|error| {
        Failure::cannot("connect to socket", quote(SOCKET_PATH))
            .cause(error)
            .hint("start the host devshell to launch the moat server")
    })?;
    let write_stream = stream
        .try_clone()
        .map_err(|error| Failure::cannot("prepare", "moat server connection").cause(error))?;
    let writer = ClientFrameWriter::new(write_stream);
    writer
        .send(&ClientFrame::Hello {
            version: protocol::PROTOCOL_VERSION,
        })
        .map_err(|error| protocol_failure("send", "moat-ctl hello", error))?;
    perform_server_hello(&mut stream)?;
    writer
        .send(&ClientFrame::ControlRequest(ControlRequestFrame {
            desired_fingerprint: desired_fingerprint.clone(),
        }))
        .map_err(|error| protocol_failure("send", "moat server control request", error))?;

    listener
        .set_nonblocking(true)
        .map_err(|error| startup_socket_failure("configure").cause(error))?;
    let mut ready = false;
    loop {
        let mut poll_fds = [
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        forwarding::poll_fds(&mut poll_fds, -1).map_err(|error| {
            Failure::cannot("wait", "for moat server control response").cause(error)
        })?;
        if poll_fds[1].revents != 0 {
            relay_pending_handshakes(listener, &mut ready)?;
        }
        if poll_fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok((read_control_response(&mut stream)?, ready));
        }
    }
}

fn perform_server_hello(stream: &mut UnixStream) -> Result<(), Failure> {
    match protocol::read_server_frame_with_context(stream) {
        Ok(Some(ServerFrame::Hello { version })) => {
            if version == protocol::PROTOCOL_VERSION {
                Ok(())
            } else {
                Err(incompatible_server(format!(
                    "moat server protocol version {version} does not match moat-ctl version {}",
                    protocol::PROTOCOL_VERSION
                )))
            }
        }
        Ok(Some(ServerFrame::Error(error))) => Err(incompatible_server(format!(
            "moat server rejected handshake: {}",
            error.message
        ))),
        Ok(Some(frame)) => Err(incompatible_server(format!(
            "unexpected frame kind 0x{:02x} during handshake",
            frame.kind().wire_kind()
        ))),
        Ok(None) => Err(incompatible_server(
            "moat server closed without a valid protocol hello".to_owned(),
        )),
        Err(FrameReadError::Framing(ProtocolError::Io(error))) => {
            Err(Failure::cannot("receive", "moat server hello").cause(error))
        }
        Err(FrameReadError::Framing(error)) => Err(incompatible_server(format!(
            "moat server protocol hello is invalid: {error}"
        ))),
        Err(FrameReadError::InvalidFrame { kind, error }) => Err(incompatible_server(format!(
            "invalid frame kind 0x{:02x} during handshake: {error}",
            kind.wire_kind()
        ))),
    }
}

fn read_control_response(stream: &mut UnixStream) -> Result<ControlOutcome, Failure> {
    match protocol::read_server_frame_with_context(stream) {
        Ok(Some(ServerFrame::ControlResponse(outcome))) => Ok(outcome),
        Ok(Some(frame)) => Err(
            Failure::cannot("reconcile", "moat server environment").cause(Detail::new(format!(
                "unexpected protocol frame kind 0x{:02x}",
                frame.kind().wire_kind()
            ))),
        ),
        Ok(None) => Err(
            Failure::cannot("receive", "moat server control response").cause(Detail::new(
                "moat server closed the connection before responding",
            )),
        ),
        Err(FrameReadError::Framing(error) | FrameReadError::InvalidFrame { error, .. }) => Err(
            protocol_failure("receive", "moat server control response", error),
        ),
    }
}

fn relay_pending_handshakes(listener: &UnixListener, ready: &mut bool) -> Result<(), Failure> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => match nix_moat::startup_handshake::receive(stream) {
                Ok(HandshakeOutcome::State { phrase }) => {
                    print_relayed_launcher_state(&phrase);
                }
                Ok(HandshakeOutcome::Ignored) => {}
                Ok(HandshakeOutcome::Ready) => *ready = true,
                Ok(HandshakeOutcome::Invalid { reason }) => {
                    return Err(Failure::cannot(
                        "verify",
                        format!(
                            "server-start handshake from socket {}",
                            quote(STARTUP_SOCKET_PATH)
                        ),
                    )
                    .cause(Detail::new(reason)));
                }
                Err(nix_moat::startup_handshake::ReceiveError::ConfigureTimeout(error)) => {
                    return Err(startup_socket_failure("prepare").cause(error));
                }
                Err(nix_moat::startup_handshake::ReceiveError::Read(error)) => {
                    return Err(Failure::cannot(
                        "read",
                        format!(
                            "server-start handshake from socket {}",
                            quote(STARTUP_SOCKET_PATH)
                        ),
                    )
                    .cause(error));
                }
            },
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(startup_socket_failure("accept").cause(error)),
        }
    }
}

fn incompatible_server(cause: String) -> Failure {
    Failure::cannot("reconcile", format!("moat server {}", quote(SOCKET_PATH)))
        .cause(Detail::new(cause))
        .hint("perform manual teardown to update the moat server")
}

fn refresh_failure(message: String) -> Failure {
    let failure = Failure::cannot("refresh", "moat server environment");
    match message.split_once('\n') {
        Some((cause, stderr)) => failure
            .cause(Detail::new(cause))
            .stderr(format!("{stderr}\n")),
        None => failure.cause(Detail::new(message)),
    }
}

fn protocol_failure(action: &str, object: &str, error: ProtocolError) -> Failure {
    Failure::cannot(action, object.to_owned()).cause(error)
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

fn run_tool(program: &str, arguments: &[&OsStr]) -> io::Result<Output> {
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
}

fn print_assignments(identity: &ProjectIdentity, config: &Config) -> Result<(), Failure> {
    let process_path = env::var_os("PATH");
    let host_path = compute_host_path(
        &config.host_bin_paths,
        identity.project_root(),
        process_path.as_deref(),
    );
    let mut output = identity.render_shell_exports();
    output.extend_from_slice(&render_path_export(&host_path));

    write_stdout(&output, "exported assignments")
}
