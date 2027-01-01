use std::io::Write;
use std::process::{Command, Stdio};

/// Test-owned project-local paths. Tests deliberately do not import these from
/// production code, so production path drift fails tests.
pub(crate) const STARTUP_SOCKET_PATH: &str = ".nix-moat/startup.sock";
pub(crate) const LAUNCHER_CONFIG_PATH: &str = ".nix-moat/launcher-config.json";
pub(crate) const CONTAINER_FINGERPRINT_LABEL: &str = "nix-moat.container-fingerprint";

/// Test-owned forwarding protocol wire facts. Tests deliberately do not import
/// these from production code, so production wire drift fails tests.
pub(crate) const PROTOCOL_VERSION: u32 = 3;
pub(crate) const PROTOCOL_MAGIC: &[u8; 8] = b"nix-moat";
pub(crate) const CLIENT_HELLO_KIND: u8 = 0x01;
pub(crate) const SERVER_HELLO_KIND: u8 = 0x02;
pub(crate) const CONTROL_REQUEST_KIND: u8 = 0x0f;
pub(crate) const CONTROL_RESPONSE_KIND: u8 = 0x10;

/// Test-owned startup handshake wire facts. Tests deliberately do not import
/// these from production code, so production wire drift fails tests.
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

pub(crate) fn expected_moat_dev_shell_fingerprint(entries: &[(&str, Option<&str>)]) -> String {
    let mut data = Vec::new();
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

pub(crate) fn expected_container_fingerprint(
    image_drv: &str,
    image_path: &str,
    options: &[&str],
) -> String {
    let mut data = Vec::new();
    for value in [image_drv, image_path] {
        let bytes = value.as_bytes();
        data.extend_from_slice(
            &u32::try_from(bytes.len())
                .expect("test container input should fit in u32")
                .to_le_bytes(),
        );
        data.extend_from_slice(bytes);
    }
    data.extend_from_slice(
        &u32::try_from(options.len())
            .expect("test option count should fit in u32")
            .to_le_bytes(),
    );
    for option in options {
        let bytes = option.as_bytes();
        data.extend_from_slice(
            &u32::try_from(bytes.len())
                .expect("test option should fit in u32")
                .to_le_bytes(),
        );
        data.extend_from_slice(bytes);
    }
    sha256_hex(&data)
}

const TEST_BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn test_base64_encode(bytes: &[u8]) -> String {
    let mut encoded = String::new();
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied();
        let third = chunk.get(2).copied();
        encoded.push(char::from(TEST_BASE64_ALPHABET[usize::from(first >> 2)]));
        let first_low = (first & 0x03) << 4;
        encoded.push(char::from(
            TEST_BASE64_ALPHABET[usize::from(match second {
                Some(second) => first_low | (second >> 4),
                None => first_low,
            })],
        ));
        if let Some(second) = second {
            let second_low = (second & 0x0f) << 2;
            encoded.push(char::from(
                TEST_BASE64_ALPHABET[usize::from(match third {
                    Some(third) => second_low | (third >> 6),
                    None => second_low,
                })],
            ));
            match third {
                Some(third) => {
                    encoded.push(char::from(TEST_BASE64_ALPHABET[usize::from(third & 0x3f)]));
                }
                None => encoded.push('='),
            }
        } else {
            encoded.push('=');
            encoded.push('=');
        }
    }
    encoded
}

