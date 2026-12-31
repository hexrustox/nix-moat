//! Black-box checks for consuming the release manifest to build prebuilt packages.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

const RELEASE_MANIFEST_PATH: &str = "release/manifest.json";
const ARCHIVE_FILE_NAME: &str = "nix-moat-0.1.0-x86_64-linux.tar.gz";
const DUMMY_SRI_HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const BETA_URL: &str = "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0-beta.1/nix-moat-0.1.0-x86_64-linux.tar.gz";
const STABLE_URL: &str = "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0/nix-moat-0.1.0-x86_64-linux.tar.gz";

fn repository_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn run_command(mut command: Command, context: &str) -> Output {
    command.output().unwrap_or_else(|error| {
        panic!("{context}; expected command to spawn; actual error: {error}")
    })
}

fn assert_command_succeeded(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected successful status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_nix_eval(expression: &str, json_output: bool) -> Output {
    let mut command = Command::new("nix");
    command
        .current_dir(repository_root())
        .args(["eval", "--impure"]);
    command.arg(if json_output { "--json" } else { "--raw" });
    command.args(["--expr", expression]);
    run_command(command, "evaluate nix expression")
}

fn evaluate_raw(expression: &str, context: &str) -> String {
    let output = run_nix_eval(expression, false);
    assert_command_succeeded(&output, context);
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn evaluate_json(expression: &str, context: &str) -> Value {
    let output = run_nix_eval(expression, true);
    assert_command_succeeded(&output, context);
    let text = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!("{context}; expected valid JSON; actual stdout: {text:?}; error: {error}")
    })
}

fn assert_eval_fails(expression: &str, expected: &[&str], forbidden: &[&str], context: &str) {
    let output = run_nix_eval(expression, false);
    assert!(
        !output.status.success(),
        "{context}; expected failing status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for fragment in expected {
        assert!(
            stderr.contains(fragment),
            "{context}; expected stderr containing {fragment:?}; actual stderr: {stderr:?}"
        );
    }
    for fragment in forbidden {
        assert!(
            !stderr.contains(fragment),
            "{context}; expected stderr not containing {fragment:?}; actual stderr: {stderr:?}"
        );
    }
    for line in stderr.lines() {
        let trimmed = line.trim_end();
        if let Some(start) = trimmed.find("nix-moat:") {
            assert!(
                !trimmed[start..].ends_with('.'),
                "{context}; expected nix-moat message without a trailing period; actual line: {trimmed:?}"
            );
        }
    }
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "nix-moat-prebuilt-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap_or_else(|error| {
            panic!("input: temp directory {path:?}; expected created; actual error: {error}")
        });
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn copy_tree(source: &Path, destination: &Path) {
    let metadata = fs::symlink_metadata(source).unwrap_or_else(|error| {
        panic!("input: source path {source:?}; expected metadata; actual error: {error}")
    });
    if metadata.is_dir() {
        fs::create_dir_all(destination).unwrap_or_else(|error| {
            panic!("input: destination directory {destination:?}; expected created; actual error: {error}")
        });
        for entry in fs::read_dir(source).unwrap_or_else(|error| {
            panic!("input: source directory {source:?}; expected readable; actual error: {error}")
        }) {
            let entry = entry.unwrap_or_else(|error| {
                panic!("input: source directory {source:?}; expected readable entry; actual error: {error}")
            });
            copy_tree(&entry.path(), &destination.join(entry.file_name()));
        }
    } else {
        fs::copy(source, destination).unwrap_or_else(|error| {
            panic!("input: source file {source:?}; expected copied to {destination:?}; actual error: {error}")
        });
    }
}

struct FixtureSource {
    root: TempDir,
}

impl FixtureSource {
    fn new(label: &str) -> Self {
        let root = TempDir::new(label);
        for entry in ["Cargo.toml", "Cargo.lock", "flake.nix", "src", "lib"] {
            copy_tree(&repository_root().join(entry), &root.path().join(entry));
        }
        fs::create_dir_all(root.path().join("release")).unwrap_or_else(|error| {
            panic!("input: fixture release directory; expected created; actual error: {error}")
        });
        Self { root }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn write_manifest(&self, manifest: &Value) {
        let text = serde_json::to_string_pretty(manifest).unwrap_or_else(|error| {
            panic!("input: fixture manifest; expected JSON serialization; actual error: {error}")
        });
        fs::write(self.path().join(RELEASE_MANIFEST_PATH), text).unwrap_or_else(|error| {
            panic!("input: fixture manifest; expected written; actual error: {error}")
        });
    }

    fn remove_manifest(&self) {
        let path = self.path().join(RELEASE_MANIFEST_PATH);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                panic!("input: fixture manifest {path:?}; expected removed; actual error: {error}")
            }
        }
    }

    fn source_expression(&self) -> String {
        format!(
            "(/. + {})",
            serde_json::to_string(&self.path().to_string_lossy()).unwrap_or_else(|error| {
                panic!("input: fixture source path; expected JSON string; actual error: {error}")
            })
        )
    }

    fn source_fingerprint(&self) -> String {
        let source = self.source_expression();
        let expression =
            format!("let lib = import ./lib {{ src = {source}; }}; in lib.sourceFingerprint");
        evaluate_raw(
            &expression,
            "fixture source fingerprint should be evaluable",
        )
    }

    fn manifest(version: &str, url: &str, sha256: &str, fingerprint: &str) -> Value {
        json!({
            "schemaVersion": 1,
            "version": version,
            "target": "x86_64-linux",
            "url": url,
            "sha256": sha256,
            "sourceFingerprint": fingerprint,
            "runtime": {
                "minimumVersions": {
                    "glibc": "2.42",
                    "libgcc": "15.3.0"
                },
                "requiredSonames": [
                    "libc.so.6",
                    "libgcc_s.so.1"
                ]
            }
        })
    }
}

const PKGS_BINDING: &str = r#"
  dev = builtins.getFlake (toString ./dev);
  pkgs = import dev.inputs.nixpkgs { system = "x86_64-linux"; };
