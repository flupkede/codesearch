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
use std::time::Duration;

use crate::constants::{WAKE_ENABLED_ENV, WAKE_POLL_DEFAULT_SECS, WAKE_POLL_SECS_ENV};
use crate::db_discovery::repos::ReposConfig;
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

/// Per-sweep state: the last seen HEAD content per alias. Task-local by
/// design — only the sweep loop reads it, and a serve restart re-baselines
/// (the first pass after startup never wakes).
#[derive(Default)]
pub(crate) struct WakeSweep {
    heads: HashMap<String, String>,
}

impl WakeSweep {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// One detection pass over the registered repos. First sight of an
    /// alias baselines it without waking. Returns the switches detected
    /// this pass.
    pub(crate) fn detect(
        &mut self,
        config: &ReposConfig,
        state: &Arc<ServeState>,
    ) -> Vec<WakeCandidate> {
        let mut wakes = Vec::new();
        for (alias, path) in &config.repos {
            // Repos with their own watcher own their refresh cadence;
            // Readonly/Conflicted are other processes' business.
            let watched = match state.repos.get(alias.as_str()) {
                Some(entry) => matches!(
                    entry.value(),
                    RepoState::Write { .. } | RepoState::Readonly { .. } | RepoState::Conflicted
                ),
                None => false,
            };
            if watched {
                continue;
            }
            // A refresh already in flight (call-triggered or a previous
            // wake) makes this switch's convergence someone else's job.
            if state.is_indexing(alias) {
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
                    wakes.push(WakeCandidate {
                        alias: alias.clone(),
                        old_head: prev.clone(),
                        new_head: content.clone(),
                    });
                    *prev = content;
                }
                Some(_) => {}
            }
        }
        wakes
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
