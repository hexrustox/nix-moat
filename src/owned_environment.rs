//! Shared vocabulary, ownership manifest, capture, and access policies for the
//! **owned environment**.
//!
//! An owned environment is the set of nix-moat-owned environment variables
//! belonging to a binary. Every owned variable's literal name is declared once
//! in [`OwnedVariable::name`], its public constant is derived from that name,
//! and its owners are recorded in [`OWNERSHIP_MANIFEST`]. A binary captures and
//! removes its complete owned set at process entry, keeps captured values as
//! raw operating-system strings, and asks for them through named policies only
//! when the active path consumes them.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::{self, Display, Formatter};

use thiserror::Error;

use crate::failure::Failure;

/// A nix-moat-owned environment variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OwnedVariable {
    /// Host client configuration consumed by the **moat client**.
    ClientConfig,
    /// Control configuration consumed by `moat-ctl`.
    CtlConfig,
    /// Canonical **project root** exported by the **host devshell**.
    ProjectRoot,
    /// **Moat container** name exported by the **host devshell**.
    Container,
    /// Moat server path configured for the **moat launcher**.
    ServerPath,
    /// Command-wrapper package list consumed by the **moat launcher**.
    CommandWrapperPackages,
    /// Liveness probe timeout consumed by the **moat server**.
    ProbeTimeout,
    /// Log level consumed by the **moat server**.
    LogLevel,
    /// Moat devshell fingerprint loaded by the **moat server**.
    LoadedMoatDevShellFingerprint,
    /// Encoded base environment captured by the **moat server**.
    BaseEnvironment,
}

impl OwnedVariable {
    /// Returns the literal environment variable name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ClientConfig => "__NIX_MOAT_CLIENT_CONFIG",
            Self::CtlConfig => "__NIX_MOAT_CTL_CONFIG",
            Self::ProjectRoot => "__NIX_MOAT_PROJECT_ROOT",
            Self::Container => "__NIX_MOAT_CONTAINER",
            Self::ServerPath => "__NIX_MOAT_SERVER_PATH",
            Self::CommandWrapperPackages => "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES",
            Self::ProbeTimeout => "__NIX_MOAT_PROBE_TIMEOUT",
            Self::LogLevel => "__NIX_MOAT_LOG_LEVEL",
            Self::LoadedMoatDevShellFingerprint => "__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT",
            Self::BaseEnvironment => "__NIX_MOAT_BASE_ENVIRONMENT",
        }
    }

    /// Returns the owners recorded for this variable in [`OWNERSHIP_MANIFEST`].
    #[must_use]
    pub fn owners(self) -> &'static [Owner] {
        OWNERSHIP_MANIFEST
            .iter()
            .find(|entry| entry.variable == self)
            .map_or(&[], |entry| entry.owners)
    }
}

impl Display for OwnedVariable {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Environment variable carrying the host client configuration.
pub const CLIENT_CONFIG_ENV: &str = OwnedVariable::ClientConfig.name();

/// Environment variable carrying the host control configuration.
pub const CTL_CONFIG_ENV: &str = OwnedVariable::CtlConfig.name();

/// Environment variable carrying the project root exported by the host devshell.
pub const PROJECT_ROOT_ENV: &str = OwnedVariable::ProjectRoot.name();

/// Environment variable carrying the moat container name exported by the host devshell.
pub const CONTAINER_ENV: &str = OwnedVariable::Container.name();

/// Environment variable carrying the configured moat server path.
pub const SERVER_PATH_ENV: &str = OwnedVariable::ServerPath.name();

/// Environment variable carrying the moat devshell command-wrapper package list.
pub const COMMAND_WRAPPER_PACKAGES_ENV: &str = OwnedVariable::CommandWrapperPackages.name();

/// Environment variable carrying the moat server liveness probe timeout.
pub const PROBE_TIMEOUT_ENV: &str = OwnedVariable::ProbeTimeout.name();

/// Environment variable carrying the moat devshell fingerprint loaded by the moat server.
pub const LOADED_DEVSHELL_FINGERPRINT_ENV: &str =
    OwnedVariable::LoadedMoatDevShellFingerprint.name();

/// Environment variable carrying the encoded base environment captured by the moat server.
pub const BASE_ENVIRONMENT_ENV: &str = OwnedVariable::BaseEnvironment.name();

/// Remedy hint for failures caused by missing or malformed host-provided
/// configuration or identity.
pub const HOST_DEVSHELL_HINT: &str = "enter the host devshell";

/// An owner of nix-moat-owned environment variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Owner {
    /// The **moat client** executable.
    MoatClient,
    /// The `moat-ctl` executable.
    MoatCtl,
    /// The **moat launcher** executable.
    MoatLauncher,
    /// The **moat server** executable.
    MoatServer,
}

