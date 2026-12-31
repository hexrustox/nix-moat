//! Focused self-tests for the shared black-box test support seams.
//!
//! These tests exercise real child processes and shell scripts only, so the
//! default test pass needs no Nix, Podman, network, or rootless setup.

#[path = "support_selftest/call_log.rs"]
mod call_log_tests;
#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;
#[path = "support_selftest/workspace.rs"]
mod workspace_tests;

use std::cell::Cell;
use std::env;
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use support::polling::{
    DEFAULT_TIMEOUT as POLLING_DEFAULT_TIMEOUT, wait_until, wait_until_default,
};
use support::process::{
    ChildIo, DEFAULT_TIMEOUT, OutputTarget, RunningChild, StdinInput, run_command,
    run_command_with_stdin, run_command_with_stdin_timeout, run_command_with_timeout,
};

fn shell_script(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.arg("-c").arg(script);
    command
}

struct TempPath {
    path: PathBuf,
}

impl TempPath {
    fn new(label: &str) -> Self {
        static NEXT_PATH: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "nix-moat-process-selftest-{}-{label}-{id}",
            std::process::id()
        ));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn catch_panic_message(run: impl FnOnce()) -> String {
    let payload = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(()) => panic!("expected child-process helper to panic, but it returned normally"),
        Err(payload) => payload,
    };
    match payload.downcast::<String>() {
        Ok(message) => *message,
        Err(payload) => {
            let Ok(message) = payload.downcast::<&'static str>() else {
                panic!("expected panic payload to be a string");
            };
            (*message).to_owned()
        }
    }
}

fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn wait_until_process_gone(pid: u32, context: &str) {
    let wait_context =
        format!("{context}; input: child process {pid}; expected: killed and reaped within 2s");
    wait_until(
        Duration::from_secs(2),
        Duration::from_millis(5),
        &wait_context,
        || {
            if process_exists(pid) {
                Err(format!("/proc/{pid} still exists"))
            } else {
                Ok(())
            }
        },
    );
}

fn kill_process(pid: u32, context: &str) {
    let pid = i32::try_from(pid).unwrap_or_else(|error| {
        panic!("{context}; input: descendant pid {pid}; expected pid to fit in i32; actual error: {error}")
    });
    // SAFETY: `pid` is a positive process id recorded by the test fixture and
    // `SIGKILL` is a valid signal number.
    let result = unsafe { libc::kill(pid, libc::SIGKILL) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ESRCH),
            "{context}; input: descendant pid {pid}; expected SIGKILL to succeed or target already gone; actual error: {error}"
        );
    }
}

#[test]
fn default_deadline_is_thirty_seconds() {
    assert_eq!(
        DEFAULT_TIMEOUT,
        Duration::from_secs(30),
        "input: shared process default deadline; expected: 30 seconds; actual: {DEFAULT_TIMEOUT:?}"
    );
}

#[test]
fn one_shot_run_returns_success_status_and_captured_output() {
    let mut command = shell_script("printf 'hello-out'; printf 'hello-err' >&2");
    let output = run_command(&mut command, "successful one-shot run");
    assert!(
        output.status.success(),
        "input: successful command; expected: exit status 0; actual: {:?}",
        output.status
    );
    assert_eq!(
        output.stdout, b"hello-out",
        "input: successful command stdout; expected: {:?}; actual: {:?}",
        b"hello-out", output.stdout
    );
    assert_eq!(
        output.stderr, b"hello-err",
        "input: successful command stderr; expected: {:?}; actual: {:?}",
        b"hello-err", output.stderr
    );
}

#[test]
fn one_shot_run_drains_stdout_and_stderr_above_pipe_buffer() {
    const PRESSURE_BYTES: usize = 2 * 1024 * 1024;
    let mut command = shell_script(&format!(
        "head -c {PRESSURE_BYTES} /dev/zero; head -c {PRESSURE_BYTES} /dev/zero >&2"
    ));
    let output = run_command_with_timeout(
        &mut command,
        Duration::from_secs(5),
        "pipe-buffer deadlock self-test",
    );
    assert!(
        output.status.success(),
        "input: pipe-pressure command; expected: exit status 0; actual: {:?}",
        output.status
    );
    assert_eq!(
        output.stdout.len(),
        PRESSURE_BYTES,
        "input: pipe-pressure stdout; expected: {PRESSURE_BYTES} bytes; actual: {} bytes",
        output.stdout.len()
    );
    assert_eq!(
        output.stderr.len(),
        PRESSURE_BYTES,
        "input: pipe-pressure stderr; expected: {PRESSURE_BYTES} bytes; actual: {} bytes",
        output.stderr.len()
    );
    assert!(
        output.stdout.iter().all(|&byte| byte == 0),
        "input: pipe-pressure stdout of {PRESSURE_BYTES} zero bytes; expected: every byte is zero; actual: first non-zero at index {:?}",
        output.stdout.iter().position(|&byte| byte != 0)
    );
    assert!(
        output.stderr.iter().all(|&byte| byte == 0),
        "input: pipe-pressure stderr of {PRESSURE_BYTES} zero bytes; expected: every byte is zero; actual: first non-zero at index {:?}",
        output.stderr.iter().position(|&byte| byte != 0)
    );
}

