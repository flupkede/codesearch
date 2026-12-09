//! In-process indexing progress registry.
//!
//! Live X-of-Y counters from the indexing loops, keyed by (normalized)
//! database path. Serve reads this for `codesearch index status` and the TUI
//! info overlay. Purely in-memory: nothing is written to disk, a process
//! restart clears it, and a guard's Drop unregisters on every exit path
//! (return, error, cancellation unwind) so a dead pass cannot keep a stale
//! progress entry alive.
//!
//! The registry is touched per file/batch with relaxed atomics and read per
//! status request — nanosecond-scale work, never an LMDB transaction, so
//! publishing cannot slow indexing or contend with the store lock.

use dashmap::DashMap;
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

/// Phase `AtomicU8` encoding: walking/scanning the tree.
pub const PHASE_SCANNING: u8 = 0;
/// Phase `AtomicU8` encoding: chunking + embedding + storing files.
pub const PHASE_EMBEDDING: u8 = 1;
/// Phase `AtomicU8` encoding: HNSW build + metadata commit after the files.
pub const PHASE_FINALIZING: u8 = 2;
/// Phase `AtomicU8` encoding: registered but waiting for a heavy-job slot
/// (`CODESEARCH_INDEX_JOBS`). Published by the permit-wait so the TUI and
/// `index status` can show "waiting" instead of an active-looking indexer;
/// the running pass's own `begin()` replaces the entry.
pub const PHASE_QUEUED: u8 = 3;

/// Human token for a phase value.
pub fn phase_name(phase: u8) -> &'static str {
    match phase {
        PHASE_SCANNING => "scanning",
        PHASE_EMBEDDING => "embedding",
        PHASE_FINALIZING => "finalizing",
        PHASE_QUEUED => "queued",
        _ => "indexing",
    }
}

struct IndexProgress {
    phase: AtomicU8,
    files_done: AtomicUsize,
    files_total: AtomicUsize,
    chunks_done: AtomicUsize,
    started: Instant,
}

/// Plain snapshot of one repo's live indexing progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexProgressSnapshot {
    /// Human phase token ("scanning"/"embedding"/"finalizing"). A String so
    /// remote (serde) reports convert losslessly into the same type.
    pub phase: String,
    pub files_done: usize,
    pub files_total: usize,
    pub chunks_done: usize,
    pub elapsed_secs: u64,
}

impl IndexProgressSnapshot {
    /// File progress as a percentage, `None` while the total is unknown
    /// (the scan phase has not counted the work yet).
    pub fn files_percent(&self) -> Option<u8> {
        (self.files_total > 0)
            .then(|| (self.files_done.min(self.files_total) * 100 / self.files_total) as u8)
    }
}

/// Update-only handle to a live progress entry. `Clone` moves an `Arc`, so a
/// batch closure can carry one into `spawn_blocking`.
#[derive(Clone)]
pub struct IndexProgressRef(Arc<IndexProgress>);

impl IndexProgressRef {
    pub fn set_phase(&self, phase: u8) {
        self.0.phase.store(phase, Ordering::Relaxed);
    }

    pub fn set_files_total(&self, total: usize) {
        self.0.files_total.store(total, Ordering::Relaxed);
    }

    pub fn advance_files(&self, n: usize) {
        self.0.files_done.fetch_add(n, Ordering::Relaxed);
    }

    pub fn add_chunks(&self, n: usize) {
        self.0.chunks_done.fetch_add(n, Ordering::Relaxed);
    }

    fn snapshot(&self) -> IndexProgressSnapshot {
        IndexProgressSnapshot {
            phase: phase_name(self.0.phase.load(Ordering::Relaxed)).to_string(),
            files_done: self.0.files_done.load(Ordering::Relaxed),
            files_total: self.0.files_total.load(Ordering::Relaxed),
            chunks_done: self.0.chunks_done.load(Ordering::Relaxed),
            elapsed_secs: self.0.started.elapsed().as_secs(),
        }
    }
}

/// Owning registration for one indexing pass. Unregisters on Drop — but only
/// its own entry: a `begin` that replaced a stale entry is left alone by the
/// stale guard's later drop (`Arc::ptr_eq`).
pub struct IndexProgressGuard {
    key: String,
    inner: IndexProgressRef,
}

impl IndexProgressGuard {
    /// Update-only clone for call sites that must not own the lifecycle.
    pub fn handle(&self) -> IndexProgressRef {
        self.inner.clone()
    }
}

impl Deref for IndexProgressGuard {
    type Target = IndexProgressRef;
    fn deref(&self) -> &IndexProgressRef {
        &self.inner
    }
}

impl Drop for IndexProgressGuard {
    fn drop(&mut self) {
        registry().remove_if(&self.key, |_, v| Arc::ptr_eq(v, &self.inner.0));
    }
}

static REGISTRY: OnceLock<DashMap<String, Arc<IndexProgress>>> = OnceLock::new();

fn registry() -> &'static DashMap<String, Arc<IndexProgress>> {
    REGISTRY.get_or_init(DashMap::new)
}

/// Same-directory-different-source paths must map to one key (UNC prefix,
/// separators) — the exact defect class `cache::normalize_path` exists for.
fn key_for(db_path: &Path) -> String {
    crate::cache::normalize_path(db_path)
}

