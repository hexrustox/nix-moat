//! Test support harness for the compiled `moat-ctl` black-box lifecycle tests.

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::common::{
    SERVER_READY_FRAME, STARTUP_HANDSHAKE_LABEL, STARTUP_HANDSHAKE_VERSION, STARTUP_SOCKET_PATH,
    launcher_config_json_with_devshell_name, sha256_hex,
};
use crate::support::logged_tool::LoggedTool;
use crate::support::polling::{wait_until, wait_until_default};
use crate::support::process::DEFAULT_TIMEOUT;
use crate::support::workspace::{
    PreparedCommand, Workspace as SharedWorkspace, find_program_on_path,
};

const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub(crate) const MOAT_CTL_BIN: &str = env!("CARGO_BIN_EXE_moat-ctl");
pub(crate) const IMAGE_REF: &str = "nix-moat:test-image";
pub(crate) const IMAGE_PATH: &str = "/nix/store/11111111111111111111111111111111-nix-moat-image";
pub(crate) const IMAGE_DRV: &str = "/nix/store/22222222222222222222222222222222-nix-moat-image.drv";
pub(crate) const MOAT_CLIENT_PATH: &str =
    "/nix/store/33333333333333333333333333333333-nix-moat/bin/moat";
pub(crate) const COMMAND_WRAPPER_DIR_ENV: &str = "NIX_MOAT_COMMAND_WRAPPER_DIR";
pub(crate) const MOAT_DEV_SHELL_FINGERPRINT_LABEL: &str = "nix-moat.moat-devshell-fingerprint";
pub(crate) const OPTIONS_FINGERPRINT_LABEL: &str = "nix-moat.options-fingerprint";
pub(crate) const EMPTY_MOAT_DEV_SHELL_FINGERPRINT: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
pub(crate) const EMPTY_OPTIONS_FINGERPRINT: &str =
    "df3f619804a92fdb4057192dc43dd748ea778adc52bc498ce80524c014b81119";

pub(crate) fn launcher_config_json(fingerprint: Option<&str>, watch_files: &[&str]) -> String {
    launcher_config_json_with_devshell_name("moat", fingerprint, watch_files)
}

pub(crate) struct ArmedResponder {
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<()>,
}

pub(crate) struct Workspace {
    pub(crate) state_dir: PathBuf,
    podman: LoggedTool,
    nix_store: LoggedTool,
    podman_env_log: PathBuf,
    nix_store_env_log: PathBuf,
    held_connections: Arc<Mutex<Vec<UnixStream>>>,
    responder_threads: RefCell<Vec<ArmedResponder>>,
    shared: SharedWorkspace,
}

impl Workspace {
    pub(crate) fn new() -> Self {
        let shared = SharedWorkspace::new();
        let root = shared.root().to_path_buf();
        let state_dir = root.join("podman-state");
        fs::create_dir(&state_dir).expect("podman state directory should be writable");
        let podman_env_log = root.join("podman-env.log");
        let nix_store_env_log = root.join("nix-store-env.log");
        for path in [&podman_env_log, &nix_store_env_log] {
            fs::write(path, "").expect("test env log should be creatable");
        }
        shared.register_command_env("FAKE_PODMAN_STATE", &state_dir);
        shared.register_command_env("FAKE_PODMAN_ENV_LOG", &podman_env_log);
        shared.register_command_env("FAKE_NIX_STORE_ENV_LOG", &nix_store_env_log);
        let shell = find_program_on_path("sh")
            .unwrap_or_else(|| panic!("test environment should provide sh on PATH"));
        let podman = LoggedTool::install(&shared, "podman", &shell, FAKE_PODMAN_SCRIPT);
        let nix_store = LoggedTool::install(&shared, "nix-store", &shell, fake_nix_store_script());
        Self {
            state_dir,
            podman,
            nix_store,
            podman_env_log,
            nix_store_env_log,
            held_connections: Arc::new(Mutex::new(Vec::new())),
            responder_threads: RefCell::new(Vec::new()),
            shared,
        }
    }

    pub(crate) fn root(&self) -> &Path {
        self.shared.root()
    }

    pub(crate) fn create_project(&self, name: &str) -> PathBuf {
        let project = self.shared.create_project(name);
        fs::write(project.join("flake.nix"), "{}\n")
            .unwrap_or_else(|error| panic!("flake.nix in {project:?} should be writable: {error}"));
        project
    }