#[test]
fn one_shot_run_accepts_preconfigured_stdin_stdio() {
    let input_path = TempPath::new("stdin-file");
    fs::write(input_path.path(), b"file-stdin\n")
        .expect("preconfigured stdin fixture should be writable");
    let input = fs::File::open(input_path.path()).expect("preconfigured stdin fixture should open");
    let mut command = shell_script("cat");
    let output = run_command_with_stdin(
        &mut command,
        StdinInput::Stdio(Stdio::from(input)),
        "preconfigured stdin self-test",
    );
    assert_success(&output, "preconfigured stdin self-test");
    assert_eq!(
        output.stdout, b"file-stdin\n",
        "input: preconfigured file stdin; expected: {:?}; actual: {:?}",
        b"file-stdin\n", output.stdout
    );
}

#[test]
fn one_shot_run_preserves_raw_bytes_and_delivers_stdin() {
    let input = vec![0x00, 0x01, 0x7f, 0x80, 0xff, b'\n', 0xfe];
    let expected_stderr = vec![0xff, 0x00, b't', b'a', b'i', b'l'];
    let mut command = shell_script(r"cat; printf '\377\000tail' >&2");
    let output = run_command_with_stdin_timeout(
        &mut command,
        StdinInput::Bytes(input.clone()),
        Duration::from_secs(5),
        "raw bytes and stdin self-test",
    );
    assert!(
        output.status.success(),
        "input: raw-byte command; expected: exit status 0; actual: {:?}",
        output.status
    );
    assert_eq!(
        output.stdout, input,
        "input: raw stdin bytes echoed by cat; expected: {:?}; actual: {:?}",
        input, output.stdout
    );
    assert_eq!(
        output.stderr, expected_stderr,
        "input: raw stderr bytes; expected: {:?}; actual: {:?}",
        expected_stderr, output.stderr
    );
}

#[test]
fn one_shot_run_timeout_kills_and_reaps_child_with_diagnostics() {
    let pid_file = TempPath::new("timeout-pid");
    let pid_path = pid_file.path();
    let script = "printf 'partial-out'; printf 'partial-err' >&2; echo $$ > \"$1\"; exec sleep 30";
    let mut command = Command::new("sh");
    command.arg("-c").arg(script).arg("sh").arg(pid_path);
    let context = "timeout diagnostics self-test";
    let message = catch_panic_message(|| {
        let _ = run_command_with_timeout(&mut command, Duration::from_secs(1), context);
    });
    let pid_text = fs::read_to_string(pid_path).unwrap_or_else(|error| {
        panic!("expected timed-out child to record its pid at {pid_path:?}: {error}")
    });
    let pid = pid_text.trim().parse::<u32>().unwrap_or_else(|error| {
        panic!(
            "expected child pid file {pid_path:?} to contain a pid: {error}; contents: {pid_text:?}"
        )
    });
    wait_until_process_gone(pid, context);
    assert!(
        message.contains(context),
        "input: timeout panic message; expected: context {context:?}; actual: {message:?}"
    );
    assert!(
        message.contains("\"sh\""),
        "input: timeout panic message; expected: command program \"sh\"; actual: {message:?}"
    );
    assert!(
        message.contains("\"-c\""),
        "input: timeout panic message; expected: command argv option \"-c\"; actual: {message:?}"
    );
    assert!(
        message.contains("exec sleep 30"),
        "input: timeout panic message; expected: command argv script fragment; actual: {message:?}"
    );
    let pid_path = pid_path.display().to_string();
    assert!(
        message.contains(&pid_path),
        "input: timeout panic message; expected: command argv path {pid_path:?}; actual: {message:?}"
    );
    assert!(
        message.contains("exit status after kill: terminated by signal 9"),
        "input: timeout panic message; expected: post-kill status signal 9; actual: {message:?}"
    );
    assert!(
        message.contains("partial-out"),
        "input: timeout panic message; expected: partial stdout; actual: {message:?}"
    );
    assert!(
        message.contains("partial-err"),
        "input: timeout panic message; expected: partial stderr; actual: {message:?}"
    );
}

