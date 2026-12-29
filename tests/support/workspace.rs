//! Shared temporary workspace, script installation, and prepared-command support.
//!
//! A [`Workspace`] owns a uniquely named private temporary root and removes its
//! whole tree on drop. Suites own project fixture contents; the workspace only
//! creates and canonicalizes project roots, installs executable scripts with
//! explicit interpreters, and prepares commands with workspace-scoped `PATH`
//! and environment defaults. No production code is imported here.

use std::cell::RefCell;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::process::{
    StdinInput, run_command, run_command_with_stdin, run_command_with_stdin_timeout,
    run_command_with_timeout,
};

static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);
const MAX_WORKSPACE_ATTEMPTS: u64 = 1_000;

/// Required host utilities exposed by isolated prepared-command `PATH`s.
///
/// Isolated commands see workspace-installed tools followed by a private
/// directory of symlinks to these resolved host utilities. Fake tools and
/// scripts should rely on shell builtins plus this small required set; every
/// other host program is hidden.
pub(crate) const ISOLATED_UTILITIES: &[&str] = &["cat", "mkdir", "rm", "sleep"];

/// How a prepared command assembles its `PATH`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathMode {
    /// Workspace-installed tools first, followed by the captured host `PATH`.
    Host,
    /// Workspace-installed tools followed only by [`ISOLATED_UTILITIES`].
    Isolated,
}

#[derive(Debug, Clone)]
enum EnvChange {
    Set(OsString, OsString),
    Remove(OsString),
}

/// A private temporary workspace root that is removed when dropped.
#[derive(Debug)]
pub(crate) struct Workspace {
    root: PathBuf,
    bin: PathBuf,
    host_path: OsString,
    injected_env: RefCell<Vec<(OsString, OsString)>>,
}

impl Workspace {
    /// Allocates a uniquely named private temporary root with mode `0700`.
    ///
    /// A name collision retries with a fresh identifier so concurrent tests
    /// never share a root.
    ///
    /// # Panics
    ///
    /// Panics when the temporary root cannot be created or made private.
    pub(crate) fn new() -> Self {
        let root = create_private_root();
        let bin = root.join("bin");
        if let Err(error) = fs::create_dir(&bin) {
            let _ = fs::remove_dir_all(&root);
            panic!(
                "input: workspace tool directory {bin:?}; expected: directory created; actual error: {error}"
            );
        }
        Self {
            root,
            bin,
            host_path: env::var_os("PATH").unwrap_or_default(),
            injected_env: RefCell::new(Vec::new()),
        }
    }

    /// Returns the absolute path of the workspace root.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the directory of workspace-installed tools placed first on `PATH`.
    pub(crate) fn bin_dir(&self) -> &Path {
        &self.bin
    }

    /// Creates and canonicalizes a project root under the workspace root.
    ///
    /// Project contents such as `flake.nix`, watch files, and caches remain
    /// suite-owned and are never seeded by the workspace.
    ///
    /// # Panics
    ///
    /// Panics when the directory cannot be created or canonicalized.
    pub(crate) fn create_project(&self, name: &str) -> PathBuf {
        let directory = self.root.join(name);
        fs::create_dir_all(&directory).unwrap_or_else(|error| {
            panic!(
                "input: project root {directory:?}; expected: directory created; actual error: {error}"
            )
        });
        fs::canonicalize(&directory).unwrap_or_else(|error| {
            panic!(
                "input: project root {directory:?}; expected: canonicalized path; actual error: {error}"
            )
        })
    }

    /// Installs an executable plain script in the workspace script directory.
    ///
    /// The script is unlogged and is not placed on `PATH`; callers receive its
    /// absolute path. Use [`Workspace::install_script_in`] for a custom
    /// directory and [`Workspace::install_tool`] for a fake tool on `PATH`.
    ///
    /// # Panics
    ///
    /// Panics when the script cannot be written or made executable.
    pub(crate) fn install_script(&self, name: &str, interpreter: &Path, body: &str) -> PathBuf {
        self.install_script_in(Path::new("scripts"), name, interpreter, body)
    }