    pub(crate) fn command(&self, cwd: &Path) -> PreparedCommand<'_> {
        self.command_with_config(cwd, IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[])
    }

    pub(crate) fn command_with_config(
        &self,
        cwd: &Path,
        image_ref: &str,
        image_path: &str,
        image_drv: &str,
        watch_files: &[&str],
        podman_create_options: &[&str],
    ) -> PreparedCommand<'_> {
        self.command_with_config_json(
            "shell-hook",
            cwd,
            ctl_config_json(
                image_ref,
                image_path,
                image_drv,
                watch_files,
                podman_create_options,
            ),
        )
    }

    pub(crate) fn command_for(
        &self,
        subcommand: &str,
        cwd: &Path,
        watch_files: &[&str],
    ) -> PreparedCommand<'_> {
        self.command_with_config_json(
            subcommand,
            cwd,
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, watch_files, &[]),
        )
    }

    fn command_with_config_json(
        &self,
        subcommand: &str,
        cwd: &Path,
        config: String,
    ) -> PreparedCommand<'_> {
        self.base_command(cwd)
            .arg(subcommand)
            .env("NIX_MOAT_CTL_CONFIG", config)
    }

    pub(crate) fn command_with_wrappers(
        &self,
        cwd: &Path,
        moat_client_path: &str,
        command_wrappers: &serde_json::Value,
    ) -> PreparedCommand<'_> {
        self.command_with_watch_files_and_wrappers(cwd, &[], moat_client_path, command_wrappers)
    }

    pub(crate) fn command_with_watch_files_and_wrappers(
        &self,
        cwd: &Path,
        watch_files: &[&str],
        moat_client_path: &str,
        command_wrappers: &serde_json::Value,
    ) -> PreparedCommand<'_> {
        self.command_with_config_json(
            "shell-hook",
            cwd,
            ctl_config_json_with_wrappers(
                "moat",
                IMAGE_REF,
                IMAGE_PATH,
                IMAGE_DRV,
                watch_files,
                &[],
                moat_client_path,
                command_wrappers,
            ),
        )
    }

    pub(crate) fn command_with_moat_devshell_name(
        &self,
        cwd: &Path,
        moat_dev_shell_name: &str,
    ) -> PreparedCommand<'_> {
        self.command_with_moat_devshell_name_and_watch_files(cwd, moat_dev_shell_name, &[])
    }

    pub(crate) fn command_with_moat_devshell_name_and_watch_files(
        &self,
        cwd: &Path,
        moat_dev_shell_name: &str,
        watch_files: &[&str],
    ) -> PreparedCommand<'_> {
        self.command_with_config_json(
            "shell-hook",
            cwd,
            ctl_config_json_with_name(
                moat_dev_shell_name,
                IMAGE_REF,
                IMAGE_PATH,
                IMAGE_DRV,
                watch_files,
                &[],
            ),
        )
    }

    pub(crate) fn base_command(&self, cwd: &Path) -> PreparedCommand<'_> {
        self.base_command_with_program(Path::new(MOAT_CTL_BIN), cwd)
    }

    pub(crate) fn base_command_with_program(
        &self,
        program: &Path,
        cwd: &Path,
    ) -> PreparedCommand<'_> {
        self.shared.prepare_command(program, cwd)
    }

    pub(crate) fn command_with_watch_files(
        &self,
        cwd: &Path,
        watch_files: &[&str],
    ) -> PreparedCommand<'_> {
        self.command_with_config(cwd, IMAGE_REF, IMAGE_PATH, IMAGE_DRV, watch_files, &[])
    }

    pub(crate) fn command_with_podman_create_options(
        &self,
        cwd: &Path,
        options: &[&str],
    ) -> PreparedCommand<'_> {
        self.command_with_config(cwd, IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], options)
    }

    pub(crate) fn command_with_watch_files_and_options(
        &self,
        cwd: &Path,
        watch_files: &[&str],
        options: &[&str],
    ) -> PreparedCommand<'_> {
        self.command_with_config(cwd, IMAGE_REF, IMAGE_PATH, IMAGE_DRV, watch_files, options)
    }

    pub(crate) fn clear_logs(&self) {
        self.podman.clear();
        self.nix_store.clear();
        for path in [&self.podman_env_log, &self.nix_store_env_log] {
            fs::write(path, "").expect("test env log should be truncatable");
        }
    }

    pub(crate) fn remove_tool(&self, name: &str) {
        let path = self.shared.bin_dir().join(name);
        fs::remove_file(&path)
            .unwrap_or_else(|error| panic!("tool script {path:?} should be removable: {error}"));
    }

    pub(crate) fn podman_calls(&self) -> Vec<Vec<String>> {
        self.podman.calls()
    }
    /// Returns Podman calls in order, excluding concurrent `podman wait`
    /// monitoring. Lifecycle assertions that do not exercise wait behavior use
    /// this so an immediately-completed readiness race cannot make the wait
    /// child's log line timing-dependent.
    pub(crate) fn podman_lifecycle_calls(&self) -> Vec<Vec<String>> {
        self.podman_calls()
            .into_iter()
            .filter(|call| call.first().map(String::as_str) != Some("wait"))
            .collect()
    }

    pub(crate) fn container_wait_pid(&self, name: &str) -> Option<u32> {
        fs::read_to_string(self.state_dir.join(name).join("wait.pid"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
    }

    pub(crate) fn wait_for_container_wait(&self, name: &str, context: &str) -> u32 {
        let wait_context = format!(
            "{context}: input: fake podman wait for container {name}; expected: wait.pid recorded"
        );
        wait_until_default(POLL_INTERVAL, &wait_context, || {
            self.container_wait_pid(name)
                .ok_or_else(|| "wait.pid not recorded".to_owned())
        })
    }

    pub(crate) fn nix_store_calls(&self) -> Vec<Vec<String>> {
        self.nix_store.calls()
    }

    pub(crate) fn assert_children_did_not_inherit_consumed_environment(&self, context: &str) {
        Self::assert_tool_did_not_inherit_consumed_environment(
            "podman",
            &self.podman_env_log,
            context,
        );
        Self::assert_tool_did_not_inherit_consumed_environment(
            "nix-store",
            &self.nix_store_env_log,
            context,
        );
    }

    pub(crate) fn assert_podman_did_not_inherit_consumed_environment(&self, context: &str) {
        Self::assert_tool_did_not_inherit_consumed_environment(
            "podman",
            &self.podman_env_log,
            context,
        );
    }

    fn assert_tool_did_not_inherit_consumed_environment(process: &str, path: &Path, context: &str) {
        let contents = fs::read_to_string(path).unwrap_or_else(|error| {
            panic!("{context}: {process} env log should be readable: {error}")
        });
        assert!(
            !contents.is_empty(),
            "{context}: {process} should have been invoked and recorded its environment"
        );
        for line in contents.lines() {
            assert_eq!(
                line, "ctl-config=<unset> project-root=<unset> container=<unset>",
                "{context}: {process} must not inherit any consumed environment variable; actual log: {contents:?}"
            );
        }
    }

    pub(crate) fn set_container_running(&self, name: &str, running: bool) {
        let container = self.state_dir.join(name);
        fs::create_dir_all(&container).expect("fake container directory should be creatable");
        let value = if running { "true\n" } else { "false\n" };
        fs::write(container.join("running"), value).expect("fake running state should be writable");
    }

    /// Returns the host path backing a fake container store path used by fake
    /// `podman exec` package `bin` inspection.
    pub(crate) fn fake_package_store_dir(&self, store_path: &str) -> PathBuf {
        self.state_dir
            .join("fake-store")
            .join(store_path.trim_start_matches('/'))
    }

    /// Creates a fake package store directory without a `bin` directory.
    pub(crate) fn create_fake_package_store(&self, store_path: &str) -> PathBuf {
        let directory = self.fake_package_store_dir(store_path);
        fs::create_dir_all(&directory).unwrap_or_else(|error| {
            panic!("fake package store directory {directory:?} should be creatable: {error}")
        });
        directory
    }

    /// Creates a fake package store directory with a `bin` directory and
    /// returns the `bin` path.
    pub(crate) fn create_fake_package_bin(&self, store_path: &str) -> PathBuf {
        let bin = self.fake_package_store_dir(store_path).join("bin");
        fs::create_dir_all(&bin).unwrap_or_else(|error| {
            panic!("fake package bin directory {bin:?} should be creatable: {error}")
        });
        bin
    }

    pub(crate) fn set_container_label_for(&self, name: &str, label: &str, value: &str) {
        let container = self.state_dir.join(name);
        fs::create_dir_all(&container).expect("fake container directory should be creatable");
        fs::write(
            container.join(format!("label.{label}")),
            format!("{value}\n"),
        )
        .expect("fake label state should be writable");
    }

    pub(crate) fn set_container_label(&self, name: &str, value: &str) {
        self.set_container_label_for(name, MOAT_DEV_SHELL_FINGERPRINT_LABEL, value);
    }

    pub(crate) fn set_options_fingerprint(&self, name: &str, value: &str) {
        self.set_container_label_for(name, OPTIONS_FINGERPRINT_LABEL, value);
    }

    pub(crate) fn set_current_container(
        &self,
        name: &str,
        running: bool,
        moat_dev_shell_fingerprint: &str,
    ) {
        self.set_running_with_labels(
            name,
            running,
            moat_dev_shell_fingerprint,
            EMPTY_OPTIONS_FINGERPRINT,
        );
    }

    pub(crate) fn set_running_with_labels(
        &self,
        name: &str,
        running: bool,
        moat_dev_shell_fingerprint: &str,
        options_fingerprint: &str,
    ) {
        self.set_container_running(name, running);
        self.set_container_label(name, moat_dev_shell_fingerprint);
        self.set_options_fingerprint(name, options_fingerprint);
    }

    pub(crate) fn container_label(&self, name: &str) -> Option<String> {
        self.container_label_for(name, MOAT_DEV_SHELL_FINGERPRINT_LABEL)
    }

    pub(crate) fn container_options_fingerprint(&self, name: &str) -> Option<String> {
        self.container_label_for(name, OPTIONS_FINGERPRINT_LABEL)
    }

    pub(crate) fn container_label_for(&self, name: &str, label: &str) -> Option<String> {
        fs::read_to_string(self.state_dir.join(name).join(format!("label.{label}")))
            .ok()
            .map(|value| value.trim().to_owned())
    }

    pub(crate) fn container_env(&self, name: &str, key: &str) -> Option<String> {
        fs::read_to_string(self.state_dir.join(name).join(format!("env.{key}")))
            .ok()
            .map(|value| value.strip_suffix('\n').unwrap_or(&value).to_owned())
    }

    pub(crate) fn container_running(&self, name: &str) -> bool {
        let path = self.state_dir.join(name).join("running");
        fs::read_to_string(path).expect("fake running state should be readable") == "true\n"
    }

    pub(crate) fn container_exists(&self, name: &str) -> bool {
        self.state_dir.join(name).is_dir()
    }

    /// Arms a background responder that sends readiness for the next startup
    /// handshake session under `project` and then exits.
    pub(crate) fn arm_ready_once(&self, project: &Path) {
        self.arm_reactions(project, vec![HandshakeReaction::Ready]);
    }

    /// Arms a background responder that executes `reactions` in order. Each
    /// reaction opens its own connection to the startup socket. Reactions that
    /// complete a handshake wait for a fresh socket session before the next
    /// reaction, allowing queued responses across consecutive `moat-ctl` runs.
    pub(crate) fn arm_reactions(
        &self,
        project: &Path,
        reactions: impl IntoIterator<Item = HandshakeReaction>,
    ) {
        self.reap_finished_responders();
        let reactions: Vec<HandshakeReaction> = reactions.into_iter().collect();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let held_connections = Arc::clone(&self.held_connections);
        let project = project.to_path_buf();
        let context = format!("startup handshake responder for {}", project.display());
        let handle = thread::spawn(move || {
            run_handshake_plan(
                &project,
                reactions,
                &worker_stop,
                &held_connections,
                &context,
            );
        });
        self.responder_threads
            .borrow_mut()
            .push(ArmedResponder { stop, handle });
    }

    /// Performs one scripted reaction synchronously against the current
    /// startup socket, for tests that step through ordering-sensitive scenarios
    /// while observing process state.
    pub(crate) fn step_handshake(
        &self,
        project: &Path,
        reaction: HandshakeReaction,
        context: &str,
    ) {
        let stop = AtomicBool::new(false);
        let (stream, _identity) = connect_for_reaction(project, None, &stop, context)
            .unwrap_or_else(|| panic!("{context}: startup handshake responder stopped"));
        apply_reaction(stream, reaction, &self.held_connections, context);
    }

    pub(crate) fn reap_finished_responders(&self) {
        let mut responder_threads = self.responder_threads.borrow_mut();
        let mut index = 0;
        while index < responder_threads.len() {
            if responder_threads[index].handle.is_finished() {
                let responder = responder_threads.swap_remove(index);
                let _ = responder.handle.join();
            } else {
                index += 1;
            }
        }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        for responder in self.responder_threads.borrow_mut().drain(..) {
            responder.stop.store(true, Ordering::Relaxed);
            let _ = responder.handle.join();
        }
        if let Ok(mut held_connections) = self.held_connections.lock() {
            held_connections.clear();
        }
    }
}

/// A scripted startup handshake reaction, performed over a fresh connection to
/// the project's startup socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HandshakeReaction {
    /// Connect and close without sending bytes, producing a clean EOF probe.
    IgnoreProbe,
    /// Connect and keep the connection open without sending bytes.
    HoldSilent,
    /// Send the test-owned readiness frame and close the connection.
    Ready,
    /// Send arbitrary wire bytes and close the connection.
    Send(Vec<u8>),
    /// Send arbitrary wire bytes (possibly none) and keep the connection open.
    SendAndHold(Vec<u8>),
}