impl Owner {
    /// Returns every variable owned by this owner in manifest order.
    pub fn owned_variables(self) -> impl Iterator<Item = OwnedVariable> {
        OWNERSHIP_MANIFEST
            .iter()
            .filter(move |entry| entry.owners.contains(&self))
            .map(|entry| entry.variable)
    }
}

/// One variable's entry in the ownership manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VariableOwnership {
    variable: OwnedVariable,
    owners: &'static [Owner],
}

impl VariableOwnership {
    /// Returns the owned variable.
    #[must_use]
    pub const fn variable(self) -> OwnedVariable {
        self.variable
    }

    /// Returns every owner of the variable.
    #[must_use]
    pub const fn owners(self) -> &'static [Owner] {
        self.owners
    }
}

/// The complete nix-moat-owned variable vocabulary and ownership manifest.
///
/// Ownership may overlap when a variable is exported to and consumed by more
/// than one binary.
pub const OWNERSHIP_MANIFEST: &[VariableOwnership] = &[
    VariableOwnership {
        variable: OwnedVariable::ClientConfig,
        owners: &[Owner::MoatClient],
    },
    VariableOwnership {
        variable: OwnedVariable::CtlConfig,
        owners: &[Owner::MoatCtl],
    },
    VariableOwnership {
        variable: OwnedVariable::ProjectRoot,
        owners: &[Owner::MoatClient, Owner::MoatCtl],
    },
    VariableOwnership {
        variable: OwnedVariable::Container,
        owners: &[Owner::MoatCtl],
    },
    VariableOwnership {
        variable: OwnedVariable::ServerPath,
        owners: &[Owner::MoatLauncher],
    },
    VariableOwnership {
        variable: OwnedVariable::CommandWrapperPackages,
        owners: &[Owner::MoatLauncher],
    },
    VariableOwnership {
        variable: OwnedVariable::ProbeTimeout,
        owners: &[Owner::MoatServer],
    },
    VariableOwnership {
        variable: OwnedVariable::LogLevel,
        owners: &[Owner::MoatServer],
    },
    VariableOwnership {
        variable: OwnedVariable::LoadedMoatDevShellFingerprint,
        owners: &[Owner::MoatServer],
    },
    VariableOwnership {
        variable: OwnedVariable::BaseEnvironment,
        owners: &[Owner::MoatServer],
    },
];

/// Whether a required or default-when-unset value was absent or empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceReason {
    /// The variable was not present in the captured environment.
    NotSet,
    /// The variable was present with zero bytes.
    Empty,
}

impl PresenceReason {
    const fn message(self) -> &'static str {
        match self {
            Self::NotSet => "value is not set",
            Self::Empty => "value is empty",
        }
    }
}

/// Structured failure for a missing or empty required value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("{}", .reason.message())]
pub struct PresenceFailure {
    variable: OwnedVariable,
    reason: PresenceReason,
}

impl PresenceFailure {
    const fn new(variable: OwnedVariable, reason: PresenceReason) -> Self {
        Self { variable, reason }
    }

    /// Returns the literal name of the variable that failed the access policy.
    #[must_use]
    pub const fn variable_name(self) -> &'static str {
        self.variable.name()
    }

    /// Builds the standard `invalid environment variable <name>` failure with
    /// this presence failure as its cause.
    #[must_use]
    pub fn into_failure(self) -> Failure {
        environment_variable_failure(self.variable_name(), self)
    }
}

