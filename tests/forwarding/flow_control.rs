//! `flow_control` forwarding integration tests.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::harness::{
    PanicRelease, ProcessGuard, SERVER_READ_TIMEOUT, Server, WAIT_TIMEOUT, assert_exit_code,
    assert_not_contains, assert_success, bind_fake_server, client, command_payload,
    controlled_pipe, credit_payload, decode_exit_status_payload, exit_status_payload, frame,
    host_shell, raw_handshake, read_command_on_stream, read_pid_file, read_test_frame,
    server_handshake_on_stream, server_hello_payload, wait_for_path, wait_for_stderr_contains,
    wait_until_process_gone,
};
use crate::support::process::{
    ChildIo, OutputTarget, RunningChild, StdinInput, run_command, run_command_with_stdin,
};
use crate::support::workspace::Workspace;
use crate::wire;

fn default_pipe_capacity(context: &str) -> usize {
    let pipe = controlled_pipe(context);
    // SAFETY: `pipe.reader` owns an open pipe read descriptor and
    // `F_GETPIPE_SZ` reads its capacity without further arguments.
    let capacity = unsafe { libc::fcntl(pipe.reader.as_raw_fd(), libc::F_GETPIPE_SZ) };
    assert!(
        capacity > 0,
        "{context}; expected positive default pipe capacity; actual: {capacity}"
    );
    usize::try_from(capacity).unwrap_or(0)
}

fn decode_credit_payload(payload: &[u8]) -> u32 {
    let bytes: [u8; 4] = payload
        .try_into()
        .unwrap_or_else(|_| panic!("expected 4-byte credit payload; actual: {payload:?}"));
    u32::from_le_bytes(bytes)
}

#[test]
fn server_rejects_stdin_data_beyond_granted_credit_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release-overrun");
    let _release_guard = PanicRelease::new(release);
    let script = workspace.install_script_in(
        &root,
        "credit-overrun-command",
        &host_shell(),
        r#"printf '%s\n' "$$" > child.pid
: > started
while [ ! -e release-overrun ]; do
  sleep 0.02
done"#,
    );
    let follow_up = workspace.install_script_in(
        &root,
        "after-overrun",
        &host_shell(),
        "printf 'after-overrun\\n'",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: raw client sends stdin data beyond actually granted credit";

    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual kind: 0x{hello_kind:02x}",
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

    let pipe_capacity = default_pipe_capacity(context);
    let replenish = 64 * 1024_usize;
    let max_granted = wire::INITIAL_CREDIT + (pipe_capacity / replenish) * replenish;
    let frames_to_send = max_granted / wire::MAX_PAYLOAD + 2;
    let payload = vec![b'c'; wire::MAX_PAYLOAD];
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("credit-overrun stream should accept write timeout");
    for index in 0..frames_to_send {
        let frame = frame(wire::KIND_STDIN_DATA, &payload);
        if let Err(error) = stream.write_all(&frame) {
            assert!(
                index > 0,
                "{context}; expected server to accept stdin frames until credit overrun; actual write error on frame {index}: {error}"
            );
            break;
        }
    }

    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        &format!("{context}; overrun must terminate command group"),
    );
    wait_for_stderr_contains(
        &server,
        "malformed frame: peer exceeded granted stdin credit",
        &format!("{context}; server must reject overrun as malformed"),
    );
    assert_not_contains(
        &server.stderr_bytes(),
        b"peer sent",
        &format!("{context}; overrun rejection must not echo wire byte counts"),
    );
    drop(stream);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after credit overrun",
    );
    assert_success(
        &output,
        "input: follow-up command after credit overrun; expected server still serving",
    );
    assert_eq!(
        output.stdout,
        b"after-overrun\n",
        "input: follow-up command after credit overrun; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"after-overrun\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "wire workflow checks initial window, blocking, replenishment, and exit"
)]
fn server_bounds_output_to_initial_credit_until_client_grants_more() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "large-output",
        &host_shell(),
        &format!("head -c {} /dev/zero", wire::OUTPUT_BYTES_OVER_WINDOW),
    );
    let _server = Server::start(&workspace, &root);
    let (mut stream, (hello_kind, hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "test handshake expected server hello kind; actual kind: 0x{hello_kind:02x}"
    );
    assert_eq!(
        hello_payload,
        server_hello_payload(wire::VERSION),
        "test handshake expected matching server version; actual: {hello_payload:?}"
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

    let mut received = Vec::new();
    while received.len() < wire::INITIAL_CREDIT {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("server should send stdout frame")
            .expect("server must keep sending stdout until the credit window is exhausted");
        assert_eq!(
            kind,
            wire::KIND_STDOUT_DATA,
            "expected stdout data while draining initial credit; actual kind: 0x{kind:02x}"
        );
        received.extend_from_slice(&payload);
    }
    assert_eq!(
        received.len(),
        wire::INITIAL_CREDIT,
        "server must send exactly the initial credit window before blocking; actual bytes: {}",
        received.len()
    );

    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .expect("test stream should accept short read timeout");
    match read_test_frame(&mut stream) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) => {}
        other => panic!(
            "expected no server frames after initial credit window was exhausted; actual: {other:?}"
        ),
    }
    stream
        .set_read_timeout(Some(SERVER_READ_TIMEOUT))
        .expect("test stream should restore read timeout");

    stream
        .write_all(&frame(
            wire::KIND_CREDIT,
            &credit_payload(u32::try_from(wire::INITIAL_CREDIT).expect("credit fits in u32")),
        ))
        .expect("raw credit frame should be writable");

    let exit_code;
    loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("server should send frames after credit grant")
            .expect("server must send exit status after credited output");
        match kind {
            wire::KIND_STDOUT_DATA => received.extend_from_slice(&payload),
            wire::KIND_EXIT_STATUS => {
                let (status_kind, value) = decode_exit_status_payload(&payload);
                assert_eq!(
                    status_kind, 0,
                    "expected normal exit status after output; actual: {status_kind}"
                );
                exit_code = value;
                break;
            }
            other => panic!("unexpected frame kind 0x{other:02x} after credit grant"),
        }
    }
    assert_eq!(
        exit_code, 0,
        "input: child producing credited output; expected exit code 0; actual: {exit_code}"
    );
    assert_eq!(
        received.len(),
        wire::OUTPUT_BYTES_OVER_WINDOW,
        "server must deliver all output once credit is granted; actual bytes: {}",
        received.len()
    );
    assert!(
        received.iter().all(|byte| *byte == 0),
        "input: {} credited stdout bytes; expected: all zero bytes; actual nonzero byte count: {}",
        received.len(),
        received.iter().filter(|byte| **byte != 0).count()
    );
}

