//! `server_protocol` forwarding integration tests.

use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

use crate::harness::{
    PanicRelease, ProcessGuard, Server, assert_contains, assert_exit_code, assert_success,
    bind_fake_server, client, client_hello_payload, collect_data, command_payload,
    connect_with_timeout, count_occurrences, decode_exit_status_payload, frame, frame_header,
    host_shell, raw_exchange, raw_exit_code, raw_handshake, raw_session, read_command_on_stream,
    read_pid_file, read_test_frame, server_handshake_on_stream, server_hello_payload,
    wait_for_path, wait_for_stderr_contains, wait_for_stderr_occurrences, wait_until_process_gone,
};
use crate::support::process::run_command;
use crate::support::workspace::Workspace;
use crate::wire;

fn encode_old_argv_payload(arguments: &[&[u8]]) -> Vec<u8> {
    let mut payload = u32::try_from(arguments.len())
        .expect("old argv count should fit in u32")
        .to_le_bytes()
        .to_vec();
    for argument in arguments {
        payload.extend_from_slice(
            &u32::try_from(argument.len())
                .expect("old argument length should fit in u32")
                .to_le_bytes(),
        );
        payload.extend_from_slice(argument);
    }
    payload
}

#[test]
fn server_rejects_client_version_mismatch_and_bad_magic_with_logs() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "after-handshake-reject",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start(&workspace, &root);

    let mut wrong_version = connect_with_timeout(&root);
    wrong_version
        .write_all(&frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION + 1),
        ))
        .expect("wrong-version hello should be writable");
    wrong_version
        .shutdown(Shutdown::Write)
        .expect("wrong-version stream should half-close");
    let mut response = Vec::new();
    wrong_version
        .read_to_end(&mut response)
        .expect("wrong-version response should be readable");
    assert_eq!(
        response,
        frame(
            wire::KIND_SERVER_HELLO,
            &server_hello_payload(wire::VERSION)
        ),
        "server must advertise its version to a mismatched client; actual: {response:?}"
    );

    let mut wrong_magic = client_hello_payload(wire::VERSION);
    wrong_magic[0] ^= 0xff;
    let response = raw_exchange(&root, &frame(wire::KIND_CLIENT_HELLO, &wrong_magic));
    assert!(
        response.is_empty(),
        "server must close without executing on bad magic; actual: {response:?}"
    );

    let expected_version_mismatch = format!(
        "client protocol version {} does not match server version {}",
        wire::VERSION + 1,
        wire::VERSION
    );
    wait_for_stderr_contains(
        &server,
        &expected_version_mismatch,
        "server must log client version mismatch",
    );
    wait_for_stderr_contains(
        &server,
        "client hello magic does not match",
        "server must log bad client magic",
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );
    assert_success(
        &output,
        "server must keep serving after handshake rejections",
    );
    assert_eq!(
        output.stdout, b"served\n",
        "valid command must run after handshake rejections; actual: {:?}",
        output.stdout
    );
}

