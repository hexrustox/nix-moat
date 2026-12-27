use std::io::Write;
use std::process::{Command, Stdio};

/// Test-owned startup handshake wire facts. Tests deliberately do not import
/// these from production code, so production wire drift fails tests.
pub(crate) const STARTUP_SOCKET_PATH: &str = ".nix-moat/startup.sock";
pub(crate) const STARTUP_HANDSHAKE_LABEL: &str = "nix-moat.startup-handshake";
pub(crate) const STARTUP_HANDSHAKE_VERSION: &str = "v2";
pub(crate) const LAUNCHER_STATE_KIND: u8 = 0x01;
pub(crate) const SERVER_READY_KIND: u8 = 0x02;
pub(crate) const MAX_HANDSHAKE_PAYLOAD: usize = 4096;
pub(crate) const SERVER_READY_FRAME: &[u8] = &[SERVER_READY_KIND, 0x00, 0x00, 0x00, 0x00];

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
    ("./nested/sub#my-moat", "./nested/sub#my-moat"),
    ("./a/../sub/#moat", "./sub#moat"),
    ("./spaced dir", "./spaced dir"),
    ("./spaced dir#moat", "./spaced dir#moat"),
];

pub(crate) const INVALID_MOAT_DEV_SHELL_SELECTOR_CASES: &[(&str, &str)] = &[
    ("empty moatDevShellName", ""),
    ("dotted moatDevShellName", "my.moat"),
    ("whitespace moatDevShellName", "my moat"),
    ("hash moatDevShellName", "moat#shell"),
    ("quoted moatDevShellName", "moat\"shell"),
    ("control-character moatDevShellName", "moat\nshell"),
    ("leading-digit moatDevShellName", "1moat"),
    ("dot moatDevShellName", "."),
    ("absolute moatDevShellName", "/etc/flake"),
    ("parent moatDevShellName", "../flake"),
    ("escaping root moatDevShellName", "./.."),
    ("empty fragment moatDevShellName", "./#"),
    ("dotted fragment moatDevShellName", "./#my.moat"),
    ("leading-digit fragment moatDevShellName", "./#1moat"),
    ("empty nested fragment moatDevShellName", "./sub#"),
    ("dotted nested fragment moatDevShellName", "./sub#my.moat"),
    (
        "leading-digit nested fragment moatDevShellName",
        "./sub#1moat",
    ),
    ("extra nested fragment moatDevShellName", "./sub#moat#extra"),
    ("escaping nested moatDevShellName", "./sub/../../escape"),
];

pub(crate) fn assert_selector_error_describes_accepted_forms(stderr: &str, context: &str) {
    assert!(
        stderr.contains("moatDevShellName")
            && stderr.contains("project-root-relative selector")
            && stderr.contains("'./'")
            && stderr.contains("'#<name>'"),
        "{context}: invalid selector error must name moatDevShellName and describe accepted selector forms; actual: {stderr:?}"
    );
}

/// Builds a startup handshake frame from the test-owned wire layout: one-byte
/// kind, little-endian 32-bit payload length, and payload bytes.
pub(crate) fn handshake_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(kind);
    frame.extend_from_slice(
        &u32::try_from(payload.len())
            .expect("test frame payload length should fit in u32")
            .to_le_bytes(),
    );
    frame.extend_from_slice(payload);
    frame
}

pub(crate) fn launcher_state_frame(phrase: &str) -> Vec<u8> {
    handshake_frame(LAUNCHER_STATE_KIND, phrase.as_bytes())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut child = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sha256sum should spawn");
    {
        child
            .stdin
            .as_mut()
            .expect("sha256sum stdin should be piped")
            .write_all(bytes)
            .expect("sha256sum input should be writable");
    }
    let output = child.wait_with_output().expect("sha256sum should finish");
    assert!(
        output.status.success(),
        "sha256sum should hash test input; status: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .next()
        .expect("sha256sum should print a digest")
        .to_owned()
}

pub(crate) fn launcher_config_json_with_devshell_name(
    moat_dev_shell_name: &str,
    fingerprint: Option<&str>,
    watch_files: &[&str],
) -> String {
    let fingerprint = match fingerprint {
        Some(fingerprint) => format!(
            r#"{{"state":"active","fingerprint":{}}}"#,
            serde_json::to_string(fingerprint)
                .expect("test fingerprint should serialize to a JSON string")
        ),
        None => r#"{"state":"empty"}"#.to_owned(),
    };
    let watch_files = watch_files
        .iter()
        .map(|watch_file| {
            serde_json::to_string(watch_file)
                .expect("test watch file should serialize to a JSON string")
        })
        .collect::<Vec<_>>()
        .join(",");
    let moat_dev_shell_name = serde_json::to_string(moat_dev_shell_name)
        .expect("test moat devshell name should serialize to a JSON string");
    format!(
        "{{\"moatDevShellFingerprint\":{fingerprint},\"watchFiles\":[{watch_files}],\"moatDevShellName\":{moat_dev_shell_name}}}"
    )
}

pub(crate) fn expected_moat_dev_shell_fingerprint(
    moat_dev_shell_name: &str,
    entries: &[(&str, Option<&str>)],
) -> String {
    let mut data = Vec::new();
    let name_bytes = moat_dev_shell_name.as_bytes();
    data.extend_from_slice(
        &u32::try_from(name_bytes.len())
            .expect("test moat devshell name should fit in u32")
            .to_le_bytes(),
    );
    data.extend_from_slice(name_bytes);
    for (path, content) in entries {
        let path_bytes = path.as_bytes();
        data.extend_from_slice(
            &u32::try_from(path_bytes.len())
                .expect("test path should fit in u32")
                .to_le_bytes(),
        );
        data.extend_from_slice(path_bytes);
        match content {
            Some(content) => {
                data.push(1);
                let content_bytes = content.as_bytes();
                data.extend_from_slice(
                    &u32::try_from(content_bytes.len())
                        .expect("test content should fit in u32")
                        .to_le_bytes(),
                );
                data.extend_from_slice(content_bytes);
            }
            None => data.push(0),
        }
    }
    sha256_hex(&data)
}