impl HandshakeReaction {
    pub(crate) fn send(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Send(bytes.into())
    }

    pub(crate) fn send_and_hold(bytes: impl Into<Vec<u8>>) -> Self {
        Self::SendAndHold(bytes.into())
    }

    pub(crate) fn ends_session(&self) -> bool {
        match self {
            Self::IgnoreProbe | Self::HoldSilent => false,
            Self::Ready => true,
            Self::Send(bytes) | Self::SendAndHold(bytes) => !bytes.is_empty(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SocketIdentity {
    dev: u64,
    ino: u64,
}

impl SocketIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

pub(crate) fn run_handshake_plan(
    project: &Path,
    reactions: Vec<HandshakeReaction>,
    stop: &AtomicBool,
    held_connections: &Mutex<Vec<UnixStream>>,
    context: &str,
) {
    let mut previous_session = None;
    for (index, reaction) in reactions.into_iter().enumerate() {
        let reaction_context = format!("{context} reaction {}", index + 1);
        let Some((stream, identity)) =
            connect_for_reaction(project, previous_session.as_ref(), stop, &reaction_context)
        else {
            return;
        };
        let ends_session = reaction.ends_session();
        apply_reaction(stream, reaction, held_connections, &reaction_context);
        if ends_session {
            previous_session = Some(identity);
        }
    }
}

pub(crate) fn connect_for_reaction(
    project: &Path,
    previous_session: Option<&SocketIdentity>,
    stop: &AtomicBool,
    context: &str,
) -> Option<(UnixStream, SocketIdentity)> {
    let socket = project.join(STARTUP_SOCKET_PATH);
    let deadline = Instant::now() + DEFAULT_TIMEOUT;
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        match fs::symlink_metadata(&socket) {
            Ok(metadata) => {
                let identity = SocketIdentity::from_metadata(&metadata);
                if previous_session.is_some_and(|previous| *previous == identity) {
                    // The completed handshake session still owns this socket.
                } else {
                    match connect_startup_socket(project) {
                        Ok(stream) => match fs::symlink_metadata(&socket) {
                            Ok(current_metadata)
                                if SocketIdentity::from_metadata(&current_metadata) == identity =>
                            {
                                return Some((stream, identity));
                            }
                            // The socket was replaced between inspecting and connecting;
                            // discard the connection and retry against the current socket.
                            Ok(_) => {}
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => {
                                panic!(
                                    "{context}: failed to re-inspect startup socket {socket:?}: {error}"
                                );
                            }
                        },
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                            ) =>
                        {
                            // A stale socket or one being replaced; retry.
                        }
                        Err(error) => {
                            panic!(
                                "{context}: failed to connect to startup socket {socket:?}: {error}"
                            );
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                panic!("{context}: failed to inspect startup socket {socket:?}: {error}");
            }
        }
        assert!(
            Instant::now() < deadline,
            "{context}: expected startup handshake socket {socket:?} to become connectable"
        );
        thread::sleep(POLL_INTERVAL);
    }
}

pub(crate) fn connect_startup_socket(project: &Path) -> io::Result<UnixStream> {
    let directory = File::open(project)?;
    let path = format!(
        "/proc/self/fd/{}/{STARTUP_SOCKET_PATH}",
        directory.as_raw_fd()
    );
    UnixStream::connect(path)
}

pub(crate) fn apply_reaction(
    mut stream: UnixStream,
    reaction: HandshakeReaction,
    held_connections: &Mutex<Vec<UnixStream>>,
    context: &str,
) {
    match reaction {
        HandshakeReaction::IgnoreProbe => {}
        HandshakeReaction::HoldSilent => hold_connection(stream, held_connections),
        HandshakeReaction::Ready => {
            write_message(&mut stream, SERVER_READY_FRAME, context, "readiness frame");
        }
        HandshakeReaction::Send(bytes) => {
            write_message(&mut stream, &bytes, context, "startup message");
        }
        HandshakeReaction::SendAndHold(bytes) => {
            if !bytes.is_empty() {
                write_message(&mut stream, &bytes, context, "startup message");
            }
            hold_connection(stream, held_connections);
        }
    }
}

fn write_message(stream: &mut UnixStream, bytes: &[u8], context: &str, description: &str) {
    stream
        .write_all(bytes)
        .unwrap_or_else(|error| panic!("{context}: failed to write {description}: {error}"));
}

pub(crate) fn hold_connection(stream: UnixStream, held_connections: &Mutex<Vec<UnixStream>>) {
    held_connections
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(stream);
}

const FAKE_PODMAN_SCRIPT: &str = r#"
set -u
if [ -n "${FAKE_PODMAN_ENV_LOG:-}" ]; then
  printf 'ctl-config=%s project-root=%s container=%s\n' \
    "${NIX_MOAT_CTL_CONFIG-<unset>}" \
    "${NIX_MOAT_PROJECT_ROOT-<unset>}" \
    "${NIX_MOAT_CONTAINER-<unset>}" >> "$FAKE_PODMAN_ENV_LOG"
fi

fail() {
  if [ -n "${FAKE_PODMAN_FAIL_STDERR+x}" ]; then
    printf '%s' "$FAKE_PODMAN_FAIL_STDERR" >&2
  else
    printf '%s\n' "$1" >&2
  fi
  exit "${FAKE_PODMAN_FAIL_STATUS:-1}"
}

subcommand=$1
shift
case "$subcommand" in
  container)
    if [ "$1" != "exists" ]; then
      fail "unsupported podman container subcommand: $1"
    fi
    if [ -n "${FAKE_PODMAN_EXISTS_STATUS:-}" ]; then
      exit "$FAKE_PODMAN_EXISTS_STATUS"
    fi
    if [ -d "$FAKE_PODMAN_STATE/$2" ]; then
      exit 0
    fi
    exit 1
    ;;
  inspect)
    if [ "${FAKE_PODMAN_FAIL_INSPECT:-0}" = "1" ]; then
      fail "fake podman inspect failure"
    fi
    if [ "$1" != "--format" ]; then
      fail "unexpected inspect args: $*"
    fi
    format=$2
    name=$3
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    case "$format" in
      '{{.State.Running}}')
        read -r running < "$FAKE_PODMAN_STATE/$name/running"
        printf '%s\n' "$running"
        ;;
      '{{index .Config.Labels "nix-moat.moat-devshell-fingerprint"}}')
        label_file="$FAKE_PODMAN_STATE/$name/label.nix-moat.moat-devshell-fingerprint"
        if [ -f "$label_file" ]; then
          cat "$label_file"
        else
          printf '<no value>\n'
        fi
        ;;
      '{{index .Config.Labels "nix-moat.options-fingerprint"}}')
        label_file="$FAKE_PODMAN_STATE/$name/label.nix-moat.options-fingerprint"
        if [ -f "$label_file" ]; then
          cat "$label_file"
        else
          printf '<no value>\n'
        fi
        ;;
      '{{index .Config.Labels "nix-moat.startup-handshake"}}')
        label_file="$FAKE_PODMAN_STATE/$name/label.nix-moat.startup-handshake"
        if [ -f "$label_file" ]; then
          cat "$label_file"
        else
          printf '<no value>\n'
        fi
        ;;
      *)
        fail "unexpected inspect format: $format"
        ;;
    esac
    ;;
  load)
    if [ "${FAKE_PODMAN_FAIL_LOAD:-0}" = "1" ]; then
      fail "fake podman load failure"
    fi
    if [ "$1" != "-i" ]; then
      fail "unexpected load args: $*"
    fi
    ;;
  create)
    if [ "${FAKE_PODMAN_FAIL_CREATE:-0}" = "1" ]; then
      fail "fake podman create failure"
    fi
    name=""
    previous=""
    for arg in "$@"; do
      if [ "$previous" = "--name" ]; then
        name=$arg
      fi
      previous=$arg
    done
    if [ -z "$name" ]; then
      fail "create missing --name"
    fi
    if [ -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "container already exists: $name"
    fi
    mkdir -p "$FAKE_PODMAN_STATE/$name"
    printf 'false\n' > "$FAKE_PODMAN_STATE/$name/running"
    previous=""
    for arg in "$@"; do
      if [ "$previous" = "--label" ]; then
        label_key=${arg%%=*}
        label_value=${arg#*=}
        printf '%s\n' "$label_value" > "$FAKE_PODMAN_STATE/$name/label.$label_key"
      fi
      if [ "$previous" = "--env" ]; then
        env_key=${arg%%=*}
        env_value=${arg#*=}
        printf '%s\n' "$env_value" > "$FAKE_PODMAN_STATE/$name/env.$env_key"
      fi
      previous=$arg
    done
    ;;
  start)
    if [ "${FAKE_PODMAN_FAIL_START:-0}" = "1" ]; then
      fail "fake podman start failure"
    fi
    name=$1
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    printf 'true\n' > "$FAKE_PODMAN_STATE/$name/running"
    if [ "${FAKE_PODMAN_REMOVE_AFTER_START:-0}" = "1" ]; then
      rm -f -- "$0"
    fi
    ;;
  wait)
    if [ "${FAKE_PODMAN_FAIL_WAIT:-0}" = "1" ]; then
      fail "fake podman wait failure"
    fi
    name=$1
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    printf '%s\n' "$$" > "$FAKE_PODMAN_STATE/$name/wait.pid"
    if [ -n "${FAKE_PODMAN_WAIT_CONTAINER_STATUS:-}" ]; then
      printf '%s\n' "$FAKE_PODMAN_WAIT_CONTAINER_STATUS"
      exit 0
    fi
    exec sleep 2147483647
    ;;
  stop)
    if [ "${FAKE_PODMAN_FAIL_STOP:-0}" = "1" ]; then
      fail "fake podman stop failure"
    fi
    name=$1
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    printf 'false\n' > "$FAKE_PODMAN_STATE/$name/running"
    ;;
  logs)
    if [ -n "${FAKE_PODMAN_LOGS_STDOUT+x}" ]; then
      printf '%s' "$FAKE_PODMAN_LOGS_STDOUT"
    fi
    if [ -n "${FAKE_PODMAN_LOGS_STDERR+x}" ]; then
      printf '%s' "$FAKE_PODMAN_LOGS_STDERR" >&2
    fi
    if [ -n "${FAKE_PODMAN_LOGS_SIGNAL:-}" ]; then
      kill "-$FAKE_PODMAN_LOGS_SIGNAL" "$$"
      exit 1
    fi
    if [ "${FAKE_PODMAN_LOGS_READ_STDIN:-0}" = "1" ]; then
      if IFS= read -r stdin_line; then
        printf 'stdin=%s\n' "$stdin_line" >&2
      else
        printf 'stdin=EOF\n' >&2
      fi
    fi
    exit "${FAKE_PODMAN_LOGS_STATUS:-0}"
    ;;
  exec)
    container=$1
    shift
    if [ ! -d "$FAKE_PODMAN_STATE/$container" ]; then
      fail "no such container: $container"
    fi
    read -r running < "$FAKE_PODMAN_STATE/$container/running"
    if [ "$running" != "true" ]; then
      fail "container $container is not running"
    fi
    if [ "$#" -ne 5 ] || [ "$1" != "sh" ] || [ "$2" != "-c" ] || [ "$4" != "moat-inspect" ]; then
      fail "unexpected podman exec args: $*"
    fi
    if [ "${FAKE_PODMAN_FAIL_EXEC:-0}" = "1" ]; then
      fail "fake podman exec failure"
    fi
    script=$3
    store_path=$5
    mapped="$FAKE_PODMAN_STATE/fake-store$store_path"
    exec sh -c "$script" moat-inspect "$mapped"
    ;;
  rm)
    if [ "${FAKE_PODMAN_FAIL_RM:-0}" = "1" ]; then
      fail "fake podman rm failure"
    fi
    name=$1
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    read -r running < "$FAKE_PODMAN_STATE/$name/running"
    if [ "$running" = "true" ]; then
      fail "cannot remove running container: $name"
    fi
    rm -rf "$FAKE_PODMAN_STATE/$name"
    ;;
  *)
    fail "unsupported podman command: $subcommand $*"
    ;;