#[test]
fn server_rejects_old_argv_only_payload_without_executing() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let marker = root.join("old-argv-marker");
    let marker_value = marker.to_string_lossy().into_owned();
    let script = workspace.install_script_in(
        &root,
        "old-argv-command",
        &host_shell(),
        &format!(": > '{}'", marker_value.replace('\'', "'\\''")),
    );
    let server = Server::start(&workspace, &root);
    let old_payload = encode_old_argv_payload(&[script.as_os_str().as_bytes()]);

    let response = raw_exchange(&root, &old_payload);

    assert!(
        response.is_empty(),
        "new server must close old argv-only connection without response; actual: {response:?}"
    );
    let marker_exists = marker.exists();
    assert!(
        !marker_exists,
        "input: old argv-only bytes; expected marker {marker:?} absent; actual marker_exists: {marker_exists}"
    );
    let stderr = server.stderr_text();
    assert!(
        stderr.contains("rejected connection")
            && (stderr.contains("oversized") || stderr.contains("malformed")),
        "new server must log old connection rejection; actual stderr: {stderr:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow exercises every rejected frame class then server recovery"
)]
fn server_rejects_malformed_truncated_and_oversized_frames_while_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "after-bad-frames",
        &host_shell(),
        "printf 'after-bad\\n'",
    );
    let server = Server::start(&workspace, &root);

    let malformed = frame(
        wire::KIND_COMMAND,
        &command_payload(
            &[script.as_os_str().as_bytes()],
            root.as_os_str().as_bytes(),
            &[],
        ),
    );
    let wrong_kind_response = raw_exchange(&root, &malformed);
    assert!(
        wrong_kind_response.is_empty(),
        "unexpected frame kind must close connection without response; actual: {wrong_kind_response:?}"
    );

    let bad_command = frame(wire::KIND_COMMAND, b"garbage");
    let bad_command_responses = raw_session(&root, &[bad_command]);
    assert!(
        bad_command_responses.is_empty(),
        "malformed command frame must produce no response frames; actual: {bad_command_responses:?}"
    );

    let mut truncated = connect_with_timeout(&root);
    truncated
        .write_all(&frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION),
        ))
        .expect("truncated test handshake should write client hello");
    let hello = read_test_frame(&mut truncated)
        .expect("truncated test should read server hello")
        .expect("truncated test expected server hello");
    assert_eq!(
        hello.0,
        wire::KIND_SERVER_HELLO,
        "truncated test expected server hello kind; actual: {:?}",
        hello.0
    );
    let mut partial_command = frame_header(wire::KIND_COMMAND, 10);
    partial_command.extend_from_slice(b"ab");
    truncated
        .write_all(&partial_command)
        .expect("truncated command bytes should be writable");
    drop(truncated);

    let oversized_data_header = frame_header(
        wire::KIND_STDIN_DATA,
        u32::try_from(wire::MAX_PAYLOAD + 1).expect("payload limit should fit in u32"),
    );
    let mut oversized_data = connect_with_timeout(&root);
    oversized_data
        .write_all(&frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION),
        ))
        .expect("oversized data test handshake should write client hello");
    let hello = read_test_frame(&mut oversized_data)
        .expect("oversized data test should read server hello")
        .expect("oversized data test expected server hello");
    assert_eq!(
        hello.0,
        wire::KIND_SERVER_HELLO,
        "oversized data test expected server hello kind; actual: {:?}",
        hello.0
    );
    oversized_data
        .write_all(&oversized_data_header)
        .expect("oversized data header should be writable");
    drop(oversized_data);

    let oversized_command_length = u32::try_from(wire::MAX_COMMAND_FRAME - wire::HEADER_BYTES + 1)
        .expect("oversized command length should fit in u32");
    let oversized_command_header = frame_header(wire::KIND_COMMAND, oversized_command_length);
    let mut oversized_command = connect_with_timeout(&root);
    oversized_command
        .write_all(&frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION),
        ))
        .expect("oversized command test handshake should write client hello");
    let hello = read_test_frame(&mut oversized_command)
        .expect("oversized command test should read server hello")
        .expect("oversized command test expected server hello");
    assert_eq!(
        hello.0,
        wire::KIND_SERVER_HELLO,
        "oversized command test expected server hello kind; actual: {:?}",
        hello.0
    );
    oversized_command
        .write_all(&oversized_command_header)
        .expect("oversized command header should be writable");
    drop(oversized_command);

    wait_for_stderr_contains(
        &server,
        "malformed frame",
        "server must log malformed frames",
    );
    wait_for_stderr_contains(
        &server,
        "truncated frame",
        "server must log truncated frames",
    );
    wait_for_stderr_occurrences(
        &server,
        b"oversized frame",
        2,
        "server must log both data and command oversized frames",
    );
    let stderr = server.stderr_bytes();
    let oversized_count = count_occurrences(&stderr, b"oversized frame");
    assert!(
        oversized_count >= 2,
        "server must log both data and command oversized frames; actual count: {oversized_count}; stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );
    assert_success(&output, "server must keep serving after malformed frames");
    assert_eq!(
        output.stdout, b"after-bad\n",
        "valid command must run after malformed frames; actual: {:?}",
        output.stdout
    );
}