/// Register a fresh progress entry for `db_path`, replacing any stale one.
pub fn begin(db_path: &Path) -> IndexProgressGuard {
    let key = key_for(db_path);
    let inner = IndexProgressRef(Arc::new(IndexProgress {
        phase: AtomicU8::new(PHASE_SCANNING),
        files_done: AtomicUsize::new(0),
        files_total: AtomicUsize::new(0),
        chunks_done: AtomicUsize::new(0),
        started: Instant::now(),
    }));
    registry().insert(key.clone(), inner.0.clone());
    IndexProgressGuard { key, inner }
}

/// Register a progress entry for `db_path` only when none is live, in one
/// atomic step — `None` when an entry already exists. `begin` replaces
/// whatever is live, which is right for a pass starting its own run; the
/// permit wait and the batch attach must never clobber an entry another
/// pass just published, and the lookup-then-begin pair they used left a
/// window where two concurrent passes could both see an empty registry —
/// the live pass then lost its visible progress for the rest of its run.
/// The DashMap entry guard holds the shard lock across the check and the
/// insert, closing that window.
pub fn begin_if_absent(db_path: &Path) -> Option<IndexProgressGuard> {
    let key = key_for(db_path);
    let inner = IndexProgressRef(Arc::new(IndexProgress {
        phase: AtomicU8::new(PHASE_SCANNING),
        files_done: AtomicUsize::new(0),
        files_total: AtomicUsize::new(0),
        chunks_done: AtomicUsize::new(0),
        started: Instant::now(),
    }));
    let entry = registry().entry(key.clone());
    if matches!(&entry, dashmap::mapref::entry::Entry::Occupied(_)) {
        return None;
    }
    entry.or_insert(inner.0.clone());
    Some(IndexProgressGuard { key, inner })
}

/// The live progress entry for `db_path`, `None` when no pass is running.
pub fn lookup(db_path: &Path) -> Option<IndexProgressRef> {
    registry()
        .get(&key_for(db_path))
        .map(|e| IndexProgressRef(e.value().clone()))
}

/// A point-in-time snapshot for `db_path`, `None` when no pass is running.
pub fn snapshot(db_path: &Path) -> Option<IndexProgressSnapshot> {
    lookup(db_path).map(|p| p.snapshot())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_db(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("codesearch-progress-test-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn begin_is_visible_then_unregistered_on_drop() {
        let db = tmp_db("lifecycle");
        assert!(snapshot(&db).is_none());
        {
            let guard = begin(&db);
            guard.set_files_total(10);
            guard.advance_files(3);
            guard.add_chunks(42);
        }
        assert!(snapshot(&db).is_none(), "Drop must unregister");
    }

    #[test]
    fn begin_if_absent_never_replaces_a_live_entry() {
        let db = tmp_db("if-absent");
        let live = begin(&db);
        live.set_files_total(5);
        assert!(
            begin_if_absent(&db).is_none(),
            "a live entry must win the atomic check-and-insert"
        );
        let snap = snapshot(&db).expect("live entry untouched");
        assert_eq!(
            (snap.files_done, snap.files_total),
            (0, 5),
            "the concurrent waiter must not clobber the live pass"
        );
        drop(live);

        // Absent registry: inserts, visible, unregistered by its own guard.
        let db2 = tmp_db("if-absent-fresh");
        let guard = begin_if_absent(&db2).expect("absent registry must insert");
        assert!(snapshot(&db2).is_some());
        drop(guard);
        assert!(snapshot(&db2).is_none(), "the owned guard must unregister");
    }

    #[test]
    fn snapshot_reflects_updates_and_percent() {
        let db = tmp_db("values");
        let guard = begin(&db);
        guard.set_files_total(8);
        guard.advance_files(2);
        guard.add_chunks(7);
        let snap = snapshot(&db).expect("entry live");
        assert_eq!(snap.phase, "scanning");
        assert_eq!(
            (snap.files_done, snap.files_total, snap.chunks_done),
            (2, 8, 7)
        );
        assert_eq!(snap.files_percent(), Some(25));
        guard.set_phase(PHASE_EMBEDDING);
        assert_eq!(snapshot(&db).unwrap().phase, "embedding");
        guard.set_phase(PHASE_FINALIZING);
        assert_eq!(snapshot(&db).unwrap().phase, "finalizing");
        guard.set_phase(PHASE_QUEUED);
        assert_eq!(snapshot(&db).unwrap().phase, "queued");
    }

    #[test]
    fn percent_is_none_while_total_unknown_and_caps_at_full() {
        let db = tmp_db("percent");
        let guard = begin(&db);
        assert_eq!(snapshot(&db).unwrap().files_percent(), None);
        guard.set_files_total(3);
        guard.advance_files(9);
        assert_eq!(snapshot(&db).unwrap().files_percent(), Some(100));
    }

    #[test]
    fn stale_guard_drop_does_not_remove_a_replaced_entry() {
        let db = tmp_db("replace");
        let first = begin(&db);
        let second = begin(&db);
        drop(first);
        assert!(
            snapshot(&db).is_some(),
            "the replacement entry must survive the stale guard's drop"
        );
        drop(second);
        assert!(snapshot(&db).is_none());
    }

    #[test]
    fn lookup_handle_updates_the_registered_entry() {
        let db = tmp_db("handle");
        let guard = begin(&db);
        let handle = guard.handle();
        handle.set_files_total(5);
        assert_eq!(snapshot(&db).unwrap().files_total, 5);
        // The handle alone cannot keep the entry alive.
        drop(guard);
        assert!(snapshot(&db).is_none());
    }
}