"#;

fn build_release_archive(context: &str) -> PathBuf {
    let mut command = Command::new("nix");
    command.current_dir(repository_root()).args([
        "build",
        "--no-link",
        "--no-write-lock-file",
        "--print-out-paths",
        "./release#archive",
    ]);
    let output = run_command(command, context);
    assert_command_succeeded(&output, context);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let path = stdout.trim();
    assert!(
        !path.is_empty(),
        "{context}; expected one output path; actual stdout: {stdout:?}"
    );
    let path = PathBuf::from(path);
    assert!(
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(ARCHIVE_FILE_NAME)),
        "{context}; expected release archive output ending with {ARCHIVE_FILE_NAME:?}; actual path: {path:?}"
    );
    path
}

fn build_nix_expression(expression: &str, context: &str) -> PathBuf {
    let mut command = Command::new("nix");
    command.current_dir(repository_root()).args([
        "build",
        "--impure",
        "--no-link",
        "--no-write-lock-file",
        "--print-out-paths",
        "--expr",
        expression,
    ]);
    let output = run_command(command, context);
    assert_command_succeeded(&output, context);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let path = stdout.trim();
    assert!(
        !path.is_empty(),
        "{context}; expected one output path; actual stdout: {stdout:?}"
    );
    PathBuf::from(path)
}

fn sha256_sri(path: &Path) -> String {
    let mut command = Command::new("nix");
    command.args([
        "hash",
        "file",
        "--type",
        "sha256",
        "--sri",
        &path.to_string_lossy(),
    ]);
    let output = run_command(command, "compute archive SRI hash");
    assert_command_succeeded(&output, "compute archive SRI hash");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn add_fixed_archive_to_store(path: &Path) -> String {
    let staging = TempDir::new("add-fixed");
    let staged_archive = staging.path().join(ARCHIVE_FILE_NAME);
    fs::copy(path, &staged_archive).unwrap_or_else(|error| {
        panic!(
            "input: archive {path:?}; expected copied to {staged_archive:?}; actual error: {error}"
        )
    });
    let mut command = Command::new("nix-store");
    command.args(["--add-fixed", "sha256", &staged_archive.to_string_lossy()]);
    let output = run_command(command, "add fixed-output archive to the Nix store");
    assert_command_succeeded(&output, "add fixed-output archive to the Nix store");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn write_archive_manifest(fixture: &FixtureSource, archive_path: &Path, url: &str) -> String {
    let fingerprint = fixture.source_fingerprint();
    let sri = sha256_sri(archive_path);
    fixture.write_manifest(&FixtureSource::manifest("0.1.0", url, &sri, &fingerprint));
    fingerprint
}

fn prebuilt_package_expression(fixture: &FixtureSource, package: &str) -> String {
    let source = fixture.source_expression();
    format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
  packages = lib.mkPackages pkgs {{ }};
in packages.{package}
"
    )
}

fn nix_store_requisites(path: &Path) -> Vec<String> {
    let mut command = Command::new("nix-store");
    command.args(["--query", "--requisites", &path.to_string_lossy()]);
    let output = run_command(command, "query Nix store requisites");
    assert_command_succeeded(&output, "query Nix store requisites");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

fn readelf(binary: &Path, flag: &str) -> String {
    let mut command = Command::new("readelf");
    command.args(["-W", flag, &binary.to_string_lossy()]);
    let output = run_command(command, "inspect ELF binary");
    assert_command_succeeded(&output, "inspect ELF binary");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn contains_bytes(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn runtime_paths() -> Value {
    evaluate_json(
        r#"
let
  dev = builtins.getFlake (toString ./dev);
  devPkgs = import dev.inputs.nixpkgs { system = "x86_64-linux"; };
  release = builtins.getFlake (toString ./release);
  releasePkgs = release.inputs.nixpkgs.legacyPackages.x86_64-linux;
in {
  glibc = "${devPkgs.glibc}";
  libgcc = "${devPkgs.libgcc}";
  interpreter = "${devPkgs.glibc}/lib/ld-linux-x86-64.so.2";
  rpath = devPkgs.lib.makeLibraryPath [ devPkgs.glibc devPkgs.libgcc ];
  releaseGlibc = "${releasePkgs.glibc}";
  releaseLibgcc = "${releasePkgs.libgcc}";
}
"#,
        "consumer and release runtime paths should be evaluable",
    )
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "package metadata, consistency, and prebuilt laziness assertions stay together in one default-selection check"
)]
fn valid_manifest_selects_prebuilt_packages_by_default_with_preserved_metadata() {
    let fixture = FixtureSource::new("valid-default");
    let fingerprint = fixture.source_fingerprint();
    fixture.write_manifest(&FixtureSource::manifest(
        "0.1.0",
        BETA_URL,
        DUMMY_SRI_HASH,
        &fingerprint,
    ));
    let source = fixture.source_expression();

    let expression = format!(
        r#"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
  packages = lib.mkPackages pkgs {{ }};
  moat = lib.mkMoat {{
    inherit pkgs;
    localCompile = false;
    rustOverlay = throw "prebuilt overlay must not be evaluated";
  }};
  binaryNames = [
    "moat"
    "moat-ctl"
    "moat-launcher"
    "moat-server"
  ];
in {{
  packageNames = builtins.attrNames packages;
  names = builtins.listToAttrs (map (name: {{
    inherit name;
    value = packages.${{name}}.name;
  }}) binaryNames);
  mainPrograms = builtins.listToAttrs (map (name: {{
    inherit name;
    value = packages.${{name}}.meta.mainProgram;
  }}) binaryNames);
  descriptions = builtins.listToAttrs (map (name: {{
    inherit name;
    value = packages.${{name}}.meta.description;
  }}) binaryNames);
  getBinMatches = builtins.all (
    name:
      builtins.unsafeDiscardStringContext "${{pkgs.lib.getBin packages.${{name}}}}"
      == builtins.unsafeDiscardStringContext "${{packages.${{name}}}}"
  ) binaryNames;
  imageName = packages.image.name;
  imageDescription = packages.image.meta.description;
  mkMoatImageDrv = builtins.unsafeDiscardStringContext moat.image.drvPath;
  mkPackagesImageDrv = builtins.unsafeDiscardStringContext packages.image.drvPath;
  hostPackageDrvs = map (
    package: builtins.unsafeDiscardStringContext package.drvPath
  ) moat.hostDevShell.packages;
  builtInPackageDrvs = [
    (builtins.unsafeDiscardStringContext packages.moat.drvPath)
    (builtins.unsafeDiscardStringContext packages.moat-ctl.drvPath)
  ];
}}
"#
    );
    let value = evaluate_json(&expression, "default prebuilt evaluation should succeed");

    assert_eq!(
        value["packageNames"],
        json!(["image", "moat", "moat-ctl", "moat-launcher", "moat-server"]),
        "input: default prebuilt mkPackages; expected existing package names; actual: {value:?}"
    );
    assert_eq!(
        value["names"],
        json!({
            "moat": "moat-0.1.0",
            "moat-ctl": "moat-ctl-0.1.0",
            "moat-launcher": "moat-launcher-0.1.0",
            "moat-server": "moat-server-0.1.0",
        }),
        "input: default prebuilt mkPackages; expected binary package names; actual: {value:?}"
    );
    assert_eq!(
        value["mainPrograms"],
        json!({
            "moat": "moat",
            "moat-ctl": "moat-ctl",
            "moat-launcher": "moat-launcher",
            "moat-server": "moat-server",
        }),
        "input: default prebuilt mkPackages; expected mainProgram metadata; actual: {value:?}"
    );
    assert_eq!(
        value["descriptions"],
        json!({
            "moat": "Client forwarding commands to a project's moat server",
            "moat-ctl": "Host-side lifecycle manager for a project's moat container",
            "moat-launcher": "Launcher that generates the moat devshell cache and starts moat-server",
            "moat-server": "Server running commands forwarded by the moat client",
        }),
        "input: default prebuilt mkPackages; expected descriptions; actual: {value:?}"
    );
    assert_eq!(
        value["getBinMatches"],
        Value::Bool(true),
        "input: default prebuilt packages; expected lib.getBin to preserve package paths; actual: {value:?}"
    );
    assert_eq!(
        value["imageName"], "docker-image-nix-moat.tar.gz",
        "input: default prebuilt mkPackages; expected image derivation name; actual: {value:?}"
    );
    assert_eq!(
        value["imageDescription"],
        "Pinned Nix OCI image with the moat launcher, moat server, and minimal bootstrap tools for moat containers",
        "input: default prebuilt mkPackages; expected image description; actual: {value:?}"
    );
    assert_eq!(
        value["mkMoatImageDrv"], value["mkPackagesImageDrv"],
        "input: mkMoat and mkPackages with the same prebuilt manifest; expected identical image derivations; actual: {value:?}"
    );
    assert_eq!(
        value["hostPackageDrvs"], value["builtInPackageDrvs"],
        "input: mkMoat prebuilt; expected host devshell packages to use the same prebuilt packages as mkPackages; actual: {value:?}"
    );
}

#[test]
fn missing_manifest_rejects_prebuilt_and_points_to_local_compilation() {
    let fixture = FixtureSource::new("missing");
    let source = fixture.source_expression();
    let expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{ }}).moat.drvPath
"
    );
    assert_eval_fails(
        &expression,
        &["release manifest", "localCompile = true", "rustOverlay"],
        &["function called without required argument 'rustOverlay'"],
        "default prebuilt selection with a missing manifest should reject with local compilation guidance",
    );
}