#[test]
fn server_accepts_valid_raw_command_below_one_mebibyte_cap() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script =
        workspace.install_script_in(&root, "count-args", &host_shell(), "printf '%s' \"$#\"");
    let server = Server::start(&workspace, &root);

    let mut arguments: Vec<Vec<u8>> = vec![script.as_os_str().as_bytes().to_vec()];
    for _ in 0..100 {
        arguments.push(vec![b'x'; 8_000]);
    }
    let borrowed: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
    let payload = command_payload(&borrowed, root.as_os_str().as_bytes(), &[]);
    let total_frame_bytes = wire::HEADER_BYTES + payload.len();
    assert!(
        total_frame_bytes < wire::MAX_COMMAND_FRAME && total_frame_bytes > 800_000,
        "precondition: expected command frame in (800_000, {}) bytes; actual: {total_frame_bytes}",
        wire::MAX_COMMAND_FRAME
    );

    let responses = raw_session(&root, &[frame(wire::KIND_COMMAND, &payload)]);

    let exit_code = raw_exit_code(&responses);
    assert_eq!(
        exit_code,
        Some(0),
        "input: raw valid command below 1 MiB cap; expected exit code 0; actual: {exit_code:?}"
    );
    let actual_stdout = collect_data(&responses, wire::KIND_STDOUT_DATA);
    assert_eq!(
        actual_stdout,
        b"100",
        "input: 100 forwarded arguments; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"100"),
        String::from_utf8_lossy(&actual_stdout)
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "input: raw valid command output; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
fn client_rejects_unexpected_server_frame_with_structured_error() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let fake = bind_fake_server(&root, |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        stream
            .write_all(&frame(wire::KIND_STDIN_DATA, b"unexpected"))
            .expect("fake server should send unexpected frame");
    });

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("/bin/true"),
        "moat client should run",
    );
    fake.join()
        .expect("fake unexpected-frame server should finish");

    let context = "input: server sends client-only stdin frame to client";
    assert_exit_code(&output, 1, context);
    assert_contains(
        &output.stderr,
        "moat: cannot interpret frame from moat server:",
        &format!("{context}; expected structured protocol diagnostic"),
    );
}

#[test]
fn server_closes_connection_after_exit_frame_when_client_keeps_write_open() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script =
        workspace.install_script_in(&root, "exit-and-close", &host_shell(), "printf 'bye\\n'");
    let follow_up =
        workspace.install_script_in(&root, "after-close", &host_shell(), "printf 'followed\\n'");
    let _server = Server::start(&workspace, &root);
    let context = "input: raw client keeps its write side open after command exit";

    let (mut stream, (hello_kind, hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    assert_eq!(
        hello_payload,
        server_hello_payload(wire::VERSION),
        "{context}; expected server hello payload {:?}; actual: {hello_payload:?}",
        server_hello_payload(wire::VERSION)
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");

    let mut saw_stdout = Vec::new();
    loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read frames after command exit")
            .expect("server must send output and exit status before closing");
        match kind {
            wire::KIND_STDOUT_DATA => saw_stdout.extend_from_slice(&payload),
            wire::KIND_EXIT_STATUS => {
                assert_eq!(
                    decode_exit_status_payload(&payload),
                    (0, 0),
                    "{context}; expected exit status (0, 0); actual payload: {payload:?}"
                );
                break;
            }
            other => panic!(
                "{context}; expected stdout or exit status frame; actual kind: 0x{other:02x}"
            ),
        }
    }
    assert_eq!(
        saw_stdout,
        b"bye\n",
        "{context}; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"bye\n"),
        String::from_utf8_lossy(&saw_stdout)
    );

    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("raw stream should accept close-read timeout");
    let mut byte = [0_u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => {}
        Ok(bytes_read) => panic!(
            "{context}; expected server to close connection after exit frame; actual: read {bytes_read} byte(s): {byte:?}"
        ),
        Err(error) => panic!(
            "{context}; expected server to close connection after exit frame; actual read error: {error}"
        ),
    }

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after server closed exited connection",
    );
    assert_success(
        &output,
        "input: follow-up command after exited connection closed; expected server still serving",
    );
    assert_eq!(
        output.stdout,
        b"followed\n",
        "input: follow-up command after exited connection closed; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"followed\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_rejects_non_empty_pong_during_command_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release-pong");
    let _release_guard = PanicRelease::new(release);
    let script = workspace.install_script_in(
        &root,
        "pong-command",
        &host_shell(),
        r#"printf '%s\n' "$$" > child.pid
: > started
while [ ! -e release-pong ]; do
  sleep 0.02
done"#,
    );
    let follow_up =
        workspace.install_script_in(&root, "after-pong", &host_shell(), "printf 'after-pong\\n'");
    let server = Server::start(&workspace, &root);
    let context = "input: client sends non-empty pong payload during command";

    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    wait_for_path(&root.join("started"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    stream
        .write_all(&frame(wire::KIND_PONG, b"unexpected"))
        .expect("non-empty pong frame should be writable");

    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        &format!("{context}; malformed pong must terminate child group"),
    );
    wait_for_stderr_contains(
        &server,
        "malformed frame: pong payload is not empty",
        &format!("{context}; server must log rejected non-empty pong"),
    );
    drop(stream);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after malformed pong",
    );
    assert_success(
        &output,
        "input: follow-up command after malformed pong; expected server still serving",
    );
    assert_eq!(
        output.stdout,
        b"after-pong\n",
        "input: follow-up command after malformed pong; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"after-pong\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}
