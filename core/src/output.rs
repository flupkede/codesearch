//! Output control for quiet mode and JSON output
//!
//! Provides a global quiet mode flag to suppress non-essential output.
//! In serve mode, quiet is "locked" — once set to true, it cannot be unset.
//! This prevents background tasks (FSW, warmup) from re-enabling output.

use std::sync::atomic::{AtomicBool, Ordering};

/// Global quiet mode flag
static QUIET_MODE: AtomicBool = AtomicBool::new(false);

/// Once set to true (serve mode), quiet cannot be unset.
/// This prevents FSW/indexing tasks from accidentally re-enabling stderr output.
static QUIET_LOCKED: AtomicBool = AtomicBool::new(false);

/// Enable quiet mode (suppresses informational output).
/// In serve mode, call `lock_quiet()` first — then `set_quiet(false)` becomes a no-op.
pub fn set_quiet(quiet: bool) {
    if quiet {
        QUIET_MODE.store(true, Ordering::SeqCst);
    } else if !QUIET_LOCKED.load(Ordering::SeqCst) {
        QUIET_MODE.store(false, Ordering::SeqCst);
    }
}

/// Lock quiet mode — once called, `set_quiet(false)` becomes a no-op.
/// Called once from `init_serve_logger()` to prevent background tasks from
/// re-enabling stderr output that would corrupt the TUI.
pub fn lock_quiet() {
    QUIET_MODE.store(true, Ordering::SeqCst);
    QUIET_LOCKED.store(true, Ordering::SeqCst);
}

/// Check if quiet mode is enabled
pub fn is_quiet() -> bool {
    QUIET_MODE.load(Ordering::SeqCst)
}

/// Human text for an elapsed-seconds count ("45s", "1m 12s", "1h 03m").
/// Shared by the TUI info overlay and the `index status` CLI output so the
/// two cannot drift.
pub fn format_elapsed_secs(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod elapsed_tests {
    use super::format_elapsed_secs;

    #[test]
    fn format_elapsed_secs_renders_the_three_branches() {
        assert_eq!(format_elapsed_secs(45), "45s");
        assert_eq!(format_elapsed_secs(72), "1m 12s");
        assert_eq!(format_elapsed_secs(3723), "1h 02m");
        assert_eq!(format_elapsed_secs(3780), "1h 03m");
    }
}

/// Print a message only if not in quiet mode (non-macro version for better compatibility)
/// Uses stderr to avoid corrupting stdout-based protocols (MCP, JSON output)
pub fn print_info(args: std::fmt::Arguments<'_>) {
    if !is_quiet() {
        eprintln!("{}", args);
    }
}

/// Print a warning to stderr only if not in quiet mode (non-macro version)
#[allow(dead_code)] // Used by warn_print! macro
pub fn print_warn(args: std::fmt::Arguments<'_>) {
    if !is_quiet() {
        eprintln!("{}", args);
    }
}

/// Print a message only if not in quiet mode
#[macro_export]
macro_rules! info_print {
    ($($arg:tt)*) => {
        $crate::output::print_info(format_args!($($arg)*));
    };
}

/// Print to stderr only if not in quiet mode (for warnings)
#[macro_export]
macro_rules! warn_print {
    ($($arg:tt)*) => {
        $crate::output::print_warn(format_args!($($arg)*));
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialise all quiet-mode tests: they share a single global AtomicBool,
    /// so running them in parallel would cause races on the flag.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_quiet_mode_toggle() {
        let _guard = TEST_LOCK.lock().unwrap();
        // Initial state
        set_quiet(false);
        assert!(!is_quiet());

        // Enable
        set_quiet(true);
        assert!(is_quiet());

        // Disable
        set_quiet(false);
        assert!(!is_quiet());
    }

    #[test]
    fn test_print_info_not_quiet() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_quiet(false);
        assert!(!is_quiet());

        // Test that print_info doesn't panic when quiet mode is off
        print_info(format_args!("info message"));

        // Reset
        set_quiet(false);
    }

    #[test]
    fn test_print_info_quiet() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_quiet(true);
        assert!(is_quiet());

        // Test that print_info doesn't panic when quiet mode is on
        print_info(format_args!("suppressed info message"));

        // Reset
        set_quiet(false);
    }

    #[test]
    fn test_print_warn_not_quiet() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_quiet(false);
        assert!(!is_quiet());

        // Test that print_warn doesn't panic when quiet mode is off
        print_warn(format_args!("warning message"));

        // Reset
        set_quiet(false);
    }

    #[test]
    fn test_print_warn_quiet() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_quiet(true);
        assert!(is_quiet());

        // Test that print_warn doesn't panic when quiet mode is on
        print_warn(format_args!("suppressed warning message"));

        // Reset
        set_quiet(false);
    }

    #[test]
    fn test_multiple_print_calls() {
        set_quiet(false);
        print_info(format_args!("first"));
        print_warn(format_args!("second"));

        set_quiet(true);
        print_info(format_args!("suppressed first"));
        print_warn(format_args!("suppressed second"));

        set_quiet(false);
    }
}
