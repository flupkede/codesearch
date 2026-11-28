//! Vector-backend configuration (backend selection, remote transport settings).
//!
//! Follows the existing embedding-config architecture: one `clap::Args` block
//! flattened onto the root CLI, environment overrides on every key, optional
//! saved defaults under `~/.codesearch/vector-defaults.json`, and a process
//! global active config.
//!
//! Credentials are referenced by environment-variable NAME only. The value is
//! never stored in the config, never serialised, never logged and never placed
//! in an index's `metadata.json`.

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// Which ANN backend the index uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// arroy graph inside the local LMDB environment (the only implemented one).
    Local,
    /// LiteLLM vector-store pass-through. Parses and validates, but opening a
    /// store fails with [`VectorBackendError::NotAvailable`] until the remote
    /// strand lands.
    Litellm,
}

impl BackendKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "local" => Some(Self::Local),
            "litellm" => Some(Self::Litellm),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Litellm => "litellm",
        }
    }
}

impl std::fmt::Display for BackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured failure for a backend that is configured but not implemented.
/// Callers can downcast this instead of matching error text; it exists so a
/// non-local backend can never silently fall back to the local one.
#[derive(Debug, thiserror::Error)]
pub enum VectorBackendError {
    #[error(
        "vector backend '{backend}' is not available yet: the LiteLLM vector backend is pending \
         user confirmation and is not implemented. Use --vector-backend local."
    )]
    NotAvailable { backend: &'static str },
}

/// How a remote backend behaves when the service cannot be reached. `error`
/// (the default) fails the operation; `queue` keeps mutations staged for a
/// later flush. Neither ever falls back to the local arroy index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfflineMode {
    Error,
    Queue,
}

impl OfflineMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "error" => Some(Self::Error),
            "queue" => Some(Self::Queue),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Queue => "queue",
        }
    }
}

/// Nonsecret vector-backend settings. API keys live in the environment; only
/// their variable names are stored here.
#[derive(Clone, Debug, Args, Serialize, Deserialize)]
#[serde(default)]
pub struct VectorBackendConfig {
    /// Backend: `local` (default) or `litellm` (not available yet).
    #[arg(
        long,
        global = true,
        env = "CODESEARCH_VECTOR_BACKEND",
        default_value = "local",
        value_parser = ["local", "litellm"]
    )]
    pub vector_backend: String,
    /// Remote vector-service base URL (HTTP(S), no credentials/query/fragment).
    #[arg(long, global = true, env = "CODESEARCH_VECTOR_BASE_URL")]
    pub vector_base_url: Option<String>,
    /// NAME of the environment variable holding the vector-service API key.
    #[arg(long, global = true, env = "CODESEARCH_VECTOR_API_KEY_ENV")]
    pub vector_api_key_env: Option<String>,
    /// NAME of an optional separate environment variable for the embedding
    /// endpoint key (defaults to the vector-service key when unset).
    #[arg(long, global = true, env = "CODESEARCH_VECTOR_EMBEDDING_API_KEY_ENV")]
    pub vector_embedding_api_key_env: Option<String>,
    /// Vector store / collection name (remote backends only).
    #[arg(long, global = true, env = "CODESEARCH_VECTOR_STORE")]
    pub vector_store: Option<String>,
    /// Vector-store provider behind the remote service (only `milvus` today).
    #[arg(long, global = true, env = "CODESEARCH_VECTOR_PROVIDER")]
    pub vector_provider: Option<String>,
    /// Vectors per remote request.
    #[arg(
        long,
        global = true,
        env = "CODESEARCH_VECTOR_BATCH_SIZE",
        default_value_t = 128
    )]
    pub vector_batch_size: usize,
    /// Per-request timeout in seconds.
    #[arg(
        long,
        global = true,
        env = "CODESEARCH_VECTOR_TIMEOUT_SECS",
        default_value_t = 60
    )]
    pub vector_timeout_secs: u64,
    /// Connect timeout in seconds.
    #[arg(
        long,
        global = true,
        env = "CODESEARCH_VECTOR_CONNECT_TIMEOUT_SECS",
        default_value_t = 10
    )]
    pub vector_connect_timeout_secs: u64,
    /// Retries per failed request before the operation fails.
    #[arg(
        long,
        global = true,
        env = "CODESEARCH_VECTOR_RETRY_LIMIT",
        default_value_t = 3
    )]
    pub vector_retry_limit: u32,
    /// Maximum concurrent remote requests.
    #[arg(
        long,
        global = true,
        env = "CODESEARCH_VECTOR_MAX_CONCURRENCY",
        default_value_t = 4
    )]
    pub vector_max_concurrency: usize,
    /// Offline behaviour when the remote service is unreachable: `error` or
    /// `queue`.
    #[arg(
        long,
        global = true,
        env = "CODESEARCH_VECTOR_OFFLINE",
        default_value = "error",
        value_parser = ["error", "queue"]
    )]
    pub vector_offline: String,
    /// Namespace/project identity recorded in the index and used to derive
    /// remote object ids.
    #[arg(
        long,
        global = true,
        env = "CODESEARCH_VECTOR_NAMESPACE",
        default_value = "default"
    )]
    pub vector_namespace: String,
    /// Create the remote collection if it does not exist (remote only, default
    /// false: an existing collection is expected).
    #[arg(
        long,
        global = true,
        env = "CODESEARCH_VECTOR_AUTO_CREATE_STORES",
        default_value_t = false
    )]
    pub vector_auto_create_stores: bool,
}

