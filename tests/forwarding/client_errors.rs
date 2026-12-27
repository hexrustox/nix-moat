//! `client_errors` forwarding integration tests.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::io::AsRawFd;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use crate::harness::{
    assert_contains, assert_empty_stdout, assert_exit_code, bind_fake_server, client, frame,
    read_command_on_stream, read_test_frame, server_handshake_on_stream, server_hello_payload,
};
use crate::support::process::{StdinInput, run_command, run_command_with_stdin};
use crate::support::workspace::Workspace;
use crate::wire;

#[test]
fn client_reports_incompatible_old_server_with_manual_teardown_hint() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let fake = bind_fake_server(&root, |mut stream| {
        let _ = read_test_frame(&mut stream);
        let _ = stream.shutdown(Shutdown::Write);
    });

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("/bin/true"),
        "moat client should run",
    );
    fake.join().expect("fake old server should finish");

    let context = "input: old server accepts and closes without hello";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("incompatible moat server"),
        "{context}; expected incompatible moat server summary; actual: {stderr:?}"
    );
    assert!(
        stderr.contains("manual teardown"),
        "{context}; expected manual teardown hint; actual: {stderr:?}"
    );
}

#[test]
fn client_reports_server_protocol_version_mismatch_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let fake = bind_fake_server(&root, |mut stream| {
        let (kind, _) = read_test_frame(&mut stream)
            .expect("fake server should read client hello")
            .expect("client hello must arrive");
        assert_eq!(
            kind,
            wire::KIND_CLIENT_HELLO,
            "fake server expected client hello frame kind; actual: {kind:?}"
        );
        stream
            .write_all(&frame(
                wire::KIND_SERVER_HELLO,
                &server_hello_payload(wire::VERSION + 1),
            ))
            .expect("fake server should send mismatched server hello");
    });

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("/bin/true"),
        "moat client should run",
    );
    fake.join()
        .expect("fake version-mismatch server should finish");

    let context = "input: server sends protocol version 2";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("incompatible moat server") && stderr.contains("version"),
        "{context}; expected structured version mismatch diagnostic; actual: {stderr:?}"
    );
    assert!(
        stderr.contains("manual teardown"),
        "{context}; expected manual teardown hint; actual: {stderr:?}"
    );
}

#[test]
fn client_reports_connection_loss_mid_command_after_partial_output() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let fake = bind_fake_server(&root, |mut stream| {
        let (kind, _) = read_test_frame(&mut stream)
            .expect("fake server should read client hello")
            .expect("client hello must arrive");
        assert_eq!(
            kind,
            wire::KIND_CLIENT_HELLO,
            "fake server expected client hello frame kind; actual: {kind:?}"
        );
        stream
            .write_all(&frame(
                wire::KIND_SERVER_HELLO,
                &server_hello_payload(wire::VERSION),
            ))
            .expect("fake server should send server hello");
        let (kind, _) = read_test_frame(&mut stream)
            .expect("fake server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake server expected command frame kind; actual: {kind:?}"
        );
        stream
            .write_all(&frame(wire::KIND_STDOUT_DATA, b"partial-out"))
            .expect("fake server should send partial stdout");
        stream
            .shutdown(Shutdown::Write)
            .expect("fake server should half-close its write side");
        let mut discarded = Vec::new();
        let _ = stream.read_to_end(&mut discarded);
    });

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("/bin/true"),
        "moat client should run",
    );
    fake.join()
        .expect("fake connection-loss server should finish");

    let context = "input: server sends partial output then closes before exit frame";
    assert_exit_code(&output, 1, context);
    assert_eq!(
        output.stdout, b"partial-out",
        "{context}; already-delivered partial output must reach client stdout; actual: {:?}",
        output.stdout
    );
    assert_contains(
        &output.stderr,
        "moat: cannot receive exit status from moat server:",
        &format!("{context}; expected structured connection-loss diagnostic"),
    );
}

#[test]
fn client_reports_handshake_transport_failure_without_manual_teardown_hint() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let fake = bind_fake_server(&root, |stream| {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        let length = libc::socklen_t::try_from(std::mem::size_of::<libc::linger>())
            .expect("linger option size should fit socklen_t");
        // SAFETY: `stream` is an open Unix socket and `linger` is a valid
        // option value of the stated length.
        let result = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                std::ptr::from_ref(&linger).cast(),
                length,
            )
        };
        assert_eq!(
            result,
            0,
            "input: fake server Unix stream; expected SO_LINGER reset setup result 0; actual: {result}, error: {:?}",
            io::Error::last_os_error()
        );
        drop(stream);
    });

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("/bin/true"),
        "moat client should run",
    );
    fake.join().expect("fake reset server should finish");

    let context = "input: server drops connection abruptly during client hello";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefixes = [
        "moat: cannot receive moat server hello: ",
        "moat: cannot send moat client hello: ",
    ];
    assert!(
        expected_prefixes
            .iter()
            .any(|prefix| stderr.starts_with(prefix)),
        "{context}; expected structured transport diagnostic; expected prefix one of {expected_prefixes:?}; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("incompatible moat server"),
        "{context}; expected no incompatible-moat-server summary for transport failure; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("manual teardown"),
        "{context}; expected no manual teardown hint for transport failure; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("moat server hello: cannot")
            && !stderr.contains("moat client hello: cannot"),
        "{context}; expected no nested chained cannot cause; actual stderr: {stderr:?}"
    );
}

#[test]
fn client_reports_stdin_read_error_as_structured_exit_one_and_sends_eof() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let (eof_tx, eof_rx) = mpsc::channel();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        loop {
            match read_test_frame(&mut stream) {
                Ok(Some((kind, payload))) if kind == wire::KIND_STDIN_EOF => {
                    let _ = eof_tx.send(payload.is_empty());
                    let mut discarded = Vec::new();
                    let _ = stream.read_to_end(&mut discarded);
                    return;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let _ = eof_tx.send(false);
                    return;
                }
            }
        }
    });
    let stdin_directory = root.join("stdin-directory");
    fs::create_dir(&stdin_directory).expect("test stdin directory should be creatable");
    let directory_stdin = File::open(&stdin_directory).expect("test stdin directory should open");
    let context = "input: client stdin is a directory descriptor";

    let output = run_command_with_stdin(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("/bin/true"),
        StdinInput::Stdio(Stdio::from(directory_stdin)),
        context,
    );
    fake.join().expect("fake stdin-error server should finish");

    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat: cannot read 'stdin': "),
        "{context}; expected structured stdin read diagnostic; actual stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("Is a directory"),
        "{context}; expected directory-read OS error cause; actual stderr: {stderr:?}"
    );
    let sent_empty_eof = eof_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|error| {
            panic!("{context}; expected client to send stdin EOF frame; actual wait error: {error}")
        });
    assert!(
        sent_empty_eof,
        "{context}; expected empty STDIN_EOF frame before closing; actual sent_empty_eof: {sent_empty_eof}"
    );
}
