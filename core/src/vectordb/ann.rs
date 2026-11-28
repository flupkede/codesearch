//! Pluggable approximate-nearest-neighbour backend.
//!
//! This is the seam between the local chunk catalogue (LMDB: chunks, ids,
//! high-water mark, LMDB page stats) and the derived vector index (arroy
//! today, a remote vector store later). Chunk ids, metadata, FTS, symbols and
//! ranking stay local; a backend only stores and searches `(id, embedding)`
//! pairs.
//!
//! The trait is synchronous on purpose: the local backend is plain LMDB work,
//! and a remote backend must do its blocking HTTP on a dedicated runtime, the
//! same way `OpenAIEmbedder` does. A backend that cannot finish a mutation
//! inline must stage it (`pending`) and flush it later (`flush`), which is how
//! the "no remote I/O under the store write guard" rule stays true.

use crate::lmdb_registry::TrackedEnv;
use anyhow::{bail, Result};
use arroy::distances::Cosine;
use arroy::{Database as ArroyDatabase, Reader, Writer};
use rand::rngs::StdRng;
use rand::SeedableRng;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

/// Leaf error when the backend is reachable in configuration but cannot serve
/// (a remote outage, a failed collection, ...). Deliberately distinct from
/// [`crate::vectordb::INDEX_NOT_BUILT_MSG`]: an outage must never be reported
/// as "nothing indexed", and neither may become an empty result list.
pub(crate) const ANN_UNAVAILABLE_MSG: &str =
    "Vector backend unavailable. The ANN backend cannot serve searches right now; retry after it recovers.";

/// Lifecycle of the vector index. `Ready` is the only searchable state;
/// `Building` and `NotBuilt` both report the shared "not built" leaf while
/// chunks exist (first build in flight, or a write invalidated the graph).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnState {
    NotBuilt,
    Building,
    Ready,
    Unavailable,
}

impl AnnState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotBuilt => "not_built",
            Self::Building => "building",
            Self::Ready => "ready",
            Self::Unavailable => "unavailable",
        }
    }

    fn encode(self) -> u8 {
        match self {
            Self::NotBuilt => 0,
            Self::Building => 1,
            Self::Ready => 2,
            Self::Unavailable => 3,
        }
    }

    fn decode(raw: u8) -> Self {
        match raw {
            2 => Self::Ready,
            1 => Self::Building,
            3 => Self::Unavailable,
            _ => Self::NotBuilt,
        }
    }
}

/// Derived vector-index operations. Implementations never own chunk metadata.
///
/// Mutation methods take `&self` because the local LMDB handles are
/// thread-safe and shareable; the store's `&mut self` guard is what serialises
/// writers. A remote implementation must queue in `add`/`delete` and perform
/// its network I/O only from [`AnnBackend::flush`].
pub trait AnnBackend: Send + Sync {
    /// Insert or replace embeddings. Must validate dimensions before writing.
    fn add(&self, items: &[(u32, Vec<f32>)]) -> Result<()>;

    /// Delete embeddings; returns how many were actually removed.
    fn delete(&self, ids: &[u32]) -> Result<usize>;

    /// Build/finalise the searchable structure. A no-op build on an empty
    /// store is allowed; the store gates search separately.
    fn build(&self) -> Result<()>;

    /// Search for the nearest ids. Returns `(chunk_id, distance)` pairs in
    /// ascending distance order (the store converts distance to score).
    fn search(&self, query: &[f32], limit: usize) -> Result<Vec<(u32, f32)>>;

    /// Stored embedding for a chunk id, if the backend still has it.
    fn get_embedding(&self, id: u32) -> Result<Option<Vec<f32>>>;

    /// Drop every derived vector (used by `clear()`/force reindex).
    fn clear(&self) -> Result<()>;

    fn state(&self) -> AnnState;

    fn is_ready(&self) -> bool {
        self.state() == AnnState::Ready
    }

    /// Mutations queued by `add`/`delete` that still need a network flush.
    /// Always zero for the local backend.
    fn pending(&self) -> usize {
        0
    }