    /// Installs an executable script into `directory` with an explicit interpreter.
    ///
    /// Relative directories resolve inside the workspace root; the returned path
    /// is absolute. The file is written with a `#!<interpreter>` line and mode
    /// `0755`.
    ///
    /// # Panics
    ///
    /// Panics when the directory cannot be created or the script cannot be
    /// written or made executable.
    pub(crate) fn install_script_in(
        &self,
        directory: &Path,
        name: &str,
        interpreter: &Path,
        body: &str,
    ) -> PathBuf {
        let directory = if directory.is_absolute() {
            directory.to_path_buf()
        } else {
            self.root.join(directory)
        };
        fs::create_dir_all(&directory).unwrap_or_else(|error| {
            panic!(
                "input: script directory {directory:?}; expected: directory created; actual error: {error}"
            )
        });
        let directory = fs::canonicalize(&directory).unwrap_or_else(|error| {
            panic!(
                "input: script directory {directory:?}; expected: canonicalized path; actual error: {error}"
            )
        });
        let path = directory.join(name);
        let contents = format!("#!{}\n{body}\n", interpreter.display());
        fs::write(&path, contents).unwrap_or_else(|error| {
            panic!("input: script {path:?}; expected: script written; actual error: {error}")
        });
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap_or_else(|error| {
            panic!("input: script {path:?}; expected: executable mode 0755; actual error: {error}")
        });
        path
    }

    /// Installs an executable unlogged fake tool first on prepared-command `PATH`s.
    ///
    /// The tool script is installed into the workspace tool directory with an
    /// explicit interpreter and mode `0755`. Logged tools use
    /// [`super::logged_tool::LoggedTool::install`] and inject a log-path
    /// environment variable through [`Workspace::register_command_env`].
    ///
    /// # Panics
    ///
    /// Panics when the tool script cannot be written or made executable.
    pub(crate) fn install_tool(&self, name: &str, interpreter: &Path, body: &str) -> PathBuf {
        self.install_script_in(&self.bin, name, interpreter, body)
    }

    /// Registers an environment override injected into every prepared command.
    ///
    /// Later registrations for the same variable replace earlier values.
    /// Prepared commands apply these overrides after removing inherited
    /// `__NIX_MOAT_*` variables, and callers can still override or remove them
    /// explicitly with [`PreparedCommand::env`] or
    /// [`PreparedCommand::env_remove`]. Logged-tool handles use this to inject
    /// their call-log path into prepared commands.
    pub(crate) fn register_command_env(&self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) {
        let name = name.as_ref().to_os_string();
        let value = value.as_ref().to_os_string();
        let mut injected = self.injected_env.borrow_mut();
        if let Some((_, existing_value)) = injected
            .iter_mut()
            .find(|(existing_name, _)| existing_name == &name)
        {
            *existing_value = value;
        } else {
            injected.push((name, value));
        }
    }

