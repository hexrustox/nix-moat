//! `moat-ctl` manages the host-side lifecycle of a project's moat container.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};

use sha2::{Digest, Sha256};

use nix_moat::{
    Detail, Failure,
    ctl_config::{CTL_CONFIG_ENV, CtlConfig},
    fingerprint::Fingerprint,
    hex_encode,
    launcher_config::{LAUNCHER_CONFIG_ENV, LauncherConfig},
    moat_dev_shell_fingerprint::MoatDevShellFingerprint,
    quote, spawn_failure,
    watch_files::WatchFiles,
};

const LAUNCHER_PATH: &str = "/bin/moat-launcher";
const MOAT_DEV_SHELL_FINGERPRINT_LABEL: &str = "nix-moat.moat-devshell-fingerprint";
const OPTIONS_FINGERPRINT_LABEL: &str = "nix-moat.options-fingerprint";

struct Config {
    reference: OsString,
    store_path: PathBuf,
    derivation: OsString,
    watch_files: Vec<OsString>,
    moat_dev_shell_name: String,
    podman_create_options: Vec<OsString>,
}

struct Fingerprints {
    moat_dev_shell_fingerprint: MoatDevShellFingerprint,
    options: String,
}

impl Config {
    fn image_ref(&self) -> String {
        self.reference.to_string_lossy().into_owned()
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            let rendered = failure.render_cli_line(env!("CARGO_BIN_NAME"));
            let _ = io::stderr().lock().write_all(rendered.as_bytes());
            ExitCode::from(failure.exit_code())
        }
    }
}

fn run() -> Result<(), Failure> {
    let config = parse_config()?;
    validate_podman_create_options(&config.podman_create_options)?;
    let root = discover_project_root()?;
    let watch_files = WatchFiles::new(&config.watch_files)?;
    let fingerprints = Fingerprints {
        moat_dev_shell_fingerprint: watch_files.fingerprint(&root, &config.moat_dev_shell_name)?,
        options: podman_create_options_fingerprint(&config.podman_create_options)?,
    };
    let launcher_config = build_launcher_config(
        &config.moat_dev_shell_name,
        &config.watch_files,
        &fingerprints.moat_dev_shell_fingerprint,
    )?;
    let container = container_name(&root);
    ensure_container(&config, &root, &container, &fingerprints, &launcher_config)?;
    print_assignments(&root, &container)
}

