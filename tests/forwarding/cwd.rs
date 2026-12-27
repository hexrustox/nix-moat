//! `cwd` forwarding integration tests.

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::process::Stdio;

use crate::harness::{
    Server, assert_empty_stdout, assert_exit_code, assert_success, bind_fake_server, client,
    command_payload, exit_status_payload, find_frame, frame, host_shell, raw_session,
    read_command_on_stream, read_test_frame, server_handshake_on_stream, wait_for_stderr_contains,
};
use crate::support::process::run_command;
use crate::support::workspace::Workspace;
use crate::wire;

fn error_payload(kind: u8, message: &str) -> Vec<u8> {
    let mut payload = vec![kind];
    payload.extend_from_slice(message.as_bytes());
    payload
}

fn command_cwd(payload: &[u8]) -> Vec<u8> {
    fn read_u32(cursor: &mut &[u8], context: &str) -> u32 {
        let bytes: [u8; 4] = cursor
            .get(..4)
            .unwrap_or_else(|| panic!("{context}: command payload should have four length bytes"))
            .try_into()
            .expect("four bytes should convert into a u32 array");
        *cursor = &cursor[4..];
        u32::from_le_bytes(bytes)
    }

    let mut cursor = payload;
    let argument_count = usize::try_from(read_u32(&mut cursor, "argument count"))
        .expect("argument count should fit in usize");
    for _ in 0..argument_count {
        let length = usize::try_from(read_u32(&mut cursor, "argument length"))
            .expect("argument length should fit in usize");
        assert!(
            cursor.len() >= length,
            "input: command payload argument length {length}; expected: remaining bytes >= {length}; actual remaining bytes: {}",
            cursor.len()
        );
        cursor = &cursor[length..];
    }
    let length = usize::try_from(read_u32(&mut cursor, "cwd length"))
        .expect("cwd length should fit in usize");
    assert!(
        cursor.len() >= length,
        "input: command payload cwd length {length}; expected: remaining bytes >= {length}; actual remaining bytes: {}",
        cursor.len()
    );
    cursor[..length].to_vec()
}