    /// Starts a prepared command for `program` in `working_directory`.
    ///
    /// Prepared commands remove inherited `__NIX_MOAT_*` variables, inject
    /// workspace-registered environment variables, assemble `PATH` with
    /// workspace-installed tools first, and execute through the shared process
    /// runner with command, working-directory, and environment diagnostics.
    pub(crate) fn prepare_command(
        &self,
        program: impl AsRef<OsStr>,
        working_directory: impl AsRef<Path>,
    ) -> PreparedCommand<'_> {
        PreparedCommand {
            workspace: self,
            program: program.as_ref().to_os_string(),
            working_directory: working_directory.as_ref().to_path_buf(),
            args: Vec::new(),
            path_mode: PathMode::Host,
            env_changes: Vec::new(),
        }
    }

    fn build_path(&self, mode: PathMode) -> OsString {
        let mut entries = vec![self.bin.clone()];
        match mode {
            PathMode::Host => entries.extend(env::split_paths(&self.host_path)),
            PathMode::Isolated => entries.push(self.ensure_isolated_utilities()),
        }
        env::join_paths(entries).unwrap_or_else(|error| {
            panic!(
                "input: workspace PATH entries for {mode:?}; expected: joinable PATH; actual error: {error}"
            )
        })
    }

    fn ensure_isolated_utilities(&self) -> PathBuf {
        let utilities = self.root.join("isolated-utilities");
        fs::create_dir_all(&utilities).unwrap_or_else(|error| {
            panic!(
                "input: isolated utility directory {utilities:?}; expected: directory created; actual error: {error}"
            )
        });
        for tool in ISOLATED_UTILITIES {
            let source = find_program_in_path(tool, &self.host_path).unwrap_or_else(|| {
                panic!(
                    "input: host PATH {:?}; expected: host utility {tool:?} for isolated workspace PATH; actual: not found",
                    self.host_path
                )
            });
            let link = utilities.join(tool);
            match symlink(&source, &link) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    panic!(
                        "input: isolated utility link {link:?} to {source:?}; expected: symlink created; actual error: {error}"
                    );
                }
            }
        }
        utilities
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A command prepared with workspace `PATH` and environment defaults.
#[derive(Debug)]
pub(crate) struct PreparedCommand<'a> {
    workspace: &'a Workspace,
    program: OsString,
    working_directory: PathBuf,
    args: Vec<OsString>,
    path_mode: PathMode,
    env_changes: Vec<EnvChange>,
}

impl PreparedCommand<'_> {
    /// Appends one argument to the prepared command.
    pub(crate) fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// Appends several arguments to the prepared command.
    pub(crate) fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_os_string()));
        self
    }

    /// Sets or overrides one environment variable for the prepared command.
    ///
    /// Caller overrides win over workspace-registered variables and the
    /// default workspace `PATH`; inherited `__NIX_MOAT_*` values were already
    /// removed, so suite adapters set variables under test here.
    pub(crate) fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env_changes.push(EnvChange::Set(
            key.as_ref().to_os_string(),
            value.as_ref().to_os_string(),
        ));
        self
    }

    /// Removes one environment variable from the prepared command.
    pub(crate) fn env_remove(mut self, key: impl AsRef<OsStr>) -> Self {
        self.env_changes
            .push(EnvChange::Remove(key.as_ref().to_os_string()));
        self
    }

    /// Selects how the prepared command assembles `PATH`.
    pub(crate) fn path_mode(mut self, mode: PathMode) -> Self {
        self.path_mode = mode;
        self
    }

    /// Builds the underlying standard-library [`Command`].
    ///
    /// This is useful for suite adapters that need custom stream setup or
    /// interactive spawning through [`super::process::RunningChild`].
    ///
    /// # Panics
    ///
    /// Panics when the prepared command's `PATH` cannot be joined or isolated
    /// mode cannot resolve a required host utility.
    pub(crate) fn build(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.current_dir(&self.working_directory);

        for (key, _) in env::vars_os() {
            if key.as_os_str().as_bytes().starts_with(b"__NIX_MOAT_") {
                command.env_remove(key);
            }
        }

        {
            let injected = self.workspace.injected_env.borrow();
            for (key, value) in injected.iter() {
                command.env(key.as_os_str(), value.as_os_str());
            }
        }

        command.env("PATH", self.workspace.build_path(self.path_mode));

        for change in &self.env_changes {
            match change {
                EnvChange::Set(key, value) => {
                    command.env(key.as_os_str(), value.as_os_str());
                }
                EnvChange::Remove(key) => {
                    command.env_remove(key.as_os_str());
                }
            }
        }

        for arg in &self.args {
            command.arg(arg.as_os_str());
        }
        command
    }

    /// Runs the prepared command with the shared default deadline.
    ///
    /// # Panics
    ///
    /// Panics with diagnostics on spawn failure or timeout.
    pub(crate) fn run(self, context: &str) -> Output {
        let diagnostic = self.diagnostic_context(context);
        let mut command = self.build();
        run_command(&mut command, &diagnostic)
    }

    /// Runs the prepared command with a relative timeout override.
    ///
    /// # Panics
    ///
    /// Panics with diagnostics on spawn failure or timeout.
    pub(crate) fn run_with_timeout(self, timeout: Duration, context: &str) -> Output {
        let diagnostic = self.diagnostic_context(context);
        let mut command = self.build();
        run_command_with_timeout(&mut command, timeout, &diagnostic)
    }

    /// Runs the prepared command with configurable stdin and the shared default
    /// deadline.
    ///
    /// # Panics
    ///
    /// Panics with diagnostics on spawn failure or timeout.
    pub(crate) fn run_with_stdin(self, stdin: StdinInput, context: &str) -> Output {
        let diagnostic = self.diagnostic_context(context);
        let mut command = self.build();
        run_command_with_stdin(&mut command, stdin, &diagnostic)
    }

    /// Runs the prepared command with configurable stdin and a relative timeout
    /// override.
    ///
    /// # Panics
    ///
    /// Panics with diagnostics on spawn failure or timeout.
    pub(crate) fn run_with_stdin_timeout(
        self,
        stdin: StdinInput,
        timeout: Duration,
        context: &str,
    ) -> Output {
        let diagnostic = self.diagnostic_context(context);
        let mut command = self.build();
        run_command_with_stdin_timeout(&mut command, stdin, timeout, &diagnostic)
    }

    fn diagnostic_context(&self, context: &str) -> String {
        let injected = self.workspace.injected_env.borrow();
        let injected_summary = injected
            .iter()
            .map(|(key, value)| format!("{}={}", key.to_string_lossy(), value.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(", ");
        let changes_summary = self
            .env_changes
            .iter()
            .map(describe_env_change)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{context}: prepared command {:?} in working directory {:?}; path mode {:?}; workspace root {:?}; workspace environment [{injected_summary}]; command environment changes [{changes_summary}]",
            self.program, self.working_directory, self.path_mode, self.workspace.root
        )
    }
}

