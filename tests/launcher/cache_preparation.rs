//! Cache-preparation mode, owned handoff values, and refreshed launcher behavior.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::thread;

use crate::common::{
    decode_base_environment, expected_moat_dev_shell_fingerprint, launcher_state_frame,
};
use crate::harness::{
    GENERATING_CACHE_PHRASE, MOAT_DEV_SHELL_FINGERPRINT, POLL_INTERVAL, WATCH_FILES, Workspace,
    assert_failure, assert_mode, assert_success,
};
use crate::support::polling::wait_until_default;

fn bind_startup_listener(project: &Path) -> UnixListener {
    let moat_dir = project.join(".nix-moat");
    fs::create_dir_all(&moat_dir)
        .unwrap_or_else(|error| panic!("failed to create moat directory {moat_dir:?}: {error}"));
    UnixListener::bind(moat_dir.join("startup.sock"))
        .unwrap_or_else(|error| panic!("failed to bind test startup socket: {error}"))
}

fn server_env_value(workspace: &Workspace, prefix: &str) -> String {
    let contents = fs::read_to_string(&workspace.server_env_log)
        .expect("server environment log should be readable");
    contents
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| {
            panic!("expected server environment log to contain {prefix:?}; actual: {contents:?}")
        })
        .to_owned()
}

fn create_package_with_tool(workspace: &Workspace, name: &str, tool: &str) -> PathBuf {
    let package = workspace.root().join("packages").join(name);
    let bin = package.join("bin");
    fs::create_dir_all(&bin).unwrap_or_else(|error| {
        panic!("package bin directory {bin:?} should be creatable: {error}")
    });
    let executable = bin.join(tool);
    fs::write(&executable, "#!/bin/sh\n")
        .unwrap_or_else(|error| panic!("executable {executable:?} should be writable: {error}"));
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("executable {executable:?} should be chmod-able: {error}"));
    package
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn packages_export(packages: &[&Path]) -> String {
    let paths: Vec<String> = packages
        .iter()
        .map(|package| {
            package
                .to_str()
                .expect("test package path should be UTF-8")
                .to_owned()
        })
        .collect();
    let json = serde_json::to_string(&paths).expect("package paths should serialize as JSON");
    format!(
        "export __NIX_MOAT_COMMAND_WRAPPER_PACKAGES={}",
        shell_quote(&json)
    )
}