#[test]
fn timeout_is_bounded_when_descendant_holds_captured_pipes_open() {
    let pid_file = TempPath::new("descendant-timeout-pid");
    let pid_path = pid_file.path();
    let script = r#"printf 'partial-out'; printf 'partial-err' >&2; sh -c 'exec sleep 30' & printf '%s\n' "$!" > "$1"; exec sleep 30"#;
    let mut command = Command::new("sh");
    command.arg("-c").arg(script).arg("sh").arg(pid_path);
    let context = "descendant pipe holder timeout self-test";
    let timeout = Duration::from_millis(300);
    let started = Instant::now();
    let message = catch_panic_message(|| {
        let _ = run_command_with_timeout(&mut command, timeout, context);
    });
    let elapsed = started.elapsed();
    let pid_text = fs::read_to_string(pid_path).unwrap_or_else(|error| {
        panic!("expected descendant to record its pid at {pid_path:?}: {error}")
    });
    let descendant_pid = pid_text.trim().parse::<u32>().unwrap_or_else(|error| {
        panic!(
            "expected descendant pid file {pid_path:?} to contain a pid: {error}; contents: {pid_text:?}"
        )
    });
    kill_process(descendant_pid, context);
    assert!(
        elapsed < Duration::from_secs(5),
        "input: timeout {timeout:?} with descendant {descendant_pid} holding captured pipes; expected bounded failure under 5s; actual elapsed: {elapsed:?}"
    );
    assert!(
        message.contains(context),
        "input: descendant timeout panic message; expected: context {context:?}; actual: {message:?}"
    );
    assert!(
        message.contains("partial-out"),
        "input: descendant timeout panic message; expected: partial stdout; actual: {message:?}"
    );
    assert!(
        message.contains("partial-err"),
        "input: descendant timeout panic message; expected: partial stderr; actual: {message:?}"
    );
}

#[test]
fn successful_wait_is_bounded_when_descendant_holds_captured_pipe_open() {
    let pid_file = TempPath::new("descendant-success-pid");
    let pid_path = pid_file.path();
    let script = r#"printf 'done-out'; printf 'done-err' >&2; sh -c 'exec sleep 30' & printf '%s\n' "$!" > "$1"; exit 0"#;
    let mut command = Command::new("sh");
    command.arg("-c").arg(script).arg("sh").arg(pid_path);
    let context = "descendant pipe holder success self-test";
    let started = Instant::now();
    let output = run_command_with_timeout(&mut command, Duration::from_secs(5), context);
    let elapsed = started.elapsed();
    let pid_text = fs::read_to_string(pid_path).unwrap_or_else(|error| {
        panic!("expected descendant to record its pid at {pid_path:?}: {error}")
    });
    let descendant_pid = pid_text.trim().parse::<u32>().unwrap_or_else(|error| {
        panic!(
            "expected descendant pid file {pid_path:?} to contain a pid: {error}; contents: {pid_text:?}"
        )
    });
    kill_process(descendant_pid, context);
    assert!(
        elapsed < Duration::from_secs(5),
        "input: successful child with descendant {descendant_pid} holding captured pipes; expected bounded wait under 5s; actual elapsed: {elapsed:?}"
    );
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"done-out",
        "input: descendant pipe holder stdout; expected {:?}; actual: {:?}",
        b"done-out", output.stdout
    );
    assert_eq!(
        output.stderr, b"done-err",
        "input: descendant pipe holder stderr; expected {:?}; actual: {:?}",
        b"done-err", output.stderr
    );
}

#[test]
fn spawn_failure_includes_context_and_command() {
    let missing_program = TempPath::new("missing-program");
    let mut command = Command::new(missing_program.path());
    command.arg("--missing-flag");
    let context = "spawn failure self-test";
    let message = catch_panic_message(|| {
        let _ = run_command(&mut command, context);
    });
    let program = missing_program.path().display().to_string();
    assert!(
        message.contains(context),
        "input: spawn failure panic message; expected: context {context:?}; actual: {message:?}"
    );
    assert!(
        message.contains("failed to spawn command"),
        "input: spawn failure panic message; expected: spawn operation; actual: {message:?}"
    );
    assert!(
        message.contains(&program),
        "input: spawn failure panic message; expected: command {program:?}; actual: {message:?}"
    );
    assert!(
        message.contains("--missing-flag"),
        "input: spawn failure panic message; expected: command argv \"--missing-flag\"; actual: {message:?}"
    );
}