impl Default for VectorBackendConfig {
    fn default() -> Self {
        Self {
            vector_backend: "local".to_owned(),
            vector_base_url: None,
            vector_api_key_env: None,
            vector_embedding_api_key_env: None,
            vector_store: None,
            vector_provider: None,
            vector_batch_size: 128,
            vector_timeout_secs: 60,
            vector_connect_timeout_secs: 10,
            vector_retry_limit: 3,
            vector_max_concurrency: 4,
            vector_offline: "error".to_owned(),
            vector_namespace: "default".to_owned(),
            vector_auto_create_stores: false,
        }
    }
}

static ACTIVE: OnceLock<VectorBackendConfig> = OnceLock::new();

/// Process-wide active configuration. Defaults to `local` when the CLI has not
/// configured one (library callers, core tests).
pub fn active_config() -> &'static VectorBackendConfig {
    ACTIVE.get_or_init(VectorBackendConfig::default)
}

impl VectorBackendConfig {
    pub fn backend(&self) -> BackendKind {
        BackendKind::parse(&self.vector_backend).unwrap_or(BackendKind::Local)
    }

    pub fn offline_mode(&self) -> Option<OfflineMode> {
        OfflineMode::parse(&self.vector_offline)
    }

    /// Validate every key, including the remote-only requirements for
    /// `litellm`. Credentials are checked as references (name shape), never
    /// resolved or logged.
    pub fn validate(&self) -> Result<()> {
        let backend = BackendKind::parse(&self.vector_backend).ok_or_else(|| {
            anyhow::anyhow!(
                "Unknown vector backend '{}'; use local or litellm",
                self.vector_backend
            )
        })?;
        if self.offline_mode().is_none() {
            bail!(
                "Unknown vector offline mode '{}'; use error or queue",
                self.vector_offline
            );
        }
        if self.vector_namespace.trim().is_empty() {
            bail!("Vector namespace must not be empty");
        }
        if self.vector_batch_size == 0 {
            bail!("Vector batch size must be positive");
        }
        if self.vector_timeout_secs == 0 || self.vector_connect_timeout_secs == 0 {
            bail!("Vector request and connect timeouts must be positive");
        }
        if self.vector_max_concurrency == 0 {
            bail!("Vector max concurrency must be positive");
        }
        if let Some(name) = self.vector_api_key_env.as_deref() {
            validate_env_name(name, "--vector-api-key-env")?;
        }
        if let Some(name) = self.vector_embedding_api_key_env.as_deref() {
            validate_env_name(name, "--vector-embedding-api-key-env")?;
        }
        if let Some(base) = self.vector_base_url.as_deref() {
            validate_base_url(base)?;
        }
        if let Some(store) = self.vector_store.as_deref() {
            validate_store_name(store)?;
        }
        if backend == BackendKind::Litellm {
            let base = self.vector_base_url.as_deref().context(
                "The litellm vector backend requires --vector-base-url (no default network destination)",
            )?;
            let _ = base;
            if self.vector_api_key_env.is_none() {
                bail!(
                    "The litellm vector backend requires --vector-api-key-env naming the environment \
                     variable that holds the API key"
                );
            }
            if self.vector_store.as_deref().is_none() {
                bail!("The litellm vector backend requires --vector-store (collection name)");
            }
            match self.vector_provider.as_deref() {
                Some("milvus") => {}
                Some(other) => bail!(
                    "Unsupported vector provider '{}'; the litellm backend supports milvus",
                    other
                ),
                None => bail!("The litellm vector backend requires --vector-provider milvus"),
            }
        } else if let Some(provider) = self.vector_provider.as_deref() {
            if provider != "milvus" {
                bail!(
                    "Unsupported vector provider '{}'; the litellm backend supports milvus",
                    provider
                );
            }
        }
        Ok(())
    }
}

