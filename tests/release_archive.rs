//! Black-box checks for the pinned release archive produced by `release/flake.nix`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

use support::nix::{release_archive_builds_skipped, repository_root};
use support::temp::TempDir;

#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;

const ARCHIVE_ATTRIBUTE: &str = "./release#packages.x86_64-linux.archive";
const EXPECTED_BINARIES: [&str; 4] = ["moat", "moat-ctl", "moat-launcher", "moat-server"];
const EXPECTED_ENTRIES: [&str; 4] = [
    "bin/moat",
    "bin/moat-ctl",
    "bin/moat-launcher",
    "bin/moat-server",
];

fn assert_command_succeeded(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected successful status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_command(mut command: Command, context: &str) -> Output {
    command.output().unwrap_or_else(|error| {
        panic!("{context}; expected command to spawn; actual error: {error}")
    })
}

fn build_archive(context: &str) -> PathBuf {
    let mut command = Command::new("nix");
    command.current_dir(repository_root()).args([
        "build",
        "--no-link",
        "--no-write-lock-file",
        "--print-out-paths",
        ARCHIVE_ATTRIBUTE,
    ]);
    let output = run_command(command, context);
    assert_command_succeeded(&output, context);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let path = stdout.trim();
    assert!(
        !path.is_empty(),
        "{context}; expected one output path; actual stdout: {stdout:?}"
    );
    PathBuf::from(path)
}

fn sha256sum(path: &Path) -> String {
    let mut command = Command::new("sha256sum");
    command.arg(path);
    let context = format!("compute sha256 of {path:?}");
    let output = run_command(command, &context);
    assert_command_succeeded(&output, &context);
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .split_whitespace()
        .next()
        .unwrap_or_else(|| panic!("{context}; expected hash token; actual stdout: {stdout:?}"))
        .to_owned()
}

#[test]
fn release_environment_is_pinned_separately_from_development_nixpkgs() {
    let release_lock = fs::read_to_string(repository_root().join("release/flake.lock"))
        .unwrap_or_else(|error| {
            panic!("input: release/flake.lock; expected readable lockfile; actual error: {error}")
        });
    let dev_lock =
        fs::read_to_string(repository_root().join("dev/flake.lock")).unwrap_or_else(|error| {
            panic!("input: dev/flake.lock; expected readable lockfile; actual error: {error}")
        });
    let release: Value = serde_json::from_str(&release_lock).unwrap_or_else(|error| {
        panic!("input: release/flake.lock; expected valid JSON; actual error: {error}")
    });
    let dev: Value = serde_json::from_str(&dev_lock).unwrap_or_else(|error| {
        panic!("input: dev/flake.lock; expected valid JSON; actual error: {error}")
    });

    let release_nixpkgs = &release["nodes"]["nixpkgs"]["locked"];
    let dev_nixpkgs = &dev["nodes"]["nixpkgs"]["locked"];
    let release_rev = release_nixpkgs["rev"].as_str().unwrap_or_else(|| {
        panic!(
            "input: release/flake.lock; expected locked nixpkgs rev; actual: {release_nixpkgs:?}"
        )
    });
    let dev_rev = dev_nixpkgs["rev"].as_str().unwrap_or_else(|| {
        panic!("input: dev/flake.lock; expected locked nixpkgs rev; actual: {dev_nixpkgs:?}")
    });
    assert_ne!(
        release_rev, dev_rev,
        "input: release and dev lockfiles; expected release nixpkgs to be pinned independently of development nixpkgs; actual release rev: {release_rev}, dev rev: {dev_rev}"
    );

    let release_nixpkgs_ref = release["nodes"]["nixpkgs"]["original"]["ref"]
        .as_str()
        .unwrap_or_else(|| {
            panic!(
                "input: release/flake.lock; expected nixpkgs branch ref; actual: {:?}",
                release["nodes"]["nixpkgs"]["original"]
            )
        });
    assert!(
        release_nixpkgs_ref.starts_with("nixos-"),
        "input: release/flake.lock; expected a pinned stable Nixpkgs branch; actual ref: {release_nixpkgs_ref:?}"
    );
    assert!(
        release["nodes"]["rust-overlay"]["locked"]["rev"].is_string(),
        "input: release/flake.lock; expected locked rust-overlay rev; actual: {:?}",
        release["nodes"]["rust-overlay"]
    );
}

#[test]
fn nextest_config_gives_archive_building_bins_long_timeout_without_retries() {
    let config = fs::read_to_string(repository_root().join(".config/nextest.toml")).unwrap_or_else(
        |error| panic!("input: .config/nextest.toml; expected readable; actual error: {error}"),
    );
    for binary in ["release_archive", "prebuilt_packages"] {
        let override_block = format!(
            "filter = \"binary({binary})\"\nretries = 0\nslow-timeout = {{ period = \"30m\", terminate-after = 1 }}"
        );
        assert!(
            config.contains(&override_block),
            "input: .config/nextest.toml; expected no-retry 30-minute override for binary {binary:?}; actual config:\n{config}"
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "archive metadata, entry layout, and ELF checks stay together in one executable-content check"
)]
fn release_archive_contains_exactly_four_dynamic_glibc_executables() {
    if release_archive_builds_skipped() {
        return;
    }
    let archive_path = build_archive("build release archive");
    let bytes = fs::read(&archive_path).unwrap_or_else(|error| {
        panic!(
            "input: release archive {archive_path:?}; expected readable file; actual error: {error}"
        )
    });
    assert!(
        bytes.len() >= 10 && bytes.starts_with(&[0x1f, 0x8b, 0x08]),
        "input: release archive {archive_path:?}; expected gzip-compressed tar archive; actual first bytes: {:?}",
        &bytes[..bytes.len().min(8)]
    );
    assert_eq!(
        &bytes[4..8],
        &[0, 0, 0, 0],
        "input: release archive {archive_path:?}; expected zero gzip timestamp; actual bytes: {:?}",
        &bytes[4..8]
    );
    assert_eq!(
        bytes[3] & 0x1f,
        0,
        "input: release archive {archive_path:?}; expected normalized gzip flags without name/comment/extra; actual flags byte: {:#04x}",
        bytes[3]
    );

    let archive_string = archive_path.to_string_lossy().into_owned();
    let mut list_command = Command::new("tar");
    list_command.args(["-tzf", &archive_string]);
    let list_output = run_command(list_command, "list release archive entries");
    assert_command_succeeded(&list_output, "list release archive entries");
    let entries: Vec<String> = String::from_utf8_lossy(&list_output.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        entries, EXPECTED_ENTRIES,
        "input: release archive {archive_path:?}; expected exactly the four executables in normalized order with no bundled shared libraries; actual entries: {entries:?}"
    );

    let mut verbose_command = Command::new("tar");
    verbose_command.env("TZ", "UTC").args([
        "--numeric-owner",
        "--full-time",
        "-tvzf",
        &archive_string,
    ]);
    let verbose_output = run_command(verbose_command, "inspect release archive metadata");
    assert_command_succeeded(&verbose_output, "inspect release archive metadata");
    let verbose = String::from_utf8_lossy(&verbose_output.stdout);
    for line in verbose.lines() {
        assert!(
            line.starts_with("-rwxr-xr-x "),
            "input: release archive {archive_path:?}; expected executable mode 0755; actual entry line: {line:?}"
        );
        assert!(
            line.contains(" 0/0 "),
            "input: release archive {archive_path:?}; expected normalized 0/0 ownership; actual entry line: {line:?}"
        );
        assert!(
            line.contains("1970-01-01 00:00:00 "),
            "input: release archive {archive_path:?}; expected normalized epoch timestamp; actual entry line: {line:?}"
        );
    }

    let extracted = TempDir::new("release-archive-extract");
    let mut extract_command = Command::new("tar");
    extract_command.args([
        "-xzf",
        &archive_string,
        "-C",
        &extracted.path().to_string_lossy(),
    ]);
    let extract_output = run_command(extract_command, "extract release archive");
    assert_command_succeeded(&extract_output, "extract release archive");

    for name in EXPECTED_BINARIES {
        let binary = extracted.path().join("bin").join(name);
        let metadata = fs::metadata(&binary).unwrap_or_else(|error| {
            panic!(
                "input: extracted binary {binary:?}; expected readable file; actual error: {error}"
            )
        });
        assert!(
            metadata.permissions().mode() & 0o111 != 0,
            "input: extracted binary {binary:?}; expected executable permissions; actual mode: {:o}",
            metadata.permissions().mode()
        );

        let binary_string = binary.to_string_lossy().into_owned();
        let mut program_headers = Command::new("readelf");
        program_headers.args(["-W", "-l", &binary_string]);
        let headers_output = run_command(program_headers, "read ELF program headers");
        assert_command_succeeded(&headers_output, "read ELF program headers");
        let headers = String::from_utf8_lossy(&headers_output.stdout);
        assert!(
            headers.contains("Requesting program interpreter:")
                && headers.contains("ld-linux-x86-64.so.2"),
            "input: binary {name:?}; expected dynamic glibc interpreter ld-linux-x86-64.so.2; actual program headers: {headers:?}"
        );

        let mut dynamic = Command::new("readelf");
        dynamic.args(["-W", "-d", &binary_string]);
        let dynamic_output = run_command(dynamic, "read ELF dynamic section");
        assert_command_succeeded(&dynamic_output, "read ELF dynamic section");
        let dynamic_section = String::from_utf8_lossy(&dynamic_output.stdout);
        assert!(
            dynamic_section.contains("Shared library: [libc.so.6]"),
            "input: binary {name:?}; expected dynamic glibc dependency libc.so.6; actual dynamic section: {dynamic_section:?}"
        );
    }
}

#[test]
fn rebuilding_release_archive_from_identical_inputs_yields_same_hash() {
    if release_archive_builds_skipped() {
        return;
    }
    let archive_path = build_archive("build release archive twice: first build");
    let first_bytes = fs::read(&archive_path).unwrap_or_else(|error| {
        panic!(
            "input: release archive {archive_path:?}; expected readable file; actual error: {error}"
        )
    });
    let first_hash = sha256sum(&archive_path);
    assert!(
        !first_bytes.is_empty(),
        "input: release archive {archive_path:?}; expected non-empty archive; actual byte length: 0"
    );

    let mut rebuild = Command::new("nix");
    rebuild.current_dir(repository_root()).args([
        "build",
        "--rebuild",
        "--no-link",
        "--no-write-lock-file",
        ARCHIVE_ATTRIBUTE,
    ]);
    let rebuild_output = run_command(rebuild, "rebuild release archive");
    assert_command_succeeded(&rebuild_output, "rebuild release archive");

    let second_bytes = fs::read(&archive_path).unwrap_or_else(|error| {
        panic!("input: release archive {archive_path:?}; expected readable file after rebuild; actual error: {error}")
    });
    let second_hash = sha256sum(&archive_path);
    assert_eq!(
        first_hash, second_hash,
        "input: two release archive builds from identical inputs; expected identical SHA-256; actual first hash: {first_hash}, second hash: {second_hash}"
    );
    assert_eq!(
        first_bytes.len(),
        second_bytes.len(),
        "input: two release archive builds from identical inputs; expected identical byte length; actual first length: {}, second length: {}",
        first_bytes.len(),
        second_bytes.len()
    );
    assert!(
        first_bytes == second_bytes,
        "input: two release archive builds from identical inputs; expected identical bytes; actual first hash: {first_hash}, second hash: {second_hash}"
    );
}