#[test]
fn client_bounds_stdin_to_initial_credit_until_server_grants_more() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let fake = bind_fake_server(&root, |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);

        let mut received = Vec::new();
        while received.len() < wire::INITIAL_CREDIT {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read stdin frame")
                .expect("client must send stdin data up to its credit window");
            assert_eq!(
                kind,
                wire::KIND_STDIN_DATA,
                "expected client stdin data frame; actual kind: 0x{kind:02x}"
            );
            received.extend_from_slice(&payload);
        }
        assert_eq!(
            received.len(),
            wire::INITIAL_CREDIT,
            "client must send exactly the initial credit window before blocking; actual bytes: {}",
            received.len()
        );

        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("fake server stream should accept short read timeout");
        match read_test_frame(&mut stream) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Ok(Some((kind, payload))) => panic!(
                "client sent data beyond the granted stdin credit: kind 0x{kind:02x}, {} bytes",
                payload.len()
            ),
            other => {
                panic!("expected client to block on stdin credit; actual read result: {other:?}")
            }
        }
        stream
            .set_read_timeout(Some(SERVER_READ_TIMEOUT))
            .expect("fake server stream should restore read timeout");

        stream
            .write_all(&frame(wire::KIND_CREDIT, &credit_payload(64 * 1024)))
            .expect("fake server should grant replacement stdin credit");
        let mut resumed = 0_usize;
        while resumed < 64 * 1024 {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read resumed stdin frame")
                .expect("client must send stdin data after receiving replacement credit");
            assert_eq!(
                kind,
                wire::KIND_STDIN_DATA,
                "expected client stdin data after credit grant; actual kind: 0x{kind:02x}"
            );
            resumed += payload.len();
        }
        assert_eq!(
            resumed,
            64 * 1024,
            "client must send only the newly granted credit; actual bytes: {resumed}"
        );

        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(5)))
            .expect("fake server should send exit status");
    });

    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("/bin/true");
    let output = run_command_with_stdin(
        &mut command,
        StdinInput::Bytes(vec![b'a'; 256 * 16 * 1024]),
        "moat client should exit after fake server exit frame",
    );
    fake.join().expect("fake credit server should finish");

    assert_exit_code(
        &output,
        5,
        "input: server grants partial stdin credit then exits 5",
    );
    assert!(
        output.stderr.is_empty(),
        "expected no client diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_answers_probe_while_output_blocked_and_ignores_frames_after_exit() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let output_payload: Vec<u8> = (0..wire::INITIAL_CREDIT)
        .map(|index| u8::try_from((index * 17 + 3) % 251).expect("pattern byte fits u8"))
        .collect();
    let expected_output = output_payload.clone();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        for chunk in output_payload.chunks(16 * 1024) {
            stream
                .write_all(&frame(wire::KIND_STDOUT_DATA, chunk))
                .expect("fake server should send blocked stdout data");
        }
        stream
            .write_all(&frame(wire::KIND_PROBE, &[]))
            .expect("fake server should send probe while client output is blocked");
        loop {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read client frame while waiting for pong")
                .expect("client must keep responding while output is blocked");
            match kind {
                wire::KIND_PONG => {
                    assert!(
                        payload.is_empty(),
                        "input: probe response; expected: empty pong payload; actual: {payload:?}"
                    );
                    break;
                }
                wire::KIND_CREDIT => {
                    let credit = decode_credit_payload(&payload);
                    assert!(
                        credit > 0,
                        "input: client credit frame; expected: nonzero credit; actual: {credit}"
                    );
                }
                wire::KIND_STDIN_DATA | wire::KIND_STDIN_EOF => {}
                other => {
                    panic!("unexpected client frame kind 0x{other:02x} while waiting for pong")
                }
            }
        }
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(9)))
            .expect("fake server should send exit status");
        let _ = stream.write_all(&frame(wire::KIND_STDOUT_DATA, b"after-exit"));
        let _ = stream.write_all(&frame(0x7f, b"unexpected-after-exit"));
    });

    let pipe = controlled_pipe("client blocked stdout probe");
    let mut stdout = pipe.reader;
    let stdout_writer = pipe.writer;
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("/bin/true");
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Null,
            stdout: OutputTarget::Stdio(Stdio::from(stdout_writer)),
            stderr: OutputTarget::Capture,
        },
        "moat client should spawn",
    );
    drop(command);
    fake.join()
        .expect("fake probe server should finish while client output is blocked");

    let mut actual_output = Vec::new();
    stdout
        .read_to_end(&mut actual_output)
        .expect("test should read blocked client stdout after probe handling");
    let output = child.wait_for(WAIT_TIMEOUT, "moat client should exit after stdout drains");

    assert_exit_code(
        &output,
        9,
        "input: probe while output blocked then exit 9 and post-exit frames",
    );
    assert_eq!(
        actual_output,
        expected_output,
        "input: 256 KiB blocked stdout; expected: complete ordered bytes; actual length: {}",
        actual_output.len()
    );
    assert!(
        output.stderr.is_empty(),
        "post-exit frames must be ignored without diagnostics; actual stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn slow_stdin_producer_backpressures_and_preserves_byte_order() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "wait-then-record-stdin",
        &host_shell(),
        "while [ ! -e \"$1\" ]; do sleep 0.01; done\ncat > \"$2\"",
    );
    let marker = root.join("stdin-reader-ready");
    let recorded = root.join("recorded-stdin.bin");
    let payload: Vec<u8> = (0..(wire::INITIAL_CREDIT * 4 + 777))
        .map(|index| u8::try_from((index * 37 + 11) % 251).expect("pattern byte fits u8"))
        .collect();
    let _server = Server::start(&workspace, &root);

    let pipe = controlled_pipe("slow stdin producer");
    let stdin_reader = pipe.reader;
    let mut stdin_writer = pipe.writer;
    let mut command = client(&workspace, &root);
    command
        .current_dir(&root)
        .arg(&script)
        .arg(&marker)
        .arg(&recorded);
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(Stdio::from(stdin_reader)),
            stdout: OutputTarget::Stdio(Stdio::null()),
            stderr: OutputTarget::Capture,
        },
        "moat client should spawn",
    );
    drop(command);
    let writer_payload = payload.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let input_writer = thread::spawn(move || {
        let result = stdin_writer.write_all(&writer_payload);
        let _ = done_tx.send(result.is_ok());
    });

    match done_rx.recv_timeout(Duration::from_millis(300)) {
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        Ok(result) => panic!(
            "stdin writer completed ({result}) before child read input; expected flow-control backpressure"
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("stdin writer disappeared before reporting completion");
        }
    }

    fs::write(&marker, b"").expect("test should create stdin reader marker");
    let completed = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("stdin writer should complete after child starts reading");
    assert!(
        completed,
        "input: {} byte payload; expected: stdin writer succeeds; actual: write failed",
        payload.len()
    );
    input_writer
        .join()
        .expect("test stdin writer thread should finish");

    let output = child.wait_for(WAIT_TIMEOUT, "moat client should finish after stdin EOF");
    assert_success(
        &output,
        "input: large patterned stdin after reader becomes ready",
    );
    assert!(
        output.stderr.is_empty(),
        "expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = fs::read(&recorded).expect("child should record forwarded stdin bytes");
    assert_eq!(
        actual,
        payload,
        "input: {} patterned stdin bytes; expected identical forwarded order",
        payload.len()
    );
}

