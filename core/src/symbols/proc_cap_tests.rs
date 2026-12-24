//! Tests for the cross-platform capped spawn and its knobs. The kill-at-cap
//! semantics themselves are kernel behaviour (Job Object commit limit /
//! RLIMIT_AS) and are not re-tested here; what is pinned is the env
//! resolution and that a capped spawn still runs a healthy process.

use std::process::Command;

use serial_test::serial;

use super::proc_cap::{close_job_handle, release_job_handle, spawn_capped, wait_deadline};
use crate::constants::{
    csharp_scip_concurrency, scip_cli_batch_heap_cap, scip_helper_concurrency,
    CSHARP_SCIP_CONCURRENCY_ENV, DEFAULT_SCIP_CLI_BATCH_HEAP_CAP, SCIP_CLI_BATCH_HEAP_CAP_ENV,
    SCIP_HELPER_CONCURRENCY_ENV,
};

/// The Windows Job Object is unconditional: an uncapped spawn (heap_cap 0)
/// must still return a job handle, or the caller's close-handle sweep is a
/// no-op and MSBuild worker nodes keep outliving finished helpers (the
/// ~1500-orphaned-nodes leak this pins).
#[test]
fn uncapped_spawn_still_gets_windows_job() {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/c", "exit", "0"]);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = Command::new("true");

    let (mut child, job) = spawn_capped(&mut cmd, 0).expect("uncapped spawn");
    #[cfg(windows)]
    assert_ne!(
        job, 0,
        "heap_cap 0 must still create the kill-on-close Job Object"
    );
    #[cfg(not(windows))]
    assert_eq!(job, 0, "Unix never returns a Job Object handle");

    let status = wait_deadline(&mut child, 30).expect("wait");
    assert!(
        status.is_some(),
        "a healthy child must exit before the deadline"
    );
    close_job_handle(job);
}

/// A hung child must hit the deadline, not wait forever — the shared
/// one-shot helper wait is what bounds a wedged helper run.
#[test]
fn wait_deadline_fires_on_hanging_child() {
    let (mut child, job) = spawn_capped(&mut hanging_command(), 0).expect("spawn");
    let status = wait_deadline(&mut child, 0).expect("wait");
    assert!(
        status.is_none(),
        "a 0s deadline must fire while the child hangs"
    );
    let _ = child.kill();
    let _ = child.wait();
    close_job_handle(job);
}

#[cfg(windows)]
#[test]
fn closing_a_job_kills_its_processes_and_releasing_it_does_not() {
    let (mut swept, job) = spawn_capped(&mut hanging_command(), 0).expect("spawn");
    close_job_handle(job);
    assert!(
        wait_deadline(&mut swept, 10).expect("wait").is_some(),
        "closing the job must kill the child"
    );

    let (mut released, job) = spawn_capped(&mut hanging_command(), 0).expect("spawn");
    release_job_handle(job);
    let status = wait_deadline(&mut released, 1).expect("wait");
    let _ = released.kill();
    let _ = released.wait();
    assert!(status.is_none(), "a released child must keep running");
}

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
fn job_handle_zero_is_a_noop() {
    close_job_handle(0);
    release_job_handle(0);
}

#[cfg(windows)]
fn hanging_command() -> Command {
    let mut cmd = Command::new("ping");
    cmd.args(["-n", "30", "127.0.0.1"]);
    cmd
}

#[cfg(not(windows))]
fn hanging_command() -> Command {
    let mut cmd = Command::new("sleep");
    cmd.arg("30");
    cmd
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
