pub mod bench;
pub mod cli;
pub mod index;
#[cfg(test)]
mod qc_gate_tests;
pub mod search;
pub mod serve;
pub mod watch;

// Shared library extracted to codesearch-core; re-exported under the old
// paths so CLI-internal `crate::` references stay valid. `testing` is a plain
// core module (not cfg(test)): test-only modules vanish in dependency builds.
pub use codesearch_core::{
    cache, chunker, constants, db_discovery, embed, error, federation, file, fts, limits,
    lmdb_registry, logger, mcp, output, rerank, symbols, testing, utils, vectordb,
};

#[cfg(test)]
#[ctor::ctor(unsafe)]
fn hermetic_test_env() {
    // Core's cfg(test) ctor does not fire in this harness (dependency test
    // code vanishes), so the server lib tests ran with the real %TEMP% —
    // Defender locks fresh scratch files there. Same hermetic defaults as
    // tests/common/mod.rs; base resolves to <repo>/../test-scratch.
    codesearch_core::testing::redirect_test_scratch();
}

// #[macro_export] macros live at the defining crate's root; re-exported so
// CLI-internal `crate::info_print!` / `crate::warn_print!` keep resolving.
pub use codesearch_core::{info_print, warn_print};
// The CLI main injects its product version into core (helper version check).
pub use codesearch_core::{host_version, set_app_version};

// Re-export commonly used types
pub use chunker::{group_chunks_by_path, group_chunks_by_path_with_capacity};
pub use chunker::{Chunk, ChunkKind, Chunker};
pub use embed::group_embedded_chunks_by_path;
pub use embed::{CacheStats, EmbeddedChunk, EmbeddingService, ModelType};
pub use error::{CodeSearchError, Result as CsResult};
pub use file::{FileInfo, FileWalker, Language, WalkStats};
pub use fts::{FtsResult, FtsStore};
pub use vectordb::{SearchResult, StoreStats, VectorStore};