esac
"#;

fn fake_nix_store_script() -> &'static str {
    r#"
set -u
if [ -n "${FAKE_NIX_STORE_ENV_LOG:-}" ]; then
  printf 'ctl-config=%s project-root=%s container=%s\n' \
    "${NIX_MOAT_CTL_CONFIG-<unset>}" \
    "${NIX_MOAT_PROJECT_ROOT-<unset>}" \
    "${NIX_MOAT_CONTAINER-<unset>}" >> "$FAKE_NIX_STORE_ENV_LOG"
fi

if [ "${FAKE_NIX_STORE_FAIL:-0}" = "1" ]; then
  if [ -n "${FAKE_NIX_STORE_FAIL_STDERR+x}" ]; then
    printf '%s' "$FAKE_NIX_STORE_FAIL_STDERR" >&2
  else
    printf 'fake nix-store failure\n' >&2
  fi
  exit "${FAKE_NIX_STORE_FAIL_STATUS:-1}"
fi

if [ "$1" != "--realise" ]; then
  printf 'unexpected nix-store args: %s\n' "$*" >&2
  exit 1
fi
"#
}

pub(crate) fn string_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

pub(crate) fn wait_for_startup_socket(project: &Path, context: &str) {
    let socket = project.join(STARTUP_SOCKET_PATH);
    let wait_context = format!("{context}: expected startup handshake socket {socket:?} to appear");
    wait_until_default(POLL_INTERVAL, &wait_context, || {
        fs::symlink_metadata(&socket)
            .map(|_| ())
            .map_err(|error| format!("socket {socket:?} metadata error: {error}"))
    });
}

