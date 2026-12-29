//! Fixed project-local runtime command wrapper directory.

use std::path::{Path, PathBuf};

use crate::MOAT_DIR;

const RUNTIME_WRAPPER_DIR_NAME: &str = "command-wrapper-binaries";

/// Returns `<project root>/.nix-moat/command-wrapper-binaries`.
#[must_use]
pub fn runtime_wrapper_dir(project_root: &Path) -> PathBuf {
    project_root.join(MOAT_DIR).join(RUNTIME_WRAPPER_DIR_NAME)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::runtime_wrapper_dir;

    #[test]
    fn runtime_wrapper_dir_is_fixed_under_project_moat_dir() {
        assert_eq!(
            runtime_wrapper_dir(Path::new("/work/project")),
            Path::new("/work/project/.nix-moat/command-wrapper-binaries"),
            "runtime wrapper directory must be the fixed project-local directory"
        );
    }
}