#[test]
fn interactive_wait_captures_status_and_output_with_deadline() {
    let mut command =
        shell_script("printf 'interactive-out'; printf 'interactive-err' >&2; exit 3");
    let child = RunningChild::spawn(&mut command, "interactive wait spawn");
    let output = child.wait_for(Duration::from_secs(5), "interactive wait self-test");
    assert_eq!(
        output.status.code(),
        Some(3),
        "input: interactive command; expected: exit code 3; actual: {:?}",
        output.status
    );
    assert_eq!(
        output.stdout, b"interactive-out",
        "input: interactive stdout; expected: {:?}; actual: {:?}",
        b"interactive-out", output.stdout
    );
    assert_eq!(
        output.stderr, b"interactive-err",
        "input: interactive stderr; expected: {:?}; actual: {:?}",
        b"interactive-err", output.stderr
    );
}

#[test]
fn interactive_wait_uses_default_deadline() {
    let mut command = shell_script("printf 'default-wait'");
    let child = RunningChild::spawn(&mut command, "default wait spawn");
    let output = child.wait("default wait self-test");
    assert_success(&output, "default wait self-test");
    assert_eq!(
        output.stdout, b"default-wait",
        "input: default wait stdout; expected: {:?}; actual: {:?}",
        b"default-wait", output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "input: default wait stderr; expected: empty; actual: {:?}",
        output.stderr
    );
}

#[test]
fn interactive_handle_redirects_live_output_to_files_and_kills_on_request() {
    let stdout_path = TempPath::new("stdout-log");
    let stderr_path = TempPath::new("stderr-log");
    let stdout_file =
        fs::File::create(stdout_path.path()).expect("stdout log fixture should be creatable");
    let stderr_file =
        fs::File::create(stderr_path.path()).expect("stderr log fixture should be creatable");
    let mut command = shell_script("printf 'live-out'; printf 'live-err' >&2; exec sleep 30");
    let mut child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Null,
            stdout: OutputTarget::Stdio(Stdio::from(stdout_file)),
            stderr: OutputTarget::Stdio(Stdio::from(stderr_file)),
        },
        "file output self-test",
    );
    let pid = child.pid();
    wait_until(
        Duration::from_secs(5),
        Duration::from_millis(5),
        "input: file-redirected child output; expected live bytes in log files within 5s",
        || {
            let stdout = fs::read(stdout_path.path()).unwrap_or_default();
            let stderr = fs::read(stderr_path.path()).unwrap_or_default();
            if stdout == b"live-out" && stderr == b"live-err" {
                Ok(())
            } else {
                Err(format!("actual stdout: {stdout:?}, stderr: {stderr:?}"))
            }
        },
    );
    match child.try_wait() {
        Ok(None) => {}
        Ok(Some(status)) => panic!(
            "input: file-redirected child still sleeping; expected running; actual status: {status:?}"
        ),
        Err(error) => panic!(
            "input: file-redirected child status; expected poll success; actual error: {error}"
        ),
    }
    let status = child.kill_and_reap().unwrap_or_else(|error| {
        panic!("input: file-redirected child kill; expected reap success; actual error: {error}")
    });
    assert_eq!(
        status.signal(),
        Some(libc::SIGKILL),
        "input: file-redirected child kill; expected SIGKILL status; actual: {status:?}"
    );
    wait_until_process_gone(pid, "file output self-test");
}