fn build_launcher_config(
    moat_dev_shell_name: &str,
    watch_files: &[OsString],
    moat_dev_shell_fingerprint: &MoatDevShellFingerprint,
) -> Result<LauncherConfig, Failure> {
    let watch_files = watch_files
        .iter()
        .map(|watch_file| {
            watch_file.to_str().map(str::to_owned).ok_or_else(|| {
                Failure::invalid(format!(
                    "watch file {}",
                    quote(watch_file.to_string_lossy())
                ))
                .cause(Detail::new("is not valid UTF-8 for launcher configuration"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    LauncherConfig::new(
        moat_dev_shell_name.to_owned(),
        moat_dev_shell_fingerprint.clone(),
        watch_files,
    )
}

fn parse_config() -> Result<Config, Failure> {
    let value = env::var_os(CTL_CONFIG_ENV).ok_or_else(|| {
        Failure::invalid(format!("environment variable {CTL_CONFIG_ENV}"))
            .cause(Detail::new("value is not set"))
            .hint("enter the host devshell")
    })?;
    let config = CtlConfig::parse(value.as_bytes())
        .map_err(|failure| failure.hint("enter the host devshell"))?;

    // SAFETY: `moat-ctl` is single-threaded while reading its startup
    // configuration, so no other code accesses the process environment.
    unsafe {
        env::remove_var(CTL_CONFIG_ENV);
    }

    Ok(Config {
        reference: OsString::from(config.image_ref()),
        store_path: PathBuf::from(config.image_path()),
        derivation: OsString::from(config.image_drv()),
        watch_files: config.watch_files().iter().map(OsString::from).collect(),
        moat_dev_shell_name: config.moat_dev_shell_name().to_owned(),
        podman_create_options: config
            .podman_create_options()
            .iter()
            .map(OsString::from)
            .collect(),
    })
}

fn validate_podman_create_options(options: &[OsString]) -> Result<(), Failure> {
    for option in options {
        let bytes = option.as_os_str().as_bytes();
        for forbidden in ["--name", "--rm", "--replace"] {
            let forbidden_bytes = forbidden.as_bytes();
            if bytes == forbidden_bytes
                || bytes
                    .strip_prefix(forbidden_bytes)
                    .is_some_and(|rest| rest.starts_with(b"="))
            {
                return Err(Failure::invalid(format!(
                    "podman create option {}",
                    quote(option.to_string_lossy())
                ))
                .cause(Detail::new(
                    "is not allowed because nix-moat manages container identity and persistence",
                )));
            }
        }
    }
    Ok(())
}

fn podman_create_options_fingerprint(options: &[OsString]) -> Result<String, Failure> {
    let mut fingerprint = Fingerprint::new();
    let count = u32::try_from(options.len()).map_err(|_| {
        Failure::cannot("fingerprint", "podman create options")
            .cause(Detail::new("too many options for the 32-bit length prefix"))
    })?;
    fingerprint.write_bytes(&count.to_le_bytes())?;
    for option in options {
        fingerprint.write_length_prefixed(option.as_bytes())?;
    }
    Ok(fingerprint.finish())
}

fn discover_project_root() -> Result<PathBuf, Failure> {
    let current = env::current_dir()
        .map_err(|error| Failure::cannot("read", "current directory").cause(error))?;
    let canonical = fs::canonicalize(&current).map_err(|error| {
        Failure::cannot(
            "resolve",
            format!("current directory {}", quote(current.display())),
        )
        .cause(error)
    })?;

    for ancestor in canonical.ancestors() {
        if ancestor.join("flake.nix").is_file() {
            return Ok(ancestor.to_path_buf());
        }
    }

    Err(Failure::cannot(
        "find",
        format!(
            "flake.nix in {} or any parent directory",
            quote(canonical.display())
        ),
    ))
}

fn container_name(root: &Path) -> String {
    format!("nix-moat-{}-{}", sanitized_basename(root), project_id(root))
}

fn project_id(root: &Path) -> String {
    let digest = Sha256::digest(root.as_os_str().as_bytes());
    let mut id = hex_encode(&digest);
    id.truncate(12);
    id
}

fn sanitized_basename(root: &Path) -> String {
    let name = root
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed =
        sanitized.trim_start_matches(|character: char| !character.is_ascii_alphanumeric());
    if trimmed.is_empty() {
        "project".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn ensure_container(
    config: &Config,
    root: &Path,
    container: &str,
    fingerprints: &Fingerprints,
    launcher_config: &LauncherConfig,
) -> Result<(), Failure> {
    let exists = podman(&[
        OsStr::new("container"),
        OsStr::new("exists"),
        OsStr::new(container),
    ])?;
    if exists.status.success() {
        return ensure_existing_container(config, root, container, fingerprints, launcher_config);
    }
    if exists.status.code() != Some(1) {
        return Err(Failure::cannot(
            "check",
            format!("whether container {} exists", quote(container)),
        )
        .command_failure("podman", &exists));
    }

    create_container(config, root, container, fingerprints, launcher_config)
}

fn ensure_existing_container(
    config: &Config,
    root: &Path,
    container: &str,
    fingerprints: &Fingerprints,
    launcher_config: &LauncherConfig,
) -> Result<(), Failure> {
    let running = inspect_running(container)?;
    let current = match &fingerprints.moat_dev_shell_fingerprint {
        MoatDevShellFingerprint::Empty => false,
        MoatDevShellFingerprint::Active(moat_dev_shell_fingerprint) => {
            let current_moat_dev_shell_fingerprint =
                inspect_label(container, MOAT_DEV_SHELL_FINGERPRINT_LABEL)?;
            let current_options = inspect_label(container, OPTIONS_FINGERPRINT_LABEL)?;
            current_moat_dev_shell_fingerprint == *moat_dev_shell_fingerprint
                && current_options == fingerprints.options
        }
    };
    if !current {
        if running {
            stop_container(container)?;
        }
        remove_container(container)?;
        return create_container(config, root, container, fingerprints, launcher_config);
    }

    if running {
        return Ok(());
    }

    let start = podman(&[OsStr::new("start"), OsStr::new(container)])?;
    if !start.status.success() {
        return Err(
            Failure::cannot("start", format!("existing container {}", quote(container)))
                .command_failure("podman", &start),
        );
    }
    Ok(())
}

fn inspect_running(container: &str) -> Result<bool, Failure> {
    let inspect = inspect(container, "{{.State.Running}}")?;
    Ok(String::from_utf8_lossy(&inspect.stdout).trim() == "true")
}

fn inspect_label(container: &str, label: &str) -> Result<String, Failure> {
    let format = format!("{{{{index .Config.Labels \"{label}\"}}}}");
    let inspect = inspect(container, &format)?;
    Ok(String::from_utf8_lossy(&inspect.stdout).trim().to_owned())
}

fn inspect(container: &str, format: &str) -> Result<Output, Failure> {
    let inspect = podman(&[
        OsStr::new("inspect"),
        OsStr::new("--format"),
        OsStr::new(format),
        OsStr::new(container),
    ])?;
    if !inspect.status.success() {
        return Err(
            Failure::cannot("inspect", format!("container {}", quote(container)))
                .command_failure("podman", &inspect),
        );
    }
    Ok(inspect)
}

fn stop_container(container: &str) -> Result<(), Failure> {
    let stop = podman(&[OsStr::new("stop"), OsStr::new(container)])?;
    if !stop.status.success() {
        return Err(
            Failure::cannot("stop", format!("outdated container {}", quote(container)))
                .command_failure("podman", &stop),
        );
    }
    Ok(())
}

fn remove_container(container: &str) -> Result<(), Failure> {
    let remove = podman(&[OsStr::new("rm"), OsStr::new(container)])?;
    if !remove.status.success() {
        return Err(
            Failure::cannot("remove", format!("outdated container {}", quote(container)))
                .command_failure("podman", &remove),
        );
    }
    Ok(())
}

fn create_container(
    config: &Config,
    root: &Path,
    container: &str,
    fingerprints: &Fingerprints,
    launcher_config: &LauncherConfig,
) -> Result<(), Failure> {
    realize_image(config)?;
    load_image(config)?;

    let volume = format!("{}:{}:rw", root.display(), root.display());
    let moat_dev_shell_fingerprint_label = match &fingerprints.moat_dev_shell_fingerprint {
        MoatDevShellFingerprint::Active(fingerprint) => {
            Some(format!("{MOAT_DEV_SHELL_FINGERPRINT_LABEL}={fingerprint}"))
        }
        MoatDevShellFingerprint::Empty => None,
    };
    let options_label = format!("{OPTIONS_FINGERPRINT_LABEL}={}", fingerprints.options);
    let launcher_environment = format!("{LAUNCHER_CONFIG_ENV}={}", launcher_config.to_json()?);
    let mut arguments = vec![
        OsStr::new("create"),
        OsStr::new("--name"),
        OsStr::new(container),
        OsStr::new("--init"),
        OsStr::new("--workdir"),
        root.as_os_str(),
        OsStr::new("--volume"),
        OsStr::new(&volume),
    ];
    arguments.extend(config.podman_create_options.iter().map(OsString::as_os_str));
    if let Some(label) = &moat_dev_shell_fingerprint_label {
        arguments.push(OsStr::new("--label"));
        arguments.push(OsStr::new(label));
    }
    arguments.extend([
        OsStr::new("--label"),
        OsStr::new(&options_label),
        OsStr::new("--env"),
        OsStr::new(&launcher_environment),
        config.reference.as_os_str(),
        OsStr::new(LAUNCHER_PATH),
    ]);
    let create = podman(&arguments)?;
    if !create.status.success() {
        return Err(Failure::cannot(
            "create",
            format!(
                "container {} from image {}",
                quote(container),
                quote(config.image_ref())
            ),
        )
        .command_failure("podman", &create));
    }

    let start = podman(&[OsStr::new("start"), OsStr::new(container)])?;
    if !start.status.success() {
        return Err(Failure::cannot(
            "start",
            format!("newly created container {}", quote(container)),
        )
        .command_failure("podman", &start));
    }
    Ok(())
}

fn realize_image(config: &Config) -> Result<(), Failure> {
    let output = run_tool(
        "nix-store",
        &[OsStr::new("--realise"), config.derivation.as_os_str()],
    )
    .map_err(|error| spawn_failure("nix-store", error))?;
    if !output.status.success() {
        return Err(Failure::cannot(
            "realize",
            format!(
                "pinned image {} from {}",
                quote(config.image_ref()),
                quote(config.derivation.to_string_lossy())
            ),
        )
        .command_failure("nix-store", &output));
    }
    Ok(())
}

fn load_image(config: &Config) -> Result<(), Failure> {
    let output = podman(&[
        OsStr::new("load"),
        OsStr::new("-i"),
        config.store_path.as_os_str(),
    ])?;
    if !output.status.success() {
        return Err(Failure::cannot(
            "load",
            format!("pinned image {} into Podman", quote(config.image_ref())),
        )
        .command_failure("podman", &output));
    }
    Ok(())
}

fn podman(arguments: &[&OsStr]) -> Result<Output, Failure> {
    run_tool("podman", arguments).map_err(|error| spawn_failure("podman", error))
}

fn run_tool(program: &str, arguments: &[&OsStr]) -> io::Result<Output> {
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
}

fn print_assignments(root: &Path, container: &str) -> Result<(), Failure> {
    let mut output = Vec::new();
    output.extend_from_slice(b"export NIX_MOAT_PROJECT_ROOT=");
    output.extend_from_slice(&shell_quote(root.as_os_str().as_bytes()));
    output.push(b'\n');
    output.extend_from_slice(b"export NIX_MOAT_CONTAINER=");
    output.extend_from_slice(&shell_quote(container.as_bytes()));
    output.push(b'\n');

    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&output)
        .and_then(|()| stdout.flush())
        .map_err(|error| Failure::cannot("write", "exported assignments").cause(error))
}

fn shell_quote(bytes: &[u8]) -> Vec<u8> {
    let mut quoted = Vec::with_capacity(bytes.len() + 2);
    quoted.push(b'\'');
    for &byte in bytes {
        if byte == b'\'' {
            quoted.extend_from_slice(b"'\\''");
        } else {
            quoted.push(byte);
        }
    }
    quoted.push(b'\'');
    quoted
}
