use anyhow::{anyhow, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{
    new_debouncer_opt, Config as DebouncerConfig, DebounceEventResult, Debouncer, NoCache,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

use crate::cache::normalize_path;
use crate::constants::{
    global_codesearchignore_path, ALWAYS_EXCLUDED, ALWAYS_SKIP_EXTENSIONS,
    ALWAYS_SKIP_FILENAME_SUFFIXES,
};
use crate::file::Language;

/// Normalize a path from notify events to a consistent format.
/// Strips UNC prefix (`\\?\`) and converts backslashes to forward slashes
/// so paths match the format used by FileMetaStore and VectorStore.
fn normalize_event_path(path: &Path) -> PathBuf {
    PathBuf::from(normalize_path(path))
}

/// Test-only watcher over an isolated HOME, so the developer's real global
/// `.codesearchignore` cannot leak into gate assertions. Shared with the
/// index-manager tests (the requeue gate is asserted through the same
/// `is_watchable` a Create event passes).
#[cfg(test)]
pub(crate) fn watcher_with_isolated_home(root: PathBuf) -> FileWatcher {
    let scratch = tempfile::tempdir().unwrap();
    let bare_home = scratch.path().join("bare-home");
    let cs_home = scratch.path().join("cs-home");
    std::fs::create_dir_all(&bare_home).unwrap();
    std::fs::create_dir_all(&cs_home).unwrap();
    let _guard = crate::testing::EnvRestore::set(&[
        (
            crate::constants::CODESEARCH_HOME_ENV,
            cs_home.to_str().unwrap(),
        ),
        ("HOME", bare_home.to_str().unwrap()),
        ("USERPROFILE", bare_home.to_str().unwrap()),
    ]);
    FileWatcher::new(root)
}

/// Change information from git HEAD file.
///
/// Contains both the old and new HEAD content and resolved commit hashes when
/// a branch switch or branch tip move is detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadChange {
    /// Previous HEAD content (e.g., "ref: refs/heads/main\n")
    pub old_head: String,
    /// New HEAD content (e.g., "ref: refs/heads/feature\n")
    pub new_head: String,
    /// Previous resolved commit hash, if it could be determined.
    pub old_commit: Option<String>,
    /// New resolved commit hash, if it could be determined.
    pub new_commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedHeadState {
    head_content: String,
    resolved_commit: Option<String>,
}

/// Types of file system events we care about
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // Renamed variant reserved for future rename detection
pub enum FileEvent {
    /// File was created or modified
    Modified(PathBuf),
    /// File was deleted
    Deleted(PathBuf),
    /// File was renamed (from, to)
    Renamed(PathBuf, PathBuf),
}

/// One parent-directory `.gitignore` matcher. `root_rel` is the
/// registered root relative to that parent dir, so a candidate built as
/// `root_rel + <path-relative-to-root>` is expressed relative to the
/// matcher's own directory — anchored patterns (`/build/`) keep the
/// meaning git gives them in the file that owns them.
struct ParentIgnore {
    root_rel: PathBuf,
    gi: Gitignore,
}

/// File watcher for incremental indexing
///
/// Uses notify-debouncer-full for efficient debounced file watching.
/// Improvements over osgrep:
/// 1. Native Rust implementation (faster than Node.js chokidar)
/// 2. Built-in debouncing (configurable)
/// 3. Batched events for efficient processing
pub struct FileWatcher {
    root: PathBuf,
    debouncer: Option<Debouncer<RecommendedWatcher, NoCache>>,
    receiver: Option<Receiver<DebounceEventResult>>,
    /// Compiled .gitignore matcher for the repo root (None if no .gitignore found).
    gitignore: Option<Gitignore>,
    /// Parent-directory `.gitignore` matchers, topmost first (walker
    /// `parents(true)` parity for a registered subdirectory of a repo).
    parent_gitignores: Vec<ParentIgnore>,
    /// Whitelist matcher (.codesearchinclude); None = no whitelist active.
    include_matcher: Option<Gitignore>,
    /// Registered roots strictly inside `root` (see `nested_registered_roots`):
    /// their subtrees belong to those repos' own indexes, so events under them
    /// never enter this watcher's queues (mirror of longest-root-wins routing).
    nested_roots: Vec<PathBuf>,
    /// Test-only: when set, `start` spins (50ms slices, 10s cap) until the
    /// flag flips, so tests can pin the cancellable-start behavior (todo
    /// #330) without leaving a sleeping thread for the runtime to wait on.
    #[cfg(test)]
    start_delay: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl FileWatcher {
    /// Create a new file watcher for the given root directory
    pub fn new(root: PathBuf) -> Self {
        let gitignore = Self::build_gitignore(&root);
        let parent_gitignores = Self::build_parent_gitignores(&root);
        let include_matcher = crate::file::build_include_matcher(&root);
        Self {
            root,
            debouncer: None,
            receiver: None,
            gitignore,
            parent_gitignores,
            include_matcher,
            nested_roots: Vec::new(),
            #[cfg(test)]
            start_delay: None,
        }
    }

    /// Gate events under the given registered roots (see
    /// `nested_registered_roots`): the child repo's own watcher owns that
    /// subtree.
    pub fn with_nested_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.nested_roots = roots;
        self
    }

    /// Test-only readback of the nested-root exclusion set, so wiring tests
    /// can assert what the constructor actually passed (the gate itself is
    /// pinned by the injected-roots tests below).
    #[cfg(test)]
    pub(crate) fn nested_roots_for_tests(&self) -> &[PathBuf] {
        &self.nested_roots
    }

    /// Test-only hook: make `start` block until the flag flips, so tests can
    /// pin the cancellable-start behavior (todo #330).
    #[cfg(test)]
    pub(crate) fn set_start_delay_for_tests(
        &mut self,
        release: Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.start_delay = Some(release);
    }

    /// Resolve the actual `.git` directory for a repo root.
    ///
    /// For regular repos, `.git` is a directory and we return `root/.git`.
    /// For git worktrees, `.git` is a file containing `gitdir: <path>`,
    /// so we parse and resolve that path.
    fn resolve_git_dir(root: &Path) -> PathBuf {
        let dot_git = root.join(".git");
        if dot_git.is_dir() {
            return dot_git;
        }
        // Worktree: .git is a file with "gitdir: <path>" on the first line
        if dot_git.is_file() {
            if let Ok(content) = std::fs::read_to_string(&dot_git) {
                if let Some(line) = content.lines().next() {
                    if let Some(path_str) = line.strip_prefix("gitdir: ") {
                        let resolved = root.join(path_str.trim());
                        // Normalize the path
                        if resolved.exists() {
                            return resolved;
                        }
                    }
                }
            }
        }
        // Fallback: return the default path even if it doesn't exist
        dot_git
    }

    /// Build a `Gitignore` matcher from the repo root's `.gitignore`,
    /// `.git/info/exclude`, repo-local `.codesearchignore`, and the global
    /// `~/.codesearch/.codesearchignore`. Returns `None` if no file exists.
    fn build_gitignore(root: &Path) -> Option<Gitignore> {
        let mut builder = GitignoreBuilder::new(root);

        let mut added_any = false;

        // Add global ~/.codesearch/.codesearchignore (lowest precedence)
        if let Some(global_path) = global_codesearchignore_path() {
            if global_path.exists() {
                if let Some(e) = builder.add(&global_path) {
                    tracing::debug!("Failed to add global codesearchignore: {}", e);
                } else {
                    tracing::debug!("Loaded global codesearchignore: {}", global_path.display());
                    added_any = true;
                }
            }
        }

        // Add .git/info/exclude if present (resolves worktree .git files)
        let git_dir = Self::resolve_git_dir(root);
        let exclude_path = git_dir.join("info").join("exclude");
        if exclude_path.exists() {
            if let Some(e) = builder.add(&exclude_path) {
                tracing::debug!("Failed to add .git/info/exclude: {}", e);
            } else {
                added_any = true;
            }
        }

        // Add .gitignore if present
        let gitignore_path = root.join(".gitignore");
        if gitignore_path.exists() {
            if let Some(e) = builder.add(&gitignore_path) {
                tracing::debug!("Failed to add .gitignore: {}", e);
            } else {
                added_any = true;
            }
        }

        // Add repo-local .codesearchignore if present (highest precedence)
        let codesearchignore_path = root.join(".codesearchignore");
        if codesearchignore_path.exists() {
            if let Some(e) = builder.add(&codesearchignore_path) {
                tracing::debug!("Failed to add .codesearchignore: {}", e);
            } else {
                tracing::debug!("Loaded .codesearchignore for {}", root.display());
                added_any = true;
            }
        }

        if !added_any {
            return None;
        }

        match builder.build() {
            Ok(gi) => {
                tracing::debug!("Loaded ignore rules for {}", root.display());
                Some(gi)
            }
            Err(e) => {
                tracing::debug!("Failed to build gitignore matcher: {}", e);
                None
            }
        }
    }

    /// Parent-directory `.gitignore` matchers for a registered
    /// subdirectory of a git repo, topmost file first — walker
    /// `parents(true)` parity: the walker applies the repo's rules to a
    /// registered subdirectory, so the watcher must too (a blanket
    /// hidden-dir rule at the repo root gates a tool subdir's `.tmp/`
    /// that the tool dir's own files never mention). Each matcher is
    /// built with `Gitignore::new`, which anchors at the file's own
    /// directory, so a rooted pattern like `/build/` means
    /// `<that directory>/build/` exactly as git reads it. Empty when the
    /// registered root is the git root itself or sits outside a repo —
    /// the walker's `require_git(true)` default applies git rules only
    /// inside a repository.
    fn build_parent_gitignores(root: &Path) -> Vec<ParentIgnore> {
        let mut dirs = Vec::new();
        let mut found_git_root = false;
        let mut dir = root.parent();
        while let Some(d) = dir {
            if d.join(".gitignore").exists() {
                dirs.push(d.to_path_buf());
            }
            if d.join(".git").exists() {
                found_git_root = true;
                break;
            }
            dir = d.parent();
        }
        // Git rules apply only inside a repository (the walker's
        // `require_git(true)` default): without a git root above the
        // registered root, parent .gitignore files are not rules at all.
        if !found_git_root {
            return Vec::new();
        }
        // `dirs` is nearest-first (walk order); git evaluates shallower
        // files first with last-match-wins, so emit topmost-first.
        let mut out = Vec::new();
        for d in dirs.iter().rev() {
            let (gi, err) = Gitignore::new(d.join(".gitignore"));
            if let Some(e) = err {
                tracing::debug!("Failed to load parent .gitignore {}: {}", d.display(), e);
                continue;
            }
            let root_rel = root.strip_prefix(d).unwrap_or(Path::new("")).to_path_buf();
            out.push(ParentIgnore { root_rel, gi });
        }
        out
    }

    /// Whitelist verdict for one path: included when the path itself or an
    /// ancestor matches an include rule (last match along the component
    /// chain wins, so a `!` rule inside the include file un-includes).
    /// Delegates to the shared walker helper so both gates cannot drift.
    fn is_included(&self, path: &Path) -> bool {
        let Some(ref inc) = self.include_matcher else {
            return true; // no include list = everything is included
        };
        crate::file::is_included(inc, &self.root, path)
    }

    /// Start watching for file changes
    pub fn start(&mut self, debounce_ms: u64) -> Result<()> {
        #[cfg(test)]
        if let Some(release) = &self.start_delay {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !release.load(std::sync::atomic::Ordering::Relaxed)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }

        let (tx, rx) = channel();

        // NoCache: the default FileIdMap cache walks the whole watched tree with
        // follow_links on every registration — uncancellable, ignores the ignore
        // rules, and wedges start for minutes on junction-heavy trees (todo #330).
        // Rename stitching is not needed: the FSW pipeline handles remove+create.
        let debouncer = new_debouncer_opt(
            DebouncerConfig::default().with_timeout(Duration::from_millis(debounce_ms)),
            tx,
            NoCache,
        )
        .map_err(|e| anyhow!("Failed to create file watcher: {}", e))?;

        self.receiver = Some(rx);
        self.debouncer = Some(debouncer);

        if let Some(ref mut debouncer) = self.debouncer {
            debouncer
                .watch(&self.root, RecursiveMode::Recursive)
                .map_err(|e| anyhow!("Failed to watch directory: {}", e))?;
        }

        Ok(())
    }

    /// Check if the watcher is currently started (collecting events)
    pub fn is_started(&self) -> bool {
        self.debouncer.is_some()
    }

    /// Stop watching
    pub fn stop(&mut self) {
        if let Some(ref mut debouncer) = self.debouncer {
            let _ = debouncer.unwatch(&self.root);
        }
        self.debouncer = None;
        self.receiver = None;
    }

    /// Check if a path is in an ignored directory (.git, node_modules, etc.)
    /// Uses the shared ALWAYS_EXCLUDED constant so FSW and FileWalker agree.
    fn is_in_ignored_dir(&self, path: &Path) -> bool {
        for component in path.components() {
            if let Some(name) = component.as_os_str().to_str() {
                if ALWAYS_EXCLUDED.contains(&name) {
                    return true;
                }
            }
        }
        false
    }

    /// Check if a path lies under a nested registered repo's root: the
    /// child's own watcher owns that subtree, so the parent must neither
    /// index nor remove it (mirror of longest-root-wins query routing).
    /// Event paths and the roots are both normalized, so the
    /// component-boundary containment test is exact.
    fn is_in_nested_root(&self, path: &Path) -> bool {
        !self.nested_roots.is_empty()
            && self
                .nested_roots
                .iter()
                .any(|r| crate::file::path_contains(path, r))
    }

    /// Check if a path is matched by .gitignore rules (relative to repo root).
    /// Uses `is_dir=true` so directory patterns like `obj/` match files inside them.
    fn is_gitignored(&self, path: &Path) -> bool {
        if self.gitignore.is_none() && self.parent_gitignores.is_empty() {
            return false;
        }
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        // Check each ancestor component with is_dir=true so that
        // directory-only patterns (e.g. `obj/`) correctly exclude
        // files nested inside those directories. Every matcher votes
        // on the component expressed relative to its own directory;
        // git's evaluation order — shallower files first, nearer files
        // last — makes the LAST non-None verdict win, so a nearer file's
        // whitelist overrides a shallower ignore.
        let mut current = PathBuf::new();
        for component in relative.components() {
            current.push(component);
            let mut ignored = false;
            for pi in &self.parent_gitignores {
                let mut cand = pi.root_rel.clone();
                cand.push(&current);
                match pi.gi.matched(&cand, true) {
                    ignore::Match::Ignore(_) => ignored = true,
                    ignore::Match::Whitelist(_) => ignored = false,
                    ignore::Match::None => {}
                }
            }
            if let Some(ref gi) = self.gitignore {
                match gi.matched(&current, true) {
                    ignore::Match::Ignore(_) => ignored = true,
                    ignore::Match::Whitelist(_) => ignored = false,
                    ignore::Match::None => {}
                }
            }
            if ignored {
                return true;
            }
        }
        false
    }

    /// Check if a path should be watched.
    /// Uses the same logic as FileWalker so FSW and index agree on what is indexable:
    /// - Not in an ignored directory (ALWAYS_EXCLUDED)
    /// - Not matched by .gitignore rules
    /// - Not a skip extension (ALWAYS_SKIP_EXTENSIONS)
    /// - Not a skip filename suffix (ALWAYS_SKIP_FILENAME_SUFFIXES)
    /// - Not 0 bytes
    /// - Language is indexable (Language::from_path)
    pub(crate) fn is_watchable(&self, path: &Path) -> bool {
        if self.is_in_ignored_dir(path) {
            return false;
        }

        // Check .gitignore rules (relative to repo root)
        if self.is_gitignored(path) {
            return false;
        }

        // Whitelist gate: with an active include list, a file no include
        // rule covers is not watchable (never indexed incrementally). Runs
        // AFTER the ignore machinery — an include can never resurrect an
        // ignored file.
        if !self.is_included(path) {
            return false;
        }

        // Skip hardcoded extensions (e.g. .tmp, .map, .lock)
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let ext_lower = ext.to_lowercase();
            if ALWAYS_SKIP_EXTENSIONS.contains(&ext_lower.as_str()) {
                return false;
            }
        }

        // Skip hardcoded filename suffixes (e.g. .min.js, .d.ts, .designer.cs)
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let lower = name.to_lowercase();
            if ALWAYS_SKIP_FILENAME_SUFFIXES
                .iter()
                .any(|&s| lower.ends_with(s))
            {
                return false;
            }
        }

        // C# restore inputs (Directory.Packages.props etc.) are not an
        // indexable language, but the watcher must still see them: a change
        // invalidates NuGet restore state for the whole solution and drives
        // a full C# symbol rebuild (issue #225). Checked before the
        // 0-byte/language gates — an empty NuGet.config is a meaningful
        // restore input too.
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if crate::constants::CSHARP_RESTORE_INPUT_FILES
                .iter()
                .any(|f| name.eq_ignore_ascii_case(f))
            {
                return true;
            }
        }

        // Skip 0-byte files (empty build artifacts)
        if path.metadata().map(|m| m.len() == 0).unwrap_or(false) {
            return false;
        }

        // Language must be indexable
        Language::from_path(path).is_indexable()
    }

    /// Poll for file events (non-blocking)
    /// Returns a batch of deduplicated events
    pub fn poll_events(&self) -> Vec<FileEvent> {
        let Some(ref receiver) = self.receiver else {
            return vec![];
        };

        let mut events = Vec::new();
        let mut seen_paths = HashSet::new();

        // Drain all available events
        while let Ok(result) = receiver.try_recv() {
            match result {
                Ok(debounced_events) => {
                    for event in debounced_events {
                        for raw_path in &event.paths {
                            // Normalize path: strip UNC prefix, convert backslashes
                            let path = normalize_event_path(raw_path);

                            // Skip ignored directories, nested registered
                            // repos' subtrees and duplicates
                            if self.is_in_ignored_dir(&path)
                                || self.is_in_nested_root(&path)
                                || seen_paths.contains(&path)
                            {
                                continue;
                            }
                            seen_paths.insert(path.clone());

                            // Convert to our event type
                            use notify::EventKind;
                            match event.kind {
                                EventKind::Create(_) | EventKind::Modify(_)
                                    if self.is_watchable(&path) && raw_path.exists() =>
                                {
                                    events.push(FileEvent::Modified(path));
                                }
                                EventKind::Remove(_) => {
                                    // For removals, don't filter by extension - directory
                                    // deletions on Windows may only report the directory
                                    // path (no file extension), not individual files
                                    events.push(FileEvent::Deleted(path));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Err(errors) => {
                    for error in errors {
                        tracing::warn!("File watch error: {:?}", error);
                    }
                }
            }
        }

        events
    }

    /// Block and wait for events (with timeout)
    #[allow(dead_code)]
    pub fn wait_for_events(&self, timeout: Duration) -> Vec<FileEvent> {
        let Some(ref receiver) = self.receiver else {
            return vec![];
        };

        let mut events = Vec::new();
        let mut seen_paths = HashSet::new();

        // Wait for first event
        match receiver.recv_timeout(timeout) {
            Ok(result) => {
                self.process_debounce_result(result, &mut events, &mut seen_paths);
            }
            Err(_) => return events, // Timeout or disconnected
        }

        // Drain any additional events that came in
        while let Ok(result) = receiver.try_recv() {
            self.process_debounce_result(result, &mut events, &mut seen_paths);
        }

        events
    }

    fn process_debounce_result(
        &self,
        result: DebounceEventResult,
        events: &mut Vec<FileEvent>,
        seen_paths: &mut HashSet<PathBuf>,
    ) {
        match result {
            Ok(debounced_events) => {
                for event in debounced_events {
                    for raw_path in &event.paths {
                        // Normalize path: strip UNC prefix, convert backslashes
                        let path = normalize_event_path(raw_path);

                        // Skip ignored directories, nested registered
                        // repos' subtrees and duplicates
                        if self.is_in_ignored_dir(&path)
                            || self.is_in_nested_root(&path)
                            || self.is_gitignored(&path)
                            || seen_paths.contains(&path)
                        {
                            continue;
                        }
                        seen_paths.insert(path.clone());

                        use notify::EventKind;
                        match event.kind {
                            EventKind::Create(_) | EventKind::Modify(_)
                                if self.is_watchable(&path) && raw_path.exists() =>
                            {
                                events.push(FileEvent::Modified(path));
                            }
                            EventKind::Remove(_) => {
                                // For removals, don't filter by extension - directory
                                // deletions on Windows may only report the directory
                                // path (no file extension), not individual files
                                events.push(FileEvent::Deleted(path));
                            }
                            _ => {}
                        }
                    }
                }
            }
            Err(errors) => {
                for error in errors {
                    tracing::warn!("File watch error: {:?}", error);
                }
            }
        }
    }
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Git HEAD watcher for detecting branch changes.
///
/// Resolves the `.git/HEAD` path once at construction (including worktree indirection),
/// then polls cheaply by reading a single file and comparing content.
#[derive(Clone)]
pub struct GitHeadWatcher {
    /// Git repository root used to resolve `git rev-parse HEAD`.
    git_root: PathBuf,
    /// Resolved path to the HEAD file (e.g. /repo/.git/HEAD or worktree target)
    head_path: PathBuf,
    /// Cached last HEAD state for change detection (thread-safe)
    last_head_state: Arc<Mutex<Option<CachedHeadState>>>,
}

/// Outcome of comparing a freshly read HEAD state against the cached one.
#[derive(Debug, PartialEq)]
enum HeadVerdict {
    NoChange,
    /// Adopt the new state without reporting — nothing in the tree changed,
    /// only the reliability of our view of it.
    Adopt,
    Report(HeadChange),
}

/// Pure core of [`GitHeadWatcher::check`], extracted so the resolution-failure
/// matrix is unit-testable without spawning git.
///
/// A failed commit resolution is "unknown", never "changed": `None` flapping
/// against a cached `Some` under transient git failures (spawn exhaustion,
/// lock contention while a runner hammers the same repository) reported a
/// phantom HEAD change on every other poll, and each report triggered a full
/// incremental refresh — a 40-minute storm during which the text index never
/// converged and searches silently served pre-refresh content. Only a resolved
/// commit moving, or a HEAD-content change (which is a real signal even while
/// resolution fails), is reportable.
fn classify_head_change(prev: &CachedHeadState, current: &CachedHeadState) -> HeadVerdict {
    if prev.head_content != current.head_content {
        return HeadVerdict::Report(HeadChange {
            old_head: prev.head_content.clone(),
            new_head: current.head_content.clone(),
            old_commit: prev.resolved_commit.clone(),
            new_commit: current.resolved_commit.clone(),
        });
    }
    match (&prev.resolved_commit, &current.resolved_commit) {
        // Resolution unavailable now: keep the cached state as-is. Dropping a
        // cached `Some` to `None` here would make the next successful
        // resolution look like a change.
        (_, None) => HeadVerdict::NoChange,
        // First successful resolution for this HEAD content: adopt silently.
        (None, Some(_)) => HeadVerdict::Adopt,
        (Some(prev_commit), Some(cur_commit)) => {
            if prev_commit == cur_commit {
                HeadVerdict::NoChange
            } else {
                HeadVerdict::Report(HeadChange {
                    old_head: prev.head_content.clone(),
                    new_head: current.head_content.clone(),
                    old_commit: prev.resolved_commit.clone(),
                    new_commit: current.resolved_commit.clone(),
                })
            }
        }
    }
}

impl GitHeadWatcher {
    /// Create a new Git HEAD watcher.
    ///
    /// Resolves the actual HEAD file path at construction time, handling
    /// git worktrees where `.git` is a file containing `gitdir: ...`.
    ///
    /// # Arguments
    /// * `git_root` - Path to the git repository root directory
    pub fn new(git_root: PathBuf) -> Self {
        let head_path = Self::resolve_head_path(&git_root);
        tracing::debug!("👀 Git HEAD watcher: {}", head_path.display());
        Self {
            git_root,
            head_path,
            last_head_state: Arc::new(Mutex::new(None)),
        }
    }

    /// Resolve the actual HEAD file path, handling worktrees.
    pub(crate) fn resolve_head_path(git_root: &Path) -> PathBuf {
        let git_entry = git_root.join(".git");

        if git_entry.is_file() {
            // Git worktree: .git is a file containing "gitdir: ..."
            if let Ok(content) = std::fs::read_to_string(&git_entry) {
                if let Some(first_line) = content.lines().next() {
                    let gitdir_str = first_line
                        .strip_prefix("gitdir: ")
                        .unwrap_or(first_line)
                        .trim();
                    let resolved = PathBuf::from(gitdir_str);
                    let resolved = if resolved.is_relative() {
                        git_root.join(&resolved)
                    } else {
                        resolved
                    };
                    return resolved.join("HEAD");
                }
            }
        }

        // Normal git repository
        git_entry.join("HEAD")
    }

    /// Check if the HEAD file has changed since the last check.
    ///
    /// This is called every ~100ms from the event loop, so it must be cheap.
    /// Only reads a single small file and compares a string.
    ///
    /// Returns:
    /// - `Ok(Some(HeadChange))` when a branch switch is detected
    /// - `Ok(None)` when HEAD is unchanged or on first check
    /// - `Err` if the HEAD file cannot be read
    pub async fn check(&self) -> Result<Option<HeadChange>> {
        let current_content = tokio::fs::read_to_string(&self.head_path)
            .await
            .map_err(|e| {
                anyhow!(
                    "Failed to read HEAD file {}: {}",
                    self.head_path.display(),
                    e
                )
            })?;

        let current_commit = self.get_current_commit_hash();
        let current_state = CachedHeadState {
            head_content: current_content.clone(),
            resolved_commit: current_commit.clone(),
        };

        let mut last = self.last_head_state.lock().await;

        let result = match &*last {
            Some(prev) => classify_head_change(prev, &current_state),
            None => {
                // First check — initialize, report no change
                *last = Some(current_state);
                return Ok(None);
            }
        };

        match result {
            HeadVerdict::Report(change) => {
                tracing::info!(
                    "🔀 Git HEAD changed (branch switch, HEAD moved, or commit advanced)"
                );
                *last = Some(current_state);
                Ok(Some(change))
            }
            HeadVerdict::Adopt => {
                // Resolution succeeded where the cache holds `None` with the
                // same HEAD content: the tree did not change, only our view
                // of it improved. Adopt without reporting.
                *last = Some(current_state);
                Ok(None)
            }
            HeadVerdict::NoChange => Ok(None),
        }
    }

    /// Resolve the current commit hash for HEAD.
    ///
    /// Returns `None` when git is unavailable or the repo state cannot be
    /// resolved. HEAD content changes are still detected independently.
    fn get_current_commit_hash(&self) -> Option<String> {
        // `git` is spawned on every poll. On Windows/msys (and Unix under heavy
        // parallel load) the OS can transiently refuse to fork the subprocess
        // (EAGAIN / "Resource temporarily unavailable"). Treating that transient
        // spawn failure as "no commit" would spuriously report a HEAD change with
        // a `None` commit hash. Retry a few times with a short backoff on spawn
        // failure; a definitive `NotFound` (git not installed) gives up
        // immediately, and an `Ok` result (success or not-a-repo) is a real
        // answer that is not retried.
        const MAX_ATTEMPTS: u32 = 5;
        let mut output = None;
        for attempt in 0..MAX_ATTEMPTS {
            match Command::new("git")
                .current_dir(&self.git_root)
                .args(["rev-parse", "HEAD"])
                .output()
            {
                Ok(o) => {
                    output = Some(Ok(o));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    output = Some(Err(e));
                    break;
                }
                Err(e) => {
                    if attempt + 1 < MAX_ATTEMPTS {
                        std::thread::sleep(std::time::Duration::from_millis(
                            20 * (attempt as u64 + 1),
                        ));
                    } else {
                        output = Some(Err(e));
                    }
                }
            }
        }
        let output = output.expect("retry loop always records an outcome");

        match output {
            Ok(output) if output.status.success() => {
                let hash = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if hash.is_empty() {
                    None
                } else {
                    Some(hash)
                }
            }
            Ok(output) => {
                tracing::debug!(
                    "Failed to resolve HEAD commit hash in {}: {}",
                    self.git_root.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                None
            }
            Err(e) => {
                tracing::debug!(
                    "Failed to execute git rev-parse in {}: {}",
                    self.git_root.display(),
                    e
                );
                None
            }
        }
    }

    /// Get the current HEAD reference (branch name or commit hash).
    #[allow(dead_code)]
    pub fn get_current_head(&self) -> Result<String> {
        let content = std::fs::read_to_string(&self.head_path)
            .map_err(|e| anyhow!("Failed to read HEAD file: {}", e))?;
        Ok(content.trim().to_string())
    }
}

#[cfg(test)]
mod tests {

    #[test]
    #[serial]
    fn include_list_gates_the_watcher() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("keep.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.path().join("drop.py"), "print(1)").unwrap();
        std::fs::write(dir.path().join(".codesearchinclude"), "*.rs\n").unwrap();

        let watcher = watcher_with_isolated_home(dir.path().to_path_buf());
        assert!(
            watcher.is_watchable(&dir.path().join("keep.rs")),
            "whitelisted file must be watchable"
        );
        assert!(
            !watcher.is_watchable(&dir.path().join("drop.py")),
            "file outside the include list must not be watchable"
        );

        // Absent include list: everything the ignore rules allow.
        let dir2 = tempfile::TempDir::new().unwrap();
        std::fs::write(dir2.path().join("drop.py"), "print(1)").unwrap();
        let watcher2 = watcher_with_isolated_home(dir2.path().to_path_buf());
        assert!(
            watcher2.is_watchable(&dir2.path().join("drop.py")),
            "no include list = historical behavior"
        );
    }
    use super::*;
    use serial_test::serial;
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    fn run_git(cwd: &Path, args: &[&str]) -> anyhow::Result<()> {
        // Retry on transient spawn failure (fork exhaustion under parallel test
        // load on Windows/msys); only a genuine missing-git binary is fatal.
        const MAX_ATTEMPTS: u64 = 5;
        let mut output = None;
        for attempt in 0..MAX_ATTEMPTS {
            // Scrubbed of hook-context env: the pre-push QC gate runs with
            // GIT_DIR exported, and an unscrubbed fixture git then targets
            // the OUTER repository instead of the temp fixture.
            match crate::db_discovery::repos::test_support::scrub_hook_git_env(&mut Command::new(
                "git",
            ))
            .args(args)
            .current_dir(cwd)
            .output()
            {
                Ok(o) => {
                    output = Some(o);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(anyhow!("git not available in test env: {e}"));
                }
                Err(e) if attempt + 1 == MAX_ATTEMPTS => {
                    return Err(anyhow!("git spawn failed after retries: {e}"));
                }
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
                }
            }
        }
        let output = output.expect("retry loop returns or records output");

        if !output.status.success() {
            return Err(anyhow!(
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        Ok(())
    }

    /// Build a `FileWatcher` with the home directory AND `CODESEARCH_HOME`
    /// pointed at empty temporary directories, so the developer's real global
    /// `.codesearchignore` (from either root) cannot leak into the assertions.
    /// CI has no such file, which is why the ambient dependency went unnoticed.
    use super::watcher_with_isolated_home;

    #[test]
    #[serial]
    fn test_is_watchable() {
        let watcher = watcher_with_isolated_home(PathBuf::from("/tmp"));

        // Should NOT watch (ignored dirs)
        assert!(!watcher.is_watchable(Path::new("/tmp/.git/config")));
        assert!(!watcher.is_watchable(Path::new("/tmp/node_modules/foo/index.js")));
        assert!(!watcher.is_watchable(Path::new("/tmp/target/debug/main")));
        assert!(!watcher.is_watchable(Path::new("/tmp/.codesearch.db/data")));

        // Should NOT watch (non-indexable extensions)
        assert!(!watcher.is_watchable(Path::new("/tmp/Cargo.lock")));
        assert!(!watcher.is_watchable(Path::new("/tmp/debug.log")));
        assert!(!watcher.is_watchable(Path::new("/tmp/image.png")));
        assert!(!watcher.is_watchable(Path::new("/tmp/data.bin")));

        // Should NOT watch (dependency lock files — name-based, covers names
        // whose extension alone is indexable like .yaml/.json/.lockb)
        assert!(!watcher.is_watchable(Path::new("/tmp/pnpm-lock.yaml")));
        assert!(!watcher.is_watchable(Path::new("/tmp/package-lock.json")));
        assert!(!watcher.is_watchable(Path::new("/tmp/npm-shrinkwrap.json")));
        assert!(!watcher.is_watchable(Path::new("/tmp/bun.lockb")));

        // SHOULD watch (code files)
        assert!(watcher.is_watchable(Path::new("/tmp/src/main.rs")));
        assert!(watcher.is_watchable(Path::new("/tmp/src/lib.ts")));
        assert!(watcher.is_watchable(Path::new("/tmp/Program.cs")));
        assert!(watcher.is_watchable(Path::new("/tmp/app.py")));

        // SHOULD watch (config files)
        assert!(watcher.is_watchable(Path::new("/tmp/config.json")));
        assert!(watcher.is_watchable(Path::new("/tmp/settings.yaml")));
        assert!(watcher.is_watchable(Path::new("/tmp/Cargo.toml")));
        assert!(watcher.is_watchable(Path::new("/tmp/appsettings.xml")));

        // SHOULD watch (special files)
        assert!(watcher.is_watchable(Path::new("/tmp/Dockerfile")));
        assert!(watcher.is_watchable(Path::new("/tmp/Makefile")));
    }

    /// The restore-input admission gate: an EMPTY NuGet.config is a
    /// meaningful restore input, so the name gate must sit BEFORE the
    /// 0-byte skip — and .props is not an indexable language, so without the
    /// gate the file would never reach the full-rebuild flush at all.
    #[test]
    #[serial]
    fn restore_inputs_are_watchable_even_empty_and_lookalikes_are_not() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::write(root.join("NuGet.config"), "").unwrap();
        fs::write(root.join("Directory.Packages.props.bak"), "x").unwrap();

        let watcher = watcher_with_isolated_home(root.to_path_buf());

        assert!(
            watcher.is_watchable(&root.join("NuGet.config")),
            "an empty nuget.config must stay watchable: the restore-input gate precedes the 0-byte skip"
        );
        assert!(
            watcher.is_watchable(&root.join("Directory.Packages.props")),
            ".props is not indexable — only the restore-input gate admits it"
        );
        assert!(
            !watcher.is_watchable(&root.join("Directory.Packages.props.bak")),
            ".bak lookalike must not pass the name gate"
        );
    }

    /// Parent-repo .gitignore rules gate the watcher of a registered
    /// subdirectory, mirroring the walker's `parents(true)`: a blanket
    /// hidden-dir rule at the repo root must exclude a tool subdir's
    /// `.tmp/` even though the tool dir has no .gitignore of its own
    /// (the audit/.tmp warn storm — 2100 reads/day).
    #[test]
    #[serial]
    fn parent_gitignore_rules_gate_the_registered_subdir() {
        let temp = tempdir().unwrap();
        let repo = temp.path().join("repo");
        let sub = repo.join("tools/audit");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".gitignore"), ".*/\n").unwrap();
        let scratch = sub.join(".tmp/out.json");
        fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        fs::write(&scratch, "{}").unwrap();

        let watcher = watcher_with_isolated_home(sub.clone());
        assert!(watcher.is_gitignored(&scratch));
        assert!(!watcher.is_watchable(&scratch));
        // An ordinary code file in the subdir stays watchable.
        fs::create_dir_all(sub.join("src")).unwrap();
        fs::write(sub.join("src/main.rs"), "fn main() {}").unwrap();
        assert!(watcher.is_watchable(&sub.join("src/main.rs")));
    }

    /// Events under a nested registered repo's root never reach the
    /// parent's classification (todo #362): the child repo's own watcher
    /// owns that subtree. The gate sits beside `is_in_ignored_dir`, NOT
    /// inside `is_watchable` — the Remove arm bypasses `is_watchable` by
    /// design (directory deletions report the directory path), so a gate
    /// there would still let child deletions into `files_to_remove`.
    #[test]
    #[serial]
    fn nested_registered_root_events_do_not_enter_the_parent_queues() {
        use notify_debouncer_full::DebouncedEvent;

        let temp = tempdir().unwrap();
        let root = temp.path().join("umbrella");
        let child = root.join("tools/audit");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(child.join("lib.rs"), "fn a() {}").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();

        let watcher =
            watcher_with_isolated_home(root.clone()).with_nested_roots(vec![child.clone()]);
        assert!(watcher.is_in_nested_root(&child.join("lib.rs")));
        assert!(!watcher.is_in_nested_root(&root.join("src/main.rs")));

        // Modified AND Deleted under the child are dropped at
        // classification; the event outside the nested root survives.
        let mut events = Vec::new();
        let mut seen = HashSet::new();
        let classified = [
            (
                notify::EventKind::Create(notify::event::CreateKind::Any),
                child.join("lib.rs"),
            ),
            (
                notify::EventKind::Remove(notify::event::RemoveKind::Any),
                child.join("lib.rs"),
            ),
            (
                notify::EventKind::Create(notify::event::CreateKind::Any),
                root.join("src/main.rs"),
            ),
        ];
        for (kind, path) in classified {
            let mut event = notify::Event::new(kind);
            event.paths = vec![path];
            watcher.process_debounce_result(
                Ok(vec![DebouncedEvent::new(event, std::time::Instant::now())]),
                &mut events,
                &mut seen,
            );
        }
        assert_eq!(
            events,
            vec![FileEvent::Modified(root.join("src/main.rs"))],
            "only the event outside the nested root survives classification"
        );
    }

    /// Sibling pin for `poll_events`' copy of the nested-root gate: the
    /// debouncer path above is a separate classification loop, and the two
    /// already disagree on `is_gitignored` (pre-existing) — exactly the
    /// drift shape the gates-must-not-drift rule targets. Injects the
    /// receiver directly, so no live notify watcher is needed.
    #[test]
    #[serial]
    fn poll_events_drops_nested_registered_root_events() {
        use notify_debouncer_full::DebouncedEvent;

        let temp = tempdir().unwrap();
        let root = temp.path().join("umbrella");
        let child = root.join("tools/audit");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(child.join("lib.rs"), "fn a() {}").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();

        let mut watcher =
            watcher_with_isolated_home(root.clone()).with_nested_roots(vec![child.clone()]);
        let (tx, rx) = std::sync::mpsc::channel::<notify_debouncer_full::DebounceEventResult>();
        for (kind, path) in [
            (
                notify::EventKind::Create(notify::event::CreateKind::Any),
                child.join("lib.rs"),
            ),
            (
                notify::EventKind::Remove(notify::event::RemoveKind::Any),
                child.join("lib.rs"),
            ),
            (
                notify::EventKind::Create(notify::event::CreateKind::Any),
                root.join("src/main.rs"),
            ),
        ] {
            let mut event = notify::Event::new(kind);
            event.paths = vec![path];
            tx.send(Ok(vec![DebouncedEvent::new(
                event,
                std::time::Instant::now(),
            )]))
            .unwrap();
        }
        watcher.receiver = Some(rx);

        let events = watcher.poll_events();
        assert_eq!(
            events,
            vec![FileEvent::Modified(root.join("src/main.rs"))],
            "poll_events' own gate copy drops the nested-root events"
        );
    }

    /// A parent rule anchors at the directory that owns the file: a
    /// repo-root `/genout/` pattern means `<repo>/genout/`, not
    /// `<registered-root>/genout/` — the subdir's own genout/ dir is
    /// tracked by git and must stay watchable. (Regression: a single
    /// builder rooted at the registered root re-anchored parent globs
    /// and silently gated out tracked files.)
    #[test]
    #[serial]
    fn parent_rules_anchor_at_their_own_directory() {
        let temp = tempdir().unwrap();
        let repo = temp.path().join("repo");
        let sub = repo.join("tools/audit");
        fs::create_dir_all(sub.join("genout")).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".gitignore"), "/genout/\n").unwrap();
        fs::write(sub.join("genout/main.rs"), "fn main() {}").unwrap();

        let watcher = watcher_with_isolated_home(sub.clone());
        assert!(
            !watcher.is_gitignored(&sub.join("genout/main.rs")),
            "rooted /genout/ belongs to the repo root, not the registered subdir"
        );
        assert!(watcher.is_watchable(&sub.join("genout/main.rs")));
    }

    /// Without a git root above the registered root, parent .gitignore
    /// files are not rules at all — the walker's `require_git(true)`
    /// default applies git rules only inside a repository.
    #[test]
    #[serial]
    fn parent_gitignores_need_a_git_root() {
        let temp = tempdir().unwrap();
        let plain = temp.path().join("plain");
        let sub = plain.join("sub");
        fs::create_dir_all(&sub).unwrap();
        // A .gitignore with NO .git anywhere above it.
        fs::write(plain.join(".gitignore"), ".*/\n").unwrap();
        let scratch = sub.join(".tmp/out.json");
        fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        fs::write(&scratch, "{}").unwrap();

        let watcher = watcher_with_isolated_home(sub.clone());
        assert!(!watcher.is_gitignored(&scratch));
        assert!(watcher.is_watchable(&scratch));
    }

    /// Nearer parent files override shallower ones in both directions
    /// (git's last-match-wins across files): a whitelist in the nearer
    /// file un-ignores, an ignore in the nearer file re-ignores.
    #[test]
    #[serial]
    fn parent_rule_precedence_is_last_match_wins() {
        let temp = tempdir().unwrap();
        let repo = temp.path().join("repo");
        let mid = repo.join("mid");
        let sub = mid.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".gitignore"), "scratch/\n!keep/\n").unwrap();
        fs::write(mid.join(".gitignore"), "!scratch/\nkeep/\n").unwrap();
        let unignored = sub.join("scratch/x.rs");
        let reignored = sub.join("keep/x.rs");
        for p in [&unignored, &reignored] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "fn x() {}").unwrap();
        }

        let watcher = watcher_with_isolated_home(sub.clone());
        assert!(
            !watcher.is_gitignored(&unignored),
            "nearer whitelist !scratch/ overrides the repo-root ignore"
        );
        assert!(
            watcher.is_gitignored(&reignored),
            "nearer keep/ overrides the repo-root whitelist"
        );
    }

    #[test]
    #[serial]
    fn test_gitignore_rules_respected() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Create .gitignore with obj/, bin/, .claude/ patterns
        fs::write(
            root.join(".gitignore"),
            "obj/\nbin/\n.claude/\n*.deps.json\n",
        )
        .unwrap();

        let watcher = watcher_with_isolated_home(root.to_path_buf());
        assert!(watcher.gitignore.is_some(), "Should have loaded .gitignore");

        // Should NOT watch (gitignored patterns)
        assert!(
            !watcher.is_watchable(&root.join("obj/project.assets.json")),
            "obj/ should be gitignored"
        );
        assert!(
            !watcher.is_watchable(&root.join("bin/Debug/net8.0/app.deps.json")),
            "bin/ should be gitignored"
        );
        assert!(
            !watcher.is_watchable(&root.join(".claude/settings.local.json")),
            ".claude/ should be gitignored"
        );
        assert!(
            !watcher.is_watchable(&root.join("src/app.deps.json")),
            "*.deps.json should be gitignored"
        );

        // SHOULD watch (non-ignored code files)
        assert!(
            watcher.is_watchable(&root.join("src/Program.cs")),
            "src/Program.cs should be watchable"
        );
        assert!(
            watcher.is_watchable(&root.join("README.md")),
            "README.md should be watchable"
        );
    }

    #[test]
    #[ignore] // Requires actual filesystem events
    #[serial]
    fn test_file_watcher() {
        let dir = tempdir().unwrap();
        let mut watcher = watcher_with_isolated_home(dir.path().to_path_buf());

        watcher.start(100).unwrap();

        // Create a file
        let test_file = dir.path().join("test.rs");
        fs::write(&test_file, "fn main() {}").unwrap();

        // Wait for events
        std::thread::sleep(Duration::from_millis(200));
        let events = watcher.poll_events();

        assert!(!events.is_empty());
    }

    #[test]
    #[serial]
    fn test_codesearchignore_loaded_and_respected() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Create repo-local .codesearchignore excluding tests/
        fs::write(root.join(".codesearchignore"), "tests/\n").unwrap();

        let watcher = watcher_with_isolated_home(root.to_path_buf());
        assert!(
            watcher.gitignore.is_some(),
            "Should have loaded .codesearchignore"
        );

        assert!(
            !watcher.is_watchable(&root.join("tests/test_foo.rs")),
            "tests/ should be ignored by .codesearchignore"
        );
        assert!(
            watcher.is_watchable(&root.join("src/main.rs")),
            "src/main.rs should be watchable"
        );
    }

    #[test]
    #[serial]
    fn test_codesearchignore_overrides_gitignore() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Scenario: .gitignore excludes logs/ but .codesearchignore excludes src/generated/.
        // Both files are loaded — each contributes its own patterns to the matcher.
        fs::write(root.join(".gitignore"), "logs/\n").unwrap();
        fs::write(root.join(".codesearchignore"), "src/generated/\n").unwrap();

        let watcher = watcher_with_isolated_home(root.to_path_buf());
        assert!(watcher.gitignore.is_some());

        // .gitignore pattern takes effect
        assert!(
            !watcher.is_watchable(&root.join("logs/debug.log")),
            "logs/ should be ignored by .gitignore"
        );
        // .codesearchignore pattern takes effect
        assert!(
            !watcher.is_watchable(&root.join("src/generated/types.rs")),
            "src/generated/ should be ignored by .codesearchignore"
        );
        // Non-ignored file still watchable
        assert!(
            watcher.is_watchable(&root.join("src/main.rs")),
            "src/main.rs should be watchable"
        );
    }

    #[test]
    #[serial]
    fn test_no_ignore_files_returns_none() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let watcher = watcher_with_isolated_home(root.to_path_buf());
        assert!(
            watcher.gitignore.is_none(),
            "Should have no gitignore matcher when no ignore files exist"
        );
    }

    /// The default FileIdMap cache walks the whole watched tree with
    /// follow_links on every registration, so a junction-heavy checkout
    /// (bun node_modules) wedged `start` for minutes (todo #330). NoCache
    /// must keep start off the tree walk entirely. Windows-only: notify's
    /// inotify backend dereferences symlinks during recursive registration
    /// by design, so on Linux the 2s bound measures notify's own walk, not
    /// ours; FSEvents never walks.
    #[test]
    #[serial]
    #[cfg(windows)]
    fn watcher_start_returns_promptly_over_junction_expansion() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Exponential link fan-out: each level holds two links to the previous
        // one, so a follow-links walk revisits every earlier level 2^n times —
        // the same shape as the junction storm that wedged start, but bounded.
        let base = root.join("l0");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("a.rs"), "fn a() {}").unwrap();
        fs::write(base.join("b.rs"), "fn b() {}").unwrap();
        let levels = 14;
        let mut links = Vec::new();
        for i in 1..=levels {
            let level = root.join(format!("l{i}"));
            fs::create_dir_all(&level).unwrap();
            let prev = root.join(format!("l{}", i - 1));
            links.push((level.join("j1"), prev.clone()));
            links.push((level.join("j2"), prev));
        }
        make_links(&links);

        let mut watcher = watcher_with_isolated_home(root.to_path_buf());
        let began = std::time::Instant::now();
        watcher.start(100).unwrap();
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "watcher start walked the link tree for {:?}",
            began.elapsed()
        );
    }

    /// Junctions need `mklink /J` (no privilege required); one cmd process for
    /// all of them.
    #[cfg(windows)]
    fn make_links(links: &[(PathBuf, PathBuf)]) {
        use std::os::windows::process::CommandExt;

        let mut script = String::new();
        for (link, target) in links {
            if !script.is_empty() {
                script.push_str(" & ");
            }
            script.push_str(&format!(
                "mklink /J \"{}\" \"{}\"",
                link.display(),
                target.display()
            ));
        }
        // raw_arg: std's normal quoting escapes the embedded quotes as `\"`,
        // which cmd cannot parse ("volume label syntax is incorrect").
        let out = Command::new("cmd")
            .arg("/c")
            .raw_arg(&script)
            .output()
            .expect("spawn cmd for mklink");
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "junction creation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    #[cfg_attr(
        windows,
        ignore = "flaky on Windows: during a push the running codesearch serve polls git on this repo (HEAD watcher + reindex) while the AV/Search-indexer holds .git handles, so concurrent `git rev-parse` calls transiently fail and a commit hash resolves to None; the logic is platform-independent and covered on Linux/macOS CI"
    )]
    async fn test_git_head_watcher_detects_commit_advance_without_head_change() {
        let dir = tempdir().unwrap();
        let repo_path = dir.path();

        run_git(repo_path, &["init"]).unwrap();
        run_git(repo_path, &["config", "user.name", "Test User"]).unwrap();
        run_git(repo_path, &["config", "user.email", "test@example.com"]).unwrap();

        fs::create_dir_all(repo_path.join("src")).unwrap();
        fs::write(
            repo_path.join("src/main.rs"),
            "fn main() { println!(\"hello\"); }\n",
        )
        .unwrap();
        run_git(repo_path, &["add", "."]).unwrap();
        run_git(repo_path, &["commit", "-m", "initial"]).unwrap();

        let watcher = GitHeadWatcher::new(repo_path.to_path_buf());

        assert!(watcher.check().await.unwrap().is_none());

        fs::write(
            repo_path.join("src/main.rs"),
            "fn main() { println!(\"hello again\"); }\n",
        )
        .unwrap();
        run_git(repo_path, &["add", "."]).unwrap();
        run_git(repo_path, &["commit", "-m", "advance head"]).unwrap();

        let change = watcher
            .check()
            .await
            .unwrap()
            .expect("expected head change");
        assert_eq!(change.old_head, change.new_head);
        assert_ne!(change.old_commit, change.new_commit);
        assert!(change.old_commit.is_some());
        assert!(change.new_commit.is_some());
    }

    #[test]
    fn head_change_classification_treats_failed_resolution_as_unknown() {
        use super::{classify_head_change, CachedHeadState, HeadVerdict};
        let state = |content: &str, commit: Option<&str>| CachedHeadState {
            head_content: content.to_string(),
            resolved_commit: commit.map(str::to_string),
        };
        let same = "ref: refs/heads/main\n";

        // Steady state: nothing to report.
        assert_eq!(
            classify_head_change(&state(same, Some("a")), &state(same, Some("a"))),
            HeadVerdict::NoChange
        );

        // THE STORM: cached Some, resolution transiently fails (None) — must
        // NOT report. The old equality fired on every None-flap and each
        // report re-triggered a full refresh that never let the text index
        // converge.
        assert_eq!(
            classify_head_change(&state(same, Some("a")), &state(same, None)),
            HeadVerdict::NoChange
        );

        // Recovery: resolution succeeds again, same commit, same content —
        // adopt the resolved state silently (the old code fired here too,
        // completing the flap pair).
        assert_eq!(
            classify_head_change(&state(same, None), &state(same, Some("a"))),
            HeadVerdict::Adopt
        );

        // Commit advanced under the same HEAD content — the real signal.
        assert!(matches!(
            classify_head_change(&state(same, Some("a")), &state(same, Some("b"))),
            HeadVerdict::Report(_)
        ));

        // HEAD content changed — reportable even while resolution fails
        // (a branch switch rewrites HEAD regardless of rev-parse health).
        assert!(matches!(
            classify_head_change(
                &state(same, Some("a")),
                &state("ref: refs/heads/other\n", None)
            ),
            HeadVerdict::Report(_)
        ));
    }
}
