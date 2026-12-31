//! Shared unique temporary-directory test fixture.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// A uniquely named temporary directory removed when dropped.
#[derive(Debug)]
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Creates a uniquely named temporary directory for `label`.
    ///
    /// # Panics
    ///
    /// Panics when the directory cannot be created.
    pub(crate) fn new(label: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("nix-moat-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap_or_else(|error| {
            panic!("input: temp directory {path:?}; expected created; actual error: {error}")
        });
        Self { path }
    }

    /// Returns the directory path.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
