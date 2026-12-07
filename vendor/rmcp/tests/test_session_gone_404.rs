//! A session whose worker quit while the manager still lists it must be
//! reported as gone, so the HTTP layer answers 404 (MCP spec: terminated
//! session) instead of a 500 that reads as a server bug.
//!
//! Regression context: the manager only unregisters in `close_session`; a
//! worker that exits on its own (handler terminated, transport closed) leaves
//! a dead-but-registered entry, and the next client request failed with
//! `SessionError::SessionServiceTerminated`.

use rmcp::transport::streamable_http_server::session::{
    SessionManager,
    local::{LocalSessionManager, LocalSessionManagerError},
};

#[tokio::test]
async fn a_dead_but_registered_session_is_classified_as_gone() {
    let manager = LocalSessionManager::default();
    let (id, transport) = manager.create_session().await.unwrap();

    // Dropping the transport ends the worker task; the manager keeps listing
    // the session (only close_session unregisters).
    drop(transport);
    for _ in 0..200 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        if manager
            .create_standalone_stream(&id)
            .await
            .is_err_and(|e| LocalSessionManager::is_session_gone(&e))
        {
            break;
        }
    }

    assert!(
        manager.has_session(&id).await.unwrap(),
        "the dead session must still be registered — that is the state the HTTP layer must answer with 404"
    );
    let err = match manager.create_standalone_stream(&id).await {
        Err(e) => e,
        Ok(_) => panic!("a dead session's stream creation must fail"),
    };
    assert!(
        LocalSessionManager::is_session_gone(&err),
        "SessionServiceTerminated must classify as gone, got: {err}"
    );
}

#[tokio::test]
async fn an_unknown_session_is_not_classified_as_gone() {
    let manager = LocalSessionManager::default();
    let (id, _transport) = manager.create_session().await.unwrap();
    manager.close_session(&id).await.unwrap();
    let err = match manager.create_standalone_stream(&id).await {
        Err(e) => e,
        Ok(_) => panic!("a closed session must fail"),
    };
    assert!(
        matches!(err, LocalSessionManagerError::SessionNotFound(_)),
        "expected SessionNotFound, got: {err}"
    );
    assert!(
        !LocalSessionManager::is_session_gone(&err),
        "SessionNotFound is the existing 404 path, not the dead-worker classification"
    );
}
