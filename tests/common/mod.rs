use std::io::Write;
use std::process::{Command, Stdio};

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
