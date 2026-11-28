use super::*;
use clap::Parser;

#[derive(Debug, Parser)]
struct TestCli {
    #[command(flatten)]
    vector: VectorBackendConfig,
}

fn parse(args: &[&str]) -> VectorBackendConfig {
    let mut argv = vec!["codesearch-test"];
    argv.extend_from_slice(args);
    TestCli::try_parse_from(argv)
        .expect("args should parse")
        .vector
}

#[test]
fn defaults_select_the_local_backend() {
    let config = VectorBackendConfig::default();
    assert_eq!(config.backend(), BackendKind::Local);
    assert_eq!(config.vector_namespace, "default");
    assert_eq!(config.offline_mode(), Some(OfflineMode::Error));
    assert!(!config.vector_auto_create_stores);
    assert_eq!(config.vector_batch_size, 128);
    assert_eq!(config.vector_timeout_secs, 60);
    assert_eq!(config.vector_connect_timeout_secs, 10);
    assert_eq!(config.vector_retry_limit, 3);
    assert_eq!(config.vector_max_concurrency, 4);
    config.validate().expect("defaults are valid");
}

#[test]
fn cli_parses_every_vector_setting() {
    let config = parse(&[
        "--vector-backend",
        "litellm",
        "--vector-base-url",
        "https://litellm.example.com",
        "--vector-api-key-env",
        "LITELLM_KEY",
        "--vector-embedding-api-key-env",
        "EMBED_KEY",
        "--vector-store",
        "codesearch-prod",
        "--vector-provider",
        "milvus",
        "--vector-batch-size",
        "64",
        "--vector-timeout-secs",
        "90",
        "--vector-connect-timeout-secs",
        "5",
        "--vector-retry-limit",
        "7",
        "--vector-max-concurrency",
        "2",
        "--vector-offline",
        "queue",
        "--vector-namespace",
        "team-a",
        "--vector-auto-create-stores",
    ]);
    assert_eq!(config.backend(), BackendKind::Litellm);
    assert_eq!(
        config.vector_base_url.as_deref(),
        Some("https://litellm.example.com")
    );
    assert_eq!(config.vector_api_key_env.as_deref(), Some("LITELLM_KEY"));
    assert_eq!(
        config.vector_embedding_api_key_env.as_deref(),
        Some("EMBED_KEY")
    );
    assert_eq!(config.vector_store.as_deref(), Some("codesearch-prod"));
    assert_eq!(config.vector_provider.as_deref(), Some("milvus"));
    assert_eq!(config.vector_batch_size, 64);
    assert_eq!(config.vector_timeout_secs, 90);
    assert_eq!(config.vector_connect_timeout_secs, 5);
    assert_eq!(config.vector_retry_limit, 7);
    assert_eq!(config.vector_max_concurrency, 2);
    assert_eq!(config.offline_mode(), Some(OfflineMode::Queue));
    assert_eq!(config.vector_namespace, "team-a");
    assert!(config.vector_auto_create_stores);
    config.validate().expect("the litellm config is complete");
}

#[test]
fn clap_rejects_unknown_backend_and_offline_values() {
    let mut argv = vec!["codesearch-test", "--vector-backend", "qdrant"];
    assert!(TestCli::try_parse_from(argv).is_err());
    argv = vec!["codesearch-test", "--vector-offline", "fallback"];
    assert!(TestCli::try_parse_from(argv).is_err());
}

#[test]
#[serial_test::serial]
fn environment_variables_override_defaults() {
    let _guard = crate::testing::EnvRestore::set(&[
        ("CODESEARCH_VECTOR_BACKEND", "litellm"),
        ("CODESEARCH_VECTOR_BASE_URL", "https://env.example.com"),
        ("CODESEARCH_VECTOR_API_KEY_ENV", "ENV_LITELLM_KEY"),
        ("CODESEARCH_VECTOR_STORE", "env-store"),
        ("CODESEARCH_VECTOR_PROVIDER", "milvus"),
        ("CODESEARCH_VECTOR_BATCH_SIZE", "16"),
        ("CODESEARCH_VECTOR_NAMESPACE", "env-ns"),
        ("CODESEARCH_VECTOR_AUTO_CREATE_STORES", "true"),
    ]);
    let config = parse(&[]);
    assert_eq!(config.backend(), BackendKind::Litellm);
    assert_eq!(
        config.vector_base_url.as_deref(),
        Some("https://env.example.com")
    );
    assert_eq!(
        config.vector_api_key_env.as_deref(),
        Some("ENV_LITELLM_KEY")
    );
    assert_eq!(config.vector_store.as_deref(), Some("env-store"));
    assert_eq!(config.vector_batch_size, 16);
    assert_eq!(config.vector_namespace, "env-ns");
    assert!(config.vector_auto_create_stores);
}