#[test]
fn client_defaults_cwd_to_original_host_cwd_and_inherits_server_environment() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let subdir = root.join("nested").join("work");
    fs::create_dir_all(&subdir).expect("nested client cwd should be creatable");
    let script = workspace.install_script_in(
        &root,
        "inspect-environment",
        &host_shell(),
        "pwd -P\nprintf '%s\\n' \"$MOAT_TEST_SERVER_ENV\"",
    );
    let _server = Server::start_with(
        &workspace,
        &root,
        &[("MOAT_TEST_SERVER_ENV", "from-server")],
        Stdio::null(),
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&subdir)
            .env("MOAT_TEST_SERVER_ENV", "from-client")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: client started in nested host cwd";
    assert_success(&output, context);
    let canonical_subdir = fs::canonicalize(&subdir).expect("nested cwd should canonicalize");
    let expected = format!("{}\nfrom-server\n", canonical_subdir.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected stdout for captured cwd: {:?}; actual stdout: {:?}",
        expected,
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_uses_cwd_option_with_relative_lexical_dot_and_parent_components() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let client_cwd = root.join("nested").join("start");
    let target = root.join("nested").join("sibling");
    fs::create_dir_all(&client_cwd).expect("nested client cwd should be creatable");
    fs::create_dir_all(target.join("child")).expect("relative cwd target should be creatable");
    let script = workspace.install_script_in(&root, "print-cwd", &host_shell(), "pwd -P");
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&client_cwd)
            .arg("--cwd")
            .arg("../sibling/./child/..")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: relative --cwd ../sibling/./child/.. from nested host cwd";
    assert_success(&output, context);
    let canonical_target =
        fs::canonicalize(&target).expect("relative cwd target should canonicalize");
    let expected = format!("{}\n", canonical_target.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected child cwd {}, actual stdout: {:?}",
        canonical_target.display(),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_clamps_relative_cwd_parent_components_at_filesystem_root() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "print-cwd", &host_shell(), "pwd -P");
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir("/")
            .arg("--cwd")
            .arg("../../../../..")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: relative --cwd ../../../../.. from host cwd /";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"/\n",
        "{context}; expected lexical cwd clamped to /, actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_passes_absolute_cwd_outside_project_root_unchanged() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let outside = workspace.root().join("outside project root");
    fs::create_dir(&outside).expect("outside project root directory should be creatable");
    let script = workspace.install_script_in(&root, "print-cwd", &host_shell(), "pwd -P");
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--cwd")
            .arg(&outside)
            .arg(&script),
        "moat client should run",
    );

    let context = "input: absolute --cwd outside project root";
    assert_success(&output, context);
    let canonical_outside =
        fs::canonicalize(&outside).expect("outside project root directory should canonicalize");
    let expected = format!("{}\n", canonical_outside.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected child cwd {}, actual stdout: {:?}",
        canonical_outside.display(),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_reports_missing_cwd_as_structured_diagnostic_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script =
        workspace.install_script_in(&root, "never-runs", &host_shell(), "printf 'never\\n'");
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--cwd")
            .arg("missing-dir")
            .arg(&script),
        "moat client should run",
    );

    let resolved = root.join("missing-dir");
    let context = "input: missing relative --cwd missing-dir";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let expected = format!(
        "moat: cannot change working directory to '{}': No such file or directory (os error 2)\n",
        resolved.display()
    );
    assert_eq!(
        output.stderr,
        expected.as_bytes(),
        "{context}; expected structured missing-cwd diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_reports_non_directory_cwd_as_structured_diagnostic_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    fs::write(root.join("not-a-dir"), b"file content")
        .expect("non-directory cwd target should be creatable");
    let script =
        workspace.install_script_in(&root, "never-runs", &host_shell(), "printf 'never\\n'");
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--cwd")
            .arg("not-a-dir")
            .arg(&script),
        "moat client should run",
    );

    let resolved = root.join("not-a-dir");
    let context = "input: non-directory relative --cwd not-a-dir";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let expected = format!(
        "moat: cannot change working directory to '{}': Not a directory (os error 20)\n",
        resolved.display()
    );
    assert_eq!(
        output.stderr,
        expected.as_bytes(),
        "{context}; expected structured non-directory cwd diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_sends_resolved_absolute_cwd_in_command_frame_for_relative_option() {
    use std::sync::mpsc;

    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let client_cwd = root.join("nested").join("start");
    let target = root.join("nested").join("sibling");
    fs::create_dir_all(&client_cwd).expect("nested client cwd should be creatable");
    fs::create_dir_all(&target).expect("relative cwd target should be creatable");
    let (cwd_sender, cwd_receiver) = mpsc::channel();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake server expected command frame kind; actual: {kind:?}"
        );
        cwd_sender
            .send(command_cwd(&payload))
            .expect("fake server should send captured cwd");
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(0)))
            .expect("fake server should send exit status");
    });

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&client_cwd)
            .arg("--cwd")
            .arg("../sibling/./")
            .arg("/bin/true"),
        "moat client should run",
    );
    fake.join()
        .expect("fake cwd-capturing server should finish");

    let context = "input: relative --cwd ../sibling/./";
    assert_success(&output, context);
    let sent_cwd = cwd_receiver
        .recv()
        .expect("fake server should have captured command cwd");
    let expected = target.as_os_str().as_bytes();
    assert_eq!(
        sent_cwd, expected,
        "{context}; expected command frame cwd bytes {expected:?}, actual: {sent_cwd:?}"
    );
    assert_eq!(
        sent_cwd.first(),
        Some(&b'/'),
        "{context}; command frame cwd must be absolute; actual: {:?}",
        String::from_utf8_lossy(&sent_cwd)
    );
}

#[test]
fn client_sends_absolute_cwd_option_bytes_unchanged_in_command_frame() {
    use std::sync::mpsc;

    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let absolute_cwd = format!("{}/./unchanged/..", root.display());
    let expected_cwd = absolute_cwd.as_bytes().to_vec();
    let (cwd_sender, cwd_receiver) = mpsc::channel();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake server expected command frame kind; actual: {kind:?}"
        );
        cwd_sender
            .send(command_cwd(&payload))
            .expect("fake server should send captured cwd");
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(0)))
            .expect("fake server should send exit status");
    });

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--cwd")
            .arg(&absolute_cwd)
            .arg("/bin/true"),
        "moat client should run",
    );
    fake.join()
        .expect("fake cwd-capturing server should finish");

    let context = "input: absolute --cwd containing dot and parent components";
    assert_success(&output, context);
    let sent_cwd = cwd_receiver
        .recv()
        .expect("fake server should have captured command cwd");
    assert_eq!(
        sent_cwd, expected_cwd,
        "{context}; expected unchanged command frame cwd bytes {expected_cwd:?}, actual: {sent_cwd:?}"
    );
}