#[test]
fn launcher_passes_loaded_fingerprint_and_base_environment_snapshot_to_server() {
    let active_json =
        format!(r#"{{"state":"active","fingerprint":"{MOAT_DEV_SHELL_FINGERPRINT}"}}"#);
    let cases: [(Option<&str>, &[&str], &str); 2] = [
        (Some(MOAT_DEV_SHELL_FINGERPRINT), WATCH_FILES, &active_json),
        (None, &[], r#"{"state":"empty"}"#),
    ];
    let raw_value = OsStr::from_bytes(&[b'v', 0xff, 0xfe, b'a', b'l', b'u', b'e']);

    for (fingerprint, watch_files, expected_loaded) in cases {
        let workspace = Workspace::new();
        let output = workspace
            .launcher_with_optional_fingerprint(fingerprint, watch_files)
            .env(OsStr::from_bytes(b"BASE_RAW_TEST"), raw_value)
            .run("moat-launcher should run");
        let context = format!(
            "input: launcher fingerprint {fingerprint:?}; expected: startup passes owned handoff values and base snapshot"
        );

        assert_success(&output, &context);
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "{context}; expected fake moat-server started"
        );
        assert_eq!(
            server_env_value(&workspace, "loaded-fingerprint="),
            expected_loaded,
            "{context}; loaded fingerprint must serialize the configured state"
        );
        let encoded = server_env_value(&workspace, "base-environment=");
        let entries = decode_base_environment(&encoded);
        let raw = entries
            .iter()
            .find(|(key, _)| key == b"BASE_RAW_TEST")
            .unwrap_or_else(|| {
                panic!(
                    "{context}; expected base snapshot entry BASE_RAW_TEST; actual entries: {entries:?}"
                )
            });
        assert_eq!(
            raw.1,
            raw_value.as_bytes(),
            "{context}; expected raw non-UTF-8 bytes preserved in base snapshot"
        );
        for absent in [
            b"FAKE_DEVSHELL_VARIABLE".as_slice(),
            b"__NIX_MOAT_SERVER_PATH".as_slice(),
            b"__NIX_MOAT_COMMAND_WRAPPER_PACKAGES".as_slice(),
            b"__NIX_MOAT_BASE_ENVIRONMENT".as_slice(),
            b"__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT".as_slice(),
        ] {
            assert!(
                !entries.iter().any(|(key, _)| key == absent),
                "{context}; base snapshot must not contain sourced or owned variable {:?}; actual entries: {entries:?}",
                String::from_utf8_lossy(absent)
            );
        }
    }
}

#[test]
fn cache_preparation_regenerates_missing_cache_without_starting_server() {
    let workspace = Workspace::new();
    let listener = bind_startup_listener(&workspace.project);
    let acceptor = thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("test startup listener should accept nonblocking");
        let mut stream = wait_until_default(
            POLL_INTERVAL,
            "input: cache preparation miss; expected moat-launcher connects to startup socket within 30s",
            || match listener.accept() {
                Ok((stream, _)) => Ok(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    Err("no connection before deadline".to_owned())
                }
                Err(error) => panic!("startup listener accept failed: {error}"),
            },
        );
        stream
            .set_nonblocking(false)
            .expect("accepted startup connection should switch to blocking");
        let mut frame = Vec::new();
        stream
            .read_to_end(&mut frame)
            .expect("test should read the launcher state frame");
        (listener, frame)
    });

    let output = workspace
        .launcher()
        .arg("--prepare-cache")
        .arg(&workspace.project)
        .run("moat-launcher should prepare cache");

    assert_success(
        &output,
        "input: cache preparation with missing cache; expected: generation succeeds without starting server",
    );
    assert!(
        output.stderr.is_empty(),
        "input: successful cache preparation; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        workspace.server_log(),
        "",
        "input: cache preparation; expected: moat-server not started; actual: {:?}",
        workspace.server_log()
    );
    assert_eq!(
        workspace.hook_log(),
        "",
        "input: cache preparation; expected: devshell shellHook not run; actual: {:?}",
        workspace.hook_log()
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "input: cache preparation miss; expected: one nix print-dev-env call; actual: {:?}",
        workspace.nix.calls()
    );
    assert!(
        workspace.project.join(".nix-moat/metadata").is_file(),
        "input: cache preparation miss; expected: published cache metadata"
    );
    let runtime_dir = workspace.project.join(".nix-moat/command-wrapper-binaries");
    assert!(
        !runtime_dir.exists(),
        "input: cache preparation; expected: runtime wrappers not published before refreshed server start; actual exists: {}",
        runtime_dir.exists()
    );

    let (listener, frame) = acceptor
        .join()
        .expect("cache preparation startup acceptor should complete");
    let expected_frame = launcher_state_frame(GENERATING_CACHE_PHRASE);
    assert_eq!(
        frame, expected_frame,
        "input: cache preparation miss; expected: generating state frame; actual: {frame:?}"
    );
    listener
        .set_nonblocking(true)
        .expect("test startup listener should switch to nonblocking");
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!(
            "input: cache preparation miss; expected: one state frame only; actual: extra connection"
        ),
        Err(error) => panic!("extra-frame check failed: {error}"),
    }
}

#[test]
fn cache_preparation_restores_matching_cache_without_sourcing_or_starting_server() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata_before = fs::read(&metadata_path).expect("metadata should be readable");
    let runtime_dir = workspace.project.join(".nix-moat/command-wrapper-binaries");
    fs::remove_dir_all(&runtime_dir).expect("primed runtime wrapper directory should be removable");
    workspace.clear_logs();
    let listener = bind_startup_listener(&workspace.project);

    let output = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .arg("--prepare-cache")
        .arg(&workspace.project)
        .run("moat-launcher should prepare cache");

    assert_success(
        &output,
        "input: cache preparation with matching cache; expected: restore succeeds",
    );
    assert!(
        output.stderr.is_empty(),
        "input: matching cache preparation; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "input: matching cache preparation; expected: no nix or nix-store calls; actual nix: {:?}, nix-store: {:?}",
        workspace.nix.calls(),
        workspace.nix_store.calls()
    );
    assert_eq!(
        workspace.server_log(),
        "",
        "input: matching cache preparation; expected: moat-server not started"
    );
    assert_eq!(
        workspace.hook_log(),
        "",
        "input: matching cache preparation; expected: devshell shellHook not run"
    );
    assert_eq!(
        fs::read(&metadata_path).expect("metadata should remain readable"),
        metadata_before,
        "input: matching cache preparation; expected: cache metadata unchanged"
    );
    assert!(
        !runtime_dir.exists(),
        "input: matching cache preparation; expected: runtime wrappers not published before refreshed server start"
    );
    listener
        .set_nonblocking(true)
        .expect("test startup listener should switch to nonblocking");
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!(
            "input: matching cache preparation; expected: no state message connection; actual: connection accepted"
        ),
        Err(error) => panic!("matching cache preparation listener check failed: {error}"),
    }
}

