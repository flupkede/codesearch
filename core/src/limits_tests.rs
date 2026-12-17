use super::*;
use crate::testing::EnvRestore;
use serial_test::serial;

/// Remove every limit env var so an inherited shell value cannot change the
/// default assertions. The process environment is shared, so every test that
/// touches it is `#[serial]` and guarded by `EnvRestore`.
fn clear_env() -> EnvRestore {
    EnvRestore::remove(&[
        INDEX_JOBS_ENV,
        EMBED_THREADS_ENV,
        EMBED_DEVICE_ENV,
        FULL_INDEX_BOOST_ENV,
        EMBED_BATCH_SIZE_ENV,
        DIRECTML_DEVICE_ENV,
        GPU_DUTY_TARGET_ENV,
        EMBED_PAUSE_MS_ENV,
        MIN_FREE_MB_ENV,
        MAX_CHUNKS_PER_BATCH_ENV,
        ONNX_ARENA_ENV,
        EMBED_UNLOAD_IDLE_SECS_ENV,
        FTS_WRITER_MB_ENV,
        FTS_MAX_SEGMENTS_ENV,
    ])
}

#[test]
#[serial]
fn defaults_are_conservative() {
    let _env = clear_env();
    assert_eq!(index_jobs(), DEFAULT_INDEX_JOBS);
    assert_eq!(
        embed_threads(),
        None,
        "unset must leave ONNX at its default (all cores)"
    );
    assert_eq!(embed_pause(), Duration::ZERO);
    assert_eq!(min_free_mb(), 0, "memory floor is opt-in");
    assert_eq!(
        max_chunks_per_batch(),
        DEFAULT_MAX_CHUNKS_PER_BATCH,
        "chunk cap defaults ON (4096) — the uncapped 13k-chunk file rode its \
         last MDB_MAP_FULL retry (serve log 10/11)"
    );
    assert_eq!(DEFAULT_MAX_CHUNKS_PER_BATCH, 4096);
    assert!(
        !onnx_arena() && !DEFAULT_ONNX_ARENA,
        "the ONNX arena defaults OFF — it never returns memory to the OS"
    );
    assert_eq!(
        embed_unload_idle(),
        Duration::from_secs(DEFAULT_EMBED_UNLOAD_IDLE_SECS),
        "model unload defaults to 30 idle minutes"
    );
    assert_eq!(DEFAULT_EMBED_UNLOAD_IDLE_SECS, 1800);
    assert_eq!(
        fts_writer_heap_bytes(),
        DEFAULT_FTS_WRITER_HEAP_BYTES,
        "writer heap default must stay today's 50 MB"
    );
    assert_eq!(DEFAULT_FTS_WRITER_HEAP_BYTES, 50_000_000);
    assert_eq!(
        fts_max_segments(),
        DEFAULT_FTS_MAX_SEGMENTS,
        "compaction defaults on at 8 segments"
    );
    assert_eq!(DEFAULT_FTS_MAX_SEGMENTS, 8);
}

/// Below tantivy's floor the heap clamps up; a valid value passes through.
/// Lower heaps multiply segments/merges (commit 6988f99), so the clamp is
/// the safety net, not the intent.
#[test]
#[serial]
fn fts_writer_heap_clamps_to_the_tantivy_minimum() {
    let _env = clear_env();
    let _low = EnvRestore::set(&[(FTS_WRITER_MB_ENV, "8")]);
    assert_eq!(
        fts_writer_heap_bytes(),
        15_000_000,
        "8 MB clamps up to tantivy's 15 MB floor"
    );
    let _ok = EnvRestore::set(&[(FTS_WRITER_MB_ENV, "64")]);
    assert_eq!(fts_writer_heap_bytes(), 64_000_000);
}

/// The chunk cap must stay env-overridable: `0` re-disables it for a machine
/// where the whole-corpus single-batch behaviour is preferred.
#[test]
#[serial]
fn max_chunks_per_batch_env_overrides_the_default() {
    let _env = EnvRestore::set(&[(MAX_CHUNKS_PER_BATCH_ENV, "512")]);
    assert_eq!(max_chunks_per_batch(), 512);
    let _off = EnvRestore::set(&[(MAX_CHUNKS_PER_BATCH_ENV, "0")]);
    assert_eq!(max_chunks_per_batch(), 0, "0 must keep the cap disabled");
}

