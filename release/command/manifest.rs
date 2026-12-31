//! Release manifest schema, archive hashing, and manifest persistence.

use std::fs;
use std::path::Path;

use nix_moat::{Detail, Failure, quote};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const MANIFEST_RELATIVE_PATH: &str = "release/manifest.json";
const REPOSITORY: &str = "hexrustox/nix-moat";

/// Checked-in release manifest kept in `release/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReleaseManifest {
    #[serde(rename = "schemaVersion")]
    pub(crate) schema_version: u32,
    pub(crate) version: String,
    pub(crate) target: String,
    pub(crate) url: String,
    pub(crate) sha256: String,
    #[serde(rename = "sourceFingerprint")]
    pub(crate) source_fingerprint: String,
    pub(crate) runtime: RuntimeRequirements,
}

/// Required runtime-library information recorded by the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RuntimeRequirements {
    #[serde(rename = "minimumVersions")]
    pub(crate) minimum_versions: MinimumVersions,
    #[serde(rename = "requiredSonames")]
    pub(crate) required_sonames: Vec<String>,
}

/// Minimum release-baseline versions for the supported runtime libraries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MinimumVersions {
    pub(crate) glibc: String,
    pub(crate) libgcc: String,
}

/// Returns the archive filename derived only from version and target.
pub(crate) fn archive_file_name(version: &str, target: &str) -> String {
    format!("nix-moat-{version}-{target}.tar.gz")
}

/// Returns the GitHub release asset download URL for `tag`.
pub(crate) fn download_url(tag: &str, archive_file_name: &str) -> String {
    format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{archive_file_name}")
}

/// Computes the SHA-256 SRI hash of the archive at `path`.
pub(crate) fn sha256_sri_file(path: &Path) -> Result<String, Failure> {
    let bytes = fs::read(path).map_err(|error| {
        Failure::cannot("read", format!("release archive {}", quote(path.display()))).cause(error)
    })?;
    let digest = Sha256::digest(&bytes);
    Ok(format!("sha256-{}", base64_encode(&digest)))
}

/// Serializes the manifest as stable pretty-printed JSON with a trailing newline.
pub(crate) fn render_json(manifest: &ReleaseManifest) -> Result<String, Failure> {
    let mut text = serde_json::to_string_pretty(manifest)
        .map_err(|error| Failure::cannot("serialize", "release manifest").cause(error))?;
    text.push('\n');
    Ok(text)
}

/// Writes `manifest_text` to `release/manifest.json` under `repo_root`.
pub(crate) fn write_manifest(repo_root: &Path, manifest_text: &str) -> Result<(), Failure> {
    let directory = repo_root.join("release");
    fs::create_dir_all(&directory).map_err(|error| {
        Failure::cannot("create", format!("release directory {}", quote("release"))).cause(error)
    })?;
    let path = repo_root.join(MANIFEST_RELATIVE_PATH);
    fs::write(&path, manifest_text).map_err(|error| {
        Failure::cannot(
            "write",
            format!("release manifest {}", quote(MANIFEST_RELATIVE_PATH)),
        )
        .cause(error)
    })
}

/// Reads the existing manifest bytes, if any, for rollback support.
pub(crate) fn read_optional_manifest(repo_root: &Path) -> Result<Option<Vec<u8>>, Failure> {
    let path = repo_root.join(MANIFEST_RELATIVE_PATH);
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::cannot(
            "read",
            format!("release manifest {}", quote(MANIFEST_RELATIVE_PATH)),
        )
        .cause(error)),
    }
}

/// Restores the manifest to its pre-command state.
pub(crate) fn restore_manifest(repo_root: &Path, original: Option<&[u8]>) -> Result<(), Failure> {
    let path = repo_root.join(MANIFEST_RELATIVE_PATH);
    match original {
        Some(bytes) => fs::write(&path, bytes).map_err(|error| {
            Failure::cannot(
                "restore",
                format!("release manifest {}", quote(MANIFEST_RELATIVE_PATH)),
            )
            .cause(error)
        }),
        None => match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(Failure::cannot(
                "remove",
                format!("release manifest {}", quote(MANIFEST_RELATIVE_PATH)),
            )
            .cause(error)),
        },
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied();
        let third = chunk.get(2).copied();
        encoded.push(char::from(ALPHABET[usize::from(first >> 2)]));
        let second_index = ((first & 0x03) << 4) | (second.unwrap_or(0) >> 4);
        encoded.push(char::from(ALPHABET[usize::from(second_index)]));
        if let Some(second) = second {
            let third_index = ((second & 0x0f) << 2) | (third.unwrap_or(0) >> 6);
            encoded.push(char::from(ALPHABET[usize::from(third_index)]));
        } else {
            encoded.push('=');
        }
        if let Some(third) = third {
            encoded.push(char::from(ALPHABET[usize::from(third & 0x3f)]));
        } else {
            encoded.push('=');
        }
    }
    encoded
}

/// Builds a validated runtime requirement from release baseline metadata.
pub(crate) fn runtime_requirements(
    minimum_glibc: String,
    minimum_libgcc: String,
    required_sonames: Vec<String>,
) -> Result<RuntimeRequirements, Failure> {
    if minimum_glibc.is_empty() || minimum_libgcc.is_empty() {
        return Err(Failure::invalid("release baseline").cause(Detail::new(
            "minimum glibc and libgcc versions must be non-empty",
        )));
    }
    if required_sonames.is_empty()
        || required_sonames
            .iter()
            .any(|soname| soname.is_empty() || soname.contains(['\n', '\r']))
    {
        return Err(Failure::invalid("release baseline").cause(Detail::new(
            "runtime sonames must be a non-empty list of non-empty names",
        )));
    }
    Ok(RuntimeRequirements {
        minimum_versions: MinimumVersions {
            glibc: minimum_glibc,
            libgcc: minimum_libgcc,
        },
        required_sonames,
    })
}
