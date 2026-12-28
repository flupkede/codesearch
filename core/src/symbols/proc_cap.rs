//! Cross-platform memory-capped child-process spawn for symbol helpers.
//!
//! One mechanism, two enforcement layers:
//! - Windows: a Job Object with `JOB_OBJECT_LIMIT_PROCESS_MEMORY` +
//!   `KILL_ON_JOB_CLOSE` — the kernel turns a runaway helper into an
//!   allocation failure (process dies → typed failure path, never an OOM
//!   machine) and reaps the child's whole tree when the handle closes,
//!   however the parent ended.
//! - Unix: `RLIMIT_AS` via `pre_exec` — the closest portable equivalent;
//!   the helper aborts at the address-space cap — plus an own process
//!   group at spawn, so the deadline reap can `kill -pgid` the whole tree
//!   (the Job Object sweep's counterpart).
//!
//! `heap_cap == 0` means no memory cap (documented escape hatch) — the
//! Windows Job Object is still created, so tree-reaping is unconditional.
//! The raw Job Object handle travels as `usize` (0 = none) so callers that
//! keep the child alive long-term (the rust-analyzer resident client) can
//! close it on drop via [`close_job_handle`]; short-lived callers close it
//! after reaping.

use std::process::{Child, Command};
use std::time::{Duration, Instant};

// `Context` is only consumed by the Windows Job Object arm; the Unix
// RLIMIT_AS arm errors bare, and the import is -D unused-imports there.
#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;

/// Spawn `cmd` with a per-process memory cap of `heap_cap` bytes (0 = no
/// memory cap). Returns the child and the raw Job Object handle on Windows
/// (0 elsewhere) — close it with [`close_job_handle`] once the child has
/// exited: kill-on-close then reaps any surviving tree member (MSBuild
/// worker nodes, conhosts).
pub(crate) fn spawn_capped(cmd: &mut Command, heap_cap: u64) -> Result<(Child, usize)> {
    #[cfg(windows)]
    {
        spawn_with_job(cmd, heap_cap)
    }
    #[cfg(not(windows))]
    {
        spawn_with_rlimit(cmd, heap_cap)
    }
}

/// Close a Job Object handle returned by [`spawn_capped`]. `KILL_ON_JOB_CLOSE`
/// makes this a kill for any surviving process in the job — only call it
/// after the child has exited. No-op for 0 and on non-Windows.
pub(crate) fn close_job_handle(raw: usize) {
    #[cfg(windows)]
    if raw != 0 {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(
                raw as *mut core::ffi::c_void,
            ));
        }
    }
    #[cfg(not(windows))]
    let _ = raw;
}

/// Close a Job Object handle WITHOUT killing its surviving processes: for a
/// child that exits on purpose while its own background work continues.
/// No-op for 0 and on non-Windows.
pub(crate) fn release_job_handle(raw: usize) {
    #[cfg(windows)]
    if raw != 0 {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION;

        let job = HANDLE(raw as *mut core::ffi::c_void);
        // Zeroed limits drop kill-on-close, the only way to disarm it.
        if let Err(e) = set_job_limits(job, &JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default()) {
            tracing::warn!("could not lift kill-on-close, background work is killed: {e}");
        }
    }
    close_job_handle(raw);
}

/// Poll-wait `child` until it exits or `timeout_secs` elapse: the shared
/// one-shot helper wait (C# index/find-refs, batch adapters). Returns the
/// exit status, or `None` on deadline — the caller owns the kill decision.
pub(crate) fn wait_deadline(
    child: &mut Child,
    timeout_secs: u64,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait()? {
            Some(status) => return Ok(Some(status)),
            None if Instant::now() >= deadline => return Ok(None),
            None => std::thread::sleep(Duration::from_millis(
                crate::constants::SCIP_HELPER_WAIT_POLL_MS,
            )),
        }
    }
}