#[test]
#[serial]
fn env_overrides_parse() {
    let _env = clear_env();
    let _set = EnvRestore::set(&[
        (INDEX_JOBS_ENV, "3"),
        (EMBED_THREADS_ENV, "4"),
        (EMBED_PAUSE_MS_ENV, "25"),
        (MIN_FREE_MB_ENV, "4096"),
        (MAX_CHUNKS_PER_BATCH_ENV, "5000"),
    ]);
    assert_eq!(index_jobs(), 3);
    assert_eq!(embed_threads(), Some(4));
    assert_eq!(embed_pause(), Duration::from_millis(25));
    assert_eq!(min_free_mb(), 4096);
    assert_eq!(max_chunks_per_batch(), 5000);
    let _never = EnvRestore::set(&[(EMBED_UNLOAD_IDLE_SECS_ENV, "0")]);
    assert_eq!(
        embed_unload_idle(),
        Duration::ZERO,
        "0 must disable model unloading"
    );
}

/// CODESEARCH_GPU_DUTY_TARGET: unset/empty = 0.6 (the iGPU minority-share
/// default), a fraction in [0.1, 1.0] pins that duty, 1.0 disables the
/// duty pause, anything else is an error naming the variable.
#[test]
#[serial]
fn gpu_duty_target_defaults_and_pins() {
    let _env = clear_env();
    assert_eq!(
        gpu_duty_target().expect("unset must parse"),
        0.6,
        "unset means the 60% duty default"
    );
    let _set = EnvRestore::set(&[(GPU_DUTY_TARGET_ENV, "0.5")]);
    assert!((gpu_duty_target().expect("0.5 must parse") - 0.5).abs() < 1e-9);
    let _full = EnvRestore::set(&[(GPU_DUTY_TARGET_ENV, "1.0")]);
    assert!((gpu_duty_target().expect("1.0 must parse") - 1.0).abs() < 1e-9);
    let _blank = EnvRestore::set(&[(GPU_DUTY_TARGET_ENV, "")]);
    assert!((gpu_duty_target().expect("empty must parse") - 0.6).abs() < 1e-9);
    for bad in ["-1", "2", "abc", "0"] {
        let _bad = EnvRestore::set(&[(GPU_DUTY_TARGET_ENV, bad)]);
        let err = gpu_duty_target().unwrap_err().to_string();
        assert!(
            err.contains(GPU_DUTY_TARGET_ENV) && err.contains(bad),
            "the error must name the env var and the bad value: {err}"
        );
    }
}

/// CODESEARCH_DIRECTML_DEVICE: unset = DirectML's driver-default adapter
/// selection; a non-negative index pins the DXGI adapter; any other value
/// is an adapter-name substring resolved later against the enumerated
/// adapters; a negative index is an error naming the variable, never a
/// silent default.
#[test]
#[serial]
fn directml_device_pins_or_defaults() {
    let _env = clear_env();
    assert_eq!(
        directml_device().expect("unset must parse"),
        None,
        "unset means DirectML's own default selection"
    );
    let cases = [
        ("1", Some(DirectmlDevice::Index(1))),
        ("0", Some(DirectmlDevice::Index(0))),
        ("intel", Some(DirectmlDevice::Name("intel".to_owned()))),
        ("UHD 770", Some(DirectmlDevice::Name("UHD 770".to_owned()))),
    ];
    for (value, expected) in cases {
        let _set = EnvRestore::set(&[(DIRECTML_DEVICE_ENV, value)]);
        assert_eq!(
            directml_device().expect("value must parse"),
            expected,
            "'{value}' must parse to {expected:?}"
        );
    }
    let _blank = EnvRestore::set(&[(DIRECTML_DEVICE_ENV, "")]);
    assert_eq!(
        directml_device().expect("empty must parse"),
        None,
        "empty is the default selection, not an error"
    );
    for bad in ["-1", "-2"] {
        let _bad = EnvRestore::set(&[(DIRECTML_DEVICE_ENV, bad)]);
        let err = directml_device().unwrap_err().to_string();
        assert!(
            err.contains(DIRECTML_DEVICE_ENV) && err.contains(bad.trim()),
            "the error must name the env var and the bad value: {err}"
        );
    }
}