#[test]
fn cache_preparation_failure_preserves_existing_cache_and_starts_no_server() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let moat_dir = workspace.project.join(".nix-moat");
    let preserved: Vec<(&str, Vec<u8>)> = ["metadata", "env.sh", "closure-paths", "profile.export"]
        .into_iter()
        .map(|name| {
            (
                name,
                fs::read(moat_dir.join(name)).unwrap_or_else(|error| {
                    panic!("cache file {name} should be readable: {error}")
                }),
            )
        })
        .collect();
    let profile_target_before =
        fs::read_link(moat_dir.join("profile")).expect("profile GC root should be readable");
    workspace.clear_logs();

    let new_fingerprint = "new-fingerprint";
    let output = workspace
        .launcher_with_watch_files(new_fingerprint, WATCH_FILES)
        .env("FAKE_NIX_FAIL", "1")
        .arg("--prepare-cache")
        .arg(&workspace.project)
        .run("moat-launcher should fail cache preparation");

    assert_failure(
        &output,
        "input: cache preparation with failing nix; expected: preparation failure",
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with(
            "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 1\n"
        ),
        "input: failing cache preparation; expected: standard launcher diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        workspace.server_log(),
        "",
        "input: failed cache preparation; expected: moat-server not started"
    );
    assert_eq!(
        workspace.hook_log(),
        "",
        "input: failed cache preparation; expected: devshell shellHook not run"
    );
    for (name, expected) in preserved {
        assert_eq!(
            fs::read(moat_dir.join(name)).expect("cache file should remain readable"),
            expected,
            "input: failed cache preparation; expected: existing cache file {name} unchanged"
        );
    }
    assert_eq!(
        fs::read_link(moat_dir.join("profile")).expect("profile GC root should remain readable"),
        profile_target_before,
        "input: failed cache preparation; expected: existing profile GC root unchanged"
    );
}

#[test]
fn cache_preparation_requires_project_root_and_rejects_undocumented_aliases() {
    let workspace = Workspace::new();

    let missing_root = workspace
        .launcher()
        .arg("--prepare-cache")
        .run("moat-launcher should reject cache preparation without a project root");
    assert_failure(
        &missing_root,
        "input: --prepare-cache without project root; expected: usage failure",
    );
    assert_eq!(
        String::from_utf8_lossy(&missing_root.stderr),
        "moat-launcher: cannot prepare moat devshell cache: missing project root argument\n",
        "missing project root must produce the standard launcher diagnostic"
    );
    assert_eq!(
        workspace.server_log(),
        "",
        "missing project root must not start moat-server"
    );

    for alias in ["prepare-cache", "--cache-preparation"] {
        let workspace = Workspace::new();
        let output = workspace
            .launcher()
            .arg(alias)
            .arg(&workspace.project)
            .run("moat-launcher should ignore undocumented cache-preparation aliases");
        assert_success(
            &output,
            &format!("input: undocumented alias {alias:?}; expected: normal launcher run"),
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "undocumented alias {alias:?} must not enter cache-preparation mode and must start moat-server"
        );
    }
}

#[test]
fn failed_publication_during_cache_preparation_preserves_previous_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let moat_dir = workspace.project.join(".nix-moat");
    let preserved: Vec<(&str, Vec<u8>)> = ["metadata", "env.sh", "closure-paths", "profile.export"]
        .into_iter()
        .map(|name| {
            (
                name,
                fs::read(moat_dir.join(name)).unwrap_or_else(|error| {
                    panic!("cache file {name} should be readable: {error}")
                }),
            )
        })
        .collect();
    let profile_target_before =
        fs::read_link(moat_dir.join("profile")).expect("profile GC root should be readable");
    workspace.clear_logs();
    let new_flake = "{}\n# new publication failure\n";
    fs::write(workspace.project.join("flake.nix"), new_flake)
        .expect("refreshed flake.nix should be writable");
    let new_fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.nix", Some(new_flake))]);

    let prepared = workspace
        .launcher_with_watch_files(&new_fingerprint, WATCH_FILES)
        .env("FAKE_NIX_STORE_FAIL_ADD_ROOT", "1")
        .arg("--prepare-cache")
        .arg(&workspace.project)
        .run("moat-launcher should fail cache publication");

    assert_failure(
        &prepared,
        "input: cache preparation failing during GC-root publication; expected: preparation failure",
    );
    let stderr = String::from_utf8_lossy(&prepared.stderr);
    assert!(
        stderr.starts_with("moat-launcher: cannot register moat devshell GC root ")
            && stderr.contains("fake nix-store add-root failure"),
        "failure during publication must report the publication step; actual stderr: {stderr:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "",
        "failed cache preparation must not start moat-server"
    );
    for (name, expected) in preserved {
        assert_eq!(
            fs::read(moat_dir.join(name)).expect("cache file should remain readable"),
            expected,
            "failure during publication must preserve existing cache file {name}"
        );
    }
    assert_eq!(
        fs::read_link(moat_dir.join("profile")).expect("profile GC root should remain readable"),
        profile_target_before,
        "failure during publication must preserve the existing profile GC root"
    );

    workspace.clear_logs();
    let restored = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should restore the preserved cache");
    assert_success(
        &restored,
        "preserved previous cache must remain restorable after failed publication",
    );
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "preserved previous cache must restore without evaluation or store work; actual nix: {:?}, nix-store: {:?}",
        workspace.nix.calls(),
        workspace.nix_store.calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "launcher must start from the preserved previous cache"
    );
}

