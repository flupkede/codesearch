//! Wake sweep: detect branch switches on registered repos the serve does
//! not currently watch (Warm, evicted, idle) so the indexes converge on the
//! hub's own cadence instead of waiting for the first MCP call to cold-open
//! the repo. Detection is spawn-free: resolve the HEAD file path the way
//! `GitHeadWatcher` does and read its content — a changed ref line is the
//! wake signal, same-branch commits are not (they need a git spawn per poll
//! and the cold-open refresh already heals them as before).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::info;

use crate::constants::{WAKE_ENABLED_ENV, WAKE_POLL_DEFAULT_SECS, WAKE_POLL_SECS_ENV};
use crate::db_discovery::repos::ReposConfig;
use crate::index::branch_flush_due;
use crate::watch::GitHeadWatcher;

use super::{RepoState, ServeState};

/// Effective poll interval; unparseable values fall back to the default.
pub(crate) fn wake_poll_interval() -> Duration {
    match std::env::var(WAKE_POLL_SECS_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(secs) if secs > 0 => Duration::from_secs(secs),
        _ => Duration::from_secs(WAKE_POLL_DEFAULT_SECS),
    }
}

/// Kill-switch: only "0"/"false" turns the sweep off.
pub(crate) fn wake_enabled() -> bool {
    match std::env::var(WAKE_ENABLED_ENV) {
        Ok(raw) => {
            let raw = raw.trim();
            !(raw == "0" || raw.eq_ignore_ascii_case("false"))
        }
        Err(_) => true,
    }
}

/// A detected branch switch on an unwatched repo.
#[derive(Debug, PartialEq)]
pub(crate) struct WakeCandidate {
    pub alias: String,
    pub old_head: String,
    pub new_head: String,
}

/// Per-sweep state: the last seen HEAD content per alias plus the debounce
/// window per detected switch. Task-local by design — only the sweep loop
/// reads it, and a serve restart re-baselines (the first pass after
/// startup never wakes).
#[derive(Default)]
pub(crate) struct WakeSweep {
    heads: HashMap<String, String>,
    pending: HashMap<String, PendingWake>,
}

/// A switch waiting out its quiet window — the same debounce shape and
/// constants as the FSW branch flush, so repeated switches coalesce into
/// one wake instead of restarting the reindex.
struct PendingWake {
    first: Instant,
    last: Instant,
    candidate: WakeCandidate,
}

impl WakeSweep {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// One detection pass over the registered repos. First sight of an
    /// alias baselines it without waking; a changed ref line opens (or
    /// refreshes) the alias's debounce window. Skipped repos drop any
    /// pending wake — their convergence is already owned — except behind a
    /// Warmup-only refresh (text only, no drift check): there the pending
    /// wake survives so the symbol convergence is not lost.
    pub(crate) fn detect(&mut self, config: &ReposConfig, state: &Arc<ServeState>) {
        let repos: Vec<(String, std::path::PathBuf)> = config
            .repos
            .iter()
            // Read-only repos (DOCS replicas) never converge via a wake —
            // the snapshot pipeline owns them — so they are not swept.
            .filter(|(a, _)| {
                !config
                    .repo_read_only
                    .get(a.as_str())
                    .copied()
                    .unwrap_or(false)
            })
            .map(|(a, p)| (a.clone(), p.clone()))
            .collect();
        let watched = |alias: &str| match state.repos.get(alias) {
            Some(entry) => matches!(
                entry.value(),
                RepoState::Write { .. } | RepoState::Readonly { .. } | RepoState::Conflicted
            ),
            None => false,
        };
        let indexing = |alias: &str| state.is_indexing(alias);
        let warmup_only = |alias: &str| state.warmup_only_indexing(alias);
        let converging = |alias: &str| {
            matches!(
                state.repos.get(alias),
                Some(entry) if matches!(entry.value(), RepoState::Write { .. })
            )
        };
        self.sweep(&repos, &watched, &indexing, &warmup_only, &converging);
    }