#[test]
fn fixture_source_fingerprint_is_available() {
    let fixture = FixtureSource::new("fingerprint");
    let fingerprint = fixture.source_fingerprint();
    assert_eq!(
        fingerprint.len(),
        64,
        "input: fixture source; expected 64-character SHA-256 hex fingerprint; actual: {fingerprint:?}"
    );
    assert!(
        fingerprint
            .chars()
            .all(|character| character.is_ascii_hexdigit()),
        "input: fixture source; expected lowercase hex fingerprint; actual: {fingerprint:?}"
    );
}

#[test]
fn source_fingerprint_is_stable_between_checkout_and_store_paths() {
    let fixture = FixtureSource::new("fingerprint-store");
    let checkout_fingerprint = fixture.source_fingerprint();
    let source_path =
        serde_json::to_string(&fixture.path().to_string_lossy()).unwrap_or_else(|error| {
            panic!("input: fixture source path; expected JSON string; actual error: {error}")
        });
    let expression = format!(
        r#"
let
  src = builtins.path {{ path = {source_path}; name = "nix-moat-fixture"; }};
  lib = import ./lib {{ inherit src; }};
in lib.sourceFingerprint
"#
    );
    let store_fingerprint = evaluate_raw(
        &expression,
        "fingerprint of a store-path copy of the fixture source should be evaluable",
    );
    assert_eq!(
        checkout_fingerprint, store_fingerprint,
        "input: same source as a checkout path and a store path; expected identical source fingerprints; actual checkout: {checkout_fingerprint:?}, store: {store_fingerprint:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "included and excluded fingerprint mutation cases plus prebuilt acceptance checks stay together in one scope test"
)]
fn source_fingerprint_tracks_runtime_inputs_and_ignores_non_runtime_material() {
    let fixture = FixtureSource::new("fingerprint-scope");
    let baseline = fixture.source_fingerprint();

    let mutate_existing = |relative: &str, expected_changed: bool| {
        let path = fixture.path().join(relative);
        let original = fs::read(&path).unwrap_or_else(|error| {
            panic!("input: fixture file {relative:?}; expected readable; actual error: {error}")
        });
        let mut mutated = original.clone();
        mutated.extend_from_slice(b"\n# fingerprint mutation\n");
        fs::write(&path, &mutated).unwrap_or_else(|error| {
            panic!("input: fixture file {relative:?}; expected writable; actual error: {error}")
        });
        let fingerprint = fixture.source_fingerprint();
        fs::write(&path, &original).unwrap_or_else(|error| {
            panic!("input: fixture file {relative:?}; expected restored; actual error: {error}")
        });
        assert_eq!(
            fingerprint != baseline,
            expected_changed,
            "input: mutation of {relative:?}; expected fingerprint change = {expected_changed}; actual baseline: {baseline:?}, mutated: {fingerprint:?}"
        );
    };

    for relative in [
        "Cargo.toml",
        "Cargo.lock",
        "src/lib.rs",
        "lib/default.nix",
        "flake.nix",
    ] {
        mutate_existing(relative, true);
    }

    let create_file = |relative: &str, contents: &str, expected_changed: bool| {
        let path = fixture.path().join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap_or_else(|error| {
                panic!(
                    "input: fixture directory {parent:?}; expected created; actual error: {error}"
                )
            });
        }
        fs::write(&path, contents).unwrap_or_else(|error| {
            panic!("input: fixture file {relative:?}; expected written; actual error: {error}")
        });
        let fingerprint = fixture.source_fingerprint();
        let _ = fs::remove_file(&path);
        assert_eq!(
            fingerprint != baseline,
            expected_changed,
            "input: added file {relative:?}; expected fingerprint change = {expected_changed}; actual baseline: {baseline:?}, mutated: {fingerprint:?}"
        );
    };

    for (relative, contents) in [
        ("docs/guide.md", "documentation\n"),
        ("tests/extra.rs", "// test material\n"),
        ("smoke-test/extra.sh", "#!/bin/sh\n"),
        (".github/workflows/ci.yml", "name: ci\n"),
        ("dev/flake.nix", "{ outputs = _: { }; }\n"),
    ] {
        create_file(relative, contents, false);
    }

    fixture.write_manifest(&FixtureSource::manifest(
        "0.1.0",
        BETA_URL,
        DUMMY_SRI_HASH,
        &baseline,
    ));
    assert_eq!(
        fixture.source_fingerprint(),
        baseline,
        "input: writing the release manifest; expected the fingerprint to exclude it"
    );
    fixture.write_manifest(&FixtureSource::manifest(
        "0.1.0",
        STABLE_URL,
        DUMMY_SRI_HASH,
        &baseline,
    ));
    assert_eq!(
        fixture.source_fingerprint(),
        baseline,
        "input: changing only the manifest URL; expected the fingerprint to stay unchanged"
    );

    let source = fixture.source_expression();
    let prebuilt_expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{ }}).moat.drvPath