fn describe_env_change(change: &EnvChange) -> String {
    match change {
        EnvChange::Set(key, value) => {
            format!("{}={}", key.to_string_lossy(), value.to_string_lossy())
        }
        EnvChange::Remove(key) => format!("remove {}", key.to_string_lossy()),
    }
}

/// Finds an executable host program on the inherited `PATH`.
///
/// Returns the canonical path of the first executable regular file matching
/// `program`, or `None` when the program is unavailable.
pub(crate) fn find_program_on_path(program: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    find_program_in_path(program, &path)
}

fn find_program_in_path(program: &str, path: &OsStr) -> Option<PathBuf> {
    for directory in env::split_paths(path) {
        let candidate = directory.join(program);
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }
        if let Ok(resolved) = fs::canonicalize(&candidate) {
            return Some(resolved);
        }
    }
    None
}

fn create_private_root() -> PathBuf {
    let base = env::temp_dir();
    for _ in 0..MAX_WORKSPACE_ATTEMPTS {
        let id = NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("nix-moat-support-{}-{id}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => {
                if let Err(error) = fs::set_permissions(&root, fs::Permissions::from_mode(0o700)) {
                    let _ = fs::remove_dir_all(&root);
                    panic!(
                        "input: workspace root {root:?}; expected: private mode 0700; actual error: {error}"
                    );
                }
                return fs::canonicalize(&root).unwrap_or_else(|error| {
                    panic!(
                        "input: workspace root {root:?}; expected canonicalized absolute path; actual error: {error}"
                    )
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                panic!(
                    "input: workspace base {base:?}; expected: private workspace root created; actual error: {error}"
                );
            }
        }
    }
    panic!(
        "input: workspace base {base:?}; expected: unique workspace root within {MAX_WORKSPACE_ATTEMPTS} attempts; actual: all names collided"
    );
}