    /// The decision core, parameterized so the matrix is testable without
    /// a `ServeState`.
    fn sweep(
        &mut self,
        repos: &[(String, std::path::PathBuf)],
        watched: &dyn Fn(&str) -> bool,
        indexing: &dyn Fn(&str) -> bool,
        warmup_only: &dyn Fn(&str) -> bool,
        converging: &dyn Fn(&str) -> bool,
    ) {
        for (alias, path) in repos {
            // Repos with their own watcher own their refresh cadence;
            // Readonly/Conflicted are other processes' business. Either way
            // a pending wake would be a duplicate — drop it. The stale
            // baseline goes too, but ONLY behind Write: a transient
            // Readonly window (an external writer lock) converges nothing,
            // so a switch inside it must still wake once the window lifts —
            // dropping the baseline there would silently swallow it.
            if watched(alias) {
                self.pending.remove(alias.as_str());
                if converging(alias) {
                    self.heads.remove(alias.as_str());
                }
                continue;
            }
            // A refresh already in flight (call-triggered or a previous
            // wake) makes this switch's convergence someone else's job —
            // EXCEPT a Warmup-only refresh: warmup converges text only and
            // never runs the drift check, so the pending wake must survive
            // it to converge the symbols afterwards.
            if indexing(alias) && !warmup_only(alias) {
                self.pending.remove(alias.as_str());
                continue;
            }
            let Some(content) = read_head_content(path) else {
                // Unknown is never a change: skip the cycle, keep the old
                // baseline (the phantom-flap rule).
                continue;
            };
            match self.heads.get_mut(alias.as_str()) {
                None => {
                    self.heads.insert(alias.clone(), content);
                }
                Some(prev) if *prev != content => {
                    let now = Instant::now();
                    let pending =
                        self.pending
                            .entry(alias.clone())
                            .or_insert_with(|| PendingWake {
                                first: now,
                                last: now,
                                candidate: WakeCandidate {
                                    alias: alias.clone(),
                                    old_head: prev.clone(),
                                    new_head: content.clone(),
                                },
                            });
                    // Later switches refresh the window and the reported
                    // range, but never restart the clock (first stays).
                    pending.last = now;
                    pending.candidate.new_head = content.clone();
                    *prev = content;
                }
                Some(_) => {}
            }
        }
    }

    /// Pending switches whose quiet window (`SCIP_CSHARP_DEBOUNCE_MS`)
    /// elapsed since the last move, or whose staleness cap
    /// (`SCIP_BRANCH_DEBOUNCE_MAX_MS`) expired — removed from the map, so
    /// each fires once.
    pub(crate) fn due_wakes(&mut self, now: Instant) -> Vec<WakeCandidate> {
        let due: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| branch_flush_due(true, Some(p.first), Some(p.last), now))
            .map(|(alias, _)| alias.clone())
            .collect();
        due.into_iter()
            .filter_map(|alias| self.pending.remove(&alias).map(|p| p.candidate))
            .collect()
    }
}

/// Spawn-free HEAD read: worktree-resolved HEAD path, whole-file content
/// (the ref line). `None` when the path is not a git checkout or the read
/// fails — unknown, never a change.
fn read_head_content(repo_path: &Path) -> Option<String> {
    if !repo_path.join(".git").exists() {
        return None;
    }
    let head_path = GitHeadWatcher::resolve_head_path(repo_path);
    std::fs::read_to_string(head_path).ok()
}

