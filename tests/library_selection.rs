//! Consumer flake seam checks for explicit prebuilt versus local binary sources.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn repository_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn run_nix(expression: &str, json: bool) -> Output {
    let mut command = Command::new("nix");
    command
        .current_dir(repository_root())
        .args(["eval", "--impure"]);
    command.arg(if json { "--json" } else { "--raw" });
    command.args(["--expr", expression]);
    command.output().unwrap_or_else(|error| {
        panic!(
            "failed to spawn `nix eval --expr`: input expression: {expression:?}; error: {error}"
        )
    })
}

fn assert_eval_fails(expression: &str, expected: &[&str], forbidden: &[&str], context: &str) {
    let output = run_nix(expression, false);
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

fn assert_eval_succeeds(expression: &str, json: bool, context: &str) -> String {
    let output = run_nix(expression, json);
    assert!(
        output.status.success(),
        "{context}; expected successful evaluation; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

const PKGS_BINDING: &str = r#"
  dev = builtins.getFlake (toString ./dev);
  pkgs = import dev.inputs.nixpkgs { system = "x86_64-linux"; };
"#;

#[test]
fn root_flake_exposes_library_without_a_rust_overlay_input() {
    let expression = r"
let flake = builtins.getFlake (toString ./.); in {
  inputs = builtins.attrNames flake.inputs;
  hasMkMoat = flake.lib ? mkMoat;
  mkMoatIsFunction = builtins.isFunction flake.lib.mkMoat;
}
";

    let output = assert_eval_succeeds(expression, true, "root flake shape should evaluate");
    let value: Value = serde_json::from_str(&output).unwrap_or_else(|error| {
        panic!("input: root flake shape; expected: valid JSON; actual: {output:?}; error: {error}")
    });
    let inputs = value["inputs"].as_array().unwrap_or_else(|| {
        panic!("input: root flake shape; expected: inputs array; actual: {value:?}")
    });
    assert!(
        !inputs.iter().any(|input| input == "rust-overlay"),
        "input: root flake inputs; expected: no rust-overlay input; actual inputs: {inputs:?}"
    );
    assert_eq!(
        value["hasMkMoat"],
        Value::Bool(true),
        "input: root flake library; expected: lib.mkMoat exported; actual: {value:?}"
    );
    assert_eq!(
        value["mkMoatIsFunction"],
        Value::Bool(true),
        "input: root flake library; expected: lib.mkMoat is a function; actual: {value:?}"
    );
}

#[test]
fn prebuilt_is_default_for_both_entry_points_without_a_rust_overlay() {
    let packages_expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = ./.; }};
in (lib.mkPackages pkgs {{ }}).moat.drvPath
"
    );
    assert_eval_fails(
        &packages_expression,
        &["release manifest", "localCompile", "rustOverlay"],
        &[
            "rustOverlay'",
            "function called without required argument 'rustOverlay'",
        ],
        "default mkPackages should select prebuilt binaries and report the missing release manifest",
    );

    let moat_expression = format!(
        r"
let
{PKGS_BINDING}
  root = builtins.getFlake (toString ./.);
in (root.lib.mkMoat {{ inherit pkgs; }}).hostDevShell.shellHook
"
    );
    assert_eval_fails(
        &moat_expression,
        &["release manifest", "localCompile", "rustOverlay"],
        &["required argument 'rustOverlay'"],
        "default mkMoat should select prebuilt binaries and report the missing release manifest",
    );
}

#[test]
fn throwing_overlay_in_prebuilt_mode_is_never_evaluated() {
    const OVERLAY_THROW: &str = "prebuilt overlay must not be evaluated";
    let packages_expression = format!(
        r#"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = ./.; }};
in (lib.mkPackages pkgs {{
  localCompile = false;
  rustOverlay = throw "{OVERLAY_THROW}";
}}).moat.drvPath
"#
    );
    assert_eval_fails(
        &packages_expression,
        &["release manifest", "localCompile", "rustOverlay"],
        &[OVERLAY_THROW],
        "mkPackages with localCompile = false must not evaluate the overlay",
    );

    let image_expression = format!(
        r#"
let
{PKGS_BINDING}
  root = builtins.getFlake (toString ./.);
in (root.lib.mkMoat {{
  inherit pkgs;
  localCompile = false;
  rustOverlay = throw "{OVERLAY_THROW}";
}}).hostDevShell.shellHook
"#
    );
    assert_eval_fails(
        &image_expression,
        &["release manifest", "localCompile", "rustOverlay"],
        &[OVERLAY_THROW],
        "mkMoat with localCompile = false must not evaluate the overlay",
    );

    let lazy_expression = format!(
        r#"
let
{PKGS_BINDING}
  root = builtins.getFlake (toString ./.);
in (root.lib.mkMoat {{
  inherit pkgs;
  rustOverlay = throw "{OVERLAY_THROW}";
}}).moatDevShell.shellHook
"#
    );
    let shell_hook = assert_eval_succeeds(
        &lazy_expression,
        false,
        "mkMoat moatDevShell output must not force prebuilt packages or the overlay",
    );
    assert!(
        shell_hook.contains("__NIX_MOAT_COMMAND_WRAPPER_PACKAGES"),
        "input: mkMoat with throwing prebuilt overlay; expected moat devshell hook; actual: {shell_hook:?}"
    );
}

