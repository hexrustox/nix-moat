//! Shared helpers for unit tests.

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::watch_files::WatchFiles;

pub(crate) const ROOT_SELECTOR_CANONICALIZATION_CASES: &[(&str, &str)] = &[
    ("./", "default"),
    ("./#default", "default"),
    ("./#moat", "moat"),
    ("./#my-moat", "my-moat"),
    ("././", "default"),
    ("./sub/../", "default"),
];

pub(crate) const NESTED_SELECTOR_CANONICALIZATION_CASES: &[(&str, &str)] = &[
    ("./sub", "./sub"),
    ("./sub#default", "./sub"),
    ("./sub/", "./sub"),
    ("./sub/.", "./sub"),
    ("./a/../sub", "./sub"),
    ("./sub#moat", "./sub#moat"),
];

pub(crate) struct TempDir {
    pub(crate) path: PathBuf,
}

impl TempDir {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        for _ in 0..1_000 {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("nix-moat-unit-test-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self { path },
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    panic!("failed to create temp unit-test directory under {base:?}: {error}");
                }
            }
        }
        panic!("failed to create unique temp unit-test directory under {base:?}");
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn watch_files(paths: &[&str]) -> WatchFiles {
    let configured: Vec<OsString> = paths.iter().map(OsString::from).collect();
    WatchFiles::new(&configured).expect("test watch paths should validate")
}