/// Builds the standard `invalid environment variable <name>` failure with the
/// supplied cause.
#[must_use]
pub fn environment_variable_failure(
    variable: &str,
    cause: impl std::error::Error + 'static,
) -> Failure {
    Failure::invalid(format!("environment variable {variable}")).cause(cause)
}

/// Captured raw values for one owner's complete owned environment.
#[derive(Debug)]
pub struct OwnedEnvironment {
    owner: Owner,
    values: BTreeMap<OwnedVariable, OsString>,
}

impl OwnedEnvironment {
    /// Captures and removes every variable owned by `owner` from the process
    /// environment.
    ///
    /// Call this as the first application action in a binary, before command
    /// line parsing, branch selection, validation, or spawning any child.
    #[must_use]
    pub fn capture(owner: Owner) -> Self {
        Self::capture_with(owner, &mut ProcessEnvironment)
    }

    fn capture_with(owner: Owner, source: &mut impl VariableSource) -> Self {
        let mut values = BTreeMap::new();
        for entry in OWNERSHIP_MANIFEST {
            if !entry.owners.contains(&owner) {
                continue;
            }
            let value = source.get(entry.variable.name());
            source.remove(entry.variable.name());
            if let Some(value) = value {
                values.insert(entry.variable, value);
            }
        }
        Self { owner, values }
    }

    fn debug_assert_owned(&self, variable: OwnedVariable) {
        debug_assert!(
            variable.owners().contains(&self.owner),
            "variable {} is not owned by {:?}",
            variable.name(),
            self.owner
        );
    }

    /// Returns the raw value when it is present and non-empty.
    ///
    /// Absence yields `None`, while a present zero-byte value yields a
    /// structured [`PresenceFailure`]. Callers that derive an absent default
    /// lazily use this before choosing a domain default.
    ///
    /// # Errors
    ///
    /// Returns a structured [`PresenceFailure`] when the variable was present
    /// with zero bytes.
    pub(crate) fn supplied(
        &self,
        variable: OwnedVariable,
    ) -> Result<Option<&OsStr>, PresenceFailure> {
        self.debug_assert_owned(variable);
        match self.values.get(&variable) {
            None => Ok(None),
            Some(value) if value.as_os_str().is_empty() => {
                Err(PresenceFailure::new(variable, PresenceReason::Empty))
            }
            Some(value) => Ok(Some(value.as_os_str())),
        }
    }

    /// Returns a required raw value, rejecting both absence and zero bytes.
    ///
    /// # Errors
    ///
    /// Returns a structured [`PresenceFailure`] when the variable was not set
    /// or was present with zero bytes.
    pub fn required(&self, variable: OwnedVariable) -> Result<&OsStr, PresenceFailure> {
        self.supplied(variable)?
            .ok_or_else(|| PresenceFailure::new(variable, PresenceReason::NotSet))
    }

    /// Applies the default-when-unset policy to a raw value.
    ///
    /// Returns `default` when the variable is absent, rejects zero bytes with
    /// a structured [`PresenceFailure`], and otherwise returns the raw supplied
    /// value.
    ///
    /// # Errors
    ///
    /// Returns a structured [`PresenceFailure`] when the variable was present
    /// with zero bytes.
    pub fn default_when_unset(
        &self,
        variable: OwnedVariable,
        default: &OsStr,
    ) -> Result<OsString, PresenceFailure> {
        match self.supplied(variable)? {
            None => Ok(default.to_owned()),
            Some(value) => Ok(value.to_owned()),
        }
    }

    /// Treats an absent or zero-byte value as absent, returning the raw value
    /// only when it is present and non-empty.
    #[must_use]
    pub fn unset_or_empty_as_absent(&self, variable: OwnedVariable) -> Option<&OsStr> {
        self.debug_assert_owned(variable);
        let value = self.values.get(&variable)?;
        if value.as_os_str().is_empty() {
            None
        } else {
            Some(value.as_os_str())
        }
    }
}

trait VariableSource {
    fn get(&mut self, name: &str) -> Option<OsString>;
    fn remove(&mut self, name: &str);
}

struct ProcessEnvironment;

impl VariableSource for ProcessEnvironment {
    fn get(&mut self, name: &str) -> Option<OsString> {
        env::var_os(name)
    }

