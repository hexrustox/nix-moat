//! Fixed project-local runtime command wrapper directory exported to the host devshell.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::{MOAT_DIR, shell_quote};

/// Environment variable exporting the fixed runtime command wrapper directory.
pub const COMMAND_WRAPPER_DIR_ENV: &str = "NIX_MOAT_COMMAND_WRAPPER_DIR";

const RUNTIME_WRAPPER_DIR_NAME: &str = "command-wrapper-binaries";

/// Returns `<project root>/.nix-moat/command-wrapper-binaries`.
#[must_use]
pub fn runtime_wrapper_dir(project_root: &Path) -> PathBuf {
    project_root.join(MOAT_DIR).join(RUNTIME_WRAPPER_DIR_NAME)
}

/// Renders the shell export assignment for the fixed runtime wrapper directory.
#[must_use]
pub fn render_shell_export(dir: &Path) -> Vec<u8> {
    let mut output = Vec::new();
    output.extend_from_slice(b"export ");
    output.extend_from_slice(COMMAND_WRAPPER_DIR_ENV.as_bytes());
    output.push(b'=');
    output.extend_from_slice(&shell_quote(dir.as_os_str().as_bytes()));
    output.push(b'\n');
    output
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{render_shell_export, runtime_wrapper_dir};

    #[test]
    fn runtime_wrapper_dir_is_fixed_under_project_moat_dir() {
        assert_eq!(
            runtime_wrapper_dir(Path::new("/work/project")),
            Path::new("/work/project/.nix-moat/command-wrapper-binaries"),
            "runtime wrapper directory must be the fixed project-local directory"
        );
    }

    #[test]
    fn shell_export_quotes_special_paths() {
        assert_eq!(
            String::from_utf8(render_shell_export(Path::new(
                "/work/it's/.nix-moat/command-wrapper-binaries"
            )))
            .expect("export assignment should be UTF-8"),
            "export NIX_MOAT_COMMAND_WRAPPER_DIR='/work/it'\\''s/.nix-moat/command-wrapper-binaries'\n",
            "shell export must quote embedded single quotes safely"
        );
    }
}