"
    );
    let rust_source = fixture.path().join("src/lib.rs");
    let original_rust_source = fs::read(&rust_source).unwrap_or_else(|error| {
        panic!("input: fixture src/lib.rs; expected readable; actual error: {error}")
    });
    let mut mutated_rust_source = original_rust_source.clone();
    mutated_rust_source.extend_from_slice(b"\n// runtime change\n");
    fs::write(&rust_source, &mutated_rust_source).unwrap_or_else(|error| {
        panic!("input: fixture src/lib.rs; expected writable; actual error: {error}")
    });
    assert_eval_fails(
        &prebuilt_expression,
        &["fingerprint", "localCompile = true", "rustOverlay"],
        &[],
        "prebuilt selection after a runtime source change should reject the stale manifest fingerprint",
    );
    fs::write(&rust_source, &original_rust_source).unwrap_or_else(|error| {
        panic!("input: fixture src/lib.rs; expected restored; actual error: {error}")
    });

    let docs_path = fixture.path().join("docs/extra.md");
    fs::create_dir_all(fixture.path().join("docs")).unwrap_or_else(|error| {
        panic!("input: fixture docs directory; expected created; actual error: {error}")
    });
    fs::write(&docs_path, "extra documentation\n").unwrap_or_else(|error| {
        panic!("input: fixture docs file; expected written; actual error: {error}")
    });
    let prebuilt_after_docs = run_nix_eval(&prebuilt_expression, false);
    assert_command_succeeded(
        &prebuilt_after_docs,
        "prebuilt selection after a documentation-only change should still be accepted",
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "all manifest rejection cases and their shared local-compilation guidance assertions stay together"
)]
fn manifest_mismatches_reject_prebuilt_selection_with_local_compilation_guidance() {
    let fixture = FixtureSource::new("mismatches");
    let fingerprint = fixture.source_fingerprint();
    let source = fixture.source_expression();
    let prebuilt_expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{ }}).moat.drvPath