#[test]
#[serial]
fn invalid_values_fall_back() {
    let _env = clear_env();
    let _set = EnvRestore::set(&[
        (INDEX_JOBS_ENV, "0"),
        (EMBED_THREADS_ENV, "0"),
        (EMBED_PAUSE_MS_ENV, "soon"),
        (MIN_FREE_MB_ENV, "lots"),
        (MAX_CHUNKS_PER_BATCH_ENV, "-1"),
    ]);
    assert_eq!(
        index_jobs(),
        DEFAULT_INDEX_JOBS,
        "0 job slots is meaningless"
    );
    assert_eq!(embed_threads(), None, "0 threads means 'ONNX default'");
    assert_eq!(embed_pause(), Duration::ZERO);
    assert_eq!(min_free_mb(), 0);
    assert_eq!(
        max_chunks_per_batch(),
        DEFAULT_MAX_CHUNKS_PER_BATCH,
        "invalid values fall back to the default cap"
    );
}

/// The arena toggle accepts the usual truthy/falsy spellings; unset or a
/// garbage value falls back to the default so an inherited shell variable
/// cannot silently flip memory behaviour.
#[test]
#[serial]
fn onnx_arena_parses_on_off_and_falls_back() {
    let _env = clear_env();
    assert_eq!(
        onnx_arena(),
        DEFAULT_ONNX_ARENA,
        "unset must fall back to the default"
    );

    for on in ["1", "true", "on"] {
        let _set = EnvRestore::set(&[(ONNX_ARENA_ENV, on)]);
        assert!(onnx_arena(), "'{on}' must enable the arena");
    }
    for off in ["0", "false", "off"] {
        let _set = EnvRestore::set(&[(ONNX_ARENA_ENV, off)]);
        assert!(!onnx_arena(), "'{off}' must disable the arena");
    }

    let _garbage = EnvRestore::set(&[(ONNX_ARENA_ENV, "maybe")]);
    assert_eq!(
        onnx_arena(),
        DEFAULT_ONNX_ARENA,
        "garbage values must fall back to the default"
    );
}

#[test]
#[serial]
fn embed_device_defaults_to_auto() {
    let _env = clear_env();
    assert_eq!(
        embed_device().unwrap(),
        EmbedDevice::Auto,
        "unset means GPU when available, CPU otherwise"
    );
}

#[test]
#[serial]
fn embed_device_parses_case_insensitive_and_auto() {
    for (value, expected) in [
        ("gpu", EmbedDevice::Gpu),
        ("GPU", EmbedDevice::Gpu),
        (" gpu ", EmbedDevice::Gpu),
        ("cpu", EmbedDevice::Cpu),
        ("auto", EmbedDevice::Auto),
        ("", EmbedDevice::Auto),
    ] {
        let _env = EnvRestore::set(&[(EMBED_DEVICE_ENV, value)]);
        assert_eq!(
            embed_device().unwrap(),
            expected,
            "CODESEARCH_DEVICE='{value}' must resolve to {expected:?}"
        );
    }
}

/// A typo must fail fast, not look like an offload that never happens.
#[test]
#[serial]
fn embed_device_rejects_unknown_values() {
    let _env = EnvRestore::set(&[(EMBED_DEVICE_ENV, "cuda")]);
    let err = embed_device().unwrap_err().to_string();
    assert!(
        err.contains(EMBED_DEVICE_ENV) && err.contains("cuda"),
        "the error must name the env var and the bad value: {err}"
    );
}

/// The full-index budget defaults OFF: the desktop's two-core reserve is
/// respected everywhere; `1` claims all cores for unattended rebuilds.
/// Truthy/falsy spellings follow the house `onnx_arena` convention.
#[test]
#[serial]
fn full_index_boost_defaults_off_and_parses_spellings() {
    let _env = clear_env();
    assert!(
        !full_index_boost().unwrap(),
        "unset must mean the two-core desktop reserve is respected"
    );
    for (value, expected) in [
        ("", false),
        ("1", true),
        ("true", true),
        ("ON", true),
        (" 0 ", false),
        ("false", false),
        ("Off", false),
    ] {
        let _env = EnvRestore::set(&[(FULL_INDEX_BOOST_ENV, value)]);
        assert_eq!(
            full_index_boost().unwrap(),
            expected,
            "CODESEARCH_FULL_INDEX_BOOST='{value}' must resolve to {expected}"
        );
    }
}