    /// Apply queued mutations. Callers must invoke this AFTER dropping the
    /// store's write guard. No-op for the local backend.
    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

/// Local arroy implementation: the only backend available today.
///
/// Shares the store's [`TrackedEnv`] so both operate on one LMDB environment
/// (heed allows one `Env::open` per directory per process). The `Arc` keeps
/// the wrapper alive until both the store and the backend are gone; the
/// closing hook still runs exactly once, on the last owner.
pub struct LocalAnn {
    env: Arc<TrackedEnv>,
    vectors: ArroyDatabase<'static, Cosine>,
    dimensions: usize,
    state: AtomicU8,
}

impl LocalAnn {
    pub(crate) fn new(
        env: Arc<TrackedEnv>,
        vectors: ArroyDatabase<'static, Cosine>,
        dimensions: usize,
        ready: bool,
    ) -> Self {
        Self {
            env,
            vectors,
            dimensions,
            state: AtomicU8::new(if ready {
                AnnState::Ready.encode()
            } else {
                AnnState::NotBuilt.encode()
            }),
        }
    }

    fn set_state(&self, state: AnnState) {
        self.state.store(state.encode(), Ordering::Release);
    }

    /// Runs one LMDB write transaction; on any error the transaction aborts,
    /// so no partial vector set becomes visible.
    fn write_once(&self, write: impl Fn(&mut heed::RwTxn<'_>) -> Result<usize>) -> Result<usize> {
        let mut wtxn = self.env.write_txn()?;
        let changed = write(&mut wtxn)?;
        wtxn.commit()?;
        Ok(changed)
    }
}

impl AnnBackend for LocalAnn {
    fn add(&self, items: &[(u32, Vec<f32>)]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        for (_, embedding) in items {
            if embedding.len() != self.dimensions {
                bail!(
                    "Embedding dimension mismatch: expected {}, got {}",
                    self.dimensions,
                    embedding.len()
                );
            }
        }
        let writer = Writer::new(self.vectors, 0, self.dimensions);
        self.write_once(|wtxn| {
            for (id, embedding) in items {
                writer.add_item(wtxn, *id, embedding)?;
            }
            Ok(items.len())
        })?;
        // New vectors invalidate the graph until the next build.
        self.set_state(AnnState::NotBuilt);
        Ok(())
    }

    fn delete(&self, ids: &[u32]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let writer = Writer::new(self.vectors, 0, self.dimensions);
        let deleted = self.write_once(|wtxn| {
            let mut deleted = 0;
            for id in ids {
                if writer.del_item(wtxn, *id).is_ok() {
                    deleted += 1;
                }
            }
            Ok(deleted)
        })?;
        if deleted > 0 {
            self.set_state(AnnState::NotBuilt);
        }
        Ok(deleted)
    }

    fn build(&self) -> Result<()> {
        self.set_state(AnnState::Building);
        let result = (|| -> Result<()> {
            let mut wtxn = self.env.write_txn()?;
            let writer = Writer::new(self.vectors, 0, self.dimensions);
            let mut rng = StdRng::seed_from_u64(rand::random());
            writer.builder(&mut rng).build(&mut wtxn)?;
            wtxn.commit()?;
            Ok(())
        })();
        self.set_state(if result.is_ok() {
            AnnState::Ready
        } else {
            AnnState::NotBuilt
        });
        result
    }

    fn search(&self, query: &[f32], limit: usize) -> Result<Vec<(u32, f32)>> {
        if query.len() != self.dimensions {
            bail!(
                "Query embedding dimension mismatch: expected {}, got {}",
                self.dimensions,
                query.len()
            );
        }
        let rtxn = self.env.read_txn()?;
        let reader = Reader::open(&rtxn, 0, self.vectors)?;
        let mut search = reader.nns(limit);
        if let Some(n_trees) = NonZeroUsize::new(reader.n_trees()) {
            if let Some(search_k) = NonZeroUsize::new(limit * n_trees.get() * 15) {
                search.search_k(search_k);
            }
        }
        Ok(search.by_vector(&rtxn, query)?)
    }

    fn get_embedding(&self, id: u32) -> Result<Option<Vec<f32>>> {
        let rtxn = self.env.read_txn()?;
        let reader = Reader::open(&rtxn, 0, self.vectors)?;
        Ok(reader.item_vector(&rtxn, id)?.map(|v| v.to_vec()))
    }

