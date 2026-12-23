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

pub(crate) fn launcher_config_json(fingerprint: Option<&str>, watch_files: &[&str]) -> String {
    let fingerprint = match fingerprint {
        Some(fingerprint) => serde_json::to_string(fingerprint)
            .expect("test fingerprint should serialize to a JSON string"),
        None => "null".to_owned(),
    };
    let watch_files = watch_files
        .iter()
        .map(|watch_file| {
            serde_json::to_string(watch_file)
                .expect("test watch file should serialize to a JSON string")
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"watchFilesFingerprint\":{fingerprint},\"watchFiles\":[{watch_files}]}}")
}

pub(crate) fn expected_watch_files_fingerprint(entries: &[(&str, Option<&str>)]) -> String {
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