/// A typo must fail the pass, not silently pick a core budget.
#[test]
#[serial]
fn full_index_boost_rejects_unknown_values() {
    let _env = EnvRestore::set(&[(FULL_INDEX_BOOST_ENV, "yes")]);
    let err = full_index_boost().unwrap_err().to_string();
    assert!(
        err.contains(FULL_INDEX_BOOST_ENV) && err.contains("yes"),
        "the error must name the env var and the bad value: {err}"
    );
}

/// Below the 16-text batching floor (and unparseable values) the override is
/// ignored: tiny batches defeat batching and 0 would panic the chunker.
#[test]
#[serial]
fn embed_batch_size_falls_back_below_the_floor() {
    let _unset = EnvRestore::remove(&[EMBED_BATCH_SIZE_ENV]);
    assert_eq!(embed_batch_size(), None, "unset means the adaptive default");

    let _zero = EnvRestore::set(&[(EMBED_BATCH_SIZE_ENV, "0")]);
    assert_eq!(embed_batch_size(), None, "0 would panic the chunker");

    let _small = EnvRestore::set(&[(EMBED_BATCH_SIZE_ENV, "15")]);
    assert_eq!(
        embed_batch_size(),
        None,
        "15 < 16 falls back to the default"
    );

    let _garbage = EnvRestore::set(&[(EMBED_BATCH_SIZE_ENV, "garbage")]);
    assert_eq!(
        embed_batch_size(),
        None,
        "invalid values fall back (numeric-knob convention)"
    );
}

#[test]
#[serial]
fn embed_batch_size_accepts_values_at_or_above_the_floor() {
    let _floor = EnvRestore::set(&[(EMBED_BATCH_SIZE_ENV, "16")]);
    assert_eq!(embed_batch_size(), Some(16));

    let _big = EnvRestore::set(&[(EMBED_BATCH_SIZE_ENV, "512")]);
    assert_eq!(embed_batch_size(), Some(512));
}

#[tokio::test]
async fn gate_serialises_jobs_when_configured_to_one() {
    let gate = JobGate::with_config(1, 0);
    let first = gate.acquire().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), gate.acquire())
            .await
            .is_err(),
        "a second job must wait while the only slot is held"
    );
    drop(first);
    let second = tokio::time::timeout(Duration::from_secs(5), gate.acquire())
        .await
        .expect("dropping the permit must release the slot");
    drop(second);
}

#[tokio::test]
async fn gate_allows_the_configured_number_of_parallel_jobs() {
    let gate = JobGate::with_config(2, 0);
    let first = gate.acquire().await;
    let second = gate.acquire().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), gate.acquire())
            .await
            .is_err(),
        "a third job must wait once both slots are held"
    );
    drop(first);
    drop(second);
}

#[tokio::test]
async fn memory_floor_zero_never_waits() {
    let gate = JobGate::with_config_and_wait(1, 0, Duration::from_secs(3600));
    let permit = tokio::time::timeout(Duration::from_millis(200), gate.acquire())
        .await
        .expect("no memory wait when the floor is disabled");
    drop(permit);
}

#[tokio::test]
async fn memory_wait_is_bounded() {
    // A floor no machine can meet: acquire must return after the (shortened)
    // memory wait instead of blocking forever.
    let gate = JobGate::with_config_and_wait(1, u64::MAX, Duration::from_millis(50));
    let start = Instant::now();
    let permit = tokio::time::timeout(Duration::from_secs(5), gate.acquire())
        .await
        .expect("the memory wait must be bounded");
    assert!(start.elapsed() >= Duration::from_millis(50));
    drop(permit);
}