#[test]
fn local_compilation_requires_rust_overlay_for_both_entry_points() {
    let packages_expression = format!(
        r"
let
{PKGS_BINDING}
  lib = import ./lib {{ src = ./.; }};
in (lib.mkPackages pkgs {{ localCompile = true; }}).moat.drvPath
"
    );
    assert_eval_fails(
        &packages_expression,
        &["local", "rustOverlay", "localCompile"],
        &[],
        "mkPackages with localCompile = true and no overlay should fail clearly",
    );

    let moat_expression = format!(
        r"
let
{PKGS_BINDING}
  root = builtins.getFlake (toString ./.);
in (root.lib.mkMoat {{
  inherit pkgs;
  localCompile = true;
}}).hostDevShell.shellHook
"
    );
    assert_eval_fails(
        &moat_expression,
        &["local", "rustOverlay", "localCompile"],
        &[],
        "mkMoat with localCompile = true and no overlay should fail clearly",
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "package metadata, names, and consistency assertions stay together in one local compilation check"
)]
fn local_compilation_with_overlay_preserves_package_names_metadata_and_consistency() {
    let expression = format!(
        r#"
let
{PKGS_BINDING}
  overlay = dev.inputs.rust-overlay.overlays.default;
  lib = import ./lib {{ src = ./.; }};
  root = builtins.getFlake (toString ./.);
  packages = lib.mkPackages pkgs {{
    localCompile = true;
    rustOverlay = overlay;
  }};
  moat = root.lib.mkMoat {{
    inherit pkgs;
    localCompile = true;
    rustOverlay = overlay;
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
    let output = assert_eval_succeeds(
        &expression,
        true,
        "local compilation public API should evaluate",
    );
    let value: Value = serde_json::from_str(&output).unwrap_or_else(|error| {
        panic!("input: local compilation public API; expected: valid JSON; actual: {output:?}; error: {error}")
    });

    assert_eq!(
        value["packageNames"],
        serde_json::json!(["image", "moat", "moat-ctl", "moat-launcher", "moat-server"]),
        "input: mkPackages local compile; expected existing package names; actual: {value:?}"
    );
    let expected_names = serde_json::json!({
        "moat": "moat-0.1.0",
        "moat-ctl": "moat-ctl-0.1.0",
        "moat-launcher": "moat-launcher-0.1.0",
        "moat-server": "moat-server-0.1.0",
    });
    assert_eq!(
        value["names"], expected_names,
        "input: mkPackages local compile; expected existing binary package names; actual: {value:?}"
    );
    let expected_main_programs = serde_json::json!({
        "moat": "moat",
        "moat-ctl": "moat-ctl",
        "moat-launcher": "moat-launcher",
        "moat-server": "moat-server",
    });
    assert_eq!(
        value["mainPrograms"], expected_main_programs,
        "input: mkPackages local compile; expected existing mainProgram metadata; actual: {value:?}"
    );
    let expected_descriptions = serde_json::json!({
        "moat": "Client forwarding commands to a project's moat server",
        "moat-ctl": "Host-side lifecycle manager for a project's moat container",
        "moat-launcher": "Launcher that generates the moat devshell cache and starts moat-server",
        "moat-server": "Server running commands forwarded by the moat client",
    });
    assert_eq!(
        value["descriptions"], expected_descriptions,
        "input: mkPackages local compile; expected existing package descriptions; actual: {value:?}"
    );
    assert_eq!(
        value["imageName"], "docker-image-nix-moat.tar.gz",
        "input: mkPackages local compile; expected existing image derivation name; actual: {value:?}"
    );
    assert_eq!(
        value["imageDescription"],
        "Pinned Nix OCI image with the moat launcher, moat server, and minimal bootstrap tools for moat containers",
        "input: mkPackages local compile; expected existing image description; actual: {value:?}"
    );
    assert_eq!(
        value["mkMoatImageDrv"], value["mkPackagesImageDrv"],
        "input: mkMoat and mkPackages with identical local compilation settings; expected identical image derivations; actual: {value:?}"
    );
    assert_eq!(
        value["hostPackageDrvs"], value["builtInPackageDrvs"],
        "input: mkMoat local compile; expected host devshell packages to use the same compiled binaries as mkPackages; actual: {value:?}"
    );
}

#[test]
fn smoke_and_fixture_templates_request_local_compilation_with_own_overlays() {
    for (path, local_compile, overlay) in [
        (
            "smoke-test/flake.nix",
            "localCompile = true;",
            "rustOverlay = rust-overlay.overlays.default;",
        ),
        (
            "tests/e2e/fixture/flake.nix",
            "localCompile = true;",
            "rustOverlay = rust-overlay.overlays.default;",
        ),
    ] {
        let source =
            std::fs::read_to_string(repository_root().join(path)).unwrap_or_else(|error| {
                panic!("input: template {path:?}; expected readable file; error: {error}")
            });
        for required in [
            r#"rust-overlay.follows = "dev/rust-overlay";"#,
            local_compile,
            overlay,
        ] {
            assert!(
                source.contains(required),
                "input: template {path:?}; expected local compilation with its own overlay containing {required:?}; actual source: {source:?}"
            );
        }
        assert!(
            !source.contains("nix-moat.inputs.rust-overlay"),
            "input: template {path:?}; expected no dependency on root flake rust-overlay input; actual source: {source:?}"
        );
    }
}

#[test]
fn development_flake_explicitly_uses_local_compilation() {
    let output = Command::new("nix")
        .current_dir(repository_root())
        .args([
            "eval",
            "--impure",
            "--raw",
            "./dev#packages.x86_64-linux.moat.name",
        ])
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn development flake evaluation: {error}"));
    assert!(
        output.status.success(),
        "input: development flake package moat; expected successful local compilation evaluation; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert_eq!(
        name, "moat-0.1.0",
        "input: development flake package moat; expected local compiled package name; actual: {name:?}"
    );
}
