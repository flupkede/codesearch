use super::*;
use serial_test::serial;
use std::io::Write;

#[tokio::test]
async fn try_open_stores_attaches_the_serve_job_gate() {
    // Serve-opened stores must carry the same process-wide gate as the
    // ServeState, so cold opens, warmup and FSW refreshes all draw from one
    // heavy-job budget (CODESEARCH_INDEX_JOBS).
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("repo").join(DB_DIR_NAME);
    let state = std::sync::Arc::new(ServeState::new(ReposConfig::default(), None));

    let stores = match state
        .try_open_stores("repo", &db_path, true, false, None)
        .expect("a fresh repo must open in write mode")
    {
        OpenedStores::Write(s) => s,
        OpenedStores::Readonly(_) => panic!("allow_create=true must open write mode"),
    };

    let store_gate = stores
        .job_gate
        .as_ref()
        .expect("serve-opened stores must carry the job gate");
    assert!(
        std::sync::Arc::ptr_eq(store_gate, &state.job_gate),
        "the store gate must be the ServeState gate"
    );
}

#[test]
fn test_api_key_matches() {
    assert!(api_key_matches("secret-key", "secret-key"));
    assert!(!api_key_matches("secret-key", "secret-keX"));
    assert!(!api_key_matches("secret", "secret-key")); // different length
    assert!(!api_key_matches("", "secret-key"));
    assert!(api_key_matches("", "")); // both empty digests are equal
                                      // Case-sensitive and exact.
    assert!(!api_key_matches("Secret-Key", "secret-key"));
}

#[test]
fn rest_service_drop_does_not_touch_active_sessions() {
    // Per-request REST services (built via make_service for /search /find
    // /explore /chunk, NOT the serve MCP session factory) must never touch
    // active_sessions: their Drop must NOT decrement the counter, or it
    // underflows to u64::MAX. Regression guard for the tracks_session fix.
    let state = std::sync::Arc::new(ServeState::new(ReposConfig::default(), None));
    {
        let _svc = crate::mcp::CodesearchService::new_for_serve(state.clone()).unwrap();
    }
    assert_eq!(
        state.active_session_count(),
        0,
        "REST service drop underflowed active_sessions"
    );
}

#[tokio::test]
#[serial]
async fn get_chunk_routes_mounted_remote_projects_through_federation() {
    // todo #153: `get_chunk(project="<peer>/<alias>", chunk_id=…)` must route
    // through the federated fetch exactly like search's project-level
    // federation, instead of dying in local routing with "Unknown alias".
    // The peer URL here is unreachable, so the correctly routed answer is the
    // federation failure message — "Unknown alias" means the routing did not
    // happen.
    let mut config = ReposConfig::default();
    config.remotes.insert(
        "cloud".to_string(),
        crate::db_discovery::repos::RemotePeer {
            url: "http://127.0.0.1:1".to_string(),
            api_key: "test-key".to_string(),
            api_key_env: None,
            group: None,
            timeout_secs: None,
        },
    );
    config.remote_mounts.push("cloud/bynder".to_string());
    // Hermetic config: persist to a temp file and pass the override, so
    // `reload_if_changed` reads THIS config — not the developer's real
    // ~/.codesearch/repos.json (which would leak real peers into the test).
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file)));
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    let _env =
        crate::testing::EnvRestore::set(&[(crate::constants::REMOTE_PEER_RETRY_BACKOFF_ENV, "1")]);
    let req = crate::mcp::types::GetChunkRequest {
        chunk_id: 2058,
        chunk_ref: None,
        context_lines: None,
        project: Some("cloud/bynder".to_string()),
        group: None,
        cwd: None,
    };
    let res = service
        .get_chunk(rmcp::handler::server::wrapper::Parameters(req))
        .await
        .expect("handler must not error");
    let text = match res.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        text.contains("Could not fetch chunk from remote peer 'cloud'"),
        "get_chunk must route mounted remote projects to the peer, got: {text}"
    );
    assert!(
        !text.contains("Unknown alias"),
        "a mounted remote project is not a local alias — routing failed: {text}"
    );
}

#[test]
fn idle_mcp_sessions_are_bounded_to_reap_after_30_minutes() {
    // The idle-reap fix is exactly this configuration: keep_alive=None
    // assumed TCP liveness would collect wedged sessions, but a stuck
    // request keeps its socket and its FIFO-serialized worker alive
    // indefinitely (observed active_sessions=4 with a single client).
    // The bound must stay a plain half hour — far beyond any human pause in
    // local interactive use, yet a guarantee the session eventually goes
    // away without a serve restart.
    let manager = crate::serve::session_manager_with_idle_reap();
    assert_eq!(
        manager.session_config.keep_alive,
        Some(std::time::Duration::from_secs(
            crate::constants::MCP_IDLE_SESSION_SECS
        )),
        "the reap bound must be configured on the rmcp session manager"
    );
    assert_eq!(
        crate::constants::MCP_IDLE_SESSION_SECS,
        30 * 60,
        "the reap bound must stay at thirty minutes"
    );
}

#[test]
fn shutdown_drain_notice_bounds_the_pause_and_forbids_the_reflex_ctrl_c() {
    // The notice exists because the ~3 s drain after `q` reads as a hang
    // from the restored terminal, and the reflex second Ctrl-C hard-kills
    // serve mid-drain (raw mode is already off, so it IS delivered). Every
    // element matters: the bounded wait, the session count, and the
    // explicit "exits by itself".
    let quiet = crate::serve::tui::shutdown_drain_notice(0);
    assert_eq!(
        quiet, "🛑 Shutting down…",
        "no sessions — no drain to explain"
    );

    let draining = crate::serve::tui::shutdown_drain_notice(4);
    assert!(
        draining.contains("4 open MCP session(s)"),
        "the count of draining sessions must be named, got: {draining}"
    );
    assert!(
        draining.contains("~3 s"),
        "the visibly bounded wait is the whole point, got: {draining}"
    );
    assert!(
        draining.contains("exiting by itself"),
        "the user must be told NOT to intervene, got: {draining}"
    );
}

#[test]
fn tracked_session_drop_balances_active_sessions() {
    // A genuine MCP session increments on connect and the serve factory
    // marks it tracked, so Drop decrements and the counter returns to 0.
    let state = std::sync::Arc::new(ServeState::new(ReposConfig::default(), None));
    let _id = state.session_connected();
    {
        let mut svc = crate::mcp::CodesearchService::new_for_serve(state.clone()).unwrap();
        svc.mark_session_tracked();
    }
    assert_eq!(
        state.active_session_count(),
        0,
        "tracked session did not balance"
    );
}

#[tokio::test]
async fn await_fsw_shutdown_joins_exited_task_and_removes_entry() {
    // `await_fsw_shutdown` must (a) remove the alias from `fsw_tasks` and
    // (b) actually await (join) the task to completion — not just drop the
    // handle. We prove the join happened by observing a side-effect the
    // task sets on exit. Regression guard for the Windows DB-delete fix:
    // if someone removes the join, the LMDB env stays open and the task's
    // Arc<SharedStores> clone keeps the mmap handle locked on Windows.
    let state = ServeState::new(ReposConfig::default(), None);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_clone = done.clone();
    let handle = tokio::spawn(async move {
        // Yield once so the task isn't already-finished at insert time.
        tokio::task::yield_now().await;
        done_clone.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    state.fsw_tasks.insert("repo-x".to_string(), handle);
    state.await_fsw_shutdown("repo-x").await;
    assert!(
        !state.fsw_tasks.contains_key("repo-x"),
        "fsw_tasks entry not removed"
    );
    assert!(
        done.load(std::sync::atomic::Ordering::SeqCst),
        "FSW task was not joined to completion"
    );
}

#[tokio::test]
async fn await_fsw_shutdown_noop_on_missing_alias() {
    // A repo that never had an FSW task (Warm/Readonly/Conflicted) must
    // not panic — the map lookup is the no-op guard.
    let state = ServeState::new(ReposConfig::default(), None);
    state.await_fsw_shutdown("never-spawned").await;
    assert!(state.fsw_tasks.is_empty());
}

/// A blocked watcher start must not pin the FSW task past the eviction
/// join: once the cancel token fires, the task returns within the
/// cooperative window while the blocking start is still running (todo #330).
#[tokio::test]
async fn fsw_start_blocked_by_a_slow_watcher_returns_on_cancel_within_the_join_window() {
    let tmp = tempfile::tempdir().unwrap();
    let mut watcher = crate::watch::FileWatcher::new(tmp.path().to_path_buf());
    let release = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    watcher.set_start_delay_for_tests(release.clone());
    let watcher = std::sync::Arc::new(tokio::sync::Mutex::new(watcher));
    let token = tokio_util::sync::CancellationToken::new();

    let task = tokio::spawn({
        let watcher = watcher.clone();
        let token = token.clone();
        async move {
            IndexManager::start_watcher_cancellable(
                watcher,
                crate::constants::DEFAULT_FSW_DEBOUNCE_MS,
                &token,
                "delayed-start",
            )
            .await
        }
    });

    // Let the task enter the blocking start (it spins until released).
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    token.cancel();

    let joined = tokio::time::timeout(
        std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
        task,
    )
    .await;
    assert!(
        joined.is_ok(),
        "task did not exit within the cooperative window while start was blocked"
    );
    assert!(
        joined.unwrap().unwrap().is_ok(),
        "cancelled start must not surface as an error"
    );
    release.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Eviction of a repo whose FSW holder outlives the cooperative join must
/// not wedge it: the eviction is deferred (the repo stays open and
/// queryable, nothing caches Conflicted), and a later sweep completes it
/// once the holder exits (todo #330).
#[tokio::test]
#[serial]
async fn eviction_of_a_repo_whose_holder_outlives_the_join_is_deferred_not_wedged() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = crate::cache::safe_canonicalize(tmp.path()).unwrap();
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(repo_path.clone(), Some("stuckevict".to_string()))
            .unwrap();
    }
    let db_path = repo_path.join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("stuckevict", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };

    // Write state + an FSW task that ignores its cancel token and holds a
    // stores clone — the wedge shape from the 2026-12-10 incident: the task's
    // env hold outlives the cooperative join.
    let token = tokio_util::sync::CancellationToken::new();
    state.repos.insert(
        "stuckevict".to_string(),
        RepoState::Write {
            stores: stores.clone(),
            index_manager: None,
            cancel_token: token.clone(),
        },
    );
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let released_clone = released.clone();
    let task_stores = stores.clone();
    state.fsw_tasks.insert(
        "stuckevict".to_string(),
        tokio::spawn(async move {
            let _held = task_stores;
            while !released_clone.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }),
    );
    drop(stores); // the state and the task now hold the env

    // Age the repo past the idle timeout.
    state.last_access.insert(
        "stuckevict".to_string(),
        Instant::now() - state.idle_timeout(),
    );

    // First sweep: the join times out → eviction deferred, repo stays open.
    let evicted = state.evict_idle_repos().await;
    assert!(
        evicted.is_empty(),
        "a holder outliving the join must defer eviction, got: {evicted:?}"
    );
    {
        let entry = state.repos.get("stuckevict");
        assert!(
            matches!(
                entry.as_ref().map(|e| e.value()),
                Some(RepoState::Warm { .. })
            ),
            "the deferred repo must be re-inserted as Warm — open and queryable, \
             with the next query re-arming FSW via the Warm→Write transition"
        );
    }
    // touch=false: serve from the cached Warm state without triggering the
    // Warm→Write FSW spawn (that path is pre-existing production behavior;
    // here it would pull an embedder into the test).
    state
        .get_or_open_stores("stuckevict", false)
        .await
        .expect("the deferred repo must stay queryable");

    // The holder exits → the next sweep completes the eviction.
    released.store(true, std::sync::atomic::Ordering::Relaxed);
    // The query above touched the idle clock; re-age it.
    state.last_access.insert(
        "stuckevict".to_string(),
        Instant::now() - state.idle_timeout(),
    );
    let evicted = state.evict_idle_repos().await;
    assert_eq!(evicted, vec!["stuckevict".to_string()]);
    assert!(
        state.repos.get("stuckevict").is_none(),
        "eviction must complete once the holder drops"
    );
    state
        .get_or_open_stores("stuckevict", true)
        .await
        .expect("the repo must reopen cleanly after the completed eviction");
}

/// A remove_repo landing inside the deferred-eviction join window must not
/// be undone by the re-insert: an unregistered alias gets no resurrected
/// state (that would be a live env holder the reaper never re-selects — no
/// last_access entry), and the orphaned state is dropped for the stuck
/// task's registration-gated self-clean to handle (todo #330 final review).
#[tokio::test]
#[serial]
async fn deferred_reinsert_dropped_when_the_alias_was_unregistered_during_the_join() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = crate::cache::safe_canonicalize(tmp.path()).unwrap();
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(repo_path.clone(), Some("rmrace".to_string()))
            .unwrap();
    }
    let db_path = repo_path.join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("rmrace", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };

    let token = tokio_util::sync::CancellationToken::new();
    state.repos.insert(
        "rmrace".to_string(),
        RepoState::Write {
            stores: stores.clone(),
            index_manager: None,
            cancel_token: token.clone(),
        },
    );
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let released_clone = released.clone();
    let task_stores = stores.clone();
    state.fsw_tasks.insert(
        "rmrace".to_string(),
        tokio::spawn(async move {
            let _held = task_stores;
            while !released_clone.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }),
    );
    drop(stores);

    // The rm landed mid-join: the alias is gone from the registration.
    {
        let mut cfg = state.config.write().unwrap();
        assert!(
            cfg.unregister_alias("rmrace"),
            "unregistration must succeed"
        );
    }

    state
        .last_access
        .insert("rmrace".to_string(), Instant::now() - state.idle_timeout());

    let evicted = state.evict_idle_repos().await;
    assert!(
        evicted.is_empty(),
        "an unregistered alias's deferred eviction completes nothing, got: {evicted:?}"
    );
    assert!(
        state.repos.get("rmrace").is_none(),
        "the orphaned state must be dropped, not resurrected"
    );
    assert!(
        !state.last_access.contains_key("rmrace"),
        "the ghost's idle clock must be dropped so no sweep re-selects it"
    );
    released.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[tokio::test]
async fn await_index_task_cancels_and_joins_indexing_task() {
    // FINDINGS #1: `remove_repo` stops an in-flight indexing pass via
    // `await_index_task`, which must (a) remove the alias from `index_tasks`,
    // (b) cancel the task's OWN token, and (c) actually await (join) the task
    // to completion — so the task's `Arc<SharedStores>` clone drops and the
    // LMDB mmap closes BEFORE the DB directory delete. Before BUG1, a
    // freshly-added repo's embed pass ran in a detached, untracked task that
    // ignored its token; this locks the tracking + cancellation + join.
    let state = ServeState::new(ReposConfig::default(), None);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_clone = done.clone();
    let token = CancellationToken::new();
    let token_clone = token.clone();
    let handle = tokio::spawn(async move {
        // Spin until cancelled — proving `await_index_task`'s `token.cancel()`
        // actually propagates to the task, not just that the task happened to
        // finish on its own.
        while !token_clone.is_cancelled() {
            tokio::task::yield_now().await;
        }
        done_clone.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    state.index_tasks.insert(
        "repo-x".to_string(),
        IndexTask {
            handle,
            token,
            db_path: std::path::PathBuf::from("/nonexistent-db"),
            started_at: Instant::now(),
        },
    );
    state.await_index_task("repo-x").await;
    assert!(
        !state.index_tasks.contains_key("repo-x"),
        "index_tasks entry not removed"
    );
    assert!(
        done.load(std::sync::atomic::Ordering::SeqCst),
        "indexing task was not cancelled + joined to completion"
    );
}

#[tokio::test]
async fn remove_repo_reports_db_deleted_when_delete_succeeds() {
    // FINDINGS #2: `remove_repo` must report the REAL DB-delete outcome, not
    // always "DB deleted". On the success path `RepoRemovalOutcome.db_deleted`
    // must be `true` and the directory gone from disk. Uses a config-path
    // override so the real `~/.codesearch/repos.json` is never touched.
    let (_tmp, repo_path, state) = state_with_repo("somerepo");
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    // Put a file in the DB dir so delete has real work.
    std::fs::write(db_path.join("data.mdb"), "fake").unwrap();

    let state = Arc::new(state);
    let outcome = state
        .remove_repo_with_budget(
            "somerepo",
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            false,
        )
        .await
        .expect("remove_repo should succeed on the happy path");

    assert!(outcome.db_deleted, "db_deleted must be true on success");
    assert!(
        outcome.db_delete_error.is_none(),
        "no delete error on success, got: {:?}",
        outcome.db_delete_error
    );
    assert!(!db_path.exists(), "DB directory must be removed from disk");
}

/// `remove_repo` must release a CACHE-ONLY shared env (the strong
/// process-lifetime cache — no live caller Arc) before deleting the DB dir.
///
/// Regression pin for the Windows handle-leak fix's wipe-flow wiring: without
/// the `close_shared_envs_under` call, the cached env keeps `data.mdb`/
/// `lock.mdb` open for the process lifetime — the delete burns its whole
/// retry budget on a sharing violation (Windows) and a `.removed-` tombstone
/// leaks until the next serve restart. Cross-platform signal:
/// `heed::env_closing_event` must be gone after the removal, which fails on
/// every OS when the hook is deleted, even where the unlink itself succeeds.
#[tokio::test]
#[serial_test::serial]
async fn remove_repo_releases_cache_only_shared_env_before_delete() {
    let (_tmp, repo_path, state) = state_with_repo("cachewipe");
    let db_path = repo_path.join(DB_DIR_NAME);

    // get_shared_scip_env creates db_path/scip and caches the env; dropping
    // our Arc leaves the cache as the only holder — the state a long-running
    // serve accumulates after the first query on every repo.
    let env = crate::symbols::get_shared_scip_env(&db_path).expect("shared scip env");
    drop(env);
    assert!(
        crate::lmdb_registry::open_holders_under(&db_path).is_empty(),
        "cache-only env must not report as a holder"
    );
    let scip_key = crate::cache::safe_canonicalize(&db_path.join("scip")).unwrap();
    assert!(
        heed::env_closing_event(&scip_key).is_some(),
        "precondition: the cached env is alive before the removal"
    );

    let state = Arc::new(state);
    let outcome = state
        .remove_repo_with_budget(
            "cachewipe",
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            false,
        )
        .await
        .expect("remove_repo");

    assert!(
        outcome.db_deleted,
        "cache-only env must be released before the delete, got: {:?}",
        outcome.db_delete_error
    );
    assert!(!db_path.exists(), "DB directory must be removed from disk");
    assert!(
        heed::env_closing_event(&scip_key).is_none(),
        "remove_repo must close the cache-only shared env — a surviving env \
         means the close_shared_envs_under hook is missing"
    );
}

/// `--keep-config` semantics through the serve endpoint: the files are gone
/// and the handles released exactly as in a full removal, but the repos.json
/// entry survives. The CLI delegates this mode instead of falling back to its
/// local path, which cannot release serve's LMDB mmap or FSW watch handle —
/// the worktree stayed undeletable until the idle eviction.
#[tokio::test]
async fn remove_repo_with_keep_config_releases_and_deletes_but_preserves_the_entry() {
    let (_tmp, repo_path, state) = state_with_repo("keepcfg");
    let state = Arc::new(state);
    let db_path = repo_path.join(DB_DIR_NAME);
    // Create the DB on disk and put a Write entry in the map — both must be
    // gone after the removal.
    let OpenedStores::Write(stores) = state
        .try_open_stores("keepcfg", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };
    state.repos.insert(
        "keepcfg".to_string(),
        RepoState::Write {
            stores,
            index_manager: None,
            cancel_token: CancellationToken::new(),
        },
    );

    let outcome = state
        .remove_repo_with_budget(
            "keepcfg",
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            true,
        )
        .await
        .expect("remove_repo_with_budget");

    assert!(
        outcome.db_deleted,
        "keep_config must still delete the DB files, got: {:?}",
        outcome.db_delete_error
    );
    assert!(!db_path.exists(), "DB directory must be removed from disk");
    assert!(
        !state.repos.contains_key("keepcfg"),
        "keep_config must still evict the repo from memory"
    );
    assert!(
        state.config_snapshot().repos.contains_key("keepcfg"),
        "keep_config must PRESERVE the repos.json entry"
    );
}

/// The wire format end to end: a real HTTP `DELETE /repos/{alias}?
/// keep_config=true` through a real router must reach the removal as
/// keep_config=true. Without this the Query→struct link is untested — a
/// renamed field would make axum's Query silently drop the unknown param
/// (serde default, no deny_unknown_fields), serve would unregister anyway,
/// and every test would stay green with the defect back.
#[tokio::test]
async fn remove_repo_endpoint_keep_config_query_preserves_the_entry() {
    let (_tmp, repo_path, state) = state_with_repo("wire");
    let state = Arc::new(state);
    let db_path = repo_path.join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("wire", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };
    state.repos.insert(
        "wire".to_string(),
        RepoState::Write {
            stores,
            index_manager: None,
            cancel_token: CancellationToken::new(),
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new()
        .route(
            "/repos/{alias}",
            axum::routing::delete(crate::serve::remove_repo_handler),
        )
        .with_state(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let resp = reqwest::Client::new()
        .delete(format!(
            "http://127.0.0.1:{port}/repos/wire?keep_config=true"
        ))
        .send()
        .await
        .expect("DELETE must reach the stand-in router");
    assert!(resp.status().is_success(), "status: {}", resp.status());
    let body: serde_json::Value = resp.json().await.expect("JSON body");
    assert_eq!(body["keep_config"], serde_json::json!(true));
    assert!(
        state.config_snapshot().repos.contains_key("wire"),
        "the keep_config query string must preserve the config entry"
    );
    assert!(
        !state.repos.contains_key("wire"),
        "the repo must still be evicted from memory"
    );
    assert!(!db_path.exists(), "the DB dir must still be deleted");
}

#[tokio::test]
async fn remove_repo_reports_db_locked_when_delete_fails() {
    // FINDINGS #2: when the DB path CANNOT be removed, `RepoRemovalOutcome`
    // must honestly report `db_deleted == false` plus a reason — NOT claim
    // success (the BUG2 "always Ok" swallow). We force a deterministic,
    // cross-platform delete failure by making `db_path` a regular file
    // (`remove_dir_all` errors on a non-directory), exercising the retry
    // loop's failure branch without depending on OS file-locking quirks.
    let (_tmp, repo_path, state) = state_with_repo("somerepo");
    // db_path is a FILE, not a directory -> remove_dir_all fails every retry.
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::write(&db_path, "not a directory").unwrap();

    let state = Arc::new(state);
    let outcome = state
        .remove_repo_with_budget(
            "somerepo",
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            false,
        )
        .await
        .expect("remove_repo returns Ok(outcome); delete failure is non-fatal");

    assert!(
        !outcome.db_deleted,
        "db_deleted must be false when the delete fails"
    );
    assert!(
        outcome.db_delete_error.is_some(),
        "a delete error reason must be present on failure"
    );
}

#[tokio::test]
async fn remove_repo_quarantines_db_dir_when_delete_budget_expires() {
    // When the delete budget expires (external holder: another process, an
    // AV scanner), the directory used to stay in place as a "valid" index —
    // the next registration adopted its stale metadata and chunk stores as a
    // false readiness, and re-registration against that legacy data ended in
    // arroy EINVAL (the pilot's bare-stamp repos). The quarantine rename
    // makes a fresh registration build from scratch; the quarantined sibling
    // stays for manual cleanup, same convention as .codesearch.db.bak-*.
    let (_tmp, repo_path, state) = state_with_repo("ghostrepo");
    // db_path is a FILE: remove_dir_all fails every retry with a non-lock
    // error, deterministically exhausting the budget branch on every OS.
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::write(&db_path, "not a directory").unwrap();

    let state = Arc::new(state);
    let outcome = state
        .remove_repo_with_budget(
            "ghostrepo",
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            false,
        )
        .await
        .expect("remove_repo returns Ok(outcome); delete failure is non-fatal");

    assert!(!outcome.db_deleted);
    let quarantine = outcome
        .db_quarantined
        .expect("a surviving db path must be quarantined, not left in place");
    assert!(!db_path.exists(), "the original db path must be gone");
    assert!(quarantine.exists(), "the quarantined sibling must exist");
    assert!(
        quarantine
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".codesearch.db.removed-"),
        "quarantine follows the <DB_DIR_NAME>.removed-* convention: {}",
        quarantine.display()
    );
}

#[tokio::test]
async fn delete_repo_http_mapping_reports_a_quarantined_db_honestly() {
    // The DELETE /repos/{alias} payload must not read "removed" when the DB
    // dir survived the delete budget: the caller (an operator or an agent
    // driving /repos) decides whether the disk still holds a stale index by
    // `status` and `db_quarantined`. The quarantine outcome itself is pinned
    // by remove_repo_quarantines_db_dir_when_delete_budget_expires; this
    // pins its HTTP mapping.
    let (_tmp, repo_path, state) = state_with_repo("qmap");
    let state = Arc::new(state);
    // A FILE as the db path: remove_dir_all fails every retry with a
    // non-lock error, deterministically exhausting the budget into the
    // quarantine branch on every OS.
    std::fs::write(repo_path.join(DB_DIR_NAME), "not a directory").unwrap();

    let (status, body) = crate::serve::remove_repo_handler(
        axum::extract::Path("qmap".to_string()),
        axum::extract::Query(crate::serve::RemoveRepoParams::default()),
        axum::extract::State(state),
    )
    .await;

    assert_eq!(status, axum::http::StatusCode::OK, "got body: {body:?}");
    assert_eq!(
        body["status"], "removed_db_quarantined",
        "the status must name the honest outcome, got: {body:?}"
    );
    assert_eq!(
        body["db_deleted"], false,
        "a quarantined dir was NOT deleted, got: {body:?}"
    );
    let quarantine = body["db_quarantined"]
        .as_str()
        .expect("db_quarantined must be a string path")
        .to_string();
    assert!(
        quarantine.contains(&format!("{DB_DIR_NAME}.removed-")),
        "the payload must point at the quarantined sibling, got: {quarantine}"
    );
}

#[test]
fn sweep_removes_quarantine_remnants_and_leaves_everything_else() {
    // The quarantine rename leaves the survivor "for manual cleanup", and
    // manual cleanup never happens — every budget-expired delete leaked a
    // full stale index copy forever. The startup sweep is the cleanup:
    // by serve start the previous session's external holders are gone, so
    // the tombstone has no readers left to protect.
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    let remnant = repo.join(format!("{DB_DIR_NAME}.removed-1700000000000"));
    std::fs::create_dir_all(&remnant).unwrap();
    std::fs::write(remnant.join("metadata.json"), "{}").unwrap();
    let live_db = repo.join(DB_DIR_NAME);
    std::fs::create_dir_all(&live_db).unwrap();
    // Similar name, different prefix family — must not be touched.
    let other = repo.join("notes.removed-manual");
    std::fs::create_dir_all(&other).unwrap();

    crate::serve::sweep_quarantined_db_remnants(std::slice::from_ref(&repo));

    assert!(
        !remnant.exists(),
        "the .codesearch.db.removed-* sibling must be swept"
    );
    assert!(live_db.exists(), "the live db dir must stay untouched");
    assert!(
        other.exists(),
        "unrelated .removed names must not be touched"
    );

    // A repo path that cannot be listed warns but does not panic.
    let missing = tmp.path().join("gone");
    crate::serve::sweep_quarantined_db_remnants(&[missing]);
}

#[test]
fn remove_orphaned_db_dir_deletes_a_present_directory() {
    // Regression guard for the self-cleanup backstop: when a background
    // indexing task finishes an uninterruptible `build_index` for an alias
    // that was removed mid-build, its post-build guard drops its stores
    // handle and calls `remove_orphaned_db_dir` to delete the now-orphaned
    // `.codesearch.db` directory. Without this mechanism the dir would stay
    // locked (and on disk) until a serve restart.
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(db_path.join("data.mdb"), "fake").unwrap();

    ServeState::remove_orphaned_db_dir("orphan", &db_path);

    assert!(
        !db_path.exists(),
        "self-cleanup must delete the orphaned DB directory"
    );
}

#[test]
fn remove_orphaned_db_dir_handles_already_gone() {
    // The self-cleanup runs concurrently with `remove_repo`'s own delete
    // loop; the loop may win the race and delete the dir first, so by the
    // time the detached task's guard calls `remove_orphaned_db_dir` the
    // path is already gone. That must not panic or surface a spurious
    // error — it is a no-op debug-log path.
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join(DB_DIR_NAME).join("never-existed");
    assert!(!db_path.exists());

    // Must not panic; the already-gone path stays gone.
    ServeState::remove_orphaned_db_dir("orphan", &db_path);
    assert!(!db_path.exists());
}

/// End-to-end regression for PR #179: when `remove_repo` lands while a
/// `build_index` is still inside its uninterruptible `spawn_blocking` phase,
/// the orphaned `.codesearch.db` dir must still end up deleted — by the build
/// task's post-build self-cleanup guard (`remove_orphaned_db_dir`), which runs
/// after the blocking work returns. Unlike
/// `await_index_task_cancels_and_joins_indexing_task` (which plants a
/// cooperatively-cancellable async yield-loop) and unlike the
/// `remove_orphaned_db_dir_*` unit tests (which call the guard directly), this
/// plants a `spawn_blocking`-based task and drives the full `remove_repo` path
/// while that blocking work is still in flight.
#[tokio::test]
async fn remove_repo_during_active_build_self_cleans_db_dir() {
    let (_tmp, repo_path, state) = state_with_repo("buildrepo");
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    // Seed a file so the dir is non-empty and delete is real work.
    std::fs::write(db_path.join("data.mdb"), "fake").unwrap();

    // Plant an indexing task that mimics a real build_index: an uninterruptible
    // `spawn_blocking` phase (tokio cannot cancel it mid-sleep via the token),
    // followed by the PR #179 post-build self-cleanup guard.
    let token = CancellationToken::new();
    let db_path_for_cleanup = db_path.clone();
    let handle = tokio::spawn(async move {
        // build_index's synchronous arroy HNSW build runs on the blocking pool
        // and has no cancellation point tokio can interrupt.
        let _ = tokio::task::spawn_blocking(|| {
            std::thread::sleep(std::time::Duration::from_millis(300));
        })
        .await;
        // Post-build guard: the alias was removed mid-build, so the dir is
        // orphaned — self-clean it now that the build's handles are released.
        ServeState::remove_orphaned_db_dir("buildrepo", &db_path_for_cleanup);
    });
    state.index_tasks.insert(
        "buildrepo".to_string(),
        IndexTask {
            handle,
            token,
            db_path: db_path.clone(),
            started_at: Instant::now(),
        },
    );

    // remove_repo lands WHILE the spawn_blocking build is still sleeping.
    let state = Arc::new(state);
    let outcome = state
        .remove_repo_with_budget(
            "buildrepo",
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            false,
        )
        .await
        .expect("remove_repo should succeed");
    // Safety margin in case await_index_task's bounded join detached the task.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    assert!(
        outcome.db_deleted,
        "remove_repo must report db_deleted=true; got error: {:?}",
        outcome.db_delete_error
    );
    assert!(
        !db_path.exists(),
        "orphaned .codesearch.db dir must be self-cleaned after a mid-build remove"
    );
}

#[test]
#[allow(clippy::io_other_error)] // synthetic errors with literal messages
fn is_db_locked_error_classifies_lock_and_non_lock_errors() {
    // `remove_repo`'s deadline-bounded delete retry only retries lock-class
    // errors (Windows sharing/lock violation / access-denied, or a message
    // hinting the dir is in use). A permanent failure — e.g. a NotFound, or
    // the dir actually being a regular file — must NOT be retried, so it
    // surfaces immediately instead of burning the retry budget.
    use std::io;

    // Permanent: NotFound (dir already gone) -> not a lock.
    assert!(!ServeState::is_db_locked_error(&io::Error::from(
        io::ErrorKind::NotFound
    )));
    // Lock-class: Windows ERROR_SHARING_VIOLATION (32) / ERROR_LOCK_VIOLATION
    // (33) raw codes -> retried (raw_os_error is platform-independent here).
    assert!(ServeState::is_db_locked_error(
        &io::Error::from_raw_os_error(32)
    ));
    assert!(ServeState::is_db_locked_error(
        &io::Error::from_raw_os_error(33)
    ));
    // Lock-class by message hint (cross-platform fallback).
    assert!(ServeState::is_db_locked_error(&io::Error::new(
        io::ErrorKind::Other,
        "The process cannot access the file because it is being used by another process"
    )));
    // Permanent: a non-lock message -> not retried.
    assert!(!ServeState::is_db_locked_error(&io::Error::new(
        io::ErrorKind::Other,
        "not a directory"
    )));
}

/// Open a real registered LMDB env at `path` — the same holder shape
/// `remove_repo`'s lock-class retry waits on (a live `TrackedEnv` keeps the
/// mmap file handles on Windows and its registry slot everywhere).
fn open_test_lmdb_env(
    path: &std::path::Path,
    description: &str,
) -> crate::lmdb_registry::TrackedEnv {
    let mut opts = heed::EnvOpenOptions::new();
    opts.map_size(1024 * 1024).max_dbs(1);
    unsafe { opts.flags(crate::lmdb_registry::BASE_ENV_FLAGS) };
    unsafe { crate::lmdb_registry::TrackedEnv::open(&opts, path, description).unwrap() }
}

/// `await_lmdb_release` returns empty once the last in-process holder drops,
/// and does NOT return early while the holder is alive. A spawned dropper
/// releases the env after 200 ms; the helper (deadline 5 s) must observe the
/// drain. The elapsed lower bound only rules out an instant-return bug —
/// it cannot flake, since the env provably lived that long.
#[tokio::test]
async fn await_lmdb_release_drains_after_holder_drops() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();

    let env = open_test_lmdb_env(&db_path, "transient-search-holder");
    let held_from = std::time::Instant::now();
    // Drop the env from a spawned task after a short delay — mimics an
    // in-flight search finishing and dropping its Arc<SharedStores>.
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(env);
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let remaining = ServeState::await_lmdb_release(&db_path, deadline).await;

    assert!(
        remaining.is_empty(),
        "helper must report a full drain, still sees: {remaining:?}"
    );
    assert!(
        held_from.elapsed() >= std::time::Duration::from_millis(200),
        "helper returned before the holder actually dropped — early-return bug"
    );
}

/// The budget-expiry arm: a holder that never releases must not hang the
/// helper past its deadline — it returns the surviving holder descriptions so
/// `remove_repo` can log exactly who outlived the budget.
#[tokio::test]
async fn await_lmdb_release_returns_holders_at_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();

    let _env = open_test_lmdb_env(&db_path, "stuck-embed-pass");

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(150);
    // Outer bound so a regression to an unbounded loop fails the test fast
    // instead of hanging the suite.
    let remaining = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        ServeState::await_lmdb_release(&db_path, deadline),
    )
    .await
    .expect("helper must return at its deadline, not hang");

    assert_eq!(
        remaining,
        vec!["stuck-embed-pass".to_string()],
        "deadline expiry must carry the surviving holder's description"
    );
}

#[test]
fn is_alias_live_reflects_config_and_cancellation() {
    // FINDINGS #4: the resurrection guard. A detached indexing task must
    // NOT restart the FSW / rebuild the index for an alias that has been
    // removed. `is_alias_live` is the conjunction of "not cancelled" and
    // "alias still resolves in config"; the indexing tasks gate
    // build_index/restart_fsw on it. Here we lock all three states.
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("repo");
    std::fs::create_dir(&repo_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("repo".to_string()))
        .unwrap();
    let state = ServeState::new(config, None);

    let live = CancellationToken::new();
    let dead = CancellationToken::new();
    dead.cancel();

    // (a) registered + live token -> live
    assert!(
        state.is_alias_live("repo", &live),
        "registered alias with a live token must be live"
    );
    // (b) registered but token cancelled -> NOT live (cancellation wins)
    assert!(
        !state.is_alias_live("repo", &dead),
        "a cancelled token must make the alias not-live (resurrection guard)"
    );
    // (c) not registered + live token -> NOT live
    assert!(
        !state.is_alias_live("ghost", &live),
        "an unregistered alias must never be live"
    );
}

/// Regression guard: `GET /remotes` must NEVER expose a peer's `api_key`.
///
/// `RemotePeerInfo` is a dedicated projection struct with no `api_key`
/// field — serde cannot serialize a field that doesn't exist, so the
/// shared secret cannot leak even by accident. This test locks that
/// defense-in-depth: if a future change adds an `api_key` field to
/// `RemotePeerInfo` (or otherwise lets the key into the response shape),
/// this assertion fails.
#[test]
fn remote_peer_info_never_serializes_api_key() {
    use crate::db_discovery::repos::RemotePeer;

    // Build a peer carrying a real-looking secret, exactly as it lives in
    // repos.json, then project it the same way `remotes_handler` does.
    let peer = RemotePeer {
        url: "https://codesearch-serve.example.internal".to_string(),
        api_key: "supersecret-LEAK-MARKER-do-not-serialize".to_string(),
        api_key_env: None,
        group: Some("all".to_string()),
        timeout_secs: Some(90),
    };
    let info = RemotePeerInfo {
        alias: "cloud".to_string(),
        url: peer.url.clone(),
        group: peer.group.clone(),
        timeout_secs: peer.timeout_secs,
        api_key_env: peer.api_key_env.clone(),
    };

    let json = serde_json::to_string(&info).expect("RemotePeerInfo must serialize");

    // The four whitelisted fields are present:
    assert!(json.contains("cloud"), "alias missing: {json}");
    assert!(
        json.contains("codesearch-serve.example.internal"),
        "url missing: {json}"
    );
    assert!(json.contains("all"), "group missing: {json}");
    assert!(json.contains("90"), "timeout_secs missing: {json}");

    // The secret is NOT present — neither the field name nor the value:
    assert!(
        !json.contains("api_key"),
        "api_key FIELD leaked into /remotes response shape: {json}"
    );
    assert!(
        !json.contains("supersecret-LEAK-MARKER"),
        "api_key VALUE leaked into /remotes response: {json}"
    );
}

fn state_with_config(config: ReposConfig) -> ServeState {
    // Use a temp file override so reload_if_changed doesn't see the real repos.json
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    ServeState::new(config, Some(config_file))
}

/// Common single-repo test scaffolding: a temp dir (kept alive for the test
/// lifetime — unlike `state_with_config`, which drops its `TempDir` on return),
/// a `repos.json` inside it, an empty repo dir at `<tmp>/<alias>`, a
/// `ReposConfig` with that repo registered under `alias`, and a `ServeState`
/// wired to the config file. Returns `(tmp, repo_path, state)`.
///
/// Callers that need to seed a `.codesearch.db` inside the repo do so from the
/// returned `repo_path` after this call.
pub(crate) fn state_with_repo(alias: &str) -> (tempfile::TempDir, std::path::PathBuf, ServeState) {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    let repo_path = tmp.path().join(alias);
    std::fs::create_dir(&repo_path).unwrap();
    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some(alias.to_string()))
        .unwrap();
    config.save_to(&config_file).unwrap();
    let state = ServeState::new(config, Some(config_file));
    (tmp, repo_path, state)
}

/// `reaper_sweep` persists the last-use sidecar to codesearch_home(); a test
/// state must never write the operator's real `~/.codesearch` — a suite run
/// wiped the operator's access_times.json this way and the next serve boot
/// warmed nothing. Isolate the home before any sweep call; callers must be
/// `#[serial]` (the EnvRestore contract: env mutation races every reader).
fn isolated_codesearch_home() -> (tempfile::TempDir, crate::testing::EnvRestore) {
    let tmp = tempfile::tempdir().unwrap();
    let guard = crate::testing::EnvRestore::set(&[(
        codesearch_core::constants::CODESEARCH_HOME_ENV,
        tmp.path().to_str().expect("tempdir path is utf-8"),
    )]);
    (tmp, guard)
}

#[tokio::test]
async fn missing_db_not_cached_as_conflicted() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("testalias".to_string()))
        .unwrap();

    let state = state_with_config(config);

    // First call: DB missing → error, NOT cached as Conflicted
    let err = match state.get_or_open_stores("testalias", true).await {
        Err(e) => e,
        Ok(_) => panic!("expected error for missing DB"),
    };
    assert!(
        err.contains("Database not found"),
        "expected 'not found', got: {}",
        err
    );
    assert!(!state.repos.contains_key("testalias"));

    // Recreate the DB directory + metadata so the next call succeeds.
    // Deliberately do NOT open SharedStores directly here: the reopen below
    // (get_or_open_stores → try_open_stores) creates the LMDB env itself
    // (proven by `try_open_stores_creates_db_for_brand_new_repo`). Opening
    // it directly first would open the same LMDB env twice in one process,
    // which the AGENTS.md LMDB rule forbids; on Linux the first env is not
    // always released before the reopen, making this test flaky. One open =
    // deterministic.
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir(&db_path).unwrap();
    let meta = db_path.join("metadata.json");
    let mut f = std::fs::File::create(&meta).unwrap();
    write!(f, "{{\"dimensions\":384}}").unwrap();
    drop(f);

    // Second call: should succeed without restart
    let res = state.get_or_open_stores("testalias", true).await;
    assert!(res.is_ok(), "expected ok after recreating DB, got: Err");
}

/// Pin for the cold-open single-flight (todo #131): a second opener must PARK
/// on the per-alias open lock instead of racing into `try_open_stores` and
/// tripping the LMDB double-open guard. Deterministic: every step before the
/// lock acquire is synchronous, so one yield lets the spawned task reach the
/// lock await; on revert (no single-flight) the whole call completes on that
/// same poll and the `!is_finished()` assertion fails.
#[tokio::test]
async fn cold_open_parks_second_opener_behind_alias_lock() {
    let (_tmp, _repo_path, state) = state_with_repo("testalias");
    let state = std::sync::Arc::new(state);

    // Hold the alias open lock like an in-flight cold open would.
    let alias_lock = state.open_lock("testalias");
    let guard = alias_lock.lock().await;

    let s2 = std::sync::Arc::clone(&state);
    let task = tokio::spawn(async move { s2.get_or_open_stores("testalias", true).await });

    tokio::task::yield_now().await;
    assert!(
        !task.is_finished(),
        "second opener must park on the alias open lock, not run (and fail) concurrently"
    );

    drop(guard);
    let res = task.await.unwrap();
    // No DB seeded → the parked opener resumes and fails with the ordinary
    // missing-DB error; what matters is that it ran to completion AFTER the
    // lock was released, never concurrently.
    assert!(
        res.is_err(),
        "expected the ordinary missing-DB error after the lock was released"
    );
}

/// Invariant: N concurrent cold opens of the same repo must all succeed and
/// share ONE stores Arc (single open, everyone else hits the cache re-check).
/// Pre-single-flight this race could produce the LMDB double-open error on
/// the losers; with it, exactly one opener reaches `try_open_stores`.
#[tokio::test]
async fn concurrent_cold_opens_share_one_stores_arc() {
    let (_tmp, repo_path, state) = state_with_repo("testalias");
    // Seed an openable DB (same recipe as missing_db_not_cached_as_conflicted).
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir(&db_path).unwrap();
    let mut f = std::fs::File::create(db_path.join("metadata.json")).unwrap();
    write!(f, "{{\"dimensions\":384}}").unwrap();
    drop(f);

    let state = std::sync::Arc::new(state);
    let mut handles = Vec::new();
    for _ in 0..8 {
        let s = std::sync::Arc::clone(&state);
        handles.push(tokio::spawn(async move {
            s.get_or_open_stores("testalias", true).await
        }));
    }

    let mut first: Option<std::sync::Arc<SharedStores>> = None;
    for h in handles {
        let stores = h
            .await
            .unwrap()
            .expect("concurrent cold open must not fail (double-open guard)");
        match &first {
            None => first = Some(stores),
            Some(fst) => assert!(
                std::sync::Arc::ptr_eq(fst, &stores),
                "concurrent openers must share one stores Arc"
            ),
        }
    }
}

/// Pin for todo #317 (defect B): a cold open whose repo needs an HNSW build
/// must publish its stores in the cache BEFORE waiting for the job permit and
/// building — a concurrent query is then answered from the persisted graph
/// instead of cold-opening the repo again (the observed 166x "Opened repo in
/// write mode" storm). Deterministic: the test holds the single job-slot
/// permit, so the build can never complete while the assertions run; pre-fix
/// the cache entry only appears after the build, so the publish assertion
/// fails while the opener is still parked on the permit.
#[tokio::test]
#[serial]
async fn cold_open_publishes_stores_before_the_hnsw_build() {
    let _env = crate::testing::EnvRestore::set(&[(crate::limits::INDEX_JOBS_ENV, "1")]);
    let (_tmp, repo_path, state) = state_with_repo("testalias");
    let state = std::sync::Arc::new(state);
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir(&db_path).unwrap();
    let mut f = std::fs::File::create(db_path.join("metadata.json")).unwrap();
    write!(f, "{{\"dimensions\":384}}").unwrap();
    drop(f);

    // Seed chunks without a built graph — the exact needs_build shape of the
    // incident (chunks committed, arroy graph NeedBuild). Sequential
    // open-drop-open, same recipe as rebuilds_unindexed_db_with_chunks.
    {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;
        let mut vs = crate::vectordb::VectorStore::new(&db_path, 384).unwrap();
        vs.insert_chunks(vec![EmbeddedChunk::new(
            Chunk::new(
                "fn dummy() {}".to_string(),
                0,
                1,
                ChunkKind::Function,
                "foo.rs".to_string(),
            ),
            vec![0.5_f32; 384],
        )])
        .unwrap();
        // Deliberately NO build_index.
    }

    // Saturate the single-slot gate: the opener must reach its insert-first
    // publish and then park on the permit.
    let permit = state.job_gate.acquire().await;

    let s2 = std::sync::Arc::clone(&state);
    let task = tokio::spawn(async move { s2.get_or_open_stores("testalias", true).await });

    let mut published = false;
    for _ in 0..500 {
        if state.repos.get("testalias").is_some() {
            published = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(
        published,
        "stores must be published in the cache while the HNSW build is still pending"
    );
    assert!(
        !task.is_finished(),
        "the opener must still be waiting for the job permit (build not done)"
    );
    assert!(
        matches!(
            state.repos.get("testalias").unwrap().value(),
            RepoState::Warm { .. }
        ),
        "the pre-build publish registers the repo as Warm"
    );

    // A query arriving mid-build is served from the cache and must NOT
    // transition Warm → Write (the ColdOpen marker gates the FSW start).
    let served = state.try_cached_stores("testalias", true);
    assert!(
        matches!(served, Some(Ok(_))),
        "a query during the build must be answered from the cache"
    );
    assert!(
        matches!(
            state.repos.get("testalias").unwrap().value(),
            RepoState::Warm { .. }
        ),
        "a query during the build must not transition Warm to Write"
    );

    drop(permit);
    let res = task.await.unwrap();
    assert!(
        res.is_ok(),
        "the opener must complete once the permit frees up"
    );
    assert!(
        matches!(
            state.repos.get("testalias").unwrap().value(),
            RepoState::Write { .. }
        ),
        "the touch=true opener must end in Write with FSW"
    );
    assert!(
        !state.is_indexing("testalias"),
        "the ColdOpen marker must be ended once the Write entry is published"
    );
    assert_eq!(
        state
            .cold_open_counts
            .get("testalias")
            .map(|e| e.value().load(Ordering::Relaxed))
            .unwrap_or(0),
        1,
        "exactly one cold open must be counted — the storm signal stays flat"
    );
    assert_eq!(
        state
            .vector_graph_dirty
            .get("testalias")
            .map(|e| *e.value()),
        Some(true),
        "the needs_build sample from the open must be recorded"
    );
}

#[tokio::test]
async fn not_found_error_mentions_fix_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("testalias".to_string()))
        .unwrap();

    let state = state_with_config(config);
    let err = match state.get_or_open_stores("testalias", true).await {
        Err(e) => e,
        Ok(_) => panic!("expected error for missing DB"),
    };
    assert!(
        err.contains("codesearch index add"),
        "error should mention 'index add': {}",
        err
    );
    assert!(
        err.contains("codesearch index rm"),
        "error should mention 'index rm': {}",
        err
    );
}

#[tokio::test]
async fn conflicted_error_names_the_real_blocker() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir(&db_path).unwrap();
    let meta = db_path.join("metadata.json");
    let mut f = std::fs::File::create(&meta).unwrap();
    write!(f, "{{\"dimensions\":384}}").unwrap();
    drop(f);

    // Hold the DB open from THIS process — the leak shape of the 2026-12-08
    // opencode incident. The old assertion demanded "Stop that process"
    // here, pinning the misattribution: there is no other process to stop.
    let _lock = SharedStores::new(&db_path, 384).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("testalias".to_string()))
        .unwrap();

    let state = state_with_config(config);
    let err = match state.get_or_open_stores("testalias", true).await {
        Err(e) => e,
        Ok(_) => panic!("expected conflict error"),
    };
    assert!(
        err.contains("in-process"),
        "an own-process holder must be named as such: {}",
        err
    );
    assert!(
        err.contains("retries automatically"),
        "error should promise an automatic retry: {}",
        err
    );
    assert!(
        !err.contains("another codesearch process"),
        "must not blame another process when the holder is this one: {}",
        err
    );

    // The external-holder branch keeps the "stop that process" advice: a
    // failed open with NO in-process holder is genuinely another process.
    let external_path = tmp.path().join("other").join(DB_DIR_NAME);
    let external = state.cache_conflict("external", &external_path, "some cause");
    assert!(
        external.contains("Stop"),
        "external-holder advice should mention 'Stop': {}",
        external
    );
    assert!(
        external.contains("retry"),
        "external-holder advice should mention 'retry': {}",
        external
    );
}

/// A repo that failed to open because the DB was write-locked must recover on a
/// later query once that lock is gone — WITHOUT restarting serve.
///
/// Regression guard: `Conflicted` was cached in `self.repos` and the fast path in
/// `get_or_open_stores` replayed it forever. Its only documented exit was idle
/// eviction, which was unreachable — the reaper iterates `last_access`, but the
/// paths that mark a repo Conflicted return via `?` before ever calling
/// `touch_access`, so such a repo has no `last_access` entry and is never
/// considered for eviction however long it sits idle. Observed in the wild: a
/// repo left untouched for days was still returning the cached error, curable
/// only by restarting serve — while `conflicted_msg` claimed "the next query will
/// retry automatically".
#[tokio::test]
async fn conflicted_repo_recovers_after_lock_released() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir(&db_path).unwrap();
    let meta = db_path.join("metadata.json");
    let mut f = std::fs::File::create(&meta).unwrap();
    write!(f, "{{\"dimensions\":384}}").unwrap();
    drop(f);

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("testalias".to_string()))
        .unwrap();
    let state = state_with_config(config);

    // Hold the write lock so the first open genuinely conflicts.
    let lock = SharedStores::new(&db_path, 384).unwrap();

    // Control: without a real conflict here the recovery assertion below would
    // pass vacuously, so failure of the FIRST call is what gives the test teeth.
    assert!(
        state.get_or_open_stores("testalias", true).await.is_err(),
        "precondition: holding the write lock must make the first open fail"
    );

    // Second control: the failure must actually have been CACHED as Conflicted.
    // Without this the retry path under test is never exercised, and the test
    // would go green even if the fix were reverted.
    assert!(
        state
            .repos
            .get("testalias")
            .is_some_and(|e| matches!(e.value(), RepoState::Conflicted)),
        "precondition: the failed open must be cached as Conflicted"
    );

    // Release the lock — the underlying cause is now gone.
    drop(lock);

    // The next query must recover on its own. No restart, no idle timeout, and
    // notably no waiting: recovery must not depend on the repo going untouched.
    let res = state.get_or_open_stores("testalias", true).await;
    assert!(
        res.is_ok(),
        "conflicted repo must reopen once the lock is released, got: {:?}",
        res.err()
    );
}

// ------------------------------------------------------------------
// Central store-creation / register path — regression guards.
//
// This is the point that has silently broken multiple times: opening or
// creating a repo's database for a BRAND-NEW repo whose `.codesearch.db`
// directory does not exist yet. The failure mode was a misleading
// "Database is locked by another process" error -> HTTP 500 on POST /repos
// -> repos.json registration rolled back -> CLI fell back to a local
// duplicate index (control never handed to serve).
//
// RULE FOR THESE TESTS: never pre-create the `.codesearch.db` directory.
// Earlier tests masked this exact bug by creating it first. The create /
// register path must be exercised with the directory genuinely absent.
// ------------------------------------------------------------------

/// Core invariant: `try_open_stores(allow_create = true)` on a repo whose
/// database directory does not exist yet MUST create it and return a
/// writable handle — never a "locked"/open error. This is the single
/// assertion that directly catches the regression class.
#[tokio::test]
async fn try_open_stores_creates_db_for_brand_new_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("brandnew");
    std::fs::create_dir(&repo_path).unwrap();
    let db_path = repo_path.join(DB_DIR_NAME);
    assert!(
        !db_path.exists(),
        "test precondition violated: db dir must NOT be pre-created"
    );

    let state = state_with_config(ReposConfig::default());

    match state.try_open_stores("brandnew", &db_path, true, false, None) {
        Ok(OpenedStores::Write(_)) => {}
        Ok(OpenedStores::Readonly(_)) => {
            panic!("brand-new repo opened Readonly; expected Write")
        }
        Err(e) => {
            panic!("opening stores for a brand-new repo (allow_create=true) must succeed, got: {e}")
        }
    }

    assert!(
        db_path.exists(),
        "the .codesearch.db directory should have been created"
    );
}

/// End-to-end guard for the exact symptom pair: `POST /repos` for a repo
/// whose database does not exist yet must return 202 Accepted, persist the
/// alias to repos.json, and register the repo in WRITE mode — it must NOT
/// return 500 and roll back the registration.
///
/// Determinism: `#[tokio::test]` uses a current-thread runtime, so the
/// background reindex task spawned by the handler cannot preempt this test
/// (no `.await` follows the handler call). All assertions observe the
/// handler's synchronous pre-spawn state — no embedding model required, no
/// race. `persist_config` honors the temp config override, so the real
/// `~/.codesearch/repos.json` is never touched.
///
/// `#[serial]` + env reset: the handler reads `CODESEARCH_ALLOWED_ROOTS` via
/// `validate_path_within_allowed_roots`, so this test must not run while the
/// `allowed_roots_tests` below are mutating it (and must not inherit a stale
/// value from ambient state).
#[serial]
#[tokio::test]
async fn add_repo_handler_registers_brand_new_repo_without_rollback() {
    let _env = crate::testing::EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("brandnew");
    std::fs::create_dir(&repo_path).unwrap();
    let db_path = repo_path.join(DB_DIR_NAME);
    assert!(!db_path.exists(), "precondition: db dir must not exist yet");

    let state = Arc::new(state_with_config(ReposConfig::default()));

    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: Some("brandnew".to_string()),
            model: None,
            // Temporary fixture path: force bypasses the temp-dir throwaway guard.
            force: Some(true),
        }),
    )
    .await;

    assert_eq!(
        status,
        axum::http::StatusCode::ACCEPTED,
        "brand-new repo register must be accepted (not 500), got {}: {}",
        status,
        body.0
    );

    // Registration persisted, NOT rolled back.
    assert!(
        state.config_snapshot().repos.contains_key("brandnew"),
        "alias must remain in repos.json after register (no rollback)"
    );

    // Registered in memory as Write so the fast-path avoids a second open.
    assert_eq!(
        state.repo_lock_status("brandnew"),
        Some("write"),
        "repo should be registered as Write immediately after add"
    );

    assert!(
        db_path.exists(),
        "the .codesearch.db directory should have been created"
    );
}

/// `index rm --forget` records the alias; a later `POST /repos` for it must
/// be refused (409) without touching repos.json — whatever re-adds a removed
/// repo now fails loudly. `force=true` re-registers and clears the marker.
#[tokio::test]
#[serial]
async fn add_repo_handler_refuses_tombstoned_alias_and_force_clears_it() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("custom");
    std::fs::create_dir(&repo_path).unwrap();
    // Tombstone writes panic under test unless CODESEARCH_HOME is relocated.
    let _home = crate::testing::EnvRestore::set(&[(
        crate::constants::CODESEARCH_HOME_ENV,
        tmp.path().to_str().unwrap(),
    )]);
    let _env = crate::testing::EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
    let state = Arc::new(state_with_config(ReposConfig::default()));

    crate::db_discovery::repos::tombstone_alias("custom").unwrap();

    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: Some("custom".to_string()),
            model: None,
            force: None,
        }),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::CONFLICT,
        "tombstoned alias must be refused, got {}: {}",
        status,
        body.0
    );
    assert!(
        !state.config_snapshot().repos.contains_key("custom"),
        "tombstoned alias must NOT be registered"
    );

    // force=true re-registers and clears the marker.
    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: Some("custom".to_string()),
            model: None,
            force: Some(true),
        }),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::ACCEPTED,
        "forced add must be accepted, got {}: {}",
        status,
        body.0
    );
    assert!(
        state.config_snapshot().repos.contains_key("custom"),
        "forced add must register the alias"
    );
    assert!(
        crate::db_discovery::repos::tombstone_date("custom").is_none(),
        "a successful forced add clears the tombstone"
    );
}

/// A manual removal must be sticky: the handler tombstones BOTH the alias
/// and the directory name — worktree discovery candidates are keyed by
/// file_name, which differs from the alias when the repo was registered
/// under a custom one — so discovery, which re-registers any path a
/// registered sibling still lists, cannot resurrect the repo (fresh index)
/// within one discovery interval. `keep_config=true` keeps the
/// registration alive, so it is not a removal and must NOT tombstone.
#[tokio::test]
#[serial]
async fn remove_repo_handler_tombstones_alias_and_directory_name() {
    let tmp = tempfile::tempdir().unwrap();
    // Tombstone writes panic under test unless CODESEARCH_HOME is relocated.
    let _home = crate::testing::EnvRestore::set(&[(
        crate::constants::CODESEARCH_HOME_ENV,
        tmp.path().join("home").to_str().unwrap(),
    )]);
    let _env = crate::testing::EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);

    // Dir name deliberately differs from the alias: the discovery key is
    // the file_name, so both must end up tombstoned.
    let repo_path = tmp.path().join("MyRepo");
    std::fs::create_dir(&repo_path).unwrap();
    let keep_path = tmp.path().join("KeptRepo");
    std::fs::create_dir(&keep_path).unwrap();
    let mut config = ReposConfig::default();
    config
        .repos
        .insert("my-alias".to_string(), repo_path.clone());
    config.repos.insert("kept".to_string(), keep_path.clone());
    let state = Arc::new(state_with_config(config));

    let (status, body) = remove_repo_handler(
        axum::extract::Path("my-alias".to_string()),
        axum::extract::Query(RemoveRepoParams { keep_config: None }),
        axum::extract::State(state.clone()),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "manual removal must succeed, got {}: {}",
        status,
        body.0
    );
    assert!(
        !state.config_snapshot().repos.contains_key("my-alias"),
        "manual removal must unregister the alias"
    );
    assert!(
        crate::db_discovery::repos::tombstone_date("my-alias").is_some(),
        "the removed alias must be tombstoned"
    );
    assert!(
        crate::db_discovery::repos::tombstone_date("MyRepo").is_some(),
        "the directory name must be tombstoned — discovery candidates are keyed by file_name"
    );

    // keep_config=true preserves the registration: not a removal.
    let (status, body) = remove_repo_handler(
        axum::extract::Path("kept".to_string()),
        axum::extract::Query(RemoveRepoParams {
            keep_config: Some(true),
        }),
        axum::extract::State(state.clone()),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "keep-config removal must succeed, got {}: {}",
        status,
        body.0
    );
    assert!(
        state.config_snapshot().repos.contains_key("kept"),
        "keep_config must preserve the registration"
    );
    assert!(
        crate::db_discovery::repos::tombstone_date("kept").is_none()
            && crate::db_discovery::repos::tombstone_date("KeptRepo").is_none(),
        "a keep_config removal is not a removal — nothing may be tombstoned"
    );
}

/// A path under the OS temp dir is a throwaway checkout (test fixture or
/// scratch worktree — the machine-global post-checkout hook POSTs every
/// `git worktree add`, including temp fixtures of unrelated test suites).
/// The handler must refuse it with 400 unless the caller forces it; a forced
/// call skips the temp guard and proceeds to the regular registration flow
/// (proven here by the later "already registered" conflict on the same path).
#[tokio::test]
#[serial_test::serial]
async fn add_repo_handler_refuses_temp_dir_paths_unless_forced() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("fixture");
    std::fs::create_dir(&repo_path).unwrap();
    let _env = crate::testing::EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);

    // Seed the fixture as already registered so the forced call stops at the
    // duplicate conflict instead of opening stores / spawning a reindex.
    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("fixture".to_string()))
        .unwrap();
    let state = Arc::new(state_with_config(config));

    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: None,
            model: None,
            force: None,
        }),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::BAD_REQUEST,
        "temp-dir registration must be refused, got {}: {}",
        status,
        body.0
    );
    assert!(
        body.0
            .get("error")
            .and_then(|e| e.as_str())
            .is_some_and(|e| e.contains("temp")),
        "refusal must name the temp-dir reason, got: {}",
        body.0
    );

    // force=true bypasses the temp guard: the same path now reaches the
    // regular duplicate check (409 already-registered), proving the guard —
    // not something else — produced the 400 above.
    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: None,
            model: None,
            force: Some(true),
        }),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::CONFLICT,
        "forced add must skip the temp guard and hit the duplicate conflict, got {}: {}",
        status,
        body.0
    );
    assert!(
        body.0
            .get("error")
            .and_then(|e| e.as_str())
            .is_some_and(|e| e.contains("already registered")),
        "expected the already-registered conflict, got: {}",
        body.0
    );
}

/// A path with a hidden (dot-prefixed) component is a throwaway checkout
/// (`.tmpXXXX` scratch, `.opencode/worktrees`) even when it is NOT under the
/// OS temp dir — the post-checkout hook skips these, and the handler must
/// refuse them too. Mirrors the temp test: no force → 400 naming the hidden
/// reason; force=true skips the guard and reaches the duplicate conflict.
#[tokio::test]
#[serial_test::serial]
async fn add_repo_handler_refuses_hidden_path_components_unless_forced() {
    // Base outside the OS temp dir (a hidden path under temp would hit the
    // temp guard first) — the test process CWD: not temp, not hidden itself.
    let base = std::env::current_dir().unwrap().join(".cs-hidden-fixture");
    let repo_path = base.join("wt");
    std::fs::create_dir_all(&repo_path).unwrap();
    let _env = crate::testing::EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("fixture".to_string()))
        .unwrap();
    let state = Arc::new(state_with_config(config));

    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: None,
            model: None,
            force: None,
        }),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::BAD_REQUEST,
        "hidden-path registration must be refused, got {}: {}",
        status,
        body.0
    );
    assert!(
        body.0
            .get("error")
            .and_then(|e| e.as_str())
            .is_some_and(|e| e.contains("hidden")),
        "refusal must name the hidden-folder reason, got: {}",
        body.0
    );

    // force=true bypasses the hidden guard and hits the duplicate check,
    // proving the guard — not something else — produced the 400 above.
    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: None,
            model: None,
            force: Some(true),
        }),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::CONFLICT,
        "forced add must skip the hidden guard and hit the duplicate conflict, got {}: {}",
        status,
        body.0
    );
    assert!(
        body.0
            .get("error")
            .and_then(|e| e.as_str())
            .is_some_and(|e| e.contains("already registered")),
        "expected the already-registered conflict, got: {}",
        body.0
    );

    std::fs::remove_dir_all(&base).ok();
}

/// `POST /repos` with no explicit `model` must create a brand-new index at the
/// serve-wide default's dimension (`codesearch serve --model X`), not the
/// built-in 384-dim default. This is the write-side counterpart of the per-repo
/// query-model contract.
///
/// `#[serial]`: the handler reads `CODESEARCH_ALLOWED_ROOTS`, so this test
/// must exclude the mutating `allowed_roots_tests` group — the 403 flake
/// named in that module's comment is a serial-vs-non-serial race.
#[tokio::test]
#[serial]
async fn add_repo_handler_uses_serve_default_model_for_new_index() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("defaulted");
    std::fs::create_dir(&repo_path).unwrap();

    let state = Arc::new(
        state_with_config(ReposConfig::default()).with_default_model(Some(
            crate::embed::EmbeddingModel::Local(crate::embed::ModelType::EmbeddingGemma300MQ4),
        )),
    );

    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: Some("defaulted".to_string()),
            model: None,
            // Temporary fixture path: force bypasses the temp-dir throwaway guard.
            force: Some(true),
        }),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::ACCEPTED,
        "add must be accepted, got {}: {}",
        status,
        body.0
    );

    let stores = state
        .get_opened_stores("defaulted")
        .expect("store must be open immediately after add");
    let dims = stores
        .vector_store
        .try_read()
        .unwrap()
        .stats()
        .unwrap()
        .dimensions;
    assert_eq!(
        dims,
        crate::embed::ModelType::EmbeddingGemma300MQ4.dimensions(),
        "a new index must be created at the serve default model's dimension"
    );
}

/// The serve-wide default must NOT override an index that already records its
/// own model: re-adding a repo whose `.codesearch.db` is still on disk keeps the
/// recorded model and dimension. `#[serial]` for the same allowed-roots read
/// as its sibling above.
#[tokio::test]
#[serial]
async fn add_repo_handler_keeps_recorded_model_over_serve_default() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("existing");
    std::fs::create_dir(&repo_path).unwrap();
    let db_path = repo_path.join(DB_DIR_NAME);

    // A pre-existing index recording the 384-dim default model.
    std::fs::create_dir_all(&db_path).unwrap();
    let mut meta = serde_json::Map::new();
    crate::embed::ModelType::AllMiniLML6V2Q.write_metadata_fields(&mut meta);
    std::fs::write(
        db_path.join("metadata.json"),
        serde_json::to_string(&meta).unwrap(),
    )
    .unwrap();

    let state = Arc::new(
        state_with_config(ReposConfig::default()).with_default_model(Some(
            crate::embed::EmbeddingModel::Local(crate::embed::ModelType::EmbeddingGemma300MQ4),
        )),
    );

    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: Some("existing".to_string()),
            model: None,
            // Temporary fixture path: force bypasses the temp-dir throwaway guard.
            force: Some(true),
        }),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::ACCEPTED,
        "add must be accepted, got {}: {}",
        status,
        body.0
    );

    let stores = state
        .get_opened_stores("existing")
        .expect("store must be open immediately after add");
    let dims = stores
        .vector_store
        .try_read()
        .unwrap()
        .stats()
        .unwrap()
        .dimensions;
    assert_eq!(
        dims,
        crate::embed::ModelType::AllMiniLML6V2Q.dimensions(),
        "an existing index must keep its recorded model, not adopt the serve default"
    );
}

/// `POST /repos` for a path whose `.codesearch.db` already holds a usable index
/// must adopt it (incremental refresh), not clear and re-embed it. The old
/// force path re-indexed every re-registration, so registering a batch of
/// already-indexed repos threw away all their work and re-ran it serialized
/// behind the heavy-job gate.
///
/// Fixture: one unchanged whitespace `lib.rs` tracked by an index holding one
/// chunk. Adoption sees "up to date" and keeps the chunk (no embedding model is
/// loaded). The force path clears the store first; re-indexing the file yields
/// zero chunks, so the chunk count drops to zero.
#[tokio::test]
#[serial]
async fn add_repo_handler_adopts_existing_index_instead_of_rebuilding() {
    let _env = crate::testing::EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("adopted");
    std::fs::create_dir(&repo_path).unwrap();
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();

    // Non-empty (the walker skips empty files) but yields no chunks, so the
    // force path cannot re-embed and needs no ONNX session.
    let file_path = repo_path.join("lib.rs");
    std::fs::write(&file_path, "\n\n").unwrap();
    std::fs::write(
        db_path.join("metadata.json"),
        r#"{"schema_version":1,"dimensions":384,"model_short_name":"minilm-l6-q","indexed_at":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();

    let chunk_id = {
        let stores = crate::index::SharedStores::new(&db_path, 384).expect("fixture stores");
        let chunk = crate::chunker::Chunk::new(
            "\n\n".to_string(),
            1,
            2,
            crate::chunker::ChunkKind::Function,
            "lib.rs".to_string(),
        );
        let ids = {
            let mut vs = stores.vector_store.write().await;
            let ids = vs
                .insert_chunks_with_ids(vec![crate::embed::EmbeddedChunk::new(
                    chunk,
                    vec![0.5f32; 384],
                )])
                .expect("seed vector chunk");
            vs.build_index().expect("build fixture index");
            ids
        };
        {
            let mut fts = stores.fts_store.write().await;
            fts.add_chunk(ids[0], "\n\n", "lib.rs", Some("adopted"), "Function")
                .expect("seed fts doc");
            fts.commit().expect("commit fts");
        }
        {
            let mut fm = crate::cache::FileMetaStore::load_or_create(&db_path, "minilm-l6-q", 384)
                .expect("seed file meta");
            let key = crate::cache::storage_key(&file_path, &repo_path);
            fm.update_file(&file_path, &key, ids.clone())
                .expect("track the unchanged file");
            fm.save(&db_path).expect("save file meta");
        }
        // Release the writer lock so the handler can open the stores itself.
        ids[0]
    };

    let state = Arc::new(state_with_config(ReposConfig::default()));
    let (status, body) = add_repo_handler(
        axum::extract::State(state.clone()),
        axum::extract::Json(AddRepoRequest {
            path: repo_path.clone(),
            alias: Some("adopted".to_string()),
            model: None,
            // Temporary fixture path: force bypasses the temp-dir throwaway guard.
            force: Some(true),
        }),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::ACCEPTED,
        "add must be accepted, got {}: {}",
        status,
        body.0
    );

    // The indexing task runs in the background; wait for it to release the
    // alias marker (bounded so a hang fails the test instead of stalling it).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while state.is_indexing("adopted") {
        assert!(
            std::time::Instant::now() < deadline,
            "adopted-index refresh did not finish within 30s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let stores = state
        .get_opened_stores("adopted")
        .expect("store must still be open after the add");
    let stats = stores.vector_store.try_read().unwrap().stats().unwrap();
    assert_eq!(
        stats.total_chunks, 1,
        "an existing index must be adopted, not cleared and rebuilt"
    );
    assert_eq!(
        stats.total_files, 1,
        "the tracked unchanged file must survive the adoption refresh"
    );
    assert!(
        stores
            .vector_store
            .try_read()
            .unwrap()
            .get_chunk(chunk_id)
            .expect("read back adopted chunk")
            .is_some(),
        "the previously indexed chunk must still be present (id {chunk_id})"
    );
}

/// Precedence contract for the model a `POST /repos` add indexes with.
#[test]
fn resolve_add_repo_model_precedence() {
    use crate::embed::ModelType;
    let gemma = crate::embed::EmbeddingModel::Local(ModelType::EmbeddingGemma300MQ4);
    let mini = crate::embed::EmbeddingModel::Local(ModelType::AllMiniLML6V2Q);

    // Explicit model always wins, even over a recorded model and a default.
    assert_eq!(
        resolve_add_repo_model(Some(gemma), Some(mini), Some(mini)),
        Some(gemma)
    );
    // No explicit model, no recorded model → serve default applies (new index).
    assert_eq!(resolve_add_repo_model(None, None, Some(gemma)), Some(gemma));
    // No explicit model, recorded model present → serve default is ignored.
    assert_eq!(resolve_add_repo_model(None, Some(mini), Some(gemma)), None);
    // No explicit model, no recorded model, no default → no override.
    assert_eq!(resolve_add_repo_model(None, None, None), None);
    // Explicit model still wins when nothing else is set.
    assert_eq!(resolve_add_repo_model(Some(mini), None, None), Some(mini));
}

/// Adoption contract for `POST /repos`: an index already on disk is kept unless
/// the add changes its embedding model. Rebuilding a registered-but-already-
/// indexed repo used to clear and re-embed everything.
#[test]
fn should_adopt_existing_index_precedence() {
    use crate::embed::ModelType;
    let gemma = crate::embed::EmbeddingModel::Local(ModelType::EmbeddingGemma300MQ4);
    let mini = crate::embed::EmbeddingModel::Local(ModelType::AllMiniLML6V2Q);

    // No index on disk → nothing to adopt, force-build.
    assert!(!should_adopt_existing_index(None, None));
    assert!(!should_adopt_existing_index(None, Some(gemma)));

    // Existing index, no model change → adopt and refresh incrementally.
    assert!(should_adopt_existing_index(Some(mini), None));
    // An explicit model that matches the recorded one is not a change.
    assert!(should_adopt_existing_index(Some(mini), Some(mini)));

    // A model change invalidates the vectors → force rebuild.
    assert!(!should_adopt_existing_index(Some(mini), Some(gemma)));
}

/// The serve-wide default is the scope-free fallback model in serve mode (the
/// unpinned status summary, a call with no routed alias). It is deliberately
/// NOT the query fallback for a repo that records no model — see
/// `unrecorded_index_is_queried_with_builtin_default_not_serve_default`.
#[test]
fn serve_default_model_is_service_fallback() {
    use crate::embed::ModelType;
    let state = std::sync::Arc::new(
        ServeState::new(ReposConfig::default(), None).with_default_model(Some(
            crate::embed::EmbeddingModel::Local(ModelType::EmbeddingGemma300MQ4),
        )),
    );
    assert_eq!(
        state.default_model(),
        Some(crate::embed::EmbeddingModel::Local(
            ModelType::EmbeddingGemma300MQ4
        ))
    );

    let svc = crate::mcp::CodesearchService::new_for_serve(state).unwrap();
    assert_eq!(
        svc.query_model(None),
        crate::embed::EmbeddingModel::Local(ModelType::EmbeddingGemma300MQ4),
        "serve must fall back to its default model, not the built-in default"
    );
}

/// Without `--model`, `ServeState` reports no default and the service falls back
/// to the built-in default.
#[test]
fn no_serve_default_keeps_builtin_fallback() {
    use crate::embed::ModelType;
    let state = std::sync::Arc::new(ServeState::new(ReposConfig::default(), None));
    assert_eq!(state.default_model(), None);

    let svc = crate::mcp::CodesearchService::new_for_serve(state).unwrap();
    assert_eq!(
        svc.query_model(None),
        crate::embed::EmbeddingModel::Local(ModelType::default())
    );
}

/// A repo whose `metadata.json` records no model is queried with the BUILT-IN
/// default, never the serve-wide `--model` default.
///
/// Regression guard for `serve --model X` silently overriding a legacy index:
/// with a 768-dim serve default, a 384-dim legacy index failed every search with
/// "Query embedding dimension mismatch: expected 384, got 768", and a
/// same-dimension default would have compared incomparable vector spaces without
/// erroring. The assumption must also reach the caller as a warning naming the
/// repo, the assumed model and the re-index command.
#[test]
fn unrecorded_index_is_queried_with_builtin_default_not_serve_default() {
    use crate::embed::ModelType;

    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    let repo_path = tmp.path().join("legacy");
    std::fs::create_dir(&repo_path).unwrap();
    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("legacy".to_string()))
        .unwrap();
    config.save_to(&config_file).unwrap();

    let state = std::sync::Arc::new(
        ServeState::new(config, Some(config_file)).with_default_model(Some(
            crate::embed::EmbeddingModel::Local(ModelType::EmbeddingGemma300MQ4),
        )),
    );
    let svc = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    // No metadata.json yet: an unrecorded model. Serve default is gemma.
    let resolution = svc.resolve_query_model(Some("legacy"));
    assert_eq!(
        resolution.model,
        crate::embed::EmbeddingModel::Local(ModelType::default()),
        "a repo that records no model must be queried with the built-in default, \
         not the '{}' serve default",
        ModelType::EmbeddingGemma300MQ4.short_name()
    );
    let warning = resolution
        .assumed_warning
        .expect("the assumed model must be surfaced to the caller");
    assert!(
        warning.contains("legacy"),
        "warning must name the repo: {warning}"
    );
    assert!(
        warning.contains(ModelType::default().short_name()),
        "warning must name the assumed model: {warning}"
    );
    assert!(
        warning.contains("--force"),
        "warning must give the re-index command: {warning}"
    );

    // A recorded model is used as-is and must not warn.
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(
        db_path.join("metadata.json"),
        r#"{"model_short_name":"embeddinggemma-q4","dimensions":768}"#,
    )
    .unwrap();
    let resolution = svc.resolve_query_model(Some("legacy"));
    assert_eq!(
        resolution.model,
        crate::embed::EmbeddingModel::Local(ModelType::EmbeddingGemma300MQ4)
    );
    assert!(
        resolution.assumed_warning.is_none(),
        "a recorded model must not warn"
    );
}

/// The unrecorded-model log warning fires once per alias, so a busy hub does not
/// repeat the same line on every query. The caller-facing warning is separate
/// and is not deduped.
#[test]
fn legacy_model_warning_is_logged_once_per_alias() {
    let state = ServeState::new(ReposConfig::default(), None);
    assert!(state.mark_legacy_model_warned("a"));
    assert!(!state.mark_legacy_model_warned("a"));
    assert!(state.mark_legacy_model_warned("b"));
}

/// `persist_config` must write to the override path (and therefore be
/// observable by `reload_if_changed`/`config_snapshot`) rather than the real
/// `~/.codesearch/repos.json`. Guards the wiring that makes the register
/// path hermetically testable.
#[test]
fn persist_config_honors_override_path() {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    let repo_path = tmp.path().join("somerepo");
    std::fs::create_dir(&repo_path).unwrap();

    ReposConfig::default().save_to(&config_file).unwrap();
    let state = ServeState::new(ReposConfig::default(), Some(config_file.clone()));

    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(repo_path.clone(), Some("somerepo".to_string()))
            .unwrap();
        state.persist_config(&cfg).unwrap();
    }

    // The override file on disk must contain the alias.
    let on_disk = ReposConfig::load_from(&config_file).unwrap();
    assert!(
        on_disk.repos.contains_key("somerepo"),
        "persist_config must write to the override path"
    );
}

/// A worktree deleted while serve runs must vanish from the registry on the
/// next reconcile pass. Boot warmup prunes once, so in a long-lived hub the
/// dead alias used to ghost `status kind=projects` forever (the old reconcile
/// kept the entry and only logged "run index prune").
#[test]
fn reconcile_all_paths_unregisters_vanished_repos() {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    let gone = tmp.path().join("gone-repo");
    let alive = tmp.path().join("alive-repo");
    std::fs::create_dir(&gone).unwrap();
    std::fs::create_dir(&alive).unwrap();

    let state = std::sync::Arc::new(ServeState::new(
        ReposConfig::default(),
        Some(config_file.clone()),
    ));
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(gone.clone(), Some("gone-repo".to_string()))
            .unwrap();
        cfg.register_with_alias(alive.clone(), Some("alive-repo".to_string()))
            .unwrap();
        state.persist_config(&cfg).unwrap();
    }
    std::fs::remove_dir(&gone).unwrap();

    // Seed in-memory Write state for the vanished alias so the eviction
    // branch (token cancel + map removal + FSW handle detach) is executed,
    // not just the config unregister.
    let gone_db = tmp.path().join("gone-db");
    let stores = std::sync::Arc::new(SharedStores::new(&gone_db, 2).expect("fixture stores"));
    let token = CancellationToken::new();
    state.repos.insert(
        "gone-repo".to_string(),
        RepoState::Write {
            stores,
            index_manager: None,
            cancel_token: token.clone(),
        },
    );

    state.reconcile_all_paths();

    let on_disk = ReposConfig::load_from(&config_file).unwrap();
    assert!(
        !on_disk.repos.contains_key("gone-repo"),
        "vanished repo must be unregistered and persisted"
    );
    assert!(
        on_disk.repos.contains_key("alive-repo"),
        "live repo must survive the reconcile pass"
    );
    assert!(
        state.repos.get("gone-repo").is_none(),
        "vanished alias must be evicted from memory"
    );
    assert!(
        token.is_cancelled(),
        "the Write task's cancel token must be cancelled"
    );
}

/// The reported worktree blocker: `wt remove` (or any recursive delete) stops
/// at the LMDB files a live hub still holds, leaving a directory whose only
/// content is `.codesearch.db`. The path "exists", so the prune-based stale
/// check kept the alias — and the shared SCIP env in the strong cache kept
/// `scip/data.mdb`/`lock.mdb` locked for the whole serve lifetime (pid-level
/// os error 32 on every later delete attempt). Reconcile must reclaim the
/// shell: unregister, evict, release the envs, delete the leftover.
#[test]
fn reconcile_reclaims_a_db_only_leftover_shell() {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    let gone = tmp.path().join("wt-shell");
    let db_path = gone.join(DB_DIR_NAME);
    let scip_dir = db_path.join("scip");
    std::fs::create_dir_all(&scip_dir).unwrap();

    let state = std::sync::Arc::new(ServeState::new(
        ReposConfig::default(),
        Some(config_file.clone()),
    ));
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(gone.clone(), Some("wt-shell".to_string()))
            .unwrap();
        state.persist_config(&cfg).unwrap();
    }

    // Live index state INSIDE the tree: the stores env closes when the
    // eviction below drops its last Arc; the shared SCIP env is the one the
    // old code left in the cache forever.
    let stores = std::sync::Arc::new(SharedStores::new(&db_path, 2).expect("fixture stores"));
    let scip_key = codesearch_core::cache::safe_canonicalize(&scip_dir).unwrap();
    let scip = crate::lmdb_registry::get_or_open_shared_env(
        &scip_dir,
        "scip-shell",
        |opts| {
            opts.map_size(1024 * 1024).max_dbs(4);
            unsafe { opts.flags(codesearch_core::lmdb_registry::BASE_ENV_FLAGS) };
        },
        |_| Ok(()),
    )
    .expect("fixture scip env");
    drop(scip); // cache-only afterwards, like after the last query

    let token = CancellationToken::new();
    state.repos.insert(
        "wt-shell".to_string(),
        RepoState::Write {
            stores,
            index_manager: None,
            cancel_token: token.clone(),
        },
    );
    // NOT indexing: an idle shell, like after the FSW task died with the tree.

    state.reconcile_all_paths();

    let on_disk = ReposConfig::load_from(&config_file).unwrap();
    assert!(
        !on_disk.repos.contains_key("wt-shell"),
        "the shell alias must be unregistered"
    );
    assert!(
        state.repos.get("wt-shell").is_none(),
        "the shell alias must be evicted from memory"
    );
    assert!(
        token.is_cancelled(),
        "the Write task's cancel token must be cancelled"
    );
    assert!(
        heed::env_closing_event(&scip_key).is_none(),
        "the shared SCIP env must be closed (file locks released)"
    );
    assert!(
        !db_path.exists(),
        "the leftover .codesearch.db must be deleted by the reconcile pass"
    );
    assert!(
        !gone.exists(),
        "the empty worktree shell must be removed once the db dir is gone"
    );
}

#[test]
fn config_reload_picks_up_new_alias() {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");

    let repo_a = tmp.path().join("repo-a");
    std::fs::create_dir(&repo_a).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_a.clone(), Some("a".to_string()))
        .unwrap();
    config.save_to(&config_file).unwrap();

    let state = ServeState::new(config, Some(config_file.clone()));
    assert_eq!(state.aliases(), vec!["a"]);

    // Add a new alias directly to the file
    let repo_b = tmp.path().join("repo-b");
    std::fs::create_dir(&repo_b).unwrap();
    let mut config2 = ReposConfig::load_from(&config_file).unwrap();
    config2
        .register_with_alias(repo_b, Some("b".to_string()))
        .unwrap();

    // Small sleep to ensure mtime changes on Windows
    std::thread::sleep(std::time::Duration::from_millis(150));
    config2.save_to(&config_file).unwrap();

    // Next query should pick it up
    let aliases = state.aliases();
    assert!(aliases.contains(&"a".to_string()));
    assert!(aliases.contains(&"b".to_string()));
}

#[tokio::test]
async fn config_removed_alias_queries_fail_and_the_reaper_drains_the_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");

    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir(&db_path).unwrap();
    let meta = db_path.join("metadata.json");
    let mut f = std::fs::File::create(&meta).unwrap();
    write!(f, "{{\"dimensions\":384}}").unwrap();
    drop(f);
    let _stores = SharedStores::new(&db_path, 384).unwrap();
    drop(_stores);

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("x".to_string()))
        .unwrap();
    config.save_to(&config_file).unwrap();

    let state = Arc::new(ServeState::new(config, Some(config_file.clone())));
    // Open alias x so it lands in DashMap
    let _ = state.get_or_open_stores("x", true).await.unwrap();
    assert!(state.repos.contains_key("x"));

    // Rewrite config without x
    let config2 = ReposConfig::default();

    // Small sleep to ensure mtime changes on Windows
    std::thread::sleep(std::time::Duration::from_millis(150));
    config2.save_to(&config_file).unwrap();

    // Next query for x should fail as unknown
    let err = match state.get_or_open_stores("x", true).await {
        Err(e) => e,
        Ok(_) => panic!("expected unknown alias after removal"),
    };
    assert!(
        err.contains("Unknown alias"),
        "expected unknown alias, got: {}",
        err
    );
    // The touching query drains the ghost inline — cancel, drop, join — so
    // the entry is gone right here, not only at the reaper's next sweep.
    assert!(!state.repos.contains_key("x"));
    assert!(
        state.fsw_tasks.get("x").is_none(),
        "the inline drain must join and drop the FSW handle"
    );
}

#[test]
fn config_reload_no_spurious_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");

    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path, Some("a".to_string()))
        .unwrap();
    config.save_to(&config_file).unwrap();

    let state = ServeState::new(config, Some(config_file.clone()));
    let initial = state.reload_count.load(std::sync::atomic::Ordering::SeqCst);

    // First call triggers reload (mtime was None)
    let _ = state.aliases();
    let after_first = state.reload_count.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(after_first, initial + 1);

    // Second call without file change should NOT reload
    let _ = state.aliases();
    let after_second = state.reload_count.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(after_second, after_first);
}

/// Verify that the /repos/{alias}/reindex route is registered and reachable.
/// This test starts a real axum server on a random port and sends a POST request.
///
/// `#[serial]` + env reset — same allowed-roots race guard as the add_repo
/// handler test above.
#[serial]
#[tokio::test]
async fn reindex_route_is_registered() {
    let _env = crate::testing::EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("testalias".to_string()))
        .unwrap();

    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();

    let state = Arc::new(ServeState::new(config, Some(config_file)));

    let app = axum::Router::new()
        .route(
            crate::constants::HEALTH_PATH,
            axum::routing::get(health_handler),
        )
        .route(
            "/repos/{alias}/reindex",
            axum::routing::post(reindex_handler),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Give the server a moment to start
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let client = reqwest::Client::new();

    // POST to unknown alias → 404 from our handler (not axum's built-in 404)
    let resp = client
        .post(format!("http://{}/repos/unknown/reindex", addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::NOT_FOUND,
        "expected 404 from our handler"
    );
    let body: serde_json::Value = resp
        .json()
        .await
        .expect("handler should return JSON body for 404");
    assert!(
        body.get("error").is_some(),
        "expected JSON error body, got: {}",
        body
    );

    // POST to known alias → 202 Accepted or 500 (DB missing), but NOT axum's built-in 404
    // The key assertion is that the route IS registered (we get our handler's response, not axum's empty 404)
    let resp = client
        .post(format!("http://{}/repos/testalias/reindex", addr))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.expect("handler should return JSON body");
    assert!(
        status == reqwest::StatusCode::ACCEPTED
            || status == reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        "expected 202 or 500 from our handler (not axum's 404), got {}: {}",
        status,
        body
    );
    assert!(
        body.get("status").is_some(),
        "expected JSON with 'status' field, got: {}",
        body
    );
}

/// `repo_read_only=true` must refuse a reindex on the one route that can undo
/// it — even with `?force=true`. This is the cloud-peer OOM-avoidance
/// invariant: the lightweight serve replica must never rebuild the heavy DOCS
/// corpus index it only holds read-only. The handler returns 409 CONFLICT with
/// `status: "read_only"` (see the read-only guard in `reindex_handler`,
/// src/serve/mod.rs).
#[serial]
#[tokio::test]
async fn reindex_refused_for_read_only_repo_even_with_force() {
    let _env = crate::testing::EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
    let (_tmp, _repo_path, state) = state_with_repo("readonlyrepo");
    // Mark the repo read-only in the live config (how a snapshot-restore sets it).
    state
        .config
        .write()
        .unwrap()
        .repo_read_only
        .insert("readonlyrepo".to_string(), true);

    let state = Arc::new(state);
    let app = axum::Router::new()
        .route(
            crate::constants::HEALTH_PATH,
            axum::routing::get(health_handler),
        )
        .route(
            "/repos/{alias}/reindex",
            axum::routing::post(reindex_handler),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    // Even force=true must be refused for a read-only repo.
    let resp = client
        .post(format!(
            "http://{}/repos/readonlyrepo/reindex?force=true",
            addr
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::CONFLICT,
        "force-reindex on a read-only repo must be refused with 409"
    );
    let body: serde_json::Value = resp.json().await.expect("handler returns JSON");
    assert_eq!(
        body.get("status").and_then(|v| v.as_str()),
        Some("read_only"),
        "expected status=read_only, got: {body}"
    );
}

/// `/healthz` is exempt from `require_auth_for_network`: reachable without a
/// key even on a (simulated) network bind, while `/health` stays protected.
#[tokio::test]
async fn healthz_is_unauthenticated_on_network_bind() {
    let network_auth = NetworkAuthConfig {
        is_network_bind: true,
        api_key: Some("secret-key".to_string()),
    };

    let app = axum::Router::new()
        .route(HEALTH_PATH, axum::routing::get(health_handler))
        .route(HEALTHZ_PATH, axum::routing::get(healthz_handler))
        .layer(axum::middleware::from_fn(require_auth_for_network))
        .layer(axum::Extension(network_auth));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let client = reqwest::Client::new();

    // /healthz reachable WITHOUT a key on a network bind.
    let resp = client
        .get(format!("http://{}/healthz", addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "/healthz must be public on a network bind"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body.get("status").and_then(|v| v.as_str()),
        Some("ok"),
        "/healthz body must be {{\"status\":\"ok\"}}"
    );

    // /health stays protected on a network bind (401 without a key).
    let resp = client
        .get(format!("http://{}/health", addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "/health must still require auth on a network bind"
    );
}

/// The wire contract of live indexing progress: a running pass surfaces on
/// GET /status and GET /repos/{alias}/info with the published counters, and
/// the key DISAPPEARS (omitted, not null) once the pass ends. Also pins the
/// publisher/reader key agreement: the manager registers under the same
/// `project_path.join(DB_DIR_NAME)` derivation the serve readers use.
#[tokio::test]
async fn indexing_progress_surfaces_on_status_and_info_then_disappears() {
    let (_tmp, _repo_path, bare) = state_with_repo("progressrepo");
    let state = Arc::new(bare);

    // /status answers "starting" until a snapshot exists; the real pass
    // computes one on a background task, so store it here directly.
    state.status_snapshot.store(state.compute_status_snapshot());

    // Register under the exact derivation the serve readers use (the manager
    // receives db_path FROM serve in production) — never a hand-built path.
    let db_path = state
        .config_snapshot()
        .resolve("progressrepo")
        .expect("registered alias resolves")
        .join(crate::constants::DB_DIR_NAME);
    let guard = crate::index::progress::begin(&db_path);
    guard.set_files_total(4);
    guard.advance_files(1);
    guard.add_chunks(9);

    let status = crate::serve::status_handler(axum::extract::State(state.clone())).await;
    let entry = status
        .0
        .get("repos")
        .and_then(|v| v.as_array())
        .and_then(|repos| {
            repos
                .iter()
                .find(|r| r.get("alias").and_then(|a| a.as_str()) == Some("progressrepo"))
        })
        .expect("registered alias must appear in /status");
    let progress = entry
        .get("indexing_progress")
        .expect("/status must carry indexing_progress while a pass runs");
    assert_eq!(
        progress.get("phase").and_then(|v| v.as_str()),
        Some("scanning")
    );
    assert_eq!(progress.get("files_done").and_then(|v| v.as_u64()), Some(1));
    assert_eq!(
        progress.get("files_total").and_then(|v| v.as_u64()),
        Some(4)
    );
    assert_eq!(
        progress.get("files_percent").and_then(|v| v.as_u64()),
        Some(25)
    );
    assert_eq!(
        progress.get("chunks_done").and_then(|v| v.as_u64()),
        Some(9)
    );

    let info = crate::serve::info_handler(
        axum::extract::Path("progressrepo".to_string()),
        axum::extract::State(state.clone()),
    )
    .await;
    let info_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(info.into_body(), usize::MAX)
            .await
            .expect("info body"),
    )
    .expect("info JSON body");
    let info_progress = info_json
        .get("indexing_progress")
        .expect("/info must carry indexing_progress while a pass runs");
    assert_eq!(
        info_progress.get("files_percent").and_then(|v| v.as_u64()),
        Some(25),
        "/info and /status must report the same counters"
    );

    // Pass ends (guard drop): the key must be OMITTED on both surfaces —
    // presence-checking consumers must read idle, never "indexing: null".
    drop(guard);
    let status = crate::serve::status_handler(axum::extract::State(state.clone())).await;
    let entry = status
        .0
        .get("repos")
        .and_then(|v| v.as_array())
        .and_then(|repos| {
            repos
                .iter()
                .find(|r| r.get("alias").and_then(|a| a.as_str()) == Some("progressrepo"))
        })
        .expect("registered alias must still appear in /status");
    assert!(
        entry.get("indexing_progress").is_none(),
        "indexing_progress must be omitted, not null, once the pass ends: {entry}"
    );
    let info = crate::serve::info_handler(
        axum::extract::Path("progressrepo".to_string()),
        axum::extract::State(state.clone()),
    )
    .await;
    let info_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(info.into_body(), usize::MAX)
            .await
            .expect("info body"),
    )
    .expect("info JSON body");
    assert!(
        info_json.get("indexing_progress").is_none(),
        "indexing_progress must be omitted, not null, once the pass ends"
    );
}

/// Verify that the /repos/{alias}/info and /repos/{alias}/doctor routes are
/// registered and reachable. Starts a real axum server on a random port and
/// asserts that an unknown alias yields our handler's 404 (not axum's 404).
#[tokio::test]
async fn info_doctor_routes_registered() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("testalias".to_string()))
        .unwrap();

    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();

    let state = Arc::new(ServeState::new(config, Some(config_file)));

    let app = axum::Router::new()
        .route(
            crate::constants::HEALTH_PATH,
            axum::routing::get(health_handler),
        )
        .route("/repos/{alias}/info", axum::routing::get(info_handler))
        .route("/repos/{alias}/doctor", axum::routing::post(doctor_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Give the server a moment to start
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let client = reqwest::Client::new();

    // GET unknown alias info → 404 from our handler (not axum's built-in 404)
    let resp = client
        .get(format!("http://{}/repos/unknown/info", addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::NOT_FOUND,
        "expected 404 from info handler"
    );
    let body: serde_json::Value = resp
        .json()
        .await
        .expect("info handler should return JSON body for 404");
    assert!(
        body.get("error").is_some(),
        "expected JSON error body from info handler, got: {}",
        body
    );

    // GET a registered alias's info → 200, and the body must carry "path"
    // (the peer's on-disk index directory) so a TUI client's
    // `#[serde(default)] path: String` field has something to deserialize
    // rather than silently falling back to an empty string forever.
    let resp = client
        .get(format!("http://{}/repos/testalias/info", addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "expected 200 from info handler for a registered alias"
    );
    let body: serde_json::Value = resp
        .json()
        .await
        .expect("info handler should return JSON body for a registered alias");
    let path = body
        .get("path")
        .and_then(|v| v.as_str())
        .expect("info handler response must carry a \"path\" key");
    assert!(
        path.ends_with(crate::constants::DB_DIR_NAME),
        "expected path to end with {}, got: {}",
        crate::constants::DB_DIR_NAME,
        path
    );

    // POST unknown alias doctor → 404 from our handler (not axum's built-in 404)
    let resp = client
        .post(format!("http://{}/repos/unknown/doctor", addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::NOT_FOUND,
        "expected 404 from doctor handler"
    );
    let body: serde_json::Value = resp
        .json()
        .await
        .expect("doctor handler should return JSON body for 404");
    assert!(
        body.get("error").is_some(),
        "expected JSON error body from doctor handler, got: {}",
        body
    );
}

/// Verify that the federation REST endpoints (/search, /find, /explore,
/// /chunk/{id}) are registered and reachable. Each must dispatch to OUR
/// handler (returning a JSON body) rather than axum's built-in empty 404.
/// Starts a real axum server on a random port.
#[tokio::test]
async fn rest_routes_are_registered() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("testalias".to_string()))
        .unwrap();

    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();

    let state = Arc::new(ServeState::new(config, Some(config_file)));

    let app = axum::Router::new()
        .route(
            crate::constants::HEALTH_PATH,
            axum::routing::get(health_handler),
        )
        .route(
            crate::constants::SEARCH_PATH,
            axum::routing::post(crate::serve::rest_mirrors::rest_search_handler),
        )
        .route(
            crate::constants::FIND_PATH,
            axum::routing::post(crate::serve::rest_mirrors::rest_find_handler),
        )
        .route(
            crate::constants::EXPLORE_PATH,
            axum::routing::post(crate::serve::rest_mirrors::rest_explore_handler),
        )
        .route(
            crate::constants::CHUNK_PATH,
            axum::routing::get(crate::serve::rest_mirrors::rest_get_chunk_handler),
        )
        .route(
            crate::constants::FIND_IMPACT_PATH,
            axum::routing::post(crate::serve::rest_mirrors::rest_find_impact_handler),
        )
        .route(
            crate::constants::REFRESH_SYMBOLS_PATH,
            axum::routing::post(crate::serve::rest_mirrors::rest_refresh_symbols_handler),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let client = reqwest::Client::new();

    // Helper: a response from OUR handler is either 200 (success) or 500
    // (McpError mapped), but ALWAYS a parseable JSON body — never axum's
    // built-in empty 404. The repo has no index, so the tools return
    // error/scope JSON; we only assert the route + handler are wired.
    async fn assert_our_handler(client: &reqwest::Client, url: String) -> serde_json::Value {
        let resp = client.get(&url).send().await.unwrap();
        // GET endpoints: must reach our handler (JSON body), status 200/500.
        assert!(
            resp.status() == reqwest::StatusCode::OK
                || resp.status() == reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "GET {} -> unexpected status {} (route not registered?)",
            url,
            resp.status()
        );
        resp.json().await.unwrap_or_else(|e| {
            panic!(
                "GET {} did not return a JSON body from our handler: {}",
                url, e
            )
        })
    }

    // POST /search — dispatches to rest_search_handler.
    let resp = client
        .post(format!("http://{}/search", addr))
        .json(&serde_json::json!({"query": "foo", "project": "testalias"}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == reqwest::StatusCode::OK
            || resp.status() == reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        "POST /search -> unexpected status {} (route not registered?)",
        resp.status()
    );
    let _body: serde_json::Value = resp
        .json()
        .await
        .expect("POST /search should return JSON from our handler, not axum's 404");

    // POST /find — dispatches to rest_find_handler.
    let resp = client
        .post(format!("http://{}/find", addr))
        .json(&serde_json::json!({"kind": "definition", "symbol": "foo", "project": "testalias"}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == reqwest::StatusCode::OK
            || resp.status() == reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        "POST /find -> unexpected status {} (route not registered?)",
        resp.status()
    );
    let _: serde_json::Value = resp
        .json()
        .await
        .expect("POST /find should return JSON from our handler");

    // POST /find-impact — dispatches to rest_find_impact_handler.
    let resp = client
        .post(format!("http://{}/find-impact", addr))
        .json(&serde_json::json!({"symbol_name": "foo", "project": "testalias"}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == reqwest::StatusCode::OK
            || resp.status() == reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        "POST /find-impact -> unexpected status {} (route not registered?)",
        resp.status()
    );
    let _: serde_json::Value = resp
        .json()
        .await
        .expect("POST /find-impact should return JSON from our handler");

    // POST /explore — dispatches to rest_explore_handler.
    let resp = client
        .post(format!("http://{}/explore", addr))
        .json(&serde_json::json!({"kind": "outline", "target": "somefile", "project": "testalias"}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == reqwest::StatusCode::OK
            || resp.status() == reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        "POST /explore -> unexpected status {} (route not registered?)",
        resp.status()
    );
    let _: serde_json::Value = resp
        .json()
        .await
        .expect("POST /explore should return JSON from our handler");

    // GET /chunk/1 — dispatches to rest_get_chunk_handler.
    let _ = assert_our_handler(
        &client,
        format!("http://{}/chunk/1?project=testalias", addr),
    )
    .await;

    // POST /refresh-symbols — dispatches to rest_refresh_symbols_handler.
    // The registered repo has no applicable symbol language, so the tool
    // answers with its no-language text; the assert is route + handler
    // wiring, same as the mirrors above.
    let resp = client
        .post(format!("http://{}/refresh-symbols", addr))
        .json(&serde_json::json!({"project": "testalias"}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == reqwest::StatusCode::OK
            || resp.status() == reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        "POST /refresh-symbols -> unexpected status {} (route not registered?)",
        resp.status()
    );
    let _: serde_json::Value = resp
        .json()
        .await
        .expect("POST /refresh-symbols should return JSON from our handler");
}

#[test]
fn config_reload_tolerates_parse_error() {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");

    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("a".to_string()))
        .unwrap();
    config.save_to(&config_file).unwrap();

    let state = ServeState::new(config, Some(config_file.clone()));
    assert!(state.aliases().contains(&"a".to_string()));

    // Overwrite with garbage
    std::fs::write(&config_file, "not-json-at-all").unwrap();

    // Should not panic; old config still usable
    let aliases = state.aliases();
    assert!(aliases.contains(&"a".to_string()));
}

/// Verify that concurrent reindex requests for the same alias return 409 Conflict.
#[tokio::test]
async fn concurrent_reindex_returns_conflict() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("myrepo");
    std::fs::create_dir(&repo_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("testalias".to_string()))
        .unwrap();

    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();

    let state = Arc::new(ServeState::new(config, Some(config_file)));

    let app = axum::Router::new()
        .route(
            "/repos/{alias}/reindex",
            axum::routing::post(reindex_handler),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let client = reqwest::Client::new();

    // First request: 202 Accepted (or 500 if DB missing) — but NOT 409
    let resp1 = client
        .post(format!("http://{}/repos/testalias/reindex", addr))
        .send()
        .await
        .unwrap();
    let status1 = resp1.status();
    assert!(
        status1 == reqwest::StatusCode::ACCEPTED
            || status1 == reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        "first request should be 202 or 500, got {}",
        status1
    );

    // If the first request was accepted (202), the reindex is running in background.
    // Send a second request immediately — should get 409 Conflict.
    if status1 == reqwest::StatusCode::ACCEPTED {
        let resp2 = client
            .post(format!("http://{}/repos/testalias/reindex", addr))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp2.status(),
            reqwest::StatusCode::CONFLICT,
            "second concurrent request should be 409 Conflict"
        );
        let body: serde_json::Value = resp2.json().await.unwrap();
        assert_eq!(body["status"], "conflict");
    }
}

/// Unit tests for `validate_path_within_allowed_roots`.
///
/// These tests mutate the `CODESEARCH_ALLOWED_ROOTS` env var. Per the
/// AGENTS.md rule they are `#[serial]` and restore the var via `EnvRestore`:
/// a private Mutex cannot protect against non-serial tests elsewhere in the
/// process that READ the var through the real handlers (the add_repo
/// handler test below), which is exactly the 403 flake this closed.
#[cfg(test)]
mod allowed_roots_tests {
    use super::*;
    use crate::testing::EnvRestore;
    use serial_test::serial;
    use std::path::PathBuf;

    /// Helper: create a unique temp dir per test, return its canonical path.
    fn temp_root(suffix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("codesearch_test_roots_{}", suffix));
        let _ = std::fs::create_dir_all(&dir);
        safe_canonicalize(&dir).unwrap()
    }

    #[serial]
    #[test]
    fn env_unset_allows_all() {
        let _env = EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
        let path = PathBuf::from("/some/random/path");
        assert!(validate_path_within_allowed_roots(&path).is_ok());
    }

    #[serial]
    #[test]
    fn env_empty_allows_all() {
        let _env = EnvRestore::set(&[(ALLOWED_ROOTS_ENV, "")]);
        let path = PathBuf::from("/some/random/path");
        assert!(validate_path_within_allowed_roots(&path).is_ok());
    }

    #[serial]
    #[test]
    fn path_within_root_is_allowed() {
        let _env = EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
        let root = temp_root("within");
        std::env::set_var(ALLOWED_ROOTS_ENV, root.display().to_string());
        let child = root.join("my-project");
        let _ = std::fs::create_dir_all(&child);
        let canonical_child = safe_canonicalize(&child).unwrap();
        assert!(validate_path_within_allowed_roots(&canonical_child).is_ok());
    }

    #[serial]
    #[test]
    fn exact_root_match_is_allowed() {
        let _env = EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
        let root = temp_root("exact");
        std::env::set_var(ALLOWED_ROOTS_ENV, root.display().to_string());
        assert!(validate_path_within_allowed_roots(&root).is_ok());
    }

    #[serial]
    #[test]
    fn path_outside_root_is_rejected() {
        let _env = EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
        let root = temp_root("outside");
        std::env::set_var(ALLOWED_ROOTS_ENV, root.display().to_string());
        // Construct a path guaranteed outside the temp root
        let outside = if cfg!(windows) {
            PathBuf::from("C:\\Windows\\System32")
        } else {
            PathBuf::from("/etc")
        };
        assert!(
            !outside.starts_with(&root),
            "Test setup error: outside path '{}' must not overlap root '{}'",
            outside.display(),
            root.display()
        );
        let result = validate_path_within_allowed_roots(&outside);
        assert!(result.is_err(), "Expected rejection for path outside root");
        assert!(result.unwrap_err().contains("outside allowed roots"));
    }

    #[serial]
    #[test]
    fn all_nonexistent_roots_rejects() {
        let _env = EnvRestore::set(&[(
            ALLOWED_ROOTS_ENV,
            "/nonexistent/path/abc;/also/nonexistent/xyz",
        )]);
        let some_path = std::env::temp_dir();
        let canonical = safe_canonicalize(&some_path).unwrap();
        let result = validate_path_within_allowed_roots(&canonical);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("No valid roots found"));
    }

    #[serial]
    #[test]
    fn semicolons_with_empty_segments_works() {
        let _env = EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
        let root = temp_root("semicolons");
        std::env::set_var(ALLOWED_ROOTS_ENV, format!(";{};;", root.display()));
        let child = root.join("project");
        let _ = std::fs::create_dir_all(&child);
        let canonical_child = safe_canonicalize(&child).unwrap();
        assert!(validate_path_within_allowed_roots(&canonical_child).is_ok());
    }

    #[serial]
    #[test]
    fn multiple_roots_any_match() {
        let _env = EnvRestore::remove(&[ALLOWED_ROOTS_ENV]);
        let root1 = temp_root("multi1");
        let root2 = temp_root("multi2");

        std::env::set_var(
            ALLOWED_ROOTS_ENV,
            format!("{};{}", root1.display(), root2.display()),
        );

        // Path under root1
        let child1 = root1.join("project");
        let _ = std::fs::create_dir_all(&child1);
        let canonical1 = safe_canonicalize(&child1).unwrap();
        assert!(validate_path_within_allowed_roots(&canonical1).is_ok());

        // Path under root2
        let child2 = root2.join("project");
        let _ = std::fs::create_dir_all(&child2);
        let canonical2 = safe_canonicalize(&child2).unwrap();
        assert!(validate_path_within_allowed_roots(&canonical2).is_ok());
    }
}

/// The reserved virtual "all" group must resolve to every registered alias
/// via the serve-layer entry point used by MCP tools (issue #131).
#[test]
fn resolve_group_aliases_all_returns_every_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    std::fs::create_dir(&repo_a).unwrap();
    std::fs::create_dir(&repo_b).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_a, Some("alpha".to_string()))
        .unwrap();
    config
        .register_with_alias(repo_b, Some("beta".to_string()))
        .unwrap();

    let state = state_with_config(config);

    let aliases = state
        .resolve_group_aliases(crate::constants::ALL_GROUP_NAME)
        .expect("'all' should resolve");
    assert_eq!(aliases, vec!["alpha".to_string(), "beta".to_string()]);

    // "all" is never stored — an unknown real group still errors.
    assert!(state.resolve_group_aliases("does-not-exist").is_err());
}

/// Group resolution through the serve layer must expand to every registered
/// repo sharing a member's git identity, and a `groups_meta` opt-out must
/// keep the group exact (card #261 TODO 2).
#[test]
fn resolve_group_aliases_expands_worktrees_and_honors_opt_out() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    let wt = tmp.path().join("wt");
    let other = tmp.path().join("other");
    std::fs::create_dir(&main).unwrap();
    std::fs::create_dir(&wt).unwrap();
    std::fs::create_dir(&other).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(main, Some("main".to_string()))
        .unwrap();
    config
        .register_with_alias(wt, Some("wt".to_string()))
        .unwrap();
    config
        .register_with_alias(other, Some("other".to_string()))
        .unwrap();
    let identity = format!("{}/.git", tmp.path().join("main").display());
    config
        .repos_meta
        .entry("main".to_string())
        .or_default()
        .git_common_dir = Some(identity.clone());
    config
        .repos_meta
        .entry("wt".to_string())
        .or_default()
        .git_common_dir = Some(identity);
    config
        .add_group("g".to_string(), vec!["main".to_string()])
        .unwrap();

    let state = state_with_config(config.clone());
    let aliases = state.resolve_group_aliases("g").expect("group resolves");
    assert_eq!(
        aliases,
        vec!["main".to_string(), "wt".to_string()],
        "serve-side resolution must expand to the family, sorted extras last"
    );

    // Opt-out: the group resolves to exactly its member again.
    config.groups_meta.insert(
        "g".to_string(),
        crate::db_discovery::repos::GroupMeta {
            expand_worktrees: false,
        },
    );
    let state = state_with_config(config);
    let aliases = state.resolve_group_aliases("g").expect("group resolves");
    assert_eq!(aliases, vec!["main".to_string()]);
}

/// Tests for `build_streamable_http_config` — DNS rebinding defence env vars
/// (`CODESEARCH_ALLOWED_HOSTS`, `CODESEARCH_DISABLE_HOST_VALIDATION`) added
/// for issue #149 / GHSA-89vp-x53w-74fx.
mod allowed_hosts_tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialize env var mutations across parallel test threads (same pattern
    /// as `allowed_roots_tests`). Different env vars from `allowed_roots_tests`
    /// so cross-module parallelism is safe.
    static ENV_LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    fn clear_env() {
        std::env::remove_var(ALLOWED_HOSTS_ENV);
        std::env::remove_var(DISABLE_HOST_VALIDATION_ENV);
    }

    #[test]
    fn default_is_loopback_only() {
        let _guard = lock();
        clear_env();
        let config = build_streamable_http_config();
        assert_eq!(
            config.allowed_hosts,
            vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ]
        );
    }

    #[test]
    fn custom_allowed_hosts_replaces_default() {
        let _guard = lock();
        clear_env();
        std::env::set_var(ALLOWED_HOSTS_ENV, "codesearch.internal, codesearch:39725");
        let config = build_streamable_http_config();
        assert_eq!(
            config.allowed_hosts,
            vec![
                "codesearch.internal".to_string(),
                "codesearch:39725".to_string(),
            ]
        );
    }

    #[test]
    fn disable_validation_clears_allowlist() {
        let _guard = lock();
        clear_env();
        std::env::set_var(DISABLE_HOST_VALIDATION_ENV, "1");
        let config = build_streamable_http_config();
        assert!(
            config.allowed_hosts.is_empty(),
            "disable_allowed_hosts() should produce an empty allowlist"
        );
    }

    #[test]
    fn disable_validation_accepts_true_case_insensitive() {
        let _guard = lock();
        clear_env();
        std::env::set_var(DISABLE_HOST_VALIDATION_ENV, "TRUE");
        let config = build_streamable_http_config();
        assert!(config.allowed_hosts.is_empty());
    }

    #[test]
    fn disable_validation_ignores_other_values() {
        let _guard = lock();
        clear_env();
        std::env::set_var(DISABLE_HOST_VALIDATION_ENV, "yes");
        let config = build_streamable_http_config();
        // Not "1" or "true" → rmcp default applies.
        assert_eq!(config.allowed_hosts.len(), 3);
    }

    #[test]
    fn empty_allowed_hosts_falls_back_to_default() {
        let _guard = lock();
        clear_env();
        std::env::set_var(ALLOWED_HOSTS_ENV, "  ,  ,  ");
        let config = build_streamable_http_config();
        assert_eq!(
            config.allowed_hosts,
            vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
            "all-empty entries should leave the rmcp default intact"
        );
    }

    #[test]
    fn disable_overrides_allowed_hosts() {
        let _guard = lock();
        clear_env();
        std::env::set_var(ALLOWED_HOSTS_ENV, "codesearch.internal");
        std::env::set_var(DISABLE_HOST_VALIDATION_ENV, "true");
        let config = build_streamable_http_config();
        assert!(
            config.allowed_hosts.is_empty(),
            "DISABLE_HOST_VALIDATION takes precedence over ALLOWED_HOSTS"
        );
    }
}

/// Tests for `extract_host_from_url` — used solely by the keep-warm
/// misconfiguration sanity check (a keep-warm target host that doesn't look
/// like "self" gets a loud warning; see the diagnosis this shipped with in
/// `.docs/DIAGNOSE_FEDERATED_KEEP_WARM.md`).
mod keep_warm_host_extraction_tests {
    use super::*;

    #[test]
    fn extracts_host_from_plain_http_url() {
        assert_eq!(
            extract_host_from_url("http://127.0.0.1:8080/healthz"),
            Some("127.0.0.1".to_string())
        );
    }

    #[test]
    fn extracts_host_from_https_url_without_port() {
        assert_eq!(
            extract_host_from_url("https://happywave-063747be.azurecontainerapps.io/healthz"),
            Some("happywave-063747be.azurecontainerapps.io".to_string())
        );
    }

    #[test]
    fn extracts_host_with_no_scheme() {
        // The keep-warm URL is user-supplied (CLI flag or env var) and never
        // validated to include a scheme — must not panic or silently return
        // the whole string including a path.
        assert_eq!(
            extract_host_from_url("localhost:39725/healthz"),
            Some("localhost".to_string())
        );
    }

    #[test]
    fn extracts_ipv6_host_preserving_brackets() {
        // A bare rsplit_once(':') would wrongly split inside the IPv6
        // literal itself (e.g. on the last `:` in `::1`) if not guarded.
        assert_eq!(
            extract_host_from_url("http://[::1]:8080/healthz"),
            Some("[::1]".to_string())
        );
    }

    #[test]
    fn strips_query_and_fragment_before_host_ends() {
        assert_eq!(
            extract_host_from_url("http://example.com/healthz?x=1#frag"),
            Some("example.com".to_string())
        );
    }

    #[test]
    fn returns_none_for_empty_host() {
        assert_eq!(extract_host_from_url("http:///healthz"), None);
    }
}

/// The keep-warm "target isn't self" warning must fire on a genuine
/// misconfiguration and stay silent on the cloud deployment where keep-warm is
/// actually supposed to run. Getting the latter wrong is worse than having no
/// check at all: a warning that fires on every correct cold start trains
/// operators to ignore it.
#[cfg(test)]
mod keep_warm_foreign_target_tests {
    use super::*;

    /// The regression this rule exists for: on Azure Container Apps the process
    /// binds `0.0.0.0` while the keep-warm target is correctly the ingress
    /// FQDN. A naive host comparison flags that as "not self" and warns on
    /// every cold start of the only correct deployment.
    #[test]
    fn wildcard_bind_never_warns_even_for_a_foreign_looking_fqdn() {
        for wildcard in ["0.0.0.0", "::", "[::]", "0:0:0:0:0:0:0:0", ""] {
            assert_eq!(
                keep_warm_foreign_target(
                    "https://codesearch-serve.azurecontainerapps.io",
                    wildcard
                ),
                None,
                "wildcard bind {wildcard:?} must not warn — our external host is unknown"
            );
        }
    }

    /// The case the check exists to catch: a concretely-bound local serve whose
    /// keep-warm URL points at somebody else's cloud replica.
    #[test]
    fn concrete_bind_warns_for_a_different_host() {
        assert_eq!(
            keep_warm_foreign_target("https://peer.example.com/healthz", "192.168.1.10"),
            Some("peer.example.com".to_string())
        );
    }

    #[test]
    fn matching_host_does_not_warn() {
        assert_eq!(
            keep_warm_foreign_target("http://192.168.1.10:39725/healthz", "192.168.1.10"),
            None
        );
    }

    #[test]
    fn loopback_targets_are_always_treated_as_self() {
        for target in [
            "http://localhost:39725/healthz",
            "http://127.0.0.1:39725/healthz",
            "http://[::1]:39725/healthz",
        ] {
            assert_eq!(
                keep_warm_foreign_target(target, "192.168.1.10"),
                None,
                "{target} is loopback and must not warn"
            );
        }
    }

    /// No extractable host → nothing to compare → no warning.
    #[test]
    fn unparseable_target_does_not_warn() {
        assert_eq!(
            keep_warm_foreign_target("http:///healthz", "192.168.1.10"),
            None
        );
    }
}

// ===========================================================================
// GET /indexing — freshness probe (grep-guard wait-and-retry, todo #55)
// ===========================================================================

/// Helper: a repos map from (alias, root) pairs.
fn repos_map(entries: &[(&str, &str)]) -> std::collections::HashMap<String, std::path::PathBuf> {
    entries
        .iter()
        .map(|(a, p)| (a.to_string(), std::path::PathBuf::from(p)))
        .collect()
}

#[test]
fn containing_repo_alias_matches_subdir_but_not_sibling_prefix() {
    let repos = repos_map(&[("alpha", "/base/alpha"), ("beta", "/base/beta")]);

    // Exact root.
    assert_eq!(
        containing_repo_alias(&repos, Path::new("/base/alpha")),
        Some("alpha".to_string())
    );
    // File inside the repo.
    assert_eq!(
        containing_repo_alias(&repos, Path::new("/base/alpha/src/main.rs")),
        Some("alpha".to_string())
    );
    // Component boundary: /base/alpha-x is NOT inside /base/alpha.
    assert_eq!(
        containing_repo_alias(&repos, Path::new("/base/alpha-x/file.rs")),
        None,
        "string-prefix sibling must not match"
    );
    // Entirely outside.
    assert_eq!(containing_repo_alias(&repos, Path::new("/elsewhere")), None);
}

#[test]
fn containing_repo_alias_prefers_nested_repo() {
    // Two registered repos, one nested inside the other's tree: the inner
    // (longer root) must win so the freshness answer is about the repo the
    // path actually belongs to.
    let repos = repos_map(&[("outer", "/base"), ("inner", "/base/inner")]);
    assert_eq!(
        containing_repo_alias(&repos, Path::new("/base/inner/src/a.rs")),
        Some("inner".to_string())
    );
    assert_eq!(
        containing_repo_alias(&repos, Path::new("/base/other/src/b.rs")),
        Some("outer".to_string())
    );
}

#[test]
fn containing_repo_alias_case_insensitive_only_on_windows() {
    let repos = repos_map(&[("alpha", "/Base/Alpha")]);
    let hit = containing_repo_alias(&repos, Path::new("/base/alpha/x.rs"));
    if cfg!(windows) {
        assert_eq!(hit, Some("alpha".to_string()));
    } else {
        assert_eq!(hit, None, "unix path matching stays case-sensitive");
    }
}

#[test]
fn freshness_for_path_reports_indexing_state() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("repo");

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("fresh".to_string()))
        .unwrap();

    let state = Arc::new(ServeState::new(config, None));
    let target = repo_path.join("src").join("lib.rs");

    // Idle: covered, not indexing.
    let (alias, indexing) = state.freshness_for_path(&target.to_string_lossy());
    assert_eq!(alias.as_deref(), Some("fresh"));
    assert!(!indexing);

    // Mid-reindex (the exact state a branch-switch full refresh puts the
    // repo in — make_indexing_status_callback inserts around it).
    state.begin_indexing("fresh", IndexingOwner::Watcher);
    let (_, indexing) = state.freshness_for_path(&target.to_string_lossy());
    assert!(indexing, "begin_indexing must surface as indexing=true");

    state.end_indexing("fresh", IndexingOwner::Watcher);
    let (_, indexing) = state.freshness_for_path(&target.to_string_lossy());
    assert!(!indexing);

    // Unknown path: not covered, no crash.
    let (alias, indexing) = state.freshness_for_path("/definitely/not/registered");
    assert_eq!(alias, None);
    assert!(!indexing);
}

#[tokio::test]
async fn indexing_route_answers_json() {
    // Route + handler wiring: a GET with a covered path returns our JSON
    // (never axum's empty 404), with the covered/indexing fields present.
    let tmp = tempfile::tempdir().unwrap();
    let raw_repo = tmp.path().join("hooked");
    std::fs::create_dir(&raw_repo).unwrap();
    // CANONICALIZE (same trap as remove_order_tests' make_proj): on the
    // Windows CI runner the temp root sits under an 8.3 short name
    // (RUNNER~1) that only canonicalize resolves, and register canonicalizes
    // before storing — querying with the raw path made covered=false there
    // (green locally, red on CI).
    let repo_path = crate::cache::safe_canonicalize(&raw_repo).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("hooked".to_string()))
        .unwrap();

    let state = Arc::new(ServeState::new(config, None));

    let app = axum::Router::new()
        .route(
            crate::constants::INDEXING_PATH,
            axum::routing::get(indexing_handler),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    // Temp paths are safe ASCII; normalise backslashes so the query string is
    // legal as-is (component matching treats / and \ identically on Windows).
    let covered = repo_path.to_string_lossy().replace('\\', "/");

    // Covered path.
    let resp = client
        .get(format!(
            "http://{addr}/indexing?path={covered}",
            addr = addr
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["covered"], serde_json::json!(true));
    assert_eq!(body["alias"], serde_json::json!("hooked"));
    assert_eq!(body["indexing"], serde_json::json!(false));

    // Uncovered path.
    let resp = client
        .get(format!(
            "http://{addr}/indexing?path=/nowhere/at/all",
            addr = addr
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["covered"], serde_json::json!(false));
    assert_eq!(body["indexing"], serde_json::json!(false));
}

/// Long-poll: a request with `&wait=` is held until the repo's markers clear
/// and then answers with the settled state, so the grep guard issues one
/// request instead of probing every few seconds.
#[tokio::test]
async fn indexing_long_poll_answers_the_moment_the_reindex_ends() {
    let tmp = tempfile::tempdir().unwrap();
    let raw_repo = tmp.path().join("held");
    std::fs::create_dir(&raw_repo).unwrap();
    let repo_path = crate::cache::safe_canonicalize(&raw_repo).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("held".to_string()))
        .unwrap();

    let state = Arc::new(ServeState::new(config, None));
    state.begin_indexing("held", IndexingOwner::Watcher);

    let app = axum::Router::new()
        .route(
            crate::constants::INDEXING_PATH,
            axum::routing::get(indexing_handler),
        )
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let covered = repo_path.to_string_lossy().replace('\\', "/");
    let url = format!("http://{addr}/indexing?path={covered}&wait=10");

    let request = tokio::spawn(async move {
        reqwest::Client::new()
            .get(url)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()
    });

    // Still rebuilding: the request must be held, not answered as settled.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(
        !request.is_finished(),
        "the long-poll must not answer while the repo is indexing"
    );

    state.end_indexing("held", IndexingOwner::Watcher);

    let body = tokio::time::timeout(std::time::Duration::from_secs(5), request)
        .await
        .expect("the marker change must wake the held request")
        .unwrap();
    assert_eq!(body["covered"], serde_json::json!(true));
    assert_eq!(body["indexing"], serde_json::json!(false));
    // The !is_finished() check above is what proves the request was held; this
    // only proves the field reports it. Keep the bound loose: the clock starts
    // when the server registers the request, which can be a few ms after the
    // sleep begins (a 150ms hold measured 79ms on a fast machine).
    assert!(
        body["waited_ms"].as_u64().unwrap() >= 1,
        "the answer reports how long the request was held: {body}"
    );
}

/// `wait_indexing_settled` — the wait primitive the semantic search's
/// `wait_secs` rides on. Settles immediately for an idle repo, parks while
/// the marker is live, wakes the moment the marker clears, and answers
/// false when the budget runs out.
#[tokio::test]
async fn wait_indexing_settled_wakes_on_marker_end_and_times_out() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("wt");
    std::fs::create_dir(&repo_path).unwrap();
    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path, Some("wt".to_string()))
        .unwrap();
    let state = Arc::new(ServeState::new(config, None));

    use crate::mcp::ServeHandle as _;

    // Idle repo: settled at once.
    assert!(
        state.wait_indexing_settled("wt", 1).await,
        "an idle repo is settled immediately"
    );

    // Live marker: the wait parks, then wakes on end_indexing.
    state.begin_indexing("wt", IndexingOwner::Watcher);
    let s = state.clone();
    let task = tokio::spawn(async move { s.wait_indexing_settled("wt", 10).await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !task.is_finished(),
        "the wait must park while the indexing marker is live"
    );
    state.end_indexing("wt", IndexingOwner::Watcher);
    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("the marker end must wake the parked wait")
        .unwrap();
    assert!(settled, "a woken wait reports settled");

    // Zero budget against a live marker: immediate false, no parking.
    state.begin_indexing("wt", IndexingOwner::Watcher);
    assert!(
        !state.wait_indexing_settled("wt", 0).await,
        "a zero budget times out immediately"
    );
    state.end_indexing("wt", IndexingOwner::Watcher);
}

/// `wait=0` (and a request without the parameter) answers immediately: that
/// is what keeps older callers, and this client against an older hub, working.
#[tokio::test]
async fn indexing_without_wait_answers_immediately_while_indexing() {
    let tmp = tempfile::tempdir().unwrap();
    let raw_repo = tmp.path().join("busy");
    std::fs::create_dir(&raw_repo).unwrap();
    let repo_path = crate::cache::safe_canonicalize(&raw_repo).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("busy".to_string()))
        .unwrap();

    let state = Arc::new(ServeState::new(config, None));
    state.begin_indexing("busy", IndexingOwner::Watcher);

    let app = axum::Router::new()
        .route(
            crate::constants::INDEXING_PATH,
            axum::routing::get(indexing_handler),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let covered = repo_path.to_string_lossy().replace('\\', "/");
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reqwest::Client::new()
            .get(format!("http://{addr}/indexing?path={covered}&wait=0"))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>(),
    )
    .await
    .expect("wait=0 must answer at once")
    .unwrap();

    assert_eq!(body["indexing"], serde_json::json!(true));
    assert!(
        body["waited_ms"].as_u64().unwrap() < 100,
        "no hold was requested"
    );
}

/// `?wait=NaN` (any non-finite value) must answer at once: `f64::from_str`
/// accepts NaN and `clamp` propagates it, and `Duration::from_secs_f64` panics
/// on it, which used to kill the connection task.
#[tokio::test]
async fn indexing_with_a_non_finite_wait_answers_immediately_while_indexing() {
    let tmp = tempfile::tempdir().unwrap();
    let raw_repo = tmp.path().join("nanwait");
    std::fs::create_dir(&raw_repo).unwrap();
    let repo_path = crate::cache::safe_canonicalize(&raw_repo).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("nanwait".to_string()))
        .unwrap();

    let state = Arc::new(ServeState::new(config, None));
    state.begin_indexing("nanwait", IndexingOwner::Watcher);

    let app = axum::Router::new()
        .route(
            crate::constants::INDEXING_PATH,
            axum::routing::get(indexing_handler),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let covered = repo_path.to_string_lossy().replace('\\', "/");
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reqwest::Client::new()
            .get(format!("http://{addr}/indexing?path={covered}&wait=NaN"))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>(),
    )
    .await
    .expect("a non-finite wait must not hang or panic")
    .unwrap();

    assert_eq!(body["indexing"], serde_json::json!(true));
    assert!(
        body["waited_ms"].as_u64().unwrap() < 100,
        "a non-finite wait must be treated as no wait: {body}"
    );
}

// ===========================================================================
// `codesearch index rm` → running serve: end-to-end delegation (todo #48 L2)
// ===========================================================================

/// Shared envelope for the Layer-2 e2e tests below: pin the delegation env
/// vars to a fresh temp repos.json, seed it via `seed`, spawn a REAL serve
/// (the two routes the CLI `index rm` delegation touches: `GET /health` and
/// the real `remove_repo_handler` at `DELETE /repos/{alias}`) sharing that
/// config, and wait (bounded, panicking on timeout) for it to accept.
///
/// Every step here is trap-sensitive, which is why it is a helper and not
/// copy-paste: env vars must be pinned BEFORE `cfg.save()` or the seed lands
/// in the developer's REAL registry; the port must come from
/// `listener.local_addr().port()` (never the SocketAddr — its Display form
/// makes the env var unparseable, the port silently falls back to the
/// DEFAULT 39725, and the delegation fires a live DELETE at a developer's
/// running serve); `SERVE_HOST_ENV` must be pinned to loopback or a stray
/// machine-level value sends the probe elsewhere entirely.
///
/// Returns `(state, port, env_guard)`. The caller MUST keep the
/// [`crate::testing::EnvRestore`] guard bound for the whole test — dropping
/// it (e.g. letting a helper-internal guard die) unpins the vars before the
/// delegation runs. This is why the guard is returned rather than held here.
/// The helper lives in this module rather than `src/testing.rs` because the
/// handlers it routes are private to `serve`.
async fn spawn_rm_delegation_test_serve<F>(
    tmp: &std::path::Path,
    seed: F,
) -> (Arc<ServeState>, u16, crate::testing::EnvRestore)
where
    F: FnOnce(&mut ReposConfig),
{
    let cfg_path = tmp.join("repos.json");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // Env vars FIRST, then seed repos.json (ordering trap: see doc above).
    let env = crate::testing::EnvRestore::set(&[
        (
            crate::constants::REPOS_CONFIG_ENV,
            &cfg_path.to_string_lossy(),
        ),
        (crate::constants::SERVE_PORT_ENV, port.to_string().as_str()),
        (crate::constants::SERVE_HOST_ENV, "127.0.0.1"),
    ]);
    let mut cfg = ReposConfig::default();
    seed(&mut cfg);
    cfg.save().expect("seed repos.json save must succeed");
    assert!(
        cfg_path.exists(),
        "seed repos.json must land in the temp path, not the global default"
    );

    let state = Arc::new(ServeState::new(cfg, Some(cfg_path.clone())));
    let app = axum::Router::new()
        .route(
            crate::constants::HEALTH_PATH,
            axum::routing::get(health_handler),
        )
        .route("/repos/{alias}", axum::routing::delete(remove_repo_handler))
        .with_state(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    // Bounded readiness wait that FAILS LOUDLY on timeout (a silent exit
    // here surfaces downstream as an unrelated delegation failure).
    let mut ready = false;
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .is_ok()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(ready, "test serve never became ready on port {port}");
    (state, port, env)
}

/// The full Layer-2 acceptance path: a running serve instance holds the
/// repo's registration; `remove_from_index` (the CLI code path) must
/// DELEGATE to it (health probe → DELETE /repos/{alias}), serve must stop
/// holders and delete the DB directory WITHOUT being stopped, repos.json
/// must lose the entry, and a later query for the alias must be a clean
/// "Unknown alias" (no zombie stores) — all without stopping serve.
#[tokio::test]
#[serial_test::serial]
async fn index_rm_delegates_to_running_serve_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let raw_proj = tmp.path().join("e2eproj");
    std::fs::create_dir(&raw_proj).unwrap();
    let proj = crate::cache::safe_canonicalize(&raw_proj).unwrap();
    // A real (empty) DB directory — stand-in for the LMDB dir; deleting it
    // exercises the same remove_dir_all path without opening a real env.
    std::fs::create_dir(proj.join(".codesearch.db")).unwrap();

    let (state, _port, _env) = spawn_rm_delegation_test_serve(tmp.path(), |cfg| {
        cfg.register(proj.clone());
    })
    .await;
    // Capture the alias the registration derived (directory-name based) so
    // the post-removal probe below addresses exactly what was registered.
    let alias = ReposConfig::load()
        .expect("seeded repos.json reload")
        .repos
        .iter()
        .find(|(_, p)| **p == proj)
        .map(|(a, _)| a.clone())
        .expect("seeded config must contain the proj");

    // The CLI path — must delegate (serve is reachable) and succeed.
    crate::index::remove_from_index(Some(proj.clone()), false, false)
        .await
        .expect("delegated index rm must succeed");

    // DB directory gone WITHOUT stopping serve.
    assert!(
        !proj.join(".codesearch.db").exists(),
        "serve must delete the DB dir during delegation — no serve stop needed"
    );
    // repos.json (the shared temp file) lost the entry.
    let after = ReposConfig::load().expect("repos.json reload after rm");
    assert!(
        !after.repos.values().any(|p| p == &proj),
        "entry must be unregistered from repos.json, still has: {:?}",
        after.repos.values().collect::<Vec<_>>()
    );

    // Later queries for the alias: a clean "Unknown alias", not a zombie
    // store resurrecting the repo (todo #48 L2 acceptance criterion 3).
    let err = state
        .remove_repo_with_budget(
            &alias,
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            false,
        )
        .await
        .expect_err("removing an unregistered alias must fail");
    assert!(
        err.to_string().contains("Unknown alias"),
        "expected a clean Unknown-alias error, got: {err:#}"
    );
}

/// The hard variant of the Layer-2 acceptance ("file-delete succeeds without
/// serve-stop"): the running serve does not merely KNOW the repo — it holds a
/// REAL open LMDB environment on the `.codesearch.db` directory (a Warm
/// `RepoState`, exactly what a live query leaves behind). `remove_from_index`
/// must still delete the directory in one shot via delegation, without
/// stopping serve. The eviction is pinned from both sides: the registry
/// provably held a live env BEFORE the removal (precondition assert), and the
/// repos-map entry is gone AFTER it — while a holder is live the mmap'd
/// data/lock files cannot be deleted on Windows, so the dir-gone assert and
/// the eviction assert together prove the mechanism the locked-delete path
/// depends on, cross-platform.
///
/// The store is opened via the production `try_open_stores` path (creating
/// the DB dir for real), and the returned `Arc<SharedStores>` is MOVED into
/// `RepoState::Warm` with no clone kept — the test process must not itself
/// be the extra holder that defeats the delete.
#[tokio::test]
#[serial_test::serial]
async fn index_rm_deletes_db_while_serve_holds_real_lmdb_env() {
    let tmp = tempfile::tempdir().unwrap();
    let raw_proj = tmp.path().join("heldenv");
    std::fs::create_dir(&raw_proj).unwrap();
    let proj = crate::cache::safe_canonicalize(&raw_proj).unwrap();
    let db_path = proj.join(DB_DIR_NAME);
    // No pre-created DB dir: try_open_stores must create it, proving the
    // env we then hold is a real production-shaped store.

    let (state, _port, _env) = spawn_rm_delegation_test_serve(tmp.path(), |cfg| {
        cfg.register_with_alias(proj.clone(), Some("heldenv".to_string()))
            .expect("seed registration must succeed");
    })
    .await;

    // Serve opens the repo FOR REAL — a live LMDB env under db_path.
    let opened = state
        .try_open_stores("heldenv", &db_path, true, false, None)
        .expect("opening a real store for a brand-new repo must succeed");
    let OpenedStores::Write(stores) = opened else {
        panic!("brand-new repo must open Write, not Readonly");
    };
    // Move the Arc in; keep NO clone (a test-side clone would be exactly the
    // transient holder class remove_repo's retry has to out-wait).
    state
        .repos
        .insert("heldenv".to_string(), RepoState::Warm { stores });

    // Precondition: the env is genuinely held — this is what makes the
    // delete impossible on Windows until serve's eviction releases it.
    assert!(
        !crate::lmdb_registry::open_holders_under(&db_path).is_empty(),
        "test precondition: a real LMDB holder must be live under the db dir"
    );

    // The CLI path — delegated removal against a serve that HOLDS the env.
    crate::index::remove_from_index(Some(proj.clone()), false, false)
        .await
        .expect("delegated index rm must succeed while serve holds the env");

    // The DB directory is gone — deleted BY SERVE, in-place, serve still up.
    assert!(
        !db_path.exists(),
        "serve must delete the really-held DB dir without being stopped"
    );
    // The eviction genuinely dropped the RepoState (and with it the last
    // Arc<SharedStores>). NOTE: a registry query (`open_holders_under`) is
    // VACUOUS here — the dir is deleted, canonicalize fails, and the helper
    // by design answers "no holders" for a missing path even though a zombie
    // env would still be alive on it (mutation-verified: skipping
    // repos.remove left the test green through that assert on Linux). The
    // repos-map assert is the non-vacuous pin: the Warm entry must be gone.
    // On Windows a skipped eviction additionally fails the dir-gone assert
    // (the mmap'd files refuse deletion while held).
    assert!(
        !state.repos.contains_key("heldenv"),
        "eviction must drop the RepoState — a surviving Warm entry is a zombie holder"
    );
    // repos.json lost the entry.
    let after = ReposConfig::load().expect("repos.json reload after rm");
    assert!(
        !after.repos.values().any(|p| p == &proj),
        "entry must be unregistered from repos.json, still has: {:?}",
        after.repos.values().collect::<Vec<_>>()
    );
    // No zombie: the alias no longer resolves for later queries.
    let err = state
        .remove_repo_with_budget(
            "heldenv",
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            false,
        )
        .await
        .expect_err("removing an unregistered alias must fail");
    assert!(
        err.to_string().contains("Unknown alias"),
        "expected a clean Unknown-alias error, got: {err:#}"
    );
}

/// A cached C# symbol-index Error must NOT outlive the repo it belongs to.
///
/// `repo_statuses_lightweight()` prefers the cached entry over its on-disk
/// probe, so an Error left behind by idle eviction renders a red `C#!` in the
/// TUI forever — a closed repo has no watcher left to retry a rebuild and
/// flip the state to Ready. Regression guard for the frozen-`!` fix observed
/// on a repo whose rebuild lost a one-shot LMDB double-open race days
/// earlier.
#[serial_test::serial]
#[tokio::test]
async fn evicting_idle_repo_clears_frozen_csharp_error_state() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::REPO_IDLE_TIMEOUT_ENV, "1")]);
    let state = ServeState::new(ReposConfig::default(), None);

    // Simulate the poisoned state: an Error + message cached by a failed
    // watcher rebuild, and a last-access old enough to be evicted.
    state
        .csharp_index_status
        .insert("frozen".to_string(), CSharpIndexStatus::Error);
    state.csharp_index_error.insert(
        "frozen".to_string(),
        "LMDB double-open prevented".to_string(),
    );
    state.last_access.insert(
        "frozen".to_string(),
        std::time::Instant::now() - std::time::Duration::from_secs(5),
    );

    state.evict_idle_repos().await;

    assert!(
        !state.csharp_index_status.contains_key("frozen"),
        "eviction must clear the cached C# status — a frozen Error renders red forever otherwise"
    );
    assert!(
        !state.csharp_index_error.contains_key("frozen"),
        "eviction must clear the cached C# error message along with the status"
    );
}

/// Child-process helper for the readonly-recovery sweep tests: builds a full
/// store stack (vector + FTS) at `$CODESEARCH_TEST_SWEEP_DB`. heed refuses a
/// read-only reopen of a path this process opened read-write, so the build
/// must happen in a child (same pattern as tests/readonly_reopen.rs).
#[test]
#[ignore]
fn build_sweep_db_child() {
    let Ok(path) = std::env::var("CODESEARCH_TEST_SWEEP_DB") else {
        eprintln!("skip: CODESEARCH_TEST_SWEEP_DB not set — driven by the parent test");
        return;
    };
    SharedStores::new(std::path::Path::new(&path), 4).expect("child must build the store stack");
}

/// Build a small store stack in a child process, open it readonly in this one,
/// and wire it into a hermetic ServeState under `alias` as a
/// `RepoState::Readonly` entry — the shape the recovery sweep targets.
fn readonly_sweep_state(alias: &str, force_readonly: bool) -> (tempfile::TempDir, Arc<ServeState>) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_dir = tmp.path().join(alias);
    std::fs::create_dir(&repo_dir).expect("repo dir");
    let db_path = repo_dir.join(DB_DIR_NAME);

    let status = std::process::Command::new(std::env::current_exe().expect("current_exe"))
        .args([
            "--exact",
            "serve::tests::build_sweep_db_child",
            "--ignored",
            "--nocapture",
        ])
        .env("CODESEARCH_TEST_SWEEP_DB", &db_path)
        .status()
        .expect("spawn child to build the store stack");
    assert!(
        status.success(),
        "child failed to build the store stack: {status}"
    );
    assert!(
        db_path.exists(),
        "child did not create {} — the --exact name must match the full test path",
        db_path.display()
    );

    let stores = Arc::new(SharedStores::new_readonly(&db_path, 4).expect("readonly open"));

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_dir, Some(alias.to_string()))
        .expect("register repo");
    if force_readonly {
        config.repo_read_only.insert(alias.to_string(), true);
    }
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).expect("save config");
    let state = Arc::new(ServeState::new(config, Some(config_file)));
    state
        .repos
        .insert(alias.to_string(), RepoState::Readonly { stores });
    state
        .last_access
        .insert(alias.to_string(), std::time::Instant::now());
    (tmp, state)
}

/// The startup lock-race fallback must not be a life sentence: while an
/// external process holds the writer lock the sweep keeps the readonly
/// stores, and once the lock is released the sweep drops them so the next
/// query reopens in write mode.
#[test]
fn readonly_fallback_recovers_once_the_writer_lock_releases() {
    let (tmp, state) = readonly_sweep_state("rorec", false);
    let db_path = tmp.path().join("rorec").join(DB_DIR_NAME);

    // Phase A — an external process holds the writer lock: the sweep must
    // keep the readonly entry (the lock is genuinely unavailable).
    let held = codesearch_core::index::acquire_writer_lock(&db_path)
        .expect("the writer lock must be free right now");
    let recovered = state.recover_readonly_fallbacks();
    assert!(
        recovered.is_empty() && state.repos.contains_key("rorec"),
        "a held writer lock must keep the readonly fallback in place"
    );

    // Phase B — the holder exits: the sweep drops the readonly entry so the
    // next query reopens in write mode. On Windows the OS lock release can
    // lag the CloseHandle by a moment (observed once on a GH Actions runner:
    // recover returned [] right after drop), so poll with a deadline instead
    // of demanding the very first sweep see it — production recovery is
    // eventual anyway (the periodic sweep), and the final assert still fails
    // hard if recovery never happens.
    drop(held);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let recovered = loop {
        let recovered = state.recover_readonly_fallbacks();
        if !recovered.is_empty() || std::time::Instant::now() > deadline {
            break recovered;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert_eq!(recovered, vec!["rorec".to_string()]);
    assert!(
        !state.repos.contains_key("rorec"),
        "a free writer lock must drop the readonly fallback for re-open"
    );
}

/// A repo made readonly by config (`repo_read_only`) is a permanent operating
/// mode, not a lost race — the recovery sweep must never touch it, even with
/// the writer lock completely free.
#[test]
fn config_forced_readonly_is_never_recovered() {
    let (_tmp, state) = readonly_sweep_state("forced", true);

    let recovered = state.recover_readonly_fallbacks();
    assert!(
        recovered.is_empty() && state.repos.contains_key("forced"),
        "config-forced readonly must survive the recovery sweep"
    );
}

/// A Write entry that raced into the DashMap during the sweep's snapshot
/// window (external remover + concurrent cold open) owns the writer lock and
/// a running FSW task — the sweep must match the removed value and leave it
/// untouched, exactly like the idle reaper does.
#[test]
fn sweep_never_drops_a_write_entry_that_raced_in() {
    let (_tmp, state) = readonly_sweep_state("raced", false);
    // Reuse the fixture's stores Arc: the registry refuses a second open of
    // the same path in one process. The variant is what the sweep matches on.
    let stores = match state.repos.get("raced") {
        Some(entry) => match entry.value() {
            RepoState::Readonly { stores } => stores.clone(),
            other => panic!("fixture must insert Readonly, got {other:?}"),
        },
        None => panic!("fixture must insert the alias"),
    };
    state.repos.insert(
        "raced".to_string(),
        RepoState::Write {
            stores,
            index_manager: None,
            cancel_token: CancellationToken::new(),
        },
    );

    let recovered = state.recover_readonly_fallbacks();
    assert!(
        recovered.is_empty(),
        "a raced-in Write entry must not be reported as recovered"
    );
    assert!(
        state.repos.contains_key("raced"),
        "a raced-in Write entry must survive the sweep"
    );
}

/// A build longer than the idle timeout must not leave the repo "idle" the
/// instant it finishes: the reaper skips an indexing repo AND restarts its idle
/// clock, so the first sweep after the build still finds it fresh.
///
/// Regression guard: the reaper used to skip indexing repos without touching
/// `last_access`, so a 30+ minute SCIP/index run ended with the repo already
/// past the timeout and the very next sweep evicted it.
#[tokio::test]
#[serial]
async fn idle_reaper_restarts_the_idle_clock_of_an_indexing_repo() {
    let _env = crate::testing::EnvRestore::set(&[
        (crate::constants::REPO_IDLE_TIMEOUT_ENV, "60"),
        (crate::constants::MAX_INDEXING_SECS_ENV, "600"),
    ]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let db_path = crate::cache::safe_canonicalize(tmp.path())
        .unwrap()
        .join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("longbuild", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };
    state
        .repos
        .insert("longbuild".to_string(), RepoState::Warm { stores });
    let long_ago = || {
        Instant::now()
            .checked_sub(Duration::from_secs(120))
            .expect("monotonic clock at least 2 minutes old")
    };
    state
        .last_access
        .insert("longbuild".to_string(), long_ago());
    assert!(state.begin_indexing("longbuild", IndexingOwner::Reindex));

    state.evict_idle_repos().await;
    assert!(
        state.repos.contains_key("longbuild"),
        "a repo past the idle timeout must not be evicted while it is indexing"
    );
    let age = state.last_access.get("longbuild").unwrap().elapsed();
    assert!(
        age < Duration::from_secs(60),
        "a sweep that sees the repo indexing must restart its idle clock, age was {age:?}"
    );

    state.end_indexing("longbuild", IndexingOwner::Reindex);
    state.evict_idle_repos().await;
    assert!(
        state.repos.contains_key("longbuild"),
        "the first sweep after the build must find the repo fresh, not idle"
    );

    // Control: once the idle period really passes, the reaper still evicts.
    state
        .last_access
        .insert("longbuild".to_string(), long_ago());
    state.evict_idle_repos().await;
    assert!(
        !state.repos.contains_key("longbuild"),
        "a repo idle past the timeout with no build running must still be evicted"
    );
}

/// The lazy-open initial refresh publishes a progress entry but takes no
/// indexing marker, so `is_indexing` alone misses it: the reaper evicted a
/// repo whose first refresh was still embedding, and the eviction killed the
/// refresh's FTS commit with os error 5 (2026-12-06 incident). A live
/// progress entry for the repo's db must hold the eviction off the same way
/// a marker does.
#[tokio::test]
#[serial]
async fn idle_reaper_spares_a_repo_with_a_live_progress_entry() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::REPO_IDLE_TIMEOUT_ENV, "60")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = crate::cache::safe_canonicalize(tmp.path()).unwrap();
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(repo_path.clone(), Some("lazyrefresh".to_string()))
            .unwrap();
    }
    let db_path = repo_path.join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("lazyrefresh", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };
    state
        .repos
        .insert("lazyrefresh".to_string(), RepoState::Warm { stores });
    let long_ago = || {
        Instant::now()
            .checked_sub(Duration::from_secs(120))
            .expect("monotonic clock at least 2 minutes old")
    };
    state
        .last_access
        .insert("lazyrefresh".to_string(), long_ago());

    // The refresh's published entry (the pass owns the guard while running).
    let guard = crate::index::progress::begin(&db_path);
    state.evict_idle_repos().await;
    assert!(
        state.repos.contains_key("lazyrefresh"),
        "a repo past the idle timeout must not be evicted while its initial refresh runs"
    );
    let age = state.last_access.get("lazyrefresh").unwrap().elapsed();
    assert!(
        age < Duration::from_secs(60),
        "a sweep that sees the refresh must restart the idle clock, age was {age:?}"
    );

    // The pass finished (guard dropped): the restarted clock keeps it safe.
    drop(guard);
    state.evict_idle_repos().await;
    assert!(
        state.repos.contains_key("lazyrefresh"),
        "the first sweep after the refresh must find the repo fresh, not idle"
    );

    // Control: once the idle period really passes, the reaper still evicts.
    state
        .last_access
        .insert("lazyrefresh".to_string(), long_ago());
    state.evict_idle_repos().await;
    assert!(
        !state.repos.contains_key("lazyrefresh"),
        "a repo idle past the timeout with no refresh running must still be evicted"
    );
}

/// Eviction must join the cancelled FSW task instead of detaching it.
///
/// A detached task keeps its `Arc<SharedStores>` clone — and therefore the
/// LMDB env — open for a moment after eviction returns; a query arriving in
/// that window cold-opened the repo, tripped the double-open guard and
/// cached `Conflicted`, which then failed every retry while the holder lived
/// (2026-12-08 opencode incident: repo rendered ✗ error until serve
/// restarted). The join makes eviction return only after the env is
/// actually released (bounded — a stuck task still detaches).
#[tokio::test]
#[serial]
async fn eviction_joins_the_cancelled_fsw_task_before_releasing_the_repo() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::REPO_IDLE_TIMEOUT_ENV, "1")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = crate::cache::safe_canonicalize(tmp.path()).unwrap();
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(repo_path.clone(), Some("evictjoin".to_string()))
            .unwrap();
    }
    let db_path = repo_path.join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("evictjoin", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };

    // A Write repo whose "FSW" task lingers 300 ms AFTER the cancel before
    // dropping its stores clone — exactly the detached-drain window.
    let cancel = CancellationToken::new();
    let task_stores = stores.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        drop(task_stores);
    });
    state.repos.insert(
        "evictjoin".to_string(),
        RepoState::Write {
            stores,
            index_manager: None,
            cancel_token: cancel,
        },
    );
    state.fsw_tasks.insert("evictjoin".to_string(), handle);
    state.last_access.insert(
        "evictjoin".to_string(),
        std::time::Instant::now() - Duration::from_secs(5),
    );

    let evicted = state.evict_idle_repos().await;
    assert_eq!(evicted, vec!["evictjoin".to_string()]);
    assert!(
        state.fsw_tasks.get("evictjoin").is_none(),
        "eviction must join and drop the FSW handle, not leave it in the map"
    );

    // The join guarantees the env is released when eviction returns, so an
    // immediate reopen must succeed — with the old detach it raced the
    // 300 ms holder and failed with a double-open conflict.
    state
        .get_or_open_stores("evictjoin", true)
        .await
        .expect("repo must be immediately reopenable after eviction joined the FSW drain");
}

/// Captures `tracing` output emitted on this thread into a shared buffer, so
/// a test can assert a warning actually fired. `set_default` is thread-local
/// and the current-thread test runtime keeps the future on this thread, so
/// parallel tests are unaffected.
struct CapturingWriter {
    captured: Arc<std::sync::Mutex<Vec<u8>>>,
}

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.captured.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `warn_evicted_env_survivors` must be wired into eviction itself: a Warm
/// repo (no FSW task to join) whose env outlives eviction through a clone
/// held elsewhere must produce the one naming warning line during the
/// eviction sweep — pinning both the `had_stores` gate on the Warm arm and
/// the after-join ordering. The same holder stays visible to the helper the
/// wiring used, and disappears once every holder drops.
#[tokio::test]
#[serial]
async fn eviction_names_surviving_in_process_env_holders() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::REPO_IDLE_TIMEOUT_ENV, "1")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = crate::cache::safe_canonicalize(tmp.path()).unwrap();
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(repo_path.clone(), Some("evictsurv".to_string()))
            .unwrap();
    }
    let db_path = repo_path.join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("evictsurv", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };

    // Warm repo (no FSW task) whose env outlives eviction through a clone
    // held elsewhere — the leak shape the survivor naming exists for.
    let leaked_clone = stores.clone();
    state
        .repos
        .insert("evictsurv".to_string(), RepoState::Warm { stores });
    state.last_access.insert(
        "evictsurv".to_string(),
        std::time::Instant::now() - Duration::from_secs(5),
    );

    let captured: Arc<std::sync::Mutex<Vec<u8>>> = Arc::default();
    let make_writer = {
        let captured = captured.clone();
        move || CapturingWriter {
            captured: captured.clone(),
        }
    };
    let _log_guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("warn"))
            .with_writer(make_writer)
            .with_ansi(false)
            .finish(),
    );
    let evicted = state.evict_idle_repos().await;
    drop(_log_guard);
    assert_eq!(evicted, vec!["evictsurv".to_string()]);

    let logged = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains("Evicted 'evictsurv' but its LMDB env is still held in-process"),
        "eviction itself must name the surviving holder in one warning line, got: {logged}"
    );

    let survivors = state.warn_evicted_env_survivors("evictsurv");
    assert!(
        !survivors.is_empty(),
        "a live Arc<SharedStores> clone past eviction must be named as an env holder"
    );

    drop(leaked_clone);
    let survivors = state.warn_evicted_env_survivors("evictsurv");
    assert!(
        survivors.is_empty(),
        "with every holder dropped there is nothing left to warn about"
    );
}

/// A reopen whose blocker is THIS process's own leaked LMDB env must not be
/// reported as "locked by another codesearch process" — there is no other
/// process to stop. The message names the in-process holders, and the next
/// query still retries (cached conflicts are cleared before re-opening).
#[tokio::test]
#[serial]
async fn own_holder_conflict_message_names_in_process_holders() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = crate::cache::safe_canonicalize(tmp.path()).unwrap();
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(repo_path.clone(), Some("ownhold".to_string()))
            .unwrap();
    }
    let db_path = repo_path.join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("ownhold", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };

    // The map entry is gone but a clone stays alive: every reopen attempt
    // trips the double-open guard while the holder lives.
    state.repos.remove("ownhold");
    let err = match state.get_or_open_stores("ownhold", true).await {
        Ok(_) => panic!("reopen under a live own-process holder must fail"),
        Err(err) => err,
    };
    assert!(
        err.contains("in-process"),
        "the message must attribute the holder to this process, got: {err}"
    );
    assert!(
        !err.contains("another codesearch process"),
        "must not blame an external process when the holder is serve itself, got: {err}"
    );

    // The holder drops → the cached conflict is stale → the next query
    // clears it and the repo reopens.
    drop(stores);
    state
        .get_or_open_stores("ownhold", true)
        .await
        .expect("repo must reopen once the in-process holder drops");
}

/// `warmup_repo` must retry a stale cached conflict instead of replaying it
/// — a repo that is only ever warmed (never queried) would otherwise stay
/// conflicted for the serve lifetime.
#[tokio::test]
#[serial]
async fn warmup_retries_a_stale_cached_conflict() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = crate::cache::safe_canonicalize(tmp.path()).unwrap();
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(repo_path.clone(), Some("stalewarm".to_string()))
            .unwrap();
    }
    let db_path = repo_path.join(DB_DIR_NAME);
    state
        .try_open_stores("stalewarm", &db_path, true, false, None)
        .expect("open must succeed");
    // A conflict cached by an earlier failed open; the DB itself is healthy.
    state
        .repos
        .insert("stalewarm".to_string(), RepoState::Conflicted);

    state
        .warmup_repo("stalewarm")
        .await
        .expect("warmup must clear the stale conflict and re-open, not replay the cached error");
    assert!(
        !state
            .repos
            .get("stalewarm")
            .is_some_and(|entry| matches!(entry.value(), RepoState::Conflicted)),
        "after a successful warmup the repo must not be Conflicted anymore"
    );
}

/// The reaper must pick up repos.json edits with no query in between and
/// release the removed repo's handles deterministically. An `index rm` that
/// did not reach this serve (direct repos.json edit, `--keep-config`, serve
/// briefly unreachable) leaves the repo open — LMDB mmap plus the FSW task's
/// directory-watch handle on the worktree — and the agent deleting that
/// worktree right after trips over both until the drain runs. Regression for
/// the 2026-12-08 worktree-cleanup pattern: the wt dir stayed undeletable
/// until the 30-minute idle eviction or a lucky query.
#[tokio::test]
#[serial]
async fn reaper_drains_a_repo_removed_from_the_config_file() {
    let (_home, _home_guard) = isolated_codesearch_home();
    let (tmp, repo_path, state) = state_with_repo("reaprm");
    let state = Arc::new(state);
    let db_path = repo_path.join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("reaprm", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };

    // A Write repo whose "FSW" task lingers 300 ms after the cancel before
    // dropping its stores clone — the drain window the join must bound.
    let cancel = CancellationToken::new();
    let task_stores = stores.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        drop(task_stores);
    });
    state.repos.insert(
        "reaprm".to_string(),
        RepoState::Write {
            stores,
            index_manager: None,
            cancel_token: cancel,
        },
    );
    state.fsw_tasks.insert("reaprm".to_string(), handle);

    // The external edit: rewrite repos.json without the alias — exactly what
    // a non-delegated `codesearch index rm` leaves behind.
    ReposConfig::default()
        .save_to(&tmp.path().join("repos.json"))
        .unwrap();

    state.reaper_sweep().await;

    assert!(
        !state.repos.contains_key("reaprm"),
        "the reaper must drop a repo its config no longer registers"
    );
    assert!(
        state.fsw_tasks.get("reaprm").is_none(),
        "the drain must join and drop the FSW handle"
    );
    let holders = crate::lmdb_registry::open_holders_under(&db_path);
    assert!(
        holders.is_empty(),
        "after the drain the LMDB env must be released (worktree deletable), holders: {holders:?}"
    );
}

/// The sweep must reconcile open entries against the config, not trust the
/// mtime-gated diff: a config edit landing inside a cold open re-creates a
/// ghost AFTER the reload consumed the mtime (the open's insert into `repos`
/// happens last), and the diff-based drain never sees it again — the ghost
/// then held the LMDB mmap plus the worktree watch handle until the 30-minute
/// idle eviction. The reconcile drains ANY open entry the config no longer
/// registers, however it got there.
#[tokio::test]
#[serial]
async fn reaper_reconciles_open_entries_absent_from_the_config() {
    let (_home, _home_guard) = isolated_codesearch_home();
    let (tmp, repo_path, state) = state_with_repo("ghostrec");
    let state = Arc::new(state);
    let db_path = repo_path.join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("ghostrec", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };

    // Consume the reload's mtime WITHOUT draining — the cold-open race shape:
    // the config edit landed while the open was in flight, the earlier
    // sweep's reload reported the removal and found nothing to drain.
    ReposConfig::default()
        .save_to(&tmp.path().join("repos.json"))
        .unwrap();
    let _ = state.reload_if_changed().unwrap();

    // The cold open completes after that drain: the ghost lands in the map.
    state.repos.insert(
        "ghostrec".to_string(),
        RepoState::Write {
            stores,
            index_manager: None,
            cancel_token: CancellationToken::new(),
        },
    );

    state.reaper_sweep().await;

    assert!(
        !state.repos.contains_key("ghostrec"),
        "the sweep must reconcile open entries against the config, not trust \
         the consumed mtime diff"
    );
}

/// Shared setup for the containing-watcher restart tests: an isolated home,
/// a temp registry (env var AND config override point at the same file)
/// registering `umbrella` with nested `audit`, and the parent open in Write
/// state with a real manager whose watcher excludes the child. Returns the
/// pieces the assertions need; the temp dir and env guard keep everything
/// alive for the test's lifetime.
async fn nested_parent_child_state() -> (
    tempfile::TempDir,
    crate::testing::EnvRestore,
    Arc<ServeState>,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("umbrella");
    let child = parent.join("tools/audit");
    std::fs::create_dir_all(&child).unwrap();

    // The registry file the state override AND the watcher constructor both
    // read: config_path_override and REPOS_CONFIG_ENV point at the same file.
    // The isolated home rides in the same guard: reaper_sweep persists the
    // access sidecar to codesearch_home(), which must never be the real one.
    let config_file = tmp.path().join("repos.json");
    let cs_home = tmp.path().join("cs-home");
    let bare_home = tmp.path().join("bare-home");
    std::fs::create_dir_all(&cs_home).unwrap();
    std::fs::create_dir_all(&bare_home).unwrap();
    let mut config = ReposConfig::default();
    config
        .register_with_alias(parent.clone(), Some("umbrella".to_string()))
        .unwrap();
    config
        .register_with_alias(child.clone(), Some("audit".to_string()))
        .unwrap();
    config.save_to(&config_file).unwrap();
    let env_guard = crate::testing::EnvRestore::set(&[
        (
            codesearch_core::constants::CODESEARCH_HOME_ENV,
            cs_home.to_str().expect("tempdir path is utf-8"),
        ),
        ("HOME", bare_home.to_str().unwrap()),
        ("USERPROFILE", bare_home.to_str().unwrap()),
        (
            crate::constants::REPOS_CONFIG_ENV,
            config_file.to_str().unwrap(),
        ),
    ]);
    let state = Arc::new(ServeState::new(config, Some(config_file.clone())));

    // Parent: a real index + manager, so the restart has a watcher to
    // recreate and the assertion can read the fresh set through the state.
    let parent_db = parent.join(DB_DIR_NAME);
    std::fs::create_dir_all(&parent_db).unwrap();
    std::fs::write(
        parent_db.join("metadata.json"),
        r#"{"version":"1.0.0","model_short_name":"test-model","dimensions":4}"#,
    )
    .unwrap();
    let parent_file = parent.join("lib.rs");
    std::fs::write(&parent_file, "fn p() {}").unwrap();
    let mut meta = crate::cache::FileMetaStore::new("test-model".to_string(), 4);
    meta.update_file(&parent_file, "lib.rs", vec![1]).unwrap();
    meta.save(&parent_db).unwrap();
    let OpenedStores::Write(stores) = state
        .try_open_stores("umbrella", &parent_db, true, false, None)
        .expect("open must succeed")
    else {
        panic!("existing index must open Write");
    };
    let im = Arc::new(
        crate::index::IndexManager::new_without_refresh(&parent, stores.clone(), None)
            .await
            .expect("manager with an existing index"),
    );
    state.repos.insert(
        "umbrella".to_string(),
        RepoState::Write {
            stores,
            index_manager: Some(im.clone()),
            cancel_token: CancellationToken::new(),
        },
    );

    // Precondition: the parent's watcher excludes the nested child.
    assert_eq!(
        im.watcher_nested_roots_for_tests().await,
        vec![crate::cache::normalize_path(&child)],
        "the constructor must have wired the registry-derived exclusion"
    );

    // Drop the guard binding the home isolation into the return value: the
    // caller holds it for the test's lifetime via `_env`.
    (tmp, env_guard, state, child, config_file)
}

/// Rewrite the registry file without the child (a non-delegated
/// `codesearch index rm` shape), with an mtime the warmed cache can never
/// hold (the NTFS tick flake).
fn rewrite_registry_without_child(config_file: &std::path::Path, parent: &std::path::Path) {
    let mut config = ReposConfig::default();
    config
        .register_with_alias(parent.to_path_buf(), Some("umbrella".to_string()))
        .unwrap();
    config.save_to(config_file).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(config_file)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)),
        )
        .unwrap();
}

/// A nested child removed by a DIRECT repos.json edit (never reported to
/// this serve) must still restart the containing parent's watcher: the
/// reload diff is consumed by whichever caller fires first, so the removed
/// pairs are parked in the state for the reaper instead of travelling in a
/// return value. Regression guard for the containing-watcher restart on
/// external edits — an early `config_snapshot()` between the edit and the
/// sweep is exactly the shape that used to swallow the diff.
#[tokio::test]
#[serial]
async fn reaper_restarts_containing_watcher_after_external_child_removal() {
    let (_tmp, _env, state, child, config_file) = nested_parent_child_state().await;
    let parent = _tmp.path().join("umbrella");

    rewrite_registry_without_child(&config_file, &parent);

    // An early consumer eats the mtime diff; the parked pairs must survive.
    let _ = state.config_snapshot();

    state.reaper_sweep().await;

    let entry = state.repos.get("umbrella").expect("parent stays open");
    let RepoState::Write {
        index_manager: Some(restarted),
        ..
    } = entry.value()
    else {
        panic!("the restart must leave the parent Write with a manager");
    };
    assert!(
        restarted.watcher_nested_roots_for_tests().await.is_empty(),
        "the restarted watcher must match the registry again (child gone)"
    );
    let _ = child;
}

/// A containing restart deferred because the parent was mid-indexing must
/// still fire on a later sweep: the re-parked entry is keyed by the CHANGED
/// child's alias, because the restart helper's filter excludes the changed
/// alias itself — parking the container's alias dropped exactly the repo
/// that needed the restart, and the stale exclusion survived forever.
#[tokio::test]
#[serial]
async fn reaper_defers_containing_restart_while_parent_is_indexing() {
    let (_tmp, _env, state, _child, config_file) = nested_parent_child_state().await;
    let parent = _tmp.path().join("umbrella");

    rewrite_registry_without_child(&config_file, &parent);
    let _ = state.config_snapshot();

    // Mid-indexing: the sweep must defer the restart and never drain the
    // container (a restart-pending entry is not a removal).
    assert!(state.begin_indexing("umbrella", IndexingOwner::Reindex));
    state.reaper_sweep().await;
    assert!(
        state.repos.contains_key("umbrella"),
        "a deferred restart must not drain the container"
    );
    assert_eq!(
        {
            let entry = state.repos.get("umbrella").unwrap();
            match entry.value() {
                RepoState::Write {
                    index_manager: Some(im),
                    ..
                } => im.watcher_nested_roots_for_tests().await,
                other => panic!("parent must stay Write with a manager: {other:?}"),
            }
        },
        vec![crate::cache::normalize_path(
            &_tmp.path().join("umbrella/tools/audit"),
        )],
        "mid-indexing, the stale exclusion survives until the restart can run"
    );
    state.end_indexing("umbrella", IndexingOwner::Reindex);

    state.reaper_sweep().await;
    let entry = state.repos.get("umbrella").expect("parent stays open");
    let RepoState::Write {
        index_manager: Some(restarted),
        ..
    } = entry.value()
    else {
        panic!("the deferred restart must leave the parent Write with a manager");
    };
    assert!(
        restarted.watcher_nested_roots_for_tests().await.is_empty(),
        "the deferred restart must fire once the indexing marker clears"
    );
}

/// `reload_if_changed` reports the aliases the new config dropped and swaps
/// the config in, but leaves the open-state entries for the reaper's drain:
/// the query-path callers only need the config view, and the drain needs the
/// entries still in the map so it can cancel and join them.
#[tokio::test]
async fn reload_reports_removed_aliases_and_swaps_the_config() {
    let (tmp, _repo_path, state) = state_with_repo("gone");
    let state = Arc::new(state);
    // Warm the mtime cache exactly as production's first reader pass does.
    let _ = state.aliases();

    // The external edit: the file no longer registers the alias.
    ReposConfig::default()
        .save_to(&tmp.path().join("repos.json"))
        .unwrap();
    // NTFS file times advance with the timer interrupt, so this save can land
    // in the same tick as the warm-up save and the mtime diff reads "no edit"
    // (the Windows CI flake). Pin a modified time the warmed cache can never
    // hold.
    std::fs::OpenOptions::new()
        .write(true)
        .open(tmp.path().join("repos.json"))
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)),
        )
        .unwrap();

    let removed = state.reload_if_changed().expect("reload must succeed");
    assert_eq!(
        removed.iter().map(|(alias, _)| alias).collect::<Vec<_>>(),
        vec!["gone"],
        "the removed alias is reported, paired with its registered path"
    );
    assert!(
        !state.config_snapshot().repos.contains_key("gone"),
        "the swapped-in config must no longer register the alias"
    );
}

/// The model a serve query is embedded with is read from the routed repo's own
/// index metadata — never assumed to be the hub-wide default.
///
/// Regression guard for the serve hub pinning `ModelType::default()` (384-dim
/// MiniLM) for every query: on a hub whose indexes were rebuilt with
/// EmbeddingGemma that failed with "Query embedding dimension mismatch:
/// expected 768, got 384". Reintroducing the default pin makes the gemma cases
/// below fail.
#[test]
fn model_for_alias_reads_the_index_metadata_model() {
    let cases = [
        (
            "embeddinggemma-q4",
            Some(crate::embed::EmbeddingModel::Local(
                crate::embed::ModelType::EmbeddingGemma300MQ4,
            )),
        ),
        (
            "minilm-l6-q",
            Some(crate::embed::EmbeddingModel::Local(
                crate::embed::ModelType::AllMiniLML6V2Q,
            )),
        ),
        (
            "bge-base",
            Some(crate::embed::EmbeddingModel::Local(
                crate::embed::ModelType::BGEBaseENV15,
            )),
        ),
        // An unknown recorded name must not be silently coerced to the default:
        // callers fall back explicitly, and the resolver reports "no answer".
        ("not-a-real-model", None),
    ];

    for (model_short_name, expected) in cases {
        let (_tmp, repo_path, state) = state_with_repo("repo");
        let db_path = repo_path.join(DB_DIR_NAME);
        std::fs::create_dir_all(&db_path).unwrap();
        std::fs::write(
            db_path.join("metadata.json"),
            format!(r#"{{"model_short_name":"{model_short_name}","dimensions":768}}"#),
        )
        .unwrap();

        assert_eq!(
            state.model_for_alias("repo"),
            expected,
            "metadata model_short_name '{model_short_name}' must drive the query model"
        );
    }
}

/// Missing metadata (unindexed / legacy index) yields `None`, so the caller's
/// documented fallback to the default applies — and an unknown alias cannot
/// borrow another repo's model.
#[test]
fn model_for_alias_is_none_without_index_metadata() {
    let (_tmp, _repo_path, state) = state_with_repo("repo");
    assert_eq!(state.model_for_alias("repo"), None);
    assert_eq!(state.model_for_alias("not-registered"), None);
}

/// A single hub can hold indexes built with different models: each alias
/// resolves independently, so a group fan-out embeds each store's query with
/// that store's own model.
#[test]
fn model_for_alias_is_per_repo_not_hub_wide() {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    let mut config = ReposConfig::default();
    for (alias, model) in [("legacy", "minilm-l6-q"), ("rebuilt", "embeddinggemma-q4")] {
        let repo_path = tmp.path().join(alias);
        std::fs::create_dir(&repo_path).unwrap();
        config
            .register_with_alias(repo_path.clone(), Some(alias.to_string()))
            .unwrap();
        let db_path = repo_path.join(DB_DIR_NAME);
        std::fs::create_dir_all(&db_path).unwrap();
        std::fs::write(
            db_path.join("metadata.json"),
            format!(r#"{{"model_short_name":"{model}"}}"#),
        )
        .unwrap();
    }
    config.save_to(&config_file).unwrap();
    let state = ServeState::new(config, Some(config_file));

    assert_eq!(
        state.model_for_alias("legacy"),
        Some(crate::embed::EmbeddingModel::Local(
            crate::embed::ModelType::AllMiniLML6V2Q
        ))
    );
    assert_eq!(
        state.model_for_alias("rebuilt"),
        Some(crate::embed::EmbeddingModel::Local(
            crate::embed::ModelType::EmbeddingGemma300MQ4
        ))
    );
}

/// The serve MCP service resolves the query model through the routed repo, not
/// its own (default) field. This is the exact seam the hub got wrong: it is the
/// service, not `ServeState`, that hands the model to the embedder.
#[test]
fn serve_service_uses_repo_model_not_default() {
    let (_tmp, repo_path, state) = state_with_repo("gemma-repo");
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(
        db_path.join("metadata.json"),
        r#"{"model_short_name":"embeddinggemma-q4","dimensions":768}"#,
    )
    .unwrap();

    let svc = crate::mcp::CodesearchService::new_for_serve(std::sync::Arc::new(state)).unwrap();

    assert_eq!(
        svc.query_model(Some("gemma-repo")),
        crate::embed::EmbeddingModel::Local(crate::embed::ModelType::EmbeddingGemma300MQ4),
        "serve must embed a repo's queries with the model that repo was indexed with"
    );
    // No alias (unscoped) or an unknown alias falls back to the service default.
    assert_eq!(
        svc.query_model(None),
        crate::embed::EmbeddingModel::Local(crate::embed::ModelType::default())
    );
    assert_eq!(
        svc.query_model(Some("not-registered")),
        crate::embed::EmbeddingModel::Local(crate::embed::ModelType::default())
    );
}

/// The grouped `status` model label must reflect the members' recorded models,
/// not the service default: a same-model group names that model, a mixed-model
/// hub says `mixed`. Regression guard for the status field reporting the
/// hardcoded default (`minilm-l6-q`) for every repo.
#[test]
fn group_status_model_label_is_common_or_mixed() {
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    let mut config = ReposConfig::default();
    for (alias, model) in [("legacy", "minilm-l6-q"), ("rebuilt", "embeddinggemma-q4")] {
        let repo_path = tmp.path().join(alias);
        std::fs::create_dir(&repo_path).unwrap();
        config
            .register_with_alias(repo_path.clone(), Some(alias.to_string()))
            .unwrap();
        let db_path = repo_path.join(DB_DIR_NAME);
        std::fs::create_dir_all(&db_path).unwrap();
        std::fs::write(
            db_path.join("metadata.json"),
            format!(r#"{{"model_short_name":"{model}"}}"#),
        )
        .unwrap();
    }
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file)));
    let svc = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    assert_eq!(
        svc.group_model_label(&["legacy".to_string(), "rebuilt".to_string()]),
        "mixed",
        "a hub holding indexes built with different models must report 'mixed'"
    );
    assert_eq!(
        svc.group_model_label(&["rebuilt".to_string()]),
        "embeddinggemma-q4",
        "a single-model group must name its base model"
    );
}

/// A fresh repo added with a model override must open its store at that model's
/// dimension, not the 384-dim default. Regression guard for `POST /repos` with
/// `model=embeddinggemma-q4`: the store used to be created at 384 and the
/// override applied only to metadata, so the reindex embedded 768-dim vectors
/// into a 384-dim store and indexed nothing.
#[tokio::test]
async fn try_open_stores_honours_dimension_override_for_a_fresh_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("gemmarepo");
    std::fs::create_dir(&repo_path).unwrap();
    let db_path = repo_path.join(DB_DIR_NAME);
    assert!(!db_path.exists(), "precondition: db dir must not exist yet");

    let state = state_with_config(ReposConfig::default());

    let stores = match state.try_open_stores("gemmarepo", &db_path, true, false, Some(768)) {
        Ok(OpenedStores::Write(s)) => s,
        Ok(OpenedStores::Readonly(_)) => panic!("expected Write, got Readonly"),
        Err(e) => panic!("fresh open with a dimension override must succeed, got: {e}"),
    };

    let dims = stores
        .vector_store
        .read()
        .await
        .stats()
        .expect("stats on a freshly created store")
        .dimensions;
    assert_eq!(
        dims, 768,
        "a repo added with --model embeddinggemma-q4 must open at 768 dims, not the 384 default"
    );
}

#[test]
fn is_lmdb_format_corruption_matches_known_lmdb_errors() {
    let cases = [
        (
            "MDB_BAD_VALSIZE: Unsupported size of key/DB name/data, or wrong DUPFIXED size",
            true,
        ),
        ("Symbol rebuild failed: heed -> MDB_BAD_VALSIZE", true),
        ("storage error: wrong DUPFIXED size", true),
        ("Unsupported size of key while opening vectordb", true),
        ("scip-csharp failed with exit code 1", false),
        ("MDB_NOTFOUND: No matching key/data pair found", false),
        ("Task panicked: workspace load failed", false),
        ("", false),
    ];
    for (msg, expected) in cases {
        assert_eq!(
            ServeState::is_lmdb_format_corruption(msg),
            expected,
            "unexpected classification for {msg:?}"
        );
    }
}

/// The SCIP puts wrap their failures in a `put_ctx` context. `anyhow`'s plain
/// `{}` prints ONLY the outermost context, so stringifying a rebuild error
/// that way hides the `MDB_*` code from the classifier — and with it both the
/// recovery and the refuse-a-second-wipe branch. Rebuild errors must therefore
/// be rendered with `{:#}` (the whole chain).
#[test]
fn a_contextualised_lmdb_error_still_classifies_as_format_corruption() {
    let err = anyhow::anyhow!(
        "MDB_BAD_VALSIZE: Unsupported size of key/DB name/data, or wrong DUPFIXED size"
    )
    .context("LMDB put into 'scip_symbols' failed — key 0 byte(s), value 12 byte(s), key: ");

    assert!(
        !ServeState::is_lmdb_format_corruption(&format!("{err}")),
        "precondition: plain Display hides the LMDB code — that is the trap"
    );
    assert!(
        ServeState::is_lmdb_format_corruption(&format!("{err:#}")),
        "the alternate formatter must expose the whole chain to the classifier"
    );
}

#[tokio::test]
async fn enqueue_format_recovery_dedupes_and_starts_single_worker() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    // Same alias three times must collapse to one queued entry. The recovery
    // worker is spawned but (current-thread test runtime) does not execute
    // until an await point, so the queue content is asserted deterministically.
    assert!(state.enqueue_format_recovery("ghost-repo"));
    assert!(state.enqueue_format_recovery("ghost-repo"));
    assert!(state.enqueue_format_recovery("ghost-repo"));
    let len = state
        .format_recovery_queue
        .lock()
        .expect("queue lock")
        .len();
    assert_eq!(len, 1, "duplicate enqueues must collapse to one entry");
    assert!(
        state
            .format_recovery_worker_started
            .load(std::sync::atomic::Ordering::Acquire),
        "the first enqueue must start the recovery worker"
    );
}

/// A DB this process already wiped cannot hold old-format data, so a second
/// `MDB_BAD_VALSIZE` for that alias is a write-side bug. Re-wiping it cost
/// ~20 minutes of reindex per repo per occurrence (incident 2026-09-17).
#[tokio::test]
async fn a_second_format_recovery_for_the_same_alias_is_refused() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    assert!(state.enqueue_format_recovery("ghost-repo"));
    // Drain the queue the way the worker does, then mark the wipe as done.
    state
        .format_recovery_queue
        .lock()
        .expect("queue lock")
        .clear();
    state
        .format_recovery_done
        .insert("ghost-repo".to_string(), ());

    assert!(
        !state.enqueue_format_recovery("ghost-repo"),
        "a second wipe for an already-wiped alias must be refused"
    );
    assert!(
        state
            .format_recovery_queue
            .lock()
            .expect("queue lock")
            .is_empty(),
        "the refused alias must not be queued"
    );
    assert!(
        state.enqueue_format_recovery("other-repo"),
        "the refusal must be per alias, not global"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn format_recovery_refuses_to_wipe_while_an_index_task_is_alive() {
    // recover_repo_format's safety guard: wiping the DB dir from under a
    // live indexing task can wedge the task while it holds the store handles
    // and the process-wide job permit. The refusal branch ("did not stop
    // within the cooperative budget; refusing to wipe") was pinned nowhere.
    let (_tmp, repo_path, state) = state_with_repo("liverun");
    let state = Arc::new(state);
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(db_path.join("data.mdb"), "fake").unwrap();

    // A task with no cancellation point: it ignores the token the way a real
    // build_index parked inside its synchronous arroy pass does. The sleep is
    // virtual — with paused time the 5 s cooperative budget expires the
    // instant the timeout is awaited.
    let token = CancellationToken::new();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
    });
    state.index_tasks.insert(
        "liverun".to_string(),
        IndexTask {
            handle,
            token,
            db_path: db_path.clone(),
            started_at: Instant::now(),
        },
    );

    let result = state.recover_repo_format("liverun").await;

    let err = result.expect_err("a live indexing task must block the wipe");
    assert!(
        err.contains("refusing to wipe"),
        "the refusal must say what it refused, got: {err}"
    );
    assert!(
        db_path.exists(),
        "the DB dir must survive a refused format-recovery wipe"
    );
    assert!(
        !state.format_recovery_done.contains_key("liverun"),
        "a refused wipe must not tombstone the alias"
    );

    // Cleanup: the parked task must not outlive the test. await_index_task
    // put it back into the map ("keeping it tracked"), so abort from there.
    if let Some((_, task)) = state.index_tasks.remove("liverun") {
        task.handle.abort();
    }
}

#[tokio::test]
async fn format_recovery_permanent_delete_failure_surfaces_and_stays_retryable() {
    // A non-lock delete failure (here: the db path is a regular file) must
    // NOT burn the lock-class retry budget, must surface as an explicit
    // error, and — because format_recovery_done records at the WIPE, not at
    // the rebuild — the alias stays eligible for another attempt instead of
    // entering the one-wipe-per-process tombstone on a wipe that never
    // happened.
    let (_tmp, repo_path, state) = state_with_repo("filerun");
    let state = Arc::new(state);
    let db_path = repo_path.join(DB_DIR_NAME);
    // A FILE: remove_dir_all fails immediately with a non-lock error on
    // every OS, deterministically taking the permanent-failure branch.
    std::fs::write(&db_path, "not a directory").unwrap();

    let result = state.recover_repo_format("filerun").await;
    let err = result.expect_err("a permanent delete failure must surface");
    assert!(
        err.contains("could not wipe"),
        "the error must name the failed wipe, got: {err}"
    );
    assert!(
        state.enqueue_format_recovery("filerun"),
        "a wipe that never happened must not tombstone the alias — the next \
         corruption detection has to be able to retry once the holder is gone"
    );
}

#[tokio::test]
#[serial]
async fn await_index_task_cancels_and_releases_the_task_handles() {
    // Regression: a leaked index task used to keep its `Arc<SharedStores>`
    // after every cooperative path forgot it — the LMDB env and
    // `.writer.lock` stayed held, and later writes failed with "Database is
    // locked by another process" on a repo that logged as idle. Cancellation
    // must be delivered AND the handle joined (not detached), so the stores
    // are released. The staleness check no longer cancels live tasks (see
    // `stale_marker_with_live_task_is_renewed_not_cancelled`);
    // `await_index_task` is the cancellation trigger.
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    // Stand-in for the store handles the real task captures.
    let stores = Arc::new(());
    let stores_task = stores.clone();
    let token = CancellationToken::new();
    let task_token = token.clone();
    let handle = tokio::spawn(async move {
        task_token.cancelled().await;
        drop(stores_task);
    });
    state.index_tasks.insert(
        "leaky".to_string(),
        IndexTask {
            handle,
            token: token.clone(),
            db_path: std::path::PathBuf::from("/nonexistent-db"),
            started_at: Instant::now(),
        },
    );

    assert!(
        state.await_index_task("leaky").await,
        "a task observing cancellation must join within the cooperative budget"
    );
    assert!(
        token.is_cancelled(),
        "the cancelled task must observe cancellation"
    );
    assert!(
        !state.index_tasks.contains_key("leaky"),
        "a joined task must be reaped from index_tasks"
    );
    assert_eq!(
        Arc::strong_count(&stores),
        1,
        "the cancelled task must have released its store handle"
    );
}

#[tokio::test]
#[serial]
async fn fresh_indexing_marker_leaves_its_index_task_running() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "600")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    let token = CancellationToken::new();
    let task_token = token.clone();
    let handle = tokio::spawn(async move { task_token.cancelled().await });
    state.index_tasks.insert(
        "busy".to_string(),
        IndexTask {
            handle,
            token: token.clone(),
            db_path: std::path::PathBuf::from("/nonexistent-db"),
            started_at: Instant::now(),
        },
    );
    state.begin_indexing("busy", IndexingOwner::Reindex);

    assert!(
        state.is_indexing("busy"),
        "a fresh marker still reads as indexing"
    );
    assert!(
        !token.is_cancelled(),
        "a live reindex must never be cancelled by the staleness check"
    );
    token.cancel();
}

#[tokio::test]
async fn self_clean_keeps_the_db_dir_of_a_still_registered_repo() {
    // Regression: the post-build guards reach their cleanup branch whenever
    // their token is cancelled, and a cancelled token no longer means "the
    // repo was removed" (idle eviction and the stale-marker cleanup both
    // cancel one). Deleting on the token alone wiped a live repo's index.
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = crate::cache::safe_canonicalize(tmp.path()).unwrap();
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(repo_path.clone(), Some("live".to_string()))
        .unwrap();
    let state = Arc::new(ServeState::new(config, None));

    state.self_clean_if_unregistered("live", &db_path);
    assert!(
        db_path.exists(),
        "a registered repo's DB dir must survive a cancelled task"
    );

    // Unregistered alias: the orphan cleanup still runs.
    state.self_clean_if_unregistered("gone", &db_path);
    assert!(
        !db_path.exists(),
        "an unregistered alias's orphaned DB dir must still be cleaned up"
    );
}

/// End-to-end guard over the cold-open FSW task: a token cancelled by idle
/// eviction (repo stays registered) must NOT delete the DB dir, and the repo
/// must reopen cleanly afterwards. The task guard used to decide on the token
/// alone and wiped the live index, leaving serve answering "no index" until a
/// full reindex.
#[tokio::test]
async fn eviction_cancelled_cold_open_keeps_registered_db_dir() {
    let (_tmp, repo_path, state) = state_with_repo("evictkeep");
    // Seed an openable DB (same recipe as concurrent_cold_opens_share_one_stores_arc,
    // plus the file_meta marker `needs_initial_indexing` requires — without it
    // the IndexManager takes the Err branch and no FSW task is spawned at all).
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir(&db_path).unwrap();
    let mut f = std::fs::File::create(db_path.join("metadata.json")).unwrap();
    write!(f, "{{\"dimensions\":384}}").unwrap();
    drop(f);
    std::fs::File::create(db_path.join(crate::constants::FILE_META_DB_NAME)).unwrap();

    let stores = state.get_or_open_stores("evictkeep", true).await.unwrap();

    // Idle eviction: drop the RepoState and cancel the FSW token while the
    // config entry stays. Direct cancel rather than `evict_idle_repos` so the
    // task handle stays in `fsw_tasks` and the test can join it — eviction
    // detaches (drops) the handle instead.
    if let Some((_, RepoState::Write { cancel_token, .. })) = state.repos.remove("evictkeep") {
        cancel_token.cancel();
    }
    drop(stores); // the task is now the last LMDB holder, like in production
    let (_, handle) = state
        .fsw_tasks
        .remove("evictkeep")
        .expect("cold open must have spawned the FSW task");
    handle.await.unwrap();

    assert!(
        db_path.exists(),
        "eviction-cancelled cold-open task deleted the DB dir of a still-registered repo"
    );
    state
        .get_or_open_stores("evictkeep", true)
        .await
        .expect("a kept DB dir must let the repo reopen after eviction");
}

#[tokio::test]
#[serial]
async fn own_lmdb_holder_and_indexing_count_as_held_in_process() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "600")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let db_path = crate::cache::safe_canonicalize(tmp.path())
        .unwrap()
        .join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();

    assert!(!state.is_held_in_process("own", &db_path));
    let store = crate::vectordb::VectorStore::new(&db_path, 4).unwrap();
    assert!(
        state.is_held_in_process("own", &db_path),
        "an env this process holds must never read as an external lock"
    );
    drop(store);
    assert!(!state.is_held_in_process("own", &db_path));

    state.begin_indexing("own", IndexingOwner::Reindex);
    assert!(state.is_held_in_process("own", &db_path));
    state.end_indexing("own", IndexingOwner::Reindex);
}

#[tokio::test]
#[serial]
async fn warm_query_does_not_start_fsw_while_warmup_indexes() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "600")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let db_path = crate::cache::safe_canonicalize(tmp.path())
        .unwrap()
        .join(DB_DIR_NAME);
    let OpenedStores::Write(stores) = state
        .try_open_stores("warming", &db_path, true, false, None)
        .expect("open must succeed")
    else {
        panic!("brand-new repo must open Write");
    };
    state
        .repos
        .insert("warming".to_string(), RepoState::Warm { stores });
    state.begin_indexing("warming", IndexingOwner::Warmup);

    let result = state.try_cached_stores("warming", true);
    assert!(
        matches!(result, Some(Ok(_))),
        "queries must be answered from Warm"
    );
    assert!(
        matches!(
            state.repos.get("warming").unwrap().value(),
            RepoState::Warm { .. }
        ),
        "a query during warmup indexing must not transition Warm to Write"
    );
    state.end_indexing("warming", IndexingOwner::Warmup);
    state.repos.remove("warming");
}

#[tokio::test]
#[serial]
async fn indexing_marker_heartbeat_survives_past_max() {
    // Regression: a large-repo warmup runs longer than MAX_INDEXING_SECS, so
    // the lazy stale-marker eviction dropped its marker mid-refresh and the
    // reaper could evict the repo while the refresh still held its stores.
    // The per-batch heartbeat must keep the marker alive for as long as the
    // refresh is making progress.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "2")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    // Control: without renewal the marker expires at the threshold.
    state.begin_indexing("ctrl", IndexingOwner::Warmup);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert!(
        !state.is_indexing("ctrl"),
        "an unrenewed marker must expire at the threshold"
    );

    // Heartbeat: renewal inside the window keeps the marker alive past max.
    state.begin_indexing("hb", IndexingOwner::Warmup);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    state.renew_indexing("hb", IndexingOwner::Warmup);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(
        state.is_indexing("hb"),
        "a heartbeat-renewed marker must stay alive past the threshold"
    );
    state.end_indexing("hb", IndexingOwner::Warmup);
    assert!(
        !state.is_indexing("hb"),
        "end_indexing must clear the marker"
    );
}

#[tokio::test]
#[serial]
async fn symbol_marker_guard_keeps_the_marker_alive_until_dropped() {
    // Regression: the SCIP rebuild is one opaque blocking call with no
    // per-batch heartbeat, so its Symbol marker aged out at MAX_INDEXING_SECS
    // and the reaper evicted the repo mid-build. The guard renews it for the
    // whole run and ends it (and the heartbeat) on drop.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "1")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    // Control: a bare Symbol marker expires at the threshold.
    assert!(state.begin_indexing("ctrl", IndexingOwner::Symbol));
    let guard = IndexingMarkerGuard::begin(
        &state,
        "guarded",
        IndexingOwner::Symbol,
        Duration::from_millis(100),
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !state.is_indexing("ctrl"),
        "an unrenewed Symbol marker must expire at the threshold"
    );
    assert!(
        state.is_indexing("guarded"),
        "the guard's heartbeat must keep the marker alive past the threshold"
    );

    drop(guard);
    assert!(
        !state.is_indexing("guarded"),
        "dropping the guard must end the marker"
    );
    // A heartbeat tick racing the drop must not resurrect the marker.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !state.active_reindexes.contains_key("guarded"),
        "the heartbeat must stop with the guard"
    );
}

#[tokio::test]
#[serial]
async fn symbol_marker_guard_is_inert_while_another_owner_holds_the_alias() {
    // Nested rebuilds run under the Reindex marker: the guard must neither
    // add a Symbol marker nor end anyone else's on drop.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "600")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    assert!(state.begin_indexing("nested", IndexingOwner::Reindex));
    let guard = IndexingMarkerGuard::begin(
        &state,
        "nested",
        IndexingOwner::Symbol,
        Duration::from_millis(50),
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    let owners: Vec<IndexingOwner> = state
        .active_reindexes
        .get("nested")
        .unwrap()
        .keys()
        .copied()
        .collect();
    assert_eq!(owners, vec![IndexingOwner::Reindex]);

    drop(guard);
    assert!(
        state.is_indexing("nested"),
        "an inert guard must leave the holder's marker alone"
    );
    state.end_indexing("nested", IndexingOwner::Reindex);
}

#[tokio::test]
#[serial]
async fn fsw_callback_end_cannot_clear_a_concurrent_reindex_marker() {
    // Regression: the FSW completion callback cleared the whole alias entry
    // with a plain bool, so a watcher refresh finishing mid-run erased a
    // concurrent force reindex's marker — the reaper could then evict the
    // repo while the reindex still held its stores. Markers are owner-scoped
    // now: the watcher ends only its own.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "600")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    assert!(state.begin_indexing("race", IndexingOwner::Reindex));
    let cb = state.make_indexing_status_callback("race");
    cb(true);
    assert!(
        state.is_indexing("race"),
        "watcher marker stacks on reindex's"
    );
    cb(false);
    assert!(
        state.is_indexing("race"),
        "the watcher's completion must NOT clear the reindex marker"
    );
    state.end_indexing("race", IndexingOwner::Reindex);
    assert!(!state.is_indexing("race"));
}

#[tokio::test]
#[serial]
async fn overlapping_watcher_windows_keep_the_marker_until_the_last_closes() {
    // A detached branch refresh and the symbol pass queued beside it share
    // one `IndexingOwner::Watcher` marker. The pass finished first and its
    // end-callback cleared the marker, so a 13-minute refresh read "idle".
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let cb = state.make_indexing_status_callback("overlap");

    cb(true); // detached branch refresh starts
    cb(true); // symbol pass starts beside it
    cb(false); // symbol pass ends first
    assert!(
        state.is_indexing("overlap"),
        "the branch refresh still runs"
    );
    cb(true); // a batch flush stacks on
    cb(false); // branch refresh ends
    assert!(state.is_indexing("overlap"), "the batch flush still runs");
    cb(false); // batch flush ends
    assert!(!state.is_indexing("overlap"), "the last window closed");

    // An unbalanced end must not wrap the depth around.
    cb(false);
    cb(true);
    assert!(
        state.is_indexing("overlap"),
        "a later window still lights up"
    );
    cb(false);
    assert!(!state.is_indexing("overlap"));
}

#[tokio::test]
#[serial]
async fn a_leaked_watcher_window_cannot_keep_the_marker_lit_forever() {
    // A flow that panics between its begin and end leaves the count one too
    // high; every later flow would then end at one and the marker would
    // never clear again. The count is dropped with the marker's own timeout.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "1")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let cb = state.make_indexing_status_callback("leak");

    cb(true); // the flow that never reports its end
    std::thread::sleep(std::time::Duration::from_millis(1200));
    cb(true); // a later flow
    cb(false);
    assert!(
        !state.is_indexing("leak"),
        "the leaked window must age out with the marker timeout"
    );
}

#[tokio::test]
#[serial]
async fn begin_indexing_rejects_while_any_owner_marker_is_fresh() {
    // The exclusivity guard must survive owner-scoping: a force reindex is
    // still rejected while warmup (or any other owner) is indexing, and
    // allowed again once that marker ends.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "600")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    assert!(state.begin_indexing("excl", IndexingOwner::Warmup));
    assert!(
        !state.begin_indexing("excl", IndexingOwner::Reindex),
        "a fresh marker from another owner must reject a concurrent reindex"
    );
    state.end_indexing("excl", IndexingOwner::Warmup);
    assert!(
        state.begin_indexing("excl", IndexingOwner::Reindex),
        "ending the warmup marker must let the reindex proceed"
    );
    state.end_indexing("excl", IndexingOwner::Reindex);
    assert!(!state.is_indexing("excl"));
}

#[tokio::test]
#[serial]
async fn force_preemption_cancels_a_warmup_pass_and_takes_over() {
    // A force reindex is an explicit operator demand: it must cancel the
    // in-flight warmup (which holds no task-registered token) at its next
    // boundary check and acquire the alias, not 409 for the warmup's
    // remaining runtime.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "600")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    assert!(state.begin_indexing("preempt", IndexingOwner::Warmup));
    let token = state.preempt_token("preempt");
    // Simulate the warmup pass: observes the token, then releases the marker.
    let sim_state = Arc::clone(&state);
    let sim = tokio::spawn(async move {
        while !token.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        sim_state.end_indexing("preempt", IndexingOwner::Warmup);
    });

    let acquired = state
        .preempt_and_acquire("preempt", Duration::from_secs(10))
        .await;
    assert!(acquired, "force must take over from the cancelled warmup");
    assert!(sim.await.is_ok(), "simulated warmup must exit cleanly");
    assert!(
        state.has_text_indexing_marker("preempt"),
        "the Reindex marker must be held after the takeover"
    );
    // The cancelled entry is removed: the next pass gets a fresh token.
    assert!(
        !state.preempt_token("preempt").is_cancelled(),
        "a stale cancelled token must never abort the next warmup"
    );
    state.end_indexing("preempt", IndexingOwner::Reindex);
    assert!(!state.is_indexing("preempt"));
}

#[tokio::test]
#[serial]
async fn force_preemption_gives_up_when_the_holder_never_exits() {
    // Bounded preemption: a holder that ignores its cancellation keeps the
    // 409 semantics — force must never proceed while another pass still
    // owns the alias.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "600")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    assert!(state.begin_indexing("stubborn", IndexingOwner::Warmup));
    // Grab the token but never observe the cancellation.
    let _never_checked = state.preempt_token("stubborn");

    let acquired = state
        .preempt_and_acquire("stubborn", Duration::from_millis(200))
        .await;
    assert!(
        !acquired,
        "force must not take over while the holder still owns the alias"
    );
    assert!(state.is_indexing("stubborn"));
    state.end_indexing("stubborn", IndexingOwner::Warmup);
    assert!(!state.is_indexing("stubborn"));
}

#[tokio::test]
#[serial]
async fn stale_eviction_is_scoped_to_the_stale_owner() {
    // A stale marker from a leaked task must not block (or cancel for) an
    // owner whose marker is still fresh — and an eviction must not touch
    // other owners' markers.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::MAX_INDEXING_SECS_ENV, "1")]);
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    // Fresh warmup marker; a stale reindex marker from a leaked task.
    state.begin_indexing("scoped", IndexingOwner::Warmup);
    let stale = Instant::now()
        .checked_sub(Duration::from_secs(2))
        .expect("monotonic clock at least 2s old");
    state
        .active_reindexes
        .entry("scoped".to_string())
        .or_default()
        .insert(IndexingOwner::Reindex, stale);

    assert!(
        state.is_indexing("scoped"),
        "the fresh warmup marker must survive the stale owner's eviction"
    );

    // Once warmup's marker ages out too, everything is evicted.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!state.is_indexing("scoped"));
    assert!(
        !state.active_reindexes.contains_key("scoped"),
        "an empty owner map must be removed, not left behind"
    );
}

// ── Always-on symbol indexes (features/always-on-symbol-indexes) ──────────

/// The per-(alias, language) claim must reject a second fresh claim, accept
/// one per language independently, become claimable after release, and take
/// over a claim older than the indexing timeout (leaked by a crashed task).
#[test]
fn symbol_rebuild_claim_rejects_fresh_and_takes_over_stale() {
    let state = ServeState::new(ReposConfig::default(), None);

    assert!(
        state.begin_symbol_rebuild("repo", "csharp"),
        "first claim must succeed"
    );
    assert!(
        !state.begin_symbol_rebuild("repo", "csharp"),
        "a second fresh claim must be rejected"
    );
    assert!(
        state.begin_symbol_rebuild("repo", "typescript"),
        "a different language must claim independently"
    );

    state.end_symbol_rebuild("repo", "csharp");
    assert!(
        state.begin_symbol_rebuild("repo", "csharp"),
        "a released slot must be claimable again"
    );

    // Stale takeover: a claim past the indexing timeout is taken over.
    let max = state.indexing_timeout();
    state.symbol_rebuild_in_flight.insert(
        "csharp:stale".to_string(),
        std::time::Instant::now() - max - std::time::Duration::from_secs(1),
    );
    assert!(
        state.begin_symbol_rebuild("stale", "csharp"),
        "a stale claim must be taken over"
    );
}

/// The generic gate must answer NotApplicable for a repo without the
/// language's entrypoint (no tsconfig.json) — deterministically, before the
/// machine-dependent helper check — and route C# through its dedicated
/// evaluator (.sln check → NoSolutionFile).
#[test]
fn evaluate_symbol_rebuild_gates_applicability_before_availability() {
    // `evaluate_symbol_rebuild` takes `self: &Arc<Self>` (it may be forwarded
    // to spawn_blocking by callers), so the probe state lives in an Arc.
    let state = std::sync::Arc::new(ServeState::new(ReposConfig::default(), None));
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join(DB_DIR_NAME);

    assert_eq!(
        state.evaluate_symbol_rebuild("typescript", "x", tmp.path(), &db),
        RebuildDecision::NotApplicable,
        "a repo without tsconfig.json is not applicable, helper or not"
    );
    assert_eq!(
        state.evaluate_symbol_rebuild("csharp", "x", tmp.path(), &db),
        RebuildDecision::NoSolutionFile,
        "C# must keep its dedicated .sln-first evaluator"
    );
}

/// The find_impact self-heal must no-op quietly for an unknown alias (remote
/// mounts, typos) and for a registered repo the language does not apply to —
/// no claim taken, no C# status touched, no panic.
#[tokio::test]
async fn heal_missing_symbol_index_noops_outside_its_remit() {
    // Unknown alias.
    let state = std::sync::Arc::new(ServeState::new(ReposConfig::default(), None));
    heal_missing_symbol_index(&state, "ghost", "csharp").await;
    assert!(
        state.symbol_rebuild_in_flight.is_empty(),
        "unknown alias must not take a claim"
    );

    // Registered alias, non-applicable language (no .sln / tsconfig.json).
    let (_tmp, _path, bare) = state_with_repo("plainrepo");
    let state = std::sync::Arc::new(bare);
    heal_missing_symbol_index(&state, "plainrepo", "csharp").await;
    heal_missing_symbol_index(&state, "plainrepo", "typescript").await;
    assert!(
        state.symbol_rebuild_in_flight.is_empty(),
        "non-applicable repo must not take a claim"
    );
    assert!(
        !state.csharp_index_status.contains_key("plainrepo"),
        "non-applicable repo must not flip the C# indicator"
    );
}

/// `maybe_rebuild_symbols` on a repo no language applies to must neither
/// panic nor leave claims behind — with and without force (the force path
/// skips the gate but trigger_symbol_rebuild still skips non-applicable
/// repos before claiming).
#[tokio::test]
async fn maybe_rebuild_symbols_skips_non_applicable_repo_under_force() {
    let (_tmp, _path, bare) = state_with_repo("plainrepo2");
    let state = std::sync::Arc::new(bare);
    let path = state.config.read().unwrap().resolve("plainrepo2").unwrap();
    let db = path.join(DB_DIR_NAME);
    maybe_rebuild_symbols("plainrepo2", &path, &db, &state, true).await;
    assert!(
        state.symbol_rebuild_in_flight.is_empty(),
        "force must not claim a slot for a non-applicable repo"
    );
}

/// A dummy `scip-csharp` helper at the env-override path: available for
/// detection, fails on execution — which flips the C# status to Error while
/// proving a rebuild was actually attempted. The helper file lives in
/// `root`, which the caller keeps alive via its TempDir.
fn dummy_csharp_helper(root: &std::path::Path) -> crate::testing::EnvRestore {
    let helper = root.join(if cfg!(windows) {
        "scip-csharp.exe"
    } else {
        "scip-csharp"
    });
    std::fs::write(&helper, b"dummy").expect("dummy helper file");
    crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_CSHARP_HELPER_ENV,
        helper.to_string_lossy().as_ref(),
    )])
}

/// Phase-2 composition wiring: a registered repo whose language applies and
/// whose index is missing must flow gate → queue → trigger end-to-end. The
/// dummy helper makes the rebuild FAIL, observable as C# status Error once
/// `run_phase_2_symbols` completes — None would mean the candidate was never
/// queued (the composition gap this test pins).
#[tokio::test]
#[serial]
async fn run_phase_2_symbols_wires_candidate_through_to_trigger() {
    // Gate off: this test pins the gate→queue→trigger COMPOSITION, not the
    // age gate — a fresh fixture repo has no sidecar entry and would be
    // skipped as stale.
    let _age_off =
        crate::testing::EnvRestore::set(&[(crate::constants::WARMUP_MAX_AGE_DAYS_ENV, "0")]);
    let helper_root = tempfile::tempdir().unwrap();
    let _env = dummy_csharp_helper(helper_root.path());

    let (_tmp, repo_path, bare) = state_with_repo("phase2repo");
    std::fs::write(
        repo_path.join("test.sln"),
        b"Microsoft Visual Studio Solution File",
    )
    .unwrap();

    let state = std::sync::Arc::new(bare);
    state.run_phase_2_symbols().await;

    assert_eq!(
        state
            .csharp_index_status
            .get("phase2repo")
            .map(|e| *e.value()),
        Some(CSharpIndexStatus::Error),
        "the missing C# index must be queued and the rebuild attempted \
         (dummy helper → Error); None means never queued"
    );
    assert!(
        state.symbol_rebuild_in_flight.is_empty(),
        "the claim must be released after the failed rebuild"
    );
}

/// The phase-2 age gate mirrors phase-1: a repo with no persisted use is
/// treated as older than any age and must NOT be eagerly rebuilt at startup —
/// the whole compile-storm fix. Proof: on the pre-fix code this exact setup
/// queued the rebuild (status Error via the dummy helper).
#[tokio::test]
#[serial]
async fn run_phase_2_symbols_age_gate_skips_unused_repo() {
    let helper_root = tempfile::tempdir().unwrap();
    let _env = dummy_csharp_helper(helper_root.path());

    let (_tmp, repo_path, bare) = state_with_repo("phase2gated");
    std::fs::write(
        repo_path.join("test.sln"),
        b"Microsoft Visual Studio Solution File",
    )
    .unwrap();

    let state = std::sync::Arc::new(bare);
    // Default age gate (5 days) ON — no sidecar entry for this repo.
    state.run_phase_2_symbols().await;

    assert_eq!(
        state
            .csharp_index_status
            .get("phase2gated")
            .map(|e| *e.value()),
        None,
        "an unused repo must not be eagerly rebuilt by phase-2 (same \
         age gate as phase-1); Error would mean the rebuild fired"
    );
}

/// `CODESEARCH_PHASE2_SYMBOL_REBUILD=0` skips phase-2 entirely — even a repo
/// the age gate would pass must not be queued while the switch is off.
#[tokio::test]
#[serial]
async fn run_phase_2_symbols_kill_switch_disables_the_pass() {
    let _switch =
        crate::testing::EnvRestore::set(&[(crate::constants::PHASE2_SYMBOL_REBUILD_ENV, "0")]);
    let _age_off =
        crate::testing::EnvRestore::set(&[(crate::constants::WARMUP_MAX_AGE_DAYS_ENV, "0")]);
    let helper_root = tempfile::tempdir().unwrap();
    let _env = dummy_csharp_helper(helper_root.path());

    let (_tmp, repo_path, bare) = state_with_repo("phase2killed");
    std::fs::write(
        repo_path.join("test.sln"),
        b"Microsoft Visual Studio Solution File",
    )
    .unwrap();

    let state = std::sync::Arc::new(bare);
    state.run_phase_2_symbols().await;

    assert_eq!(
        state
            .csharp_index_status
            .get("phase2killed")
            .map(|e| *e.value()),
        None,
        "the kill switch must skip phase-2 even for an in-gate repo"
    );
}

/// Phase-2 must not run an on-demand backend's helper at startup: a serve
/// restart would batch-run `rust-analyzer scip` over every registered repo —
/// the compile-storm class card #291 fixed for C#, at Rust/Python prices
/// (todo #339 part 1). The dummy helper writes a marker when invoked; the
/// marker staying absent proves the helper never ran.
#[tokio::test]
#[serial]
async fn run_phase_2_symbols_skips_on_demand_languages() {
    let _age_off =
        crate::testing::EnvRestore::set(&[(crate::constants::WARMUP_MAX_AGE_DAYS_ENV, "0")]);
    let helper_root = tempfile::tempdir().unwrap();
    let marker = helper_root.path().join("rust-helper-ran");
    let marker_arg = marker.to_string_lossy().to_string();
    #[cfg(windows)]
    let helper = {
        let script = helper_root.path().join("rust-analyzer.cmd");
        std::fs::write(
            &script,
            format!("@echo off\r\n(echo ran) > \"{marker_arg}\"\r\n"),
        )
        .unwrap();
        script
    };
    #[cfg(not(windows))]
    let helper = {
        use std::os::unix::fs::PermissionsExt;
        let script = helper_root.path().join("rust-analyzer");
        std::fs::write(&script, format!("#!/bin/sh\necho ran > '{marker_arg}'\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    };
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_HELPER_ENV,
        helper.to_string_lossy().as_ref(),
    )]);

    let (_tmp, repo_path, bare) = state_with_repo("phase2rust");
    std::fs::write(repo_path.join("Cargo.toml"), b"[package]\n").unwrap();

    let state = std::sync::Arc::new(bare);
    state.run_phase_2_symbols().await;

    assert!(
        !marker.exists(),
        "phase-2 must never invoke the on-demand rust helper — \
         the marker proves it ran"
    );
}

// ── serve-mode refresh_symbol_index (stage 4, todo #339) ──────────────

/// Git-init `repo` with an identity and one empty commit; returns HEAD.
///
/// Spawns are scrubbed of git's hook-context variables: the pre-push QC
/// gate runs this binary with GIT_DIR/GIT_WORK_TREE exported, and an
/// unscrubbed `git init`/`commit` then targets the OUTER repository —
/// every fixture commit landed on the real branch during two gate runs
/// before the scrub.
fn git_head(repo: &std::path::Path) -> String {
    let run = |args: &[&str]| {
        let out = crate::db_discovery::repos::test_support::scrub_hook_git_env(
            &mut std::process::Command::new("git"),
        )
        .args(args)
        .current_dir(repo)
        .output()
        .expect("git on PATH");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@example.test"]);
    run(&["config", "user.name", "t"]);
    run(&["commit", "--allow-empty", "-q", "-m", "init"]);
    let out = crate::db_discovery::repos::test_support::scrub_hook_git_env(
        &mut std::process::Command::new("git"),
    )
    .args(["rev-parse", "HEAD"])
    .current_dir(repo)
    .output()
    .expect("git on PATH");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `git_head` must ignore git's hook-context variables: the pre-push QC
/// gate runs this binary with GIT_DIR exported, and an unscrubbed
/// `git init` then (re)initializes the OUTER repository instead of the
/// fixture — two gate runs committed five stray "init" commits onto the
/// real branch before this pin existed.
#[test]
#[serial]
fn git_head_ignores_hook_git_env() {
    let tmp = tempfile::tempdir().unwrap();
    let bogus_git_dir = tmp.path().join("bogus-git-dir");
    std::fs::create_dir_all(&bogus_git_dir).unwrap();
    let _env =
        crate::testing::EnvRestore::set(&[("GIT_DIR", bogus_git_dir.to_string_lossy().as_ref())]);

    let sha = git_head(tmp.path());

    assert!(
        tmp.path().join(".git").exists(),
        "the fixture repo must be created in the temp dir, not at GIT_DIR"
    );
    assert_eq!(sha.len(), 40, "a 40-hex HEAD sha resolves in the fixture");
    assert!(
        !bogus_git_dir.join("HEAD").exists(),
        "git init must never touch the exported GIT_DIR"
    );
}

/// Mark the rust scip index as built at `sha` — the same meta keys the
/// batch rebuild writes (head sha + rebuild ts), so `has_index` and the
/// fresh check both see a complete index.
fn mark_rust_indexed_at(db_path: &std::path::Path, sha: &str) {
    let env = crate::symbols::get_shared_scip_env(db_path).expect("shared scip env");
    let meta = crate::lmdb_registry::open_named_db::<heed::types::Str, heed::types::Str>(
        &env,
        crate::constants::SCIP_META_DB_NAME,
    )
    .expect("meta db open")
    .expect("meta db");
    let mut wtxn = env.write_txn().expect("wtxn");
    meta.put(&mut wtxn, crate::constants::SCIP_RUST_HEAD_SHA_KEY, sha)
        .expect("put sha");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    meta.put(
        &mut wtxn,
        crate::constants::SCIP_RUST_REBUILD_TIMESTAMP_KEY,
        &now.to_string(),
    )
    .expect("put ts");
    wtxn.commit().expect("commit");
}

/// The helper override pointing nowhere: if the fresh check regresses the
/// answer degrades to helper_missing (fast) instead of running a real
/// `rust-analyzer scip` for minutes.
fn rust_helper_unavailable() -> crate::testing::EnvRestore {
    crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_HELPER_ENV,
        "Z:/nonexistent/scip-helper",
    )])
}

/// An EXISTING helper script (so `is_available` passes) that sleeps ~5s
/// and produces no scip output — every pass it serves fails at parse.
fn dummy_rust_helper(root: &std::path::Path) -> crate::testing::EnvRestore {
    #[cfg(windows)]
    let helper = {
        let script = root.join("rust-analyzer.cmd");
        std::fs::write(&script, "@echo off\r\nping -n 6 127.0.0.1 >nul\r\n").unwrap();
        script
    };
    #[cfg(not(windows))]
    let helper = {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join("rust-analyzer");
        std::fs::write(&script, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    };
    crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_HELPER_ENV,
        helper.to_string_lossy().as_ref(),
    )])
}

/// Serve fresh no-op: stored sha == HEAD → Fresh, checked BEFORE helper
/// availability — a current index needs no helper (and the unavailable
/// override proves the check order: a regression fails fast, it does not
/// silently start a real helper run).
#[tokio::test]
#[serial]
async fn serve_refresh_fresh_noop_needs_no_helper() {
    let (_tmp, repo_path, bare) = state_with_repo("refreshfresh");
    std::fs::write(repo_path.join("Cargo.toml"), b"[package]\n").unwrap();
    let sha = git_head(&repo_path);
    mark_rust_indexed_at(&repo_path.join(DB_DIR_NAME), &sha);
    let _env = rust_helper_unavailable();
    let state = std::sync::Arc::new(bare);

    let outcome = state.refresh_symbol_index("refreshfresh", "rust", 5).await;
    let seen = match &outcome {
        SymbolRefreshOutcome::Fresh { index_head_sha } => Some(index_head_sha.clone()),
        other => panic!("expected Fresh, got {other:?}"),
    };
    assert_eq!(seen, Some(sha), "got: {outcome:?}");
}

/// A degraded-restore record must block the Fresh no-op (todo #377): the
/// watcher ignores obj/, so at the same HEAD nothing else would ever
/// trigger the rebuild that re-observes the restore state. Same seeding
/// as the fresh no-op test plus the record; the dummy helper (exists,
/// fails on execution) makes the fallthrough deterministic on every
/// machine: availability passes, the pass runs and fails, and the pass
/// result reaches the answer — `failed` with the error chain, never a
/// `rebuilt` posed over the seeded sha==HEAD.
#[tokio::test]
#[serial]
async fn serve_refresh_not_fresh_while_restore_degraded() {
    let (_tmp, repo_path, bare) = state_with_repo("refreshdegraded");
    std::fs::write(repo_path.join("FakeSolution.sln"), b"Solution File").unwrap();
    let sha = git_head(&repo_path);
    let _env = dummy_csharp_helper(&repo_path);
    seed_scip_meta(
        &repo_path.join(DB_DIR_NAME),
        &[
            (crate::constants::SCIP_HEAD_SHA_KEY, sha.as_str()),
            (
                crate::constants::SCIP_RESTORE_DEGRADED_KEY,
                r#"{"failed":1,"projects":[{"name":"Src/Broken.csproj","error":"error NU1301"}],"overflow":0}"#,
            ),
        ],
    );
    let state = std::sync::Arc::new(bare);

    let outcome = state
        .refresh_symbol_index("refreshdegraded", "csharp", 5)
        .await;
    assert!(
        !matches!(outcome, SymbolRefreshOutcome::Fresh { .. }),
        "a degraded record must force the rebuild path, got {outcome:?}"
    );
    assert!(
        matches!(outcome, SymbolRefreshOutcome::Failed { .. }),
        "the dummy helper fails the pass and the pass result must reach the \
         answer: a failed rebuild over an index already at HEAD is Failed, \
         never a posed Rebuilt — got {outcome:?}"
    );
}

/// Serve busy: the pre-spawn slot check answers Busy while a rebuild for
/// the same (alias, language) is in flight. The dummy helper exists so
/// availability passes — the Busy check sits AFTER it in the chain.
#[tokio::test]
#[serial]
async fn serve_refresh_busy_while_slot_in_flight() {
    let (_tmp, repo_path, bare) = state_with_repo("refreshbusy");
    std::fs::write(repo_path.join("Cargo.toml"), b"[package]\n").unwrap();
    let helper_root = tempfile::tempdir().unwrap();
    let _env = dummy_rust_helper(helper_root.path());
    let state = std::sync::Arc::new(bare);
    assert!(
        state.begin_symbol_rebuild("refreshbusy", "rust"),
        "the fixture claims the slot"
    );

    let outcome = state.refresh_symbol_index("refreshbusy", "rust", 5).await;
    assert!(
        matches!(outcome, SymbolRefreshOutcome::Busy),
        "got: {outcome:?}"
    );
}

/// The concurrent-start race: the pre-spawn check cannot close the window
/// between two refreshes that both pass it before either claims the slot —
/// the loser's refused claim must surface as Busy, never as `failed`
/// ("helper likely failed") over an untouched index. With a slow helper
/// the winner times out (1s budget vs a ~5s helper), so the pair must be
/// exactly {TimedOut, Busy}.
#[tokio::test]
#[serial]
async fn serve_refresh_race_answers_busy_not_failed() {
    let (_tmp, repo_path, bare) = state_with_repo("refreshrace");
    std::fs::write(repo_path.join("Cargo.toml"), b"[package]\n").unwrap();
    let helper_root = tempfile::tempdir().unwrap();
    let _env = dummy_rust_helper(helper_root.path());
    let state = std::sync::Arc::new(bare);

    // UFCS: the inherent method takes `&Arc<Self>`; plain method syntax on
    // `Arc<ServeState>` resolves to the ServeHandle trait method, which
    // consumes the Arc by value and cannot be called twice.
    let (a, b) = tokio::join!(
        ServeState::refresh_symbol_index(&state, "refreshrace", "rust", 1),
        ServeState::refresh_symbol_index(&state, "refreshrace", "rust", 1),
    );
    let kinds = [outcome_action(&a), outcome_action(&b)];
    let mut sorted = kinds.to_vec();
    sorted.sort();
    assert_eq!(
        sorted,
        vec!["busy".to_string(), "timed_out".to_string()],
        "one refresh must win the slot and time out, the loser must see \
         the refused claim as busy — got {kinds:?}"
    );
}

fn outcome_action(o: &SymbolRefreshOutcome) -> String {
    let v = serde_json::to_value(o).expect("serialize");
    v["action"].as_str().unwrap_or("<none>").to_string()
}

/// Two helper slots by default: the gate serialises per worktree root, so
/// the second slot only serves a second worktree — it cannot run two
/// compiles of one solution (card #291).
#[test]
fn csharp_scip_concurrency_defaults_to_two() {
    assert_eq!(
        crate::constants::CSHARP_SCIP_CONCURRENCY_DEFAULT,
        2,
        "default concurrency must be 2 — the per-worktree-root lock makes \
         the second slot cross-worktree only"
    );
}

/// Foreground priority (card #291): the phase-2 wave parks while real
/// queries flow. Pure decision — a recent tool call asks for the remaining
/// quiet-window wait; a stale one (or none) lets the wave run.
#[test]
fn foreground_park_remaining_parks_only_on_recent_tool_calls() {
    let (_tmp, _path, bare) = state_with_repo("fgpark");
    let state = std::sync::Arc::new(bare);
    let now = std::time::Instant::now();

    // No tool call at all: the wave runs immediately.
    assert_eq!(state.foreground_park_remaining(now), None);

    // A fresh real query parks the wave for ~the quiet window.
    state.last_tool_call.insert(
        "fgpark".to_string(),
        (
            "search".to_string(),
            now - std::time::Duration::from_secs(1),
        ),
    );
    let park = state
        .foreground_park_remaining(now)
        .expect("a 1s-old query must park the wave");
    assert!(
        park >= std::time::Duration::from_secs(28) && park <= std::time::Duration::from_secs(30),
        "a 1s-old query leaves ~29s of the 30s window, got {park:?}"
    );

    // A query older than the window: quiet, the wave resumes.
    state.last_tool_call.insert(
        "fgpark".to_string(),
        (
            "search".to_string(),
            now - std::time::Duration::from_secs(60),
        ),
    );
    assert_eq!(
        state.foreground_park_remaining(now),
        None,
        "a 60s-old query is past the quiet window — the wave resumes"
    );
}

/// A successful rebuild WITHOUT survived failures is Ready with the error
/// cleared; one WITH survived workspace failures is Partial (red `C#⚠` in
/// the TUI) with a bounded detail line for the info panel — capped at the
/// first three entries so the detail row stays readable.
#[test]
fn csharp_success_outcome_partial_when_warnings_survived() {
    assert_eq!(
        csharp_success_outcome(&[]),
        (CSharpIndexStatus::Ready, None),
        "a clean rebuild must read Ready with no error detail"
    );

    let degraded = [
        "summary".to_string(),
        "A.csproj: failure one".to_string(),
        "B.csproj: failure two".to_string(),
        "C.csproj: failure three".to_string(),
        "D.csproj: failure four".to_string(),
    ];
    let (status, detail) = csharp_success_outcome(&degraded);
    assert_eq!(status, CSharpIndexStatus::Partial);
    let detail = detail.expect("partial carries detail");
    assert!(
        detail.contains("summary") && detail.contains("B.csproj"),
        "detail joins the leading entries, got: {detail}"
    );
    assert!(
        !detail.contains("D.csproj"),
        "detail is capped at three entries, got: {detail}"
    );
}

/// A running build wins over a cached (stale) Ready and over the probe, and
/// skips the probe entirely; idle falls back cache → probe.
#[test]
fn resolve_csharp_status_precedence() {
    use CSharpIndexStatus as S;
    // (cached, indexing, probe result, expected, probe expected to run)
    let cases = [
        (Some(S::Ready), true, S::Ready, S::Indexing, false),
        (None, true, S::Ready, S::Indexing, false),
        (Some(S::Ready), false, S::None, S::Ready, false),
        (None, false, S::Ready, S::Ready, true),
        (None, false, S::None, S::None, true),
    ];
    for (cached, indexing, probe_result, expected, probe_runs) in cases {
        let mut probed = false;
        let got = resolve_csharp_status(cached, indexing, || {
            probed = true;
            probe_result
        });
        assert_eq!(
            got, expected,
            "cached={cached:?} indexing={indexing} probe={probe_result:?}"
        );
        assert_eq!(
            probed, probe_runs,
            "probe invocation for cached={cached:?} indexing={indexing}"
        );
    }
}

/// The watcher notifier must apply the SAME status contract as
/// trigger_symbol_rebuild's success arm: Succeeded-with-warnings → Partial
/// (red C#⚠) with bounded detail — never green — and a clean Succeeded →
/// Ready with the detail cleared. Reverting the arm to insert(Ready) ships
/// the round-1 defect (green indicator on a degraded index) with a green
/// suite.
#[test]
fn csharp_notifier_partial_on_succeeded_with_warnings() {
    let state = ServeState::new(ReposConfig::default(), None);
    let notifier = state.make_csharp_notifier("wrepo");

    notifier(SymbolRebuildSignal::Started);
    assert_eq!(
        state.csharp_index_status.get("wrepo").map(|e| *e.value()),
        Some(CSharpIndexStatus::Indexing)
    );

    notifier(SymbolRebuildSignal::Succeeded {
        index_warnings: vec![
            "summary".to_string(),
            "A.csproj: boom".to_string(),
            "B.csproj: boom2".to_string(),
            "C.csproj: boom3".to_string(),
        ],
    });
    assert_eq!(
        state.csharp_index_status.get("wrepo").map(|e| *e.value()),
        Some(CSharpIndexStatus::Partial),
        "a degraded watcher rebuild must render Partial, never green"
    );
    let detail = state
        .csharp_index_error
        .get("wrepo")
        .map(|e| e.value().clone())
        .expect("detail stored");
    assert!(detail.contains("summary") && !detail.contains("C.csproj"));

    notifier(SymbolRebuildSignal::Succeeded {
        index_warnings: Vec::new(),
    });
    assert_eq!(
        state.csharp_index_status.get("wrepo").map(|e| *e.value()),
        Some(CSharpIndexStatus::Ready)
    );
    assert!(
        !state.csharp_index_error.contains_key("wrepo"),
        "a clean rebuild must clear the detail"
    );
}

/// A rebuild abandoned because `dotnet restore` never finished within the
/// retry cap leaves the previous index live — so the notifier must render
/// a WARNING (Partial, yellow `C#⚠`, with the abandonment detail), never a
/// red Error: a hung restore is an environment condition, not a broken
/// index.
#[test]
fn csharp_notifier_renders_restore_exhaustion_as_partial_not_error() {
    let state = ServeState::new(ReposConfig::default(), None);
    let notifier = state.make_csharp_notifier("bayr");

    notifier(SymbolRebuildSignal::Started);
    notifier(SymbolRebuildSignal::Abandoned(
        "dotnet restore for this solution did not finish within 3 attempts \
         (backoff 60s + 120s) — rebuild abandoned, the previous index stays live (issue #225)"
            .to_string(),
    ));
    assert_eq!(
        state.csharp_index_status.get("bayr").map(|e| *e.value()),
        Some(CSharpIndexStatus::Partial),
        "restore exhaustion is a warning — the previous index stays live"
    );
    let detail = state
        .csharp_index_error
        .get("bayr")
        .map(|e| e.value().clone())
        .expect("the abandonment reason must be the info-panel detail");
    assert!(
        detail.contains("did not finish within 3 attempts"),
        "{detail}"
    );

    // A later clean rebuild clears the warning again.
    notifier(SymbolRebuildSignal::Succeeded {
        index_warnings: Vec::new(),
    });
    assert_eq!(
        state.csharp_index_status.get("bayr").map(|e| *e.value()),
        Some(CSharpIndexStatus::Ready)
    );
    assert!(!state.csharp_index_error.contains_key("bayr"));
}

/// The failure classifier must keep the three outcomes apart — and check
/// restore-exhaustion FIRST: the typed error carries its own contract
/// (LMDB untouched, previous index live) that the corruption matcher must
/// not override. Reordering the checks or flipping the restore arm back to
/// Error ships the red-error regression with a green suite.
#[test]
fn symbol_rebuild_failure_classification_keeps_restore_exhaustion_a_warning() {
    let exhausted: anyhow::Error = csharp::RestoreExhaustedError {
        attempts: 3,
        backoff: "60s + 120s".to_string(),
    }
    .into();
    assert_eq!(
        classify_symbol_rebuild_failure(&format!("{exhausted:#}"), &exhausted, true),
        SymbolRebuildFailureKind::RestoreExhausted,
        "a C# restore-exhausted rebuild must classify as the warning path"
    );
    // Not C#: the restore gate is C#-only, the same error falls through.
    assert_eq!(
        classify_symbol_rebuild_failure(&format!("{exhausted:#}"), &exhausted, false),
        SymbolRebuildFailureKind::Generic
    );
    // Corruption keeps its own path for a non-exhausted error.
    let corrupt: anyhow::Error = anyhow::anyhow!("heed -> MDB_BAD_VALSIZE");
    assert_eq!(
        classify_symbol_rebuild_failure(&format!("{corrupt:#}"), &corrupt, true),
        SymbolRebuildFailureKind::LmdbCorruption
    );
    // Everything else stays a red Error.
    let generic: anyhow::Error = anyhow::anyhow!("helper exited with 1");
    assert_eq!(
        classify_symbol_rebuild_failure(&format!("{generic:#}"), &generic, true),
        SymbolRebuildFailureKind::Generic
    );
}

/// `repo_statuses_lightweight()` must carry the Partial status AND its
/// detail message — that pair is what renders the red `C#⚠` and the info
/// panel's failure line.
#[test]
fn repo_statuses_lightweight_carries_partial_with_detail() {
    let (_tmp, _path, bare) = state_with_repo("partialrepo");
    let state = std::sync::Arc::new(bare);
    state
        .csharp_index_status
        .insert("partialrepo".to_string(), CSharpIndexStatus::Partial);
    state.csharp_index_error.insert(
        "partialrepo".to_string(),
        "summary | A.csproj: failure one".to_string(),
    );

    let statuses = state.repo_statuses_lightweight();
    let (_, info) = statuses
        .iter()
        .find(|(alias, _)| alias == "partialrepo")
        .expect("partialrepo row");
    assert_eq!(info.csharp_index, CSharpIndexStatus::Partial);
    assert_eq!(
        info.csharp_error.as_deref(),
        Some("summary | A.csproj: failure one"),
        "the detail message must ride on the status row"
    );
}

/// The degraded-restore record (todo #377) rides the /status row as a
/// rendered hint — environment state beside the ladder fields, never a ⚠
/// state. Pins the row computation: registry → applies_to → meta read →
/// `hint()`.
#[test]
fn repo_statuses_lightweight_carries_the_degraded_restore_hint() {
    let (_tmp, repo_path, bare) = state_with_repo("degradedrow");
    std::fs::write(repo_path.join("FakeSolution.sln"), "").unwrap();
    seed_scip_meta(
        &repo_path.join(DB_DIR_NAME),
        &[(
            crate::constants::SCIP_RESTORE_DEGRADED_KEY,
            r#"{"failed":3,"projects":[{"name":"Src/Broken.csproj","error":"error NU1101"}],"overflow":2}"#,
        )],
    );

    let statuses = bare.repo_statuses_lightweight();
    let (_, info) = statuses
        .iter()
        .find(|(alias, _)| alias == "degradedrow")
        .expect("degradedrow row");
    let hint = info
        .restore_degraded
        .as_deref()
        .expect("a seeded record must render as the row hint");
    assert!(
        hint.contains("3 project(s) failed their own restore (Broken.csproj, +2 more)"),
        "got: {hint}"
    );
    assert!(
        hint.contains("refresh_symbol_index"),
        "following the hint must clear the hint, got: {hint}"
    );
    assert!(hint.contains("dotnet restore"), "got: {hint}");
}

/// The on-demand (Rust/Python) classify ladder → wire-vocabulary mapping:
/// Stale/Degraded read as Partial (the ⚠ is the "answers may lag" caution),
/// RestorePending as Indexing, everything else as None.
#[test]
fn on_demand_index_status_mapping_table() {
    use codesearch_core::symbols::SymbolIndexState;
    let f = super::ServeState::on_demand_index_status;
    assert_eq!(f(Some(SymbolIndexState::Ready)), CSharpIndexStatus::Ready);
    assert_eq!(f(Some(SymbolIndexState::Stale)), CSharpIndexStatus::Partial);
    assert_eq!(
        f(Some(SymbolIndexState::Degraded)),
        CSharpIndexStatus::Partial
    );
    assert_eq!(
        f(Some(SymbolIndexState::RestorePending)),
        CSharpIndexStatus::Indexing
    );
    for absent in [
        SymbolIndexState::NotApplicable,
        SymbolIndexState::InstallPending,
        SymbolIndexState::Absent,
    ] {
        assert_eq!(f(Some(absent)), CSharpIndexStatus::None);
    }
    assert_eq!(f(None), CSharpIndexStatus::None);
}

/// A live (fresh) rebuild claim overrides the classify ladder to Indexing;
/// a claim leaked past the takeover timeout does NOT — the row must not
/// say "indexing" forever after a crashed rebuild task.
#[test]
fn on_demand_in_flight_override_respects_the_freshness_bound() {
    let (_tmp, _path, bare) = state_with_repo("ondemand");
    let state = std::sync::Arc::new(bare);
    state
        .symbol_rebuild_in_flight
        .insert("rust:ondemand".to_string(), std::time::Instant::now());
    let (_, info) = state
        .repo_statuses_lightweight()
        .into_iter()
        .find(|(a, _)| a == "ondemand")
        .expect("row");
    assert_eq!(info.rust_index, CSharpIndexStatus::Indexing);
    assert_eq!(
        info.python_index,
        CSharpIndexStatus::None,
        "only the claimed language reads Indexing"
    );

    // The same claim, aged past the takeover timeout: not running.
    let leaked =
        std::time::Instant::now() - state.indexing_timeout() - std::time::Duration::from_secs(1);
    state
        .symbol_rebuild_in_flight
        .insert("rust:ondemand".to_string(), leaked);
    let (_, info) = state
        .repo_statuses_lightweight()
        .into_iter()
        .find(|(a, _)| a == "ondemand")
        .expect("row");
    assert_eq!(
        info.rust_index,
        CSharpIndexStatus::None,
        "a leaked claim must not pin the row on Indexing"
    );
}

/// An older peer's /status payload (no rust/python keys) still
/// deserializes — the serde defaults the remote TUI relies on.
#[test]
fn status_response_without_new_keys_still_deserializes() {
    let older = serde_json::json!({
        "version": "1.0.0",
        "repos": [{
            "alias": "a", "status": "open", "lock_mode": "write",
            "changes": 0, "tool_call_count": 0,
            "csharp_index": "ready", "typescript_index": "none"
        }],
        "active_sessions": 1,
        "cpu_percent": "5%",
        "csharp_helper": true
    });
    let response: super::tui_remote::StatusResponse =
        serde_json::from_value(older).expect("older payload deserializes");
    // Missing keys default to the empty string: the renderer treats "" as
    // "no indicator", which is the honest rendering of an unknown state.
    assert_eq!(response.repos[0].rust_index, "");
    assert!(!response.rust_helper);
}

#[test]
fn warmup_pending_wait_requires_db_and_yields_to_active_states() {
    let (_tmp, repo_path, bare) = state_with_repo("waitrepo");
    let state = Arc::new(bare);
    let label = || {
        state
            .repo_statuses_lightweight()
            .into_iter()
            .find(|(alias, _)| alias == "waitrepo")
            .expect("waitrepo row")
            .1
            .status
    };
    let pending = WarmupPendingGuard::new(&state, &["waitrepo".to_string()]);

    assert_eq!(label(), RepoStateLabel::NoIndex);
    std::fs::create_dir_all(repo_path.join(DB_DIR_NAME)).unwrap();
    assert_eq!(label(), RepoStateLabel::Wait);

    assert!(state.begin_indexing("waitrepo", IndexingOwner::Reindex));
    assert_eq!(label(), RepoStateLabel::Indexing);
    state.end_indexing("waitrepo", IndexingOwner::Reindex);
    state.indexing_last_active.remove("waitrepo");
    assert_eq!(label(), RepoStateLabel::Wait);

    state
        .repos
        .insert("waitrepo".to_string(), RepoState::Conflicted);
    assert_eq!(label(), RepoStateLabel::Error);
    state.repos.remove("waitrepo");

    pending.complete("waitrepo");
    assert_eq!(label(), RepoStateLabel::Idle);
}

#[test]
fn warmup_pending_guard_clears_the_queue_on_drop() {
    let (_tmp, _repo_path, bare) = state_with_repo("cancelrepo");
    let state = Arc::new(bare);
    let aliases = vec!["cancelrepo".to_string(), "other".to_string()];
    {
        let _pending = WarmupPendingGuard::new(&state, &aliases);
        assert!(state.warmup_pending.contains("cancelrepo"));
        assert!(state.warmup_pending.contains("other"));
    }
    assert!(!state.warmup_pending.contains("cancelrepo"));
    assert!(!state.warmup_pending.contains("other"));
}

#[tokio::test]
async fn warmup_wait_status_uses_the_shared_http_wire_label() {
    let (_tmp, repo_path, bare) = state_with_repo("wirewait");
    let state = Arc::new(bare);
    std::fs::create_dir_all(repo_path.join(DB_DIR_NAME)).unwrap();
    let _pending = WarmupPendingGuard::new(&state, &["wirewait".to_string()]);
    state.status_snapshot.store(state.compute_status_snapshot());

    let res = status_handler(axum::extract::State(state)).await;
    let repo = res.0["repos"]
        .as_array()
        .expect("repos array")
        .iter()
        .find(|r| r["alias"] == "wirewait")
        .expect("wirewait row");
    assert_eq!(repo["status"], "wait");
    assert_eq!(repo["lock_mode"], "—");
}

/// Tripwire (todo #317): recorded find_impact latency, cold-open counts and
/// the graph-dirty sample must surface in the lightweight status pass —
/// these are the fields `/status` renders, so a starvation regression is
/// visible without forensic log analysis.
#[test]
fn status_surfaces_find_impact_tripwire_fields() {
    let (_tmp, _repo_path, bare) = state_with_repo("tripwire");
    let state = std::sync::Arc::new(bare);
    state.record_find_impact_latency("tripwire", 120);
    state.record_find_impact_latency("tripwire", 5_000);
    state.record_find_impact_latency("tripwire", 60);
    state
        .cold_open_counts
        .entry("tripwire".to_string())
        .or_default()
        .fetch_add(166, Ordering::Relaxed);
    state
        .vector_graph_dirty
        .insert("tripwire".to_string(), true);

    let statuses = state.repo_statuses_lightweight();
    let (_, info) = statuses
        .iter()
        .find(|(alias, _)| alias == "tripwire")
        .expect("tripwire row");
    let fi = info
        .find_impact
        .expect("latency must surface once calls were recorded");
    assert_eq!(fi.calls, 3);
    assert_eq!(fi.slow_calls, 1, "only the 5s call counts as slow");
    assert_eq!(fi.last_ms, 60);
    assert_eq!(fi.max_ms, 5_000);
    assert_eq!(info.cold_opens, 166);
    assert_eq!(
        info.graph_needs_build,
        Some(true),
        "the needs_build sample from the cold open must surface"
    );
}

/// Owner-scoped status: a TEXT reindex lights the general `Indexing` label
/// and never the symbol columns; a SYMBOL marker lights the applicable
/// language column only and leaves the general label on the repo's resting
/// state. A Rust-only repo keeps `None` in both symbol columns either way.
#[test]
#[serial]
fn indexing_labels_are_owner_scoped_in_status() {
    let (_tmp, repo_path, bare) = state_with_repo("langrepo");
    let state = std::sync::Arc::new(bare);
    assert!(state.begin_indexing("langrepo", IndexingOwner::Reindex));

    let row = |state: &ServeState| {
        state
            .repo_statuses_lightweight()
            .into_iter()
            .find(|(alias, _)| alias == "langrepo")
            .expect("langrepo row")
            .1
    };

    let info = row(&state);
    assert_eq!(info.status, RepoStateLabel::Indexing);
    assert_eq!(info.csharp_index, CSharpIndexStatus::None);
    assert_eq!(info.typescript_index, CSharpIndexStatus::None);

    // A .sln alone does not make a text reindex a C# rebuild: the C# column
    // lights only when a symbol marker is present.
    std::fs::write(repo_path.join("App.sln"), "").unwrap();
    assert_eq!(row(&state).csharp_index, CSharpIndexStatus::None);

    state.end_indexing("langrepo", IndexingOwner::Reindex);
    // An on-disk db makes the resting state Idle (not NoIndex).
    std::fs::create_dir_all(repo_path.join(DB_DIR_NAME)).unwrap();
    assert!(state.begin_indexing("langrepo", IndexingOwner::Symbol));
    let info = row(&state);
    assert_eq!(info.csharp_index, CSharpIndexStatus::Indexing);
    assert_eq!(
        info.status,
        RepoStateLabel::Idle,
        "a pure SCIP rebuild must not light the general Indexing label"
    );

    state.end_indexing("langrepo", IndexingOwner::Symbol);
}

/// The text index belongs to "C# ready": where a C# index exists, the C#
/// column reads indexing while the embedder runs (and through the display
/// hold), and `ready` only once the text index has settled too.
#[test]
fn text_indexing_keeps_an_existing_csharp_index_off_ready() {
    let (_tmp, _path, bare) = state_with_repo("csrepo");
    let state = std::sync::Arc::new(bare);
    state
        .csharp_index_status
        .insert("csrepo".to_string(), CSharpIndexStatus::Ready);
    let cb = state.make_indexing_status_callback("csrepo");
    let csharp = || {
        state
            .repo_statuses_lightweight()
            .into_iter()
            .find(|(alias, _)| alias == "csrepo")
            .expect("csrepo row")
            .1
            .csharp_index
    };

    assert_eq!(csharp(), CSharpIndexStatus::Ready, "at rest: ready");
    cb(true);
    assert_eq!(
        csharp(),
        CSharpIndexStatus::Indexing,
        "the embedder running defers ready"
    );
    cb(false);
    assert_eq!(
        csharp(),
        CSharpIndexStatus::Indexing,
        "the display hold still reads indexing"
    );
    state.indexing_last_active.insert(
        "csrepo".to_string(),
        Instant::now() - Duration::from_secs(INDEXING_DISPLAY_HOLD_SECS * 2),
    );
    assert_eq!(
        csharp(),
        CSharpIndexStatus::Ready,
        "text index settled: ready again"
    );
}

/// The negative half of the C# gate: without a cached C# index state, a
/// running embedder must not light the C# column — a bare repo (or .sln
/// that never produced an index) keeps its probe result through the
/// whole text refresh.
#[test]
fn text_indexing_alone_never_lights_the_csharp_column() {
    let (_tmp, _path, bare) = state_with_repo("plainrepo");
    let state = std::sync::Arc::new(bare);
    let cb = state.make_indexing_status_callback("plainrepo");
    let csharp = || {
        state
            .repo_statuses_lightweight()
            .into_iter()
            .find(|(alias, _)| alias == "plainrepo")
            .expect("plainrepo row")
            .1
            .csharp_index
    };

    let at_rest = csharp();
    assert_ne!(
        at_rest,
        CSharpIndexStatus::Indexing,
        "fixture sanity: nothing is indexing at rest"
    );
    cb(true);
    assert_eq!(
        csharp(),
        at_rest,
        "no cached C# status: the embedder alone must not light the C# column"
    );
}

/// The "Indexing" display hold: a live text marker wins outright; after the
/// marker clears, the hold window since the last watcher stamp keeps the
/// label lit — the status snapshot samples every ~2 s, so a 1-2 s flush can
/// otherwise land entirely between samples and read "Idle" mid-embed.
#[test]
fn indexing_display_hold_table() {
    let now = Instant::now();
    let hold = Duration::from_secs(INDEXING_DISPLAY_HOLD_SECS);
    let cases = [
        ("live marker wins even with no stamp", true, None, now, true),
        (
            "live marker beats an ancient stamp",
            true,
            Some(now - hold * 10),
            now,
            true,
        ),
        (
            "just-cleared stamp inside the hold stays lit",
            false,
            Some(now - hold + Duration::from_millis(500)),
            now,
            true,
        ),
        (
            "exact hold boundary is still lit",
            false,
            Some(now - hold),
            now,
            true,
        ),
        (
            "one tick past the hold goes dark",
            false,
            Some(now - hold - Duration::from_millis(1)),
            now,
            false,
        ),
        ("no stamp and no marker is dark", false, None, now, false),
    ];
    for (why, marker, last_active, now, expected) in cases {
        assert_eq!(
            text_label_indexing(marker, last_active, now),
            expected,
            "{why}"
        );
    }
}

/// Wiring: a completed watcher flush (marker on, then off) keeps the general
/// label on Indexing through the hold; backdating the stamp past the hold
/// returns the label to its resting state — and `begin_indexing` stays free
/// the whole time, proving the hold is display-only (the 409 guard reads
/// `active_reindexes` exclusively).
#[test]
fn completed_flush_stays_indexing_through_display_hold() {
    let (_tmp, _path, bare) = state_with_repo("holdrepo");
    let state = std::sync::Arc::new(bare);
    let cb = state.make_indexing_status_callback("holdrepo");
    cb(true);
    cb(false);

    let label = || {
        state
            .repo_statuses_lightweight()
            .into_iter()
            .find(|(alias, _)| alias == "holdrepo")
            .expect("holdrepo row")
            .1
            .status
    };
    assert_eq!(
        label(),
        RepoStateLabel::Indexing,
        "the flush-end stamp must hold the label after the marker clears"
    );

    state.indexing_last_active.insert(
        "holdrepo".to_string(),
        Instant::now() - Duration::from_secs(INDEXING_DISPLAY_HOLD_SECS * 2),
    );
    assert_eq!(
        label(),
        RepoStateLabel::NoIndex,
        "past the hold the label returns to the fixture's resting state"
    );

    assert!(
        state.begin_indexing("holdrepo", IndexingOwner::Reindex),
        "the display hold must never block the 409 guard"
    );
    state.end_indexing("holdrepo", IndexingOwner::Reindex);
}

/// TS twin of the owner-scoping test above: with a resolvable helper env
/// override, a SYMBOL marker lights the TS column while the general label
/// rests; a TEXT reindex never lights the TS column, tsconfig or not.
/// `#[serial]` + `EnvRestore`: the helper override is process env.
#[test]
#[serial]
fn typescript_column_is_symbol_owner_scoped() {
    let (_tmp, repo_path, bare) = state_with_repo("tsrepo");
    let state = std::sync::Arc::new(bare);
    std::fs::create_dir_all(repo_path.join(DB_DIR_NAME)).unwrap();
    std::fs::write(repo_path.join("tsconfig.json"), "{}").unwrap();
    // The env override must point at a regular file; content is never run.
    let helper = repo_path.join("fake-scip-typescript");
    std::fs::write(&helper, "").unwrap();
    let helper_env = crate::constants::SCIP_TYPESCRIPT_HELPER_ENV;
    let helper_path = helper.display().to_string();

    let row = |state: &ServeState| {
        state
            .repo_statuses_lightweight()
            .into_iter()
            .find(|(alias, _)| alias == "tsrepo")
            .expect("tsrepo row")
            .1
    };

    assert!(state.begin_indexing("tsrepo", IndexingOwner::Reindex));
    {
        let _env = crate::testing::EnvRestore::set(&[(helper_env, helper_path.as_str())]);
        let info = row(&state);
        assert_eq!(info.status, RepoStateLabel::Indexing);
        assert_eq!(
            info.typescript_index,
            CSharpIndexStatus::None,
            "a text reindex must not light the TS column"
        );
    }
    state.end_indexing("tsrepo", IndexingOwner::Reindex);

    assert!(state.begin_indexing("tsrepo", IndexingOwner::Symbol));
    let _env = crate::testing::EnvRestore::set(&[(helper_env, helper_path.as_str())]);
    let info = row(&state);
    assert_eq!(info.typescript_index, CSharpIndexStatus::Indexing);
    assert_eq!(
        info.status,
        RepoStateLabel::Idle,
        "a pure SCIP rebuild must not light the general Indexing label"
    );
    state.end_indexing("tsrepo", IndexingOwner::Symbol);
}

/// A queued phase-2 rebuild holds no active_reindexes marker yet: the C#
/// cache pre-mark alone must light the C# COLUMN (queued work stays visible)
/// while the general label stays on the repo's resting state — a pure SCIP
/// pass never made the text index busy.
#[test]
fn queued_rebuild_pre_mark_shows_in_the_csharp_column_only() {
    let (_tmp, repo_path, bare) = state_with_repo("queuedrepo");
    let state = std::sync::Arc::new(bare);
    std::fs::create_dir_all(repo_path.join(DB_DIR_NAME)).unwrap();

    // The phase-2 queue pre-mark — no begin_indexing, the task hasn't started.
    state
        .csharp_index_status
        .insert("queuedrepo".to_string(), CSharpIndexStatus::Indexing);

    let row = || {
        state
            .repo_statuses_lightweight()
            .into_iter()
            .find(|(alias, _)| alias == "queuedrepo")
            .expect("queuedrepo row")
            .1
    };

    let info = row();
    assert_eq!(info.csharp_index, CSharpIndexStatus::Indexing);
    assert_eq!(
        info.status,
        RepoStateLabel::Idle,
        "a queued symbol rebuild must not light the general Indexing label"
    );

    // Completed rebuilds overwrite the cache; without pending work the same
    // closed repo reads Idle again.
    state.csharp_index_status.remove("queuedrepo");
    assert_eq!(row().status, RepoStateLabel::Idle);
}

/// The `!applies` skip in trigger_symbol_rebuild must drop a queued pre-mark:
/// applicability can change while the task waits for its semaphore slot, and
/// no rebuild will start to overwrite the mark.
#[tokio::test]
async fn trigger_symbol_rebuild_clears_a_pre_mark_when_not_applicable() {
    let (_tmp, repo_path, bare) = state_with_repo("naq");
    let state = std::sync::Arc::new(bare);
    // No .sln written → C# does not apply to this repo.
    state
        .csharp_index_status
        .insert("naq".to_string(), CSharpIndexStatus::Indexing);

    let _ = trigger_symbol_rebuild(
        "naq",
        &repo_path,
        &repo_path.join(DB_DIR_NAME),
        &state,
        LANG_CSHARP,
    )
    .await;

    assert!(
        state.csharp_index_status.get("naq").is_none(),
        "a skipped rebuild must not leave the queue pre-mark behind"
    );
}

/// The symbol-rebuild admission wait: floor 0 never waits; a floor the
/// machine can never meet still proceeds once the (env-shrunk) budget is
/// spent — bounded, never a pin. Env-mutating, hence `#[serial]`.
#[tokio::test]
#[serial]
async fn symbol_admission_wait_is_bounded_and_skippable() {
    use crate::testing::EnvRestore;

    // Floor disabled: returns without sleeping, whatever the budget.
    {
        let _env = EnvRestore::set(&[
            (crate::limits::MIN_FREE_MB_ENV, "0"),
            (
                crate::constants::SYMBOL_REBUILD_ADMISSION_WAIT_SECS_ENV,
                "1",
            ),
        ]);
        let started = std::time::Instant::now();
        wait_for_symbol_admission("any").await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "floor 0 must not wait"
        );
    }

    // Floor no machine can meet: one poll interval, then the spent budget
    // makes it proceed (the warn path) instead of waiting forever.
    {
        let _env = EnvRestore::set(&[
            (crate::limits::MIN_FREE_MB_ENV, "999999999"),
            (
                crate::constants::SYMBOL_REBUILD_ADMISSION_WAIT_SECS_ENV,
                "1",
            ),
        ]);
        let started = std::time::Instant::now();
        wait_for_symbol_admission("any").await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= std::time::Duration::from_secs(1),
            "below the floor it must wait at least the budget"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "the wait must stay bounded"
        );
    }
}

/// A repo whose directory is gone by the time phase-2 runs must never show
/// indexing: either candidacy filtering skips it or the task's skip guard
/// drops the pre-mark. No helper env is set (applicability gates before
/// availability, so a missing dir is decided without probing a helper) —
/// env-mutating variants of this test must stay `#[serial]`.
#[tokio::test]
async fn phase_2_never_marks_a_missing_repo_indexing() {
    let (_tmp, repo_path, bare) = state_with_repo("gone");
    std::fs::remove_dir_all(&repo_path).unwrap();
    let state = std::sync::Arc::new(bare);

    state.run_phase_2_symbols().await;

    assert!(
        state.csharp_index_status.get("gone").is_none(),
        "a missing repo must not end up marked indexing"
    );
}

/// The shared progress-line renderer both info overlays lean on: the
/// composed line shape, its two shapes (with and without a known total) and
/// the device tag are pinned here so the TUI and CLI outputs cannot silently
/// drift apart.
#[test]
fn indexing_progress_text_composes_the_shared_line() {
    use crate::serve::tui_common::indexing_progress_text;

    assert_eq!(
        indexing_progress_text("embedding", "", 3, 120, Some(3), 42, 72),
        "embedding · 3/120 files (3%) · 42 chunks · 1m 12s"
    );
    // No total yet (scanning phase): bare count, no percent segment.
    assert_eq!(
        indexing_progress_text("scanning", "", 0, 0, None, 0, 45),
        "scanning · 0 files · 0 chunks · 45s"
    );
    // Device tag rides right after the phase; boost shows its own token.
    assert_eq!(
        indexing_progress_text("embedding", "GPU", 3, 120, Some(3), 42, 72),
        "embedding [GPU] · 3/120 files (3%) · 42 chunks · 1m 12s"
    );
    assert_eq!(
        indexing_progress_text("embedding", "CPU·boost", 3, 120, Some(3), 42, 72),
        "embedding [CPU·boost] · 3/120 files (3%) · 42 chunks · 1m 12s"
    );
}

/// The single registry phase becomes two honest text-pipeline rows: a later
/// phase proves scanning finished, while no pass leaves both rows idle.
#[test]
fn text_pipeline_states_split_the_single_registry_phase() {
    use crate::index::progress::IndexProgressSnapshot;
    use crate::serve::tui_common::text_pipeline_states;

    let snapshot = |phase: &str| IndexProgressSnapshot {
        phase: phase.to_string(),
        device: "GPU".to_string(),
        files_done: 3,
        files_total: 10,
        chunks_done: 30,
        elapsed_secs: 65,
    };
    let live =
        |phase: &str| format!("{phase} [GPU] · 3/10 files (30%) · 30 chunks · 1m 05s").to_string();

    assert_eq!(
        text_pipeline_states(None),
        ("idle".to_string(), "idle".to_string())
    );
    let cases = vec![
        ("queued", "queued".to_string(), "waiting".to_string()),
        ("scanning", live("scanning"), "waiting".to_string()),
        (
            "embedding",
            "done · 10 files".to_string(),
            live("embedding"),
        ),
        (
            "finalizing",
            "done · 10 files".to_string(),
            "done · 30 chunks · finalizing".to_string(),
        ),
        ("mystery", "unknown".to_string(), live("mystery")),
    ];
    for (phase, scanning, embedding) in cases {
        assert_eq!(
            text_pipeline_states(Some(&snapshot(phase))),
            (scanning, embedding),
            "phase {phase}"
        );
    }
}

/// The peer-reported progress type converts into the same snapshot shape
/// the local registry produces — the bridge that lets both overlays render
/// through one text builder.
#[test]
fn remote_progress_converts_into_the_shared_snapshot_shape() {
    let remote = codesearch_core::federation::RemoteIndexingProgress {
        phase: "embedding".to_string(),
        device: "CPU".to_string(),
        files_done: 3,
        files_total: 120,
        files_percent: Some(3),
        chunks_done: 42,
        elapsed_secs: 72,
    };
    let snap: crate::index::progress::IndexProgressSnapshot = remote.into();
    assert_eq!(snap.phase, "embedding");
    assert_eq!(snap.device, "CPU", "the device tag must survive the bridge");
    assert_eq!(snap.files_done, 3);
    assert_eq!(snap.files_total, 120);
    assert_eq!(snap.chunks_done, 42);
    assert_eq!(snap.elapsed_secs, 72);
}

/// A live progress refresh updates only the overlay whose alias matches: the
/// local Info overlay's Indexing line (set AND cleared on `None`), the
/// mounted-remote overlay's Ready stats — and never a different alias or a
/// non-info overlay, so a late refresh cannot clobber what is on screen.
#[test]
fn apply_progress_update_targets_only_the_matching_overlay() {
    use crate::serve::tui_common::{
        apply_progress_update, OverlayState, RemoteIndexStats, RemoteStatsState,
    };
    let snap = || crate::index::progress::IndexProgressSnapshot {
        phase: "embedding".to_string(),
        device: "GPU".to_string(),
        files_done: 3,
        files_total: 10,
        chunks_done: 7,
        elapsed_secs: 65,
    };

    let mut ov = Some(OverlayState::Info {
        alias: "demo.app".to_string(),
        path: String::new(),
        chunks: 0,
        files: 0,
        max_chunk_id: 0,
        db_size_human: String::new(),
        model: String::new(),
        dims: 0,
        lock: "write".to_string(),
        index_age: String::new(),
        last_compact: "never".to_string(),
        symbol_warnings: vec![],
        symbol_index: Vec::new(),
        indexing_progress: None,
        copy_feedback: None,
    });
    assert!(apply_progress_update(&mut ov, "demo.app", Some(snap())));
    match &ov {
        Some(OverlayState::Info {
            indexing_progress, ..
        }) => {
            assert_eq!(indexing_progress.as_ref().expect("set").files_done, 3)
        }
        _ => panic!("expected Info overlay"),
    }
    // Pass ended: the line clears.
    assert!(apply_progress_update(&mut ov, "demo.app", None));
    match &ov {
        Some(OverlayState::Info {
            indexing_progress, ..
        }) => {
            assert!(indexing_progress.is_none())
        }
        _ => panic!("expected Info overlay"),
    }

    let mut remote = Some(OverlayState::RemoteInfo {
        alias: "mount".to_string(),
        peer_url: String::new(),
        status: String::new(),
        lock: String::new(),
        changes: 0,
        tool_call_count: 0,
        last_tool_call: None,
        stats: RemoteStatsState::Ready(RemoteIndexStats {
            path: String::new(),
            chunks: 1,
            files: 1,
            db_size_human: String::new(),
            model: String::new(),
            indexing_progress: None,
        }),
    });
    assert!(apply_progress_update(&mut remote, "mount", Some(snap())));
    match &remote {
        Some(OverlayState::RemoteInfo {
            stats: RemoteStatsState::Ready(s),
            ..
        }) => assert_eq!(s.indexing_progress.as_ref().expect("set").chunks_done, 7),
        _ => panic!("expected RemoteInfo overlay"),
    }
    // A different alias (the previous overlay's refresh arriving late) is
    // ignored.
    assert!(!apply_progress_update(
        &mut remote,
        "demo.app",
        Some(snap())
    ));

    let mut doc = Some(OverlayState::DoctorRunning {
        alias: "demo.app".to_string(),
    });
    assert!(!apply_progress_update(&mut doc, "demo.app", Some(snap())));
}

/// The serve-tui `i` overlay reads the DURABLE warnings from the on-disk
/// meta (survives a restart, unlike the in-memory status) and prefixes them
/// with the language. A repo whose meta carries no warnings yields none.
#[test]
fn build_info_overlay_reads_symbol_warnings_from_meta() {
    use crate::serve::tui::build_info_overlay;

    let (_tmp, repo_path, bare) = state_with_repo("inforepo");
    let db = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db).unwrap();
    std::fs::write(
        db.join("metadata.json"),
        r#"{"schema_version":1,"dimensions":2,"model_short_name":"minilm-l6-q"}"#,
    )
    .unwrap();
    // Seed the meta the way a degraded rebuild does (see the roundtrip test
    // in csharp_tests for the read side).
    let env = crate::symbols::get_shared_scip_env(&db).unwrap();
    let meta = crate::lmdb_registry::create_named_db::<heed::types::Str, heed::types::Str>(
        &env,
        crate::constants::SCIP_META_DB_NAME,
    )
    .unwrap();
    let mut wtxn = env.write_txn().unwrap();
    meta.put(
        &mut wtxn,
        crate::constants::SCIP_INDEX_WARNINGS_KEY,
        r#"["summary","A.csproj: failure one"]"#,
    )
    .unwrap();
    wtxn.commit().unwrap();

    let state = std::sync::Arc::new(bare);
    let overlay = build_info_overlay("inforepo", &state).expect("overlay");
    match overlay {
        crate::serve::tui_common::OverlayState::Info {
            symbol_warnings, ..
        } => {
            assert!(
                symbol_warnings.len() == 2 && symbol_warnings[0].starts_with("[csharp] summary"),
                "warnings must be language-prefixed from meta, got: {symbol_warnings:?}"
            );
        }
        other => panic!("expected Info overlay, got {other:?}"),
    }
}

/// The serve-tui `i` overlay explains a bare 0/0 for an unopened store: the
/// snapshot's lock probe renders as a human token (indexing/opening/busy/
/// locked), and an available lock leaves the "—" placeholder.
#[test]
fn build_info_overlay_renders_snapshot_lock_state_for_unopened_store() {
    use crate::mcp::status_snapshot::{
        CSharpIndexStatus, RepoStateLabel, RepoStatusInfo, StatusSnapshot,
    };
    use crate::mcp::types::RepoInfo;
    use crate::serve::tui::build_info_overlay;

    let (_tmp, _repo_path, bare) = state_with_repo("overlayrepo");
    let state = std::sync::Arc::new(bare);

    let repo_info = |lock_status: &str| RepoInfo {
        alias: "overlayrepo".to_string(),
        project_path: "/repos/overlayrepo".to_string(),
        database_path: "/repos/overlayrepo/.codesearch.db".to_string(),
        total_chunks: 0,
        total_files: 0,
        model: "minilm-l6-q".to_string(),
        lock_status: lock_status.to_string(),
        groups: vec![],
        error: None,
    };
    let snapshot = |lock_status: &str| StatusSnapshot {
        repos: vec![(
            "overlayrepo".to_string(),
            RepoStatusInfo {
                status: RepoStateLabel::Idle,
                changes: 0,
                last_tool_call: None,
                tool_call_count: 0,
                csharp_index: CSharpIndexStatus::None,
                csharp_error: None,
                typescript_index: CSharpIndexStatus::None,
                ..Default::default()
            },
        )],
        projects: vec![repo_info(lock_status)],
        projects_warnings: vec![],
        active_sessions: 0,
        cpu_percent: "0".to_string(),
        csharp_helper: false,
        ts_helper: false,
        rust_helper: false,
        python_helper: false,
        generated_at: std::time::Instant::now(),
    };

    // Indexing in progress: the lock column says why the counts are 0/0.
    state.status_snapshot.store(snapshot("indexing"));
    let overlay = build_info_overlay("overlayrepo", &state).expect("overlay");
    match overlay {
        crate::serve::tui_common::OverlayState::Info { lock, .. } => assert_eq!(
            lock, "indexing",
            "unopened store with an indexing lock must say so, got: {lock}"
        ),
        other => panic!("expected Info overlay, got {other:?}"),
    }

    // Available lock: the "—" placeholder stays.
    state.status_snapshot.store(snapshot("available"));
    let overlay = build_info_overlay("overlayrepo", &state).expect("overlay");
    match overlay {
        crate::serve::tui_common::OverlayState::Info { lock, .. } => assert_eq!(
            lock, "—",
            "an available lock must keep the placeholder, got: {lock}"
        ),
        other => panic!("expected Info overlay, got {other:?}"),
    }
}

/// A failed first build must KEEP the registration and release the marker:
/// the old rollback unregistered the alias and let self-cleanup delete the
/// DB dir — the vanishing-repo defect (a 202 was the operator's last
/// word). A registered half-built store heals via reindex.
#[test]
fn note_add_index_failure_keeps_the_repo_registered() {
    let (_tmp, repo_path, state) = state_with_repo("addfail");
    let alias = "addfail";
    // The add handler begins indexing before spawning the build task.
    assert!(state.begin_indexing(alias, IndexingOwner::Reindex));

    state.note_add_index_failure(
        alias,
        &repo_path,
        &anyhow::anyhow!("FTS commit failed: Access is denied. (os error 5)"),
    );

    assert!(
        state.config_snapshot().resolve(alias).is_some(),
        "the repo must stay registered after a failed first build"
    );
    assert!(
        state.begin_indexing(alias, IndexingOwner::Reindex),
        "the failed marker must be released so a retry can start immediately"
    );
}

/// The symbol-index status collector reads plain meta (never a helper):
/// stale without a current builder stamp, ready with one, degraded with
/// warnings — and a repo without entrypoints reads not-applicable instead
/// of blaming an absent index.
#[test]
#[serial]
fn symbol_index_status_reflects_the_on_disk_meta() {
    use crate::constants::{
        SCIP_INDEX_BUILDER_VERSION, SCIP_INDEX_BUILDER_VERSION_KEY, SCIP_REFS_COVERAGE_COMPLETE,
        SCIP_REFS_COVERAGE_KEY, SCIP_REFS_COVERAGE_LAZY,
    };

    let (_tmp, repo_path, state) = state_with_repo("syminfo");
    let db = repo_path.join(DB_DIR_NAME);
    let registry = state.symbol_registry();

    // No entrypoints at all: both languages are explicitly not-applicable.
    let statuses = crate::symbols::symbol_index_status(&registry, &repo_path, &db);
    assert!(
        statuses.iter().all(|s| s.not_applicable),
        "a repo without entrypoints must not blame an absent index: {statuses:?}"
    );

    // Applicable from here on: a solution file.
    std::fs::write(repo_path.join("test.sln"), b"Solution File").unwrap();

    // Key-format stamp only (no builder stamp): has_index accepts it, the
    // builder check reads stale — the inherited-index class.
    seed_scip_meta(&db, &[]);
    let csharp = crate::symbols::symbol_index_status(&registry, &repo_path, &db)
        .into_iter()
        .find(|s| s.language == "csharp")
        .expect("csharp status entry");
    assert_eq!(csharp.state, "stale", "{csharp:?}");

    // Current builder stamp without a refs_coverage stamp: still stale.
    seed_scip_meta(
        &db,
        &[(SCIP_INDEX_BUILDER_VERSION_KEY, SCIP_INDEX_BUILDER_VERSION)],
    );
    let csharp = crate::symbols::symbol_index_status(&registry, &repo_path, &db)
        .into_iter()
        .find(|s| s.language == "csharp")
        .expect("csharp status entry");
    assert_eq!(csharp.state, "stale", "{csharp:?}");

    // A rebuild by THIS binary (both stamps): ready.
    seed_scip_meta(
        &db,
        &[
            (SCIP_INDEX_BUILDER_VERSION_KEY, SCIP_INDEX_BUILDER_VERSION),
            (SCIP_REFS_COVERAGE_KEY, SCIP_REFS_COVERAGE_COMPLETE),
        ],
    );
    let csharp = crate::symbols::symbol_index_status(&registry, &repo_path, &db)
        .into_iter()
        .find(|s| s.language == "csharp")
        .expect("csharp status entry");
    assert_eq!(csharp.state, "ready", "{csharp:?}");
    assert!(!csharp.not_applicable);

    // A `lazy` coverage stamp marks an index built WITHOUT precomputed
    // references (the old filtered-run shape): stale, so the serve rebuilds
    // it once and the hours-long lazy pre-warm never recurs.
    seed_scip_meta(
        &db,
        &[
            (SCIP_INDEX_BUILDER_VERSION_KEY, SCIP_INDEX_BUILDER_VERSION),
            (SCIP_REFS_COVERAGE_KEY, SCIP_REFS_COVERAGE_LAZY),
        ],
    );
    let csharp = crate::symbols::symbol_index_status(&registry, &repo_path, &db)
        .into_iter()
        .find(|s| s.language == "csharp")
        .expect("csharp status entry");
    assert_eq!(csharp.state, "stale", "{csharp:?}");

    // Survived build failures in meta: degraded — serving but incomplete.
    // Coverage must be stamped (complete): without it the index reads stale
    // before the warnings check ever runs.
    seed_scip_meta(
        &db,
        &[
            (SCIP_INDEX_BUILDER_VERSION_KEY, SCIP_INDEX_BUILDER_VERSION),
            (SCIP_REFS_COVERAGE_KEY, SCIP_REFS_COVERAGE_COMPLETE),
            (
                crate::constants::SCIP_INDEX_WARNINGS_KEY,
                r#"["Broken.csproj: Msbuild failed when processing the file"]"#,
            ),
        ],
    );
    let csharp = crate::symbols::symbol_index_status(&registry, &repo_path, &db)
        .into_iter()
        .find(|s| s.language == "csharp")
        .expect("csharp status entry");
    assert_eq!(csharp.state, "degraded", "{csharp:?}");
}

/// The overlay's age renderer must turn the unknown-age sentinel into
/// words — a consumer must never read "18446744073709551615" as an age.
#[test]
fn human_age_seconds_renders_the_unknown_sentinel_as_words() {
    assert_eq!(crate::serve::tui::human_age_seconds(0), "0s");
    assert_eq!(crate::serve::tui::human_age_seconds(59), "59s");
    assert_eq!(crate::serve::tui::human_age_seconds(120), "2m");
    assert_eq!(crate::serve::tui::human_age_seconds(3 * 3600), "3h");
    assert_eq!(crate::serve::tui::human_age_seconds(72 * 3600), "3d");
    assert_eq!(
        crate::serve::tui::human_age_seconds(u64::MAX),
        "unknown age"
    );
}

/// `c` copies the warnings of an Info overlay — and nothing else: other
/// overlays ignore the key, Esc still dismisses everywhere.
#[test]
fn overlay_copy_key_only_fires_on_info_overlays() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let info = crate::serve::tui_common::OverlayState::Info {
        alias: "demo.app".to_string(),
        path: String::new(),
        chunks: 0,
        files: 0,
        max_chunk_id: 0,
        db_size_human: String::new(),
        model: String::new(),
        dims: 0,
        lock: "write".to_string(),
        index_age: String::new(),
        last_compact: "never".to_string(),
        symbol_warnings: vec!["w1".to_string()],
        symbol_index: Vec::new(),
        indexing_progress: None,
        copy_feedback: None,
    };
    let copy_key = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE);
    assert!(matches!(
        crate::serve::tui_common::handle_overlay_key(copy_key, &info),
        Some(crate::serve::tui_common::OverlayKeyAction::CopyWarnings)
    ));

    let doctor = crate::serve::tui_common::OverlayState::Doctor {
        alias: "x".to_string(),
        results: vec![],
    };
    assert!(
        crate::serve::tui_common::handle_overlay_key(copy_key, &doctor).is_none(),
        "'c' must not fire outside the Info overlay"
    );
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(
        crate::serve::tui_common::handle_overlay_key(esc, &doctor),
        Some(crate::serve::tui_common::OverlayKeyAction::Dismiss)
    ));
}

/// `b` boosts an Info overlay's repo — the all-cores rebuild override —
/// and nothing else: other overlays ignore the key, and the key next to
/// it stays unmapped (no accidental double-binding).
#[test]
fn overlay_boost_key_only_fires_on_info_overlays() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let info = crate::serve::tui_common::OverlayState::Info {
        alias: "demo.app".to_string(),
        path: String::new(),
        chunks: 0,
        files: 0,
        max_chunk_id: 0,
        db_size_human: String::new(),
        model: String::new(),
        dims: 0,
        lock: "write".to_string(),
        index_age: String::new(),
        last_compact: "never".to_string(),
        symbol_warnings: vec!["w1".to_string()],
        symbol_index: Vec::new(),
        indexing_progress: None,
        copy_feedback: None,
    };
    let boost_key = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE);
    assert!(matches!(
        crate::serve::tui_common::handle_overlay_key(boost_key, &info),
        Some(crate::serve::tui_common::OverlayKeyAction::BoostRebuild)
    ));

    let doctor = crate::serve::tui_common::OverlayState::Doctor {
        alias: "x".to_string(),
        results: vec![],
    };
    assert!(
        crate::serve::tui_common::handle_overlay_key(boost_key, &doctor).is_none(),
        "'b' must not fire outside the Info overlay"
    );
    let confirm = crate::serve::tui_common::OverlayState::ConfirmRemove {
        alias: "x".to_string(),
    };
    assert!(
        crate::serve::tui_common::handle_overlay_key(boost_key, &confirm).is_none(),
        "'b' must not confirm a removal"
    );
}

/// The [b] hint is contextual: it appears only while an index is running
/// (full or incremental) — the hot-switch moment — and stays away on an
/// idle repo, where a bare keypress would wipe-and-rebuild unadvertised.
/// Rendered through TestBackend so the footer title is asserted, not just
/// the key mapping.
#[test]
fn overlay_footer_shows_boost_hint_only_while_indexing() {
    use ratatui::backend::TestBackend;

    let base = || crate::serve::tui_common::OverlayState::Info {
        alias: "demo.app".to_string(),
        // Long enough that the content-driven modal width fits the footer
        // hint un-truncated — the assertion reads the full hint text.
        path: "P".repeat(60),
        chunks: 0,
        files: 0,
        max_chunk_id: 0,
        db_size_human: String::new(),
        model: String::new(),
        dims: 0,
        lock: "write".to_string(),
        index_age: String::new(),
        last_compact: "never".to_string(),
        symbol_warnings: vec![],
        symbol_index: Vec::new(),
        indexing_progress: None,
        copy_feedback: None,
    };

    let render = |overlay: &crate::serve::tui_common::OverlayState| {
        let mut terminal =
            ratatui::Terminal::new(TestBackend::new(110, 24)).expect("test terminal");
        terminal
            .draw(|f| {
                crate::serve::tui_common::render_overlay(f, f.area(), overlay);
            })
            .expect("overlay must render");
        let buf = terminal.backend().buffer();
        buf.content.iter().map(|c| c.symbol()).collect::<String>()
    };

    let idle_text = render(&base());
    assert!(
        !idle_text.contains("[b]oost"),
        "an idle repo must not advertise the boost key: {idle_text:?}"
    );
    assert!(
        idle_text.contains("[c] copy warnings"),
        "the always-valid hints must survive: {idle_text:?}"
    );

    let mut busy = base();
    if let crate::serve::tui_common::OverlayState::Info {
        indexing_progress, ..
    } = &mut busy
    {
        *indexing_progress = Some(crate::index::progress::IndexProgressSnapshot {
            phase: "embedding".to_string(),
            device: "CPU·boost".to_string(),
            files_done: 3,
            files_total: 10,
            chunks_done: 30,
            elapsed_secs: 5,
        });
    }
    let busy_text = render(&busy);
    assert!(
        busy_text.contains("embedding [CPU·boost] · 3/10 files (30%)"),
        "the live progress line must carry the device tag: {busy_text:?}"
    );
    assert!(
        busy_text.contains("[b]oost"),
        "a running index (full or incremental) must advertise the boost key: {busy_text:?}"
    );
}

/// The local Info overlay always exposes the four requested pipeline rows.
/// Idle repos get honest empty states; a live pass and SCIP statuses keep
/// their existing detail instead of collapsing back into one Indexing line.
#[test]
fn info_overlay_renders_all_four_pipeline_states() {
    use ratatui::backend::TestBackend;

    let base = || crate::serve::tui_common::OverlayState::Info {
        alias: "demo.app".to_string(),
        path: "P".repeat(60),
        chunks: 0,
        files: 0,
        max_chunk_id: 0,
        db_size_human: String::new(),
        model: String::new(),
        dims: 0,
        lock: "write".to_string(),
        index_age: String::new(),
        last_compact: "never".to_string(),
        symbol_warnings: vec![],
        symbol_index: Vec::new(),
        indexing_progress: None,
        copy_feedback: None,
    };
    let render = |overlay: &crate::serve::tui_common::OverlayState| {
        let mut terminal =
            ratatui::Terminal::new(TestBackend::new(140, 32)).expect("test terminal");
        terminal
            .draw(|f| {
                crate::serve::tui_common::render_overlay(f, f.area(), overlay);
            })
            .expect("overlay must render");
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>()
    };

    let idle_text = render(&base());
    for label in [
        "Scanning (fs):",
        "Embedding:",
        "Symbol index:",
        "Symbol embedding:",
    ] {
        assert!(idle_text.contains(label), "missing {label}: {idle_text:?}");
    }
    assert!(idle_text.contains("no SCIP status available"));
    assert!(idle_text.contains("n/a · SCIP stores symbols in LMDB, not vectors"));

    let mut busy = base();
    if let crate::serve::tui_common::OverlayState::Info {
        indexing_progress,
        symbol_index,
        ..
    } = &mut busy
    {
        *indexing_progress = Some(crate::index::progress::IndexProgressSnapshot {
            phase: "embedding".to_string(),
            device: "CPU·boost".to_string(),
            files_done: 3,
            files_total: 10,
            chunks_done: 30,
            elapsed_secs: 5,
        });
        *symbol_index = vec![
            codesearch_core::symbols::SymbolIndexStatus {
                language: "rust".to_string(),
                state: "ready".to_string(),
                age_seconds: 65,
                not_applicable: false,
            },
            codesearch_core::symbols::SymbolIndexStatus {
                language: "csharp".to_string(),
                state: "stale".to_string(),
                age_seconds: 120,
                not_applicable: false,
            },
        ];
    }
    let busy_text = render(&busy);
    assert!(busy_text.contains("done · 10 files"));
    assert!(busy_text.contains("embedding [CPU·boost] · 3/10 files (30%)"));
    assert!(busy_text.contains("rust: ready · 1m"), "{busy_text:?}");
    assert!(busy_text.contains("csharp: stale · 2m"));
}

/// The clipboard text is the full record: alias header naming the subject,
/// then every stored warning line verbatim.
#[test]
fn symbol_warnings_copy_text_heads_with_alias_and_carries_every_line() {
    let text = crate::serve::tui_common::symbol_warnings_copy_text(
        "acme-web",
        &["summary line".to_string(), "A.csproj: boom".to_string()],
    );
    assert!(text.starts_with("acme-web — symbol index warnings (2):"));
    assert!(text.contains("\nsummary line\nA.csproj: boom"));
}

/// An empty warnings list must report honestly instead of copying a bare
/// header — a silent "success" would read as copied content.
#[test]
fn apply_copy_warnings_reports_when_nothing_is_recorded() {
    let mut info = crate::serve::tui_common::OverlayState::Info {
        alias: "acme-web".to_string(),
        path: String::new(),
        chunks: 0,
        files: 0,
        max_chunk_id: 0,
        db_size_human: String::new(),
        model: String::new(),
        dims: 0,
        lock: "write".to_string(),
        index_age: String::new(),
        last_compact: "never".to_string(),
        symbol_warnings: vec![],
        symbol_index: Vec::new(),
        indexing_progress: None,
        copy_feedback: None,
    };
    crate::serve::tui_common::apply_copy_warnings(&mut info);
    match info {
        crate::serve::tui_common::OverlayState::Info { copy_feedback, .. } => {
            assert_eq!(
                copy_feedback.as_deref(),
                Some("no symbol warnings recorded")
            );
        }
        other => panic!("expected Info overlay, got {other:?}"),
    }
}

/// Both clipboard outcomes surface as the overlay's feedback line: success
/// confirms the copy, failure names the reason. The clipboard write is
/// injected so the test pins the feedback contract, not the OS clipboard.
#[test]
fn apply_copy_warnings_feedback_covers_success_and_failure() {
    fn info() -> crate::serve::tui_common::OverlayState {
        crate::serve::tui_common::OverlayState::Info {
            alias: "acme-web".to_string(),
            path: String::new(),
            chunks: 0,
            files: 0,
            max_chunk_id: 0,
            db_size_human: String::new(),
            model: String::new(),
            dims: 0,
            lock: "write".to_string(),
            index_age: String::new(),
            last_compact: "never".to_string(),
            symbol_warnings: vec!["summary".to_string()],
            symbol_index: Vec::new(),
            indexing_progress: None,
            copy_feedback: None,
        }
    }

    let mut overlay = info();
    let seen_text = std::cell::RefCell::new(String::new());
    crate::serve::tui_common::apply_copy_warnings_with(&mut overlay, |text| {
        *seen_text.borrow_mut() = text.to_string();
        Ok(())
    });
    match &overlay {
        crate::serve::tui_common::OverlayState::Info { copy_feedback, .. } => {
            assert_eq!(
                copy_feedback.as_deref(),
                Some("✓ symbol warnings copied to clipboard")
            );
        }
        other => panic!("expected Info overlay, got {other:?}"),
    }
    assert_eq!(
        seen_text.into_inner(),
        "acme-web — symbol index warnings (1):\nsummary"
    );

    let mut overlay = info();
    crate::serve::tui_common::apply_copy_warnings_with(&mut overlay, |_| {
        Err("powershell: not found".to_string())
    });
    match overlay {
        crate::serve::tui_common::OverlayState::Info { copy_feedback, .. } => {
            assert_eq!(
                copy_feedback.as_deref(),
                Some("copy failed: powershell: not found")
            );
        }
        other => panic!("expected Info overlay, got {other:?}"),
    }
}

/// Greedy word-wrap row estimate: words that do not fit start a new row, a
/// word longer than the row hard-splits, every line takes at least one row.
/// A char-based ceiling would undershoot the URL case (break lands just
/// before the row end) and clip the modal's last content row.
#[test]
fn estimate_wrapped_height_counts_multi_row_lines() {
    use ratatui::text::Line;
    let lines = vec![Line::raw("short"), Line::raw("x".repeat(120))];
    assert_eq!(
        crate::serve::tui_common::estimate_wrapped_height(&lines, 56),
        4
    );
    assert_eq!(
        crate::serve::tui_common::estimate_wrapped_height(&lines, 200),
        2
    );
    // Word wrap: "aaa" + "bbb" does not fit side by side in 5 columns.
    assert_eq!(
        crate::serve::tui_common::estimate_wrapped_height(&[Line::raw("aaa bbb")], 5),
        2
    );
    // Hard split: a 60-char URL word across 58 columns takes 2 rows on its
    // own even though ceil(60/58) would also say 2 — the pinned case is the
    // prose line that leaves the URL to start a fresh row.
    assert_eq!(
        crate::serve::tui_common::estimate_wrapped_height(
            &[Line::raw(
                "src index for source https://pkgs/nuget/v3/index.json"
            )],
            50
        ),
        2
    );
    // trim: false keeps the warning line's 4-space indent on the first row,
    // so an indent-width word that would fit on its own needs two rows.
    assert_eq!(
        crate::serve::tui_common::estimate_wrapped_height(
            &[Line::raw(format!("    {}", "a".repeat(58)))],
            58
        ),
        2
    );
    // A mid-line separator run is real columns: "a  b" fits exactly in 4,
    // wraps in 3.
    assert_eq!(
        crate::serve::tui_common::estimate_wrapped_height(&[Line::raw("a  b")], 4),
        1
    );
    assert_eq!(
        crate::serve::tui_common::estimate_wrapped_height(&[Line::raw("a  b")], 3),
        2
    );
}

/// Long warning lines must WRAP inside the modal, not clip at the border:
/// the tail of the failure text (the feed URL) stays readable, and the
/// key-hint footer survives on the border's bottom title.
#[test]
fn modal_wraps_long_warning_lines_instead_of_clipping() {
    use ratatui::backend::TestBackend;
    use ratatui::text::{Line, Span};
    use ratatui::Terminal;

    let warning = "Sample.Web.csproj: Unable to load the service index for source https://pkgs.example.com/private-feed/nuget/v3/index.json";
    let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
    terminal
        .draw(|f| {
            let lines = vec![Line::from(Span::raw(format!("    {warning}")))];
            crate::serve::tui_common::render_centered_modal_with_footer(
                f,
                f.area(),
                " acme-web — Index Info ",
                Some(" [Esc] close · [c] copy warnings "),
                lines,
                ratatui::style::Color::Cyan,
            );
        })
        .unwrap();

    let buffer = terminal.backend().buffer().clone();
    let mut rendered = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            rendered.push_str(buffer[(x, y)].symbol());
        }
        rendered.push('\n');
    }
    // Wrapping splits the text at arbitrary columns and the modal border
    // characters sit between the wrapped segments, so compare with all
    // whitespace and box-drawing characters stripped: every character of
    // the warning must be rendered somewhere in order — with clipping (the
    // old behaviour) the tail past the modal edge is simply gone.
    let flat: String = rendered
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '│' | '┌' | '┐' | '└' | '┘' | '─'))
        .collect();
    let want: String = warning.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        flat.contains(&want),
        "the full warning must wrap inside the modal, got:\n{rendered}"
    );
    assert!(
        rendered.contains("[c] copy warnings"),
        "the copy-hint footer must stay visible, got:\n{rendered}"
    );
}

/// Narrow-terminal decay guard for the repo table: the alias column must CAP
/// via middle-ellipsis (head+…+tail) instead of letting ratatui clip columns
/// from the left — the status column and the `| ` worktree indent must stay
/// visible next to a long alias.
#[test]
fn render_table_caps_long_alias_and_keeps_columns_on_narrow_terminal() {
    use ratatui::backend::TestBackend;
    use ratatui::widgets::TableState;
    use ratatui::Terminal;

    let long_alias = "very-long-alias-name-for-a-repository-x";
    let wt_alias = "wt-deploy-branch-20261023-suffix";
    let row = |alias: &str, note: Option<String>, indent: bool| crate::serve::tui_common::RepoRow {
        alias: alias.to_string(),
        display_name: None,
        status: "warm".to_string(),
        csharp_index: "none".to_string(),
        csharp_error: None,
        typescript_index: "none".to_string(),
        rust_index: "none".to_string(),
        python_index: "none".to_string(),
        changes: 0,
        tool_call_count: 0,
        last_tool_call: None,
        lock_mode: String::new(),
        path: String::new(),
        is_remote: false,
        activity_stale: false,
        family_note: note,
        indent,
        group_header: false,
    };
    let repos = vec![
        row(long_alias, Some("+ 1 worktree".to_string()), false),
        row(wt_alias, None, true),
    ];

    // Width 110: the fixed columns (note+status+changes+calls+tool+lock)
    // fit with room to spare, so the alias cap — not ratatui's constraint
    // squeeze — is what bounds the alias cell.
    let mut terminal = Terminal::new(TestBackend::new(110, 10)).unwrap();
    terminal
        .draw(|f| {
            let mut ts = TableState::default();
            crate::serve::tui_common::render_table(f, f.area(), &repos, &mut ts);
        })
        .unwrap();

    let buffer = terminal.backend().buffer().clone();
    let mut rendered = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            rendered.push_str(buffer[(x, y)].symbol());
        }
        rendered.push('\n');
    }

    // Middle-ellipsis, not a hard clip: the head region AND the tail of the
    // long alias both survive with "..." between them (a right-clip would
    // lose the tail, the original left-clip decay lost everything).
    assert!(
        rendered.contains("very-long") && rendered.contains("repository-x"),
        "the long alias must render middle-ellipsised (head and tail kept), got:\n{rendered}"
    );
    assert!(
        rendered.contains("..."),
        "the ellipsis marker must be present, got:\n{rendered}"
    );
    // The worktree row keeps its tree indent.
    assert!(
        rendered.contains("| "),
        "worktree rows must carry the | indent, got:\n{rendered}"
    );
    // The status column must still render — the original decay clipped
    // every column from the left.
    assert!(
        rendered.contains("warm"),
        "the status column must survive next to a long alias, got:\n{rendered}"
    );
}

/// The composed surfaces must render what the unit tests pin in isolation:
/// a row with live TS/Rust statuses shows the emoji (Rust) and text tags
/// (TS) in the alias column — the width budget must fit them, not clip —
/// and the footer's language segments switch between the emoji (icon mode)
/// and the text tags (ascii mode); TS and C# are text tags in both.
#[test]
#[serial]
fn render_table_and_footer_compose_the_language_icons() {
    use ratatui::backend::TestBackend;
    use ratatui::widgets::TableState;
    use ratatui::Terminal;

    let row = |alias: &str, ts: &str, rs: &str| crate::serve::tui_common::RepoRow {
        alias: alias.to_string(),
        display_name: None,
        status: "warm".to_string(),
        csharp_index: "none".to_string(),
        csharp_error: None,
        typescript_index: ts.to_string(),
        rust_index: rs.to_string(),
        python_index: "none".to_string(),
        changes: 0,
        tool_call_count: 0,
        last_tool_call: None,
        lock_mode: String::new(),
        path: String::new(),
        is_remote: false,
        activity_stale: false,
        family_note: None,
        indent: false,
        group_header: false,
    };
    let repos = vec![row("app", "ready", "ready")];

    let draw = |render: &dyn Fn(&mut ratatui::Frame)| {
        let mut terminal = Terminal::new(TestBackend::new(110, 10)).unwrap();
        terminal.draw(render).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut rendered = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                rendered.push_str(buffer[(x, y)].symbol());
            }
            rendered.push('\n');
        }
        rendered
    };

    // Icon mode (the default): the emoji reach the alias column and the
    // footer segments.
    let _icons = codesearch_core::testing::EnvRestore::set(&[(
        codesearch_core::constants::TUI_ASCII_ICONS_ENV,
        "0",
    )]);
    let table = draw(&|f| {
        let mut ts = TableState::default();
        crate::serve::tui_common::render_table(f, f.area(), &repos, &mut ts);
    });
    assert!(
        table.contains('\u{1f980}') && table.contains(" TS·"),
        "Rust crab must render in the alias column and TS keeps its text tag, got:\n{table}"
    );
    let footer = draw(&|f| {
        crate::serve::tui_common::render_footer(
            f,
            f.area(),
            &repos,
            &TableState::default(),
            0,
            "  5%",
            true,
            true,
            true,
            true,
            None,
        );
    });
    assert!(
        footer.contains('\u{1f980}')
            && footer.contains('\u{1f40d}')
            && footer.contains("TS │ "),
        "the footer segments must carry the emoji (RS/PY) and the TS text tag in icon mode, got:\n{footer}"
    );

    // Ascii mode: the text tags everywhere.
    let _ascii = codesearch_core::testing::EnvRestore::set(&[(
        codesearch_core::constants::TUI_ASCII_ICONS_ENV,
        "1",
    )]);
    let footer = draw(&|f| {
        crate::serve::tui_common::render_footer(
            f,
            f.area(),
            &repos,
            &TableState::default(),
            0,
            "  5%",
            true,
            true,
            true,
            true,
            None,
        );
    });
    assert!(
        footer.contains("TS │ ") && footer.contains("RS │ "),
        "the footer segments must fall back to text tags, got:\n{footer}"
    );
    let table = draw(&|f| {
        let mut ts = TableState::default();
        crate::serve::tui_common::render_table(f, f.area(), &repos, &mut ts);
    });
    assert!(
        table.contains(" TS·") && !table.contains('\u{1f980}'),
        "ascii mode must render text tags in the alias column, got:\n{table}"
    );
}

/// The serve-mode find_impact self-heal spawn must reach
/// `trigger_symbol_rebuild` for a registered, applicable repo: after the
/// warned empty answer, the C# status eventually flips to Error (dummy
/// helper) in the serve state the heal captured.
#[tokio::test]
#[serial]
async fn find_impact_self_heal_runs_the_rebuild_in_serve_mode() {
    let helper_root = tempfile::tempdir().unwrap();
    let _env = dummy_csharp_helper(helper_root.path());

    let (_tmp, repo_path, bare) = state_with_repo("healrepo");
    std::fs::write(
        repo_path.join("test.sln"),
        b"Microsoft Visual Studio Solution File",
    )
    .unwrap();
    // The routing layer requires an existing index dir before it will open
    // the repo (seed like the find_impact fixtures do).
    let db = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db).unwrap();
    std::fs::write(
        db.join("metadata.json"),
        r#"{"schema_version":1,"dimensions":2,"model_short_name":"minilm-l6-q"}"#,
    )
    .unwrap();
    let state = std::sync::Arc::new(bare);

    let request = crate::mcp::types::FindImpactRequest {
        symbol_name: Some("ResolveLinkedActivityAsync".to_string()),
        file: None,
        line: None,
        symbol_key: None,
        language: Some("csharp".to_string()),
        project: Some("healrepo".to_string()),
        group: None,
        cwd: None,
    };
    // The REST mirror builds its own serve-mode service from the state —
    // the same path the MCP tool takes for a project-scoped query.
    let v = crate::serve::rest_mirrors::rest_find_impact_handler(
        axum::extract::State(state.clone()),
        axum::Json(request),
    )
    .await
    .expect("rest mirror result")
    .0;
    let out = v.to_string();
    assert!(
        v["warnings"]
            .as_array()
            .is_some_and(|w| !w.is_empty() && w[0].as_str().is_some_and(|s| s.contains("UNKNOWN"))),
        "the never-built index answer must carry the UNKNOWN warning, got: {out}"
    );

    // The detached heal task runs the rebuild (dummy helper → Error).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if state
            .csharp_index_status
            .get("healrepo")
            .map(|e| *e.value())
            == Some(CSharpIndexStatus::Error)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the self-heal never flipped the C# status — spawn branch not wired"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

// ── Rebuild gate: builder-version stamp + degraded retry ─────────────────

/// Seeds the SCIP meta for `db` exactly like `rebuild` stamps it (rebuild
/// timestamp + key format), plus the caller's extra key/values — so gate
/// tests can shape a fresh, stale or degraded index without the helper.
fn seed_scip_meta(db: &std::path::Path, extra: &[(&str, &str)]) {
    let env = crate::symbols::get_shared_scip_env(db).unwrap();
    let meta = crate::lmdb_registry::open_named_db::<heed::types::Str, heed::types::Str>(
        &env,
        crate::constants::SCIP_META_DB_NAME,
    )
    .unwrap()
    .unwrap();
    let mut wtxn = env.write_txn().unwrap();
    meta.put(&mut wtxn, crate::constants::SCIP_REBUILD_TIMESTAMP_KEY, "0")
        .unwrap();
    meta.put(
        &mut wtxn,
        crate::constants::SCIP_KEY_FORMAT_KEY,
        crate::constants::SCIP_KEY_FORMAT,
    )
    .unwrap();
    for (key, value) in extra {
        meta.put(&mut wtxn, *key, *value).unwrap();
    }
    wtxn.commit().unwrap();
}

/// Shared arrangement: applicable repo (`.sln`), dummy helper, seeded SCIP
/// meta, config timestamps showing a fresh build (last_scip ≥ last_changed)
/// so ONLY the builder-version / degraded-retry checks can move the gate.
/// The helper-env guard and both tempdirs are returned so they outlive the
/// fixture.
#[allow(clippy::type_complexity)]
fn gate_fixture(
    alias: &str,
    meta_extra: &[(&str, &str)],
) -> (
    crate::testing::EnvRestore,
    tempfile::TempDir,
    tempfile::TempDir,
    std::path::PathBuf,
    std::sync::Arc<ServeState>,
) {
    let helper_root = tempfile::tempdir().unwrap();
    let env_guard = dummy_csharp_helper(helper_root.path());
    let (tmp, repo_path, bare) = state_with_repo(alias);
    std::fs::write(repo_path.join("test.sln"), b"Solution File").unwrap();
    let db = repo_path.join(DB_DIR_NAME);
    seed_scip_meta(&db, meta_extra);
    let state = std::sync::Arc::new(bare);
    let now = ServeState::now_unix_secs();
    {
        let mut cfg = state.config.write().unwrap();
        cfg.touch_last_changed(alias, now - 100);
        cfg.touch_last_scip(alias, now);
    }
    (env_guard, helper_root, tmp, repo_path, state)
}

/// An index this binary never produced (no builder stamp — anything built
/// before the stamp existed) must read as stale: a deployed binary rebuilds
/// the indexes it inherited itself at startup, never waits for a manual
/// command. This is the DRM-24427_Versioning defect class.
#[test]
#[serial]
fn evaluate_rebuilds_an_index_from_an_older_binary() {
    let (_env, _h, _tmp, repo_path, state) = gate_fixture("oldbinary", &[]);

    assert_eq!(
        state.evaluate_symbol_rebuild(
            "csharp",
            "oldbinary",
            &repo_path,
            &repo_path.join(DB_DIR_NAME)
        ),
        RebuildDecision::ChangedSinceLastBuild,
        "absent builder stamp must read as stale"
    );
}

/// Meta a rebuild by this binary writes: builder stamp plus coverage stamp.
const CURRENT_BUILD_META: &[(&str, &str)] = &[
    (
        crate::constants::SCIP_INDEX_BUILDER_VERSION_KEY,
        crate::constants::SCIP_INDEX_BUILDER_VERSION,
    ),
    (
        crate::constants::SCIP_REFS_COVERAGE_KEY,
        crate::constants::SCIP_REFS_COVERAGE_COMPLETE,
    ),
];

/// An index with this binary's builder stamp but no `refs_coverage` stamp
/// predates precomputed references and must rebuild once.
#[test]
#[serial]
fn evaluate_rebuilds_an_index_without_a_coverage_stamp() {
    let (_env, _h, _tmp, repo_path, state) = gate_fixture(
        "nocoverage",
        &[(
            crate::constants::SCIP_INDEX_BUILDER_VERSION_KEY,
            crate::constants::SCIP_INDEX_BUILDER_VERSION,
        )],
    );

    assert_eq!(
        state.evaluate_symbol_rebuild(
            "csharp",
            "nocoverage",
            &repo_path,
            &repo_path.join(DB_DIR_NAME)
        ),
        RebuildDecision::ChangedSinceLastBuild,
        "absent coverage stamp must read as stale"
    );
}

/// A degraded index (warnings in meta, current builder version) rebuilds
/// exactly once per serve process: the second evaluation is Fresh (no loop
/// while the environment stays broken); a fresh process gets a fresh set.
#[test]
#[serial]
fn evaluate_retries_a_degraded_index_once_per_process() {
    let (_env, _h, _tmp, repo_path, state) = gate_fixture("degraded", CURRENT_BUILD_META);
    let db = repo_path.join(DB_DIR_NAME);
    // Re-seed WITH warnings (the fixture seeded only the version stamp).
    seed_scip_meta(
        &db,
        &[(
            crate::constants::SCIP_INDEX_WARNINGS_KEY,
            r#"["Broken.csproj: Msbuild failed when processing the file"]"#,
        )],
    );

    assert_eq!(
        state.evaluate_symbol_rebuild("csharp", "degraded", &repo_path, &db),
        RebuildDecision::ChangedSinceLastBuild,
        "a degraded index must get its one automatic retry"
    );
    assert_eq!(
        state.evaluate_symbol_rebuild("csharp", "degraded", &repo_path, &db),
        RebuildDecision::Fresh,
        "the retry must not loop within one serve process"
    );
}

/// A clean index with the current builder stamp and fresh timestamps stays
/// Fresh — the gate must not churn indexes that are actually fine.
#[test]
#[serial]
fn evaluate_stays_fresh_when_index_is_current_and_clean() {
    let (_env, _h, _tmp, repo_path, state) = gate_fixture("cleanidx", CURRENT_BUILD_META);

    assert_eq!(
        state.evaluate_symbol_rebuild(
            "csharp",
            "cleanidx",
            &repo_path,
            &repo_path.join(DB_DIR_NAME)
        ),
        RebuildDecision::Fresh,
        "current + clean + fresh timestamps must not rebuild"
    );
    assert!(
        !state.degraded_rebuild_attempted.contains("cleanidx"),
        "a clean index must not consume the degraded retry"
    );
}

// ---------------------------------------------------------------------------
// Queue-backlog regressions: tracked index tasks, stale-marker liveness,
// deferred DB cleanup.
// ---------------------------------------------------------------------------

/// Age `alias`'s Reindex marker past the stale threshold.
fn aged_marker(state: &ServeState, alias: &str) {
    state
        .active_reindexes
        .entry(alias.to_string())
        .or_default()
        .insert(
            IndexingOwner::Reindex,
            Instant::now() - Duration::from_secs(MAX_INDEXING_SECS * 2),
        );
}

/// A handle whose task has already completed (the handle is kept, not awaited).
async fn finished_handle() -> tokio::task::JoinHandle<()> {
    let handle = tokio::spawn(async {});
    while !handle.is_finished() {
        tokio::task::yield_now().await;
    }
    handle
}

fn tracked_task(handle: tokio::task::JoinHandle<()>, db_path: std::path::PathBuf) -> IndexTask {
    IndexTask {
        handle,
        token: CancellationToken::new(),
        db_path,
        started_at: Instant::now(),
    }
}

#[tokio::test]
#[serial]
async fn stale_marker_with_live_task_is_renewed_not_cancelled() {
    // Regression: a reindex task queued behind the process-wide job gate can
    // outlive MAX_INDEXING_SECS without being a leak. Evicting its marker and
    // cancelling the task cancels healthy queued work whenever a backlog
    // outlives the threshold.
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let alias = "live-task-repo";
    let handle = tokio::spawn(async { std::future::pending::<()>().await });
    let token = CancellationToken::new();
    state.index_tasks.insert(
        alias.to_string(),
        IndexTask {
            handle,
            token: token.clone(),
            db_path: std::path::PathBuf::from("/nonexistent-db"),
            started_at: Instant::now(),
        },
    );

    aged_marker(&state, alias);
    assert!(
        !state.begin_indexing(alias, IndexingOwner::Reindex),
        "a live task must block a second run even with a stale marker"
    );

    // A stale marker owned by another flow (Watcher) carries no liveness
    // evidence of its own and must still be evicted, even while the index
    // task lives.
    state
        .active_reindexes
        .entry(alias.to_string())
        .or_default()
        .insert(
            IndexingOwner::Watcher,
            Instant::now() - Duration::from_secs(MAX_INDEXING_SECS * 2),
        );
    aged_marker(&state, alias);
    assert!(
        state.is_indexing(alias),
        "a live task must keep reporting indexing"
    );
    assert!(
        state
            .active_reindexes
            .get(alias)
            .is_some_and(|owners| !owners.contains_key(&IndexingOwner::Watcher)),
        "a stale non-Reindex marker must still be evicted"
    );
    assert!(
        !token.is_cancelled(),
        "the marker check must never cancel a live task"
    );
    let renewed = state
        .active_reindexes
        .get(alias)
        .and_then(|owners| owners.get(&IndexingOwner::Reindex).copied())
        .expect("the marker must survive the check");
    assert!(
        Instant::now().duration_since(renewed) < Duration::from_secs(5),
        "a live marker must be renewed, not evicted"
    );

    {
        let entry = state.index_tasks.get(alias);
        if let Some(entry) = entry {
            entry.value().handle.abort();
        }
    }
}

#[tokio::test]
#[serial]
async fn stale_marker_without_live_task_is_evicted_and_entry_reaped() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let alias = "dead-task-repo";
    let handle = finished_handle().await;
    state.index_tasks.insert(
        alias.to_string(),
        tracked_task(handle, std::path::PathBuf::from("/nonexistent-db")),
    );
    aged_marker(&state, alias);

    assert!(
        !state.is_indexing(alias),
        "with no live task the stale marker must be evicted"
    );
    assert!(
        !state.index_tasks.contains_key(alias),
        "the finished entry must be reaped"
    );
    assert!(
        !state.active_reindexes.contains_key(alias),
        "the evicted marker must be cleaned up"
    );
}

#[tokio::test]
#[serial]
async fn sweeper_reaps_finished_unregistered_task_and_cleans_db() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("gone-repo").join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(db_path.join("metadata.json"), b"{}").unwrap();

    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let handle = finished_handle().await;
    state.index_tasks.insert(
        "gone-repo".to_string(),
        tracked_task(handle, db_path.clone()),
    );
    state
        .active_reindexes
        .entry("gone-repo".to_string())
        .or_default()
        .insert(IndexingOwner::Reindex, Instant::now());

    state.sweep_index_tasks();

    assert!(!state.index_tasks.contains_key("gone-repo"));
    assert!(!db_path.exists(), "the orphaned DB dir must be deleted");
    assert!(!state.active_reindexes.contains_key("gone-repo"));
}

#[tokio::test]
#[serial]
async fn await_index_task_timeout_keeps_task_tracked() {
    // Regression: the old code removed the entry before waiting and dropped
    // the handle on timeout, making the detached task invisible while it held
    // its stores and the job permit.
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let alias = "parked-task";
    let token = CancellationToken::new();
    let handle = tokio::spawn(async { std::future::pending::<()>().await });
    state.index_tasks.insert(
        alias.to_string(),
        IndexTask {
            handle,
            token: token.clone(),
            db_path: std::path::PathBuf::from("/nonexistent-db"),
            started_at: Instant::now(),
        },
    );

    let exited = state
        .await_index_task_with_budget(alias, Duration::from_millis(50))
        .await;
    assert!(!exited, "a parked task cannot exit within the budget");
    assert!(
        state.index_tasks.contains_key(alias),
        "the task must stay tracked — never invisible"
    );
    assert!(token.is_cancelled(), "cancellation must still be signalled");

    {
        let entry = state.index_tasks.get(alias);
        if let Some(entry) = entry {
            entry.value().handle.abort();
        }
    }
}

#[tokio::test]
#[serial]
async fn await_index_task_returns_true_when_task_exits() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let handle = tokio::spawn(async {});
    state.index_tasks.insert(
        "quick-task".to_string(),
        tracked_task(handle, std::path::PathBuf::from("/nonexistent-db")),
    );
    assert!(
        state
            .await_index_task_with_budget("quick-task", Duration::from_secs(5))
            .await
    );
    assert!(!state.index_tasks.contains_key("quick-task"));
}

#[tokio::test]
#[serial]
async fn remove_repo_defers_db_delete_while_index_task_is_still_running() {
    // Regression: deleting the DB dir under a live (uninterruptible) index
    // task is what can wedge a hub — the task never reaches a cancellation
    // point and keeps its stores and the job permit for the process lifetime.
    let (_tmp, repo_path, state) = state_with_repo("slowrepo");
    let db_path = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(db_path.join("data.mdb"), "fake").unwrap();

    // A task that ignores cancellation entirely, like a parked build.
    let token = CancellationToken::new();
    let handle = tokio::spawn(async { std::future::pending::<()>().await });
    state.index_tasks.insert(
        "slowrepo".to_string(),
        IndexTask {
            handle,
            token,
            db_path: db_path.clone(),
            started_at: Instant::now(),
        },
    );

    let state = Arc::new(state);
    let outcome = state
        .remove_repo_with_budget("slowrepo", Duration::from_millis(100), false)
        .await
        .expect("remove_repo should succeed");

    assert!(
        !outcome.db_deleted,
        "the DB dir must NOT be deleted out from under a live task"
    );
    assert!(db_path.exists(), "the dir stays until the task exits");
    assert!(
        state.index_tasks.contains_key("slowrepo"),
        "the running task must stay tracked for the sweeper"
    );

    // Simulate the task finally exiting (aborted here; a real one would run
    // its post-build guard): the sweeper is the backstop that reaps the entry
    // and deletes the orphaned dir.
    if let Some(entry) = state.index_tasks.get("slowrepo") {
        entry.value().handle.abort();
    }
    loop {
        let finished = state
            .index_tasks
            .get("slowrepo")
            .is_some_and(|entry| entry.value().handle.is_finished());
        if finished {
            break;
        }
        tokio::task::yield_now().await;
    }
    state.sweep_index_tasks();

    assert!(!state.index_tasks.contains_key("slowrepo"));
    assert!(
        !db_path.exists(),
        "the sweeper must clean the orphaned DB dir"
    );
}

#[tokio::test]
#[serial]
async fn sweeper_reasserts_cancellation_for_a_removed_live_task() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let token = CancellationToken::new();
    let handle = tokio::spawn(async { std::future::pending::<()>().await });
    state.index_tasks.insert(
        "removed-repo".to_string(),
        IndexTask {
            handle,
            token: token.clone(),
            db_path: std::path::PathBuf::from("/nonexistent-db"),
            started_at: Instant::now(),
        },
    );

    state.sweep_index_tasks();

    assert!(
        token.is_cancelled(),
        "a removed repo's live task must have cancellation re-asserted"
    );
    assert!(
        state.index_tasks.contains_key("removed-repo"),
        "a live task must stay tracked until it exits"
    );

    {
        let entry = state.index_tasks.get("removed-repo");
        if let Some(entry) = entry {
            entry.value().handle.abort();
        }
    }
}

// === Group fan-out chunk-id collision (misattribution) =================
//
// Chunk ids are per-repo counters, so every repo in a group holds chunk id 0.
// The group tools used to resolve a bare id by probing every store and taking
// the first answer — the alphabetically-first repo won the hit, the true
// definition was filtered out as "wrong kind", and unrelated content rode the
// stolen score. These fixtures seed BOTH repos' only chunk at id 0 so any
// resolution that ignores the origin repo fails deterministically.

/// Seed `<root>/.codesearch.db` with one chunk (id 0) whose content mentions
/// the search term, then release the writer handle so ServeState can open it.
async fn seed_collision_repo(
    root: &std::path::Path,
    rel_path: &str,
    kind: crate::chunker::ChunkKind,
    signature: Option<&str>,
    content: &str,
) {
    let db_path = root.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(
        db_path.join("metadata.json"),
        r#"{"schema_version":1,"dimensions":2,"model_short_name":"minilm-l6-q"}"#,
    )
    .unwrap();
    let stores = crate::index::SharedStores::new(&db_path, 2).expect("shared stores");
    {
        let mut vs = stores.vector_store.write().await;
        let mut chunk =
            crate::chunker::Chunk::new(content.to_string(), 1, 4, kind, rel_path.to_string());
        chunk.signature = signature.map(str::to_string);
        vs.insert_chunks(vec![crate::embed::EmbeddedChunk::new(
            chunk,
            vec![0.25, 0.75],
        )])
        .expect("insert chunk");
        vs.build_index().expect("build index");
    }
    {
        let mut fts = stores.fts_store.write().await;
        // The transient Windows segment race (is_transient_fts_commit_error)
        // discards the writer, so retrying the commit alone would commit
        // nothing: the doc must be re-added. Same redrive shape as the
        // production paths (retry_on_transient_fts), fixture-sized backoffs.
        const BACKOFFS_MS: [u64; 3] = [100, 500, 2000];
        let mut pass = || {
            fts.add_chunk(0, content, rel_path, signature, &format!("{:?}", kind))
                .and_then(|_| fts.commit())
        };
        let mut result = pass();
        for backoff_ms in BACKOFFS_MS {
            match &result {
                Err(e)
                    if crate::fts::FtsStore::is_transient_fts_commit_error(&format!("{e:#}")) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                    result = pass();
                }
                _ => break,
            }
        }
        result.expect("fts doc + commit");
    }
    drop(stores);
}

/// Two-repo uvz-shaped fixture where both repos hold exactly one chunk at the
/// SAME id 0: `accounting-operations` (alphabetically first — the thief before
/// the fix) has a prose comment mentioning the symbol, `bankruptcy` holds the
/// real Java interface definition.
async fn colliding_group_fixture() -> (tempfile::TempDir, crate::mcp::CodesearchService) {
    let (tmp, _state, service) = colliding_group_fixture_with_state().await;
    (tmp, service)
}

/// Same fixture, keeping the `ServeState` handle so tests can reach the very
/// `SharedStores` instances routing opens (`get_opened_stores`) and hold
/// their vector write guards — a fresh `SharedStores::new` would build other
/// RwLocks and the held guard would gate nothing.
async fn colliding_group_fixture_with_state() -> (
    tempfile::TempDir,
    std::sync::Arc<ServeState>,
    crate::mcp::CodesearchService,
) {
    let tmp = tempfile::tempdir().unwrap();
    let root_a = tmp.path().join("accounting-operations");
    let root_b = tmp.path().join("bankruptcy");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();

    seed_collision_repo(
        &root_a,
        "src/hooks/useBankruptcyFolder.ts",
        crate::chunker::ChunkKind::Comment,
        None,
        "// TODO migrate this hook to BankruptcyFolderService from the bankruptcy service",
    )
    .await;
    seed_collision_repo(
        &root_b,
        "src/main/java/ru/sberbank/bankruptcy/BankruptcyFolderService.java",
        crate::chunker::ChunkKind::Interface,
        Some("public interface BankruptcyFolderService"),
        "public interface BankruptcyFolderService { BankruptcyFolder folderFor(String inn); }",
    )
    .await;

    let mut config = ReposConfig::default();
    config
        .register_with_alias(root_a.clone(), Some("accounting-operations".to_string()))
        .unwrap();
    config
        .register_with_alias(root_b.clone(), Some("bankruptcy".to_string()))
        .unwrap();
    config.groups.insert(
        "uvz".to_string(),
        vec![
            "accounting-operations".to_string(),
            "bankruptcy".to_string(),
        ],
    );
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file)));
    let service = crate::mcp::CodesearchService::new_for_serve(state.clone()).unwrap();
    (tmp, state, service)
}

fn tool_text(res: &rmcp::model::CallToolResult) -> String {
    match res.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    }
}

#[tokio::test]
async fn group_find_definition_attributes_hit_to_origin_repo_on_id_collision() {
    use rmcp::handler::server::wrapper::Parameters;

    let (_tmp, service) = colliding_group_fixture().await;

    let request = crate::mcp::types::FindRequest {
        kind: Some("definition".to_string()),
        symbol: "BankruptcyFolderService".to_string(),
        definition_kind: None,
        limit: Some(10),
        project: None,
        group: Some("uvz".to_string()),
        cwd: None,
    };
    let res = service
        .find(Parameters(request))
        .await
        .expect("group find must succeed");
    let text = tool_text(&res);

    // Before the fix this was the empty-result arm ("No definition found"):
    // both hits resolved in accounting-operations' comment chunk, failed the
    // DEFINITION_KINDS filter, and the true interface never surfaced.
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));
    let items = parsed
        .as_array()
        .unwrap_or_else(|| panic!("expected a bare result array, got: {text}"));
    assert_eq!(
        items.len(),
        1,
        "exactly the interface definition, got: {text}"
    );
    assert_eq!(
        items[0]["path"],
        "bankruptcy/src/main/java/ru/sberbank/bankruptcy/BankruptcyFolderService.java",
        "the hit must carry its origin repo's alias prefix: {text}"
    );
    assert_eq!(items[0]["kind"], "Interface", "got: {text}");
    assert_eq!(
        items[0]["line"], 1,
        "responses must emit 1-based editor lines (the interface sits on editor line 1): {text}"
    );
}

/// Group-scoped get_chunk must read surrounding lines from the OWNING repo's
/// root. Stored chunk paths are project-relative, and the old context read
/// joined them onto the serve process's own project_path after alias
/// prefixing — a path that never exists — so every group answer came back
/// with the "source file not readable" note and zero context. Here chunk id 5
/// lives only in accounting-operations (bankruptcy holds just id 0), so the
/// smart-candidate detection routes to the unique owner.
#[tokio::test]
async fn group_get_chunk_resolves_context_against_the_owning_repo_root() {
    use rmcp::handler::server::wrapper::Parameters;

    let tmp = tempfile::tempdir().unwrap();
    let root_a = tmp.path().join("accounting-operations");
    let root_b = tmp.path().join("bankruptcy");
    std::fs::create_dir_all(root_a.join("src/service")).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();

    // The real source file the context read has to find.
    std::fs::write(
        root_a.join("src/service/TargetService.java"),
        "line one\nline two\nTARGET LINE THREE\nTARGET LINE FOUR\nTARGET LINE FIVE\nline six\nline seven\nline eight\n",
    )
    .unwrap();

    // Repo A: five filler chunks (ids 0..=4) then the target at id 5,
    // spanning editor lines [3, 5] of the file above (chunk lines are
    // 1-based — the same convention the real chunker emits).
    let db_a = root_a.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_a).unwrap();
    std::fs::write(
        db_a.join("metadata.json"),
        r#"{"schema_version":1,"dimensions":2,"model_short_name":"minilm-l6-q"}"#,
    )
    .unwrap();
    let stores = crate::index::SharedStores::new(&db_a, 2).expect("shared stores");
    {
        let mut vs = stores.vector_store.write().await;
        for i in 0..5u32 {
            vs.insert_chunks(vec![crate::embed::EmbeddedChunk::new(
                crate::chunker::Chunk::new(
                    format!("filler {i}"),
                    0,
                    0,
                    crate::chunker::ChunkKind::Comment,
                    "src/Filler.java".to_string(),
                ),
                vec![0.25, 0.75],
            )])
            .expect("insert filler");
        }
        let mut target = crate::chunker::Chunk::new(
            "TARGET LINE THREE\nTARGET LINE FOUR\nTARGET LINE FIVE".to_string(),
            3,
            5,
            crate::chunker::ChunkKind::Function,
            "src/service/TargetService.java".to_string(),
        );
        target.signature = Some("fn target()".to_string());
        vs.insert_chunks(vec![crate::embed::EmbeddedChunk::new(
            target,
            vec![0.5, 0.5],
        )])
        .expect("insert target");
        vs.build_index().expect("build index");
    }
    {
        let mut fts = stores.fts_store.write().await;
        fts.add_chunk(
            5,
            "target",
            "src/service/TargetService.java",
            Some("fn target()"),
            "Function",
        )
        .expect("fts doc");
        fts.commit().expect("fts commit");
    }
    drop(stores);

    // Repo B holds only id 0, so chunk id 5 is unique to repo A.
    seed_collision_repo(
        &root_b,
        "src/B.java",
        crate::chunker::ChunkKind::Comment,
        None,
        "// b",
    )
    .await;

    let mut config = ReposConfig::default();
    config
        .register_with_alias(root_a.clone(), Some("accounting-operations".to_string()))
        .unwrap();
    config
        .register_with_alias(root_b.clone(), Some("bankruptcy".to_string()))
        .unwrap();
    config.groups.insert(
        "uvz".to_string(),
        vec![
            "accounting-operations".to_string(),
            "bankruptcy".to_string(),
        ],
    );
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file)));
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    let req = crate::mcp::types::GetChunkRequest {
        chunk_id: 5,
        chunk_ref: None,
        context_lines: Some(2),
        project: None,
        group: Some("uvz".to_string()),
        cwd: None,
    };
    let res = service
        .get_chunk(Parameters(req))
        .await
        .expect("group get_chunk must succeed");
    let text = tool_text(&res);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));

    assert_eq!(
        parsed["path"], "accounting-operations/src/service/TargetService.java",
        "got: {text}"
    );
    assert_eq!(
        parsed["context_before"], "line one\nline two",
        "context above must come from the owning repo's real file: {text}"
    );
    assert_eq!(
        parsed["context_after"], "line six\nline seven",
        "context below must come from the owning repo's real file: {text}"
    );
    assert!(
        parsed.get("note").is_none(),
        "the context read resolved — no fallback note expected, got: {text}"
    );
}

/// End-to-end line-convention tie: a chunk produced by the REAL chunker
/// (1-based editor lines) must come back through get_chunk with that same
/// line — no emit boundary may re-convert it. The PR #308 merge paired
/// develop's 1-based chunker with the PR's +1 emits and every response
/// reported line N as N+1; the two green-but-contradictory halves (the
/// chunker's own test vs response fixtures hand-building 0-based chunks)
/// could not see it. This test ties producer to emitter so they cannot
/// drift apart again.
#[tokio::test]
async fn get_chunk_reports_the_real_chunker_editor_line_unchanged() {
    use rmcp::handler::server::wrapper::Parameters;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("solo");
    std::fs::create_dir_all(&root).unwrap();
    let source = "// line one\n// line two\nfn target_fn() {\n    let _ = 1;\n}\n";
    std::fs::write(root.join("lib.rs"), source).unwrap();

    // Real chunker: whatever editor line it says the fn starts on is the
    // truth the response must repeat (its 1-based-ness is pinned by the
    // chunker's own tests).
    let mut chunker = crate::chunker::SemanticChunker::new(100, 4000, 2);
    let chunks = chunker
        .chunk_semantic(
            crate::file::Language::Rust,
            std::path::Path::new("lib.rs"),
            source,
        )
        .expect("real chunker must parse the source");
    let target = chunks
        .iter()
        .find(|c| c.content.contains("fn target_fn"))
        .expect("the fn must be chunked");
    let true_line = target.start_line;
    let source_lines: Vec<&str> = source.lines().collect();
    let expected_before = if true_line >= 2 {
        Some(source_lines[true_line - 2])
    } else {
        None
    };

    // Store it exactly as the indexer would.
    let db_path = root.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(
        db_path.join("metadata.json"),
        r#"{"schema_version":1,"dimensions":2,"model_short_name":"minilm-l6-q"}"#,
    )
    .unwrap();
    let stores = crate::index::SharedStores::new(&db_path, 2).expect("shared stores");
    {
        let mut vs = stores.vector_store.write().await;
        vs.insert_chunks(vec![crate::embed::EmbeddedChunk::new(
            target.clone(),
            vec![0.5, 0.5],
        )])
        .expect("insert chunk");
        vs.build_index().expect("build index");
    }
    {
        let mut fts = stores.fts_store.write().await;
        fts.add_chunk(
            0,
            &target.content,
            &target.path,
            target.signature.as_deref(),
            &format!("{:?}", target.kind),
        )
        .expect("fts doc");
        fts.commit().expect("fts commit");
    }
    drop(stores);

    let mut config = ReposConfig::default();
    config
        .register_with_alias(root.clone(), Some("solo".to_string()))
        .unwrap();
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file)));
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    let req = crate::mcp::types::GetChunkRequest {
        chunk_id: 0,
        chunk_ref: None,
        context_lines: Some(1),
        project: None,
        group: None,
        cwd: None,
    };
    let res = service
        .get_chunk(Parameters(req))
        .await
        .expect("get_chunk must succeed");
    let text = tool_text(&res);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));
    assert_eq!(
        parsed["start_line"], true_line,
        "the emitted line must equal the chunker's 1-based editor line, got: {text}"
    );
    if let Some(expected_before) = expected_before {
        assert_eq!(
            parsed["context_before"], expected_before,
            "context_before must be the editor line above the chunk, got: {text}"
        );
    }
}

/// get_chunk warns when the source file on disk is newer than the last
/// indexing write (file_meta.json's mtime): the indexed lines may not match
/// disk — pending re-index, or the last pass failed (seen in the field).
#[tokio::test]
async fn get_chunk_notes_stale_source_newer_than_last_indexing_write() {
    use rmcp::handler::server::wrapper::Parameters;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("solo");
    std::fs::create_dir_all(&root).unwrap();
    let source = "fn stale_fn() {}\n";
    std::fs::write(root.join("lib.rs"), source).unwrap();

    let mut chunker = crate::chunker::SemanticChunker::new(100, 4000, 2);
    let chunks = chunker
        .chunk_semantic(
            crate::file::Language::Rust,
            std::path::Path::new("lib.rs"),
            source,
        )
        .expect("real chunker must parse the source");
    let target = chunks.first().expect("at least one chunk").clone();

    let db_path = root.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(
        db_path.join("metadata.json"),
        r#"{"schema_version":1,"dimensions":2,"model_short_name":"minilm-l6-q"}"#,
    )
    .unwrap();
    let stores = crate::index::SharedStores::new(&db_path, 2).expect("shared stores");
    {
        let mut vs = stores.vector_store.write().await;
        vs.insert_chunks(vec![crate::embed::EmbeddedChunk::new(
            target.clone(),
            vec![0.5, 0.5],
        )])
        .expect("insert chunk");
        vs.build_index().expect("build index");
    }
    {
        let mut fts = stores.fts_store.write().await;
        fts.add_chunk(
            0,
            &target.content,
            &target.path,
            target.signature.as_deref(),
            &format!("{:?}", target.kind),
        )
        .expect("fts doc");
        fts.commit().expect("fts commit");
    }
    drop(stores);

    // file_meta.json = the last indexing write; then edit the source so its
    // mtime is strictly newer than the index.
    let mut meta = crate::cache::FileMetaStore::new("minilm-l6-q".to_string(), 2);
    meta.update_file(&root.join("lib.rs"), "lib.rs", vec![0])
        .unwrap();
    meta.save(&db_path).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::write(root.join("lib.rs"), "fn stale_fn() {}\n// edited\n").unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(root.clone(), Some("solo".to_string()))
        .unwrap();
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file)));
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    let req = crate::mcp::types::GetChunkRequest {
        chunk_id: 0,
        chunk_ref: None,
        context_lines: None,
        project: None,
        group: None,
        cwd: None,
    };
    let res = service
        .get_chunk(Parameters(req))
        .await
        .expect("get_chunk must succeed");
    let text = tool_text(&res);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));
    assert!(
        parsed["note"]
            .as_str()
            .is_some_and(|n| n.contains("modified after the last indexing pass")),
        "a source file newer than file_meta.json must carry the stale note, got: {text}"
    );
}

/// The no-download model gate: with an empty model cache, a semantic search
/// must answer the explicit refusal (naming `codesearch setup`) instead of
/// turning the query into an unbounded network fetch — the whole-night serve
/// stall this gate exists to prevent.
#[tokio::test]
#[serial]
async fn semantic_search_refuses_when_the_model_is_not_cached() {
    use rmcp::handler::server::wrapper::Parameters;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("solo");
    std::fs::create_dir_all(&root).unwrap();
    let db_path = root.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_path).unwrap();
    std::fs::write(
        db_path.join("metadata.json"),
        r#"{"schema_version":1,"dimensions":2,"model_short_name":"minilm-l6-q"}"#,
    )
    .unwrap();
    let stores = crate::index::SharedStores::new(&db_path, 2).expect("shared stores");
    drop(stores);

    // Empty model cache: no model files anywhere under CODESEARCH_HOME.
    let scratch = tempfile::tempdir().unwrap();
    let cs_home = scratch.path().join("cs-home");
    let bare_home = scratch.path().join("bare-home");
    std::fs::create_dir_all(&cs_home).unwrap();
    std::fs::create_dir_all(&bare_home).unwrap();
    let _env = crate::testing::EnvRestore::set(&[
        (
            crate::constants::CODESEARCH_HOME_ENV,
            cs_home.to_str().unwrap(),
        ),
        ("HOME", bare_home.to_str().unwrap()),
        ("USERPROFILE", bare_home.to_str().unwrap()),
    ]);

    let mut config = ReposConfig::default();
    config
        .register_with_alias(root.clone(), Some("solo".to_string()))
        .unwrap();
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file)));
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    let req = crate::mcp::types::SearchRequest {
        query: "anything".to_string(),
        mode: Some("semantic".to_string()),
        compact: None,
        semantic_mode: None,
        filter_path: None,
        min_score: None,
        wait_secs: None,
        regex: None,
        phrase: None,
        file_glob: None,
        language: None,
        format: None,
        limit: None,
        project: Some("solo".to_string()),
        group: None,
        cwd: None,
    };
    let res = service
        .search(Parameters(req))
        .await
        .expect("search must answer, not error");
    let text = tool_text(&res);
    assert!(
        text.contains("not available locally") && text.contains("codesearch setup"),
        "semantic search with an empty model cache must answer the no-download \
         refusal naming the setup hint, got: {text}"
    );
}

// ═══ Interactive fan-outs skip busy stores instead of queueing behind the
// write lock (review cluster B). The priming call opens the group's stores
// so `get_opened_stores` hands back the SAME SharedStores the handlers
// resolve; holding its vector write guard then reproduces an active indexing
// run. A regression to bounded waits wedges each test on the 300 s lock
// timeout instead of returning the skip-with-warning answer asserted here.

#[tokio::test]
async fn group_find_skips_a_write_locked_store_instead_of_waiting() {
    use rmcp::handler::server::wrapper::Parameters;

    let (_tmp, state, service) = colliding_group_fixture_with_state().await;

    // Prime routing so the group's stores are opened and lockable.
    let prime = crate::mcp::types::FindRequest {
        kind: Some("definition".to_string()),
        symbol: "BankruptcyFolderService".to_string(),
        definition_kind: None,
        limit: Some(10),
        project: None,
        group: Some("uvz".to_string()),
        cwd: None,
    };
    service
        .find(Parameters(prime))
        .await
        .expect("priming find must succeed");

    let alpha = state
        .get_opened_stores("accounting-operations")
        .expect("priming call must open accounting-operations");
    let _guard = alpha.vector_store.write().await;

    let request = crate::mcp::types::FindRequest {
        kind: Some("definition".to_string()),
        symbol: "BankruptcyFolderService".to_string(),
        definition_kind: None,
        limit: Some(10),
        project: None,
        group: Some("uvz".to_string()),
        cwd: None,
    };
    let res = service
        .find(Parameters(request))
        .await
        .expect("group find must succeed without waiting on the locked store");
    let text = tool_text(&res);

    // The healthy repo still answers; the busy one is named in `warnings`,
    // not silently folded into a plausible-looking short result list.
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));
    let items = parsed
        .as_object()
        .and_then(|o| o.get("results"))
        .and_then(|r| r.as_array())
        .unwrap_or_else(|| panic!("expected a {{results, warnings}} object, got: {text}"));
    assert_eq!(
        items.len(),
        1,
        "only the bankruptcy definition must be reported, got: {text}"
    );
    assert_eq!(
        items[0]["path"],
        "bankruptcy/src/main/java/ru/sberbank/bankruptcy/BankruptcyFolderService.java",
        "got: {text}"
    );
    assert!(
        text.contains("store busy") && text.contains("accounting-operations"),
        "the skipped repo must be named with a store-busy warning, got: {text}"
    );
}

#[tokio::test]
async fn group_get_chunk_skips_a_write_locked_candidate_repo() {
    use rmcp::handler::server::wrapper::Parameters;

    let (_tmp, state, service) = colliding_group_fixture_with_state().await;

    // Prime routing so the group's stores are opened and lockable.
    let prime = crate::mcp::types::FindRequest {
        kind: Some("definition".to_string()),
        symbol: "BankruptcyFolderService".to_string(),
        definition_kind: None,
        limit: Some(10),
        project: None,
        group: Some("uvz".to_string()),
        cwd: None,
    };
    service
        .find(Parameters(prime))
        .await
        .expect("priming find must succeed");

    let alpha = state
        .get_opened_stores("accounting-operations")
        .expect("priming call must open accounting-operations");
    let _guard = alpha.vector_store.write().await;

    // Both repos hold id 0; with accounting-operations locked, the candidate
    // scan must skip it (not wait) and auto-route to bankruptcy alone.
    let req = crate::mcp::types::GetChunkRequest {
        chunk_id: 0,
        chunk_ref: None,
        context_lines: None,
        project: None,
        group: Some("uvz".to_string()),
        cwd: None,
    };
    let res = service
        .get_chunk(Parameters(req))
        .await
        .expect("group get_chunk must succeed without waiting on the locked store");
    let text = tool_text(&res);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));

    assert_eq!(
        parsed["path"],
        "bankruptcy/src/main/java/ru/sberbank/bankruptcy/BankruptcyFolderService.java",
        "the only answering candidate must own the answer, got: {text}"
    );
    assert!(
        text.contains("store busy") && text.contains("accounting-operations"),
        "the skipped candidate must be named with a store-busy warning, got: {text}"
    );
}

#[tokio::test]
async fn group_similar_skips_a_write_locked_store_instead_of_waiting() {
    use rmcp::handler::server::wrapper::Parameters;

    let (_tmp, state, service) = colliding_group_fixture_with_state().await;

    // Prime routing so the group's stores are opened and lockable; the
    // unprimed answer would be an id-0 ambiguity report, which is fine —
    // only the side effect (stores opened) matters here.
    let prime = crate::mcp::types::ExploreRequest {
        kind: Some("similar".to_string()),
        target: "0".to_string(),
        limit: Some(5),
        project: None,
        group: Some("uvz".to_string()),
        cwd: None,
    };
    service
        .explore(Parameters(prime))
        .await
        .expect("priming explore must succeed");

    let alpha = state
        .get_opened_stores("accounting-operations")
        .expect("priming call must open accounting-operations");
    let _guard = alpha.vector_store.write().await;

    // Covers BOTH converted fan-out sites of similar_chunks in one call:
    // the embedding lookup and the neighbour search both try-lock alpha.
    let req = crate::mcp::types::SimilarChunksRequest {
        chunk_id: 0,
        limit: Some(5),
        project: None,
        group: Some("uvz".to_string()),
    };
    let res = service
        .similar_chunks(Parameters(req))
        .await
        .expect("group similar must succeed without waiting on the locked store");
    let text = tool_text(&res);

    // The embedding resolves against bankruptcy alone (unique holder), and
    // its neighbour set is just the source chunk itself — filtered out — so
    // the answer is the empty message PLUS the store-busy warnings naming
    // the skipped repo.
    assert!(
        text.contains("No similar chunks found for chunk_id 0"),
        "expected the empty-result answer from the sole answering repo, got: {text}"
    );
    assert!(
        text.contains("store busy") && text.contains("accounting-operations"),
        "the skipped repo must be named with a store-busy warning, got: {text}"
    );
}

#[tokio::test]
async fn group_literal_search_attributes_each_hit_to_its_origin_repo() {
    use rmcp::handler::server::wrapper::Parameters;

    let (_tmp, service) = colliding_group_fixture().await;

    let request = crate::mcp::types::LiteralSearchRequest {
        query: "BankruptcyFolderService".to_string(),
        regex: None,
        phrase: None,
        limit: Some(10),
        file_glob: None,
        language: None,
        format: None,
        project: None,
        group: Some("uvz".to_string()),
    };
    let res = service
        .literal_search(Parameters(request))
        .await
        .expect("group literal search must succeed");
    let text = tool_text(&res);

    // Before the fix BOTH hits resolved against accounting-operations' chunk
    // (first store answering id 0): two identical hook paths, the Java file's
    // content lost. After the fix each hit resolves in its own repo and every
    // path carries its origin alias.
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));
    let items = parsed["results"]
        .as_array()
        .unwrap_or_else(|| panic!("expected a results array, got: {text}"))
        .clone();
    assert_eq!(items.len(), 2, "both repos must answer, got: {text}");

    let mut paths: Vec<String> = items
        .iter()
        .map(|i| i["path"].as_str().unwrap_or_default().to_string())
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "accounting-operations/src/hooks/useBankruptcyFolder.ts".to_string(),
            "bankruptcy/src/main/java/ru/sberbank/bankruptcy/BankruptcyFolderService.java"
                .to_string(),
        ],
        "each hit must keep its own repo's path and alias prefix: {text}"
    );

    // Snippet attribution: the prefixed java hit must be the interface content,
    // not the accounting comment that stole it before the fix.
    let java = items
        .iter()
        .find(|i| i["path"].as_str().unwrap_or("").starts_with("bankruptcy/"))
        .expect("java hit present");
    assert!(
        java["snippet"]
            .as_str()
            .unwrap_or_default()
            .contains("public interface BankruptcyFolderService"),
        "the bankruptcy hit must carry bankruptcy's own content: {text}"
    );
}

/// Exact-AND literal search returns silence for multi-word queries whose
/// relevant chunks hold only MOST of the terms. The relaxed fallback must
/// surface those partial hits (>=60% significant-term coverage, >=2 terms)
/// instead of an empty answer, flag `relaxed_fallback` and explain itself
/// in the note — while single-identifier queries keep their honest refusal.
#[tokio::test]
async fn group_literal_search_relaxed_fallback_covers_partial_term_hits() {
    use rmcp::handler::server::wrapper::Parameters;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("partial");
    std::fs::create_dir_all(&root).unwrap();
    {
        let db_path = root.join(DB_DIR_NAME);
        std::fs::create_dir_all(&db_path).unwrap();
        std::fs::write(
            db_path.join("metadata.json"),
            r#"{"schema_version":1,"dimensions":2,"model_short_name":"minilm-l6-q"}"#,
        )
        .unwrap();
        let stores = crate::index::SharedStores::new(&db_path, 2).expect("shared stores");
        {
            let mut vs = stores.vector_store.write().await;
            let rich = crate::chunker::Chunk::new(
                "create package documents quickly".to_string(),
                1,
                3,
                crate::chunker::ChunkKind::Comment,
                "docs/create.md".to_string(),
            );
            let poor = crate::chunker::Chunk::new(
                "package".to_string(),
                1,
                1,
                crate::chunker::ChunkKind::Comment,
                "docs/other.md".to_string(),
            );
            vs.insert_chunks(vec![
                crate::embed::EmbeddedChunk::new(rich, vec![0.25, 0.75]),
                crate::embed::EmbeddedChunk::new(poor, vec![0.5, 0.5]),
            ])
            .expect("insert chunks");
            vs.build_index().expect("build index");
        }
        {
            let mut fts = stores.fts_store.write().await;
            // Transient Windows segment race (os error 5, Defender/Search on
            // a fresh .idx): the commit fails and discards the writer BY
            // DESIGN — retrying the commit alone would commit nothing, the
            // docs must be re-added. Fixture-sized redrive of the production
            // retry_on_transient_fts shape (cf. the uvz-shaped test above).
            let mut pass = || {
                fts.add_chunk(
                    0,
                    "create package documents quickly",
                    "docs/create.md",
                    None,
                    "Comment",
                )
                .and_then(|_| fts.add_chunk(1, "package", "docs/other.md", None, "Comment"))
                .and_then(|_| fts.commit())
            };
            let mut result = pass();
            for backoff_ms in [100u64, 500, 2000] {
                match &result {
                    Err(e)
                        if crate::fts::FtsStore::is_transient_fts_commit_error(&format!(
                            "{e:#}"
                        )) =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                        result = pass();
                    }
                    _ => break,
                }
            }
            result.expect("fts commit");
        }
        drop(stores);
    }

    let mut config = ReposConfig::default();
    config
        .register_with_alias(root.clone(), Some("partial".to_string()))
        .unwrap();
    config
        .groups
        .insert("solo".to_string(), vec!["partial".to_string()]);
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file)));
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    // Four significant terms; no chunk holds all four, so exact AND is empty.
    // The rich chunk covers 3/4 (>=60%), the poor one 1/4 (<2 terms).
    let request = crate::mcp::types::LiteralSearchRequest {
        query: "create package documents signature".to_string(),
        regex: None,
        phrase: None,
        limit: Some(10),
        file_glob: None,
        language: None,
        format: None,
        project: None,
        group: Some("solo".to_string()),
    };
    let res = service
        .literal_search(Parameters(request))
        .await
        .expect("relaxed literal search must succeed");
    let text = tool_text(&res);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));
    let items = parsed["results"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("expected a results array, got: {text}"));
    assert_eq!(
        items.len(),
        1,
        "only the >=60%-coverage chunk survives the relaxed gate: {text}"
    );
    assert_eq!(items[0]["path"], "partial/docs/create.md", "got: {text}");
    assert_eq!(
        items[0]["start_line"], 1,
        "responses must emit 1-based editor lines (the chunk starts on editor line 1): {text}"
    );
    assert_eq!(
        parsed["relaxed_fallback"],
        serde_json::json!(true),
        "the fallback must be visible to the caller: {text}"
    );
    assert!(
        parsed["note"]
            .as_str()
            .unwrap_or_default()
            .contains("relaxed"),
        "the note must explain the mode: {text}"
    );

    // A single-identifier query never relaxes: the empty exact answer stays
    // an honest refusal, not a wall of partial matches.
    let request = crate::mcp::types::LiteralSearchRequest {
        query: "QzMissingUvzBusinessSymbol99Xy".to_string(),
        regex: None,
        phrase: None,
        limit: Some(10),
        file_glob: None,
        language: None,
        format: None,
        project: None,
        group: Some("solo".to_string()),
    };
    let res = service
        .literal_search(Parameters(request))
        .await
        .expect("refusal literal search must succeed");
    let text = tool_text(&res);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));
    assert!(
        parsed["results"]
            .as_array()
            .map(Vec::is_empty)
            .unwrap_or(true),
        "an unknown identifier must stay empty: {text}"
    );
    assert!(
        parsed.get("relaxed_fallback").is_none(),
        "single-term queries must not trigger the fallback: {text}"
    );
}

/// `min_score` lets a caller turn the nearest-neighbour firehose into an
/// honest refusal: hits below the threshold are dropped and the empty
/// answer explains itself in `note`, instead of presenting irrelevant
/// neighbours as if they were matches. Lexical mode rides the same
/// `build_semantic_response` funnel as the embedding-backed modes, so it
/// exercises the threshold without needing a real embedding model.
#[tokio::test]
async fn group_semantic_search_min_score_refuses_instead_of_returning_noise() {
    use rmcp::handler::server::wrapper::Parameters;

    let (_tmp, service) = colliding_group_fixture().await;

    let make_request = |min_score: Option<f32>| crate::mcp::types::SearchRequest {
        query: "BankruptcyFolderService".to_string(),
        mode: None,
        compact: None,
        semantic_mode: Some("lexical".to_string()),
        filter_path: None,
        min_score,
        wait_secs: None,
        regex: None,
        phrase: None,
        file_glob: None,
        language: None,
        format: None,
        limit: Some(10),
        project: None,
        group: Some("uvz".to_string()),
        cwd: None,
    };

    // An unreachable threshold must refuse with an explanation, not return
    // the (weakly scored) candidates it found.
    let res = service
        .search(Parameters(make_request(Some(10_000.0))))
        .await
        .expect("min_score search must succeed");
    let text = tool_text(&res);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));
    assert!(
        parsed["results"]
            .as_array()
            .map(Vec::is_empty)
            .unwrap_or(false),
        "an unreachable threshold must yield an explicit refusal: {text}"
    );
    assert_eq!(
        parsed["low_confidence"],
        serde_json::json!(true),
        "a refusal is a low-confidence outcome: {text}"
    );
    assert!(
        parsed["note"]
            .as_str()
            .unwrap_or_default()
            .contains("min_score"),
        "the refusal must name the threshold so the caller can retune it: {text}"
    );

    // Without the threshold the same query must still answer with hits:
    // `min_score` adds a refusal path, never a silent filter.
    let res = service
        .search(Parameters(make_request(None)))
        .await
        .expect("unfiltered search must succeed");
    let text = tool_text(&res);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("non-JSON answer: {text}"));
    assert!(
        !parsed["results"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .is_empty(),
        "the same query without a threshold must return its hits: {text}"
    );
}

/// Regression for the pilot's "ghost loss" of freshly registered aliases.
///
/// The debounced persist clones its snapshot and writes the file WITHOUT the
/// config lock, so a registration landing in that window used to exist only
/// in memory while the stale snapshot hit disk. Every reader-side
/// `reload_if_changed` (warmup / aliases / info / group resolve) then saw the
/// fresh mtime, trusted "the file changed", and swapped the stale disk copy
/// into memory — silently dropping the registration (alias 404s in /info, its
/// build ending with "repo removed or cancelled mid-index").
///
/// Two guards fix it: `persist_config` adopts its own write's mtime so an
/// internal persist never masquerades as an external edit, and
/// `run_persist_pass` re-verifies memory against the snapshot and rewrites
/// until disk converges.
#[tokio::test]
async fn own_persist_never_clobbers_a_racing_registration() {
    let tmp = tempfile::tempdir().unwrap();
    let root_a = tmp.path().join("alpha-repo");
    let root_b = tmp.path().join("beta-repo");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();

    let mut config = ReposConfig::default();
    config
        .register_with_alias(root_a.clone(), Some("alpha".to_string()))
        .unwrap();
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file.clone())));

    // Warm the mtime cache exactly as production does after its first reader
    // passes (ServeState starts with a None mtime; this reload adopts it).
    let _ = state.aliases();

    // The debounce worker clones its snapshot...
    let stale = state.config.read().unwrap().clone();

    // ...and a registration lands + persists while the worker is mid-write.
    {
        let mut cfg = state.config.write().unwrap();
        cfg.register_with_alias(root_b.clone(), Some("beta".to_string()))
            .unwrap();
    }
    let current = state.config.read().unwrap().clone();
    state.persist_config(&current).unwrap();

    // The worker's stale snapshot finally hits the file — on disk, beta is gone.
    state.persist_config(&stale).unwrap();
    let disk = ReposConfig::load_from(&config_file).unwrap();
    assert!(
        !disk.repos.contains_key("beta"),
        "fixture premise: the stale snapshot must have won the disk race"
    );

    // Before the fix this reader-side reload saw the fresh mtime and clobbered
    // the in-memory registration with the disk copy.
    let aliases = state.aliases();
    assert!(
        aliases.iter().any(|a| a == "beta"),
        "the in-memory registration must survive the worker's stale write"
    );
    assert!(
        state.config_snapshot().repos.contains_key("beta"),
        "beta must still resolve from the live config"
    );

    // The divergence check converges disk back to memory.
    state.run_persist_pass().await;
    let disk = ReposConfig::load_from(&config_file).unwrap();
    assert!(
        disk.repos.contains_key("beta"),
        "run_persist_pass must rewrite the racing registration to disk"
    );
}

// ── status snapshot ──────────────────────────────────────────────────────

#[test]
fn status_snapshot_handle_starts_empty_and_roundtrips() {
    let handle = status_snapshot::StatusSnapshotHandle::new();
    // Before the first background pass handlers must see None and answer
    // their "starting" shape — never measure inline.
    assert!(handle.get().is_none());

    let snap = status_snapshot::StatusSnapshot {
        repos: Vec::new(),
        projects: Vec::new(),
        projects_warnings: Vec::new(),
        active_sessions: 0,
        cpu_percent: "0%".to_string(),
        csharp_helper: false,
        ts_helper: false,
        rust_helper: false,
        python_helper: false,
        generated_at: std::time::Instant::now(),
    };
    handle.store(snap);

    let got = handle.get().expect("snapshot readable after store");
    assert_eq!(got.cpu_percent, "0%");
    assert!(got.age_secs() <= 1, "fresh snapshot must have ~0 age");
}

#[test]
fn compute_status_snapshot_reports_empty_fleet_without_state() {
    let state = ServeState::new(ReposConfig::default(), None);
    assert!(state.latest_status_snapshot().is_none());

    let snap = state.compute_status_snapshot();
    assert!(snap.repos.is_empty());
    assert_eq!(snap.active_sessions, 0);
    assert!(!snap.cpu_percent.is_empty(), "cpu is always a string");
    assert!(snap.age_secs() <= 1);
}

#[test]
#[serial]
fn status_refresh_interval_env_overrides() {
    {
        let _env =
            crate::testing::EnvRestore::set(&[(crate::constants::STATUS_REFRESH_SECS_ENV, "7")]);
        assert_eq!(status_snapshot::refresh_interval(), Duration::from_secs(7));
    }
    {
        // Unparseable falls back to the default rather than failing.
        let _env =
            crate::testing::EnvRestore::set(&[(crate::constants::STATUS_REFRESH_SECS_ENV, "abc")]);
        assert_eq!(status_snapshot::refresh_interval(), Duration::from_secs(2));
    }
    {
        // Zero would busy-loop the measuring task; the default floor applies.
        let _env =
            crate::testing::EnvRestore::set(&[(crate::constants::STATUS_REFRESH_SECS_ENV, "0")]);
        assert_eq!(status_snapshot::refresh_interval(), Duration::from_secs(2));
    }
    {
        let _env =
            crate::testing::EnvRestore::set(&[(crate::constants::STATUS_REFRESH_SECS_ENV, "")]);
        assert_eq!(status_snapshot::refresh_interval(), Duration::from_secs(2));
    }
}

#[tokio::test]
async fn status_handler_answers_starting_then_snapshot_with_load() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));

    // Before the first background pass: immediate "starting" answer, no
    // measurement, null age.
    let res = status_handler(axum::extract::State(state.clone())).await;
    assert_eq!(res.0["status"], "starting");
    assert!(res.0["snapshot_age_secs"].is_null());
    assert!(res.0["repos"].is_array());

    // After a pass is stored: the full contract callers depend on — legacy
    // fields preserved, load counters present, age numeric.
    state.status_snapshot.store(state.compute_status_snapshot());
    let res = status_handler(axum::extract::State(state)).await;
    let v = res.0;
    assert!(
        v["status"].is_null(),
        "stored pass must not read 'starting'"
    );
    assert_eq!(v["load"]["text_indexing"], 0);
    assert_eq!(v["load"]["symbol_indexing"], 0);
    assert_eq!(v["load"]["errored"], 0);
    assert!(v["load"]["refresh_interval_secs"].is_u64());
    assert!(v["snapshot_age_secs"].is_u64());
    assert!(v["version"].is_string());
    assert!(v["uptime_secs"].is_u64());
}

/// The /status wire contract for the on-demand language keys: the producer
/// must emit the exact key names and wire strings the remote TUI's
/// serde-default consumer reads — a key-name typo or value drift would
/// silently blank the RS/PY columns (the defaults tolerate it, so only a
/// producer-side assertion can catch it).
#[tokio::test]
async fn status_handler_emits_the_on_demand_language_wire_keys() {
    let (_tmp, _path, bare) = state_with_repo("wirekeys");
    let state = Arc::new(bare);
    state
        .symbol_rebuild_in_flight
        .insert("rust:wirekeys".to_string(), std::time::Instant::now());
    state.status_snapshot.store(state.compute_status_snapshot());
    let res = status_handler(axum::extract::State(state.clone())).await;
    let repo = res.0["repos"]
        .as_array()
        .expect("repos array")
        .iter()
        .find(|r| r["alias"] == "wirekeys")
        .expect("wirekeys row")
        .clone();
    assert_eq!(
        repo["rust_index"], "indexing",
        "a fresh rebuild claim reads Indexing on the wire"
    );
    assert_eq!(repo["python_index"], "none");
    // The helper flags' VALUES are machine-dependent (this machine may have
    // the helpers); the contract is the key name and the bool type.
    assert!(
        res.0["rust_helper"].is_boolean(),
        "rust_helper must be a wire bool, got: {}",
        res.0["rust_helper"]
    );
    assert!(
        res.0["python_helper"].is_boolean(),
        "python_helper must be a wire bool, got: {}",
        res.0["python_helper"]
    );

    // The claim aged out: the wire value falls back to the classify ladder
    // (no rust project here → none), never stays "indexing".
    let leaked =
        std::time::Instant::now() - state.indexing_timeout() - std::time::Duration::from_secs(1);
    state
        .symbol_rebuild_in_flight
        .insert("rust:wirekeys".to_string(), leaked);
    state.status_snapshot.store(state.compute_status_snapshot());
    let res = status_handler(axum::extract::State(state)).await;
    let repo = res.0["repos"]
        .as_array()
        .expect("repos array")
        .iter()
        .find(|r| r["alias"] == "wirekeys")
        .expect("wirekeys row")
        .clone();
    assert_eq!(
        repo["rust_index"], "none",
        "a leaked claim must not pin the wire value on Indexing"
    );
}

#[tokio::test]
async fn mcp_status_and_projects_answer_starting_pre_first_pass() {
    let state = Arc::new(ServeState::new(ReposConfig::default(), None));
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    // kind=index, no snapshot yet: structured "starting" answer.
    let res = service
        .status(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::StatusRequest {
                kind: Some("index".to_string()),
                project: None,
                group: None,
            },
        ))
        .await
        .expect("status must not error");
    let text = match res.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        text.contains("\"starting\""),
        "scope-free index status must answer starting pre-first-pass, got: {text}"
    );

    // kind=projects, no snapshot yet: empty list + explicit warming warning
    // (the warnings channel terminates — never a silent empty answer).
    let res = service
        .status(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::StatusRequest {
                kind: Some("projects".to_string()),
                project: None,
                group: None,
            },
        ))
        .await
        .expect("projects must not error");
    let text = match res.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        text.contains("warming up"),
        "projects pre-first-pass must carry the warming warning, got: {text}"
    );
}

#[tokio::test]
async fn mcp_status_single_project_answers_from_snapshot_without_opening() {
    let (_tmp, _repo_path, bare) = state_with_repo("opencode");
    let state = Arc::new(bare);
    state.status_snapshot.store(state.compute_status_snapshot());
    let service = crate::mcp::CodesearchService::new_for_serve(state.clone()).unwrap();

    let res = service
        .status(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::StatusRequest {
                kind: Some("index".to_string()),
                project: Some("opencode".to_string()),
                group: None,
            },
        ))
        .await
        .expect("status must not error");
    let text = match res.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        text.contains("\"indexed\":false") && text.contains("not_indexed"),
        "registered repo with a NoIndex snapshot must answer not_indexed from the snapshot, got: {text}"
    );
    // The whole point of the snapshot path: a status call never opens the store.
    assert!(
        state.get_opened_stores("opencode").is_none(),
        "status(project) must not trigger a store open"
    );
    // Routing used to record the call; the snapshot answer must too, or the
    // dashboard row (last tool call, call count) goes stale while an agent
    // actively polls. Recording is an in-memory write, so the no-open
    // contract above still holds.
    let last = state
        .last_tool_call
        .get("opencode")
        .map(|e| e.value().0.clone())
        .expect("snapshot status must record the tool call for the dashboard");
    assert_eq!(last, "status");
    let count = state
        .tool_call_counts
        .get("opencode")
        .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(0);
    assert_eq!(
        count, 1,
        "one snapshot status call must bump the call count"
    );
}

#[tokio::test]
#[serial]
async fn reaper_sweep_runs_the_unload_and_persist_wiring_on_an_empty_pool() {
    let (_home, _home_guard) = isolated_codesearch_home();
    let (_tmp, _repo_path, bare) = state_with_repo("reapersweep");
    let state = Arc::new(bare);
    // Wiring smoke for the reaper's sweep: it reaches the pool's unload
    // path (nothing loaded here — nothing to remove) and the last-use
    // persistence, with the ONNX teardown off the async worker. A loaded
    // model needs the real model cache, which the suite does not download.
    state.reaper_sweep().await;
    assert!(
        state
            .embedding_pool()
            .get_if_cached(crate::embed::ModelType::default())
            .is_none(),
        "an empty pool must stay empty after a sweep"
    );
}

#[tokio::test]
async fn mcp_status_unknown_project_falls_through_to_routing() {
    // Hermetic config (one registered repo) so the dispatch's
    // config_snapshot() never reads the machine's real repos.json; "ghost"
    // is deliberately NOT that repo, exercising the fall-through.
    let (_tmp, _repo_path, bare) = state_with_repo("realrepo");
    let state = Arc::new(bare);
    state.status_snapshot.store(state.compute_status_snapshot());
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    let res = service
        .status(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::StatusRequest {
                kind: Some("index".to_string()),
                project: Some("ghost".to_string()),
                group: None,
            },
        ))
        .await
        .expect("status must not error");
    let text = match res.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        !text.contains("not_indexed") && !text.contains("status snapshot"),
        "unknown alias must fall through to resolve_routing, not answer from the snapshot, got: {text}"
    );
}

/// The degraded-restore note (todo #377) on a scopeable answer: a seeded
/// record rides the first `find` as an advisory NOTE (alias → cfg.resolve →
/// applies_to → meta read → routing warnings → the answer text), and the
/// once-per-process discipline keeps it off later answers.
#[tokio::test]
async fn scopeable_answer_carries_the_degraded_restore_note_once() {
    let (_tmp, repo_path, bare) = state_with_repo("degradednote");
    std::fs::write(repo_path.join("FakeSolution.sln"), "").unwrap();
    let db = repo_path.join(DB_DIR_NAME);
    seed_scip_meta(
        &db,
        &[(
            crate::constants::SCIP_RESTORE_DEGRADED_KEY,
            r#"{"failed":3,"projects":[{"name":"Src/Broken.csproj","error":"error NU1101"}],"overflow":2}"#,
        )],
    );
    // Minimal store so resolve_routing's store resolution succeeds without
    // a real index (same shape as the missing_db recreate step).
    std::fs::write(db.join("metadata.json"), "{\"dimensions\":384}").unwrap();

    let state = std::sync::Arc::new(bare);
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    let first = service
        .find(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::FindRequest {
                kind: Some("definition".to_string()),
                symbol: "Nothing".to_string(),
                definition_kind: None,
                limit: Some(5),
                project: Some("degradednote".to_string()),
                group: None,
                cwd: None,
            },
        ))
        .await
        .expect("find must not error");
    let first_text = match first.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got: {other:?}"),
    };
    assert!(
        first_text.contains("3 project(s) failed their own restore"),
        "the first scopeable answer must carry the degraded note, got: {first_text}"
    );
    assert!(
        first_text.contains("'degradednote':"),
        "the note must name its repo, got: {first_text}"
    );

    let second = service
        .find(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::FindRequest {
                kind: Some("definition".to_string()),
                symbol: "Nothing".to_string(),
                definition_kind: None,
                limit: Some(5),
                project: Some("degradednote".to_string()),
                group: None,
                cwd: None,
            },
        ))
        .await
        .expect("find must not error");
    let second_text = match second.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got: {other:?}"),
    };
    assert!(
        !second_text.contains("failed their own restore"),
        "the note fires once per process, got: {second_text}"
    );
}

/// `refresh_symbol_index` routes through `resolve_routing` but never
/// renders `routing_warnings` — it must not burn the once-per-process
/// degraded note (todo #377): the first `find` still carries it. The
/// dummy helper fails the refresh's rebuild fast — and a failed pass
/// writes no meta, so the record (and the note) survive it.
#[tokio::test]
#[serial]
async fn refresh_symbol_index_does_not_burn_the_degraded_restore_note() {
    let (_tmp, repo_path, bare) = state_with_repo("degradedrefresh");
    std::fs::write(repo_path.join("FakeSolution.sln"), "").unwrap();
    let db = repo_path.join(DB_DIR_NAME);
    seed_scip_meta(
        &db,
        &[(
            crate::constants::SCIP_RESTORE_DEGRADED_KEY,
            r#"{"failed":1,"projects":[{"name":"Src/Broken.csproj","error":"error NU1301"}],"overflow":0}"#,
        )],
    );
    std::fs::write(db.join("metadata.json"), "{\"dimensions\":384}").unwrap();
    let _env = dummy_csharp_helper(&repo_path);
    let state = std::sync::Arc::new(bare);
    let service = crate::mcp::CodesearchService::new_for_serve(state).unwrap();

    let _ = service
        .refresh_symbol_index(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::RefreshSymbolsRequest {
                language: Some("csharp".to_string()),
                timeout_secs: Some(5),
                project: Some("degradedrefresh".to_string()),
                group: None,
                cwd: None,
            },
        ))
        .await
        .expect("refresh must not error");

    let first = service
        .find(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::FindRequest {
                kind: Some("definition".to_string()),
                symbol: "Nothing".to_string(),
                definition_kind: None,
                limit: Some(5),
                project: Some("degradedrefresh".to_string()),
                group: None,
                cwd: None,
            },
        ))
        .await
        .expect("find must not error");
    let first_text = match first.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        first_text.contains("failed their own restore"),
        "the note must survive a refresh call, got: {first_text}"
    );
}

#[tokio::test]
async fn mcp_status_single_project_answers_starting_without_a_measured_snapshot() {
    let (_tmp, _repo_path, bare) = state_with_repo("laterepo");
    let state = Arc::new(bare);
    let service = crate::mcp::CodesearchService::new_for_serve(state.clone()).unwrap();

    // Half 1 — no snapshot at all: the startup window must answer "starting"
    // immediately, never fall through to a blocking store open.
    let res = service
        .status(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::StatusRequest {
                kind: Some("index".to_string()),
                project: Some("laterepo".to_string()),
                group: None,
            },
        ))
        .await
        .expect("status must not error");
    let text = match res.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        text.contains("\"starting\""),
        "registered repo with no snapshot must answer starting, got: {text}"
    );
    assert!(
        state.get_opened_stores("laterepo").is_none(),
        "the starting answer must not open the store"
    );

    // Half 2 — a snapshot that predates the alias's registration: same
    // not-yet-measured answer, still no store open.
    state
        .status_snapshot
        .store(crate::mcp::status_snapshot::StatusSnapshot {
            repos: vec![],
            projects: vec![],
            projects_warnings: vec![],
            active_sessions: 0,
            cpu_percent: "0".to_string(),
            csharp_helper: false,
            ts_helper: false,
            rust_helper: false,
            python_helper: false,
            generated_at: std::time::Instant::now(),
        });
    let res = service
        .status(rmcp::handler::server::wrapper::Parameters(
            crate::mcp::types::StatusRequest {
                kind: Some("index".to_string()),
                project: Some("laterepo".to_string()),
                group: None,
            },
        ))
        .await
        .expect("status must not error");
    let text = match res.content.first() {
        Some(rmcp::model::ContentBlock::Text(t)) => t.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        text.contains("has not measured"),
        "snapshot without the alias must answer not-yet-measured, got: {text}"
    );
    assert!(
        state.get_opened_stores("laterepo").is_none(),
        "the not-yet-measured answer must not open the store"
    );
}

#[tokio::test]
async fn finish_force_reindex_starts_fsw_and_keeps_guard_contract() {
    // Seam pin for the shared FORCE tail (HTTP force branch + TUI `n` both
    // end here). The harness has no SCIP helpers, so the forced symbol
    // pass is a per-language no-op here — the forced semantics are pinned
    // by the maybe_rebuild_symbols(force=true) test and by the tail
    // carrying NO flag a refactor could flip. What this test pins is the
    // wiring: the tail (re)starts the FSW for the alias and leaves the
    // reindex guard release to the callers (HTTP/TUI), in that order.
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("repo");
    std::fs::create_dir_all(&project).unwrap();
    let db_path = project.join(DB_DIR_NAME);
    let state = std::sync::Arc::new(ServeState::new(ReposConfig::default(), None));

    let stores = match state
        .try_open_stores("repo", &db_path, true, false, None)
        .expect("a fresh repo must open in write mode")
    {
        OpenedStores::Write(s) => s,
        OpenedStores::Readonly(_) => panic!("allow_create=true must open write mode"),
    };
    assert!(state.begin_indexing("repo", IndexingOwner::Reindex));
    // restart_fsw skips aliases that are not registered — register first.
    state
        .config
        .write()
        .unwrap()
        .repos
        .insert("repo".to_string(), project.clone());

    // Production order: the force path builds the index BEFORE the tail,
    // and the tail's IndexManager init needs a real (empty) index to open.
    let token = tokio_util::sync::CancellationToken::new();
    IndexManager::force_reindex_with_stores(&project, &db_path, &stores, None, &token, None, false)
        .await
        .expect("force reindex of an empty repo must succeed");

    super::finish_force_reindex(&state, "repo", &project, &db_path, stores).await;

    assert!(
        state.fsw_tasks.contains_key("repo"),
        "the force tail must leave an FSW task registered for the alias"
    );
    assert!(
        state.is_indexing("repo"),
        "the tail must not release the reindex guard — callers own that"
    );
    state.end_indexing("repo", IndexingOwner::Reindex);
}

#[tokio::test]
#[serial]
async fn backfill_group_identities_fills_missing_and_persists() {
    // Hook context (GIT_DIR/GIT_INDEX_FILE) must not leak into the git
    // subprocesses this test drives: under the pre-push QC gate the process
    // env IS a hook context, and spawned `git -C <tmp>` would resolve the
    // outer repo. #[serial] makes the process-env mutation safe.
    let _hook_env = crate::db_discovery::repos::test_support::clear_hook_git_env();
    // The git-serialization lock must be dropped before the first .await
    // (clippy await_holding_lock): scope it around the synchronous git setup.
    // `tmp` lives for the whole test — the backfill's git spawns need the
    // repo paths to still exist.
    let tmp = tempfile::tempdir().unwrap();
    let (main_alias, wt_alias, config, config_file) = {
        let _serial = crate::db_discovery::repos::test_support::git_serial_lock();
        // Main tree + linked worktree: two registered repos sharing one
        // identity, so the backfill has something real to compute via git.
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        crate::db_discovery::repos::test_support::init_git_repo_with_commit(&main);
        let wt = tmp.path().join("wt");
        let o = crate::db_discovery::repos::test_support::scrub_hook_git_env(
            &mut std::process::Command::new("git"),
        )
        .arg("-C")
        .arg(&main)
        .args(["worktree", "add", wt.to_str().unwrap(), "-b", "wt-branch"])
        .output()
        .unwrap();
        assert!(
            o.status.success(),
            "worktree add failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );

        let mut config = ReposConfig::default();
        let main_alias = config.register(main.clone());
        let wt_alias = config.register(wt.clone());
        config
            .add_group(
                "fam".to_string(),
                vec![main_alias.clone(), wt_alias.clone()],
            )
            .unwrap();
        // Simulate pre-existing entries registered before the field existed.
        config
            .repos_meta
            .get_mut(&main_alias)
            .unwrap()
            .git_common_dir = None;
        config.repos_meta.get_mut(&wt_alias).unwrap().git_common_dir = None;

        let config_file = tmp.path().join("repos.json");
        config.save_to(&config_file).unwrap();
        (main_alias, wt_alias, config, config_file)
    };
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file.clone())));

    state.backfill_group_identities("fam").await;

    let snap = state.config_snapshot();
    let main_identity = snap.meta(&main_alias).git_common_dir.clone();
    assert!(
        main_identity.is_some(),
        "backfill must fill the missing identity"
    );
    assert_eq!(
        main_identity,
        snap.meta(&wt_alias).git_common_dir.clone(),
        "backfilled identities must agree across the family"
    );
    // Persisted: a fresh load from disk sees the identity, so a later
    // deletion of the main tree cannot lose it.
    let reloaded = ReposConfig::load_from(&config_file).unwrap();
    assert_eq!(
        reloaded.meta(&main_alias).git_common_dir,
        main_identity,
        "backfilled identity must be persisted to repos.json"
    );
}

#[test]
#[serial]
fn registered_worktree_parent_matches_via_worktree_git_file() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    std::fs::create_dir(&main).unwrap();
    {
        let _l = crate::db_discovery::repos::test_support::git_serial_lock();
        crate::db_discovery::repos::test_support::init_git_repo_with_commit(&main);
    }
    let wt = tmp.path().join("wt");
    let o = crate::db_discovery::repos::test_support::scrub_hook_git_env(
        &mut std::process::Command::new("git"),
    )
    .arg("-C")
    .arg(&main)
    .args(["worktree", "add", wt.to_str().unwrap(), "-b", "seed-branch"])
    .output()
    .unwrap();
    assert!(
        o.status.success(),
        "worktree add failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );

    let mut config = ReposConfig::default();
    let main_alias = config.register(main.clone());
    let child_alias = config.register(wt.clone());
    assert_ne!(child_alias, main_alias);

    // The worktree's .git FILE points at the main's worktrees dir: the
    // registered main alias must be found as the seeding parent.
    let found = super::registered_worktree_parent(&wt, &config);
    // canonicalize both sides: the discovered parent is stored in canonical
    // form, while the tempdir here may be an 8.3 short-name path — comparing
    // raw forms fails on Windows machines whose TEMP resolves through
    // DEVELT~1-style names (same file, different path form).
    let canon = |p: &std::path::Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .display()
            .to_string()
    };
    assert_eq!(
        found.as_ref().map(|(a, p)| (a.as_str(), canon(p))),
        Some((main_alias.as_str(), canon(&main))),
        "worktree must seed from its registered main checkout"
    );

    // A regular repo (.git directory) never seeds.
    assert!(super::registered_worktree_parent(&main, &config).is_none());

    // A worktree whose main is not registered does not seed.
    let empty = ReposConfig::default();
    assert!(super::registered_worktree_parent(&wt, &empty).is_none());
}

#[tokio::test]
#[serial]
async fn backfill_all_missing_identities_fills_every_repo() {
    // Hook context (GIT_DIR/GIT_INDEX_FILE) must not leak into the git
    // subprocesses this test drives: under the pre-push QC gate the process
    // env IS a hook context, and spawned `git -C <tmp>` would resolve the
    // outer repo. #[serial] makes the process-env mutation safe.
    let _hook_env = crate::db_discovery::repos::test_support::clear_hook_git_env();
    // Startup variant: no group involved — every registered repo missing an
    // identity gets one, so pre-capture mains join their worktree families.
    let tmp = tempfile::tempdir().unwrap();
    let (main_alias, wt_alias, plain_alias, config, config_file) = {
        let _serial = crate::db_discovery::repos::test_support::git_serial_lock();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        crate::db_discovery::repos::test_support::init_git_repo_with_commit(&main);
        let wt = tmp.path().join("wt");
        let o = crate::db_discovery::repos::test_support::scrub_hook_git_env(
            &mut std::process::Command::new("git"),
        )
        .arg("-C")
        .arg(&main)
        .args(["worktree", "add", wt.to_str().unwrap(), "-b", "wt-branch"])
        .output()
        .unwrap();
        assert!(
            o.status.success(),
            "worktree add failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        // A plain non-git directory: the backfill must leave it identity-less.
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();

        let mut config = ReposConfig::default();
        let main_alias = config.register(main.clone());
        let wt_alias = config.register(wt.clone());
        let plain_alias = config.register(plain.clone());
        config
            .repos_meta
            .get_mut(&main_alias)
            .unwrap()
            .git_common_dir = None;
        // The oldest pre-capture configs carry no repos_meta entry at all:
        // remove the wt entry so the absent-meta arm of the filter is pinned.
        config.repos_meta.remove(&wt_alias);

        let config_file = tmp.path().join("repos.json");
        config.save_to(&config_file).unwrap();
        (main_alias, wt_alias, plain_alias, config, config_file)
    };
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file.clone())));

    state.backfill_all_missing_identities().await;

    let snap = state.config_snapshot();
    let main_identity = snap.meta(&main_alias).git_common_dir.clone();
    assert!(
        main_identity.is_some(),
        "startup backfill must fill every git repo's identity"
    );
    assert_eq!(
        main_identity,
        snap.meta(&wt_alias).git_common_dir.clone(),
        "family members must agree on the common dir"
    );
    assert!(
        snap.meta(&plain_alias).git_common_dir.is_none(),
        "non-git directories must stay identity-less"
    );
    let reloaded = ReposConfig::load_from(&config_file).unwrap();
    assert_eq!(
        reloaded.meta(&wt_alias).git_common_dir,
        main_identity,
        "startup backfill must persist to repos.json"
    );
}

// === worktree-family surfaces (card #261 TODO 4) ===

/// Family config for the surface tests: two registered aliases sharing one
/// hand-set git identity, saved to a temp repos.json wired to the state.
/// Two-repo worktree family on a tempdir: `m` (main tree, identity
/// `<tmp>/m/.git`) + `m-wt` sharing it, config saved to `<tmp>/repos.json`.
/// Shared by the status/scope tests here and the TUI row tests. The
/// returned TempDir must outlive every use of the state.
pub(crate) fn family_state() -> (
    tempfile::TempDir,
    String,
    String,
    std::sync::Arc<ServeState>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = ReposConfig::default();
    let main_path = tmp.path().join("m");
    let wt_path = tmp.path().join("m-wt");
    // `reconcile()` drops a temp-dir registration whose path is gone, and every
    // surface here reloads the config; create the trees so the family survives.
    std::fs::create_dir_all(&main_path).unwrap();
    std::fs::create_dir_all(&wt_path).unwrap();
    let main = config.register(main_path.clone());
    let wt = config.register(wt_path.clone());
    let identity = format!("{}/.git", main_path.display());
    config
        .repos_meta
        .entry(main.clone())
        .or_default()
        .git_common_dir = Some(identity.clone());
    config
        .repos_meta
        .entry(wt.clone())
        .or_default()
        .git_common_dir = Some(identity);
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = std::sync::Arc::new(ServeState::new(config, Some(config_file)));
    (tmp, main, wt, state)
}

#[tokio::test]
async fn status_annotates_worktree_of_from_family_identity() {
    let (_tmp, main, wt, state) = family_state();
    let info = |status| RepoStatusInfo {
        status,
        changes: 0,
        last_tool_call: None,
        tool_call_count: 0,
        csharp_index: CSharpIndexStatus::None,
        csharp_error: None,
        typescript_index: CSharpIndexStatus::None,
        ..Default::default()
    };
    state
        .status_snapshot
        .store(status_snapshot::StatusSnapshot {
            repos: vec![
                (main.clone(), info(RepoStateLabel::Warm)),
                (wt.clone(), info(RepoStateLabel::Warm)),
            ],
            projects: Vec::new(),
            projects_warnings: Vec::new(),
            active_sessions: 0,
            cpu_percent: "0%".to_string(),
            csharp_helper: false,
            ts_helper: false,
            rust_helper: false,
            python_helper: false,
            generated_at: std::time::Instant::now(),
        });

    let resp = status_handler(axum::extract::State(state)).await;
    let json = resp.0;
    let repos = json["repos"].as_array().expect("repos array");
    let wt_entry = repos
        .iter()
        .find(|r| r["alias"] == wt.as_str())
        .expect("wt entry");
    assert_eq!(wt_entry["worktree_of"], main.as_str(), "json: {json}");
    let main_entry = repos
        .iter()
        .find(|r| r["alias"] == main.as_str())
        .expect("main entry");
    assert!(
        main_entry.get("worktree_of").is_none(),
        "main trees carry no worktree_of: {json}"
    );
}

#[tokio::test]
async fn scope_error_lists_worktree_families_and_clean_projects() {
    let (_tmp, main, wt, state) = family_state();
    let service = crate::mcp::CodesearchService::new_for_serve(state).expect("service");
    let payload: serde_json::Value =
        serde_json::from_str(&service.format_scope_error()).expect("scope payload");

    assert_eq!(
        payload["worktree_families"][wt.as_str()],
        main.as_str(),
        "payload: {payload}"
    );
    assert!(
        payload["worktree_families"].get(main.as_str()).is_none(),
        "main trees are not in the families map: {payload}"
    );
    let projects: Vec<&str> = payload["available_projects"]
        .as_array()
        .expect("projects array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        projects.contains(&main.as_str()) && projects.contains(&wt.as_str()),
        "available_projects stay clean aliases: {projects:?}"
    );
    assert!(
        !payload.to_string().contains("(worktree of"),
        "machine-readable payload must stay flat: {payload}"
    );
}

#[test]
fn warmup_order_most_recently_used_first() {
    // Table: (aliases, access map, expected order). Recency descending,
    // never-used aliases last, ties break on alias for a deterministic order.
    type OrderCase = (
        Vec<&'static str>,
        Vec<(&'static str, u64)>,
        Vec<&'static str>,
    );
    let cases: Vec<OrderCase> = vec![
        (
            vec!["a", "b", "c"],
            vec![("a", 100), ("c", 300)],
            vec!["c", "a", "b"],
        ),
        (vec!["b", "a"], vec![("a", 5), ("b", 5)], vec!["a", "b"]),
        (vec!["z", "a"], vec![], vec!["a", "z"]),
        (vec!["only"], vec![], vec!["only"]),
    ];
    for (aliases, access, expected) in cases {
        let aliases: Vec<String> = aliases.into_iter().map(str::to_string).collect();
        let map: std::collections::HashMap<String, u64> = access
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        let expected: Vec<String> = expected.into_iter().map(str::to_string).collect();
        assert_eq!(ServeState::warmup_order(aliases, &map), expected);
    }
}

#[test]
fn warmup_partition_gates_on_persisted_age() {
    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    const NOW: u64 = 10_000 * DAY_MS;
    let mut access = std::collections::HashMap::new();
    access.insert("fresh".to_string(), NOW - DAY_MS);
    access.insert("week_old".to_string(), NOW - 7 * DAY_MS);
    // "never_used" has no entry at all.
    let aliases: Vec<String> = ["fresh", "week_old", "never_used"]
        .into_iter()
        .map(str::to_string)
        .collect();

    // Default gate (5 days): fresh warms, the week-old and never-used stay cold.
    let (warm, skipped) = ServeState::warmup_partition(aliases.clone(), &access, NOW, 5);
    assert_eq!(warm, vec!["fresh".to_string()]);
    assert_eq!(
        skipped,
        vec!["week_old".to_string(), "never_used".to_string()]
    );

    // Gate off (0): everything warms — the historical behavior.
    let (warm, skipped) = ServeState::warmup_partition(aliases, &access, NOW, 0);
    assert_eq!(warm.len(), 3);
    assert!(skipped.is_empty());

    // Exactly at the cutoff is still fresh (<=); one ms older is not.
    let mut edge = std::collections::HashMap::new();
    edge.insert("at".to_string(), NOW - 5 * DAY_MS);
    edge.insert("past".to_string(), NOW - 5 * DAY_MS - 1);
    let (warm, _) =
        ServeState::warmup_partition(vec!["at".to_string(), "past".to_string()], &edge, NOW, 5);
    assert_eq!(warm, vec!["at".to_string()]);

    // A sidecar timestamp from the future (clock skew) must not be skipped.
    let mut skew = std::collections::HashMap::new();
    skew.insert("ahead".to_string(), NOW + DAY_MS);
    let (warm, _) = ServeState::warmup_partition(vec!["ahead".to_string()], &skew, NOW, 5);
    assert_eq!(warm, vec!["ahead".to_string()]);
}

#[tokio::test]
#[serial]
async fn phase_1_warmup_marks_only_selected_aliases_and_completes_each_attempt() {
    use RepoStateLabel::{Idle, Wait};

    let (_home, _home_guard) = isolated_codesearch_home();
    let _age = crate::testing::EnvRestore::set(&[(crate::constants::WARMUP_MAX_AGE_DAYS_ENV, "5")]);
    let tmp = tempfile::tempdir().unwrap();
    let mut config = ReposConfig::default();
    for alias in ["a-ok", "b-err", "c-ok", "stale"] {
        let path = tmp.path().join(alias);
        std::fs::create_dir_all(path.join(DB_DIR_NAME)).unwrap();
        config
            .register_with_alias(path, Some(alias.to_string()))
            .unwrap();
    }
    let config_file = tmp.path().join("repos.json");
    config.save_to(&config_file).unwrap();
    let state = Arc::new(ServeState::new(config, Some(config_file)));

    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    let now = ServeState::unix_now_ms();
    let access_path = ServeState::access_times_path().expect("isolated codesearch home");
    crate::vectordb::atomic_write_json(
        &access_path,
        &serde_json::json!({
            "a-ok": now,
            "b-err": now - 1_000,
            "c-ok": now - 2_000,
            "stale": now - 10 * DAY_MS,
        }),
    )
    .unwrap();

    let observations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = Arc::clone(&observations);
    let observed_state = Arc::clone(&state);
    state
        .run_phase_1_warmup_all_with(move |alias| {
            let observed = Arc::clone(&observed);
            let state = Arc::clone(&observed_state);
            async move {
                let labels: Vec<(String, RepoStateLabel)> = state
                    .repo_statuses_lightweight()
                    .into_iter()
                    .map(|(alias, info)| (alias, info.status))
                    .collect();
                observed.lock().unwrap().push((alias.clone(), labels));
                if alias == "b-err" {
                    Err("injected warmup failure".to_string())
                } else {
                    Ok(())
                }
            }
        })
        .await;

    let recorded = observations.lock().unwrap();
    assert_eq!(recorded.len(), 3, "the stale repo must never warm");
    let expected = [
        ("a-ok", [Wait, Wait, Wait, Idle]),
        ("b-err", [Idle, Wait, Wait, Idle]),
        ("c-ok", [Idle, Idle, Wait, Idle]),
    ];
    for ((alias, labels), (expected_alias, expected_labels)) in recorded.iter().zip(expected) {
        assert_eq!(alias.as_str(), expected_alias);
        let actual: Vec<RepoStateLabel> = labels.iter().map(|(_, label)| *label).collect();
        assert_eq!(actual, expected_labels, "observation for {alias}");
    }
    drop(recorded);

    assert!(state.warmup_pending.is_empty());
    let final_labels: Vec<RepoStateLabel> = state
        .repo_statuses_lightweight()
        .into_iter()
        .map(|(_, info)| info.status)
        .collect();
    assert_eq!(final_labels, vec![Idle, Idle, Idle, Idle]);
}

#[test]
fn access_times_sidecar_round_trip_and_corruption_tolerance() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("access_times.json");

    // Missing file: empty map, never an error.
    assert!(ServeState::load_access_times_from(&path).is_empty());

    // Persist → load round trip preserves entries and drives the order.
    let payload = serde_json::json!({"a": 100u64, "b": 300u64});
    crate::vectordb::atomic_write_json(&path, &payload).unwrap();
    let loaded = ServeState::load_access_times_from(&path);
    assert_eq!(loaded.get("a"), Some(&100u64));
    assert_eq!(loaded.get("b"), Some(&300u64));
    let order = ServeState::warmup_order(vec!["a".to_string(), "b".to_string()], &loaded);
    assert_eq!(order, vec!["b".to_string(), "a".to_string()]);

    // Corrupt sidecar: empty map (registry-order fallback), not a panic.
    std::fs::write(&path, "not json").unwrap();
    assert!(ServeState::load_access_times_from(&path).is_empty());
}

/// The boot-time seed must survive the reaper's first persist: without it,
/// `last_access_wall` starts empty at boot and the reaper writes `{}` over
/// the sidecar — the next boot then marks every repo stale and phase-1
/// warms nothing.
#[test]
fn seeded_access_times_survive_the_reapers_persist() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("access_times.json");
    let now = ServeState::unix_now_ms();
    crate::vectordb::atomic_write_json(&path, &serde_json::json!({"seededrepo": now - 1000u64}))
        .unwrap();

    let (_tmp2, _repo, state) = state_with_repo("seededrepo");
    state.seed_access_times_from(&path);
    // The reaper's persist (the same call its interval loop makes) must
    // write the seeded entry back, not an empty object.
    state.persist_access_times_to(&path);
    let loaded = ServeState::load_access_times_from(&path);
    assert_eq!(
        loaded.get("seededrepo"),
        Some(&(now - 1000)),
        "the reaper's first persist must not wipe the persisted last-use map"
    );

    // A real query between construction and the seed keeps the fresher stamp.
    state.touch_access("seededrepo");
    state.seed_access_times_from(&path);
    state.persist_access_times_to(&path);
    let loaded = ServeState::load_access_times_from(&path);
    assert!(
        loaded["seededrepo"] >= now,
        "a real query's fresher stamp must win over the sidecar value"
    );
}

#[test]
fn touch_access_feeds_persisted_warmup_order() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = ReposConfig::default();
    for alias in ["a", "b"] {
        let dir = tmp.path().join(alias);
        std::fs::create_dir(&dir).unwrap();
        config
            .register_with_alias(dir, Some(alias.to_string()))
            .unwrap();
    }
    let state = state_with_config(config);

    state.touch_access("a");
    std::thread::sleep(std::time::Duration::from_millis(15));
    state.touch_access("b");
    // An unregistered alias sits in memory but must be pruned on persist.
    state.touch_access("ghost");

    let path = tmp.path().join("access_times.json");
    state.persist_access_times_to(&path);
    let loaded = ServeState::load_access_times_from(&path);
    assert_eq!(loaded.len(), 2, "unregistered aliases are pruned");
    assert!(loaded["b"] > loaded["a"], "later touch is more recent");
    let order = ServeState::warmup_order(vec!["a".to_string(), "b".to_string()], &loaded);
    assert_eq!(order, vec!["b".to_string(), "a".to_string()]);
}

#[test]
fn cold_touch_does_not_refresh_the_persisted_sidecar() {
    let state = ServeState::new(ReposConfig::default(), None);

    // The warmup path (touch_access_cold) starts the reaper's idle clock but
    // MUST NOT write "used now" into last_access_wall: the wall stamp IS the
    // warmup age gate's input, and a warmup that refreshed it kept every
    // registered repo inside CODESEARCH_WARMUP_MAX_AGE_DAYS forever.
    state.touch_access_cold("warmed");
    assert!(
        state.last_access_wall.get("warmed").is_none(),
        "warmup open must not re-stamp the persisted sidecar"
    );
    assert!(
        state.last_access.get("warmed").is_some(),
        "the reaper clock must still run so warmed repos get evicted"
    );

    // A real access (touch_access) still re-stamps both.
    state.touch_access("queried");
    assert!(state.last_access_wall.get("queried").is_some());
}

#[tokio::test]
#[serial]
async fn fanout_open_does_not_refresh_the_persisted_sidecar() {
    // The fan-out/candidate-detection open (touch=false — status listings,
    // get_chunk candidate scans) must feed only the reaper clock, never the
    // persisted wall sidecar: that sidecar IS the warmup age gate's input,
    // and a status call that re-stamped every opened repo kept the whole
    // fleet inside CODESEARCH_WARMUP_MAX_AGE_DAYS forever — every boot
    // warmed everything again (observed: 31 repos at identical 0.2-day
    // stamps after one status fan-out).
    let (_tmp, repo_path, state) = state_with_repo("fanout");

    // get_or_open_stores refuses a missing DB (the repo-was-removed guard),
    // so seed one first via the same allow_create path the brand-new-repo
    // test uses, then drop it so the fan-out open below does a real open.
    let db_path = repo_path.join(DB_DIR_NAME);
    match state.try_open_stores("fanout", &db_path, true, false, None) {
        Ok(OpenedStores::Write(_)) | Ok(OpenedStores::Readonly(_)) => {}
        Err(e) => panic!("seeding stores must succeed, got: {e}"),
    }

    state
        .get_or_open_stores("fanout", false)
        .await
        .expect("fan-out open must succeed");
    assert!(
        state.last_access_wall.get("fanout").is_none(),
        "a fan-out open must not re-stamp the persisted sidecar"
    );
    assert!(
        state.last_access.get("fanout").is_some(),
        "the reaper clock must still run so fan-out-opened repos get evicted"
    );

    // A real query open (touch=true) still re-stamps the sidecar.
    state
        .get_or_open_stores("fanout", true)
        .await
        .expect("query open must succeed");
    assert!(
        state.last_access_wall.get("fanout").is_some(),
        "a real query open must re-stamp the persisted sidecar"
    );
}

// ─── Worktree discovery (self-heal for a hook POST lost to a restart) ──

/// Throttle arithmetic: due on a never-run stamp, not due inside the
/// interval, due again exactly one interval after the last pass.
#[test]
fn worktree_discovery_due_matrix() {
    const MS: u64 = crate::constants::WORKTREE_DISCOVERY_INTERVAL_SECS * 1000;
    // Stamp 0 is the epoch, not "never" — boot initializes with the real
    // boot time. Any now at least one interval past it is due.
    assert!(worktree_discovery_due(0, MS), "an epoch-old stamp is due");
    assert!(
        !worktree_discovery_due(1_000, 1_000 + MS - 1),
        "one ms before the interval the pass must wait"
    );
    assert!(
        worktree_discovery_due(1_000, 1_000 + MS),
        "exactly one interval after the last pass it is due again"
    );
    // Saturating: a clock jump backwards must not panic or run wild.
    assert!(
        !worktree_discovery_due(10_000, 5_000),
        "a backwards clock jump reads as 'not due', never as a huge elapsed"
    );
}

/// Candidate-filter matrix: covered roots (exact and umbrella), hidden
/// components, OS-temp paths and tombstoned directory-name aliases are all
/// skipped; everything else is kept, deduplicated, in listing order.
#[test]
#[serial]
fn uncovered_worktree_roots_matrix() {
    // tombstone_date reads $CODESEARCH_HOME — relocate so the real file
    // cannot leak machine state into the test.
    let home = tempfile::tempdir().unwrap();
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::CODESEARCH_HOME_ENV,
        home.path().to_str().unwrap(),
    )]);
    crate::db_discovery::repos::tombstone_alias("tombstoned").unwrap();

    let mut repos = std::collections::HashMap::new();
    repos.insert("main".to_string(), PathBuf::from("C:/rd/main"));
    repos.insert("umbrella".to_string(), PathBuf::from("C:/rd/umb"));

    let listed = vec![
        // Covered exactly (a registered root listing itself).
        PathBuf::from("C:/rd/main"),
        // Covered by the umbrella registration above it.
        PathBuf::from("C:/rd/umb/wt"),
        // Hidden scratch checkout.
        PathBuf::from("C:/rd/.scratch/wt"),
        // Under the OS temp dir — canonicalized because temp_dir() may hand
        // back an 8.3 short form (DEVELT~1) while the filter compares the
        // nonexistent input raw against the long-form root.
        crate::cache::safe_canonicalize(&std::env::temp_dir())
            .unwrap_or(std::env::temp_dir())
            .join("fixture-wt"),
        // Tombstoned directory-name alias.
        PathBuf::from("C:/rd/tombstoned"),
        // The same clone listed twice (once per registered sibling).
        PathBuf::from("C:/rd/wt-new"),
        PathBuf::from("c:/RD/WT-NEW"),
        // A genuine find.
        PathBuf::from("C:/rd/wt-second"),
    ];

    let out = super::uncovered_worktree_roots(&listed, &repos);
    assert_eq!(
        out,
        vec![
            PathBuf::from("C:/rd/wt-new"),
            PathBuf::from("C:/rd/wt-second")
        ],
        "only the uncovered, non-throwaway roots survive — deduped case-insensitively, order kept"
    );

    // Nothing registered at all: every non-throwaway root is a candidate.
    let out = super::uncovered_worktree_roots(
        &[PathBuf::from("C:/rd/main"), PathBuf::from("C:/rd/wt-new")],
        &std::collections::HashMap::new(),
    );
    assert_eq!(out.len(), 2, "an empty registry keeps every listed root");
}

/// End-to-end wiring pin: a real git repo with a real linked worktree, both
/// under the OS temp dir — discovery lists them, refuses the temp worktree
/// (the same throwaway guard the hook path hits), and claims the throttle
/// slot so the immediately-following pass is a no-op.
#[tokio::test]
#[serial]
async fn discover_worktrees_skips_temp_worktrees_and_claims_throttle() {
    // Hook context (GIT_DIR/GIT_INDEX_FILE) must not leak into the git
    // subprocesses: under the pre-push QC gate the process env IS a hook
    // context, and `git -C <tmp>` would resolve the outer repo.
    let _hook_env = crate::db_discovery::repos::test_support::clear_hook_git_env();
    let tmp = tempfile::tempdir().unwrap();
    let config_file = tmp.path().join("repos.json");
    let main = tmp.path().join("main");
    std::fs::create_dir(&main).unwrap();
    {
        let _l = crate::db_discovery::repos::test_support::git_serial_lock();
        crate::db_discovery::repos::test_support::init_git_repo_with_commit(&main);
        let wt = tmp.path().join("wt");
        let o = crate::db_discovery::repos::test_support::scrub_hook_git_env(
            &mut std::process::Command::new("git"),
        )
        .arg("-C")
        .arg(&main)
        .args(["worktree", "add", wt.to_str().unwrap(), "-b", "side"])
        .output()
        .unwrap();
        assert!(
            o.status.success(),
            "worktree add failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    // The sync lock is dropped before the async part: a std MutexGuard
    // must never live across an await point.

    let mut config = ReposConfig::default();
    config
        .register_with_alias(main.clone(), Some("main".to_string()))
        .unwrap();
    config.save_to(&config_file).unwrap();
    let state = Arc::new(ServeState::new(config, Some(config_file.clone())));

    // The stamp starts at boot time (not due) — arm the pass.
    *state.worktree_discovery.lock().await = 0;
    state.discover_worktrees().await;

    let snap = state.config_snapshot();
    assert_eq!(
        snap.repos.len(),
        1,
        "the temp worktree must NOT be registered; got: {:?}",
        snap.repos.keys().collect::<Vec<_>>()
    );
    assert!(
        snap.repos.contains_key("main"),
        "the registered main must stay untouched"
    );

    let stamp = *state.worktree_discovery.lock().await;
    assert!(stamp > 0, "a completed pass must stamp the throttle slot");
    assert!(
        !worktree_discovery_due(stamp, ServeState::unix_now_ms()),
        "the immediately-following pass is throttled"
    );
}

/// The probe (no rebuild cache in the map) must never answer Ready from
/// file existence alone: a degraded or stale index reads Partial, absent
/// reads None (todo #329 — observed live: "ready" beside a 21h-old
/// degraded index after a serve restart emptied the rebuild cache).
#[test]
#[serial]
fn probe_csharp_index_never_claims_ready_over_a_degraded_or_stale_index() {
    use crate::constants::{
        SCIP_INDEX_BUILDER_VERSION, SCIP_INDEX_BUILDER_VERSION_KEY, SCIP_INDEX_WARNINGS_KEY,
        SCIP_REFS_COVERAGE_COMPLETE, SCIP_REFS_COVERAGE_KEY,
    };
    use crate::serve::CSharpIndexStatus;

    let helper_root = tempfile::tempdir().unwrap();
    let _helper = dummy_csharp_helper(helper_root.path());

    // No index at all: nothing to serve.
    let (_tmp, repo_path, state) = state_with_repo("probefault");
    std::fs::write(repo_path.join("test.sln"), b"Solution File").unwrap();
    let db = repo_path.join(DB_DIR_NAME);
    assert_eq!(
        state.probe_csharp_index(&repo_path, &db),
        CSharpIndexStatus::None,
        "a repo without a symbol index must not read Ready"
    );

    // Degraded meta (the helper survived build failures): Partial.
    let (_tmp, repo_path, state) = state_with_repo("probedegraded");
    std::fs::write(repo_path.join("test.sln"), b"Solution File").unwrap();
    let db = repo_path.join(DB_DIR_NAME);
    seed_scip_meta(
        &db,
        &[
            (SCIP_INDEX_BUILDER_VERSION_KEY, SCIP_INDEX_BUILDER_VERSION),
            (SCIP_REFS_COVERAGE_KEY, SCIP_REFS_COVERAGE_COMPLETE),
            (
                SCIP_INDEX_WARNINGS_KEY,
                r#"["Broken.csproj: Msbuild failed when processing the file"]"#,
            ),
        ],
    );
    assert_eq!(
        state.probe_csharp_index(&repo_path, &db),
        CSharpIndexStatus::Partial,
        "a degraded index must never read Ready"
    );

    // Clean meta stamped by this build: Ready.
    let (_tmp, repo_path, state) = state_with_repo("probeready");
    std::fs::write(repo_path.join("test.sln"), b"Solution File").unwrap();
    let db = repo_path.join(DB_DIR_NAME);
    seed_scip_meta(
        &db,
        &[
            (SCIP_INDEX_BUILDER_VERSION_KEY, SCIP_INDEX_BUILDER_VERSION),
            (SCIP_REFS_COVERAGE_KEY, SCIP_REFS_COVERAGE_COMPLETE),
        ],
    );
    assert_eq!(
        state.probe_csharp_index(&repo_path, &db),
        CSharpIndexStatus::Ready
    );
}

/// The manual compact_repo path must route through the bounded wrapper
/// (todo #334): a real compaction of a small env completes and reports the
/// freed size.
#[tokio::test]
#[serial]
async fn compact_repo_end_to_end_compacts_a_small_env() {
    let (tmp, repo_path, state) = state_with_repo("compacte2e");
    let db_dir = repo_path.join(DB_DIR_NAME);
    std::fs::create_dir_all(&db_dir).unwrap();
    let mut opts = heed::EnvOpenOptions::new();
    opts.map_size(256 * 1024 * 1024).max_dbs(4);
    unsafe { opts.flags(codesearch_core::lmdb_registry::BASE_ENV_FLAGS) };
    // SAFETY: test-local single-owner env on a fresh temp dir.
    let held = unsafe {
        codesearch_core::lmdb_registry::TrackedEnv::open(&opts, &db_dir, "compact e2e test")
    }
    .unwrap();
    {
        let db = codesearch_core::lmdb_registry::create_named_db::<
            heed::types::Str,
            heed::types::Str,
        >(&held, "chunks")
        .unwrap();
        // The core fixture's churn shape (half the entries rewritten) builds
        // a freelist, and ~12 MB makes the compact take real milliseconds so
        // the wiring proof (timeout base 0 → TimedOut) is deterministic.
        let value = "x".repeat(4096);
        let mut txn = held.write_txn().unwrap();
        for i in 0..3000 {
            db.put(&mut txn, format!("key{i:06}").as_str(), value.as_str())
                .unwrap();
        }
        txn.commit().unwrap();
        let mut txn = held.write_txn().unwrap();
        for i in 0..1500 {
            db.put(&mut txn, format!("key{i:06}").as_str(), value.as_str())
                .unwrap();
        }
        txn.commit().unwrap();
    }
    drop(held);

    let outcome = state.compact_repo("compacte2e").await.unwrap();
    assert!(outcome.freed_bytes() > 0, "must report freed bytes");
    assert!(
        codesearch_core::vectordb::compact::read_last_compact_unix_ms(&db_dir) > 0,
        "the compact stamp must be written"
    );
    drop(tmp);
}

/// The bounded compact wrapper must surface all three outcomes (todo #334):
/// Done on a real compaction, TimedOut when the bound elapses, Failed when
/// the target has no compactable data.mdb.
///
/// The arms run in a re-executed child process (env guard below): the leaked
/// zero-bound compact contends with the suite's parallel tests for heed's
/// process-global env lock — on CI it wedged behind that lock 60+ s while
/// other tests opened envs. In the child no other test exists, so the
/// compact never overlaps the parallel suite.
const COMPACT_ARMS_CHILD_ENV: &str = "CODESEARCH_TEST_COMPACT_ARMS_CHILD";

#[test]
fn compact_bounded_reports_done_timedout_and_failed_arms() {
    if std::env::var_os(COMPACT_ARMS_CHILD_ENV).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("serve::tests::compact_bounded_reports_done_timedout_and_failed_arms")
            .arg("--exact")
            .arg("--nocapture")
            .env(COMPACT_ARMS_CHILD_ENV, "1")
            .status()
            .unwrap();
        assert!(status.success(), "compact arms child failed: {status}");
        return;
    }
    let state = ServeState::new(ReposConfig::default(), None);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // A leaked compact must fail the test, not hang the process: a panic
    // inside block_on — or the plain Runtime::drop that #[tokio::test]
    // uses — joins in-flight blocking tasks, and a wedged copy hung
    // test-windows 56 min until job cancel. The wedged outcome leaves
    // block_on as an Err and is raised only after shutdown_timeout has
    // leaked the stuck thread.
    let wedged: Result<(), String> = rt.block_on(async {
        // Failed: no data.mdb at all (metadata read fails first).
        let empty = tempfile::tempdir().unwrap();
        match state
            .compact_bounded(
                empty.path().to_path_buf(),
                std::time::Duration::from_secs(30),
            )
            .await
        {
            CompactBounded::Failed(_) => {}
            other => panic!("missing data.mdb must surface as Failed, got {other:?}"),
        }

        // Done: a real (tiny) env compacts cleanly after its holder drops.
        // ~12 MB of entries: enough that the compact takes real milliseconds, so
        // the zero-bound arm below cannot be outrun by the blocking thread.
        // The 120s wall bound only guards "finishes at all" — the TimedOut
        // contract is the zero-bound arm below; on a 2-core CI runner with
        // the parent suite's 557 tests saturating disk alongside the child
        // re-exec, 30s was exceeded twice (observed on PR #458).
        let tmp = tempfile::tempdir().unwrap();
        let db_dir = tmp.path().join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let mut opts = heed::EnvOpenOptions::new();
        opts.map_size(256 * 1024 * 1024).max_dbs(4);
        unsafe { opts.flags(codesearch_core::lmdb_registry::BASE_ENV_FLAGS) };
        // SAFETY: test-local single-owner env on a fresh temp dir.
        let held = unsafe {
            codesearch_core::lmdb_registry::TrackedEnv::open(&opts, &db_dir, "compact bounded test")
        }
        .unwrap();
        {
            let db = codesearch_core::lmdb_registry::create_named_db::<
                heed::types::Str,
                heed::types::Str,
            >(&held, "chunks")
            .unwrap();
            let mut txn = held.write_txn().unwrap();
            let value = "x".repeat(4096);
            for i in 0..3000 {
                db.put(&mut txn, format!("key{i:06}").as_str(), value.as_str())
                    .unwrap();
            }
            txn.commit().unwrap();
        }
        drop(held);
        match state
            .compact_bounded(db_dir.clone(), std::time::Duration::from_secs(120))
            .await
        {
            CompactBounded::Done(outcome) => assert!(outcome.freed_bytes() > 0),
            other => return Err(format!("a real compaction must be Done, got {other:?}")),
        }

        // TimedOut: a zero bound elapses before spawn_blocking can finish.
        match state
            .compact_bounded(db_dir, std::time::Duration::ZERO)
            .await
        {
            CompactBounded::TimedOut { secs, task } => {
                assert_eq!(secs, 0);
                match tokio::time::timeout(std::time::Duration::from_secs(60), task).await {
                    Ok(Ok(Ok(_))) => Ok(()),
                    Ok(Ok(Err(e))) => Err(format!("leaked compact failed: {e:#}")),
                    Ok(Err(join)) => Err(format!("leaked compact task panicked: {join}")),
                    Err(_) => {
                        Err("leaked compact still running after 60s — wedged copy".to_string())
                    }
                }
            }
            other => panic!("a zero bound must surface as TimedOut, got {other:?}"),
        }
    });
    rt.shutdown_timeout(std::time::Duration::from_secs(10));
    wedged.unwrap();
}

/// POST /shutdown must cancel the serve-wide token — the exact TUI `q` /
/// Ctrl+C path — and answer before the drain completes.
#[tokio::test]
async fn shutdown_handler_cancels_the_serve_token() {
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let app = axum::Router::new()
        .route(
            SHUTDOWN_PATH,
            axum::routing::post(crate::serve::shutdown_handler),
        )
        .layer(axum::Extension(cancel_token.clone()));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let resp = reqwest::Client::new()
        .post(format!("http://{addr}{SHUTDOWN_PATH}"))
        .send()
        .await
        .expect("POST /shutdown must reach the handler");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = resp.json().await.expect("JSON body");
    assert_eq!(body["status"], serde_json::json!("stopping"));
    assert!(
        cancel_token.is_cancelled(),
        "the handler must cancel the serve-wide token"
    );
}

/// /shutdown is destructive, so it sits in require_admin_auth's management
/// set: with CODESEARCH_SERVE_API_KEY configured, an unauthenticated POST is
/// 401 and the token survives; the keyed POST stops the serve.
#[tokio::test]
#[serial]
async fn shutdown_requires_the_admin_key_when_configured() {
    let _key = codesearch_core::testing::EnvRestore::set(&[(
        codesearch_core::constants::SERVE_API_KEY_ENV,
        "test-admin-key",
    )]);
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let app = axum::Router::new()
        .route(
            SHUTDOWN_PATH,
            axum::routing::post(crate::serve::shutdown_handler),
        )
        .layer(axum::Extension(cancel_token.clone()))
        .layer(axum::middleware::from_fn(crate::serve::require_admin_auth));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let url = format!("http://{addr}{SHUTDOWN_PATH}");
    let rejected = reqwest::Client::new().post(&url).send().await.unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(
        !cancel_token.is_cancelled(),
        "a rejected request must not stop the serve"
    );

    let accepted = reqwest::Client::new()
        .post(&url)
        .header("X-API-Key", "test-admin-key")
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), reqwest::StatusCode::OK);
    assert!(cancel_token.is_cancelled());
}
