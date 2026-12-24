//! Validation for the moat devshell output name.

use crate::failure::Detail;

/// Configuration field carrying the moat devshell output name.
pub const MOAT_DEVSHELL_NAME_FIELD: &str = "moatDevShellName";

/// Default flake output name for the moat devshell.
pub const DEFAULT_MOAT_DEVSHELL_NAME: &str = "moat";

/// Returns whether `name` is a valid single Nix output identifier.
#[must_use]
pub fn is_valid_devshell_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    characters
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '\'' | '-'))
}

/// Validates a moat devshell output name for the named configuration field.
///
/// # Errors
///
/// Returns a detail naming `field` when `value` does not match
/// `[A-Za-z_][A-Za-z0-9_'-]*`.
pub fn validate_devshell_name(field: &str, value: &str) -> Result<(), Detail> {
    if is_valid_devshell_name(value) {
        Ok(())
    } else {
        Err(Detail::new(format!(
            "{field} must match [A-Za-z_][A-Za-z0-9_'-]*"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::{is_valid_devshell_name, validate_devshell_name};

    #[test]
    fn valid_devshell_names_follow_identifier_boundaries() {
        for name in [
            "moat",
            "my-moat",
            "dev_shell",
            "moat's",
            "A",
            "_",
            "Z9",
            "foo'-_",
        ] {
            assert!(
                is_valid_devshell_name(name),
                "name {name:?} should be accepted as a moat devshell output name"
            );
        }
    }

    #[test]
    fn invalid_devshell_names_are_rejected() {
        for name in [
            "",
            ".",
            "moat.name",
            "my moat",
            "moat#devshell",
            "moat\"shell",
            "moat\nshell",
            "moat\u{0}shell",
            "1moat",
            "'moat",
            "-moat",
            "naïve",
            "moat/shell",
        ] {
            assert!(
                !is_valid_devshell_name(name),
                "name {name:?} should be rejected as a moat devshell output name"
            );
        }
    }

    #[test]
    fn validation_detail_names_the_configuration_field() {
        let detail = validate_devshell_name("moatDevShellName", "moat.shell")
            .expect_err("dotted name must be rejected");

        assert_eq!(
            detail.to_string(),
            "moatDevShellName must match [A-Za-z_][A-Za-z0-9_'-]*",
            "validation detail must name the field and identifier pattern"
        );
    }
}