#[test]
fn client_resolves_relative_cwd_lexically_without_filesystem_lookup() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "print-cwd", &host_shell(), "pwd -P");
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--cwd")
            .arg("does-not-exist/..")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: relative --cwd does-not-exist/.. where does-not-exist is absent";
    assert_success(&output, context);
    let canonical_root = fs::canonicalize(&root).expect("project root should canonicalize");
    let expected = format!("{}\n", canonical_root.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected lexical cwd {} without filesystem lookup, actual stdout: {:?}",
        canonical_root.display(),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_resolves_relative_cwd_lexically_without_symlink_resolution() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let target = root.join("actual").join("inner");
    fs::create_dir_all(&target).expect("symlink target directory should be creatable");
    std::os::unix::fs::symlink(&target, root.join("link"))
        .expect("symlink for lexical cwd test should be creatable");
    let script = workspace.install_script_in(&root, "print-cwd", &host_shell(), "pwd -P");
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--cwd")
            .arg("link/..")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: relative --cwd link/.. where link points to actual/inner";
    assert_success(&output, context);
    let canonical_root = fs::canonicalize(&root).expect("project root should canonicalize");
    let expected = format!("{}\n", canonical_root.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected lexical cwd {} rather than symlink target parent, actual stdout: {:?}",
        canonical_root.display(),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_reports_server_chdir_failure_as_structured_exit_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let fake = bind_fake_server(&root, |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        stream
            .write_all(&frame(
                wire::KIND_ERROR,
                &error_payload(wire::ERROR_CHDIR, "No such file or directory (os error 2)"),
            ))
            .expect("fake server should send chdir error");
    });

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("/bin/true"),
        "moat client should run",
    );
    fake.join().expect("fake chdir-error server should finish");

    let context = "input: server reports chdir failure for requested cwd";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let expected = format!(
        "moat: cannot change working directory to '{}': No such file or directory (os error 2)\n",
        root.display()
    );
    assert_eq!(
        output.stderr,
        expected.as_bytes(),
        "{context}; expected structured chdir diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn server_rejects_relative_cwd_with_log_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let marker = root.join("relative-cwd-marker");
    let marker_value = marker.to_string_lossy().into_owned();
    let script = workspace.install_script_in(
        &root,
        "relative-cwd-command",
        &host_shell(),
        &format!(": > '{}'", marker_value.replace('\'', "'\\''")),
    );
    let server = Server::start(&workspace, &root);
    let command = frame(
        wire::KIND_COMMAND,
        &command_payload(&[script.as_os_str().as_bytes()], b"relative/path", &[]),
    );

    let responses = raw_session(&root, &[command]);

    assert!(
        responses.is_empty(),
        "relative cwd must be rejected without response frames; actual: {responses:?}"
    );
    let marker_exists = marker.exists();
    assert!(
        !marker_exists,
        "input: relative cwd command; expected marker {marker:?} absent; actual marker_exists: {marker_exists}"
    );
    wait_for_stderr_contains(
        &server,
        "command working directory is not absolute",
        "server must log relative cwd rejection",
    );

    let follow_up =
        workspace.install_script_in(&root, "after-relative-cwd", &host_shell(), "printf 'ok\\n'");
    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run",
    );
    assert_success(&output, "server must serve after relative cwd rejection");
    assert_eq!(
        output.stdout, b"ok\n",
        "valid command must run after relative cwd rejection; actual: {:?}",
        output.stdout
    );
}

#[test]
fn server_reports_chdir_failure_as_structured_error_frame() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let missing = root.join("missing-dir");
    let script =
        workspace.install_script_in(&root, "unused-chdir", &host_shell(), "printf 'never\\n'");
    let server = Server::start(&workspace, &root);
    let command = frame(
        wire::KIND_COMMAND,
        &command_payload(
            &[script.as_os_str().as_bytes()],
            missing.as_os_str().as_bytes(),
            &[],
        ),
    );

    let responses = raw_session(&root, &[command]);

    let error_payload = find_frame(&responses, wire::KIND_ERROR)
        .expect("server must send structured error frame for chdir failure");
    assert_eq!(
        error_payload.first(),
        Some(&wire::ERROR_CHDIR),
        "chdir failure error frame must carry chdir classification; actual: {:?}",
        error_payload.first()
    );
    let message = String::from_utf8_lossy(&error_payload[1..]);
    assert!(
        message.contains("No such file or directory"),
        "chdir error message must carry OS cause; actual: {message:?}"
    );
    assert!(
        find_frame(&responses, wire::KIND_EXIT_STATUS).is_none(),
        "input: chdir failure; expected: no exit status frame; actual exit status payload: {:?}",
        find_frame(&responses, wire::KIND_EXIT_STATUS)
    );
    wait_for_stderr_contains(
        &server,
        "failed to start: cannot change directory",
        "server must log chdir failure",
    );
}