    fn clear(&self) -> Result<()> {
        self.write_once(|wtxn| {
            self.vectors.clear(wtxn)?;
            Ok(0)
        })?;
        self.set_state(AnnState::NotBuilt);
        Ok(())
    }

    fn state(&self) -> AnnState {
        AnnState::decode(self.state.load(Ordering::Acquire))
    }
}

/// In-memory backend for tests only. Proves the store's search/join path and
/// the lifecycle states without LMDB vectors or a network.
#[cfg(test)]
pub(crate) mod mock {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    pub(crate) struct MockAnn {
        dimensions: usize,
        vectors: Mutex<HashMap<u32, Vec<f32>>>,
        state: AtomicU8,
        pending: AtomicU8,
    }

    impl MockAnn {
        pub(crate) fn new(dimensions: usize) -> Self {
            Self {
                dimensions,
                vectors: Mutex::new(HashMap::new()),
                state: AtomicU8::new(AnnState::Ready.encode()),
                pending: AtomicU8::new(0),
            }
        }

        pub(crate) fn with_state(dimensions: usize, state: AnnState) -> Self {
            let mock = Self::new(dimensions);
            mock.state.store(state.encode(), Ordering::Release);
            mock
        }

        pub(crate) fn insert(&self, id: u32, embedding: Vec<f32>) {
            self.vectors.lock().unwrap().insert(id, embedding);
        }
    }

    impl AnnBackend for MockAnn {
        fn add(&self, items: &[(u32, Vec<f32>)]) -> Result<()> {
            for (_, embedding) in items {
                if embedding.len() != self.dimensions {
                    bail!(
                        "Embedding dimension mismatch: expected {}, got {}",
                        self.dimensions,
                        embedding.len()
                    );
                }
            }
            let mut vectors = self.vectors.lock().unwrap();
            for (id, embedding) in items {
                vectors.insert(*id, embedding.clone());
            }
            self.state
                .store(AnnState::NotBuilt.encode(), Ordering::Release);
            Ok(())
        }

        fn delete(&self, ids: &[u32]) -> Result<usize> {
            let mut vectors = self.vectors.lock().unwrap();
            let mut deleted = 0;
            for id in ids {
                if vectors.remove(id).is_some() {
                    deleted += 1;
                }
            }
            if deleted > 0 {
                self.state
                    .store(AnnState::NotBuilt.encode(), Ordering::Release);
            }
            Ok(deleted)
        }

        fn build(&self) -> Result<()> {
            self.state
                .store(AnnState::Ready.encode(), Ordering::Release);
            Ok(())
        }

        fn search(&self, query: &[f32], limit: usize) -> Result<Vec<(u32, f32)>> {
            if query.len() != self.dimensions {
                bail!(
                    "Query embedding dimension mismatch: expected {}, got {}",
                    self.dimensions,
                    query.len()
                );
            }
            if self.state() == AnnState::Unavailable {
                bail!(ANN_UNAVAILABLE_MSG);
            }
            let vectors = self.vectors.lock().unwrap();
            let mut hits: Vec<(u32, f32)> = vectors
                .iter()
                .map(|(id, embedding)| (*id, euclidean_distance(query, embedding)))
                .collect();
            hits.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            hits.truncate(limit);
            Ok(hits)
        }

        fn get_embedding(&self, id: u32) -> Result<Option<Vec<f32>>> {
            Ok(self.vectors.lock().unwrap().get(&id).cloned())
        }

        fn clear(&self) -> Result<()> {
            self.vectors.lock().unwrap().clear();
            self.state
                .store(AnnState::NotBuilt.encode(), Ordering::Release);
            Ok(())
        }

        fn state(&self) -> AnnState {
            AnnState::decode(self.state.load(Ordering::Acquire))
        }

        fn pending(&self) -> usize {
            self.pending.load(Ordering::Acquire) as usize
        }

        fn flush(&self) -> Result<()> {
            self.pending.store(0, Ordering::Release);
            Ok(())
        }
    }

    fn euclidean_distance(a: &[f32], b: &[f32]) -> f32 {
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y) * (x - y))
            .sum::<f32>()
            .sqrt()
    }
}