pub(crate) fn wait_for_process_exit(pid: u32, context: &str) {
    let proc_entry = PathBuf::from(format!("/proc/{pid}"));
    let wait_context =
        format!("{context}: input: process {pid}; expected: terminated and reaped within 5s");
    wait_until(Duration::from_secs(5), POLL_INTERVAL, &wait_context, || {
        if proc_entry.exists() {
            Err(format!("/proc/{pid} still exists"))
        } else {
            Ok(())
        }
    });
}

pub(crate) fn expected_state_messages(lines: &[&str]) -> String {
    let mut messages = String::new();
    for line in lines {
        messages.push_str("moat-ctl: ");
        messages.push_str(line);
        messages.push('\n');
    }
    messages
}

pub(crate) fn assert_success_with_stderr(output: &Output, expected_stderr: &str, context: &str) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{context}; expected exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected_stderr,
        "{context}; expected stderr: {expected_stderr:?}; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(crate) fn assert_success_with_states(output: &Output, expected_states: &[&str], context: &str) {
    assert_success_with_stderr(output, &expected_state_messages(expected_states), context);
}

pub(crate) fn assert_success(output: &Output, context: &str) {
    assert_success_with_stderr(output, "", context);
}

pub(crate) fn assert_failure(output: &Output, context: &str) {
    assert_eq!(
        output.status.code(),
        Some(1),
        "{context}; expected exit status 1; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with("moat-ctl: "),
        "{context}; expected stderr prefixed with 'moat-ctl: '; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "{context}; failure must not print assignments to stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

pub(crate) fn assert_stdout_empty(output: &Output, context: &str) {
    assert!(
        output.stdout.is_empty(),
        "{context}; expected empty stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

pub(crate) fn assert_startup_socket_removed(project: &Path, context: &str) {
    let moat_dir = project.join(".nix-moat");
    let expected_socket = project.join(STARTUP_SOCKET_PATH);
    assert!(
        moat_dir.is_dir(),
        "{context}: input: project {project:?}; expected: runtime directory {moat_dir:?} exists; actual: missing"
    );
    assert!(
        !expected_socket.exists(),
        "{context}: input: project {project:?}; expected: startup handshake socket {expected_socket:?} removed after moat-ctl exits; actual: path exists"
    );
    let gitignore = fs::read_to_string(moat_dir.join(".gitignore"))
        .unwrap_or_else(|error| panic!("{context}: expected .nix-moat/.gitignore: {error}"));
    assert!(
        gitignore.lines().any(|line| line == "*"),
        "{context}: expected .nix-moat/.gitignore to contain '*'; actual: {gitignore:?}"
    );
}

pub(crate) fn expected_options_fingerprint(options: &[&str]) -> String {
    let mut data = Vec::new();
    let count = u32::try_from(options.len()).expect("test option count should fit in u32");
    data.extend_from_slice(&count.to_le_bytes());
    for option in options {
        let option_bytes = option.as_bytes();
        data.extend_from_slice(
            &u32::try_from(option_bytes.len())
                .expect("test option should fit in u32")
                .to_le_bytes(),
        );
        data.extend_from_slice(option_bytes);
    }
    sha256_hex(&data)
}

pub(crate) fn project_id(project: &Path) -> String {
    let digest = sha256_hex(project.as_os_str().as_bytes());
    digest[..12].to_owned()
}

pub(crate) fn expected_container_name(basename: &str, project: &Path) -> String {
    format!("nix-moat-{basename}-{}", project_id(project))
}

pub(crate) fn expected_stdout(project: &Path, container: &str) -> String {
    format!(
        "export NIX_MOAT_PROJECT_ROOT='{}'\nexport NIX_MOAT_CONTAINER='{container}'\n",
        project.display()
    )
}

pub(crate) fn shell_quote(value: &str) -> String {
    String::from_utf8(nix_moat::shell_quote(value.as_bytes()))
        .expect("shell quoting a UTF-8 string should remain UTF-8")
}

pub(crate) fn expected_stdout_with_wrapper_dir(
    project: &Path,
    container: &str,
    wrapper_dir: &Path,
) -> String {
    format!(
        "{}export {COMMAND_WRAPPER_DIR_ENV}={}\n",
        expected_stdout(project, container),
        shell_quote(&wrapper_dir.to_string_lossy()),
    )
}

pub(crate) fn expected_create_call(
    project: &Path,
    container: &str,
    options: &[&str],
    options_fingerprint: &str,
) -> Vec<String> {
    expected_create_call_with_watch_files(
        project,
        container,
        None,
        options,
        options_fingerprint,
        &[],
    )
}

pub(crate) fn expected_create_call_with_watch_files(
    project: &Path,
    container: &str,
    moat_dev_shell_fingerprint: Option<&str>,
    options: &[&str],
    options_fingerprint: &str,
    watch_files: &[&str],
) -> Vec<String> {
    expected_create_call_with_name_and_watch_files(
        "moat",
        project,
        container,
        moat_dev_shell_fingerprint,
        options,
        options_fingerprint,
        watch_files,
    )
}

pub(crate) fn expected_create_call_with_name_and_watch_files(
    moat_dev_shell_name: &str,
    project: &Path,
    container: &str,
    moat_dev_shell_fingerprint: Option<&str>,
    options: &[&str],
    options_fingerprint: &str,
    watch_files: &[&str],
) -> Vec<String> {
    let root = project.to_str().expect("test project path should be UTF-8");
    let volume = format!("{root}:{root}:rw");
    let moat_dev_shell_fingerprint_label = moat_dev_shell_fingerprint
        .map(|fingerprint| format!("{MOAT_DEV_SHELL_FINGERPRINT_LABEL}={fingerprint}"));
    let options_label = format!("{OPTIONS_FINGERPRINT_LABEL}={options_fingerprint}");
    let handshake_label = format!("{STARTUP_HANDSHAKE_LABEL}={STARTUP_HANDSHAKE_VERSION}");
    let launcher_config = format!(
        "NIX_MOAT_LAUNCHER_CONFIG={}",
        launcher_config_json_with_devshell_name(
            moat_dev_shell_name,
            moat_dev_shell_fingerprint,
            watch_files
        )
    );
    let mut args = string_args(&[
        "create",
        "--name",
        container,
        "--init",
        "--workdir",
        root,
        "--volume",
        &volume,
    ]);
    args.extend(options.iter().map(|option| (*option).to_owned()));
    if let Some(label) = &moat_dev_shell_fingerprint_label {
        args.push("--label".to_owned());
        args.push(label.clone());
    }
    args.extend(string_args(&[
        "--label",
        &options_label,
        "--label",
        &handshake_label,
        "--env",
        &launcher_config,
    ]));
    args.extend(string_args(&[IMAGE_REF, "/bin/moat-launcher"]));
    args
}

pub(crate) struct SeededCache {
    moat_dir: PathBuf,
    files: Vec<(&'static str, Vec<u8>)>,
    profile_target: PathBuf,
}

impl SeededCache {
    pub(crate) fn assert_intact(&self, context: &str) {
        for (name, expected) in &self.files {
            let actual = fs::read(self.moat_dir.join(name)).unwrap_or_else(|error| {
                panic!("{context}: cache file {name} should be readable: {error}")
            });
            assert_eq!(
                actual, *expected,
                "{context}: cache file {name} must remain unchanged"
            );
        }
        let profile_target = fs::read_link(self.moat_dir.join("profile")).unwrap_or_else(|error| {
            panic!("{context}: profile GC root should remain readable: {error}")
        });
        assert_eq!(
            profile_target, self.profile_target,
            "{context}: profile GC root must remain unchanged"
        );
    }
}

pub(crate) fn seed_devshell_cache(project: &Path, fingerprint: &str) -> SeededCache {
    const PROFILE_TARGET: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nix-shell-env";
    let moat_dir = project.join(".nix-moat");
    fs::create_dir_all(&moat_dir).expect("cache directory should be creatable");
    let env_script = b"# cached devshell environment\n".to_vec();
    let closure_paths = b"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello-1.0\n".to_vec();
    let profile_export = b"FAKE_EXPORT\n".to_vec();
    let metadata = format!(
        "format-version=3\nmoat-devshell-fingerprint={fingerprint}\nprofile-target={PROFILE_TARGET}\nenv-script-sha256={}\nclosure-paths-sha256={}\nprofile-export-sha256={}\n",
        sha256_hex(&env_script),
        sha256_hex(&closure_paths),
        sha256_hex(&profile_export),
    );
    let cache = SeededCache {
        moat_dir: moat_dir.clone(),
        files: vec![
            (".gitignore", b"*\n".to_vec()),
            (".cache-marker", b"preserve-me\n".to_vec()),
            ("env.sh", env_script),
            ("closure-paths", closure_paths),
            ("profile.export", profile_export),
            ("metadata", metadata.into_bytes()),
        ],
        profile_target: PathBuf::from(PROFILE_TARGET),
    };
    for (name, contents) in &cache.files {
        fs::write(moat_dir.join(name), contents)
            .unwrap_or_else(|error| panic!("cache file {name} should be writable: {error}"));
    }
    std::os::unix::fs::symlink(&cache.profile_target, moat_dir.join("profile"))
        .expect("profile GC root symlink should be creatable");
    cache
}

pub(crate) fn ctl_config_json(
    image_ref: &str,
    image_path: &str,
    image_drv: &str,
    watch_files: &[&str],
    podman_create_options: &[&str],
) -> String {
    ctl_config_json_with_name(
        "moat",
        image_ref,
        image_path,
        image_drv,
        watch_files,
        podman_create_options,
    )
}

pub(crate) fn ctl_config_json_with_name(
    moat_dev_shell_name: &str,
    image_ref: &str,
    image_path: &str,
    image_drv: &str,
    watch_files: &[&str],
    podman_create_options: &[&str],
) -> String {
    let command_wrappers = serde_json::json!([]);
    ctl_config_json_with_wrappers(
        moat_dev_shell_name,
        image_ref,
        image_path,
        image_drv,
        watch_files,
        podman_create_options,
        MOAT_CLIENT_PATH,
        &command_wrappers,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "test config builder mirrors the flat lifecycle configuration fields"
)]
pub(crate) fn ctl_config_json_with_wrappers(
    moat_dev_shell_name: &str,
    image_ref: &str,
    image_path: &str,
    image_drv: &str,
    watch_files: &[&str],
    podman_create_options: &[&str],
    moat_client_path: &str,
    command_wrappers: &serde_json::Value,
) -> String {
    serde_json::json!({
        "imageRef": image_ref,
        "imagePath": image_path,
        "imageDrv": image_drv,
        "watchFiles": watch_files,
        "moatDevShellName": moat_dev_shell_name,
        "podmanCreateOptions": podman_create_options,
        "moatClientPath": moat_client_path,
        "commandWrappers": command_wrappers,
    })
    .to_string()
}

pub(crate) type InvalidCtlConfigCase = (&'static str, OsString, &'static str);

pub(crate) fn base_ctl_config_value() -> serde_json::Value {
    serde_json::json!({
        "imageRef": IMAGE_REF,
        "imagePath": IMAGE_PATH,
        "imageDrv": IMAGE_DRV,
        "watchFiles": [],
        "moatDevShellName": "moat",
        "podmanCreateOptions": [],
        "moatClientPath": MOAT_CLIENT_PATH,
        "commandWrappers": [],
    })
}

pub(crate) fn invalid_ctl_config_syntax_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = vec![
        ("malformed JSON", OsString::from("{"), "NIX_MOAT_CTL_CONFIG"),
        (
            "non-JSON",
            OsString::from("not json"),
            "NIX_MOAT_CTL_CONFIG",
        ),
        (
            "non-object JSON",
            OsString::from("[]"),
            "NIX_MOAT_CTL_CONFIG",
        ),
        (
            "duplicate imageRef field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"{MOAT_CLIENT_PATH}","commandWrappers":[]}}"#
            )),
            "imageRef",
        ),
        (
            "duplicate watchFiles field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"{MOAT_CLIENT_PATH}","commandWrappers":[]}}"#
            )),
            "watchFiles",
        ),
        (
            "duplicate moatDevShellName field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":"moat","moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"{MOAT_CLIENT_PATH}","commandWrappers":[]}}"#
            )),
            "moatDevShellName",
        ),
        (
            "duplicate moatClientPath field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"{MOAT_CLIENT_PATH}","moatClientPath":"{MOAT_CLIENT_PATH}","commandWrappers":[]}}"#
            )),
            "moatClientPath",
        ),
        (
            "duplicate commandWrappers field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"{MOAT_CLIENT_PATH}","commandWrappers":[],"commandWrappers":[]}}"#
            )),
            "commandWrappers",
        ),
        (
            "unknown field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"{MOAT_CLIENT_PATH}","commandWrappers":[],"extra":true}}"#
            )),
            "extra",
        ),
        (
            "trailing data",
            OsString::from(format!(
                "{} {{}}",
                ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[])
            )),
            "trailing",
        ),
        (
            "malformed UTF-8",
            OsString::from_vec(b"{\"imageRef\":\"\xff\"}".to_vec()),
            "UTF-8",
        ),
        (
            "malformed UTF-8 moatDevShellName",
            OsString::from_vec(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":""#
            ).into_bytes().into_iter().chain([0xff]).chain(
                format!(r#"","podmanCreateOptions":[],"moatClientPath":"{MOAT_CLIENT_PATH}","commandWrappers":[]}}"#).bytes()
            ).collect()),
            "UTF-8",
        ),
    ];
    cases.extend(invalid_ctl_config_command_wrapper_syntax_cases());
    cases
}

