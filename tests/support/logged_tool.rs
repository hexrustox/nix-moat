//! Shared logged fake tools that own their call-log files.
//!
//! A [`LoggedTool`] is installed into the workspace tool directory, records
//! every invocation through the shared call-log format, and injects its
//! log-path environment variable into prepared commands so suites never wire
//! log paths by hand.

use std::fs;
use std::path::{Path, PathBuf};

use super::call_log::{parse_calls, recording_preamble};
use super::workspace::Workspace;

/// Handle to an installed logged fake tool and its owned call-log file.
#[derive(Debug)]
pub(crate) struct LoggedTool {
    name: String,
    script_path: PathBuf,
    log_path: PathBuf,
    env_var: String,
}

impl LoggedTool {
    /// Installs a logged tool through `workspace` and registers its log path.
    pub(crate) fn install(
        workspace: &Workspace,
        name: &str,
        interpreter: &Path,
        body: &str,
    ) -> Self {
        let env_var = call_log_env_var(name);
        let preamble = recording_preamble(&env_var);
        let script_body = format!("{preamble}\n{body}");
        let script_path =
            workspace.install_script_in(workspace.bin_dir(), name, interpreter, &script_body);
        let logs_dir = workspace.root().join("logs");
        fs::create_dir_all(&logs_dir).unwrap_or_else(|error| {
            panic!(
                "input: call-log directory {logs_dir:?} for logged tool '{name}'; expected: directory created; actual error: {error}"
            )
        });
        let log_path = logs_dir.join(format!("{name}.log"));
        fs::write(&log_path, "").unwrap_or_else(|error| {
            panic!(
                "input: call log {log_path:?} for logged tool '{name}'; expected: empty log created; actual error: {error}"
            )
        });
        workspace.register_command_env(&env_var, log_path.as_os_str());
        Self {
            name: name.to_owned(),
            script_path,
            log_path,
            env_var,
        }
    }

    /// Returns the installed script path of the tool.
    pub(crate) fn script_path(&self) -> &Path {
        &self.script_path
    }

    /// Returns the path of the call-log file owned by this tool.
    pub(crate) fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// Returns the environment variable injected with the tool's log path.
    pub(crate) fn env_var(&self) -> &str {
        &self.env_var
    }

    /// Reads all recorded calls and their arguments in invocation order.
    ///
    /// # Panics
    ///
    /// Panics when the log cannot be read or contains a malformed record.
    pub(crate) fn calls(&self) -> Vec<Vec<String>> {
        let bytes = fs::read(&self.log_path).unwrap_or_else(|error| {
            panic!(
                "input: call log {:?} for logged tool '{}'; expected: readable; actual error: {error}",
                self.log_path, self.name
            )
        });
        let context = format!("logged tool '{}' call log {:?}", self.name, self.log_path);
        parse_calls(&bytes, &context)
    }

    /// Truncates the tool's call-log file.
    ///
    /// # Panics
    ///
    /// Panics when the log cannot be truncated.
    pub(crate) fn clear(&self) {
        fs::write(&self.log_path, "").unwrap_or_else(|error| {
            panic!(
                "input: call log {:?} for logged tool '{}'; expected: truncatable; actual error: {error}",
                self.log_path, self.name
            )
        });
    }
}

fn call_log_env_var(tool_name: &str) -> String {
    let mut env_var = String::from("FAKE_");
    for character in tool_name.chars() {
        if character.is_ascii_alphanumeric() {
            env_var.push(character.to_ascii_uppercase());
        } else {
            env_var.push('_');
        }
    }
    env_var.push_str("_LOG");
    env_var
}
