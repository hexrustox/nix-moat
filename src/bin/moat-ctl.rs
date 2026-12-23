//! `moat-ctl` manages the host-side lifecycle of a project's moat container.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};

const IMAGE_REF_FLAG: &str = "--image-ref";
const IMAGE_PATH_FLAG: &str = "--image-path";
const IMAGE_DRV_FLAG: &str = "--image-drv";
const WATCH_FILE_FLAG: &str = "--watch-file";
const PODMAN_CREATE_OPTION_FLAG: &str = "--podman-create-option";
const WATCH_FILES_LABEL: &str = "nix-moat.watch-files-hash";
const OPTIONS_FINGERPRINT_LABEL: &str = "nix-moat.options-fingerprint";

struct Config {
    reference: OsString,
    store_path: PathBuf,
    derivation: OsString,
    watch_files: Vec<OsString>,
    podman_create_options: Vec<OsString>,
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
    let watch_files_hash = watch_files_fingerprint(&root, &config.watch_files)?;
    let options_fingerprint = options_fingerprint(&config.podman_create_options)?;
    let container = container_name(&root);
    ensure_container(
        &config,
        &root,
        &container,
        &watch_files_hash,
        &options_fingerprint,
    )?;
    print_assignments(&root, &container)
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

fn options_fingerprint(options: &[OsString]) -> Result<String, String> {
    let mut fingerprinted = Vec::new();
    let count = u32::try_from(options.len())
        .map_err(|_| "too many podman create options to fingerprint".to_owned())?;
    fingerprinted.extend_from_slice(&count.to_le_bytes());
    for option in options {
        append_length_prefixed(&mut fingerprinted, option.as_bytes())?;
    }
    Ok(sha256_hex(&fingerprinted))
}

fn watch_files_fingerprint(root: &Path, configured: &[OsString]) -> Result<String, String> {
    for watch_file in configured {
        validate_watch_path(watch_file.as_os_str())?;
    }

    let mut watch_files: Vec<&OsStr> = configured
        .iter()
        .map(OsString::as_os_str)
        .collect::<Vec<_>>();
    watch_files.sort_unstable_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    watch_files.dedup_by(|left, right| left.as_bytes() == right.as_bytes());

    let mut fingerprinted = Vec::new();
    for watch_file in watch_files {
        let content = read_watch_file(root, watch_file)?;
        append_length_prefixed(&mut fingerprinted, watch_file.as_bytes())?;
        match content {
            Some(content) => {
                fingerprinted.push(1);
                append_length_prefixed(&mut fingerprinted, &content)?;
            }
            None => fingerprinted.push(0),
        }
    }

    Ok(sha256_hex(&fingerprinted))
}

fn validate_watch_path(configured: &OsStr) -> Result<(), String> {
    let path = Path::new(configured);
    let mut depth = 0_usize;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth = depth.checked_sub(1).ok_or_else(|| {
                    format!(
                        "watch file path '{}' escapes the project root",
                        configured.to_string_lossy()
                    )
                })?;
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "watch file path '{}' must be relative to the project root",
                    configured.to_string_lossy()
                ));
            }
        }
    }
    Ok(())
}

fn read_watch_file(root: &Path, configured: &OsStr) -> Result<Option<Vec<u8>>, String> {
    let display = configured.to_string_lossy();
    let full_path = root.join(configured);
    let metadata = match fs::metadata(&full_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("failed to inspect watch file '{display}': {error}"));
        }
    };
    if metadata.is_dir() {
        return Err(format!("watch file '{display}' is a directory"));
    }
    if !metadata.is_file() {
        return Err(format!("watch file '{display}' is not a regular file"));
    }

    match fs::read(&full_path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("failed to read watch file '{display}': {error}")),
    }
}