#[test]
fn interactive_try_wait_polls_running_and_exited_children_without_panicking() {
    let mut running_command = Command::new("sleep");
    running_command.arg("30");
    let mut running = RunningChild::spawn(&mut running_command, "running poll child");
    let poll_started = Instant::now();
    match running.try_wait() {
        Ok(None) => {}
        Ok(Some(status)) => panic!(
            "input: running sleep child; expected: still running; actual exit status: {status:?}"
        ),
        Err(error) => panic!(
            "input: running sleep child; expected: status poll to succeed; actual error: {error}"
        ),
    }
    assert!(
        poll_started.elapsed() < Duration::from_secs(5),
        "input: non-blocking status poll on sleep 30; expected: return within 5s; actual: {:?}",
        poll_started.elapsed()
    );
    running.kill();

    let mut exiting_command = shell_script("exit 7");
    let mut exiting = RunningChild::spawn(&mut exiting_command, "exited poll child");
    let status = wait_until(
        Duration::from_secs(5),
        Duration::from_millis(5),
        "input: exiting child; expected: exit within 5s",
        || match exiting.try_wait() {
            Ok(Some(status)) => Ok(status),
            Ok(None) => Err("still running".to_owned()),
            Err(error) => panic!(
                "input: exiting child; expected: status poll to succeed; actual error: {error}"
            ),
        },
    );
    assert_eq!(
        status.code(),
        Some(7),
        "input: exiting child; expected: exit code 7; actual: {status:?}"
    );
}

#[test]
fn interactive_kill_reaps_running_child() {
    let mut command = Command::new("sleep");
    command.arg("30");
    let child = RunningChild::spawn(&mut command, "explicit kill child");
    let pid = child.pid();
    assert!(
        process_exists(pid),
        "input: spawned sleep child {pid}; expected: running before kill; actual: /proc/{pid} missing"
    );
    child.kill();
    wait_until_process_gone(pid, "explicit kill self-test");
}

#[test]
fn dropping_running_child_kills_and_reaps_it() {
    let mut command = Command::new("sleep");
    command.arg("30");
    let child = RunningChild::spawn(&mut command, "drop cleanup child");
    let pid = child.pid();
    assert!(
        process_exists(pid),
        "input: spawned sleep child {pid}; expected: running before drop; actual: /proc/{pid} missing"
    );
    drop(child);
    wait_until_process_gone(pid, "drop cleanup self-test");
}

#[test]
fn polling_default_timeout_matches_shared_process_default() {
    assert_eq!(
        POLLING_DEFAULT_TIMEOUT, DEFAULT_TIMEOUT,
        "input: shared polling default; expected: process default {DEFAULT_TIMEOUT:?}; actual: {POLLING_DEFAULT_TIMEOUT:?}"
    );
    assert_eq!(
        POLLING_DEFAULT_TIMEOUT,
        Duration::from_secs(30),
        "input: shared polling default; expected: 30 seconds; actual: {POLLING_DEFAULT_TIMEOUT:?}"
    );
}

#[test]
fn polling_per_call_timeout_overrides_shared_default() {
    let missing_file = TempPath::new("poll-override-missing");
    let path = missing_file.path();
    let timeout = Duration::from_millis(40);
    let interval = Duration::from_millis(5);
    let context = "polling per-call timeout self-test";
    let started = Instant::now();
    let message = catch_panic_message(|| {
        wait_until(timeout, interval, context, || {
            if path.exists() {
                Ok(())
            } else {
                Err(format!("path {path:?} does not exist"))
            }
        });
    });
    let elapsed = started.elapsed();
    assert!(
        elapsed >= timeout,
        "input: polling per-call timeout {timeout:?}; expected: elapsed at least {timeout:?}; actual: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "input: polling per-call timeout {timeout:?}; expected: override used instead of 30s default; actual: elapsed {elapsed:?}"
    );
    let timeout_text = format!("{timeout:?}");
    assert!(
        message.contains(&timeout_text),
        "input: polling override timeout panic message; expected: timeout {timeout_text:?}; actual: {message:?}"
    );
}

#[test]
fn polling_honors_interval_and_deadline() {
    let missing_file = TempPath::new("poll-interval-missing");
    let path = missing_file.path();
    let timeout = Duration::from_millis(300);
    let interval = Duration::from_millis(150);
    let context = "polling interval and deadline self-test";
    let probes = Cell::new(0_u32);
    let started = Instant::now();
    let message = catch_panic_message(|| {
        wait_until(timeout, interval, context, || {
            probes.set(probes.get() + 1);
            if path.exists() {
                Ok(())
            } else {
                Err(format!("path {path:?} does not exist"))
            }
        });
    });
    let elapsed = started.elapsed();
    assert!(
        elapsed >= timeout,
        "input: polling timeout {timeout:?} with interval {interval:?}; expected: elapsed at least {timeout:?}; actual: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "input: polling timeout {timeout:?} with interval {interval:?}; expected: deadline honored under 5s; actual: {elapsed:?}"
    );
    let probe_count = probes.get();
    assert!(
        (1..=3).contains(&probe_count),
        "input: polling timeout {timeout:?} with interval {interval:?}; expected: at most 3 probes; actual: {probe_count} probes; panic: {message:?}"
    );
    let attempts_text = format!("attempts: {probe_count}");
    assert!(
        message.contains(&attempts_text),
        "input: polling interval panic message; expected: attempt count {attempts_text:?}; actual: {message:?}"
    );
}

