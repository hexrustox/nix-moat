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
    WATCH_FILE_FLAG, command_failure,
    fingerprint::Fingerprint,
    hex_encode,
    launcher_config::{LAUNCHER_CONFIG_ENV, LauncherConfig},
    watch_files::watch_files_fingerprint,
};

const IMAGE_REF_FLAG: &str = "--image-ref";
const IMAGE_PATH_FLAG: &str = "--image-path";
const IMAGE_DRV_FLAG: &str = "--image-drv";
const PODMAN_CREATE_OPTION_FLAG: &str = "--podman-create-option";
const LAUNCHER_PATH: &str = "/bin/moat-launcher";
const WATCH_FILES_LABEL: &str = "nix-moat.watch-files-fingerprint";
const OPTIONS_FINGERPRINT_LABEL: &str = "nix-moat.options-fingerprint";

struct Config {
    reference: OsString,
    store_path: PathBuf,
    derivation: OsString,
    watch_files: Vec<OsString>,
    podman_create_options: Vec<OsString>,
}

struct Fingerprints {
    watch_files: String,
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
        Err(message) => {
            let _ = writeln!(io::stderr().lock(), "nix-moat: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let config = parse_args()?;
    validate_podman_create_options(&config.podman_create_options)?;
    let root = discover_project_root()?;
    let fingerprints = Fingerprints {
        watch_files: watch_files_fingerprint(&root, &config.watch_files)?,
        options: podman_create_options_fingerprint(&config.podman_create_options)?,
    };
    let launcher_config = build_launcher_config(&config.watch_files, &fingerprints.watch_files)?;
    let container = container_name(&root);
    ensure_container(&config, &root, &container, &fingerprints, &launcher_config)?;
    print_assignments(&root, &container)
}

fn build_launcher_config(
    watch_files: &[OsString],
    watch_files_fingerprint: &str,
) -> Result<LauncherConfig, String> {
    let watch_files = watch_files
        .iter()
        .map(|watch_file| {
            watch_file.to_str().map(str::to_owned).ok_or_else(|| {
                format!(
                    "watch file '{}' is not valid UTF-8 for launcher configuration",
                    watch_file.to_string_lossy()
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    LauncherConfig::new(watch_files_fingerprint.to_owned(), watch_files)
}

fn parse_args() -> Result<Config, String> {
    let mut arguments = env::args_os().skip(1);
    let mut image_ref: Option<OsString> = None;
    let mut image_path: Option<OsString> = None;
    let mut image_drv: Option<OsString> = None;
    let mut watch_files = Vec::new();
    let mut podman_create_options = Vec::new();

    while let Some(argument) = arguments.next() {
        let flag = argument
            .to_str()
            .ok_or_else(|| format!("unrecognized argument '{}'", argument.to_string_lossy()))?;
        if flag == WATCH_FILE_FLAG {
            watch_files.push(next_value(&mut arguments, flag)?);
            continue;
        }
        if flag == PODMAN_CREATE_OPTION_FLAG {
            podman_create_options.push(next_value(&mut arguments, flag)?);
            continue;
        }
        let slot = match flag {
            IMAGE_REF_FLAG => &mut image_ref,
            IMAGE_PATH_FLAG => &mut image_path,
            IMAGE_DRV_FLAG => &mut image_drv,
            _ => return Err(format!("unrecognized argument '{flag}'")),
        };
        if slot.is_some() {
            return Err(format!("argument '{flag}' was provided more than once"));
        }
        *slot = Some(next_value(&mut arguments, flag)?);
    }

    let image_ref =
        image_ref.ok_or_else(|| format!("missing required argument '{IMAGE_REF_FLAG}'"))?;
    let image_path =
        image_path.ok_or_else(|| format!("missing required argument '{IMAGE_PATH_FLAG}'"))?;
    let image_drv =
        image_drv.ok_or_else(|| format!("missing required argument '{IMAGE_DRV_FLAG}'"))?;

    Ok(Config {
        reference: image_ref,
        store_path: PathBuf::from(image_path),
        derivation: image_drv,
        watch_files,
        podman_create_options,
    })
}

fn next_value<I>(arguments: &mut I, flag: &str) -> Result<OsString, String>
where
    I: Iterator<Item = OsString>,
{
    arguments
        .next()
        .ok_or_else(|| format!("argument '{flag}' requires a value"))
}

fn validate_podman_create_options(options: &[OsString]) -> Result<(), String> {
    for option in options {
        let bytes = option.as_os_str().as_bytes();
        for forbidden in ["--name", "--rm", "--replace"] {
            let forbidden_bytes = forbidden.as_bytes();
            if bytes == forbidden_bytes
                || bytes
                    .strip_prefix(forbidden_bytes)
                    .is_some_and(|rest| rest.starts_with(b"="))
            {
                return Err(format!(
                    "podman create option '{}' is not allowed because nix-moat manages container identity and persistence",
                    option.to_string_lossy()
                ));
            }
        }
    }
    Ok(())
}

fn podman_create_options_fingerprint(options: &[OsString]) -> Result<String, String> {
    let mut fingerprint = Fingerprint::new();
    let count = u32::try_from(options.len())
        .map_err(|_| "too many podman create options to fingerprint".to_owned())?;
    fingerprint.write_bytes(&count.to_le_bytes())?;
    for option in options {
        fingerprint.write_length_prefixed(option.as_bytes())?;
    }
    Ok(fingerprint.finish())
}

fn discover_project_root() -> Result<PathBuf, String> {
    let current =
        env::current_dir().map_err(|error| format!("failed to read current directory: {error}"))?;
    let canonical = fs::canonicalize(&current).map_err(|error| {
        format!(
            "failed to resolve current directory '{}': {error}",
            current.display()
        )
    })?;

    for ancestor in canonical.ancestors() {
        if ancestor.join("flake.nix").is_file() {
            return Ok(ancestor.to_path_buf());
        }
    }

    Err(format!(
        "could not find a flake.nix in '{}' or any parent directory",
        canonical.display()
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
) -> Result<(), String> {
    let exists = podman(&[
        OsStr::new("container"),
        OsStr::new("exists"),
        OsStr::new(container),
    ])?;
    if exists.status.success() {
        return ensure_existing_container(config, root, container, fingerprints, launcher_config);
    }
    if exists.status.code() != Some(1) {
        return Err(format!(
            "failed to check whether container '{container}' exists (podman {})",
            describe_status(&exists)
        ));
    }

    create_container(config, root, container, fingerprints, launcher_config)
}

fn ensure_existing_container(
    config: &Config,
    root: &Path,
    container: &str,
    fingerprints: &Fingerprints,
    launcher_config: &LauncherConfig,
) -> Result<(), String> {
    let running = inspect_running(container)?;
    let current_watch_files = inspect_label(container, WATCH_FILES_LABEL)?;
    let current_options = inspect_label(container, OPTIONS_FINGERPRINT_LABEL)?;
    if current_watch_files != fingerprints.watch_files || current_options != fingerprints.options {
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
        return Err(command_failure(
            &format!("failed to start existing container '{container}'"),
            &start,
        ));
    }
    Ok(())
}

fn inspect_running(container: &str) -> Result<bool, String> {
    let inspect = inspect(container, "{{.State.Running}}")?;
    Ok(String::from_utf8_lossy(&inspect.stdout).trim() == "true")
}

fn inspect_label(container: &str, label: &str) -> Result<String, String> {
    let format = format!("{{{{index .Config.Labels \"{label}\"}}}}");
    let inspect = inspect(container, &format)?;
    Ok(String::from_utf8_lossy(&inspect.stdout).trim().to_owned())
}

fn inspect(container: &str, format: &str) -> Result<Output, String> {
    let inspect = podman(&[
        OsStr::new("inspect"),
        OsStr::new("--format"),
        OsStr::new(format),
        OsStr::new(container),
    ])?;
    if !inspect.status.success() {
        return Err(command_failure(
            &format!("failed to inspect container '{container}'"),
            &inspect,
        ));
    }
    Ok(inspect)
}

fn stop_container(container: &str) -> Result<(), String> {
    let stop = podman(&[OsStr::new("stop"), OsStr::new(container)])?;
    if !stop.status.success() {
        return Err(command_failure(
            &format!("failed to stop outdated container '{container}'"),
            &stop,
        ));
    }
    Ok(())
}

fn remove_container(container: &str) -> Result<(), String> {
    let remove = podman(&[OsStr::new("rm"), OsStr::new(container)])?;
    if !remove.status.success() {
        return Err(command_failure(
            &format!("failed to remove outdated container '{container}'"),
            &remove,
        ));
    }
    Ok(())
}

fn create_container(
    config: &Config,
    root: &Path,
    container: &str,
    fingerprints: &Fingerprints,
    launcher_config: &LauncherConfig,
) -> Result<(), String> {
    realize_image(config)?;
    load_image(config)?;

    let volume = format!("{}:{}:rw", root.display(), root.display());
    let watch_label = format!("{WATCH_FILES_LABEL}={}", fingerprints.watch_files);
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
    arguments.extend([
        OsStr::new("--label"),
        OsStr::new(&watch_label),
        OsStr::new("--label"),
        OsStr::new(&options_label),
        OsStr::new("--env"),
        OsStr::new(&launcher_environment),
        config.reference.as_os_str(),
        OsStr::new(LAUNCHER_PATH),
    ]);
    let create = podman(&arguments)?;
    if !create.status.success() {
        return Err(command_failure(
            &format!(
                "failed to create container '{container}' from image '{}'",
                config.image_ref()
            ),
            &create,
        ));
    }

    let start = podman(&[OsStr::new("start"), OsStr::new(container)])?;
    if !start.status.success() {
        return Err(command_failure(
            &format!("failed to start newly created container '{container}'"),
            &start,
        ));
    }
    Ok(())
}

fn realize_image(config: &Config) -> Result<(), String> {
    let output = run_tool(
        "nix-store",
        &[OsStr::new("--realise"), config.derivation.as_os_str()],
    )
    .map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            format!(
                "'nix-store' is required on PATH to realize the pinned image '{}'",
                config.image_ref()
            )
        } else {
            format!(
                "failed to run nix-store to realize pinned image '{}': {error}",
                config.image_ref()
            )
        }
    })?;
    if !output.status.success() {
        return Err(command_failure(
            &format!(
                "failed to realize pinned image '{}' from '{}'",
                config.image_ref(),
                config.derivation.to_string_lossy()
            ),
            &output,
        ));
    }
    Ok(())
}

fn load_image(config: &Config) -> Result<(), String> {
    let output = podman(&[
        OsStr::new("load"),
        OsStr::new("-i"),
        config.store_path.as_os_str(),
    ])?;
    if !output.status.success() {
        return Err(command_failure(
            &format!(
                "failed to load pinned image '{}' into Podman",
                config.image_ref()
            ),
            &output,
        ));
    }
    Ok(())
}

fn podman(arguments: &[&OsStr]) -> Result<Output, String> {
    run_tool("podman", arguments).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            "system podman is required on PATH, but 'podman' was not found".to_owned()
        } else {
            format!("failed to run podman: {error}")
        }
    })
}

fn run_tool(program: &str, arguments: &[&OsStr]) -> io::Result<Output> {
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
}

fn describe_status(output: &Output) -> String {
    match output.status.code() {
        Some(code) => format!("exited {code}"),
        None => "terminated by signal".to_owned(),
    }
}

fn print_assignments(root: &Path, container: &str) -> Result<(), String> {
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
        .map_err(|error| format!("failed to write exported assignments: {error}"))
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