fn validate_env_name(name: &str, flag: &str) -> Result<()> {
    let mut chars = name.chars();
    let valid_start = chars
        .next()
        .map(|c| c.is_ascii_alphabetic() || c == '_')
        .unwrap_or(false);
    if !valid_start || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!(
            "{flag} must be an environment variable name ([A-Za-z_][A-Za-z0-9_]*), not a secret \
             value or path"
        );
    }
    Ok(())
}

fn validate_base_url(base: &str) -> Result<()> {
    let url = reqwest::Url::parse(base)
        .map_err(|_| anyhow::anyhow!("Invalid vector backend base URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("Vector backend base URL must be HTTP(S), without credentials, query or fragment");
    }
    Ok(())
}

fn validate_store_name(store: &str) -> Result<()> {
    if store.is_empty() || store.len() > 255 {
        bail!("Vector store name must be 1-255 characters");
    }
    if !store
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("Vector store name may contain only letters, digits, '_' and '-'");
    }
    Ok(())
}

/// Merge a saved defaults file under explicitly supplied settings. Explicit
/// ids (CLI flags and environment overrides, both reported by clap as
/// non-default) win over saved defaults; saved defaults win over built-ins.
pub(crate) fn merge_saved(
    config: VectorBackendConfig,
    saved: Option<VectorBackendConfig>,
    explicit: &[String],
) -> Result<VectorBackendConfig> {
    let Some(saved) = saved else {
        return Ok(config);
    };
    let mut saved = serde_json::to_value(saved)?;
    let supplied = serde_json::to_value(&config)?;
    for key in explicit {
        if let Some(value) = supplied.get(key) {
            saved[key] = value.clone();
        }
    }
    Ok(serde_json::from_value(saved)?)
}

/// Validate and install the active configuration for this process.
pub fn configure(config: VectorBackendConfig, explicit: &[String]) -> Result<()> {
    let saved = crate::constants::codesearch_home().ok().and_then(|home| {
        std::fs::read(home.join("vector-defaults.json"))
            .ok()
            .and_then(|data| {
                serde_json::from_slice::<VectorBackendConfig>(&data)
                    .map_err(|e| anyhow::anyhow!("Invalid vector defaults: {e}"))
                    .ok()
            })
    });
    let mut merged = merge_saved(config, saved, explicit)?;
    merged.vector_namespace = merged.vector_namespace.trim().to_owned();
    merged.validate()?;
    ACTIVE
        .set(merged)
        .map_err(|_| anyhow::anyhow!("Vector backend already configured"))
}

/// Persist the active nonsecret configuration as defaults for future runs.
pub fn save_defaults() -> Result<()> {
    let config = active_config();
    config.validate()?;
    let home = crate::constants::codesearch_home()?;
    std::fs::create_dir_all(&home)?;
    let path = home.join("vector-defaults.json");
    let tmp = home.join("vector-defaults.json.new");
    std::fs::write(&tmp, serde_json::to_vec_pretty(config)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