/// Peak committed memory across the job's lifetime so far — the kernel's
/// own high-water mark for every process the job ever contained. The
/// measurement source for the resident rust-analyzer (todo #384 item
/// 10). `None` on non-Windows or for handle 0. Test-only: the
/// measurement harness is an `#[ignore]`d test.
#[cfg(test)]
pub(crate) fn query_job_peak_memory(raw: usize) -> Option<u64> {
    #[cfg(windows)]
    if raw != 0 {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::{
            JobObjectExtendedLimitInformation, QueryInformationJobObject,
        };
        unsafe {
            let mut info =
                windows::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            let filled = QueryInformationJobObject(
                Some(HANDLE(raw as *mut core::ffi::c_void)),
                JobObjectExtendedLimitInformation,
                &mut info as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of_val(&info) as u32,
                None,
            );
            filled.ok().map(|_| info.PeakJobMemoryUsed as u64)
        }
    } else {
        None
    }
    #[cfg(not(windows))]
    {
        let _ = raw;
        None
    }
}

/// Kill a child that overran its deadline and reap its whole tree: kill +
/// wait the child, then close the Job Object handle so the kernel takes
/// whatever it left running (MSBuild worker nodes, npm shells, conhosts).
/// Joining pipe readers and rendering the failure stay with the caller —
/// the sweep must come first, a survivor holds the pipes open.
pub(crate) fn reap_on_deadline(child: &mut Child, job: usize) {
    // Unix counterpart of the Job Object sweep: spawn_capped puts the child
    // in its own process group, so kill -pgid takes the whole tree. Killing
    // only the child leaves a shell's grandchildren (npm's node, a
    // script's sleep) alive — they hold the pipes open and the caller's
    // drain then blocks far past the budget.
    #[cfg(not(windows))]
    unsafe {
        let _ = libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    close_job_handle(job);
}

// ── Windows: Job Object ────────────────────────────────────────────────

#[cfg(windows)]
fn set_job_limits(
    job: windows::Win32::Foundation::HANDLE,
    info: &windows::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
) -> windows::core::Result<()> {
    use windows::Win32::System::JobObjects::{
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            info as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(info) as u32,
        )
    }
}

#[cfg(windows)]
fn spawn_with_job(cmd: &mut Command, heap_cap: u64) -> Result<(Child, usize)> {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    };

    // One hidden console for the whole tree: without it every console-less
    // descendant (dotnet restore hosts, MSBuild worker nodes) allocates its
    // own conhost.exe — observed as ~1.5 k conhosts ≈ 7.5 GB in one leak.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {:?}", cmd))?;

    unsafe {
        let job = CreateJobObjectW(None, PCWSTR::null()).context("CreateJobObjectW failed")?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // KILL_ON_JOB_CLOSE is unconditional: a helper that exits normally
        // still leaves MSBuild worker nodes behind, and closing the handle
        // is the only reliable reap (the 2026-12 ~1500-orphaned-nodes
        // leak). The memory cap stays opt-in.
        info.BasicLimitInformation.LimitFlags = if heap_cap > 0 {
            JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        } else {
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        };
        if heap_cap > 0 {
            info.ProcessMemoryLimit = heap_cap as usize;
        }
        set_job_limits(job, &info).context("SetInformationJobObject failed")?;
        AssignProcessToJobObject(job, HANDLE(child.as_raw_handle()))
            .context("AssignProcessToJobObject failed")?;
        Ok((child, job.0 as usize))
    }
}

// ── Unix: RLIMIT_AS ────────────────────────────────────────────────────

#[cfg(not(windows))]
fn spawn_with_rlimit(cmd: &mut Command, heap_cap: u64) -> Result<(Child, usize)> {
    use std::os::unix::process::CommandExt;

    // Own process group, unconditionally (also at heap_cap 0):
    // reap_on_deadline kills -pgid to sweep the tree, mirroring the
    // Windows Job Object — see its doc comment.
    cmd.process_group(0);

    if heap_cap == 0 {
        return Ok((cmd.spawn()?, 0));
    }

    // pre_exec runs after fork, before exec — failures land as the child's
    // spawn error, never in the parent. RLIMIT_AS (virtual address space) is
    // the only portable per-process memory rlimit Linux enforces; it errs
    // tight (mmaps count), so a cap that kills a healthy helper is a signal
    // to raise the env var, not a bug here.
    unsafe {
        cmd.pre_exec(move || {
            let lim = libc::rlimit {
                rlim_cur: heap_cap,
                rlim_max: heap_cap,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((cmd.spawn()?, 0))
}