fn invalid_ctl_config_command_wrapper_syntax_cases() -> Vec<InvalidCtlConfigCase> {
    vec![
        (
            "duplicate command wrapper kind field",
            raw_ctl_config_with_wrappers(
                r#"[{"kind":"spec","kind":"spec","name":"cargo","command":["cargo"],"options":[]}]"#,
            ),
            "kind",
        ),
        (
            "duplicate spec wrapper name field",
            raw_ctl_config_with_wrappers(
                r#"[{"kind":"spec","name":"cargo","name":"other","command":["cargo"],"options":[]}]"#,
            ),
            "name",
        ),
        (
            "duplicate spec wrapper command field",
            raw_ctl_config_with_wrappers(
                r#"[{"kind":"spec","name":"cargo","command":["cargo"],"command":["other"],"options":[]}]"#,
            ),
            "command",
        ),
        (
            "duplicate spec wrapper options field",
            raw_ctl_config_with_wrappers(
                r#"[{"kind":"spec","name":"cargo","command":["cargo"],"options":[],"options":["--cwd"]}]"#,
            ),
            "options",
        ),
        (
            "duplicate package wrapper storePath field",
            raw_ctl_config_with_wrappers(
                r#"[{"kind":"package","storePath":"/nix/store/package","storePath":"/nix/store/other"}]"#,
            ),
            "storePath",
        ),
    ]
}