fn append_length_prefixed(buffer: &mut Vec<u8>, bytes: &[u8]) -> Result<(), String> {
    let length =
        u32::try_from(bytes.len()).map_err(|_| "fingerprint entry is too large".to_owned())?;
    buffer.extend_from_slice(&length.to_le_bytes());
    buffer.extend_from_slice(bytes);
    Ok(())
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
    let digest = sha256_hex(root.as_os_str().as_bytes());
    digest.chars().take(12).collect()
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
    watch_files_hash: &str,
    options_fingerprint: &str,
) -> Result<(), String> {
    let exists = podman(&[
        OsStr::new("container"),
        OsStr::new("exists"),
        OsStr::new(container),
    ])?;
    if exists.status.success() {
        return ensure_existing_container(
            config,
            root,
            container,
            watch_files_hash,
            options_fingerprint,
        );
    }
    if exists.status.code() != Some(1) {
        return Err(format!(
            "failed to check whether container '{container}' exists (podman {})",
            describe_status(&exists)
        ));
    }

    create_container(
        config,
        root,
        container,
        watch_files_hash,
        options_fingerprint,
    )
}

fn ensure_existing_container(
    config: &Config,
    root: &Path,
    container: &str,
    watch_files_hash: &str,
    options_fingerprint: &str,
) -> Result<(), String> {
    let running = inspect_running(container)?;
    let current_watch_hash = inspect_label(container, WATCH_FILES_LABEL)?;
    let current_options_fingerprint = inspect_label(container, OPTIONS_FINGERPRINT_LABEL)?;
    if current_watch_hash != watch_files_hash || current_options_fingerprint != options_fingerprint
    {
        if running {
            stop_container(container)?;
        }
        remove_container(container)?;
        return create_container(
            config,
            root,
            container,
            watch_files_hash,
            options_fingerprint,
        );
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
    watch_files_hash: &str,
    options_fingerprint: &str,
) -> Result<(), String> {
    realize_image(config)?;
    load_image(config)?;

    let volume = format!("{}:{}:rw", root.display(), root.display());
    let watch_label = format!("{WATCH_FILES_LABEL}={watch_files_hash}");
    let options_label = format!("{OPTIONS_FINGERPRINT_LABEL}={options_fingerprint}");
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
        config.reference.as_os_str(),
        OsStr::new("/bin/nix"),
        OsStr::new("develop"),
        OsStr::new(".#moat"),
        OsStr::new("--command"),
        OsStr::new("moat-server"),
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

fn command_failure(context: &str, output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        format!("{context} ({})", output.status)
    } else {
        format!("{context}: {detail}")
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

fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256(data);
    let mut output = String::with_capacity(64);
    for byte in digest {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

// The crate intentionally has no dependencies, so project ids and watch-file
// fingerprints use a self-contained SHA-256 implementation instead of
// `sha256sum` or a crate.
const SHA256_INITIAL: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_INITIAL;
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    let bit_len = u64::try_from(data.len())
        .ok()
        .and_then(|length| length.checked_mul(8))
        .unwrap_or(u64::MAX);
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.as_chunks::<64>().0 {
        let mut schedule = [0_u32; 64];
        for (index, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            schedule[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let s0 = schedule[index - 15].rotate_right(7)
                ^ schedule[index - 15].rotate_right(18)
                ^ (schedule[index - 15] >> 3);
            let s1 = schedule[index - 2].rotate_right(17)
                ^ schedule[index - 2].rotate_right(19)
                ^ (schedule[index - 2] >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(s1);
        }

        let mut working = state;
        for index in 0..64 {
            let s1 = working[4].rotate_right(6)
                ^ working[4].rotate_right(11)
                ^ working[4].rotate_right(25);
            let choice = (working[4] & working[5]) ^ (!working[4] & working[6]);
            let temp1 = working[7]
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(schedule[index]);
            let s0 = working[0].rotate_right(2)
                ^ working[0].rotate_right(13)
                ^ working[0].rotate_right(22);
            let majority =
                (working[0] & working[1]) ^ (working[0] & working[2]) ^ (working[1] & working[2]);
            let temp2 = s0.wrapping_add(majority);

            working[7] = working[6];
            working[6] = working[5];
            working[5] = working[4];
            working[4] = working[3].wrapping_add(temp1);
            working[3] = working[2];
            working[2] = working[1];
            working[1] = working[0];
            working[0] = temp1.wrapping_add(temp2);
        }

        for (state_word, working_word) in state.iter_mut().zip(working) {
            *state_word = state_word.wrapping_add(working_word);
        }
    }

    let mut digest = [0_u8; 32];
    for (chunk, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *chunk = word.to_be_bytes();
    }
    digest
}
