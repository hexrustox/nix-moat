//! Validation and canonicalization for configured moat devshell selectors.

use std::ffi::OsString;
use std::path::Path;

use serde::{Serialize, Serializer};

use crate::failure::{Detail, quote};

const MOAT_DEVSHELL_NAME_PATTERN: &str = "[A-Za-z_][A-Za-z0-9_'-]*";

/// Returns whether `name` is a valid single Nix output identifier.
fn is_valid_devshell_name(name: &str) -> bool {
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

/// Returns the validation detail for any malformed moat devshell selector.
fn invalid_selector() -> Detail {
    Detail::new(format!(
        "moatDevShellName must be a devshell name matching {} or the project-root selector './' or './#<name>' where <name> matches the same pattern",
        quote(MOAT_DEVSHELL_NAME_PATTERN)
    ))
}

/// Returns `path` normalized lexically relative to the project root.
fn normalize_relative_path(path: &str) -> Result<Vec<String>, Detail> {
    let mut components = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if components.pop().is_none() {
                    return Err(invalid_selector());
                }
            }
            other => components.push(other.to_owned()),
        }
    }
    Ok(components)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SelectorTarget {
    Root { name: String },
}

/// A validated, canonicalized moat devshell selector.
///
/// Bare names and project-root selectors normalize to canonical bare-name
/// form. The canonical value is used for fingerprints and launcher
/// configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoatDevShellSelector {
    canonical: String,
    target: SelectorTarget,
}

impl MoatDevShellSelector {
    /// Parses and canonicalizes a configured moat devshell selector.
    ///
    /// # Errors
    ///
    /// Returns a detail naming `moatDevShellName` when `value` is neither a
    /// devshell name matching `[A-Za-z_][A-Za-z0-9_'-]*` nor an accepted
    /// project-root selector.
    pub fn parse(value: impl Into<String>) -> Result<Self, Detail> {
        let value = value.into();
        if let Some(rest) = value.strip_prefix("./") {
            Self::parse_root_path_selector(rest)
        } else if is_valid_devshell_name(&value) {
            Ok(Self::root(value))
        } else {
            Err(invalid_selector())
        }
    }

    fn parse_root_path_selector(rest: &str) -> Result<Self, Detail> {
        let (path, name) = match rest.split_once('#') {
            Some((path, name)) => (path, Some(name)),
            None => (rest, None),
        };
        let normalized = normalize_relative_path(path)?;
        let name = match name {
            Some(name) => {
                if !is_valid_devshell_name(name) {
                    return Err(invalid_selector());
                }
                Some(name)
            }
            None => None,
        };
        if !normalized.is_empty() {
            return Err(invalid_selector());
        }
        Ok(Self::root(name.unwrap_or("default").to_owned()))
    }

    fn root(name: String) -> Self {
        Self {
            canonical: name.clone(),
            target: SelectorTarget::Root { name },
        }
    }

    /// Returns the canonical selector spelling.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.canonical
    }

    /// Builds the Nix installable selecting this devshell from `snapshot`.
    #[must_use]
    pub fn installable(&self, snapshot: &Path) -> OsString {
        let SelectorTarget::Root { name } = &self.target;
        let mut installable = snapshot.as_os_str().to_owned();
        installable.push("#");
        installable.push(name);
        installable
    }
}

impl Serialize for MoatDevShellSelector {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::MoatDevShellSelector;

    #[test]
    fn bare_devshell_names_follow_identifier_boundaries() {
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
            let selector = MoatDevShellSelector::parse(name)
                .unwrap_or_else(|error| panic!("name {name:?} must be accepted: {error}"));
            assert_eq!(
                selector.as_str(),
                name,
                "bare name {name:?} must canonicalize to itself"
            );
        }
    }

    #[test]
    fn root_selector_spellings_canonicalize_to_bare_names() {
        for (value, canonical) in [
            ("./", "default"),
            ("./#default", "default"),
            ("./#moat", "moat"),
            ("./#my-moat", "my-moat"),
            ("././", "default"),
        ] {
            let selector = MoatDevShellSelector::parse(value)
                .unwrap_or_else(|error| panic!("selector {value:?} must be accepted: {error}"));
            assert_eq!(
                selector.as_str(),
                canonical,
                "root selector {value:?} must canonicalize to {canonical:?}"
            );
            assert_eq!(
                selector.installable(Path::new("/snapshot")),
                std::ffi::OsString::from(format!("/snapshot#{canonical}")),
                "root selector {value:?} must build the canonical installable"
            );
        }
    }

    #[test]
    fn invalid_devshell_selectors_are_rejected() {
        for value in [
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
            "./#",
            "./#1moat",
            "./#my.moat",
            "./..",
            "./nested/../../escape",
            "/absolute",
            "../outside",
            "./sub",
        ] {
            assert!(
                MoatDevShellSelector::parse(value).is_err(),
                "selector {value:?} must be rejected"
            );
        }
    }

    #[test]
    fn validation_detail_names_the_configuration_field_and_accepted_forms() {
        let detail =
            MoatDevShellSelector::parse("moat.shell").expect_err("dotted name must be rejected");

        assert_eq!(
            detail.to_string(),
            "moatDevShellName must be a devshell name matching \"[A-Za-z_][A-Za-z0-9_'-]*\" or the project-root selector './' or './#<name>' where <name> matches the same pattern",
            "validation detail must name the field and accepted selector forms"
        );
    }
}