"
    );

    fixture.remove_manifest();
    assert_eval_fails(
        &prebuilt_expression,
        &["release manifest", "localCompile = true", "rustOverlay"],
        &[],
        "missing manifest should reject prebuilt selection",
    );

    let base_manifest = FixtureSource::manifest("0.1.0", BETA_URL, DUMMY_SRI_HASH, &fingerprint);

    let mut version_mismatch = base_manifest.clone();
    version_mismatch["version"] = json!("9.9.9");
    fixture.write_manifest(&version_mismatch);
    assert_eval_fails(
        &prebuilt_expression,
        &[
            "version",
            "9.9.9",
            "0.1.0",
            "localCompile = true",
            "rustOverlay",
        ],
        &[],
        "manifest version mismatch should reject prebuilt selection",
    );

    let mut fingerprint_mismatch = base_manifest.clone();
    fingerprint_mismatch["sourceFingerprint"] = json!("0".repeat(64));
    fixture.write_manifest(&fingerprint_mismatch);
    assert_eval_fails(
        &prebuilt_expression,
        &["fingerprint", "localCompile = true", "rustOverlay"],
        &[],
        "manifest fingerprint mismatch should reject prebuilt selection",
    );

    let mut target_mismatch = base_manifest.clone();
    target_mismatch["target"] = json!("aarch64-linux");
    fixture.write_manifest(&target_mismatch);
    assert_eval_fails(
        &prebuilt_expression,
        &[
            "platform",
            "aarch64-linux",
            "localCompile = true",
            "rustOverlay",
        ],
        &[],
        "manifest platform mismatch should reject prebuilt selection",
    );

    fixture.write_manifest(&base_manifest);
    let unsupported_platform_expression = format!(
        r#"
let
  dev = builtins.getFlake (toString ./dev);
  pkgs = import dev.inputs.nixpkgs {{ system = "aarch64-linux"; }};
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{ }}).moat.drvPath
"#
    );
    assert_eval_fails(
        &unsupported_platform_expression,
        &[
            "platform",
            "aarch64-linux",
            "x86_64-linux",
            "localCompile = true",
            "rustOverlay",
        ],
        &[],
        "unsupported consumer platform should reject prebuilt selection",
    );

    let mut url_mismatch = base_manifest.clone();
    url_mismatch["url"] = json!("https://example.invalid/wrong-archive.tar.gz");
    fixture.write_manifest(&url_mismatch);
    assert_eval_fails(
        &prebuilt_expression,
        &[
            "manifest",
            "url",
            ARCHIVE_FILE_NAME,
            "localCompile = true",
            "rustOverlay",
        ],
        &[],
        "manifest URL with the wrong archive filename should reject prebuilt selection",
    );

    let mut url_wrong_channel = base_manifest.clone();
    url_wrong_channel["url"] = json!(
        "https://github.com/hexrustox/nix-moat/releases/download/v0.2.0/nix-moat-0.1.0-x86_64-linux.tar.gz"
    );
    fixture.write_manifest(&url_wrong_channel);
    assert_eval_fails(
        &prebuilt_expression,
        &[
            "manifest",
            "url",
            "channel",
            "v0.2.0",
            "v0.1.0-beta.1",
            "localCompile = true",
            "rustOverlay",
        ],
        &[],
        "manifest URL whose tag does not match the manifest channel and version should reject prebuilt selection",
    );

    let mut hash_mismatch = base_manifest.clone();
    hash_mismatch["sha256"] = json!("not-an-sri-hash");
    fixture.write_manifest(&hash_mismatch);
    assert_eval_fails(
        &prebuilt_expression,
        &[
            "manifest",
            "sha256",
            "SRI",
            "localCompile = true",
            "rustOverlay",
        ],
        &[],
        "manifest archive hash that is not SRI should reject prebuilt selection",
    );

    let mut missing_runtime = base_manifest;
    assert!(
        missing_runtime.is_object(),
        "input: manifest; expected object; actual: {missing_runtime:?}"
    );
    if let Some(object) = missing_runtime.as_object_mut() {
        object.remove("runtime");
    }
    fixture.write_manifest(&missing_runtime);
    assert_eval_fails(
        &prebuilt_expression,
        &["manifest", "runtime", "localCompile = true", "rustOverlay"],
        &[],
        "manifest missing runtime requirements should reject prebuilt selection",
    );
}

#[test]
fn prebuilt_checks_are_lazy_for_local_compilation_and_unrelated_outputs() {
    let fixture = FixtureSource::new("lazy");
    let fingerprint = fixture.source_fingerprint();
    let mut invalid_manifest =
        FixtureSource::manifest("9.9.9", BETA_URL, DUMMY_SRI_HASH, &fingerprint);
    invalid_manifest["sourceFingerprint"] = json!("0".repeat(64));
    fixture.write_manifest(&invalid_manifest);
    let source = fixture.source_expression();

    let moat_devshell_expression = format!(
        r#"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
  moat = lib.mkMoat {{
    inherit pkgs;
    localCompile = false;
    rustOverlay = throw "prebuilt overlay must not be evaluated";
  }};
in moat.moatDevShell.shellHook
"#
    );
    let shell_hook = evaluate_raw(
        &moat_devshell_expression,
        "unrelated mkMoat output should not evaluate manifest checks or the prebuilt overlay",
    );
    assert!(
        shell_hook.contains("__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        "input: mkMoat unrelated moat devshell output with invalid manifest; expected shell hook; actual: {shell_hook:?}"
    );

    let local_expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{
  localCompile = true;
  rustOverlay = dev.inputs.rust-overlay.overlays.default;
}}).moat.name
"
    );
    let local_name = evaluate_raw(
        &local_expression,
        "local compilation should not evaluate manifest checks",
    );
    assert_eq!(
        local_name, "moat-0.1.0",
        "input: local compilation with an invalid manifest; expected compiled package name; actual: {local_name:?}"
    );
}

#[test]
fn url_only_manifest_change_preserves_fingerprint_hash_and_selected_archive_bytes() {
    let archive = build_release_archive("build release archive for URL-only change check");
    let fixed_archive = add_fixed_archive_to_store(&archive);
    let fixture = FixtureSource::new("url-only");
    let fingerprint = write_archive_manifest(&fixture, &archive, BETA_URL);
    let beta_sri = sha256_sri(&archive);

    let beta_expression = prebuilt_package_expression(&fixture, "moat");
    let beta_output = build_nix_expression(&beta_expression, "build prebuilt moat with beta URL");
    let beta_bytes = fs::read(beta_output.join("bin/moat")).unwrap_or_else(|error| {
        panic!("input: prebuilt moat binary; expected readable; actual error: {error}")
    });
    let beta_archive = evaluate_raw(
        &format!(
            r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {}; }};
in (lib.mkPackages pkgs {{ }}).moat.src
",
            fixture.source_expression()
        ),
        "prebuilt moat should expose its fixed-output archive input",
    );

    let stable_fingerprint = write_archive_manifest(&fixture, &archive, STABLE_URL);
    assert_eq!(
        stable_fingerprint, fingerprint,
        "input: beta-to-stable URL-only manifest change; expected unchanged source fingerprint; actual beta: {fingerprint:?}, stable: {stable_fingerprint:?}"
    );

    let stable_expression = prebuilt_package_expression(&fixture, "moat");
    let stable_output =
        build_nix_expression(&stable_expression, "build prebuilt moat with stable URL");
    let stable_bytes = fs::read(stable_output.join("bin/moat")).unwrap_or_else(|error| {
        panic!("input: prebuilt moat binary; expected readable; actual error: {error}")
    });
    let stable_archive = evaluate_raw(
        &format!(
            r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {}; }};