    fn remove(&mut self, name: &str) {
        // SAFETY: Binaries call capture as their first application action
        // before spawning any child process, so no other thread accesses the
        // process environment.
        unsafe {
            env::remove_var(name);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    use super::{
        OWNERSHIP_MANIFEST, OwnedEnvironment, OwnedVariable, Owner, PresenceReason, VariableSource,
    };

    struct MemoryEnvironment {
        values: BTreeMap<String, OsString>,
        removed: Vec<String>,
    }

    impl MemoryEnvironment {
        fn new(entries: &[(&str, &[u8])]) -> Self {
            Self {
                values: entries
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), OsString::from_vec(value.to_vec())))
                    .collect(),
                removed: Vec::new(),
            }
        }
    }

    impl VariableSource for MemoryEnvironment {
        fn get(&mut self, name: &str) -> Option<OsString> {
            self.values.get(name).cloned()
        }

        fn remove(&mut self, name: &str) {
            self.removed.push(name.to_owned());
            self.values.remove(name);
        }
    }

    fn capture(owner: Owner, entries: &[(&str, &[u8])]) -> (OwnedEnvironment, MemoryEnvironment) {
        let mut source = MemoryEnvironment::new(entries);
        let captured = OwnedEnvironment::capture_with(owner, &mut source);
        (captured, source)
    }

    #[test]
    fn ownership_manifest_names_every_variable_and_its_owners() {
        let expected: [(&str, OwnedVariable, &[Owner]); 10] = [
            (
                "__NIX_MOAT_CLIENT_CONFIG",
                OwnedVariable::ClientConfig,
                &[Owner::MoatClient],
            ),
            (
                "__NIX_MOAT_CTL_CONFIG",
                OwnedVariable::CtlConfig,
                &[Owner::MoatCtl],
            ),
            (
                "__NIX_MOAT_PROJECT_ROOT",
                OwnedVariable::ProjectRoot,
                &[Owner::MoatClient, Owner::MoatCtl],
            ),
            (
                "__NIX_MOAT_CONTAINER",
                OwnedVariable::Container,
                &[Owner::MoatCtl],
            ),
            (
                "__NIX_MOAT_SERVER_PATH",
                OwnedVariable::ServerPath,
                &[Owner::MoatLauncher],
            ),
            (
                "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES",
                OwnedVariable::CommandWrapperPackages,
                &[Owner::MoatLauncher],
            ),
            (
                "__NIX_MOAT_PROBE_TIMEOUT",
                OwnedVariable::ProbeTimeout,
                &[Owner::MoatServer],
            ),
            (
                "__NIX_MOAT_LOG_LEVEL",
                OwnedVariable::LogLevel,
                &[Owner::MoatServer],
            ),
            (
                "__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT",
                OwnedVariable::LoadedMoatDevShellFingerprint,
                &[Owner::MoatServer],
            ),
            (
                "__NIX_MOAT_BASE_ENVIRONMENT",
                OwnedVariable::BaseEnvironment,
                &[Owner::MoatServer],
            ),
        ];

        assert_eq!(
            OWNERSHIP_MANIFEST.len(),
            expected.len(),
            "input: owned environment specification; expected: {} manifest entries; actual: {} entries",
            expected.len(),
            OWNERSHIP_MANIFEST.len()
        );
        for (name, variable, owners) in expected {
            let entry = OWNERSHIP_MANIFEST
                .iter()
                .find(|entry| entry.variable() == variable)
                .unwrap_or_else(|| panic!("manifest must contain {name}"));
            assert_eq!(
                variable.name(),
                name,
                "input: {variable:?}; expected literal variable name {name:?}; actual: {:?}",
                variable.name()
            );
            assert_eq!(
                entry.owners(),
                owners,
                "input: {name} in manifest; expected owners {owners:?}; actual: {:?}",
                entry.owners()
            );
        }
        assert_eq!(
            OwnedVariable::ProjectRoot.owners(),
            &[Owner::MoatClient, Owner::MoatCtl],
            "input: __NIX_MOAT_PROJECT_ROOT; expected overlapping client and moat-ctl ownership; actual: {:?}",
            OwnedVariable::ProjectRoot.owners()
        );
        assert!(
            !OWNERSHIP_MANIFEST
                .iter()
                .any(|entry| entry.variable().name() == "__NIX_MOAT_COMMAND_WRAPPER_DIR"),
            "removed __NIX_MOAT_COMMAND_WRAPPER_DIR must not appear in the ownership manifest"
        );
        assert!(
            !OWNERSHIP_MANIFEST
                .iter()
                .any(|entry| entry.variable().name() == "__NIX_MOAT_LAUNCHER_CONFIG"),
            "removed __NIX_MOAT_LAUNCHER_CONFIG must not appear in the ownership manifest"
        );
    }

    #[test]
    fn capture_selects_only_owned_variables_and_removes_them_immediately() {
        let all_variables: [(&str, &[u8]); 10] = [
            ("__NIX_MOAT_CLIENT_CONFIG", b"client"),
            ("__NIX_MOAT_CTL_CONFIG", b"ctl"),
            ("__NIX_MOAT_PROJECT_ROOT", b"/project"),
            ("__NIX_MOAT_CONTAINER", b"container"),
            ("__NIX_MOAT_SERVER_PATH", b"/bin/moat-server"),
            ("__NIX_MOAT_COMMAND_WRAPPER_PACKAGES", b"[]"),
            ("__NIX_MOAT_PROBE_TIMEOUT", b"7"),
            ("__NIX_MOAT_LOG_LEVEL", b"warning"),
            (
                "__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT",
                br#"{"state":"empty"}"#,
            ),
            ("__NIX_MOAT_BASE_ENVIRONMENT", b"AAAAAA=="),
        ];
        let mut entries = all_variables.to_vec();
        let unowned: [(&str, &[u8]); 4] = [
            ("__NIX_MOAT_UNOWNED", b"keep-prefixed"),
            ("__NIX_MOAT_TEST_CONFIG", b"keep-test"),
            ("__NIX_MOAT_COMMAND_WRAPPER_DIR", b"/stale/wrapper/dir"),
            ("UNRELATED", b"keep-unrelated"),
        ];
        entries.extend(unowned);

        let cases: [(Owner, &[&str]); 4] = [
            (
                Owner::MoatClient,
                &["__NIX_MOAT_CLIENT_CONFIG", "__NIX_MOAT_PROJECT_ROOT"],
            ),
            (
                Owner::MoatCtl,
                &[
                    "__NIX_MOAT_CONTAINER",
                    "__NIX_MOAT_CTL_CONFIG",
                    "__NIX_MOAT_PROJECT_ROOT",
                ],
            ),
            (
                Owner::MoatLauncher,
                &[
                    "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES",
                    "__NIX_MOAT_SERVER_PATH",
                ],
            ),
            (
                Owner::MoatServer,
                &[
                    "__NIX_MOAT_BASE_ENVIRONMENT",
                    "__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT",
                    "__NIX_MOAT_LOG_LEVEL",
                    "__NIX_MOAT_PROBE_TIMEOUT",
                ],
            ),
        ];

        for (owner, expected_removed) in cases {
            let (_captured, mut source) = capture(owner, &entries);
            source.removed.sort();
            assert_eq!(
                source.removed, expected_removed,
                "input: capture for {owner:?}; expected removed variables {expected_removed:?}; actual: {:?}",
                source.removed
            );
            for kept in [
                "__NIX_MOAT_UNOWNED",
                "__NIX_MOAT_TEST_CONFIG",
                "__NIX_MOAT_COMMAND_WRAPPER_DIR",
                "UNRELATED",
            ] {
                assert!(
                    source.values.contains_key(kept),
                    "input: capture for {owner:?}; expected unowned variable {kept} to remain; actual keys: {:?}",
                    source.values.keys().collect::<Vec<_>>()
                );
            }
            for &(name, _) in &all_variables {
                if !expected_removed.contains(&name) {
                    assert!(
                        source.values.contains_key(name),
                        "input: capture for {owner:?}; expected unowned variable {name} to remain; actual keys: {:?}",
                        source.values.keys().collect::<Vec<_>>()
                    );
                }
            }
        }
    }

    #[test]
    fn capture_preserves_raw_os_strings_including_non_utf8_and_zero_bytes() {
        let raw = OsString::from_vec(vec![0xff, b'p', 0xfe]);
        let (captured, _source) = capture(
            Owner::MoatClient,
            &[
                ("__NIX_MOAT_CLIENT_CONFIG", raw.as_bytes()),
                ("__NIX_MOAT_PROJECT_ROOT", b""),
            ],
        );

        assert_eq!(
            captured.required(OwnedVariable::ClientConfig),
            Ok(raw.as_os_str()),
            "input: non-UTF-8 __NIX_MOAT_CLIENT_CONFIG; expected raw bytes preserved; actual: {:?}",
            captured.required(OwnedVariable::ClientConfig)
        );
        let empty = captured
            .required(OwnedVariable::ProjectRoot)
            .expect_err("zero-byte project root must fail required");
        assert_eq!(
            empty.reason,
            PresenceReason::Empty,
            "input: zero-byte __NIX_MOAT_PROJECT_ROOT; expected Empty presence failure; actual: {:?}",
            empty.reason
        );
    }

    #[test]
    fn required_policy_reports_structured_absence_and_emptiness() {
        let (missing, _source) = capture(Owner::MoatServer, &[]);
        let error = missing
            .required(OwnedVariable::ProbeTimeout)
            .expect_err("missing probe timeout must fail required");
        assert_eq!(
            error.variable,
            OwnedVariable::ProbeTimeout,
            "input: missing probe timeout; expected variable identity ProbeTimeout; actual: {:?}",
            error.variable
        );
        assert_eq!(
            error.variable_name(),
            "__NIX_MOAT_PROBE_TIMEOUT",
            "input: missing probe timeout; expected shared vocabulary name; actual: {:?}",
            error.variable_name()
        );
        assert_eq!(
            error.reason,
            PresenceReason::NotSet,
            "input: missing probe timeout; expected NotSet; actual: {:?}",
            error.reason
        );
        assert_eq!(
            error.to_string(),
            "value is not set",
            "input: missing probe timeout; expected uniform not-set cause; actual: {:?}",
            error.to_string()
        );

        let (empty, _source) = capture(Owner::MoatServer, &[("__NIX_MOAT_PROBE_TIMEOUT", b"")]);
        let error = empty
            .required(OwnedVariable::ProbeTimeout)
            .expect_err("empty probe timeout must fail required");
        assert_eq!(
            error.reason,
            PresenceReason::Empty,
            "input: zero-byte probe timeout; expected Empty; actual: {:?}",
            error.reason
        );
        assert_eq!(
            error.to_string(),
            "value is empty",
            "input: zero-byte probe timeout; expected uniform empty cause; actual: {:?}",
            error.to_string()
        );

        let (present, _source) = capture(Owner::MoatServer, &[("__NIX_MOAT_PROBE_TIMEOUT", b"17")]);
        assert_eq!(
            present.required(OwnedVariable::ProbeTimeout),
            Ok(OsStr::new("17")),
            "input: supplied probe timeout; expected raw value; actual: {:?}",
            present.required(OwnedVariable::ProbeTimeout)
        );
    }

    #[test]
    fn default_when_unset_policy_defaults_only_on_absence() {
        let default = OsStr::new("10");

        let (missing, _source) = capture(Owner::MoatServer, &[]);
        assert_eq!(
            missing.default_when_unset(OwnedVariable::ProbeTimeout, default),
            Ok(OsString::from("10")),
            "input: missing probe timeout; expected default value; actual: {:?}",
            missing.default_when_unset(OwnedVariable::ProbeTimeout, default)
        );

        let (empty, _source) = capture(Owner::MoatServer, &[("__NIX_MOAT_PROBE_TIMEOUT", b"")]);
        let error = empty
            .default_when_unset(OwnedVariable::ProbeTimeout, default)
            .expect_err("empty probe timeout must be rejected by default-when-unset");
        assert_eq!(
            error.reason,
            PresenceReason::Empty,
            "input: zero-byte probe timeout; expected Empty; actual: {:?}",
            error.reason
        );

        let raw = vec![0xff, b'1'];
        let (present, _source) = capture(Owner::MoatServer, &[("__NIX_MOAT_PROBE_TIMEOUT", &raw)]);
        assert_eq!(
            present.default_when_unset(OwnedVariable::ProbeTimeout, default),
            Ok(OsString::from_vec(raw)),
            "input: non-UTF-8 probe timeout; expected raw supplied value; actual: {:?}",
            present.default_when_unset(OwnedVariable::ProbeTimeout, default)
        );
    }

    #[test]
    fn owned_environment_uses_private_namespace_and_ignores_old_prefix() {
        let expected = [
            (OwnedVariable::ClientConfig, "__NIX_MOAT_CLIENT_CONFIG"),
            (OwnedVariable::CtlConfig, "__NIX_MOAT_CTL_CONFIG"),
            (OwnedVariable::ProjectRoot, "__NIX_MOAT_PROJECT_ROOT"),
            (OwnedVariable::Container, "__NIX_MOAT_CONTAINER"),
            (OwnedVariable::ServerPath, "__NIX_MOAT_SERVER_PATH"),
            (
                OwnedVariable::CommandWrapperPackages,
                "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES",
            ),
            (OwnedVariable::ProbeTimeout, "__NIX_MOAT_PROBE_TIMEOUT"),
            (OwnedVariable::LogLevel, "__NIX_MOAT_LOG_LEVEL"),
            (
                OwnedVariable::LoadedMoatDevShellFingerprint,
                "__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT",
            ),
            (
                OwnedVariable::BaseEnvironment,
                "__NIX_MOAT_BASE_ENVIRONMENT",
            ),
        ];
        for (variable, name) in expected {
            assert_eq!(
                variable.name(),
                name,
                "input: {variable:?}; expected private namespace name {name:?}; actual: {:?}",
                variable.name()
            );
        }

        let old_client_config = concat!("NIX", "_MOAT_CLIENT_CONFIG");
        let old_project_root = concat!("NIX", "_MOAT_PROJECT_ROOT");
        let (captured, source) = capture(
            Owner::MoatClient,
            &[
                (old_client_config, b"old-client"),
                (old_project_root, b"/old-root"),
            ],
        );
        assert!(
            source.values.contains_key(old_client_config)
                && source.values.contains_key(old_project_root),
            "input: old namespace variables; expected old names to remain unowned and untouched; actual keys: {:?}",
            source.values.keys().collect::<Vec<_>>()
        );
        let missing = captured
            .required(OwnedVariable::ProjectRoot)
            .expect_err("old namespace project root must not satisfy the private name");
        assert_eq!(
            missing.reason,
            PresenceReason::NotSet,
            "input: only old namespace variables; expected missing private project root; actual: {:?}",
            missing.reason
        );
    }

    #[test]
    fn unset_or_empty_as_absent_policy_treats_both_as_absent() {
        let (missing, _source) = capture(Owner::MoatLauncher, &[]);
        assert_eq!(
            missing.unset_or_empty_as_absent(OwnedVariable::CommandWrapperPackages),
            None,
            "input: missing package list; expected absent; actual: {:?}",
            missing.unset_or_empty_as_absent(OwnedVariable::CommandWrapperPackages)
        );

        let (empty, _source) = capture(
            Owner::MoatLauncher,
            &[("__NIX_MOAT_COMMAND_WRAPPER_PACKAGES", b"")],
        );
        assert_eq!(
            empty.unset_or_empty_as_absent(OwnedVariable::CommandWrapperPackages),
            None,
            "input: zero-byte package list; expected absent; actual: {:?}",
            empty.unset_or_empty_as_absent(OwnedVariable::CommandWrapperPackages)
        );

        let raw = vec![b'[', 0xff, b']'];
        let (present, _source) = capture(
            Owner::MoatLauncher,
            &[("__NIX_MOAT_COMMAND_WRAPPER_PACKAGES", &raw)],
        );
        assert_eq!(
            present.unset_or_empty_as_absent(OwnedVariable::CommandWrapperPackages),
            Some(OsStr::from_bytes(&raw)),
            "input: non-UTF-8 package list; expected raw supplied value; actual: {:?}",
            present.unset_or_empty_as_absent(OwnedVariable::CommandWrapperPackages)
        );
    }
}