fn raw_ctl_config_with_wrappers(command_wrappers_json: &str) -> OsString {
    OsString::from(format!(
        r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"{MOAT_CLIENT_PATH}","commandWrappers":{command_wrappers_json}}}"#
    ))
}

pub(crate) fn invalid_ctl_config_schema_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = invalid_ctl_config_missing_field_cases();
    cases.extend(invalid_ctl_config_field_cases());
    cases.extend(invalid_ctl_config_moat_devshell_name_cases());
    cases.extend(invalid_ctl_config_command_wrapper_cases());
    cases
}

pub(crate) fn invalid_ctl_config_missing_field_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = Vec::new();
    for field in [
        "imageRef",
        "imagePath",
        "imageDrv",
        "watchFiles",
        "moatDevShellName",
        "podmanCreateOptions",
        "moatClientPath",
        "commandWrappers",
    ] {
        let mut value = base_ctl_config_value();
        value
            .as_object_mut()
            .expect("base config should be an object")
            .remove(field);
        cases.push(("missing field", OsString::from(value.to_string()), field));
    }
    cases
}

#[expect(
    clippy::too_many_lines,
    reason = "table-driven invalid configuration cases keep related assertions together"
)]
pub(crate) fn invalid_ctl_config_field_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = Vec::new();
    for (label, field, invalid_value, expected_detail) in [
        (
            "wrong imageRef type",
            "imageRef",
            serde_json::json!(1),
            "expected a string",
        ),
        (
            "wrong imagePath type",
            "imagePath",
            serde_json::json!(true),
            "expected a string",
        ),
        (
            "wrong imageDrv type",
            "imageDrv",
            serde_json::json!(null),
            "expected a string",
        ),
        (
            "non-array watchFiles",
            "watchFiles",
            serde_json::json!("flake.lock"),
            "expected a sequence",
        ),
        (
            "wrong watchFiles entry type",
            "watchFiles",
            serde_json::json!([1]),
            "expected a string",
        ),
        (
            "wrong moatDevShellName type",
            "moatDevShellName",
            serde_json::json!(1),
            "expected a string",
        ),
        (
            "non-array podmanCreateOptions",
            "podmanCreateOptions",
            serde_json::json!("--rm"),
            "expected a sequence",
        ),
        (
            "wrong podmanCreateOptions entry type",
            "podmanCreateOptions",
            serde_json::json!([true]),
            "expected a string",
        ),
        (
            "empty imageRef",
            "imageRef",
            serde_json::json!(""),
            "imageRef",
        ),
        (
            "empty imagePath",
            "imagePath",
            serde_json::json!(""),
            "imagePath",
        ),
        (
            "empty imageDrv",
            "imageDrv",
            serde_json::json!(""),
            "imageDrv",
        ),
        (
            "empty watchFiles entry",
            "watchFiles",
            serde_json::json!([""]),
            "watchFiles",
        ),
        (
            "empty podmanCreateOptions entry",
            "podmanCreateOptions",
            serde_json::json!([""]),
            "podmanCreateOptions",
        ),
        (
            "wrong moatClientPath type",
            "moatClientPath",
            serde_json::json!(1),
            "expected a string",
        ),
        (
            "empty moatClientPath",
            "moatClientPath",
            serde_json::json!(""),
            "moatClientPath",
        ),
        (
            "relative moatClientPath",
            "moatClientPath",
            serde_json::json!("bin/moat"),
            "moatClientPath",
        ),
        (
            "non-array commandWrappers",
            "commandWrappers",
            serde_json::json!("cargo"),
            "expected a sequence",
        ),
        (
            "wrong commandWrappers entry type",
            "commandWrappers",
            serde_json::json!([1]),
            "invalid type",
        ),
    ] {
        let mut value = base_ctl_config_value();
        value[field] = invalid_value;
        cases.push((label, OsString::from(value.to_string()), expected_detail));
    }
    cases
}

