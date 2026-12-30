//! Drift guard for the tiered QC gates. `scripts/qc.ps1` and `scripts/qc.sh`
//! claim a two-tier contract with `.github/workflows/ci.yml`: `-Changed` is
//! CI's test-light job (and the local pre-push gate — same script, so gate
//! and CI cannot drift), `-Full` mirrors ci.yml's test-linux/test-windows
//! jobs. A gate that silently narrows what it builds is worse than no gate,
//! because it is still trusted — it once dropped `--workspace`, so a
//! dependency crate's tests were never compiled locally and CI went red on
//! every push, unseen.

fn repo_file(rel: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Every single-line `run: cargo …` command of a workflow, in file order.
/// Multi-line `run: |` blocks are skipped: they are jobs with their own
/// toolchain setup (the C# helper integration job), outside the gate's scope.
/// The light-tier job's `pwsh … qc.ps1 -Changed` line is not cargo and is
/// covered by its own assertion below.
fn ci_cargo_commands(workflow: &str) -> Vec<String> {
    workflow
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- run: "))
        .filter(|cmd| cmd.starts_with("cargo "))
        .map(str::to_string)
        .collect()
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether a gate script line runs `cmd` as-is. A trailing redirect/pipe is
/// ignored; anything else appended to or dropped from the command — a
/// `--no-run`, a missing `--workspace` — is not coverage.
fn gate_runs(script: &str, cmd: &str) -> bool {
    let cmd = normalize(cmd);
    script.lines().any(|line| {
        let head = line.split("2>&1").next().unwrap_or_default();
        let head = head.trim().trim_end_matches(['"', '\\', ' ', '&']);
        normalize(head).ends_with(&cmd)
    })
}

#[test]
fn qc_gate_scripts_run_every_ci_cargo_command() {
    let ci = ci_cargo_commands(&repo_file(".github/workflows/ci.yml"));
    assert!(
        ci.iter().any(|c| c.contains("--workspace")),
        "fixture: the workflow is expected to run workspace-wide"
    );
    for script in ["scripts/qc.ps1", "scripts/qc.sh"] {
        let text = repo_file(script);
        for cmd in &ci {
            assert!(
                gate_runs(&text, cmd),
                "{script} does not run CI's `{cmd}` — the full tier must mirror ci.yml"
            );
        }
    }
}

#[test]
fn light_tier_shape_is_the_same_in_both_scripts_and_ci() {
    let light_clippy = "cargo clippy --workspace --lib --bins -- -D warnings";
    for (script, mode_flag) in [
        ("scripts/qc.ps1", "-Changed"),
        ("scripts/qc.sh", "--changed"),
    ] {
        let text = repo_file(script);
        assert!(
            text.contains(mode_flag),
            "{script}: the light tier must be reachable as {mode_flag}"
        );
        assert!(
            gate_runs(&text, light_clippy),
            "{script}: the light tier's clippy must be scoped to lib+bins"
        );
    }
    let ci = repo_file(".github/workflows/ci.yml");
    assert!(
        ci.contains("test-light:"),
        "ci.yml must have a test-light job for feature-branch pushes"
    );
    assert!(
        ci.contains("- run: pwsh -NoProfile -File scripts/qc.ps1 -Changed"),
        "test-light must run the SAME script the local pre-push gate runs"
    );
    assert!(
        ci.contains("pull_request:"),
        "the full suite must gate PRs to develop (pull_request trigger)"
    );
    assert!(
        ci.contains("branches: [develop]"),
        "the pull_request trigger must list develop"
    );
    let tier_condition =
        "(github.event_name == 'pull_request' || github.ref == 'refs/heads/develop' || \
         github.ref == 'refs/heads/master')";
    assert!(
        ci.contains(&tier_condition),
        "the full jobs must run only at PR time or on develop/master pushes"
    );
}

#[test]
fn pre_push_hook_runs_the_changed_gate() {
    let hook = repo_file(".githooks/pre-push");
    assert!(
        hook.contains("scripts/qc.ps1\" -Changed"),
        "the pre-push hook must invoke the light tier (qc.ps1 -Changed)"
    );
}

#[test]
fn gate_runs_matcher_matrix() {
    let cmd = "cargo test --workspace --lib -- --nocapture";
    // Both script shapes: a plain line with a pipe tail, and sh's step wrapper.
    assert!(gate_runs(&format!("    {cmd} 2>&1 | Write-Host"), cmd));
    assert!(gate_runs(&format!("step \"lib\" \"{cmd} 2>&1\""), cmd));
    // The regression that reached develop: the root-only form.
    assert!(!gate_runs(
        "    cargo test --lib -- --nocapture 2>&1 | Write-Host",
        cmd
    ));
    // Compile-only is not running.
    assert!(!gate_runs(
        "    cargo test --workspace --lib --no-run 2>&1",
        cmd
    ));
    assert!(!gate_runs("    cargo check --workspace 2>&1", cmd));
    // The light tier's selected-run shape is not coverage of the unfiltered lib run.
    assert!(!gate_runs(
        "    cargo test --workspace --lib qc_gate_tests:: -- --nocapture 2>&1",
        cmd
    ));

    let workflow = "- run: cargo fmt --all -- --check\n  \
                    - run: |\n    cargo test --features x\n  \
                    - run: cargo clippy --workspace --all-targets -- -D warnings\n  \
                    - run: pwsh -NoProfile -File scripts/qc.ps1 -Changed\n  \
                    - run: echo hi\n";
    assert_eq!(
        ci_cargo_commands(workflow),
        vec![
            "cargo fmt --all -- --check".to_string(),
            "cargo clippy --workspace --all-targets -- -D warnings".to_string(),
        ],
        "single-line cargo commands in order; block steps and non-cargo steps skipped"
    );
}