fn test_base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn test_base64_decode(encoded: &str) -> Vec<u8> {
    let bytes = encoded.as_bytes();
    assert_eq!(
        bytes.len() % 4,
        0,
        "test-owned base64 decode expected padded input; actual {encoded:?}"
    );
    let mut decoded = Vec::new();
    let chunks = bytes.len() / 4;
    let (encoded_chunks, _remainder) = bytes.as_chunks::<4>();
    for (index, chunk) in encoded_chunks.iter().enumerate() {
        let last = index + 1 == chunks;
        let first = test_base64_value(chunk[0])
            .unwrap_or_else(|| panic!("invalid base64 byte {:?} in {encoded:?}", chunk[0]));
        let second = test_base64_value(chunk[1])
            .unwrap_or_else(|| panic!("invalid base64 byte {:?} in {encoded:?}", chunk[1]));
        let third = if chunk[2] == b'=' {
            assert!(
                last && chunk[3] == b'=',
                "invalid base64 padding in {encoded:?}; chunk {chunk:?}"
            );
            None
        } else {
            Some(
                test_base64_value(chunk[2])
                    .unwrap_or_else(|| panic!("invalid base64 byte {:?} in {encoded:?}", chunk[2])),
            )
        };
        let fourth = if chunk[3] == b'=' {
            assert!(
                last,
                "invalid base64 padding in {encoded:?}; chunk {chunk:?}"
            );
            None
        } else {
            Some(
                test_base64_value(chunk[3])
                    .unwrap_or_else(|| panic!("invalid base64 byte {:?} in {encoded:?}", chunk[3])),
            )
        };
        decoded.push((first << 2) | (second >> 4));
        if let Some(third) = third {
            decoded.push((second << 4) | (third >> 2));
            if let Some(fourth) = fourth {
                decoded.push((third << 6) | fourth);
            }
        }
    }
    decoded
}

/// Test-owned encoding of a raw environment snapshot, independent of production code.
pub(crate) fn encode_base_environment(entries: &[(&[u8], &[u8])]) -> String {
    let mut payload = Vec::new();
    payload.extend_from_slice(
        &u32::try_from(entries.len())
            .expect("test environment entry count should fit u32")
            .to_le_bytes(),
    );
    for (key, value) in entries {
        payload.extend_from_slice(
            &u32::try_from(key.len())
                .expect("test environment key length should fit u32")
                .to_le_bytes(),
        );
        payload.extend_from_slice(key);
        payload.extend_from_slice(
            &u32::try_from(value.len())
                .expect("test environment value length should fit u32")
                .to_le_bytes(),
        );
        payload.extend_from_slice(value);
    }
    test_base64_encode(&payload)
}

/// Test-owned decoding of an encoded raw environment snapshot.
pub(crate) fn decode_base_environment(encoded: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let payload = test_base64_decode(encoded);
    let read_u32 = |position: &mut usize| -> u32 {
        let end = *position + 4;
        assert!(
            end <= payload.len(),
            "encoded environment snapshot truncated at byte {}; payload length {}",
            *position,
            payload.len()
        );
        let value = u32::from_le_bytes([
            payload[*position],
            payload[*position + 1],
            payload[*position + 2],
            payload[*position + 3],
        ]);
        *position = end;
        value
    };
    let mut position = 0;
    let count = read_u32(&mut position);
    let mut entries = Vec::new();
    for _ in 0..count {
        let key_length = read_u32(&mut position);
        let key_length = usize::try_from(key_length).expect("key length fits usize");
        let key_end = position + key_length;
        assert!(
            key_end <= payload.len(),
            "encoded environment key truncated; key length {key_length}, remaining {}",
            payload.len().saturating_sub(position)
        );
        let key = payload[position..key_end].to_vec();
        position = key_end;
        let value_length = read_u32(&mut position);
        let value_length = usize::try_from(value_length).expect("value length fits usize");
        let value_end = position + value_length;
        assert!(
            value_end <= payload.len(),
            "encoded environment value truncated; value length {value_length}, remaining {}",
            payload.len().saturating_sub(position)
        );
        let value = payload[position..value_end].to_vec();
        position = value_end;
        entries.push((key, value));
    }
    assert_eq!(
        position,
        payload.len(),
        "encoded environment snapshot has trailing bytes"
    );
    entries
}

/// Builds a test-owned control request payload from a desired fingerprint state.
pub(crate) fn control_request_payload(fingerprint: Option<&str>) -> Vec<u8> {
    match fingerprint {
        None => vec![0],
        Some(fingerprint) => {
            let mut payload = vec![1];
            payload.extend_from_slice(
                &u32::try_from(fingerprint.len())
                    .expect("test fingerprint length should fit u32")
                    .to_le_bytes(),
            );
            payload.extend_from_slice(fingerprint.as_bytes());
            payload
        }
    }
}