#[expect(
    clippy::too_many_lines,
    reason = "table-driven command wrapper validation cases keep related assertions together"
)]
pub(crate) fn invalid_ctl_config_command_wrapper_cases() -> Vec<InvalidCtlConfigCase> {
    let cases: Vec<(&'static str, serde_json::Value, &'static str)> = vec![
        (
            "missing command wrapper kind",
            serde_json::json!({}),
            "kind",
        ),
        (
            "wrong command wrapper kind type",
            serde_json::json!({"kind": 1}),
            "expected a string",
        ),
        (
            "null command wrapper entry",
            serde_json::Value::Null,
            "null",
        ),
        (
            "unknown command wrapper kind",
            serde_json::json!({"kind": "alias", "name": "cargo"}),
            "kind",
        ),
        (
            "unknown package wrapper field",
            serde_json::json!({"kind": "package", "storePath": "/nix/store/pkg", "extra": true}),
            "extra",
        ),
        (
            "missing package wrapper storePath",
            serde_json::json!({"kind": "package"}),
            "storePath",
        ),
        (
            "empty package wrapper storePath",
            serde_json::json!({"kind": "package", "storePath": ""}),
            "storePath",
        ),
        (
            "relative package wrapper storePath",
            serde_json::json!({"kind": "package", "storePath": "pkg"}),
            "storePath",
        ),
        (
            "wrong package wrapper storePath type",
            serde_json::json!({"kind": "package", "storePath": 1}),
            "expected a string",
        ),
        (
            "package wrapper name field",
            serde_json::json!({"kind": "package", "storePath": "/nix/store/pkg", "name": "pkg"}),
            "package entry",
        ),
        (
            "package wrapper null name field",
            serde_json::json!({"kind": "package", "storePath": "/nix/store/pkg", "name": null}),
            "null",
        ),
        (
            "package wrapper command field",
            serde_json::json!({"kind": "package", "storePath": "/nix/store/pkg", "command": ["pkg"]}),
            "package entry",
        ),
        (
            "package wrapper null options field",
            serde_json::json!({"kind": "package", "storePath": "/nix/store/pkg", "options": null}),
            "null",
        ),
        (
            "unknown spec wrapper field",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": ["cargo"],
                "options": [],
                "extra": true
            }),
            "extra",
        ),
        (
            "missing spec wrapper name",
            serde_json::json!({"kind": "spec", "command": ["cargo"], "options": []}),
            "name",
        ),
        (
            "missing spec wrapper command",
            serde_json::json!({"kind": "spec", "name": "cargo", "options": []}),
            "command",
        ),
        (
            "missing spec wrapper options",
            serde_json::json!({"kind": "spec", "name": "cargo", "command": ["cargo"]}),
            "options",
        ),
        (
            "wrong spec wrapper name type",
            serde_json::json!({
                "kind": "spec",
                "name": 1,
                "command": ["cargo"],
                "options": []
            }),
            "expected a string",
        ),
        (
            "spec wrapper store path field",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": ["cargo"],
                "options": [],
                "storePath": "/nix/store/pkg"
            }),
            "storePath",
        ),
        (
            "spec wrapper null store path field",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": ["cargo"],
                "options": [],
                "storePath": null
            }),
            "null",
        ),
        (
            "wrong spec wrapper command type",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": "cargo",
                "options": []
            }),
            "expected a sequence",
        ),
        (
            "wrong spec wrapper command token type",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": [1],
                "options": []
            }),
            "expected a string",
        ),
        (
            "wrong spec wrapper options type",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": ["cargo"],
                "options": "--cwd"
            }),
            "expected a sequence",
        ),
        (
            "wrong spec wrapper options token type",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": ["cargo"],
                "options": [1]
            }),
            "expected a string",
        ),
        (
            "empty spec wrapper command",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": [],
                "options": []
            }),
            "command",
        ),
        (
            "empty spec wrapper command token",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": [""],
                "options": []
            }),
            "command",
        ),
        (
            "empty spec wrapper options token",
            serde_json::json!({
                "kind": "spec",
                "name": "cargo",
                "command": ["cargo"],
                "options": [""]
            }),
            "options",
        ),
        (
            "invalid spec wrapper name",
            serde_json::json!({
                "kind": "spec",
                "name": "bad/name",
                "command": ["cargo"],
                "options": []
            }),
            "commandWrappers name 'bad/name' must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "invalid spec wrapper name with single quote",
            serde_json::json!({
                "kind": "spec",
                "name": "bad'name",
                "command": ["cargo"],
                "options": []
            }),
            "commandWrappers name \"bad'name\" must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
        (
            "empty spec wrapper name",
            serde_json::json!({
                "kind": "spec",
                "name": "",
                "command": ["cargo"],
                "options": []
            }),
            "commandWrappers name '' must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
        ),
    ];
    cases
        .into_iter()
        .map(|(label, wrapper, expected_detail)| {
            let mut value = base_ctl_config_value();
            value["commandWrappers"] = serde_json::json!([wrapper]);
            (label, OsString::from(value.to_string()), expected_detail)
        })
        .collect()
}

pub(crate) fn invalid_ctl_config_moat_devshell_name_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = Vec::new();
    for (label, invalid_value) in [
        ("empty moatDevShellName", ""),
        ("dotted moatDevShellName", "my.moat"),
        ("whitespace moatDevShellName", "my moat"),
        ("hash moatDevShellName", "moat#shell"),
        ("quoted moatDevShellName", "moat\"shell"),
        ("control-character moatDevShellName", "moat\nshell"),
        ("leading-digit moatDevShellName", "1moat"),
    ] {
        let mut value = base_ctl_config_value();
        value["moatDevShellName"] = serde_json::json!(invalid_value);
        cases.push((label, OsString::from(value.to_string()), "moatDevShellName"));
    }
    cases
}

pub(crate) fn invalid_ctl_config_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = invalid_ctl_config_syntax_cases();
    cases.extend(invalid_ctl_config_schema_cases());
    cases
}
