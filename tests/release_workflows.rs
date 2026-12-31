//! Structural checks for release GitHub Actions workflows.
//!
//! GitHub-hosted execution is not simulated. These tests assert the thin
//! workflow wiring around the shared release command: tag-only triggers,
//! minimal normal-token permissions, pinned action revisions, GitHub Actions
//! cache only, and ordered check, validation, build, verification, and
//! publication steps.

use std::fs;
use std::path::PathBuf;

const SHARED_NIX_CACHE_SETTINGS: [&str; 3] = [
    "path: |\n            /home/runner/.cargo\n            /home/runner/.cache/nix\n            /nix/store\n            /nix/var/nix/db\n            target",
    "key: nix-moat-nix-store-v1-${{ runner.os }}-${{ hashFiles('flake.lock', 'dev/flake.lock', 'release/flake.lock', 'flake.nix', 'dev/flake.nix', 'release/flake.nix', 'Cargo.lock', 'Cargo.toml', 'src/**', 'lib/**', 'release/command/**') }}",
    "restore-keys: |\n            nix-moat-nix-store-v1-${{ runner.os }}-",
];

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_workflow(name: &str) -> String {
    let path = repository_root().join(".github/workflows").join(name);
    fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("input: workflow {path:?}; expected readable; actual error: {error}")
    })
}

fn assert_pinned_actions(workflow: &str, context: &str) {
    let mut uses_lines = 0;
    for line in workflow.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("uses:") else {
            continue;
        };
        uses_lines += 1;
        let reference = rest
            .split_whitespace()
            .next()
            .unwrap_or_else(|| panic!("{context}; expected action reference after uses:"));
        let Some((action, revision)) = reference.split_once('@') else {
            panic!(
                "{context}; expected pinned action reference '<action>@<sha>'; actual: {reference:?}"
            );
        };
        assert_eq!(
            revision.len(),
            40,
            "{context}; input action {action:?}; expected full 40-character commit SHA; actual: {revision:?}"
        );
        assert!(
            revision
                .chars()
                .all(|character| character.is_ascii_hexdigit()),
            "{context}; input action {action:?}; expected hexadecimal commit SHA; actual: {revision:?}"
        );
    }
    assert!(
        uses_lines > 0,
        "{context}; expected workflow to use pinned actions; actual uses count: {uses_lines}"
    );
}

