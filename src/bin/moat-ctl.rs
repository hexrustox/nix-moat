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
    Detail, Failure, MOAT_DIR,
    command_wrappers::{generate as generate_command_wrappers, render_shell_export},
    ctl_config::{CTL_CONFIG_ENV, CommandWrapper, CtlConfig},
    ensure_gitignore, ensure_moat_dir,
    exit::exit_code_from_status,
    fingerprint::Fingerprint,
    launcher_config::{LAUNCHER_CONFIG_ENV, LauncherConfig},
    moat_dev_shell_fingerprint::MoatDevShellFingerprint,
    podman,
    project_identity::{
        CONTAINER_ENV, ContainerName, ManagementTarget, PROJECT_ROOT_ENV, ProjectIdentity,
        RootRequirement, resolve_management, resolve_management_identity, resolve_shell_hook,
    },
    quote, server_start_wait, spawn_failure,
    startup_handshake::{
        STARTUP_HANDSHAKE_LABEL, STARTUP_HANDSHAKE_VERSION, startup_socket_failure,
    },
    take_env_var,
    watch_files::WatchFiles,
};

const LAUNCHER_PATH: &str = "/bin/moat-launcher";
const MOAT_DEV_SHELL_FINGERPRINT_LABEL: &str = "nix-moat.moat-devshell-fingerprint";
const OPTIONS_FINGERPRINT_LABEL: &str = "nix-moat.options-fingerprint";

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
    /// Ensure the moat container is current and running and print project identity exports
    ShellHook,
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
    podman_create_options: Vec<OsString>,
    moat_client_path: String,
    command_wrappers: Vec<CommandWrapper>,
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

/// Raw environment values consumed once at process startup.
///
/// The snapshot reads and removes every consumed environment variable before
/// dispatch or validation so child processes never inherit them. Values stay
/// unvalidated until configuration parsing or identity resolution.
#[derive(Debug)]
struct InvocationEnv {
    ctl_config: Option<OsString>,
    project_root: Option<OsString>,
    container: Option<OsString>,
}

impl InvocationEnv {
    fn capture() -> Self {
        Self {
            ctl_config: take_env_var(CTL_CONFIG_ENV),
            project_root: take_env_var(PROJECT_ROOT_ENV),
            container: take_env_var(CONTAINER_ENV),
        }
    }
}

