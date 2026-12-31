//! Release manifest schema, archive hashing, and manifest persistence.

use std::fs;
use std::path::Path;

use nix_moat::{Detail, Failure, quote};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::tag::ReleaseTag;

pub(crate) const MANIFEST_RELATIVE_PATH: &str = "release/manifest.json";
const REPOSITORY: &str = "hexrustox/nix-moat";

/// Checked-in release manifest kept in `release/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReleaseManifest {
    #[serde(rename = "schemaVersion", default = "default_schema_version")]
    pub(crate) schema_version: u32,
    pub(crate) version: String,
    #[serde(default = "default_target")]
    pub(crate) target: String,
    pub(crate) url: String,
    pub(crate) sha256: String,
    #[serde(rename = "sourceFingerprint")]
    pub(crate) source_fingerprint: String,
    pub(crate) runtime: RuntimeRequirements,
}

fn default_schema_version() -> u32 {
    1
}

fn default_target() -> String {
    crate::project::SUPPORTED_PLATFORM.to_owned()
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

/// Splits a GitHub release asset download URL into its tag and archive filename.
pub(crate) fn split_download_url(url: &str) -> Option<(&str, &str)> {
    let prefix = format!("https://github.com/{REPOSITORY}/releases/download/");
    let rest = url.strip_prefix(&prefix)?;
    let (tag, archive) = rest.split_once('/')?;
    if tag.is_empty() || archive.is_empty() || archive.contains('/') {
        return None;
    }
    Some((tag, archive))
}

/// Returns whether `value` is a canonical SHA-256 SRI hash for a 32-byte digest.
pub(crate) fn is_sha256_sri(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("sha256-") else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() != 44 || bytes[43] != b'=' {
        return false;
    }
    let Some(last_value) = base64_value(bytes[42]) else {
        return false;
    };
    if last_value & 0b11 != 0 {
        return false;
    }
    bytes[..43].iter().all(|&byte| base64_value(byte).is_some())
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Returns whether `expected` matches the 64-character hex fingerprint `actual_hex`.
pub(crate) fn fingerprint_matches(expected: &str, actual_hex: &str) -> bool {
    expected == actual_hex || hex_fingerprint_sri(actual_hex).is_some_and(|sri| expected == sri)
}

fn hex_fingerprint_sri(hex: &str) -> Option<String> {
    if hex.len() != 64 || !hex.chars().all(|character| character.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = Vec::with_capacity(32);
    for &[high_byte, low_byte] in hex.as_bytes().as_chunks::<2>().0 {
        let high = hex_digit(high_byte)?;
        let low = hex_digit(low_byte)?;
        bytes.push((high << 4) | low);
    }
    Some(format!("sha256-{}", base64_encode(&bytes)))
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn invalid_manifest(detail: String, hint: &str) -> Failure {
    Failure::invalid(format!(
        "release manifest {}",
        quote(MANIFEST_RELATIVE_PATH)
    ))
    .cause(Detail::new(detail))
    .hint(hint)
}

fn validate_manifest_identity(
    manifest: &ReleaseManifest,
    tag: &ReleaseTag,
    supported_target: &str,
) -> Result<(), Failure> {
    if manifest.schema_version != 1 {
        return Err(invalid_manifest(
            format!("unsupported schema version {}", manifest.schema_version),
            "commit a release manifest with 'schemaVersion' 1",
        ));
    }
    if manifest.version != tag.version() {
        return Err(invalid_manifest(
            format!(
                "manifest version {} does not match {} release tag version {}",
                quote(&manifest.version),
                tag.channel(),
                quote(tag.version())
            ),
            "commit a release manifest whose version matches the release tag",
        ));
    }
    if manifest.target != supported_target {
        return Err(invalid_manifest(
            format!(
                "manifest target {} does not match supported target {}",
                quote(&manifest.target),
                quote(supported_target)
            ),
            "commit a release manifest for the supported target",
        ));
    }
    Ok(())
}

fn manifest_url_tag_mismatch_detail(url_tag: &str, tag: &ReleaseTag, tag_text: &str) -> String {
    match ReleaseTag::parse(url_tag) {
        Ok(url_release_tag) if url_release_tag.version() != tag.version() => format!(
            "manifest URL tag {} does not match {} release tag version {}",
            quote(url_tag),
            tag.channel(),
            quote(tag.version())
        ),
        Ok(url_release_tag) if url_release_tag.channel() != tag.channel() => format!(
            "manifest URL channel '{}' from tag {} does not match {} release tag {}",
            url_release_tag.channel(),
            quote(url_tag),
            tag.channel(),
            quote(tag_text)
        ),
        _ => format!(
            "manifest URL tag {} does not match {} release tag {}",
            quote(url_tag),
            tag.channel(),
            quote(tag_text)
        ),
    }
}

fn validate_manifest_url(
    manifest: &ReleaseManifest,
    tag: &ReleaseTag,
    tag_text: &str,
    supported_target: &str,
) -> Result<(), Failure> {
    let expected_archive = archive_file_name(tag.version(), supported_target);
    let Some((url_tag, url_archive)) = split_download_url(&manifest.url) else {
        return Err(invalid_manifest(
            format!(
                "manifest URL {} is not a GitHub release download URL for a release tag and archive",
                quote(&manifest.url)
            ),
            "commit a release manifest with the expected release download URL",
        ));
    };
    if url_archive != expected_archive {
        return Err(invalid_manifest(
            format!(
                "manifest URL archive filename {} does not match expected archive filename {}",
                quote(url_archive),
                quote(&expected_archive)
            ),
            "commit a release manifest with the expected archive filename",
        ));
    }
    if url_tag != tag_text {
        return Err(invalid_manifest(
            manifest_url_tag_mismatch_detail(url_tag, tag, tag_text),
            "commit a release manifest whose URL uses the release tag's channel and version",
        ));
    }
    let expected_url = download_url(tag_text, &expected_archive);
    if manifest.url != expected_url {
        return Err(invalid_manifest(
            format!(
                "manifest URL {} does not match expected release URL {}",
                quote(&manifest.url),
                quote(&expected_url)
            ),
            "commit a release manifest with the expected release download URL",
        ));
    }
    Ok(())
}

fn validate_runtime_requirements(runtime: &RuntimeRequirements) -> Result<(), String> {
    if runtime.minimum_versions.glibc.is_empty() || runtime.minimum_versions.libgcc.is_empty() {
        return Err("runtime minimum glibc and libgcc versions must be non-empty".to_owned());
    }
    if runtime.required_sonames.is_empty()
        || runtime
            .required_sonames
            .iter()
            .any(|soname| soname.is_empty() || soname.contains(['\n', '\r']))
    {
        return Err(
            "runtime required sonames must be a non-empty list of non-empty names".to_owned(),
        );
    }
    Ok(())
}

fn validate_manifest_hash_and_runtime(manifest: &ReleaseManifest) -> Result<(), Failure> {
    if !is_sha256_sri(&manifest.sha256) {
        return Err(invalid_manifest(
            format!(
                "field 'sha256' must be an SRI SHA-256 hash, got {}",
                quote(&manifest.sha256)
            ),
            "record the rebuilt archive's SRI SHA-256 hash in the release manifest",
        ));
    }
    if manifest.source_fingerprint.is_empty() {
        return Err(invalid_manifest(
            "field 'sourceFingerprint' must be a non-empty string".to_owned(),
            "record the shared source fingerprint in the release manifest",
        ));
    }
    validate_runtime_requirements(&manifest.runtime).map_err(|detail| {
        invalid_manifest(
            detail,
            "record the release baseline runtime requirements in the manifest",
        )
    })
}

/// Validates that `manifest` describes the release identified by `tag`.
pub(crate) fn validate_for_release_tag(
    manifest: &ReleaseManifest,
    tag: &ReleaseTag,
    tag_text: &str,
    supported_target: &str,
) -> Result<(), Failure> {
    validate_manifest_identity(manifest, tag, supported_target)?;
    validate_manifest_url(manifest, tag, tag_text, supported_target)?;
    validate_manifest_hash_and_runtime(manifest)
}

/// Validates a committed beta manifest before stable promotion and returns its beta URL tag.
pub(crate) fn validate_beta_manifest(
    manifest: &ReleaseManifest,
    version: &str,
    supported_target: &str,
) -> Result<String, Failure> {
    let invalid = |detail: String| {
        invalid_manifest(
            detail,
            "create and commit the beta release manifest before promoting the stable release",
        )
    };
    if manifest.schema_version != 1 {
        return Err(invalid(format!(
            "unsupported schema version {}",
            manifest.schema_version
        )));
    }
    if manifest.version != version {
        return Err(invalid(format!(
            "manifest version {} does not match stable tag version {}",
            quote(&manifest.version),
            quote(version)
        )));
    }
    if manifest.target != supported_target {
        return Err(invalid(format!(
            "manifest target {} does not match supported target {}",
            quote(&manifest.target),
            quote(supported_target)
        )));
    }
    let expected_archive_file_name = archive_file_name(version, supported_target);
    let Some((url_tag, url_archive)) = split_download_url(&manifest.url) else {
        return Err(invalid(format!(
            "URL {} is not a GitHub release download URL for a release tag and archive",
            quote(&manifest.url)
        )));
    };
    if url_archive != expected_archive_file_name {
        return Err(invalid(format!(
            "URL archive filename {} does not match expected archive filename {}",
            quote(url_archive),
            quote(&expected_archive_file_name)
        )));
    }
    let expected_beta_tag = format!("v{version}-beta.1");
    match ReleaseTag::parse(url_tag) {
        Ok(ReleaseTag::Beta {
            version: beta_version,
        }) if beta_version == version && url_tag == expected_beta_tag => {}
        Ok(ReleaseTag::Stable { .. }) => {
            return Err(invalid(format!(
                "URL tag {} is already a stable release tag",
                quote(url_tag)
            )));
        }
        Ok(ReleaseTag::Beta { .. }) => {
            return Err(invalid(format!(
                "URL beta tag {} does not match stable release version {}",
                quote(url_tag),
                quote(version)
            )));
        }
        Err(_) => {
            return Err(invalid(format!(
                "URL tag {} is not a valid release tag",
                quote(url_tag)
            )));
        }
    }
    validate_manifest_hash_and_runtime(manifest)?;
    Ok(expected_beta_tag)
}

/// Computes the SHA-256 SRI hash of `bytes`.
pub(crate) fn sha256_sri_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("sha256-{}", base64_encode(&digest))
}

/// Computes the SHA-256 SRI hash of the archive at `path`.
pub(crate) fn sha256_sri_file(path: &Path) -> Result<String, Failure> {
    let bytes = fs::read(path).map_err(|error| {
        Failure::cannot("read", format!("release archive {}", quote(path.display()))).cause(error)
    })?;
    Ok(sha256_sri_bytes(&bytes))
}

/// Reads the checked-in release manifest as UTF-8 text.
pub(crate) fn read_manifest_text(repo_root: &Path) -> Result<String, Failure> {
    let path = repo_root.join(MANIFEST_RELATIVE_PATH);
    fs::read_to_string(&path).map_err(|error| {
        Failure::cannot(
            "read",
            format!("release manifest {}", quote(MANIFEST_RELATIVE_PATH)),
        )
        .cause(error)
    })
}

/// Parses release manifest JSON into its validated schema shape.
pub(crate) fn parse_json(text: &str) -> Result<ReleaseManifest, Failure> {
    serde_json::from_str(text).map_err(|error| {
        Failure::invalid(format!(
            "release manifest {}",
            quote(MANIFEST_RELATIVE_PATH)
        ))
        .cause(Detail::new(format!("invalid JSON: {error}")))
    })
}

/// Replaces the manifest URL string in `manifest_text` without touching other fields.
pub(crate) fn replace_url(
    manifest_text: &str,
    old_url: &str,
    new_url: &str,
) -> Result<String, Failure> {
    let old_literal = serde_json::to_string(old_url)
        .map_err(|error| Failure::cannot("serialize", "manifest URL").cause(error))?;
    let new_literal = serde_json::to_string(new_url)
        .map_err(|error| Failure::cannot("serialize", "manifest URL").cause(error))?;
    let Some(position) = manifest_text.find(&old_literal) else {
        return Err(Failure::invalid(format!(
            "release manifest {}",
            quote(MANIFEST_RELATIVE_PATH)
        ))
        .cause(Detail::new(format!(
            "URL {} is not present in the manifest JSON",
            quote(old_url)
        ))));
    };
    let mut updated = String::with_capacity(
        manifest_text.len() + new_literal.len().saturating_sub(old_literal.len()),
    );
    updated.push_str(&manifest_text[..position]);
    updated.push_str(&new_literal);
    updated.push_str(&manifest_text[position + old_literal.len()..]);
    let parsed = parse_json(&updated)?;
    if parsed.url != new_url {
        return Err(Failure::invalid(format!(
            "release manifest {}",
            quote(MANIFEST_RELATIVE_PATH)
        ))
        .cause(Detail::new(
            "URL update did not produce the expected manifest URL",
        )));
    }
    Ok(updated)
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
    let runtime = RuntimeRequirements {
        minimum_versions: MinimumVersions {
            glibc: minimum_glibc,
            libgcc: minimum_libgcc,
        },
        required_sonames,
    };
    validate_runtime_requirements(&runtime)
        .map_err(|detail| Failure::invalid("release baseline").cause(Detail::new(detail)))?;
    Ok(runtime)
}