/// The wake action: the synthetic first query. Opens the repo through the
/// exact path a real call takes — the open's initial refresh (with the
/// cold-open parity fix) converges both indexes. The open path's own
/// single-flight and ColdOpen marker handle a call racing the wake; a
/// refresh already in flight makes this wake redundant, so it drops —
/// except behind a Warmup-only refresh (text only, no drift check): there
/// the open still converges the symbols warmup left behind.
pub(crate) fn fire_wake(state: &Arc<ServeState>, candidate: WakeCandidate) {
    if state.is_indexing(&candidate.alias) && !state.warmup_only_indexing(&candidate.alias) {
        return;
    }
    info!(
        "🔔 [{}] branch switch on unwatched repo ({} → {}) — waking indexes",
        candidate.alias,
        candidate.old_head.trim(),
        candidate.new_head.trim()
    );
    let st = Arc::clone(state);
    let alias = candidate.alias.clone();
    tokio::spawn(async move {
        if let Err(e) = st.get_or_open_stores(&alias, true).await {
            tracing::warn!("wake open for '{}' failed: {}", alias, e);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::SCIP_CSHARP_DEBOUNCE_MS;
    use crate::testing::EnvRestore;

    /// A minimal fake checkout: `<dir>/.git/HEAD` holding the given ref line.
    fn fake_repo(head: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), head).unwrap();
        dir
    }

    fn one_repo(alias: &str, path: &Path) -> Vec<(String, std::path::PathBuf)> {
        vec![(alias.to_string(), path.to_path_buf())]
    }

    #[test]
    fn first_sight_baselines_without_waking() {
        let repo = fake_repo("ref: refs/heads/main\n");
        let mut sweep = WakeSweep::new();
        let repos = one_repo("wt", repo.path());
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        assert!(sweep.pending.is_empty());
        assert_eq!(
            sweep.heads.get("wt").map(String::as_str),
            Some("ref: refs/heads/main\n")
        );
    }

    #[test]
    fn a_head_change_opens_the_window_and_later_switches_coalesce() {
        let repo = fake_repo("ref: refs/heads/a\n");
        let mut sweep = WakeSweep::new();
        let repos = one_repo("wt", repo.path());
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );

        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/b\n").unwrap();
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        let p = sweep.pending.get("wt").expect("pending wake");
        let first = p.first;
        assert_eq!(p.candidate.old_head, "ref: refs/heads/a\n");
        assert_eq!(p.candidate.new_head, "ref: refs/heads/b\n");

        // A second switch inside the window refreshes `last` and the
        // reported range but never restarts the clock.
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/c\n").unwrap();
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        let p = sweep.pending.get("wt").expect("still pending");
        assert_eq!(p.first, first, "first must stay");
        assert!(p.last >= first);
        assert_eq!(p.candidate.old_head, "ref: refs/heads/a\n");
        assert_eq!(p.candidate.new_head, "ref: refs/heads/c\n");
    }

    #[test]
    fn a_due_wake_fires_exactly_once() {
        let repo = fake_repo("ref: refs/heads/a\n");
        let mut sweep = WakeSweep::new();
        let repos = one_repo("wt", repo.path());
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/b\n").unwrap();
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );

        // Force the window into the past: the quiet window has elapsed.
        let p = sweep.pending.get_mut("wt").unwrap();
        p.first = Instant::now() - Duration::from_millis(SCIP_CSHARP_DEBOUNCE_MS + 1000);
        p.last = p.first;

        let now = Instant::now();
        let due = sweep.due_wakes(now);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].alias, "wt");
        assert_eq!(due[0].new_head, "ref: refs/heads/b\n");
        assert!(sweep.due_wakes(now).is_empty(), "each wake fires once");
    }

    #[test]
    fn an_unreadable_head_keeps_the_baseline_and_never_wakes() {
        let repo = fake_repo("ref: refs/heads/main\n");
        let mut sweep = WakeSweep::new();
        let repos = one_repo("wt", repo.path());
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );

        // The HEAD file vanishes (transient): unknown, never a change.
        std::fs::remove_file(repo.path().join(".git/HEAD")).unwrap();
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        assert!(sweep.pending.is_empty());
        assert_eq!(
            sweep.heads.get("wt").map(String::as_str),
            Some("ref: refs/heads/main\n")
        );

        // Back again with different content: a real change vs the kept
        // baseline — the window opens.
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/other\n").unwrap();
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        assert!(sweep.pending.contains_key("wt"));
    }

    #[test]
    fn watched_and_indexing_repos_drop_their_pending_wake() {
        let repo = fake_repo("ref: refs/heads/a\n");
        let mut sweep = WakeSweep::new();
        let repos = one_repo("wt", repo.path());
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/b\n").unwrap();
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        assert!(sweep.pending.contains_key("wt"));

        // A real call opened the repo first: its watcher owns convergence.
        sweep.sweep(&repos, &(|_| true), &(|_| false), &(|_| false), &(|_| true));
        assert!(sweep.pending.is_empty());

        // Reopen the window, then a call-triggered refresh starts.
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/c\n").unwrap();
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        assert!(sweep.pending.contains_key("wt"));
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| true),
            &(|_| false),
            &(|_| false),
        );
        assert!(sweep.pending.is_empty());
    }

    #[test]
    fn a_switch_inside_a_transient_readonly_window_still_wakes() {
        let repo = fake_repo("ref: refs/heads/a\n");
        let mut sweep = WakeSweep::new();
        let repos = one_repo("wt", repo.path());
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        // An external writer lock puts the serve in a transient Readonly
        // state; the switch happens entirely inside that window. Readonly
        // converges nothing, so the baseline must survive and the switch
        // must wake once the window lifts.
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/b\n").unwrap();
        sweep.sweep(
            &repos,
            &(|_| true),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        assert!(
            sweep.pending.contains_key("wt"),
            "a switch inside a Readonly window must still wake afterwards"
        );
    }

    #[test]
    fn a_warmup_only_refresh_keeps_the_pending_wake_alive() {
        let repo = fake_repo("ref: refs/heads/a\n");
        let mut sweep = WakeSweep::new();
        let repos = one_repo("wt", repo.path());
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/b\n").unwrap();
        // A Warmup marker is live (phase-1 startup refresh): text only, no
        // drift check — the pending wake must survive it.
        sweep.sweep(&repos, &(|_| false), &(|_| true), &(|_| true), &(|_| false));
        assert!(
            sweep.pending.contains_key("wt"),
            "a warmup-only refresh must not drop the pending wake"
        );
        // Once warmup ends, the wake still fires exactly once.
        let p = sweep.pending.get_mut("wt").unwrap();
        p.first = Instant::now() - Duration::from_millis(SCIP_CSHARP_DEBOUNCE_MS + 1000);
        p.last = p.first;
        assert_eq!(sweep.due_wakes(Instant::now()).len(), 1);
    }

    #[test]
    fn a_switch_during_a_watched_period_does_not_wake_after_eviction() {
        let repo = fake_repo("ref: refs/heads/a\n");
        let mut sweep = WakeSweep::new();
        let repos = one_repo("wt", repo.path());
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        // The switch happens while the repo is Write (its watcher converges);
        // the stale baseline must go with the skip, not survive it.
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/b\n").unwrap();
        sweep.sweep(&repos, &(|_| true), &(|_| false), &(|_| false), &(|_| true));
        // Later the repo goes idle again: first sight re-baselines — no
        // spurious wake for the already-converged switch.
        sweep.sweep(
            &repos,
            &(|_| false),
            &(|_| false),
            &(|_| false),
            &(|_| false),
        );
        assert!(sweep.pending.is_empty(), "no wake for a converged switch");
        assert_eq!(
            sweep.heads.get("wt").map(String::as_str),
            Some("ref: refs/heads/b\n")
        );
    }

    #[test]
    #[serial_test::serial]
    fn detect_skips_read_only_repos() {
        let repo = fake_repo("ref: refs/heads/a\n");
        let (_tmp, _repo_path, bare) = crate::serve::tests::state_with_repo("wakero");
        let state = std::sync::Arc::new(bare);
        let mut config = crate::db_discovery::repos::ReposConfig::default();
        config
            .repos
            .insert("wakero".to_string(), repo.path().to_path_buf());
        config.repo_read_only.insert("wakero".to_string(), true);
        let mut sweep = WakeSweep::new();
        sweep.detect(&config, &state);
        assert!(
            sweep.heads.is_empty() && sweep.pending.is_empty(),
            "a read-only repo is never swept"
        );

        // Without the flag the same repo IS swept (baseline on first sight).
        config.repo_read_only.clear();
        sweep.detect(&config, &state);
        assert_eq!(sweep.heads.len(), 1, "writable repos are swept");
    }

    #[test]
    #[serial_test::serial]
    fn wake_poll_interval_env_overrides() {
        let _g = EnvRestore::remove(&[WAKE_POLL_SECS_ENV]);
        assert_eq!(
            wake_poll_interval(),
            Duration::from_secs(WAKE_POLL_DEFAULT_SECS)
        );

        let _g = EnvRestore::set(&[(WAKE_POLL_SECS_ENV, "5")]);
        assert_eq!(wake_poll_interval(), Duration::from_secs(5));

        let _g = EnvRestore::set(&[(WAKE_POLL_SECS_ENV, "nope")]);
        assert_eq!(
            wake_poll_interval(),
            Duration::from_secs(WAKE_POLL_DEFAULT_SECS)
        );

        let _g = EnvRestore::set(&[(WAKE_POLL_SECS_ENV, "0")]);
        assert_eq!(
            wake_poll_interval(),
            Duration::from_secs(WAKE_POLL_DEFAULT_SECS)
        );
    }

    #[test]
    #[serial_test::serial]
    fn wake_enabled_kill_switch() {
        let _g = EnvRestore::remove(&[WAKE_ENABLED_ENV]);
        assert!(wake_enabled());

        let _g = EnvRestore::set(&[(WAKE_ENABLED_ENV, "0")]);
        assert!(!wake_enabled());

        let _g = EnvRestore::set(&[(WAKE_ENABLED_ENV, "false")]);
        assert!(!wake_enabled());

        let _g = EnvRestore::set(&[(WAKE_ENABLED_ENV, "1")]);
        assert!(wake_enabled());
    }
}
