//! Persisted vector-backend identity.
//!
//! `metadata.json` records which backend produced the derived vectors, the
//! embedding-model fingerprint, the vector dimensions, the namespace and a
//! monotonic `index_generation`. On open every recorded field is validated
//! against the active configuration: a mismatch is an explicit rebuild error,
//! never a silent reuse of vectors from another model or store.
//!
//! Legacy indexes (written before this identity existed) have none of the keys
//! and adopt the active identity on the next writable open. A missing
//! `index_generation` reads as 0, so old indexes keep working unchanged.

use crate::embed::EmbeddingModel;
use crate::vectordb::config::BackendKind;
use anyhow::{bail, Result};
use std::path::Path;

pub(crate) const KEY_BACKEND: &str = "vector_backend";
pub(crate) const KEY_FINGERPRINT: &str = "vector_embedding_fingerprint";
pub(crate) const KEY_DIMENSIONS: &str = "vector_dimensions";
pub(crate) const KEY_NAMESPACE: &str = "vector_namespace";
pub(crate) const KEY_GENERATION: &str = "index_generation";

/// Identity fields that belong to the backend abstraction rather than to the
/// embedding strategy. Higher layers that copy an older metadata snapshot back
/// over `metadata.json` must skip these (see `is_backend_metadata_key`).
pub fn is_backend_metadata_key(key: &str) -> bool {
    matches!(
        key,
        KEY_BACKEND | KEY_FINGERPRINT | KEY_DIMENSIONS | KEY_NAMESPACE | KEY_GENERATION
    )
}

/// The backend identity this process expects for a store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendIdentity {
    pub backend: BackendKind,
    pub embedding_fingerprint: String,
    pub dimensions: usize,
    pub namespace: String,
}

impl BackendIdentity {
    pub fn new(backend: BackendKind, dimensions: usize, namespace: &str) -> Self {
        Self {
            backend,
            // Local: the active fastembed model short name. Remote: the active
            // embedding fingerprint (model + dimensions + transformations).
            embedding_fingerprint: EmbeddingModel::default().backend_fingerprint(),
            dimensions,
            namespace: namespace.to_owned(),
        }
    }
}

/// Read and validate the persisted identity. Returns the generation.
///
/// - No identity keys at all (fresh or legacy index): adopt `expected` and,
///   when writable, persist it with generation 0.
/// - All keys present: every field must match, otherwise an explicit error
///   naming the rebuild command.
/// - Some but not all keys: treated as a corrupt/partial identity and rejected.
///
/// Read-only opens never write, so a legacy index is accepted unmodified.
pub(crate) fn load_and_validate(
    db_path: &Path,
    expected: &BackendIdentity,
    writable: bool,
) -> Result<u64> {
    let metadata_path = db_path.join("metadata.json");
    let data: Option<serde_json::Value> = match std::fs::read_to_string(&metadata_path) {
        Ok(content) => serde_json::from_str(&content).ok(),
        Err(_) => None,
    };
    let object = data.as_ref().and_then(|value| value.as_object());
    let has_any = object
        .map(|obj| {
            [
                KEY_BACKEND,
                KEY_FINGERPRINT,
                KEY_DIMENSIONS,
                KEY_NAMESPACE,
                KEY_GENERATION,
            ]
            .iter()
            .any(|key| obj.contains_key(*key))
        })
        .unwrap_or(false);

    if !has_any {
        if writable {
            write_identity(db_path, expected, 0)?;
        }
        return Ok(0);
    }

    let object = object.expect("has_any implies a JSON object");
    let generation = object
        .get(KEY_GENERATION)
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let stored_backend = object
        .get(KEY_BACKEND)
        .and_then(|value| value.as_str())
        .and_then(BackendKind::parse);
    let stored_fingerprint = object.get(KEY_FINGERPRINT).and_then(|value| value.as_str());
    let stored_dimensions = object.get(KEY_DIMENSIONS).and_then(|value| value.as_u64());
    let stored_namespace = object.get(KEY_NAMESPACE).and_then(|value| value.as_str());

    let (
        Some(stored_backend),
        Some(stored_fingerprint),
        Some(stored_dimensions),
        Some(stored_namespace),
    ) = (
        stored_backend,
        stored_fingerprint,
        stored_dimensions,
        stored_namespace,
    )
    else {
        bail!(
            "Vector backend identity in {} is incomplete. Run `codesearch index --force` to rebuild \
             this index.",
            metadata_path.display()
        );
    };

    if stored_backend != expected.backend
        || stored_fingerprint != expected.embedding_fingerprint
        || stored_dimensions as usize != expected.dimensions
        || stored_namespace != expected.namespace
    {
        bail!(
            "Vector backend identity mismatch in {} (stored backend={}, dimensions={}, namespace={}, \
             embedding={}; active backend={}, dimensions={}, namespace={}, embedding={}). Run \
             `codesearch index --force` to rebuild this index with the active configuration.",
            metadata_path.display(),
            stored_backend,
            stored_dimensions,
            stored_namespace,
            stored_fingerprint,
            expected.backend,
            expected.dimensions,
            expected.namespace,
            expected.embedding_fingerprint
        );
    }

    Ok(generation)
}

fn write_identity(db_path: &Path, identity: &BackendIdentity, generation: u64) -> Result<()> {
    let backend = identity.backend.as_str().to_owned();
    let fingerprint = identity.embedding_fingerprint.clone();
    let namespace = identity.namespace.clone();
    let dimensions = identity.dimensions;
    crate::vectordb::merge_metadata_atomic(db_path, move |obj| {
        obj.insert(KEY_BACKEND.into(), backend.into());
        obj.insert(KEY_FINGERPRINT.into(), fingerprint.into());
        obj.insert(KEY_DIMENSIONS.into(), (dimensions as u64).into());
        obj.insert(KEY_NAMESPACE.into(), namespace.into());
        obj.insert(KEY_GENERATION.into(), generation.into());
    })
}

/// Increment and persist the generation. Missing reads as 0, so the first bump
/// on a legacy index records 1 and no index can ever move backwards.
pub(crate) fn bump_generation(db_path: &Path) -> Result<u64> {
    let mut next = 0u64;
    crate::vectordb::merge_metadata_atomic(db_path, |obj| {
        let current = obj
            .get(KEY_GENERATION)
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        next = current.saturating_add(1);
        obj.insert(KEY_GENERATION.into(), next.into());
    })?;
    Ok(next)
}

/// Read the persisted generation without validating the rest of the identity.
/// Used by callers that only need the generation (tests, diagnostics).
#[allow(dead_code)]
pub(crate) fn read_generation(db_path: &Path) -> u64 {
    std::fs::read(Path::new(db_path).join("metadata.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|json| json.get(KEY_GENERATION).and_then(|v| v.as_u64()))
        .unwrap_or(0)
}