in (lib.mkPackages pkgs {{ }}).moat.src
",
            fixture.source_expression()
        ),
        "prebuilt moat should expose its fixed-output archive input",
    );

    assert_eq!(
        beta_archive, fixed_archive,
        "input: beta manifest; expected fetchurl to select the fixed-output archive path; actual: {beta_archive:?}"
    );
    assert_eq!(
        stable_archive, beta_archive,
        "input: URL-only change; expected the same fixed-output archive path; actual beta: {beta_archive:?}, stable: {stable_archive:?}"
    );
    assert_eq!(
        sha256_sri(&archive),
        beta_sri,
        "input: URL-only change; expected the manifest archive hash to stay unchanged"
    );
    assert_eq!(
        beta_bytes, stable_bytes,
        "input: URL-only change; expected identical selected archive bytes in the built binary"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "runtime rewrite, metadata, execution, and image closure assertions stay together in one prebuilt packaging check"
)]
fn prebuilt_packages_rewrite_runtime_run_under_consumer_libraries_and_enter_image_closure() {
    let archive = build_release_archive("build release archive for prebuilt packaging check");
    add_fixed_archive_to_store(&archive);
    let fixture = FixtureSource::new("packaging");
    write_archive_manifest(&fixture, &archive, BETA_URL);
    let paths = runtime_paths();
    let glibc = paths["glibc"]
        .as_str()
        .unwrap_or_else(|| panic!("expected glibc path; actual: {paths:?}"));
    let libgcc = paths["libgcc"]
        .as_str()
        .unwrap_or_else(|| panic!("expected libgcc path; actual: {paths:?}"));
    let interpreter = paths["interpreter"]
        .as_str()
        .unwrap_or_else(|| panic!("expected interpreter path; actual: {paths:?}"));
    let rpath = paths["rpath"]
        .as_str()
        .unwrap_or_else(|| panic!("expected rpath; actual: {paths:?}"));
    let release_glibc = paths["releaseGlibc"]
        .as_str()
        .unwrap_or_else(|| panic!("expected release glibc path; actual: {paths:?}"));
    let release_libgcc = paths["releaseLibgcc"]
        .as_str()
        .unwrap_or_else(|| panic!("expected release libgcc path; actual: {paths:?}"));

    let mut package_outputs = Vec::new();
    for name in ["moat", "moat-ctl", "moat-launcher", "moat-server"] {
        let expression = prebuilt_package_expression(&fixture, name);
        let context = format!("build prebuilt package {name}");
        let output = build_nix_expression(&expression, &context);
        let binary = output.join("bin").join(name);
        let metadata = fs::metadata(&binary).unwrap_or_else(|error| {
            panic!("input: prebuilt binary {binary:?}; expected readable; actual error: {error}")
        });
        assert!(
            metadata.permissions().mode() & 0o111 != 0,
            "input: prebuilt binary {binary:?}; expected executable permissions; actual mode: {:o}",
            metadata.permissions().mode()
        );

        let program_headers = readelf(&binary, "-l");
        assert!(
            program_headers.contains(&format!("Requesting program interpreter: {interpreter}")),
            "input: prebuilt binary {name:?}; expected consumer glibc interpreter {interpreter:?}; actual program headers: {program_headers:?}"
        );
        let dynamic = readelf(&binary, "-d");
        assert!(
            dynamic.contains("RUNPATH") && dynamic.contains(rpath),
            "input: prebuilt binary {name:?}; expected RUNPATH {rpath:?}; actual dynamic section: {dynamic:?}"
        );
        let bytes = fs::read(&binary).unwrap_or_else(|error| {
            panic!("input: prebuilt binary {binary:?}; expected readable; actual error: {error}")
        });
        assert!(
            contains_bytes(&bytes, glibc) && contains_bytes(&bytes, libgcc),
            "input: prebuilt binary {name:?}; expected embedded consumer glibc and libgcc paths; actual glibc present: {}, libgcc present: {}",
            contains_bytes(&bytes, glibc),
            contains_bytes(&bytes, libgcc)
        );
        assert!(
            !contains_bytes(&bytes, release_glibc) && !contains_bytes(&bytes, release_libgcc),
            "input: prebuilt binary {name:?}; expected no release runtime paths; actual release glibc present: {}, release libgcc present: {}",
            contains_bytes(&bytes, release_glibc),
            contains_bytes(&bytes, release_libgcc)
        );
        package_outputs.push(output);
    }

    for name in ["moat", "moat-ctl"] {
        let binary = package_outputs
            .iter()
            .find(|output| output.join("bin").join(name).exists())
            .unwrap_or_else(|| panic!("expected built prebuilt package for {name}"))
            .join("bin")
            .join(name);
        let output = run_command(
            {
                let mut command = Command::new(&binary);
                command.arg("--version");
                command
            },
            "run prebuilt binary version command",
        );
        assert_command_succeeded(&output, "run prebuilt binary version command");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&format!("{name} 0.1.0")),
            "input: prebuilt binary {name:?}; expected version output; actual stdout: {stdout:?}"
        );
    }

    let moat_output = package_outputs
        .iter()
        .find(|output| output.join("bin/moat").exists())
        .unwrap_or_else(|| panic!("expected built prebuilt moat package"));
    let moat_requisites = nix_store_requisites(moat_output);
    for required in [glibc, libgcc] {
        assert!(
            moat_requisites.iter().any(|path| path == required),
            "input: prebuilt moat package closure; expected consumer runtime path {required:?}; actual requisites: {moat_requisites:?}"
        );
    }
    for forbidden in [release_glibc, release_libgcc] {
        assert!(
            !moat_requisites
                .iter()
                .any(|path| path.starts_with(forbidden)),
            "input: prebuilt moat package closure; expected no release runtime path {forbidden:?}; actual requisites: {moat_requisites:?}"
        );
    }

    let image_expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {}; }};
  packages = lib.mkPackages pkgs {{ }};