fn main() -> ExitCode {
    // Capture and discharge all consumed environment variables once at entry,
    // before CLI parsing, any subcommand work, configuration validation, or
    // child process, so no child inherits them. Validation happens later
    // during configuration parsing and identity resolution.
    let invocation_env = InvocationEnv::capture();
    let cli = Cli::parse();
    match cli.command {
        CliCommand::ShellHook => finish_command(run_host_devshell(invocation_env)),
        CliCommand::Start => finish_command(run_start(&invocation_env)),
        CliCommand::Status => finish_command(run_status(&invocation_env)),
        CliCommand::Stop => finish_command(run_stop(&invocation_env)),
        CliCommand::Restart => finish_command(run_restart(&invocation_env)),
        CliCommand::Log(args) => match run_log(&invocation_env, &args) {
            Ok(status) => exit_code_from_status(status),
            Err(failure) => render_failure(&failure),
        },
        CliCommand::Teardown => finish_command(run_teardown(&invocation_env)),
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

fn resolve_management_target(invocation_env: &InvocationEnv) -> Result<ManagementTarget, Failure> {
    resolve_management(
        invocation_env.project_root.as_deref(),
        invocation_env.container.as_deref(),
        RootRequirement::NotRequired,
        env::current_dir,
    )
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

fn run_log(invocation_env: &InvocationEnv, args: &LogArgs) -> Result<ExitStatus, Failure> {
    let target = resolve_management_target(invocation_env)?;
    podman::logs(
        target.container().as_str(),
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

fn run_stop(invocation_env: &InvocationEnv) -> Result<(), Failure> {
    let target = resolve_management_target(invocation_env)?;
    match inspect_management_container(target.container())? {
        ManagementContainerState::Absent | ManagementContainerState::Stopped => Ok(()),
        ManagementContainerState::Running => stop_management_container(target.container()),
    }
}

fn run_teardown(invocation_env: &InvocationEnv) -> Result<(), Failure> {
    let target = resolve_management_target(invocation_env)?;
    match inspect_management_container(target.container())? {
        ManagementContainerState::Absent => Ok(()),
        ManagementContainerState::Stopped => remove_management_container(target.container()),
        ManagementContainerState::Running => {
            stop_management_container(target.container())?;
            remove_management_container(target.container())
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

fn run_host_devshell(invocation_env: InvocationEnv) -> Result<(), Failure> {
    // Host-devshell resolution ignores inherited identity overrides; the
    // startup snapshot discharged them so child processes never inherit them.
    let InvocationEnv {
        ctl_config,
        project_root: _inherited_project_root,
        container: _inherited_container,
    } = invocation_env;
    let config = load_lifecycle_config(ctl_config.as_deref())?;
    let identity = resolve_shell_hook(env::current_dir)?;
    ensure_prepared_container(&config, identity.project_root(), identity.container())?;
    let wrapper_dir = generate_command_wrappers(
        identity.project_root(),
        identity.container().as_str(),
        &config.moat_client_path,
        &config.command_wrappers,
    )?;
    print_assignments(&identity, wrapper_dir.as_deref())
}

fn resolve_required_identity(invocation_env: &InvocationEnv) -> Result<ProjectIdentity, Failure> {
    resolve_management_identity(
        invocation_env.project_root.as_deref(),
        invocation_env.container.as_deref(),
        env::current_dir,
    )
}

fn run_start(invocation_env: &InvocationEnv) -> Result<(), Failure> {
    let config = load_lifecycle_config(invocation_env.ctl_config.as_deref())?;
    let identity = resolve_required_identity(invocation_env)?;
    ensure_prepared_container(&config, identity.project_root(), identity.container())
}

fn run_restart(invocation_env: &InvocationEnv) -> Result<(), Failure> {
    let config = load_lifecycle_config(invocation_env.ctl_config.as_deref())?;
    let identity = resolve_required_identity(invocation_env)?;
    let prepared = prepare_container(&config, identity.project_root())?;
    restart_container(
        &config,
        identity.project_root(),
        identity.container(),
        &prepared,
    )
}

fn run_status(invocation_env: &InvocationEnv) -> Result<(), Failure> {
    let config = load_lifecycle_config(invocation_env.ctl_config.as_deref())?;
    let identity = resolve_required_identity(invocation_env)?;
    let fingerprints = compute_fingerprints(&config, identity.project_root())?;
    let container = identity.container();
    let state = inspect_management_container(container)?;
    let freshness = match state {
        ManagementContainerState::Absent => None,
        ManagementContainerState::Stopped | ManagementContainerState::Running => {
            Some(if container_is_current(container, &fingerprints)? {
                "current"
            } else {
                "stale"
            })
        }
    };
    let mut output = String::new();
    let _ = writeln!(
        output,
        "project_root: {}",
        identity.project_root().display()
    );
    let _ = writeln!(output, "container: {container}");
    let _ = writeln!(output, "state: {}", state.as_str());
    if let Some(freshness) = freshness {
        let _ = writeln!(output, "freshness: {freshness}");
    }
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(output.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|error| Failure::cannot("write", "status output").cause(error))
}

fn load_lifecycle_config(ctl_config: Option<&OsStr>) -> Result<Config, Failure> {
    let config = parse_config(ctl_config)?;
    validate_podman_create_options(&config.podman_create_options)?;
    Ok(config)
}

fn compute_fingerprints(config: &Config, root: &Path) -> Result<Fingerprints, Failure> {
    let watch_files = WatchFiles::new(&config.watch_files)?;
    Ok(Fingerprints {
        moat_dev_shell_fingerprint: watch_files.fingerprint(root, &config.moat_dev_shell_name)?,
        options: podman_create_options_fingerprint(&config.podman_create_options)?,
    })
}

struct PreparedContainer {
    fingerprints: Fingerprints,
    launcher_config: LauncherConfig,
}

fn prepare_container(config: &Config, root: &Path) -> Result<PreparedContainer, Failure> {
    let fingerprints = compute_fingerprints(config, root)?;
    let launcher_config = build_launcher_config(
        &config.moat_dev_shell_name,
        &config.watch_files,
        &fingerprints.moat_dev_shell_fingerprint,
    )?;
    Ok(PreparedContainer {
        fingerprints,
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

fn parse_config(value: Option<&OsStr>) -> Result<Config, Failure> {
    let value = value.ok_or_else(|| {
        Failure::invalid(format!("environment variable {CTL_CONFIG_ENV}"))
            .cause(Detail::new("value is not set"))
            .hint("enter the host devshell")
    })?;
    let config = CtlConfig::parse(value.as_bytes())
        .map_err(|failure| failure.hint("enter the host devshell"))?;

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
        moat_client_path: config.moat_client_path().to_owned(),
        command_wrappers: config.command_wrappers().to_vec(),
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

#[derive(Clone, Copy)]
struct LifecycleDecision {
    stop_running_first: bool,
    action: LifecycleAction,
}

impl LifecycleDecision {
    fn handshake(self) -> HandshakeMode {
        self.action.handshake()
    }
}

#[derive(Clone, Copy)]
enum LifecycleAction {
    Create,
    Recreate { running: bool },
    Start { handshake: HandshakeMode },
    NoAction,
}

impl LifecycleAction {
    fn handshake(self) -> HandshakeMode {
        match self {
            Self::Create | Self::Recreate { .. } => HandshakeMode::Required,
            Self::Start { handshake } => handshake,
            Self::NoAction => HandshakeMode::None,
        }
    }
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
    let decision = decide_lifecycle(container, &prepared.fingerprints)?;
    run_lifecycle(config, root, container, prepared, decision)
}

fn restart_container(
    config: &Config,
    root: &Path,
    container: &ContainerName,
    prepared: &PreparedContainer,
) -> Result<(), Failure> {
    let decision = decide_restart_lifecycle(container, &prepared.fingerprints)?;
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
        fingerprints: &prepared.fingerprints,
        launcher_config: &prepared.launcher_config,
    }
    .run(decision)
}

fn decide_lifecycle(
    container: &ContainerName,
    fingerprints: &Fingerprints,
) -> Result<LifecycleDecision, Failure> {
    match inspect_management_container(container)? {
        ManagementContainerState::Absent => Ok(LifecycleDecision {
            stop_running_first: false,
            action: LifecycleAction::Create,
        }),
        ManagementContainerState::Stopped => Ok(LifecycleDecision {
            stop_running_first: false,
            action: decide_existing_container(container, fingerprints, false)?,
        }),
        ManagementContainerState::Running => Ok(LifecycleDecision {
            stop_running_first: false,
            action: decide_existing_container(container, fingerprints, true)?,
        }),
    }
}

fn decide_restart_lifecycle(
    container: &ContainerName,
    fingerprints: &Fingerprints,
) -> Result<LifecycleDecision, Failure> {
    match inspect_management_container(container)? {
        ManagementContainerState::Absent => Ok(LifecycleDecision {
            stop_running_first: false,
            action: LifecycleAction::Create,
        }),
        ManagementContainerState::Stopped => Ok(LifecycleDecision {
            stop_running_first: false,
            action: decide_existing_container(container, fingerprints, false)?,
        }),
        ManagementContainerState::Running => Ok(LifecycleDecision {
            stop_running_first: true,
            action: decide_existing_container(container, fingerprints, false)?,
        }),
    }
}

fn decide_existing_container(
    container: &ContainerName,
    fingerprints: &Fingerprints,
    running: bool,
) -> Result<LifecycleAction, Failure> {
    if !container_is_current(container, fingerprints)? {
        return Ok(LifecycleAction::Recreate { running });
    }
    if running {
        return Ok(LifecycleAction::NoAction);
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
    fingerprints: &Fingerprints,
) -> Result<bool, Failure> {
    match &fingerprints.moat_dev_shell_fingerprint {
        MoatDevShellFingerprint::Empty => Ok(false),
        MoatDevShellFingerprint::Active(moat_dev_shell_fingerprint) => {
            let current_moat_dev_shell_fingerprint =
                inspect_label(container, MOAT_DEV_SHELL_FINGERPRINT_LABEL)?;
            let current_options = inspect_label(container, OPTIONS_FINGERPRINT_LABEL)?;
            Ok(
                current_moat_dev_shell_fingerprint.as_deref() == Some(moat_dev_shell_fingerprint)
                    && current_options.as_deref() == Some(fingerprints.options.as_str()),
            )
        }
    }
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
    fingerprints: &'a Fingerprints,
    launcher_config: &'a LauncherConfig,
}

impl StartTransaction<'_> {
    fn run(&self, decision: LifecycleDecision) -> Result<(), Failure> {
        let startup = match decision.handshake() {
            HandshakeMode::Required => Some(StartupSocket::acquire(self.root)?),
            HandshakeMode::None => None,
        };
        if decision.stop_running_first {
            stop_management_container(self.container)?;
        }

        match decision.action {
            LifecycleAction::NoAction => Ok(()),
            LifecycleAction::Create => self.mutate_and_wait(
                &format!("creating moat container {}", quote(self.container)),
                startup.as_ref(),
                || self.create(),
            ),
            LifecycleAction::Recreate { running } => self.mutate_and_wait(
                &format!("recreating moat container {}", quote(self.container)),
                startup.as_ref(),
                || self.recreate(running),
            ),
            LifecycleAction::Start { .. } => self.mutate_and_wait(
                &format!("starting moat container {}", quote(self.container)),
                startup.as_ref(),
                || self.start_existing(),
            ),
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

        let mut labels = Vec::new();
        if let MoatDevShellFingerprint::Active(fingerprint) =
            &self.fingerprints.moat_dev_shell_fingerprint
        {
            labels.push((
                MOAT_DEV_SHELL_FINGERPRINT_LABEL.to_owned(),
                fingerprint.clone(),
            ));
        }
        labels.push((
            OPTIONS_FINGERPRINT_LABEL.to_owned(),
            self.fingerprints.options.clone(),
        ));
        labels.push((
            STARTUP_HANDSHAKE_LABEL.to_owned(),
            STARTUP_HANDSHAKE_VERSION.to_owned(),
        ));
        let environment = vec![(
            LAUNCHER_CONFIG_ENV.to_owned(),
            self.launcher_config.to_json()?,
        )];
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

fn print_assignments(
    identity: &ProjectIdentity,
    wrapper_dir: Option<&Path>,
) -> Result<(), Failure> {
    let mut output = identity.render_shell_exports();
    if let Some(wrapper_dir) = wrapper_dir {
        output.extend_from_slice(&render_shell_export(wrapper_dir));
    }

    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&output)
        .and_then(|()| stdout.flush())
        .map_err(|error| Failure::cannot("write", "exported assignments").cause(error))
}