#[tokio::test]
async fn cancelled_gate_waiter_aborts_without_consuming_a_slot() {
    // Regression: a reindex queued behind a long-running job parked on the
    // gate holding its store handles. A cancellation while queued must abort
    // the wait promptly and leave the slot untouched.
    let gate = JobGate::with_config(1, 0);
    let held = gate.acquire().await;
    let token = CancellationToken::new();
    let canceller = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        canceller.cancel();
    });

    let start = Instant::now();
    let outcome = gate.acquire_or_cancel(&token).await;
    assert!(
        outcome.is_none(),
        "a cancelled waiter must not receive a permit"
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "cancellation must abort the wait promptly"
    );

    drop(held);
    // The slot is still free: the cancelled wait never consumed it.
    assert!(gate
        .acquire_or_cancel(&CancellationToken::new())
        .await
        .is_some());
}

#[tokio::test]
async fn pre_cancelled_token_never_takes_a_slot() {
    let gate = JobGate::with_config(1, 0);
    let token = CancellationToken::new();
    token.cancel();
    assert!(gate.acquire_or_cancel(&token).await.is_none());
    assert!(gate
        .acquire_or_cancel(&CancellationToken::new())
        .await
        .is_some());
}

#[tokio::test]
async fn uncancelled_token_proceeds_through_the_gate() {
    let gate = JobGate::with_config(2, 0);
    let token = CancellationToken::new();
    assert!(gate.acquire_or_cancel(&token).await.is_some());
    assert!(gate.acquire_or_cancel(&token).await.is_some());
}

/// Todo #317, defect E: the reserved interactive slot must let a recently
/// queried repo's job start while every background slot is held — the
/// incident's warmup storm must not starve the repo an audit is waiting on.
#[tokio::test]
async fn interactive_job_bypasses_a_full_background_queue() {
    let gate = JobGate::with_config(1, 0);
    gate.set_interactive_oracle(std::sync::Arc::new(|alias| alias == "audited"));
    // The warmup storm: the one background slot is held by an idle repo.
    let _warmup = gate
        .acquire_for(Some("idle"), &CancellationToken::new())
        .await;

    let interactive = tokio::time::timeout(
        Duration::from_millis(500),
        gate.acquire_for(Some("audited"), &CancellationToken::new()),
    )
    .await
    .expect("an interactive job must not queue behind a full background gate")
    .expect("uncancelled acquire must grant");
    drop(interactive);
    drop(_warmup);
}

/// The reserve is for interactive jobs only: with every background slot
/// held, a second background job still waits even though the union
/// semaphore has the reserved permit free.
#[tokio::test]
async fn background_jobs_cannot_take_the_reserved_slot() {
    let gate = JobGate::with_config(1, 0);
    let held = gate.acquire().await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            gate.acquire_or_cancel(&CancellationToken::new())
        )
        .await
        .is_err(),
        "a second background job must wait while the only background slot is held"
    );
    drop(held);
}

/// A background waiter cancelled between its two acquisitions must hand
/// the background slot back — a leaked class slot would permanently shrink
/// the background budget.
#[tokio::test]
async fn cancelled_background_waiter_releases_its_class_slot() {
    let gate = JobGate::with_config(2, 0);
    gate.set_interactive_oracle(std::sync::Arc::new(|alias| alias == "hot"));
    // Three interactive holders fill the union (index_jobs + 1 = 3), so a
    // background job takes its class slot and then waits on the union.
    let h1 = gate
        .acquire_for(Some("hot"), &CancellationToken::new())
        .await;
    let h2 = gate
        .acquire_for(Some("hot"), &CancellationToken::new())
        .await;
    let h3 = gate
        .acquire_for(Some("hot"), &CancellationToken::new())
        .await;
    assert!(h1.is_some() && h2.is_some() && h3.is_some());

    let token = CancellationToken::new();
    let canceller = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        canceller.cancel();
    });
    assert!(
        gate.acquire_for(Some("idle"), &token).await.is_none(),
        "the cancelled background waiter must not receive a permit"
    );
    drop((h1, h2, h3));
    // Both background slots must be free again: the cancelled waiter's class
    // slot was released, not leaked.
    let a = gate.acquire_or_cancel(&CancellationToken::new()).await;
    let b = gate.acquire_or_cancel(&CancellationToken::new()).await;
    assert!(
        a.is_some() && b.is_some(),
        "background budget must be intact"
    );
}