in pkgs.writeClosure [ packages.moat-launcher packages.moat-server ]
",
        fixture.source_expression()
    );
    let image_closure_output = build_nix_expression(
        &image_expression,
        "build prebuilt moat image contents closure",
    );
    let image_closure_text =
        fs::read_to_string(&image_closure_output).unwrap_or_else(|error| {
            panic!("input: image closure {image_closure_output:?}; expected readable text; actual error: {error}")
        });
    let image_requisites: Vec<String> = image_closure_text.lines().map(str::to_owned).collect();
    for required in [glibc, libgcc] {
        assert!(
            image_requisites.iter().any(|path| path == required),
            "input: prebuilt moat image closure; expected consumer runtime path {required:?}; actual requisites: {image_requisites:?}"
        );
    }
    for forbidden in [release_glibc, release_libgcc] {
        assert!(
            !image_requisites
                .iter()
                .any(|path| path.starts_with(forbidden)),
            "input: prebuilt moat image closure; expected no release runtime path {forbidden:?}; actual requisites: {image_requisites:?}"
        );
    }
}

fn consumer_runtime_versions() -> Value {
    evaluate_json(
        r#"
let
  dev = builtins.getFlake (toString ./dev);
  pkgs = import dev.inputs.nixpkgs { system = "x86_64-linux"; };
in {
  glibc = pkgs.glibc.version;
  libgcc = pkgs.libgcc.version;
}
"#,
        "consumer runtime versions should be evaluable",
    )
}

#[test]
fn supported_and_newer_consumer_runtimes_evaluate_prebuilt_packages() {
    let fixture = FixtureSource::new("runtime-supported");
    let fingerprint = fixture.source_fingerprint();
    let versions = consumer_runtime_versions();
    let glibc_version = versions["glibc"]
        .as_str()
        .unwrap_or_else(|| panic!("expected glibc version; actual: {versions:?}"));
    let libgcc_version = versions["libgcc"]
        .as_str()
        .unwrap_or_else(|| panic!("expected libgcc version; actual: {versions:?}"));
    let source = fixture.source_expression();
    let expression = format!(
        r#"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
  packages = lib.mkPackages pkgs {{ }};
in builtins.all (
  name: builtins.stringLength (
    builtins.unsafeDiscardStringContext packages.${{name}}.drvPath
  ) > 0
) [ "moat" "moat-ctl" "moat-launcher" "moat-server" ]
"#
    );

    fixture.write_manifest(&FixtureSource::manifest(
        "0.1.0",
        BETA_URL,
        DUMMY_SRI_HASH,
        &fingerprint,
    ));
    assert_eq!(
        evaluate_json(
            &expression,
            "prebuilt packages with a newer consumer runtime should evaluate",
        ),
        json!(true),
        "input: consumer runtime newer than manifest minima; expected all prebuilt packages to evaluate; actual: {versions:?}"
    );

    let mut exact_manifest =
        FixtureSource::manifest("0.1.0", BETA_URL, DUMMY_SRI_HASH, &fingerprint);
    exact_manifest["runtime"]["minimumVersions"]["glibc"] = json!(glibc_version);
    exact_manifest["runtime"]["minimumVersions"]["libgcc"] = json!(libgcc_version);
    exact_manifest["runtime"]["requiredSonames"] =
        json!(["libc.so.6", "libgcc_s.so.1", "ld-linux-x86-64.so.2"]);
    fixture.write_manifest(&exact_manifest);
    assert_eq!(
        evaluate_json(
            &expression,
            "prebuilt packages with an equal consumer runtime should evaluate",
        ),
        json!(true),
        "input: consumer runtime equal to manifest minima; expected all prebuilt packages to evaluate; actual: {versions:?}"
    );
}

#[test]
fn older_consumer_runtime_libraries_reject_prebuilt_with_local_compilation_hint() {
    let fixture = FixtureSource::new("runtime-older");
    let fingerprint = fixture.source_fingerprint();
    let source = fixture.source_expression();
    let expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{ }}).moat.drvPath
"
    );

    let mut older_glibc = FixtureSource::manifest("0.1.0", BETA_URL, DUMMY_SRI_HASH, &fingerprint);
    older_glibc["runtime"]["minimumVersions"]["glibc"] = json!("999.0");
    fixture.write_manifest(&older_glibc);
    assert_eval_fails(
        &expression,
        &["glibc", "999.0", "localCompile = true", "rustOverlay"],
        &[],
        "consumer glibc older than the manifest minimum should reject prebuilt selection",
    );

    let mut older_libgcc = FixtureSource::manifest("0.1.0", BETA_URL, DUMMY_SRI_HASH, &fingerprint);
    older_libgcc["runtime"]["minimumVersions"]["libgcc"] = json!("999.0");
    fixture.write_manifest(&older_libgcc);
    assert_eval_fails(
        &expression,
        &["libgcc", "999.0", "localCompile = true", "rustOverlay"],
        &[],
        "consumer libgcc older than the manifest minimum should reject prebuilt selection",
    );
}

#[test]
fn missing_consumer_runtime_library_rejects_prebuilt_with_local_compilation_hint() {
    let fixture = FixtureSource::new("runtime-missing");
    let fingerprint = fixture.source_fingerprint();
    fixture.write_manifest(&FixtureSource::manifest(
        "0.1.0",
        BETA_URL,
        DUMMY_SRI_HASH,
        &fingerprint,
    ));
    let source = fixture.source_expression();

    for library in ["glibc", "libgcc"] {
        let expression = format!(
            r#"
let
  dev = builtins.getFlake (toString ./dev);
  basePkgs = import dev.inputs.nixpkgs {{ system = "x86_64-linux"; }};
  pkgs = removeAttrs basePkgs [ "{library}" ];
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{ }}).moat.drvPath
"#
        );
        let raw_missing_attribute = format!("attribute '{library}' missing");
        assert_eval_fails(
            &expression,
            &[library, "missing", "localCompile = true", "rustOverlay"],
            &[&raw_missing_attribute],
            &format!("consumer Nixpkgs without {library} should reject prebuilt selection"),
        );
    }
}

