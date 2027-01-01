//! The container fingerprint derived from the moat image identity and Podman creation options.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;

use crate::failure::{Detail, Failure};
use crate::fingerprint::Fingerprint;

/// Container label storing the **Container fingerprint**.
pub const CONTAINER_FINGERPRINT_LABEL: &str = "nix-moat.container-fingerprint";

/// Fingerprint of the inputs that define a **moat container**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerFingerprint(String);

impl ContainerFingerprint {
    /// Computes the fingerprint from image derivation and store identity and
    /// configured Podman creation options verbatim in configured order.
    ///
    /// # Errors
    ///
    /// Returns a structured failure when an input exceeds the length-prefix
    /// limit or updating the fingerprint digest fails.
    pub fn compute(
        image_drv: &OsStr,
        image_path: &OsStr,
        options: &[OsString],
    ) -> Result<Self, Failure> {
        let count = u32::try_from(options.len()).map_err(|_| {
            Failure::cannot("fingerprint", "container").cause(Detail::new(format!(
                "Podman creation option count {} exceeds the 32-bit count field",
                options.len()
            )))
        })?;
        let mut fingerprint = Fingerprint::new();
        fingerprint.write_length_prefixed(image_drv.as_bytes())?;
        fingerprint.write_length_prefixed(image_path.as_bytes())?;
        fingerprint.write_bytes(&count.to_le_bytes())?;
        for option in options {
            fingerprint.write_length_prefixed(option.as_bytes())?;
        }
        Ok(Self(fingerprint.finish()))
    }

    /// Returns the lowercase hexadecimal fingerprint value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};

    use super::ContainerFingerprint;

    #[test]
    fn container_fingerprint_uses_length_prefixed_image_identity_count_and_options() {
        let options = [OsString::from("--env"), OsString::from("A=1")];
        let fingerprint = ContainerFingerprint::compute(
            OsStr::new("/nix/store/image.drv"),
            OsStr::new("/nix/store/image"),
            &options,
        )
        .expect("valid inputs should fingerprint");

        assert_eq!(
            fingerprint.as_str(),
            "6b4efa1c568b114bd3a47ce3767d813bf18858dfd5947955dd864259db1675a2",
            "container fingerprint must encode image drv, image path, option count, and length-prefixed options in order"
        );
    }

    #[test]
    fn container_fingerprint_distinguishes_option_order_duplicates_and_spelling() {
        let base = [OsString::from("--env"), OsString::from("A=1")];
        let compute = |options: &[OsString]| {
            ContainerFingerprint::compute(
                OsStr::new("/nix/store/image.drv"),
                OsStr::new("/nix/store/image"),
                options,
            )
            .expect("valid inputs should fingerprint")
        };
        let reordered = compute(&[OsString::from("A=1"), OsString::from("--env")]);
        let duplicated = compute(&[
            OsString::from("--env"),
            OsString::from("--env"),
            OsString::from("A=1"),
        ]);
        let respelled = compute(&[OsString::from("--env=A=1")]);

        assert_ne!(
            compute(&base),
            reordered,
            "reordering Podman creation options must change the container fingerprint"
        );
        assert_ne!(
            compute(&base),
            duplicated,
            "duplicating a Podman creation option must change the container fingerprint"
        );
        assert_ne!(
            compute(&base),
            respelled,
            "changing option spelling must change the container fingerprint"
        );
    }
}