#[test]
fn litellm_requires_base_url_key_store_and_provider() {
    let mut config = VectorBackendConfig {
        vector_backend: "litellm".into(),
        ..VectorBackendConfig::default()
    };
    let err = config.validate().expect_err("incomplete litellm config");
    assert!(err.to_string().contains("--vector-base-url"), "{err}");

    config.vector_base_url = Some("https://litellm.example.com".into());
    let err = config.validate().expect_err("missing key env");
    assert!(err.to_string().contains("--vector-api-key-env"), "{err}");

    config.vector_api_key_env = Some("LITELLM_KEY".into());
    let err = config.validate().expect_err("missing store");
    assert!(err.to_string().contains("--vector-store"), "{err}");

    config.vector_store = Some("store".into());
    let err = config.validate().expect_err("missing provider");
    assert!(err.to_string().contains("--vector-provider"), "{err}");

    config.vector_provider = Some("milvus".into());
    config.validate().expect("complete litellm config");
}

#[test]
fn local_backend_rejects_a_non_milvus_provider() {
    let config = VectorBackendConfig {
        vector_provider: Some("qdrant".into()),
        ..VectorBackendConfig::default()
    };
    let err = config.validate().expect_err("unsupported provider");
    assert!(err.to_string().contains("milvus"), "{err}");
}

#[test]
fn rejects_invalid_base_urls() {
    for bad in [
        "ftp://example.com",
        "https://user:pass@example.com",
        "https://example.com?token=secret",
        "https://example.com#fragment",
        "not a url",
    ] {
        let config = VectorBackendConfig {
            vector_base_url: Some(bad.into()),
            ..VectorBackendConfig::default()
        };
        assert!(
            config.validate().is_err(),
            "base URL {bad:?} should be rejected"
        );
    }
}

#[test]
fn rejects_invalid_credential_references() {
    for bad in ["1BAD", "BAD-NAME", "secret value", ""] {
        let config = VectorBackendConfig {
            vector_api_key_env: Some(bad.into()),
            ..VectorBackendConfig::default()
        };
        assert!(
            config.validate().is_err(),
            "env reference {bad:?} should be rejected"
        );
    }
    for bad in ["lower-case", "WITH SPACE"] {
        let config = VectorBackendConfig {
            vector_embedding_api_key_env: Some(bad.into()),
            ..VectorBackendConfig::default()
        };
        assert!(config.validate().is_err());
    }
}

#[test]
fn rejects_zero_and_empty_settings() {
    let zero_batch = VectorBackendConfig {
        vector_batch_size: 0,
        ..VectorBackendConfig::default()
    };
    assert!(zero_batch.validate().is_err());

    let zero_timeout = VectorBackendConfig {
        vector_timeout_secs: 0,
        ..VectorBackendConfig::default()
    };
    assert!(zero_timeout.validate().is_err());

    let zero_connect = VectorBackendConfig {
        vector_connect_timeout_secs: 0,
        ..VectorBackendConfig::default()
    };
    assert!(zero_connect.validate().is_err());

    let zero_concurrency = VectorBackendConfig {
        vector_max_concurrency: 0,
        ..VectorBackendConfig::default()
    };
    assert!(zero_concurrency.validate().is_err());

    let empty_namespace = VectorBackendConfig {
        vector_namespace: "   ".into(),
        ..VectorBackendConfig::default()
    };
    assert!(empty_namespace.validate().is_err());
}

#[test]
fn saved_defaults_lose_to_explicit_settings() {
    let saved = VectorBackendConfig {
        vector_batch_size: 256,
        vector_namespace: "saved-ns".into(),
        ..VectorBackendConfig::default()
    };
    let supplied = VectorBackendConfig {
        vector_batch_size: 32,
        ..VectorBackendConfig::default()
    };
    let merged = merge_saved(supplied, Some(saved), &["vector_batch_size".to_string()])
        .expect("merge succeeds");
    assert_eq!(merged.vector_batch_size, 32, "explicit value wins");
    assert_eq!(
        merged.vector_namespace, "saved-ns",
        "non-explicit saved default is kept"
    );
}

#[test]
#[serial_test::serial]
fn debug_and_serialised_config_never_contain_a_secret_value() {
    const SECRET: &str = "sk-do-not-leak-1234567890";
    let _guard = crate::testing::EnvRestore::set(&[("CODESEARCH_TEST_VECTOR_SECRET", SECRET)]);
    let config = VectorBackendConfig {
        vector_backend: "litellm".into(),
        vector_base_url: Some("https://litellm.example.com".into()),
        vector_api_key_env: Some("CODESEARCH_TEST_VECTOR_SECRET".into()),
        vector_store: Some("store".into()),
        vector_provider: Some("milvus".into()),
        ..VectorBackendConfig::default()
    };
    let debug = format!("{config:?}");
    assert!(
        !debug.contains(SECRET),
        "Debug output must never carry the secret value: {debug}"
    );
    assert!(
        debug.contains("CODESEARCH_TEST_VECTOR_SECRET"),
        "the env-var NAME is expected in Debug output"
    );
    let json = serde_json::to_string(&config).expect("config serialises");
    assert!(
        !json.contains(SECRET),
        "serialised config must never carry the secret value: {json}"
    );
}
