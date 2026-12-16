//! Tests for the cross-platform capped spawn and its knobs. The kill-at-cap
//! semantics themselves are kernel behaviour (Job Object commit limit /
//! RLIMIT_AS) and are not re-tested here; what is pinned is the env
//! resolution and that a capped spawn still runs a healthy process.

use std::process::Command;

use serial_test::serial;

use super::proc_cap::{close_job_handle, spawn_capped};
use crate::constants::{
    csharp_scip_concurrency, scip_cli_batch_heap_cap, scip_helper_concurrency,
    CSHARP_SCIP_CONCURRENCY_ENV, DEFAULT_SCIP_CLI_BATCH_HEAP_CAP, SCIP_CLI_BATCH_HEAP_CAP_ENV,
    SCIP_HELPER_CONCURRENCY_ENV,
};

#[test]
#[serial]
fn batch_heap_cap_reads_env() {
    for (raw, expected) in [
        ("3221225472", 3_221_225_472u64),
        ("0", 0),
        ("garbage", DEFAULT_SCIP_CLI_BATCH_HEAP_CAP),
    ] {
        let _env = crate::testing::EnvRestore::set(&[(SCIP_CLI_BATCH_HEAP_CAP_ENV, raw)]);
        assert_eq!(scip_cli_batch_heap_cap(), expected, "raw = {raw:?}");
    }
    let _env = crate::testing::EnvRestore::remove(&[SCIP_CLI_BATCH_HEAP_CAP_ENV]);
    assert_eq!(scip_cli_batch_heap_cap(), DEFAULT_SCIP_CLI_BATCH_HEAP_CAP);
}

#[test]
#[serial]
fn helper_concurrency_knob_overrides_the_csharp_fallback() {
    // Shared knob set: wins over any C# value. Own block so the guard drops
    // before the fallback case re-reads the environment (a shadowed `let`
    // keeps the old binding alive until end of scope).
    {
        let _env = crate::testing::EnvRestore::set(&[
            (SCIP_HELPER_CONCURRENCY_ENV, "1"),
            (CSHARP_SCIP_CONCURRENCY_ENV, "3"),
        ]);
        assert_eq!(scip_helper_concurrency(), 1);
    }

    // Shared knob unset: falls back to the C# knob (back-compat).
    let _env = crate::testing::EnvRestore::set(&[(CSHARP_SCIP_CONCURRENCY_ENV, "3")]);
    assert_eq!(scip_helper_concurrency(), 3);
    assert_eq!(csharp_scip_concurrency(), 3);
}

#[test]
#[serial]
fn spawn_capped_runs_a_healthy_process() {
    for cap in [0, 512 * 1024 * 1024] {
        let mut cmd = trivial_command();
        let (mut child, job) = spawn_capped(&mut cmd, cap)
            .unwrap_or_else(|e| panic!("spawn_capped(cap={cap}) failed: {e}"));
        let status = child.wait().expect("child wait");
        assert!(status.success(), "trivial process failed under cap={cap}");
        close_job_handle(job);
    }
}

#[test]
fn close_job_handle_zero_is_a_noop() {
    close_job_handle(0);
}

#[cfg(windows)]
fn trivial_command() -> Command {
    let mut cmd = Command::new("cmd");
    cmd.arg("/C").arg("exit 0");
    cmd
}

#[cfg(not(windows))]
fn trivial_command() -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg("exit 0");
    cmd
}
