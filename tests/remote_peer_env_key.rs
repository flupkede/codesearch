//! `remote add --api-key-env` — the CLI wiring for secret-via-env peers.
//!
//! Two behaviors pinned by spawning the real binary against an isolated
//! `CODESEARCH_HOME` (the command is pure local config — no network):
//!
//! 1. `--api-key-env` alone persists the variable NAME (never a secret) into
//!    `repos.json` as `api_key_env`.
//! 2. `--api-key` + `--api-key-env` together is rejected up front — an
//!    operator who has both set must get an error, not a silent precedence
//!    surprise.

use std::fs;
use std::path::Path;
use std::process::Command;

fn isolated_cli(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codesearch"));
    command.env("CODESEARCH_HOME", home);
    command
}

#[test]
fn remote_add_api_key_env_persists_the_name_not_the_secret() {
    let home = tempfile::tempdir().unwrap();
    let output = isolated_cli(home.path())
        .args([
            "remote",
            "add",
            "cloud",
            "--url",
            "https://codesearch.example.com",
            "--api-key-env",
            "CS_TEST_PEER_KEY",
        ])
        .output()
        .expect("codesearch should start");
    assert!(
        output.status.success(),
        "remote add --api-key-env must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let repos = fs::read_to_string(home.path().join("repos.json")).expect("repos.json written");
    assert!(
        repos.contains("CS_TEST_PEER_KEY"),
        "the env var NAME must persist: {repos}"
    );
    assert!(
        !repos.contains("super-secret"),
        "no secret value can appear (none was passed, but the field must stay absent/empty): {repos}"
    );
}

#[test]
fn remote_add_rejects_api_key_and_api_key_env_together() {
    let home = tempfile::tempdir().unwrap();
    let output = isolated_cli(home.path())
        .args([
            "remote",
            "add",
            "cloud",
            "--url",
            "https://codesearch.example.com",
            "--api-key",
            "inline-secret",
            "--api-key-env",
            "CS_TEST_PEER_KEY",
        ])
        .output()
        .expect("codesearch should start");
    assert!(
        !output.status.success(),
        "both key flags together must be rejected"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("mutually exclusive"),
        "the rejection must name the conflict: {stderr}"
    );
}