#[test]
fn beta_workflow_triggers_only_on_beta_release_tags_with_pinned_actions_and_minimal_permissions() {
    let workflow = read_workflow("beta-release.yml");

    assert!(
        workflow.contains("on:\n  push:\n    # Beta tags use v<version>-beta.1."),
        "input: beta workflow trigger; expected push trigger with beta-release documentation; actual workflow:\n{workflow}"
    );
    assert!(
        workflow.contains("    tags:\n      - 'v*-beta*'"),
        "input: beta workflow triggers; expected beta release tag pattern only; actual workflow:\n{workflow}"
    );
    for forbidden in [
        "pull_request",
        "pull_request_target",
        "workflow_dispatch",
        "schedule:",
        "branches:",
    ] {
        assert!(
            !workflow.contains(forbidden),
            "input: beta workflow; expected no {forbidden:?} trigger or gate; actual workflow:\n{workflow}"
        );
    }
    assert!(
        workflow.contains("permissions:\n  contents: write\n"),
        "input: beta workflow permissions; expected contents: write for release publication; actual workflow:\n{workflow}"
    );
    for forbidden_permission in [
        "actions:",
        "packages:",
        "id-token:",
        "pull-requests:",
        "statuses:",
        "security-events:",
        "deployments:",
        "issues:",
    ] {
        assert!(
            !workflow.contains(forbidden_permission),
            "input: beta workflow permissions; expected no {forbidden_permission:?} permission; actual workflow:\n{workflow}"
        );
    }
    assert!(
        workflow.contains("GH_TOKEN: ${{ github.token }}"),
        "input: beta workflow publication token; expected the normal repository token; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.contains("secrets.") && !workflow.contains("secrets["),
        "input: beta workflow; expected no extra secrets; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.to_ascii_lowercase().contains("cachix"),
        "input: beta workflow; expected no Cachix integration; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.contains("substituters"),
        "input: beta workflow; expected no external binary cache configuration; actual workflow:\n{workflow}"
    );
    assert_pinned_actions(&workflow, "input: beta workflow");
}

#[test]
fn beta_workflow_checks_validates_builds_verifies_and_publishes_in_order() {
    let workflow = read_workflow("beta-release.yml");

    assert!(
        workflow.contains("uses: actions/cache/restore@"),
        "input: beta workflow cache; expected restore-only GitHub Actions cache usage; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.contains("uses: actions/cache@"),
        "input: beta workflow cache; expected no cache-saving action on a tag workflow; actual workflow:\n{workflow}"
    );
    assert!(
        workflow.contains("uses: nixbuild/nix-quick-install-action@"),
        "input: beta workflow Nix setup; expected pinned Nix installation action; actual workflow:\n{workflow}"
    );
    let command_order = [
        "nix develop ./dev --command task check",
        "validate-tag \"$RELEASE_TAG\" --commit \"$RELEASE_COMMIT\"",
        "./release#archive",
        "publish \"$RELEASE_TAG\" \"$ARCHIVE_PATH\"",
    ];
    let mut cursor = 0;
    for command in command_order {
        let position = workflow
            .find(command)
            .unwrap_or_else(|| panic!("input: beta workflow; expected command {command:?}"));
        assert!(
            position >= cursor,
            "input: beta workflow; expected {command:?} after previous release phase; actual position {position}, previous {cursor}"
        );
        cursor = position;
    }
    assert!(
        !workflow.contains("if:"),
        "input: beta workflow; expected no conditional bypass around validation or publication; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.contains("NIX_MOAT_SKIP_RELEASE_ARCHIVE_TESTS"),
        "input: beta workflow; expected repository checks to include release-archive-building tests on tags; actual workflow:\n{workflow}"
    );
}

#[test]
fn stable_workflow_triggers_only_on_stable_release_tags_with_pinned_actions_and_minimal_permissions()
 {
    let workflow = read_workflow("stable-release.yml");

    assert!(
        workflow.contains("on:\n  push:\n    # Stable tags use v<version>."),
        "input: stable workflow trigger; expected push trigger with stable-release documentation; actual workflow:\n{workflow}"
    );
    assert!(
        workflow.contains("    tags:\n      - 'v*'\n      - '!v*-beta*'"),
        "input: stable workflow triggers; expected stable release tag pattern excluding beta tags; actual workflow:\n{workflow}"
    );
    for forbidden in [
        "pull_request",
        "pull_request_target",
        "workflow_dispatch",
        "schedule:",
        "branches:",
    ] {
        assert!(
            !workflow.contains(forbidden),
            "input: stable workflow; expected no {forbidden:?} trigger or gate; actual workflow:\n{workflow}"
        );
    }
    assert!(
        workflow.contains("permissions:\n  contents: write\n"),
        "input: stable workflow permissions; expected contents: write for release publication; actual workflow:\n{workflow}"
    );
    for forbidden_permission in [
        "actions:",
        "packages:",
        "id-token:",
        "pull-requests:",
        "statuses:",
        "security-events:",
        "deployments:",
        "issues:",
    ] {
        assert!(
            !workflow.contains(forbidden_permission),
            "input: stable workflow permissions; expected no {forbidden_permission:?} permission; actual workflow:\n{workflow}"
        );
    }
    assert!(
        workflow.contains("GH_TOKEN: ${{ github.token }}"),
        "input: stable workflow publication token; expected the normal repository token; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.contains("secrets.") && !workflow.contains("secrets["),
        "input: stable workflow; expected no extra secrets; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.to_ascii_lowercase().contains("cachix"),
        "input: stable workflow; expected no Cachix integration; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.contains("substituters"),
        "input: stable workflow; expected no external binary cache configuration; actual workflow:\n{workflow}"
    );
    assert_pinned_actions(&workflow, "input: stable workflow");
}

#[test]
fn stable_workflow_verifies_beta_asset_and_publishes_without_checks_or_rebuild() {
    let workflow = read_workflow("stable-release.yml");
    let beta_workflow = read_workflow("beta-release.yml");

    assert!(
        workflow.contains("uses: actions/cache/restore@"),
        "input: stable workflow cache; expected restore-only GitHub Actions cache usage; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.contains("uses: actions/cache@"),
        "input: stable workflow cache; expected no cache-saving action on a tag workflow; actual workflow:\n{workflow}"
    );
    assert!(
        workflow.contains("uses: nixbuild/nix-quick-install-action@"),
        "input: stable workflow Nix setup; expected pinned Nix installation action; actual workflow:\n{workflow}"
    );
    for shared_cache_setting in SHARED_NIX_CACHE_SETTINGS {
        for (name, text) in [
            ("stable workflow", &workflow),
            ("beta workflow", &beta_workflow),
        ] {
            assert!(
                text.contains(shared_cache_setting),
                "input: {name} cache; expected shared cache setting {shared_cache_setting:?} so the default-branch warmer can be reused; actual workflow:\n{text}"
            );
        }
    }
    let publish_position = workflow
        .find("publish-stable \"$RELEASE_TAG\"")
        .unwrap_or_else(|| {
            panic!("input: stable workflow; expected shared stable publication command")
        });
    let checkout_position = workflow
        .find("uses: actions/checkout@")
        .unwrap_or_else(|| panic!("input: stable workflow; expected pinned checkout action"));
    assert!(
        publish_position > checkout_position,
        "input: stable workflow; expected publication after checkout; actual publish position {publish_position}, checkout position {checkout_position}"
    );
    for forbidden in [
        "task check",
        "./release#archive",
        "nix build",
        "validate-tag",
        "build-archive",
        "if:",
    ] {
        assert!(
            !workflow.contains(forbidden),
            "input: stable workflow; expected no {forbidden:?} check or rebuild path; actual workflow:\n{workflow}"
        );
    }
}

#[test]
fn cache_warmer_triggers_only_on_main_push_for_build_relevant_paths_with_pinned_actions_and_minimal_permissions()
 {
    let workflow = read_workflow("cache-warmer.yml");

    assert!(
        workflow.contains("on:\n  push:\n    branches:\n      - main\n    paths:\n"),
        "input: cache warmer trigger; expected main-only push trigger with path filters; actual workflow:\n{workflow}"
    );
    for required_path in [
        "      - 'Cargo.lock'",
        "      - 'Cargo.toml'",
        "      - 'flake.lock'",
        "      - 'flake.nix'",
        "      - 'dev/flake.lock'",
        "      - 'dev/flake.nix'",
        "      - 'lib/**'",
        "      - 'release/command/**'",
        "      - 'release/flake.lock'",
        "      - 'release/flake.nix'",
        "      - 'src/**'",
    ] {
        assert!(
            workflow.contains(required_path),
            "input: cache warmer paths; expected build-relevant path {required_path:?}; actual workflow:\n{workflow}"
        );
    }
    for forbidden in [
        "pull_request",
        "pull_request_target",
        "workflow_dispatch",
        "schedule:",
        "tags:",
    ] {
        assert!(
            !workflow.contains(forbidden),
            "input: cache warmer; expected no {forbidden:?} trigger or gate; actual workflow:\n{workflow}"
        );
    }
    assert!(
        workflow.contains("permissions:\n  contents: read\n"),
        "input: cache warmer permissions; expected minimal contents: read permission; actual workflow:\n{workflow}"
    );
    for forbidden_permission in [
        "actions:",
        "packages:",
        "id-token:",
        "pull-requests:",
        "statuses:",
        "security-events:",
        "deployments:",
        "issues:",
        "contents: write",
    ] {
        assert!(
            !workflow.contains(forbidden_permission),
            "input: cache warmer permissions; expected no {forbidden_permission:?} permission; actual workflow:\n{workflow}"
        );
    }
    assert!(
        !workflow.contains("secrets.") && !workflow.contains("secrets["),
        "input: cache warmer; expected no extra secrets; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.to_ascii_lowercase().contains("cachix"),
        "input: cache warmer; expected no Cachix integration; actual workflow:\n{workflow}"
    );
    assert!(
        !workflow.contains("substituters"),
        "input: cache warmer; expected no external binary cache configuration; actual workflow:\n{workflow}"
    );
    assert_pinned_actions(&workflow, "input: cache warmer");
}

#[test]
fn cache_warmer_warms_release_and_dev_inputs_using_shared_cache_without_test_gate_or_publication() {
    let workflow = read_workflow("cache-warmer.yml");
    let beta_workflow = read_workflow("beta-release.yml");
    let stable_workflow = read_workflow("stable-release.yml");

    assert!(
        workflow.contains("uses: actions/cache/restore@"),
        "input: cache warmer cache; expected GitHub Actions restore action before warming; actual workflow:\n{workflow}"
    );
    assert!(
        workflow.contains("uses: actions/cache/save@"),
        "input: cache warmer cache; expected GitHub Actions save action after warming; actual workflow:\n{workflow}"
    );
    assert!(
        workflow.contains("uses: nixbuild/nix-quick-install-action@"),
        "input: cache warmer Nix setup; expected pinned Nix installation action; actual workflow:\n{workflow}"
    );
    for shared_cache_setting in SHARED_NIX_CACHE_SETTINGS {
        for (name, text) in [
            ("cache warmer", &workflow),
            ("beta workflow", &beta_workflow),
            ("stable workflow", &stable_workflow),
        ] {
            assert!(
                text.contains(shared_cache_setting),
                "input: {name} cache; expected shared cache setting {shared_cache_setting:?} so default-branch caches can be reused by tag workflows; actual workflow:\n{text}"
            );
        }
    }
    let phase_order = [
        "uses: actions/cache/restore@",
        "nix build --no-link --no-write-lock-file ./release#archive",
        "nix develop ./dev --command true",
        "nix develop ./dev --command cargo build --locked --workspace",
        "uses: actions/cache/save@",
    ];
    let mut cursor = 0;
    for command in phase_order {
        let position = workflow
            .find(command)
            .unwrap_or_else(|| panic!("input: cache warmer; expected command {command:?}"));
        assert!(
            position >= cursor,
            "input: cache warmer; expected {command:?} after previous warming phase; actual position {position}, previous {cursor}"
        );
        cursor = position;
    }
    for forbidden in [
        "task check",
        "task test",
        "cargo nextest",
        "moat-release",
        "publish",
        "GH_TOKEN",
        "gh ",
        "if:",
    ] {
        assert!(
            !workflow.contains(forbidden),
            "input: cache warmer; expected no {forbidden:?} test gate or publication path; actual workflow:\n{workflow}"
        );
    }
}