#[test]
fn refreshed_launcher_regenerates_missing_new_cache_and_publishes_wrappers() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.nix"), "{}\n# regenerated\n")
        .expect("refreshed flake.nix should be writable");
    let new_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.nix", Some("{}\n# regenerated\n"))]);
    let package = create_package_with_tool(&workspace, "regenerated", "regenerated-tool");
    let extra = packages_export(&[package.as_path()]);

    let output = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "moat",
            Some(&new_fingerprint),
            WATCH_FILES,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_ENV_EXTRA", &extra)
        .run("moat-launcher should regenerate the new cache");

    assert_success(
        &output,
        "input: refreshed launcher with missing new cache; expected: regeneration succeeds",
    );
    assert!(
        output.stderr.is_empty(),
        "input: refreshed launcher regeneration; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "input: refreshed launcher regeneration; expected: one nix print-dev-env call; actual: {:?}",
        workspace.nix.calls()
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("regenerated cache metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={new_fingerprint}")),
        "input: refreshed launcher regeneration; expected: metadata records new fingerprint; actual: {metadata:?}"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "input: refreshed launcher regeneration; expected: regenerated environment sourced once"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "input: refreshed launcher regeneration; expected: moat-server executed"
    );
    let wrapper = workspace
        .project
        .join(".nix-moat/command-wrapper-binaries/regenerated-tool");
    assert!(
        wrapper.is_file(),
        "input: refreshed launcher regeneration; expected: runtime wrapper published at {wrapper:?}"
    );
}

#[test]
fn refreshed_launcher_restores_new_cache_sources_environment_and_republishes_wrappers() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.nix"), "{}\n# refreshed\n")
        .expect("refreshed flake.nix should be writable");
    let new_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.nix", Some("{}\n# refreshed\n"))]);
    let package = create_package_with_tool(&workspace, "refreshed", "refreshed-tool");
    let extra = packages_export(&[package.as_path()]);

    let prepared = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "moat",
            Some(&new_fingerprint),
            WATCH_FILES,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_ENV_EXTRA", &extra)
        .arg("--prepare-cache")
        .arg(&workspace.project)
        .run("moat-launcher should prepare the new cache");
    assert_success(
        &prepared,
        "input: refreshed configuration cache preparation; expected: new cache generated",
    );
    workspace.clear_logs();

    let output = workspace
        .launcher_with_fingerprint_and_store_paths(&new_fingerprint, &profile_target, &closure_path)
        .run("moat-launcher should start from refreshed cache");

    assert_success(
        &output,
        "input: refreshed launcher with matching cache; expected: restore, source, publish, and exec succeed",
    );
    assert!(
        output.stderr.is_empty(),
        "input: refreshed launcher cache hit; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "input: refreshed launcher cache hit; expected: no evaluation or store calls; actual nix: {:?}, nix-store: {:?}",
        workspace.nix.calls(),
        workspace.nix_store.calls()
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "input: refreshed launcher; expected: new environment sourced once"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "input: refreshed launcher; expected: server executed"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "input: refreshed launcher; expected: server observes refreshed devshell environment"
    );
    let wrapper = workspace
        .project
        .join(".nix-moat/command-wrapper-binaries/refreshed-tool");
    assert_eq!(
        fs::read_to_string(&wrapper).unwrap_or_else(|error| panic!(
            "refreshed runtime wrapper {wrapper:?} should be readable: {error}"
        )),
        "#!/usr/bin/env bash\nexec moat refreshed-tool \"$@\"\n",
        "input: refreshed launcher; expected: wrapper published from refreshed package list"
    );
    assert_mode(
        &wrapper,
        0o755,
        "input: refreshed launcher; expected executable wrapper mode",
    );
}