#[test]
fn slow_stdout_consumer_backpressures_without_losing_bytes() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let source = root.join("source-output.bin");
    let payload: Vec<u8> = (0..(wire::INITIAL_CREDIT * 4 + 999))
        .map(|index| u8::try_from((index * 29 + 7) % 251).expect("pattern byte fits u8"))
        .collect();
    fs::write(&source, &payload).expect("test should write source output file");
    let script = workspace.install_script_in(
        &root,
        "wait-output-backpressure",
        &host_shell(),
        ": > \"$1\"\ncat \"$3\"\n: > \"$2\"",
    );
    let started = root.join("output-started");
    let done = root.join("output-done");
    let _server = Server::start(&workspace, &root);

    let pipe = controlled_pipe("slow stdout consumer");
    let mut stdout = pipe.reader;
    let stdout_writer = pipe.writer;
    let mut command = client(&workspace, &root);
    command
        .current_dir(&root)
        .arg(&script)
        .arg(&started)
        .arg(&done)
        .arg(&source);
    let mut child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Null,
            stdout: OutputTarget::Stdio(Stdio::from(stdout_writer)),
            stderr: OutputTarget::Capture,
        },
        "moat client should spawn",
    );
    drop(command);
    wait_for_path(&started, "child should start writing output");
    let observation_started = Instant::now();
    let observation_deadline = observation_started + Duration::from_millis(300);
    loop {
        let done_exists = done.exists();
        assert!(
            !done_exists,
            "input: {} byte child output with unconsumed stdout pipe; expected: done marker {done:?} absent while blocked; actual: marker exists after {:?}",
            payload.len(),
            observation_started.elapsed()
        );
        let client_status = child.try_wait().expect("client status should be readable");
        assert!(
            client_status.is_none(),
            "input: {} byte child output with unconsumed stdout pipe; expected: client still running; actual status: {client_status:?} after {:?}",
            payload.len(),
            observation_started.elapsed()
        );
        if Instant::now() >= observation_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let mut actual = Vec::new();
    stdout
        .read_to_end(&mut actual)
        .expect("test should drain blocked client stdout");
    let output = child.wait_for(
        WAIT_TIMEOUT,
        "moat client should finish after stdout is consumed",
    );

    assert_success(
        &output,
        "input: large patterned stdout after consumer drains",
    );
    assert!(
        output.stderr.is_empty(),
        "expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        actual,
        payload,
        "input: {} patterned stdout bytes; expected identical forwarded order; actual length: {}",
        payload.len(),
        actual.len()
    );
    let done_exists = done.exists();
    assert!(
        done_exists,
        "input: drained {} byte stdout; expected done marker {done:?} after child resumes; actual exists: {done_exists}",
        payload.len()
    );
}