#[test]
fn unknown_required_soname_rejects_prebuilt_with_local_compilation_hint() {
    let fixture = FixtureSource::new("runtime-unknown-soname");
    let fingerprint = fixture.source_fingerprint();
    let mut manifest = FixtureSource::manifest("0.1.0", BETA_URL, DUMMY_SRI_HASH, &fingerprint);
    manifest["runtime"]["requiredSonames"] =
        json!(["libc.so.6", "libgcc_s.so.1", "libmystery.so.7"]);
    fixture.write_manifest(&manifest);
    let source = fixture.source_expression();
    let expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{ }}).moat.drvPath
"
    );
    assert_eval_fails(
        &expression,
        &[
            "libmystery.so.7",
            "soname",
            "localCompile = true",
            "rustOverlay",
        ],
        &[],
        "an unknown required soname should reject prebuilt selection",
    );
}

#[test]
fn invalid_runtime_requirements_do_not_affect_local_compilation_or_unrelated_outputs() {
    let fixture = FixtureSource::new("runtime-lazy");
    let fingerprint = fixture.source_fingerprint();
    let mut invalid_runtime =
        FixtureSource::manifest("0.1.0", BETA_URL, DUMMY_SRI_HASH, &fingerprint);
    invalid_runtime["runtime"]["requiredSonames"] = json!(["libmystery.so.7"]);
    invalid_runtime["runtime"]["minimumVersions"]["glibc"] = json!("999.0");
    fixture.write_manifest(&invalid_runtime);
    let source = fixture.source_expression();

    let local_expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{
  localCompile = true;
  rustOverlay = dev.inputs.rust-overlay.overlays.default;
}}).moat.name
"
    );
    assert_eq!(
        evaluate_raw(
            &local_expression,
            "local compilation should not evaluate prebuilt runtime requirements",
        ),
        "moat-0.1.0",
        "input: local compilation with invalid prebuilt runtime requirements; expected compiled package name"
    );

    let unrelated_expression = format!(
        r#"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
  moat = lib.mkMoat {{
    inherit pkgs;
    localCompile = false;
    rustOverlay = throw "prebuilt overlay must not be evaluated";
  }};
in moat.moatDevShell.shellHook
"#
    );
    let shell_hook = evaluate_raw(
        &unrelated_expression,
        "unrelated mkMoat output should not evaluate prebuilt runtime requirements",
    );
    assert!(
        shell_hook.contains("__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        "input: mkMoat unrelated output with invalid runtime requirements; expected shell hook; actual: {shell_hook:?}"
    );

    let package_names_expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
in builtins.attrNames (lib.mkPackages pkgs {{ }})
"
    );
    assert_eq!(
        evaluate_json(
            &package_names_expression,
            "enumerating prebuilt package names should not evaluate runtime requirements",
        ),
        json!(["image", "moat", "moat-ctl", "moat-launcher", "moat-server"]),
        "input: invalid prebuilt runtime requirements; expected package names to remain evaluable"
    );

    let prebuilt_expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = {source}; }};
in (lib.mkPackages pkgs {{ }}).moat.drvPath
"
    );
    assert_eval_fails(
        &prebuilt_expression,
        &[
            "libmystery.so.7",
            "soname",
            "localCompile = true",
            "rustOverlay",
        ],
        &[],
        "prebuilt package evaluation should still reject invalid runtime requirements",
    );
}

#[test]
fn raw_archive_is_never_executed_before_runtime_rewrite() {
    let release_archive = build_release_archive("build release archive for raw archive check");
    let mutated_expression = format!(
        r#"
let
  release = builtins.getFlake (toString ./release);
  pkgs = release.inputs.nixpkgs.legacyPackages.x86_64-linux;
  sourceArchive = builtins.storePath "{}";
in pkgs.runCommand "{ARCHIVE_FILE_NAME}" {{
  nativeBuildInputs = [
    pkgs.patchelf
    pkgs.gnutar
    pkgs.gzip
    pkgs.coreutils
  ];
  inherit sourceArchive;
}} ''
  export LC_ALL=C
  mkdir -p raw staging/bin
  tar -xzf "$sourceArchive" -C raw
  for name in moat moat-ctl moat-launcher moat-server; do
    patchelf \
      --set-interpreter /nonexistent/nix-moat-raw-ld.so \
      --set-rpath /nonexistent/nix-moat-raw-lib \
      "raw/bin/$name"
    install -m 0755 "raw/bin/$name" "staging/bin/$name"
  done
  tar \
    --sort=name \
    --mtime='@0' \
    --owner=0 \
    --group=0 \
    --numeric-owner \
    --format=gnu \
    --no-recursion \
    -C staging \
    -cf - \
    bin/moat bin/moat-ctl bin/moat-launcher bin/moat-server \
    | gzip -n -9 > "$out"
''
"#,
        release_archive.display()
    );
    let mutated_archive = build_nix_expression(
        &mutated_expression,
        "build fixture archive with a non-existent raw interpreter",
    );
    add_fixed_archive_to_store(&mutated_archive);
    let fixture = FixtureSource::new("raw-archive");
    write_archive_manifest(&fixture, &mutated_archive, BETA_URL);
    let expression = prebuilt_package_expression(&fixture, "moat");
    let output = build_nix_expression(
        &expression,
        "prebuilt packaging must rewrite the raw archive binary without executing it",
    );
    let binary = output.join("bin/moat");
    let run_output = run_command(
        {
            let mut command = Command::new(&binary);
            command.arg("--version");
            command
        },
        "run prebuilt binary built from the unexecutable raw archive",
    );
    assert_command_succeeded(
        &run_output,
        "prebuilt binary built from the unexecutable raw archive should run after rewrite",
    );
    let stdout = String::from_utf8_lossy(&run_output.stdout);
    assert!(
        stdout.contains("moat 0.1.0"),
        "input: prebuilt binary from the raw archive; expected version output; actual stdout: {stdout:?}"
    );
}