#[test]
fn polling_timeout_failure_includes_context_and_attempt_diagnostics() {
    let missing_file = TempPath::new("poll-timeout-missing");
    let path = missing_file.path();
    let timeout = Duration::from_millis(60);
    let interval = Duration::from_millis(10);
    let context = "polling timeout diagnostics self-test";
    let started = Instant::now();
    let message = catch_panic_message(|| {
        wait_until(timeout, interval, context, || {
            if path.exists() {
                Ok(())
            } else {
                Err(format!("path {path:?} does not exist"))
            }
        });
    });
    let elapsed = started.elapsed();
    assert!(
        elapsed >= timeout,
        "input: polling timeout {timeout:?}; expected: elapsed at least {timeout:?}; actual: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "input: polling timeout {timeout:?}; expected: elapsed under 5s; actual: {elapsed:?}"
    );
    let timeout_text = format!("{timeout:?}");
    let interval_text = format!("{interval:?}");
    assert!(
        message.contains(context),
        "input: polling timeout panic message; expected: context {context:?}; actual: {message:?}"
    );
    assert!(
        message.contains(&timeout_text),
        "input: polling timeout panic message; expected: timeout {timeout_text:?}; actual: {message:?}"
    );
    assert!(
        message.contains(&interval_text),
        "input: polling timeout panic message; expected: interval {interval_text:?}; actual: {message:?}"
    );
    assert!(
        message.contains("attempts:"),
        "input: polling timeout panic message; expected: attempt count; actual: {message:?}"
    );
    assert!(
        message.contains("elapsed:"),
        "input: polling timeout panic message; expected: elapsed time; actual: {message:?}"
    );
    assert!(
        message.contains("probe returned false"),
        "input: polling timeout panic message; expected: probe state; actual: {message:?}"
    );
    let expected_actual = format!("path {path:?} does not exist");
    assert!(
        message.contains(&expected_actual),
        "input: polling timeout panic message; expected latest actual state {expected_actual:?}; actual: {message:?}"
    );
}

#[test]
fn polling_default_timeout_succeeds_after_path_appears() {
    let ready_file = TempPath::new("poll-state-change");
    let path = ready_file.path().to_path_buf();
    let writer_path = path.clone();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        fs::write(&writer_path, b"ready").unwrap_or_else(|error| {
            panic!("expected polling fixture file {writer_path:?} to be writable: {error}")
        });
    });
    let context = "polling state change self-test";
    wait_until_default(Duration::from_millis(5), context, || {
        if path.exists() {
            Ok(())
        } else {
            Err(format!("path {path:?} does not exist"))
        }
    });
    writer
        .join()
        .unwrap_or_else(|_| panic!("expected polling fixture writer thread to finish"));
    let contents = fs::read(&path).unwrap_or_else(|error| {
        panic!("expected polling fixture file {path:?} to be readable: {error}")
    });
    assert_eq!(
        contents, b"ready",
        "input: path {path:?} created after polling started; expected: contents {:?}; actual: {:?}",
        b"ready", contents
    );
}

#[test]
fn polling_immediate_success_returns_after_first_probe() {
    let ready_file = TempPath::new("poll-immediate");
    let path = ready_file.path();
    fs::write(path, b"ready").unwrap_or_else(|error| {
        panic!("expected polling fixture file {path:?} to be writable: {error}")
    });
    let probes = Cell::new(0_u32);
    let context = "immediate polling self-test";
    let value = wait_until(
        Duration::from_secs(1),
        Duration::from_millis(5),
        context,
        || {
            probes.set(probes.get() + 1);
            if path.exists() {
                Ok("ready")
            } else {
                Err(format!("path {path:?} does not exist"))
            }
        },
    );
    assert_eq!(
        value, "ready",
        "input: existing path {path:?}; expected returned probe value {:?}; actual: {value:?}",
        "ready"
    );
    assert_eq!(
        probes.get(),
        1,
        "input: existing path {path:?}; expected: one probe; actual: {} probes",
        probes.get()
    );
}

fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; input: command exit status; expected: success; actual: {:?}",
        output.status
    );
}
