//! Mount-table parsing, process inspection, and unmount mechanics for host
//! FUSE compositions.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::harness::{find_executable_on_path, output_text};

pub(super) const MOUNT_POLL_INTERVAL: Duration = Duration::from_millis(20);

pub(super) fn wait_for_child_exit(
    child: &mut Child,
    timeout: Duration,
) -> Result<Option<ExitStatus>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {}
            Err(error) => {
                return Err(format!(
                    "cannot poll 'fuse-overlayfs' process {}: {error}",
                    child.id()
                ));
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(MOUNT_POLL_INTERVAL);
    }
}

pub(super) fn unmount_fuse_mount(mountpoint: &Path) -> Result<(), String> {
    if !is_path_mounted(mountpoint) {
        return Ok(());
    }
    let mountpoint_text = mountpoint.to_str().ok_or_else(|| {
        format!(
            "cannot unmount FUSE mountpoint '{}': path is not valid UTF-8",
            mountpoint.display()
        )
    })?;
    let mut attempts = Vec::new();
    if let Some(fusermount) =
        find_executable_on_path("fusermount3").or_else(|| find_executable_on_path("fusermount"))
    {
        for args in [
            vec!["-u", mountpoint_text],
            vec!["-u", "-z", mountpoint_text],
        ] {
            if try_unmount_command(&fusermount, &args, mountpoint, &mut attempts) {
                return Ok(());
            }
        }
    }
    if let Some(umount) = find_executable_on_path("umount") {
        for args in [vec!["-l", mountpoint_text], vec![mountpoint_text]] {
            if try_unmount_command(&umount, &args, mountpoint, &mut attempts) {
                return Ok(());
            }
        }
    }
    if is_path_mounted(mountpoint) {
        Err(format!(
            "cannot unmount FUSE mountpoint '{}'; attempts: {}",
            mountpoint.display(),
            attempts.join("; ")
        ))
    } else {
        Ok(())
    }
}

fn try_unmount_command(
    program: &Path,
    args: &[&str],
    mountpoint: &Path,
    attempts: &mut Vec<String>,
) -> bool {
    match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => {
            if !is_path_mounted(mountpoint) {
                return true;
            }
            attempts.push(format!(
                "'{}' {} exited with status {:?}, stderr: {:?}",
                program.display(),
                args.join(" "),
                output.status,
                output_text(&output.stderr)
            ));
        }
        Err(error) => {
            attempts.push(format!(
                "failed to run '{}' {}: {error}",
                program.display(),
                args.join(" ")
            ));
        }
    }
    false
}

pub(super) fn is_path_mounted(path: &Path) -> bool {
    let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    mountinfo.lines().any(|line| {
        line.split_whitespace()
            .nth(4)
            .map(unescape_mountinfo_path)
            .is_some_and(|mountpoint| mountpoint == target)
    })
}

/// Returns mounted filesystem paths at or under `root`.
pub(crate) fn mounted_paths_under(root: &Path) -> Vec<PathBuf> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    mountinfo
        .lines()
        .filter_map(|line| line.split_whitespace().nth(4))
        .map(unescape_mountinfo_path)
        .filter(|mountpoint| mountpoint.starts_with(&root))
        .collect()
}

fn process_cmdline(pid: u32) -> Option<Vec<String>> {
    let cmdline = fs::read(Path::new("/proc").join(pid.to_string()).join("cmdline")).ok()?;
    Some(
        cmdline
            .split(|byte| *byte == 0)
            .filter(|argument| !argument.is_empty())
            .map(|argument| String::from_utf8_lossy(argument).into_owned())
            .collect(),
    )
}

fn process_is_fuse_overlayfs_referencing(pid: u32, path_text: &str) -> bool {
    let Some(arguments) = process_cmdline(pid) else {
        return false;
    };
    let is_fuse_overlayfs = arguments
        .first()
        .is_some_and(|program| program.contains("fuse-overlayfs"));
    is_fuse_overlayfs
        && arguments
            .iter()
            .any(|argument| argument.contains(path_text))
}

pub(super) fn process_is_fuse_overlayfs_for(pid: u32, mountpoint: &Path) -> bool {
    process_is_fuse_overlayfs_referencing(pid, &mountpoint.to_string_lossy())
}

/// Returns running `fuse-overlayfs` process IDs whose arguments reference a
/// path under `root`.
pub(crate) fn fuse_overlayfs_processes_under(root: &Path) -> Vec<u32> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root_text = root.to_string_lossy();
    let Ok(processes) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for process in processes.flatten() {
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if process_is_fuse_overlayfs_referencing(pid, root_text.as_ref()) {
            pids.push(pid);
        }
    }
    pids
}

fn unescape_mountinfo_path(value: &str) -> PathBuf {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..index + 4]
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'7'))
        {
            let digits = &bytes[index + 1..index + 4];
            let octal = u32::from(digits[0] - b'0') * 64
                + u32::from(digits[1] - b'0') * 8
                + u32::from(digits[2] - b'0');
            if let Ok(byte) = u8::try_from(octal) {
                decoded.push(byte);
                index += 4;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    PathBuf::from(OsString::from(
        String::from_utf8_lossy(&decoded).into_owned(),
    ))
}
