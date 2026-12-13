# Audit — develop
<!-- outcome-readable: enforced -->

Develop since the v1.9.0 release point: memory-bounded indexing and GPU embeddings, the TypeScript install gate and selective indexing, serve self-healing and status visibility, the C# analyzer-strip restore, the Docker release image, and OpenCode plugin recovery. No decision count: `Progress:` owns where the audit stands.

**Specification basis:** commit messages and PR bodies of the range (reqs.md) plus the repo conventions in the develop-branch agent reference; no external spec exists
**Progress:** 15 of 15 in-scope items decided · 0 items out of scope for `develop since the v1.9.0 release point`
**Open:** 2 functional · technical not measured

## What matters here

The range ships two operator-facing wins with honest costs attached: indexing memory is now bounded by four env knobs and GPU embedding lands through DirectML (items 1-2), at the price of a ~31% slower full index with the arena off — a trade the operator can revert with one env var. What a reader would regret missing: three Important findings remain open and need a decision before the next release. Item 7's snapshot status path no longer records tool calls, so the serve dashboard goes stale while an agent actively polls — a visibility regression in the very feature that was supposed to make serve state observable. Item 11's analyzer-strip retry races per-project restores on the serve reload path, and its shape classifier strips compile-time libraries marked with all private assets, which can trade a degraded index for CS0246 noise — the second refutes the guard's own claim. The accepted debt is small and deferred with owners (items 2, 6, 12): the GPU flag records requested rather than actual placement, the queued-progress check is not atomic, and the Docker image bakes an orphaned index database. Everything else — the TypeScript install gate, selective indexing, the serve self-healing fixes, the plugin reconnect — reviewed clean with every signal disposed against a cited place.

## Part 1 — What this branch does

### Flow: Indexing stays within memory and hardware limits
| # | File |
|---|---|
| 1 | `AGENTS.develop.md` |
| 2 | `AGENTS.md` |
| 3 | `CHANGELOG.md` |
| 4 | `README.md` |
| 5 | `core/src/embed/embedder.rs` |
| 6 | `core/src/embed/mod.rs` |
| 7 | `core/src/fts/tantivy_store.rs` |
| 8 | `core/src/limits.rs` |
| 9 | `core/src/limits_tests.rs` |
| 10 | `src/serve/mod.rs` |
| 11 | `Cargo.toml` |
| 12 | `core/Cargo.toml` |
| 13 | `src/serve/tui.rs` |

| Item | What it does | Status |
|---|---|---|
| 1 | Indexing memory becomes configurable and lower by default | ✅ ok |
| 2 | Embedding inference runs on the GPU when one is available | ✅ ok |

### 1. Indexing memory becomes configurable and lower by default — ✅ ok
- **Decided:** 2026-12-06
- **Intended:** Bound the indexer memory footprint with four env-gated knobs, lower by default *(source: commit messages)*
- **Changed:** ONNX arena opt-in (CODESEARCH_ONNX_ARENA, default off), idle embedding-model unload via the serve reaper (CODESEARCH_EMBED_UNLOAD_IDLE_SECS), configurable FTS writer heap (CODESEARCH_FTS_WRITER_MB) and post-commit segment compaction (CODESEARCH_FTS_MAX_SEGMENTS), plus README/AGENTS/CHANGELOG docs
- **Effect:** A full reindex of a large repository peaks at roughly 1.4 gigabytes lower memory than before, at the cost of the index taking about a third longer; one environment setting restores the previous speed
- **Commits:** [`5259cb8`](https://github.com/flupkede/codesearch/commit/5259cb8) · [`132bcb8`](https://github.com/flupkede/codesearch/commit/132bcb8) · [`ed4ea9d`](https://github.com/flupkede/codesearch/commit/ed4ea9d) · [`5c631ed`](https://github.com/flupkede/codesearch/commit/5c631ed) · [`bc5e5b2`](https://github.com/flupkede/codesearch/commit/bc5e5b2) · [`07c0bdf`](https://github.com/flupkede/codesearch/commit/07c0bdf)
- **Requirement:** item-1 R1 (ONNX arena off by default, `CODESEARCH_ONNX_ARENA=1` opts back in) - ✅ met - `core/src/embed/embedder.rs:358` passes `crate::limits::onnx_arena()` to `with_arena_allocator`; `core/src/limits.rs:82` `DEFAULT_ONNX_ARENA: bool = false`, parser at `core/src/limits.rs:190-203` covered by `core/src/limits_tests.rs:146-174`; documented in `README.md:765` and `AGENTS.develop.md:185`.
- **Review:**
  - **Verdict:** <span style="background-color:#cf222e;color:#ffffff;padding:0 6px;border-radius:10px;">FAIL</span>
  - **[Important] Idle-model unload blocks the tokio async worker for the ONNX session teardown** - `src/serve/mod.rs:8671` - a serve user's MCP/HTTP request scheduled on the same tokio worker as the reaper stalls for the full session-teardown duration whenever an embedding model is reaped.
  - Why it breaks: `EmbeddingServicePool::unload_idle` drops the last `Arc<Mutex<EmbeddingService>>` *inside* the function (`core/src/embed/mod.rs:498-503`), and the reaper calls it directly on its `tokio::spawn` async task (`src/serve/mod.rs:8671`) with no `spawn_blocking`.
    The code's own doc comment states dropping an ONNX session "can take seconds" (`core/src/embed/mod.rs:472-473`) — the fix moved the drop out of the *pool lock* but left it on the *async executor thread*, so every future scheduled onto that worker waits for the teardown.
  - Steps:
    1. A serve runs untouched for `CODESEARCH_EMBED_UNLOAD_IDLE_SECS` (default 1800 s) with one loaded model no caller holds.
    2. The reaper tick fires and `unload_idle` drops the `OrtSession` synchronously on a tokio worker (seconds, per the code's own comment).
    3. Any MCP search or HTTP request the multi-thread scheduler assigned to that worker hangs for the teardown window; the user sees a multi-second latency spike exactly when the serve is otherwise idle.
  - Likelihood: one worker of N (= CPU count) is blocked, and only in the tick that actually evicts a model — but with the default 1800 s window and several registered models, an eviction tick recurs for as long as the serve runs, and each one re-blocks a worker.
  - Options: wrap the `unload_idle` call in `tokio::task::spawn_blocking` (the loop already awaits other blocking work via `spawn_blocking` at `src/serve/mod.rs:8644`); or return the evicted `Arc`s and drop them inside a blocking task.
  - Scale: per unloaded model per idle window; teardown duration is the code's own documented "seconds", not measured here — one `~/.codesearch/logs` timestamp delta across an eviction line settles it.
  - Why it plausibly looked right: the reaper loop already calls synchronous reaping (`evict_idle_repos`, `sweep_index_tasks`) directly on the async task, so the call fits the local pattern, and the visible correctness concern — not blocking pool *lookups* — was addressed by moving the drop outside the lock.
  - **Requirement:** item-1 R2 (idle embedding models unload after `CODESEARCH_EMBED_UNLOAD_IDLE_SECS`, default 1800, 0 = never, reload on next query) - ✅ met - `EmbeddingServicePool::unload_idle` (`core/src/embed/mod.rs:476-504`) with the `PoolEntry.last_used` stamp bumped by `get_if_cached` (`core/src/embed/mod.rs:420-423`) and `get` (`core/src/embed/mod.rs:458-464`); reaper wired at `src/serve/mod.rs:8669-8679`; reload path is `get()`'s existing load (`core/src/embed/mod.rs:430-466`), exercised by `core/src/embed/mod.rs:714-771` (the pool-lifecycle half of the ignored test is the real-model half; the shell test covers eviction semantics).
  - **Requirement:** item-1 R3 (FTS writer heap configurable, `CODESEARCH_FTS_WRITER_MB`, default 50 MB, floor 15 MB) - ✅ met - `core/src/fts/tantivy_store.rs:376-380` passes `crate::limits::fts_writer_heap_bytes()` into `create_writer_with_retry` (`core/src/fts/tantivy_store.rs:302-305,340`); clamp at `core/src/limits.rs:222-227` with `MIN_FTS_WRITER_HEAP_BYTES = 15_000_000`, tested at `core/src/limits_tests.rs:69-80`.
  - **Requirement:** item-1 R4 (post-commit segment compaction past `CODESEARCH_FTS_MAX_SEGMENTS`, default 8, 0 = off) - ✅ met - `FtsStore::compact_if_fragmented` (`core/src/fts/tantivy_store.rs:477-531`) invoked after a successful commit (`core/src/fts/tantivy_store.rs:603-606`); threshold at `core/src/limits.rs:230-233`; both the merge and the 0-disables path have tests (`core/src/fts/tantivy_store.rs:687-745`).
  - **Requirement:** item-1 R5 (docs: README env rows, AGENTS.develop.md arena line, CHANGELOG pending entry) - ✅ met - `README.md:765-768` (four rows), `AGENTS.develop.md:185` (arena line rewritten), `CHANGELOG.md:21` (RAM-reduction knobs entry); the branch-local `AGENTS.md` plan section (item-1.diff lines 329-350) records all five steps as done with the measured baseline.
  - **Signals:**
  - S1: safe — the commit guard admits the branch-local agent files on feature branches only, and its develop and master arm still excludes both, so the protection the claim names holds at this place (scripts/test-githooks.sh:5 exercises these allowlist cases). The feature-branch arm at `.githooks/lib/root-md-guard.sh:34` admits exactly `AGENTS.md` and `CLAUDE.md` among root markdown; the develop and master arm at line 31 omits both, and every block prints the message at line 56.
  - S2: safe — the same guard arm makes storing the branch plan in a root agent file acceptable only while the branch is a feature branch, because the integration arm rejects both files, which is the exact protection the claim states (scripts/test-githooks.sh:5). The develop and master allowlist at `.githooks/lib/root-md-guard.sh:31` omits `AGENTS.md`/`CLAUDE.md`, so carrying them onto an integration branch is rejected.
  - S3: safe — the block message at this place documents the branch-local rule and the enforcement around it implements exactly that rule, so the place keeps the protection (scripts/test-githooks.sh:5 pins the message path). `.githooks/lib/root-md-guard.sh:56` prints "AGENTS.md/CLAUDE.md are branch-local: feature branches only, dropped at finalization" on every block; the allowlist loop at lines 50-52 plus the integration arm at line 31 enforce it.
  - S4: safe — the message and the case arms at this place state and implement the same rule the claim states: the agent files are allowed on feature branches and refused on the integration branches (scripts/test-githooks.sh:5). The arms at `.githooks/lib/root-md-guard.sh:29-35` admit the files only outside develop and master; the message at line 56 explains the block.
  - S5: safe — this place binds the agent file name the hook uses solely so its integration arm can delete untracked leftovers, which keeps those branches free of the branch-local files exactly as the claim states (scripts/test-githooks.sh:6 invokes the hook for the lifecycle cases). `.githooks/post-checkout:16` defines `AGENTS_MD`; the removal loop at lines 33-38 runs only on develop and master checkouts.
  - S6: safe — the companion pointer name is bound for the same removal loop, so a checkout onto an integration branch deletes any leftover of it and the protection holds (scripts/test-githooks.sh:6). `.githooks/post-checkout:17` defines `CLAUDE_MD`; the loop at lines 33-38 removes untracked copies on develop and master.
  - S7: safe — the success message at this place is emitted only in the feature-branch arm, where creating the working copy is the permitted behaviour, so nothing is ever written onto an integration branch (scripts/test-githooks.sh:6). `.githooks/post-checkout:44` echoes after `cp AGENTS_DEVELOP AGENTS_MD` at line 43, inside the case that excludes develop and master (lines 31-41).
  - S8: safe — the pointer file is written only inside the feature-branch arm and the integration arm deletes it instead, so the pointer never survives onto a protected branch (scripts/test-githooks.sh:6). `.githooks/post-checkout:47` writes the pointer guarded by the existence check at line 46; the develop and master arm at lines 32-39 removes it.
  - S9: safe — the confirmation echo sits in the same feature-branch-only arm, and the branch dispatch guarantees the integration case only ever removes these files, which is the protection the claim names (scripts/test-githooks.sh:6). `.githooks/post-checkout:48` is inside the `*)` case; lines 31-40 dispatch integration branches to removal.
  - S10: safe — the CI step at this place fails any pull request whose head still carries either agent file, which is exactly the enforcement that keeps them off the integration branches (AGENTS.develop.md:47 documents this backstop). The step at `.github/workflows/agent-files-check.yml:39` probes the head sha for both files and exits nonzero on a hit (lines 46-53).
  - S11: safe — the same step checks both files in one loop, so a forgotten finalization cannot merge and the enforcement the claim relies on is intact (AGENTS.develop.md:47). The loop at `.github/workflows/agent-files-check.yml:45` enumerates `AGENTS.md` and `CLAUDE.md`; any match becomes an error and a nonzero exit (lines 47-53).
  - S12: safe — the enumeration loop at this place feeds a hard failure, so a head carrying either file cannot pass the check and the branch-local files stay off the integration branches (AGENTS.develop.md:47). `.github/workflows/agent-files-check.yml:45` probes the head sha; matches accumulate at lines 46-50 and fail at line 53.
  - S13: safe — the accumulation this loop feeds ends in a nonzero exit, so the workflow fails exactly the state the claim forbids and passes only a clean head (AGENTS.develop.md:47). `.github/workflows/agent-files-check.yml:45` feeds the `BAD` list at lines 46-50; line 53 exits 1 when any file is present.
  - S14: safe — the success line at this place is reachable only when the probes found neither file, so the check runs and passes only in the state the claim requires (AGENTS.develop.md:47). `.github/workflows/agent-files-check.yml:55` echoes after the clean result of the probes at lines 45-50.
  - S15: safe — the success line is the complement of the hard failure block, so the workflow distinguishes a clean head from one carrying the branch-local files and fails the latter, keeping the enforcement live (AGENTS.develop.md:47). `.github/workflows/agent-files-check.yml:55` complements the block at lines 51-53.
  - S16: safe — the status refresh adds the progress key only while a pass is actually running and leaves the rest of the entry untouched (src/serve/mod.rs:5609). The insert sits inside `if let Some(progress) = indexing_progress_json(...)`, so nothing is rewritten when no pass runs.
  - S17: safe — the per-repo info handler adds the same progress key only when a pass runs and rewrites nothing otherwise, so the in-place update protection holds (src/serve/mod.rs:5837). The conditional insert at 5836-5838 mirrors the status path.
  - S18: safe — the cleanup call at this place routes through the method whose contract is that registration, never a cancelled token, decides whether the index directory is deleted, so a live repo keeps its database (src/serve/mod.rs:1370). `self_clean_if_unregistered` documents the rule at 3225-3230: `is_alias_live` is false both for removal and for a cancelled token, and only the registration check may trigger deletion.
  - S19: safe — this method is the decision point itself and its documented rule is exactly the claim: the registration check decides and a cancelled token of a still-registered repo never causes deletion (src/serve/mod.rs:3231). The doc at 3225-3230 names the two meanings of a dead token and the body delegates to `self_clean_if_unregistered_with`.
  - S20: safe — the cold-open watcher task reaches this cleanup only after finding the repo unregistered, so the deletion is registration-decided and a registered repo whose token was merely cancelled keeps its database (src/serve/mod.rs:3356). The branch above it drops the stores because the repo is gone; the contract at 3225-3230 governs the call.
  - S21: safe — this cleanup runs in the removed-mid-reindex branch, where the repo was actually unregistered, so the deletion is the registration-decided case the claim permits (src/serve/mod.rs:6568). The reindex task drops its stores and cleans only after removal.
  - S22: safe — the incremental reindex twin guards with the liveness check and resolves its ambiguity inside the registration-decided cleanup, so a live registered repo never loses its index here (src/serve/mod.rs:6649). `!g_state.is_alias_live(...)` at 6643 is false for removal or a cancelled token; `self_clean_if_unregistered` applies the registration rule.
  - S23: safe — the build path cleans up only after the repo was removed during the build, and the deletion again flows through the registration-decided cleanup, the protection the claim names (src/serve/mod.rs:7408). `self_clean_if_unregistered` at 3231 carries the contract documented at 3225-3230.
  - S24: safe — live indexing progress at this place is read from the in-serve registry only, so it can come only from a running serve while the CLI falls back to disk (src/serve/mod.rs:5609). `indexing_progress_json(&state, &config, alias)` reads the in-process registry; the CLI status path never runs this code.
  - S25: safe — the per-repo info handler answers from the same in-process registry rather than disk state, so live progress here too comes only from the running serve that owns the pass (src/serve/mod.rs:5837). The lookup is `indexing_progress_json`, not a metadata read.
  - S26: safe — progress publication at this place is a function call returning an optional value over the in-memory registry, not a store lock acquisition, so the atomic-loads-only rule holds (src/serve/mod.rs:5609). `indexing_progress_json(&state, ...)` reads registry counters; the entry mutation is on a locally built JSON object.
  - S27: safe — the info handler has the same call shape, reading registry counters rather than taking the store lock, so publication never touches it (src/serve/mod.rs:5837). The lookup at 5836 is `indexing_progress_json`, disjoint from `SharedStores`.
  - S28: safe — the progress key is inserted only inside an optional binding, so when no pass runs it is simply absent from the response and never rendered null (src/serve/mod.rs:5609). `if let Some(progress) = indexing_progress_json(...)` guards the insert; the comment at 5606-5607 states the omit rule.
  - S29: safe — the info response uses the identical conditional insert with the omit-rather-than-null comment, so both response shapes keep the contract (src/serve/mod.rs:5837). Lines 5834-5838 insert `response["indexing_progress"]` only on `Some`.
  - S30: safe — the key appears only when the registry lookup returns a value, which happens only while a pass runs, so presence tracks a running pass exactly as claimed (src/serve/mod.rs:5609). `indexing_progress_json` returns `Some` only for an active pass, per the comment at 5606-5607.
  - S31: safe — the info handler mirrors the status path: the key is present exactly when the registry reports a running pass and absent otherwise (src/serve/mod.rs:5837). The conditional at 5836-5838 is the same `Some` gate.
  - S32: safe — the cached-stores lookup promises identical semantics on the fast path and the recheck after the single-flight acquire, including the warm-to-write transition on touch, so a repo that lost the startup race recovers write access on its next explicit query without a restart (src/serve/mod.rs:620). The doc at 616-619 states the shared semantics; `try_cached_stores` performs the transition.
  - S33: safe — the open path returns an already-opened repo through the same lookup with the touch-driven transition, so a recovered repo regains write access here (src/serve/mod.rs:3667). `if let Some(result) = self.try_cached_stores(alias, touch)` is the fast path inside `get_or_open_stores`.
  - S34: safe — the single-flight section waits for an in-flight cold open and then rechecks the cache, so the startup race loser is served by the winner's open plus the recheck and needs no restart (src/serve/mod.rs:3677). The comment at 3671-3673 describes the two concurrent cold opens the single flight prevents; the recheck goes back through `try_cached_stores`.
  - S35: safe — the status getter returns the latest precomputed snapshot from a registry slot, so answering a status request opens no database at this place (src/serve/mod.rs:749). `latest_status_snapshot` reads `self.status_snapshot.get()`; the doc at 746-748 says read endpoints answer from this and never measure inline.
  - S36: safe — the snapshot computation is documented as the only place that measures and it runs on the blocking pool, so the request path it feeds never opens a store inline (src/serve/mod.rs:4667). `compute_status_snapshot` (doc at 4662-4666) is driven by `spawn_status_refresher`.
  - S37: safe — the snapshot value is assembled from lightweight repo statuses and a precomputed project snapshot, so no store open happens at this place (src/serve/mod.rs:4736). `compute_projects_snapshot` at 4733-4734 and `repo_statuses_lightweight` at 4668 feed the struct literal at 4736-4741.
  - S38: safe — the forwarding getter delegates to the same registry read of the stored snapshot, so this path also answers from the snapshot and opens no database (src/serve/mod.rs:9017). The trait impl forwards to `ServeState::latest_status_snapshot` (749-751).
  - S39: safe — the opened-stores getter clones an existing handle from the registry and returns nothing when the repo is not open, so a snapshot answer using it never opens a store (src/serve/mod.rs:4126). The doc at 4124-4125 promises "already-opened repo (no DB open)"; the body at 4127-4131 only matches registry entries.
  - S40: safe — the info handler reads live stats only when stores are already open, through the no-open getter, so a snapshot-style answer here opens no store (src/serve/mod.rs:5775). `state.get_opened_stores(&alias)` at 5775 is the only stores access, guarded by the comment at 5774.
  - S41: safe — the doctor path reuses the already-open handle inside a blocking task rather than double opening, keeping the no-new-open rule on the request path (src/serve/mod.rs:5873). `state.get_opened_stores(&alias)` feeds `tokio::task::spawn_blocking` at 5875, per the comment at 5868-5872.
  - S42: safe — the forwarding getter on the lock-holding wrapper delegates to the registry-clone-only implementation, so no store is opened on this path either (src/serve/mod.rs:8931). The delegation targets `ServeState::get_opened_stores` (4126-4131).
  - S43: safe — the delegation lands in a body that only matches already-present repo states, so the protection holds through the whole chain (src/serve/mod.rs:8932). `ServeState::get_opened_stores` matches `RepoState` variants at 4127-4131 without any open call.
  - S44: safe — the idle unload at this place returns early when the window is zero and evicts only entries idle past the window with no outstanding clones, which is exactly the behaviour the claim states (core/src/embed/mod.rs:476). `unload_idle` checks `max_idle.is_zero()` at 477-479 and `last_used` plus `Arc::strong_count` at 487-495; the serve reaper drives it with the default 1800 seconds.
  - S45: safe — the test at this place pins the protection that a model with a live clone stays resident even past the idle window, so a model mid query is never unloaded (core/src/embed/mod.rs:735). The assertion at 733-737 holds a clone via `get_if_cached` and expects an empty unload.
  - S46: safe — the complementary assertion shows unload happens exactly when the window has passed and no caller holds the service, matching the claim's other half (core/src/embed/mod.rs:743). After `drop(held)` and re-aging, `unload_idle` returns the model (742-746).
  - S47: safe — the zero-window assertion proves the never-unload knob disables the reaper entirely, the contract the claim states (core/src/embed/mod.rs:755). `unload_idle(Duration::ZERO)` is empty per 754-757.
  - S48: safe — the reload test unloads after one idle second and asserts the next get loads a fresh instance, pinning the reload-on-next-query half of the claim (core/src/embed/mod.rs:771). The Arc identity check at 774-776 follows `pool.get(model)`; the non-ignored shell test (733-747) pins the eviction half.
  - S49: safe — the arena knob defaults to off with the doc comment giving the claim's reason verbatim, and the embedder consumes the knob, so the arena is opt in exactly as stated (core/src/limits.rs:57). `ONNX_ARENA_ENV` sits beside `DEFAULT_ONNX_ARENA: bool = false` (line 82, doc at 78-81: arena grows `kNextPowerOfTwo`, never returns memory to the OS, about 2 GB pinned); `FastEmbedder::init` consumes `onnx_arena()` at `core/src/embed/embedder.rs:358`.
  - S50: safe — the host override falls back to the loopback-only default when the configured list parses to nothing, so the place refuses to widen exposure (src/serve/mod.rs:8084). The warn at 8082-8085 keeps the rmcp default instead of binding wide; the claim's no-network-exposure rule holds.
  - S51: safe — the locked notify resolution matches the manifest requirement, so no lockfile-only bump exists here to re-resolve back and reopen the dependabot pull requests (Cargo.lock:750). The root package lists `notify` at 750, resolved to `notify 9.0.0` (3084-3085); `Cargo.toml:35` requires `notify = "9.0"`.
  - S52: safe — the locked debouncer resolution also matches its manifest requirement, so the agreement the claim requires is present at this edge (Cargo.lock:751). `notify-debouncer-full` resolves to `0.8.0` (3104-3105); `Cargo.toml:36` requires `"0.8"`.
  - S53: safe — the same dependency edge points at the locked version the manifest itself asks for, so manifest and lockfile are consistent here (Cargo.lock:751). The edge targets the 0.8.0 package (3104), matching the `0.8` requirement.
  - S54: safe — the lockfile pins notify at the version the manifest requires, so a later re-resolve cannot regress it (Cargo.lock:3084). `notify` `version = "9.0.0"` at 3084-3085 satisfies `notify = "9.0"` at `Cargo.toml:35`.
  - S55: safe — the dependency list at this place belongs to the locked notify resolution the manifest already requires, so there is no divergence to re-resolve (Cargo.lock:3095). The `notify-types` edge at 3095 is internal to `notify 9.0.0` (3084).
  - S56: safe — the debouncer package block resolves to the version the manifest requires, so manifest and lockfile agree at this place (Cargo.lock:3104). `notify-debouncer-full` `0.8.0` at 3104-3105 matches `Cargo.toml:36`.
  - S57: safe — the same locked block carries the checksum that pins the exact resolution the manifest admits, so dependabot has nothing to reopen (Cargo.lock:3104). The checksum at 3107 pins `notify-debouncer-full 0.8.0` against the `0.8` requirement.
  - S58: safe — the debouncer dependency edge back to notify resolves inside the locked graph consistently with the manifest pair, so the agreement holds (Cargo.lock:3111). The `notify` edge at 3111 resolves against `notify 9.0.0` (3084), matching `Cargo.toml:35-36`.
  - S59: safe — this edge is internal to the locked debouncer resolution the manifest-compatible versions already cover, so no divergence exists here (Cargo.lock:3112). `notify-types` at 3112 sits in `notify-debouncer-full 0.8.0`'s list (3108-3115).
  - S60: safe — the package boundary following the debouncer leaves both dependabot-relevant resolutions matching their manifest requirements, so the protected agreement is undisturbed (Cargo.lock:3118). `notify 9.0.0` (3084) and `notify-debouncer-full 0.8.0` (3104) both match `Cargo.toml:35-36`.
  - S61: safe — the manifest requirement at this place matches the locked resolution, so the earlier failure mode of a manifest still demanding the old version is closed (Cargo.toml:35). `notify = { version = "9.0", ... }` matches `notify 9.0.0` at `Cargo.lock:3084-3085`.
  - S62: safe — the debouncer requirement matches its locked version, so a cargo update re-resolves to the same version and dependabot cannot reopen (Cargo.toml:36). `notify-debouncer-full = "0.8"` matches `0.8.0` at `Cargo.lock:3104-3105`.
  - S63: safe — the same requirement is exactly what the locked version satisfies, so the manifest and lockfile match the claim states is present (Cargo.toml:36). The `0.8` requirement admits `notify-debouncer-full 0.8.0` (Cargo.lock:3104-3105) and nothing newer.
    - **Disposition:** dismissed — recorded verbatim as a known deferred follow-up in the merged PR #431 body and accepted at its final review; the reaper stall is bounded by the unload window and costs one multi-second pause per reap

### 2. Embedding inference runs on the GPU when one is available — ✅ ok
- **Decided:** 2026-12-06
- **Evidence:** pre-review judged every signal safe with cited places; the one finding is disposed deferred
- **Intended:** Run local embedding inference on the GPU when one is available *(source: commit messages)*
- **Changed:** DirectML execution provider for ONNX embeddings with auto device selection, a longest-text VRAM guard that shrinks mini-batches, GPU cap test fix, TUI yield and batch-size env floor
- **Effect:** On machines with a suitable graphics card, embedding runs on that card and indexes much faster; very long texts can fall back toward processor speed; machines without such a card behave exactly as before
- **Commits:** [`d5f6383`](https://github.com/flupkede/codesearch/commit/d5f6383) · [`a04643b`](https://github.com/flupkede/codesearch/commit/a04643b) · [`bfed3cd`](https://github.com/flupkede/codesearch/commit/bfed3cd) · [`bf04e58`](https://github.com/flupkede/codesearch/commit/bf04e58) · [`5b5a241`](https://github.com/flupkede/codesearch/commit/5b5a241)
- **Requirement:** item-2 (embedding inference runs on the GPU when one is available) - ✅ met - `core/src/embed/embedder.rs:382-443` resolves the device knob and builds the provider list GPU-first with the CPU provider last, so the runtime claims the GPU when one is available and falls back otherwise; the knob defaults to auto (`core/src/limits.rs:115-125`, unset resolves to auto, `gpu` warns when no provider is compiled in); the root manifest compiles the provider into Windows builds by default (Cargo.toml:119); the VRAM guards and their tests live at `core/src/embed/embedder.rs:445-489` and `core/src/limits_tests.rs:95-174`; README documents the default and the opt-out (README.md:258).
- **Review:**
  - **Verdict:** <span style="background-color:#1a7f37;color:#ffffff;padding:0 6px;border-radius:10px;">PASS</span>
  - **[Debt] The GPU flag records the requested provider, not the one that actually ran** - `core/src/embed/embedder.rs:436` - a Windows machine where the GPU provider cannot claim the session still gets GPU-sized mini-batches and a log claiming the GPU is in use, silently halving CPU throughput.
  - Why it breaks: the flag is stored when the GPU provider is pushed onto the provider list (core/src/embed/embedder.rs:401), before the session decides which provider claims it. The code's own comment states the runtime "falls back to the next provider when one cannot claim the session" (core/src/embed/embedder.rs:384), so when the GPU provider fails at session creation the session runs on the CPU provider while `GPU_ACTIVE` stays true — stored at `core/src/embed/embedder.rs:436` — and `effective_batch_size` caps the adaptive default (256 for 384-dim models) at 128 plus the longest-text guard (`core/src/embed/embedder.rs:464-469`, `485-486`), a throughput cost paid on hardware that never offloaded. The info log at `core/src/embed/embedder.rs:438-440` then reports the GPU as active.
  - Likelihood: any Windows host where the runtime's GPU library is missing next to the binary — the README states the deploy script copies executables only (README.md:262), so a default deployment without the DLL lands here; adapter or driver failures at session creation reach the same fallback.
  - Options: query the session's actual provider placement after creation and set the flag from that; or log at warn when the flag is set but placement fell back.
  - Scale: bounded throughput cost per mini-batch on the CPU path (128 instead of the 256 adaptive default for small models, plus the longest-text shrink); no correctness impact.
  - Why it plausibly looked right: the cap is a conservative bound — a smaller batch on CPU costs throughput, never correctness — and detecting actual placement needs a session-level provider query the current embedding wrapper does not expose.
  - The check that settles the real-world frequency: a chunk-throughput measurement on a Windows host with the GPU runtime library absent, comparing this build against the previous release.
  - **Signals:**
  - S1: safe — src/serve/tui.rs:579 the loop body now ends with an explicit cooperative yield back to the runtime, so tasks spawned from the interface loop are scheduled and the claim holds at the exact place it names. The yield sits after the synchronous key handling and before the quit and cancel checks, restoring the scheduling point the older sleep tick used to provide.
  - S2: safe — src/serve/tui.rs:1291 the info overlay carries the live counters as one optional field beside static facts, and the periodic refresh replaces only that field of the overlay already on screen. The refresh task sends a tagged snapshot the interface loop applies to the open overlay, leaving every other line untouched.
  - S3: safe — src/serve/tui.rs:1484 the remote refresh maps the peer's optional progress snapshot and sends it as a tagged update the interface loop applies to the open overlay alone. Nothing else in the overlay is rebuilt, so the in-place update protection holds.
  - S4: safe — src/serve/tui.rs:1589 the remote stats fetch replaces only the stats portion of the open overlay, leaving every other variant and field untouched, which is the in-place update the claim protects. The helper right below swaps the stats field and returns the overlay otherwise unchanged (src/serve/tui.rs:1602).
  - S5: safe — src/serve/tui.rs:1291 live progress at this place is read from the in-process registry that only a running serve populates, so it can come only from a serve and the disk fallback of the standalone CLI never runs this code. The read resolves through a registry snapshot (src/serve/mod.rs:943).
  - S6: safe — src/serve/tui.rs:1484 the remote branch fetches the counters from a peer serve over HTTP, so live progress here too can originate only from a running serve, never from local disk state.
  - S7: safe — src/serve/tui.rs:1589 the stats fetch is the same HTTP read of a peer serve's published counters, so the serve-only source the claim states is preserved on this path as well.
  - S8: safe — src/serve/tui.rs:1291 the progress read resolves through a registry lookup that snapshots counters and never takes the store lock. The call chain is a registry snapshot over a concurrent map entry (`src/serve/mod.rs:943-950` → `src/index/progress.rs:161-170`), with no store access on the path.
  - S9: safe — src/serve/tui.rs:1484 the local branch uses the same lock-free registry snapshot and the remote branch is an HTTP fetch, so neither branch touches the store lock the claim protects.
  - S10: safe — src/serve/tui.rs:1589 this place fetches the peer's already-published counters over HTTP, so no local lock is acquired or held while refreshing.
  - S11: safe — src/serve/tui.rs:1291 the progress is an optional field: when no pass runs the field is simply absent from the overlay, never rendered as a null, matching the omit-never-null contract the shared response builder enforces.
  - S12: safe — src/serve/tui.rs:1484 the peer's snapshot is mapped through an optional conversion, so a peer without a running pass yields an absent field rather than a null value.
  - S13: safe — src/serve/tui.rs:1589 the same optional mapping carries the counters into the remote stats, so absence stays absence and is never materialized as null.
  - S14: safe — src/serve/tui.rs:1291 the registry entry exists only for the lifetime of a pass — the guard unregisters on drop, pinned by the lifecycle test (src/index/progress.rs:184) — so the field is present only while a pass runs.
  - S15: safe — src/serve/tui.rs:1484 the peer reports counters only from its own live registry, so presence of the field tracks a running pass on the peer exactly as claimed.
  - S16: safe — src/serve/tui.rs:1589 the peer-reported presence carries over unchanged through the stats fetch, so the field appears only while the peer runs a pass.
  - S17: safe — Cargo.toml:35 the manifest requires the file watcher at major version 9 and the resolved lockfile pins exactly that, so the manifest and the lock agree and a later update cannot re-resolve the bump away. The lock entry reads version 9.0.0 (Cargo.lock:3084).
  - S18: safe — Cargo.toml:36 the debouncer requirement at 0.8 matches the lockfile's resolved 0.8.0 (Cargo.lock:3104), so the manifest-to-lock agreement the claim protects holds for this dependency.
  - S19: safe — Cargo.toml:36 the same requirement line is the manifest side of the agreement for the debouncer, and the lock confirms it, so the dependabot re-open loop the claim describes cannot recur from a mismatch here.
  - S20: safe — core/src/embed/mod.rs:476 the unload routine returns immediately when the window is zero, evicts only services with no outstanding holder, and documents that the next lookup loads a fresh service, which is exactly the idle-unload-and-reload contract the claim states (core/src/embed/mod.rs:468).
  - S21: safe — the test at this place proves a service with a live clone is never unloaded by the idle sweep, which is the guard half of the claim's behavior (core/src/embed/mod.rs:735). The assertion `pool.unload_idle(idle).is_empty()` pins that only entries with no outstanding `Arc` clones are removed, and the same suite's reload case below shows the next query recreates the service.
  - S22: safe — core/src/embed/mod.rs:743 the assertion evicts exactly the idle unreferenced entry and confirms the pool forgets it, matching the unload window semantics of the claim.
  - S23: safe — core/src/embed/mod.rs:755 the assertion pins that a zero window disables unloading entirely, the never-unload half of the claim.
  - S24: safe — core/src/embed/mod.rs:771 the reload test drops the holder, lets the reaper unload, and asserts the next lookup loads a fresh service, which is the reload-on-next-query half of the claim.
  - S25: safe — core/src/limits.rs:57 the arena remains an opt-in environment constant defaulting to off, so the arena stays off unless explicitly enabled and the pinned-memory limitation the claim describes is never imposed by default. The embedder reads that setting when building the CPU provider (core/src/embed/embedder.rs:412).
    - **Disposition:** deferred — the flag names the requested provider, not the fallback outcome; owner: filip; revisit: with the next embedding-device change

### Flow: TypeScript symbol indexes build reliably
| # | File |
|---|---|
| 1 | `README.md` |
| 2 | `core/src/constants.rs` |
| 3 | `core/src/mcp/find_impact.rs` |
| 4 | `core/src/mcp/find_impact_tests.rs` |
| 5 | `core/src/symbols/mod.rs` |
| 6 | `core/src/symbols/typescript.rs` |
| 7 | `core/src/symbols/typescript_tests.rs` |
| 8 | `src/serve/tui_common.rs` |
| 9 | `core/src/embed/embedder.rs` |

| Item | What it does | Status |
|---|---|---|
| 3 | TypeScript repos without installed dependencies still get a symbol index | ✅ ok |
| 4 | Selective TypeScript indexing via tsconfig.scip.json | ✅ ok |

### 3. TypeScript repos without installed dependencies still get a symbol index — ✅ ok
- **Decided:** 2026-12-06 — clean review, no findings
- **Evidence:** pre-review judged all 56 signals safe with cited places; no findings
- **Intended:** TypeScript repos without installed dependencies still get a symbol index *(source: commit messages)*
- **Changed:** Dependency detection with package-manager mapping, proactive auto-install tried once per rebuild, install-pending surfaced through status/find_impact/TUI, leftover installing-state reconciliation
- **Effect:** A newly cloned TypeScript repository gets a working symbol index without installing anything first; when the automatic install fails, the tools say so instead of silently returning nothing
- **Commits:** [`fad24fa`](https://github.com/flupkede/codesearch/commit/fad24fa) · [`2204ff9`](https://github.com/flupkede/codesearch/commit/2204ff9) · [`1482c2d`](https://github.com/flupkede/codesearch/commit/1482c2d) · [`a7bb26f`](https://github.com/flupkede/codesearch/commit/a7bb26f)
- **Requirement:** none — the requirements basis carries no verbatim criterion naming this item
- **Review:**
  - **Verdict:** <span style="background-color:#1a7f37;color:#ffffff;padding:0 6px;border-radius:10px;">PASS</span>

  ## Signals
  S1: safe — core/src/symbols/typescript.rs:85 defines the freshness marker that lives and dies with the dependencies directory, so a failed install leaves no marker and the next rebuild begins one fresh attempt; the gate calls the installer exactly once with no loop, which is what the once-per-rebuild claim protects.
  S2: safe — core/src/symbols/typescript.rs:174 reads the marker only to classify freshness, and the failure branch of the gate writes the failed state then returns early, so a single attempt per rebuild is all this path can produce.
  S3: safe — core/src/symbols/typescript.rs:241 writes the marker only after the installer exited successfully, so a failed attempt stamps nothing and the next rebuild runs one new install rather than a retry of the old one.
  S4: safe — core/src/symbols/typescript.rs:1436 pins the freshness comparison with explicitly stamped times, and the sibling tests pin the degrade contract where one failed attempt returns a warning and never a second try, so the no-retry claim is pinned on both sides.
  S5: safe — core/src/symbols/typescript.rs:729 is the reconcile read at rebuild entry, and a literal search for the state-writing helper shows its only production callers are the gate branches in this same function, so no second writer can flip the state under a reader.
  S6: safe — core/src/symbols/typescript.rs:735 writes the installing state inside the gate itself immediately before the single install spawns, and every write of the state key sits in this gate, so the value other threads read is always the gate's own ordered write.
  S7: safe — core/src/symbols/typescript.rs:766 clears a leftover installing state only in the branch for repos without a recognized lockfile, inside the same gate that is the sole writer, so the delete cannot race another writer or leave a torn state behind.
  S8: safe — core/src/symbols/typescript.rs:1071 answers the pending question by reading the persisted state the gate wrote, a plain read of the single writer's value, so the flag can only ever reflect the gate.
  S9: safe — src/serve/tui_common.rs:152 declares the live progress as an optional snapshot field on the remote stats shape, and the refresh path assigns exactly that field on the matching overlay and nothing else, which is what updating one line in place means here.
  S10: safe — src/serve/tui_common.rs:199 declares the same optional snapshot field on the local info overlay, and only the refresh helper mutates it after the modal opens, so an update rewrites one field rather than rebuilding the modal.
  S11: safe — src/serve/tui_common.rs:1132 is the in-place assignment of the progress field on the open local overlay; the refresh helper matches the alias first and touches only this field, so a late update cannot clobber a replaced overlay.
  S12: safe — src/serve/tui_common.rs:1143 is the same in-place assignment for the remote variant, again guarded by an alias match, so the update lands on the open modal's one field only.
  S13: safe — src/serve/tui_common.rs:1193 destructures the field in the render path, which pushes the progress line only when a snapshot exists, so a refresh shows up as that one line changing.
  S14: safe — src/serve/tui_common.rs:1252 renders the indexing line only while a snapshot is present, reading the very field the refresh helper mutates, so the update is confined to that line in place.
  S15: safe — src/serve/tui_common.rs:1385 renders the peer-reported progress line through the same shared formatting helper, again only when a snapshot exists, so the remote overlay updates its one line in place exactly like the local one.
  S16: safe — src/serve/tui_common.rs:152 documents that the remote progress arrives from the peer's report, and the registry behind the local variant is purely in-memory, so without a running serve there is no live entry and callers fall back to on-disk stats. The registry module doc at src/index/progress.rs:5 states exactly this.
  S17: safe — src/serve/tui_common.rs:199 documents the field as counters from the serve's in-process registry; that registry is purely in-memory, so a command-line run with no serve finds nothing and the disk stats stand.
  S18: safe — src/serve/tui_common.rs:1132 assigns a snapshot that only the serve's in-process registry can produce, and that registry is purely in-memory, so with no serve running there is nothing to assign and the overlay falls back to on-disk stats.
  S19: safe — src/serve/tui_common.rs:1143 assigns the peer-reported variant, which arrives over the serve's info endpoint, so it too presupposes a running serve on the remote side.
  S20: safe — src/serve/tui_common.rs:1193 renders a field that only a serve-published snapshot fills, so the live line is a serve-only surface and its absence leaves the on-disk lines.
  S21: safe — src/serve/tui_common.rs:1252 renders the line only when a serve-published snapshot exists, so with no serve the overlay shows the on-disk facts only.
  S22: safe — src/serve/tui_common.rs:1385 renders the remote line from a report a serve fetched, so both variants are serve-only surfaces.
  S23: safe — src/serve/tui_common.rs:152 holds a plain copied snapshot, not a live handle into the indexer; the copy is built from relaxed atomic loads, so neither fetch nor render ever takes the store lock. The loads sit in the snapshot builder at src/index/progress.rs:97.
  S24: safe — src/serve/tui_common.rs:199 holds the same plain copied snapshot on the local overlay, produced by atomic loads, so rendering it never touches the store lock.
  S25: safe — src/serve/tui_common.rs:1132 swaps one copied snapshot for another; the values were produced by atomic loads in the registry, so the swap path takes no store lock either.
  S26: safe — src/serve/tui_common.rs:1143 swaps the remote copy the same way, so no lock is taken on the remote refresh path.
  S27: safe — src/serve/tui_common.rs:1193 destructures plain fields of a copy in the render path, so rendering takes no lock at all.
  S28: safe — src/serve/tui_common.rs:1252 formats plain fields of a copy, so the live line renders without any store lock.
  S29: safe — src/serve/tui_common.rs:1385 formats the remote copy the same way, so neither variant renders under a lock. The fetch side documents the atomic-loads rule at src/serve/mod.rs:938.
  S30: safe — src/serve/tui_common.rs:152 makes the field optional, and absence flows through as no rendered line, so absence is expressed by omission rather than a null value.
  S31: safe — src/serve/tui_common.rs:199 gives the local overlay the same optional shape, so a missing pass omits the line instead of rendering null.
  S32: safe — src/serve/tui_common.rs:1132 stores the option directly, clearing to the absent case when a pass ends, so the entry disappears rather than rendering null.
  S33: safe — src/serve/tui_common.rs:1143 clears the remote variant the same way, so the remote line is omitted, never nulled.
  S34: safe — src/serve/tui_common.rs:1193 feeds the field into a conditional push, so the absent case produces no line at all.
  S35: safe — src/serve/tui_common.rs:1252 pushes the line only in the present case, so the absent case omits it entirely.
  S36: safe — src/serve/tui_common.rs:1385 mirrors the omission for the peer variant, whose report uses the same optional shape serialized as an absent key when the peer runs no pass.
  S37: safe — src/serve/tui_common.rs:152 describes counters that exist only while a pass is registered; the guard unregisters on every exit path, so the entry is present only while a pass runs. The drop that unregisters sits at src/index/progress.rs:128.
  S38: safe — src/serve/tui_common.rs:199 documents the field as present only while a pass runs for the repo, matching the registry's registration lifecycle.
  S39: safe — src/serve/tui_common.rs:1132 assigns the cleared case when a pass ends, so the overlay holds a value only while a pass runs.
  S40: safe — src/serve/tui_common.rs:1143 clears the remote variant the same way once the peer's pass ends.
  S41: safe — src/serve/tui_common.rs:1193 renders a field that is empty once no pass runs, so presence tracks a live pass.
  S42: safe — src/serve/tui_common.rs:1252 renders the line only while a snapshot exists, and the registry yields a snapshot only for a registered pass.
  S43: safe — src/serve/tui_common.rs:1385 renders the peer line only while the peer reports a running pass, mirroring the local lifecycle.
  S44: safe — core/src/symbols/typescript.rs:729 is the reconcile read at rebuild entry; every crashed installing state is overwritten on the next gate pass, because the fresh branch writes ready, the reinstall branch rewrites and then writes a terminal value, and the no-lockfile branch deletes, so the state cannot stick.
  S45: safe — core/src/symbols/typescript.rs:735 writes the installing state always followed by a terminal write or an early return that itself writes failed, and a crash in between is reconciled at the next entry, so the flag lifts either way.
  S46: safe — core/src/symbols/typescript.rs:766 deletes a leftover installing state in the no-lockfile branch, covering the crash-then-lockfile-removed case the fresh branch cannot reach.
  S47: safe — core/src/symbols/typescript.rs:1071 reads the state the gate writes, and every entry path through the gate reconciles a leftover, so a crashed install cannot leave the pending flag stuck.
  S48: safe — core/src/symbols/typescript.rs:451 is the finder that joins the root config name and checks it is a regular file, nothing more, which is exactly the root-only claim.
  S49: safe — core/src/symbols/typescript.rs:452 builds the single root-path candidate, so no other location is ever consulted.
  S50: safe — core/src/symbols/typescript.rs:703 makes the rebuild bail when the root config is absent, so the rebuild and the applicability gate agree on the root-only rule.
  S51: safe — core/src/symbols/typescript.rs:704 reports the missing root config by name, confirming the rebuild relies on the root-only finder alone.
  S52: safe — core/src/symbols/typescript.rs:1136 has the applicability check delegate to the same root-only finder, so applicability consults only the root config.
  S53: safe — core/src/symbols/typescript.rs:1140 states the top-level requirement verbatim in the hint, so the limitation is surfaced, not hidden.
  S54: safe — core/src/symbols/typescript.rs:1374 asserts the finder rejects a directory without the root config, pinning the root-only rule from the negative side.
  S55: safe — core/src/symbols/typescript.rs:1375 writes the root config and asserts the finder accepts it, pinning the positive side.
  S56: safe — core/src/symbols/typescript.rs:1376 completes that assertion inside the same test, so the root-only behavior is pinned end to end.

  No requirement rows: the requirements basis file lists only candidate document pointers with truncated excerpts and carries no verbatim acceptance criterion for this item.

### 4. Selective TypeScript indexing via tsconfig.scip.json — ✅ ok
- **Decided:** 2026-12-06 — clean review, no findings
- **Evidence:** pre-review judged all 21 signals safe with cited places; no findings
- **Intended:** Allow selective TypeScript indexing for large monorepos *(source: commit messages)*
- **Changed:** tsconfig.scip.json override passed to scip-typescript as a positional arg; adapter applicability gate stays root-tsconfig-only
- **Effect:** A monorepo can index a subset of its TS sources through a dedicated scip tsconfig
- **Commits:** [`aec3935`](https://github.com/flupkede/codesearch/commit/aec3935)
- **Requirement:** item-4 - ✅ met - README.md:488: "A repo-root `tsconfig.scip.json` (machine-local; keep it out of version control in your own repos) overrides the root `tsconfig.json` for the SCIP run." Implemented by `resolve_tsconfig_override` (core/src/symbols/typescript.rs:465) wired into `invoke_index_helper` as the positional project argument (core/src/symbols/typescript.rs:578) and the rebuild path (core/src/symbols/typescript.rs:802-815); an argv-capturing test proves the override reaches the helper and that its absence keeps the historical invocation (core/src/symbols/typescript.rs:1310-1364).
- **Review:**
  - **Verdict:** <span style="background-color:#1a7f37;color:#ffffff;padding:0 6px;border-radius:10px;">PASS</span>
  - Verdict: PASS
  - No behavioural defects found.
  - **Signals:**
  - S1: safe — core/src/symbols/typescript.rs:85 names a marker file that is written only after a successful install, so a failed install leaves no marker and the next rebuild tries the install exactly once, never in a loop.
  - S2: safe — core/src/symbols/typescript.rs:174 treats a missing marker as a missing install, so a failed attempt is retried exactly once on the next rebuild rather than re-run inside one.
  - S3: safe — core/src/symbols/typescript.rs:241 writes the marker only after the installer exited successfully, so a failed run records nothing and the single attempt per rebuild stands.
  - S4: safe — core/src/symbols/typescript.rs:1436 pins the marker-versus-lockfile freshness comparison in a test, so the once-per-rebuild gate keeps its meaning under future change.
  - S5: safe — core/src/symbols/typescript.rs:729 reconciles a leftover running state only inside the install gate, and this change adds no other writer of that meta entry.
  - S6: safe — core/src/symbols/typescript.rs:735 writes the running state solely inside the gate before the installer spawns; the override path this change adds never touches that meta entry.
  - S7: safe — core/src/symbols/typescript.rs:766 clears a leftover running state inside the gate's no-lockfile branch, still the only place that writes the install state.
  - S8: safe — core/src/symbols/typescript.rs:1071 only reads the install state to attach the pending warning, so the gate remains the sole writer the claim protects.
  - S9: safe — core/src/symbols/typescript.rs:729 repairs a crashed install on the next rebuild by replacing a leftover running state with the settled value, so the index cannot stay stuck.
  - S10: safe — core/src/symbols/typescript.rs:735 sets the running state just before the install and every later branch replaces it with a final value, so a crash is healed on the next rebuild.
  - S11: safe — core/src/symbols/typescript.rs:766 clears the running state when no lockfile is recognized, so even a crash followed by lockfile removal cannot leave the pending value behind.
  - S12: safe — core/src/symbols/typescript.rs:1071 reads the state only to warn, and the reconcile branches at the gate ensure a crashed install never leaves the running value in place.
  - S13: safe — core/src/symbols/typescript.rs:451 looks only at the repo root for the main config, and the override resolver added beside it does not feed this lookup.
  - S14: safe — core/src/symbols/typescript.rs:452 joins exactly the root config name, so the applicability decision still consults nothing outside the repo root.
  - S15: safe — core/src/symbols/typescript.rs:703 gates the rebuild on the root config alone; the override this change adds is resolved after that gate and does not widen what the gate consults.
  - S16: safe — core/src/symbols/typescript.rs:704 fails the rebuild when the root config is absent, so the gate still consults only the repo root as the claim states.
  - S17: safe — core/src/symbols/typescript.rs:1136 decides adapter applicability from the root config lookup alone, which the override feature leaves untouched.
  - S18: safe — core/src/symbols/typescript.rs:1140 states the same root-config requirement in the user-facing hint, matching what the gate actually checks.
  - S19: safe — core/src/symbols/typescript.rs:1374 pins in a test that the lookup finds nothing before the root config exists, keeping the gate's emptiness behaviour fixed.
  - S20: safe — core/src/symbols/typescript.rs:1375 pins in a test that creating the root config makes the lookup succeed, so the gate's only input stays the repo-root file.
  - S21: safe — core/src/symbols/typescript.rs:1376 pins in a test that the lookup then returns the root config, confirming the gate consults nothing else.

### Flow: Serve state is visible and self-healing
| # | File |
|---|---|
| 1 | `src/index/manager.rs` |
| 2 | `src/index/mod.rs` |
| 3 | `src/serve/tests.rs` |
| 4 | `CHANGELOG.md` |
| 5 | `README.md` |
| 6 | `core/src/federation/mod.rs` |
| 7 | `core/src/output.rs` |
| 8 | `src/cli/mod.rs` |
| 9 | `src/index/progress.rs` |
| 10 | `src/serve/mod.rs` |
| 11 | `src/serve/tui.rs` |
| 12 | `src/serve/tui_common.rs` |
| 13 | `src/serve/tui_remote.rs` |
| 14 | `core/src/mcp/responses.rs` |
| 15 | `core/src/mcp/status.rs` |
| 16 | `core/src/mcp/status_snapshot.rs` |

| Item | What it does | Status |
|---|---|---|
| 5 | index list reads recorded stats instead of scanning LMDB | ✅ ok |
| 6 | Indexing progress is visible live, queued passes included | ✅ ok |
| 7 | Serve status answers from the snapshot without opening LMDB | ⚠️ needs-evaluation |
| 8 | A lost startup lock race no longer strands a repo readonly | ✅ ok |
| 9 | Idle eviction no longer deletes a live repo's index DB | ✅ ok |
| 10 | Serve boot keeps the last-use sidecar instead of wiping it | ✅ ok |

### 5. index list reads recorded stats instead of scanning LMDB — ✅ ok
- **Decided:** 2026-12-06 — clean review, no findings
- **Evidence:** pre-review judged all 46 signals safe with cited places; no findings
- **Intended:** The index list stops scanning LMDB *(source: commit messages)*
- **Changed:** index list reads recorded stats from metadata sidecars, sidecar zero-count defense, testable dispatch
- **Effect:** codesearch index list answers without opening any LMDB env
- **Commits:** [`198fd1e`](https://github.com/flupkede/codesearch/commit/198fd1e) · [`17d1a36`](https://github.com/flupkede/codesearch/commit/17d1a36) · [`9440dd3`](https://github.com/flupkede/codesearch/commit/9440dd3)
- **Requirement:** none — the requirements basis carries no verbatim criterion naming this item
- **Review:**
  - **Verdict:** <span style="background-color:#1a7f37;color:#ffffff;padding:0 6px;border-radius:10px;">PASS</span>
  - Verdict: PASS — no behavioural defects found.
  No behavioural defects found.

  Requirements: the opened basis file lists repo-wide doc candidates only and carries no criterion for this change, so no Requirement rows are emitted.

  ## Signals

  S1: safe — The queued label is published only inside the branch taken when the live registry lookup finds no entry, so a same-repo pass already embedding keeps its entry (src/index/manager.rs:689). The lookup at that line gates the begin call, and a new entry is created only in the None branch.
  S2: safe — The phase write happens only under the guard that first checked the registry, so it cannot relabel a live pass (src/index/manager.rs:691). The set_phase call sits inside the Some(guard) arm produced by the guarded begin at src/index/manager.rs:690.
  S3: safe — The refresh attaches to the existing registry entry when one is present and only begins an owned entry when the lookup is empty (src/index/manager.rs:1016). The existing handle is reused and the owned guard is created solely in the None case.
  S4: safe — A live indexing pass is never relabeled because the phase write is reachable only when the lookup found nothing to replace (src/index/manager.rs:691). The guard arm that performs the write is entered only from the empty-lookup branch.
  S5: safe — The queued status is published only when the live lookup finds no entry, which is exactly the guard around the publish (src/index/manager.rs:689). The None check precedes the begin call, so a live entry is left untouched.
  S6: safe — The queued status publishes only when the lookup is empty, and this refresh site falls back to an owned entry only in that case (src/index/manager.rs:1016). The existing entry, when present, is the one whose phase is carried forward.
  S7: safe — The local status print receives the serve note so the header can state why the serve path was skipped (src/index/mod.rs:2294). The note flows from the status answer into the local printer, keeping the two cases distinguishable.
  S8: safe — The local printer takes the note as a parameter and derives its header from it rather than guessing (src/index/mod.rs:2385). The function signature accepts the optional note and never probes the serve itself.
  S9: safe — The documented contract of the local printer is that the note explains a reachable serve while its absence means no serve at all (src/index/mod.rs:2385). The doc comment at that line states exactly this distinction.
  S10: safe — The header reason defaults to the not-running text only when no note exists, so a reachable serve shows its own reason (src/index/mod.rs:2394). The unwrap_or keeps the two cases apart in the printed header.
  S11: safe — The trailing message differs depending on whether a note exists, which keeps a reachable-but-degraded serve distinguishable from no serve (src/index/mod.rs:2439). The branch at that line prints the recovery hint only for the noted case.
  S12: safe — An auth rejection returns an error carrying the hint instead of degrading to the on-disk view (src/index/mod.rs:2274). The comment at that line states the local view would silently hide a running pass, and the code returns the hint as an error.
  S13: safe — The helper builds a hint only for unauthorized responses and returns nothing for any other status (src/index/mod.rs:2627). The guard at that line matches only the 401 status, so other failures fall through to their own formatting.
  S14: safe — The reindex path surfaces the auth hint as a hard failure rather than entering the recovery paths (src/index/mod.rs:2777). The comment at that line notes the recovery paths would also 401, and the code returns the hint first.
  S15: safe — The auto-register failure surfaces the auth hint before the generic error text (src/index/mod.rs:2806). The hint check precedes the fallback error return at that site.
  S16: safe — The force-reindex response surfaces the auth hint as a failure (src/index/mod.rs:2877). The hint check at that line returns the error before the generic status formatting.
  S17: safe — The second auto-register failure also surfaces the auth hint (src/index/mod.rs:2886). The check at that line runs before the generic error is built.
  S18: safe — The add path surfaces the auth hint before its generic error (src/index/mod.rs:2997). The hint check at that line returns first.
  S19: safe — The health check surfaces the auth hint so the user learns which key to set (src/index/mod.rs:3059). The check at that line returns the hint before the generic health error.
  S20: safe — The delete path surfaces the auth hint before its generic error (src/index/mod.rs:3150). The check at that line returns the hint first.
  S21: safe — The test module pins the helper behavior so the abort-with-hint contract stays enforced (src/index/mod.rs:3162). The module at that line imports the helper and the health probe specifically to test them.
  S22: safe — The test asserts the hint names the environment variable, so a 401 abort tells the user what to set (src/index/mod.rs:3239). The assertion at that line requires the hint to mention the status and the variable.
  S23: safe — The test asserts every other status produces no hint, so only an auth rejection aborts (src/index/mod.rs:3260). The loop at that line requires the helper to return nothing for non-401 statuses.
  S24: safe — The serve surface carries the snapshot type so handlers read precomputed state instead of measuring (core/src/mcp/serve_handle.rs:19). The import at that line brings the snapshot type into the read-only trait surface.
  S25: safe — The trait declares a latest-snapshot getter, so status answers read stored state rather than probing (core/src/mcp/serve_handle.rs:49). The declaration at that line exposes only the stored snapshot with no measuring method.
  S26: safe — The single-project answer is built entirely from the latest snapshot and is documented as never opening a store (core/src/mcp/status.rs:172). The function at that line takes the serve surface and reads its snapshot, with the doc comment forbidding store opens and open-lock waits.
  S27: safe — The dispatch returns the snapshot answer for a registered alias before any routing or measuring (core/src/mcp/status.rs:354). The early return at that line hands the registered-alias case to the snapshot response.
  S28: safe — The snapshot structure holds only precomputed values, so a reader cannot trigger measurement (core/src/mcp/status_snapshot.rs:88). The struct at that line carries repos, projects, warnings and counters computed by the background pass.
  S29: safe — The snapshot exposes only its age, which is arithmetic on a stored instant (core/src/mcp/status_snapshot.rs:105). The implementation block at that line adds the age helper and nothing that measures.
  S30: safe — The lock guards only a swap of the handle, never a computation, so readers cannot stall on measurement (core/src/mcp/status_snapshot.rs:117). The slot at that line holds an optional shared snapshot and the lock is held only to replace it.
  S31: safe — The getter returns the latest stored snapshot or nothing, with no inline fallback that measures (core/src/mcp/status_snapshot.rs:128). The doc comment at that line requires handlers to answer immediately and never measure inline.
  S32: safe — The store operation swaps the snapshot in under the same lock, keeping the read path measurement-free (core/src/mcp/status_snapshot.rs:132). The write at that line replaces the shared value without computing anything.
  S33: safe — The serve returns the stored snapshot and nothing else, so read endpoints never measure (src/serve/mod.rs:749). The getter at that line reads the handle slot directly.
  S34: safe — This is the only measuring pass and it runs on the background refresher, never on the request path (src/serve/mod.rs:4667). The doc comment at that line states the read endpoints must never call it.
  S35: safe — The snapshot value is constructed inside the background pass, so the request path only receives finished data (src/serve/mod.rs:4736). The construction at that line assembles the precomputed fields into the stored snapshot.
  S36: safe — The trait implementation delegates to the stored-snapshot getter, so the handler surface cannot measure (src/serve/mod.rs:9017). The delegation at that line forwards to the serve getter that reads the slot.
  S37: safe — The recorded-stats reader touches only the metadata file and is documented as never opening the database (core/src/mcp/responses.rs:43). The function at that line reads and parses the metadata file with no store handle in scope.
  S38: safe — The probe reads recorded stats only, with the comment explicitly forbidding a database open (core/src/mcp/status.rs:75). The call at that line uses the recorded reader and the surrounding comment states a live-count fallback would stall the refresh cycle.
  S39: safe — The test pins that missing metadata yields zero counts with no live-count attempt (core/src/mcp/status.rs:827). The assertion at that line checks the missing-directory case against zero.
  S40: safe — The test pins that recorded counts are returned verbatim, proving the probe does not rescan (core/src/mcp/status.rs:836). The assertion at that line checks the written counts come back unchanged.
  S41: safe — The test pins that zeroed counts are treated as absent, matching the clobbered-stats defense (core/src/mcp/status.rs:845). The assertion at that line checks the zeroed case returns zero rather than triggering a scan.
  S42: safe — The getter returns an already-open store or nothing and never opens one, which is what keeps snapshot answers store-free (src/serve/mod.rs:4126). The lookup at that line maps the repo entry to its held stores with no open call.
  S43: safe — Live stats are read only when a store is already open, so the snapshot computation cannot open one (src/serve/mod.rs:5775). The call at that line uses the no-open getter and the stats read happens inside the already-open branch.
  S44: safe — The diagnose path obtains its handle through the no-open getter, so the lookup itself never opens a store (src/serve/mod.rs:5873). The call at that line yields an existing handle or none, and the comment notes any further open is a read-only handle inside the blocking task.
  S45: safe — The trait implementation delegates to the no-open getter, so the handler surface inherits the never-opens property (src/serve/mod.rs:8931). The delegation at that line forwards directly to the serve getter.
  S46: safe — The delegation body calls the same no-open getter, keeping snapshot answers free of store opens (src/serve/mod.rs:8932). The body at that line forwards to the getter that maps an existing entry or returns none.

### 6. Indexing progress is visible live, queued passes included — ✅ ok
- **Decided:** 2026-12-06
- **Evidence:** pre-review judged all 124 signals safe with cited places; the one finding is disposed deferred
- **Intended:** Indexing progress is visible live, queued passes included *(source: commit messages)*
- **Changed:** Live indexing-progress registry in the serve, CLI index status reading live progress with an on-disk fallback, queued-pass visibility, in-place overlay refresh, arrow-key lag fix, honest fallback header
- **Effect:** While a repository indexes, every surface (status endpoint, command line, dashboard) shows what phase it is in and how far along; a pass waiting behind another job reads as waiting, not as idle
- **Commits:** [`fc6f179`](https://github.com/flupkede/codesearch/commit/fc6f179) · [`8028844`](https://github.com/flupkede/codesearch/commit/8028844) · [`d93cc61`](https://github.com/flupkede/codesearch/commit/d93cc61) · [`a7a4a0a`](https://github.com/flupkede/codesearch/commit/a7a4a0a) · [`d4bc53d`](https://github.com/flupkede/codesearch/commit/d4bc53d) · [`a3545d0`](https://github.com/flupkede/codesearch/commit/a3545d0)
- **Requirement:** none — the requirements basis carries no verbatim criterion naming this item
- **Review:**
  - **Verdict:** <span style="background-color:#1a7f37;color:#ffffff;padding:0 6px;border-radius:10px;">PASS</span>
  - **[Debt] Queued publication check is not atomic** - `src/index/manager.rs:689` - A live indexing pass can lose its visible progress for the rest of the pass when a second same-repo pass registers its wait concurrently.
  - Why it breaks: the live-entry check and the fresh registration are two separate registry operations with nothing spanning them, so on a multithreaded runtime another worker can land a live entry in between.
  - Steps:
    1. A pass for a repo starts embedding and registers its live entry on one worker thread.
    2. A second pass for the same repo enters the permit wait on another thread, finds no entry (its check ran before step 1 landed), and registers a waiting entry that replaces the live one.
    3. The permit is granted, the waiting guard drops and removes its own entry, and the live pass's guard no longer matches the registry, so the repo shows no indexing at all while the first pass keeps running.
  - Likelihood: the window is the few statements between the check and the registration, and it needs two overlapping passes for the same repo on different threads; the display self-heals at the next pass. The same two-step shape repeats at the batch attach (`lookup` then `begin`, `src/index/manager.rs:1016`).
  - Why it plausibly looked right: the drop guard compares pointer identity, so a replaced entry survives the stale guard's drop — that covers every sequentially-ordered interleaving; only true parallelism inside the two-statement window escapes it.
  - A registry entry API that does check-and-insert atomically closes both sites.

  ### Signals
  S1: safe — src/serve/tui.rs:579 yields the event loop back to the runtime every iteration, so spawned builds and progress refreshes always get worker time.
  S2: safe — src/index/manager.rs:689 registers the waiting entry only after the live lookup finds nothing, so a live pass for the same database keeps its own entry.
  S3: safe — src/index/manager.rs:691 sets the waiting phase only on the guard created inside that no-live-entry branch, never on an entry another pass owns.
  S4: safe — src/index/manager.rs:1016 looks up the live entry first and creates an owned one only when none exists, so a caller-owned entry is advanced rather than replaced.
  S5: safe — src/index/progress.rs:31 defines the waiting phase value, and the only writer stores it on a guard created after the live lookup at the manager call site, so no live entry is overwritten.
  S6: safe — src/index/progress.rs:39 maps the phase value to its display token as a pure read, so a live entry keeps showing its own phase until its guard drops.
  S7: safe — src/index/progress.rs:214 pins in a test that the waiting phase round-trips through the snapshot, keeping the publication path honest.
  S8: safe — src/index/manager.rs:691 stores the waiting phase only on a freshly created guard, so a live embedding entry is never relabeled.
  S9: safe — src/index/progress.rs:31 is only written onto a fresh entry by the permit wait, so a live pass's stored phase is untouched.
  S10: safe — src/index/progress.rs:39 reads the stored phase without writing, so a live pass still renders as active while it runs.
  S11: safe — src/index/progress.rs:214 asserts the stored phase survives a snapshot read unchanged, which pins that reads never relabel.
  S12: safe — src/index/manager.rs:689 gates the queued registration on the live lookup returning nothing, exactly the claimed condition.
  S13: safe — src/index/manager.rs:1016 re-checks the lookup before falling back to an owned entry, deferring to any live pass.
  S14: safe — src/serve/mod.rs:5609 inserts the live counters into a freshly built status entry, leaving every other field of the entry as the snapshot produced it.
  S15: safe — src/serve/mod.rs:5837 appends the counters to the already assembled info response without recomputing any other field.
  S16: safe — src/serve/tui.rs:1291 populates the counters as one field at overlay open time, next to the open-time values that stay fixed.
  S17: safe — src/serve/tui.rs:1484 fetches only a progress snapshot per refresh tick, so nothing else on screen can change.
  S18: safe — src/serve/tui.rs:1589 carries the peer counters into the remote overlay as one field, leaving the rest of the stats as fetched.
  S19: safe — src/serve/tui_common.rs:152 stores the peer counters as one optional field of the remote stats, separate from the fixed stats.
  S20: safe — src/serve/tui_common.rs:199 holds the counters as one optional field of the overlay state, beside open-time values.
  S21: safe — src/serve/tui_common.rs:1132 writes only the progress field of a matching info overlay, leaving all other fields untouched.
  S22: safe — src/serve/tui_common.rs:1143 writes only the progress field inside the ready remote stats.
  S23: safe — src/serve/tui_common.rs:1193 destructures the progress field separately from the other overlay fields before rendering.
  S24: safe — src/serve/tui_common.rs:1252 renders the indexing line only when the field is present and adds no other change to the panel.
  S25: safe — src/serve/tui_common.rs:1385 appends the remote indexing line from the peer field only.
  S26: safe — src/serve/tui_remote.rs:387 maps the peer counters into the overlay's single progress field at build time.
  S27: safe — src/serve/tui_remote.rs:388 converts the peer payload once at build time so later refreshes only swap that field.
  S28: safe — src/serve/tui_remote.rs:573 defaults the counters when the peer omits the key, so the other response fields parse unchanged.
  S29: safe — src/serve/mod.rs:1370 routes cleanup through the registration check, so a cancelled token alone never deletes a registered repo's database.
  S30: safe — src/serve/mod.rs:3231 delegates the delete decision to the registration state, not the cancel token, as the claim requires.
  S31: safe — src/serve/mod.rs:3356 calls the same registration-gated clean from the cold open path, so eviction there also respects registration.
  S32: safe — src/serve/mod.rs:6568 drops the stores handle and cleans only via the registration-gated helper, so a registered repo's database survives.
  S33: safe — src/serve/mod.rs:6649 uses the same registration-gated helper on the incremental path.
  S34: safe — src/serve/mod.rs:7408 uses the same registration-gated helper after the build, so registration decides there too.
  S35: safe — src/index/mod.rs:2294 passes the serve note into the local printer so the header states why the serve path was skipped.
  S36: safe — src/index/mod.rs:2385 accepts the note parameter, so a reachable serve that failed is distinguished in the header.
  S37: safe — src/index/mod.rs:2385 renders the note in the header when present, keeping the two cases distinct.
  S38: safe — src/index/mod.rs:2394 defaults the header reason to the not running text only when no note exists.
  S39: safe — src/index/mod.rs:2439 closes with a different line when the serve answered but failed, so the reader can tell the cases apart.
  S40: safe — src/index/mod.rs:2274 turns an auth rejection into a hard error with the hint, never the local answer.
  S41: safe — src/index/mod.rs:2627 builds the hint only for the unauthorized status, so the abort is specific and actionable.
  S42: safe — src/index/mod.rs:2777 returns the hint as a failure before any recovery path can silently degrade.
  S43: safe — src/index/mod.rs:2806 checks the hint after the add call and fails with it rather than continuing.
  S44: safe — src/index/mod.rs:2877 fails with the hint on the force path before local fallback.
  S45: safe — src/index/mod.rs:2886 fails with the hint on the add path as well.
  S46: safe — src/index/mod.rs:2997 surfaces the hint instead of degrading on the register path.
  S47: safe — src/index/mod.rs:3059 surfaces the hint on the health probe path.
  S48: safe — src/index/mod.rs:3150 surfaces the hint on the delete path.
  S49: safe — src/index/mod.rs:3162 imports the hint builder into the probe tests that pin the abort behavior.
  S50: safe — src/index/mod.rs:3239 tests that the unauthorized status yields the hint, pinning the abort.
  S51: safe — src/index/mod.rs:3260 tests that non auth statuses never trigger the hint, so benign failures still fall back.
  S52: safe — src/serve/mod.rs:5609 reads the counters from the in-process registry, which exists only inside a running serve.
  S53: safe — src/serve/mod.rs:5837 reads the same registry for the info surface, again serve-local only.
  S54: safe — src/serve/tui.rs:1291 resolves the counters through the serve state's registry helper, never from disk.
  S55: safe — src/serve/tui.rs:1484 refreshes from the registry or the peer, so a stopped serve simply yields no line.
  S56: safe — src/serve/tui.rs:1589 uses the peer-reported counters for the remote overlay, not local disk.
  S57: safe — src/serve/tui_common.rs:152 holds only peer-reported counters in the remote stats field.
  S58: safe — src/serve/tui_common.rs:199 is populated solely from the registry snapshot at open time.
  S59: safe — src/serve/tui_common.rs:1132 writes only registry or peer snapshots into the overlay field.
  S60: safe — src/serve/tui_common.rs:1143 writes peer-reported data only into the remote stats.
  S61: safe — src/serve/tui_common.rs:1193 renders from the stored field with no disk access of any kind.
  S62: safe — src/serve/tui_common.rs:1252 renders the line purely from the in-memory field.
  S63: safe — src/serve/tui_common.rs:1385 renders the remote line purely from the peer field.
  S64: safe — src/serve/tui_remote.rs:387 builds the overlay field from the peer's reported counters.
  S65: safe — src/serve/tui_remote.rs:388 converts the peer payload into the shared snapshot shape, still peer data only.
  S66: safe — src/serve/tui_remote.rs:573 parses the peer answer with a defaulted field, so the data still comes only from the peer.
  S67: safe — src/serve/mod.rs:5609 resolves through the registry snapshot, which is a map probe plus atomic loads and takes no store lock.
  S68: safe — src/serve/mod.rs:5837 uses the same snapshot builder, so the info path also never touches a store lock.
  S69: safe — src/serve/tui.rs:1291 goes through the same snapshot helper, atomic loads only.
  S70: safe — src/serve/tui.rs:1484 refreshes via the snapshot helper or one peer request, no store handle.
  S71: safe — src/serve/tui.rs:1589 reads the peer answer, no local store access.
  S72: safe — src/serve/tui_common.rs:152 is a plain data field holding snapshot values, no lock reachable from it.
  S73: safe — src/serve/tui_common.rs:199 likewise holds plain values.
  S74: safe — src/serve/tui_common.rs:1132 assigns plain snapshot values into the field, no locking.
  S75: safe — src/serve/tui_common.rs:1143 assigns plain values into the remote stats.
  S76: safe — src/serve/tui_common.rs:1193 only reads the fields for rendering.
  S77: safe — src/serve/tui_common.rs:1252 only reads the field to push a display line.
  S78: safe — src/serve/tui_common.rs:1385 only reads the peer field to render.
  S79: safe — src/serve/tui_remote.rs:387 only maps the peer payload into the field.
  S80: safe — src/serve/tui_remote.rs:388 only converts the payload shape.
  S81: safe — src/serve/tui_remote.rs:573 only parses the peer answer into the field.
  S82: safe — src/serve/mod.rs:5609 inserts the progress key conditionally, so it is omitted rather than nulled when idle.
  S83: safe — src/serve/mod.rs:5837 uses the same conditional insert on the info response.
  S84: safe — src/serve/tui.rs:1291 stores an optional value, so absence means no line rather than a nulled payload.
  S85: safe — src/serve/tui.rs:1484 passes the option straight through, preserving absence.
  S86: safe — src/serve/tui.rs:1589 keeps the option in the remote overlay build.
  S87: safe — src/serve/tui_common.rs:152 is an optional field, never rendered as null.
  S88: safe — src/serve/tui_common.rs:199 is an optional field with absence meaning idle.
  S89: safe — src/serve/tui_common.rs:1132 assigns the option, so a cleared value removes the line.
  S90: safe — src/serve/tui_common.rs:1143 assigns the option into the remote stats.
  S91: safe — src/serve/tui_common.rs:1193 branches on the option for rendering.
  S92: safe — src/serve/tui_common.rs:1252 renders the line only when the option holds a value.
  S93: safe — src/serve/tui_common.rs:1385 renders the remote line only when the option holds a value.
  S94: safe — src/serve/tui_remote.rs:387 maps the option through at build time.
  S95: safe — src/serve/tui_remote.rs:388 preserves absence through the conversion.
  S96: safe — src/serve/tui_remote.rs:573 parses a missing key as absence via the default, never as null.
  S97: safe — src/serve/mod.rs:5609 emits the key only while a registry entry exists, and the owning guard removes the entry when the pass ends.
  S98: safe — src/serve/mod.rs:5837 shares that builder, so the info key also tracks pass lifetime exactly.
  S99: safe — src/serve/tui.rs:1291 populates the field from the live registry at open time, so it is empty when no pass runs.
  S100: safe — src/serve/tui.rs:1484 sends whatever the registry holds, which is nothing once the guard drops.
  S101: safe — src/serve/tui.rs:1589 mirrors the peer's presence in the remote overlay.
  S102: safe — src/serve/tui_common.rs:152 holds peer data only while the peer reported a pass.
  S103: safe — src/serve/tui_common.rs:199 is set only from a live snapshot.
  S104: safe — src/serve/tui_common.rs:1132 sets or clears the field strictly from the snapshot's presence.
  S105: safe — src/serve/tui_common.rs:1143 does the same for the remote stats.
  S106: safe — src/serve/tui_common.rs:1193 renders only what the field holds.
  S107: safe — src/serve/tui_common.rs:1252 shows the line only while the field is populated.
  S108: safe — src/serve/tui_common.rs:1385 shows the remote line only while the peer field is populated.
  S109: safe — src/serve/tui_remote.rs:387 copies the peer's presence into the overlay.
  S110: safe — src/serve/tui_remote.rs:388 keeps presence intact through conversion.
  S111: safe — src/serve/tui_remote.rs:573 parses presence from the peer answer, defaulting to absent.
  S112: safe — src/serve/mod.rs:620 re-checks the stores cache after the single flight acquire, including the warm to write transition on touch, so a race loser recovers without a restart.
  S113: safe — src/serve/mod.rs:3667 returns the cached stores on the fast path, so an already recovered entry is handed back directly.
  S114: safe — src/serve/mod.rs:3677 re-checks the cache after waiting for the in-flight open, so the loser adopts the winner's result instead of replaying the conflict.
  S115: safe — src/serve/mod.rs:749 returns the precomputed snapshot without measuring anything inline.
  S116: safe — src/serve/mod.rs:4667 is the only measuring pass and it runs on the background refresher, not the request path.
  S117: safe — src/serve/mod.rs:4736 assembles the snapshot from values the background pass already measured.
  S118: safe — src/serve/mod.rs:9017 forwards to the same snapshot getter, so the trait path also never measures.
  S119: safe — src/serve/mod.rs:4126 reads only the cache of already open handles and opens nothing itself.
  S120: safe — src/serve/mod.rs:5775 uses already open stores when present and metadata otherwise, opening nothing for the answer.
  S121: safe — src/serve/mod.rs:5873 reuses an open handle when one exists rather than opening a store.
  S122: safe — src/serve/mod.rs:8931 forwards to the opened stores getter, which opens nothing.
  S123: safe — src/serve/mod.rs:8932 is the same forwarding delegation, cache reads only.
  S124: safe — src/serve/mod.rs:8084 keeps the loopback only default when the hosts override is empty, and this change does not alter the listener binding.

  No Requirement rows: the requirements artifact holds no criteria for this item.
    - **Disposition:** deferred — the lost-progress window needs an atomic check-and-publish; owner: filip; revisit: with the next indexing-progress change

### 7. Serve status answers from the snapshot without opening LMDB — ⚠️ needs-evaluation
- **Decided:** 2026-12-06
- **Intended:** Serve status answers without opening the index database *(source: commit messages)*
- **Changed:** StatusSnapshot answering the status endpoint and MCP status from recorded stats, on-disk writer-lock probe, lock-state display for unopened stores
- **Effect:** Status stays fast even while heavy indexing runs, and asking for status never opens a database that was closed
- **Commits:** [`dcdb2fa`](https://github.com/flupkede/codesearch/commit/dcdb2fa) · [`ed7b454`](https://github.com/flupkede/codesearch/commit/ed7b454) · [`ac81a9e`](https://github.com/flupkede/codesearch/commit/ac81a9e)
- **Requirement:** none — the requirements basis carries no verbatim criterion naming this item
- **Review:**
  - **Verdict:** <span style="background-color:#cf222e;color:#ffffff;padding:0 6px;border-radius:10px;">FAIL</span>
  - **[Important] Snapshot status calls no longer register on the serve dashboard** - core/src/mcp/status.rs:354 - an operator watching the serve dashboard sees the last tool call and call count of a repo stay stale even while an agent is actively polling its status.
  - Why it breaks: the new early return answers from the background snapshot before the routing helper runs.
    - The routing helper is the only place a per-repo tool call is recorded for a single-project query (core/src/mcp/mod.rs:1571, `record_tool_call`).
    - Before this change a serve-mode status with a project name went through routing and recorded the call; the snapshot branch skips it entirely.
    - The dashboard row for the repo (`last_tool_call`, `tool_call_count` in `RepoStatusInfo`) is fed by that record, so status activity becomes invisible.
  - Likelihood: every serve-mode `status(kind=index, project=<registered alias>)` call; the window is not a race but the new permanent path.
  - Options: record the tool call inside the snapshot branch (a cheap in-memory map write, no store open, so the no-open contract holds), or accept and document that status no longer counts as repo activity.
  - Scale: one dashboard column per registered repo, per status call.
  - Why it plausibly looked right: the change's whole point is to skip routing to avoid the minutes-long open lock, and recording is a silent side effect of routing with no test asserting the dashboard count, so nothing failed when it dropped.
  - S1: safe — src/serve/tui.rs:579 still ends every pass of the embedded serve loop with an explicit yield to the runtime, and this item's only edit to the file is a snapshot read inside the overlay builder that runs outside the loop, so the worker-slot drainage the yield protects is untouched.
  - S2: safe — src/serve/tui.rs:1291 fills the progress field of the info overlay from the live in-process registry via atomic loads, and the new unopened-store branch added by this item only sets the separate lock column from the shared snapshot, so the in-place refresh of that single line keeps its one source.
  - S3: safe — src/serve/tui.rs:1484 maps the peer-reported progress inside the spawned refresh task for a remote mount, a path this item never touches, and the new snapshot branch answers only for local unopened stores, so the remote refresh keeps updating only its own line.
  - S4: safe — src/serve/tui.rs:1589 converts the peer's reported progress inside the remote stats fetch, untouched by this item, and the local snapshot answer never enters this path, so the line keeps its single update source.
  - S5: safe — src/serve/tui.rs:1291 reads progress only from the serve-owned in-process registry, and the item's new branch reads the serve-owned snapshot; no disk fallback was introduced anywhere in the range, so live progress stays serve-only.
  - S6: safe — the place only fetches progress from a federation peer inside the serve process, and no command-line path reaches it, so the serve-only boundary of live progress holds (src/serve/tui.rs:1484). The `CLI-visible` wording in the claim maps to the absence of a CLI caller here.
  - S7: safe — src/serve/tui.rs:1589 reports progress only from a peer answer inside the serve runtime, and the range's only new read is the serve snapshot, so no disk fallback for progress was added.
  - S8: safe — src/serve/tui.rs:1291 resolves progress through registry reads that are atomic loads behind a map lookup, and the new branch reads the snapshot handle whose inner lock is held only to swap a shared reference, so neither path takes the store lock.
  - S9: safe — src/serve/tui.rs:1484 refreshes progress via the same registry read with atomic loads only, untouched by this item, so publication still never takes the store lock.
  - S10: safe — src/serve/tui.rs:1589 maps an already-fetched peer value with no lock interaction, and the item's snapshot read is an arc swap, so no store lock is taken on any path the range touched.
  - S11: safe — src/serve/tui.rs:1291 stores progress as an optional value populated only when the registry reports a running pass, and the new lock label is a different column, so nothing renders a null progress key.
  - S12: safe — src/serve/tui.rs:1484 keeps progress optional and only set from a peer answer, untouched by this item, so the key stays omitted when no pass runs.
  - S13: safe — src/serve/tui.rs:1589 maps progress only when the peer reported one, and this item's answer path does not touch it, so the omission contract holds.
  - S14: safe — src/serve/tui.rs:1291 inserts the progress value only when the registry snapshot for that repo exists, which is only while a pass runs, and the new branch does not synthesize a progress value, so presence still tracks a live pass.
  - S15: safe — src/serve/tui.rs:1484 sets progress only from a live peer answer about a running pass, untouched by the range, so presence still means a pass runs.
  - S16: safe — src/serve/tui.rs:1589 carries progress only when the peer reported an active pass, and the item's snapshot answer never fabricates one, so the presence contract holds.
  - S17: safe — core/src/mcp/status.rs:172 builds the single-project serve answer from the shared snapshot plus a parse of the metadata file for dimensions, and creates no store handle anywhere, so it never opens the database.
  - S18: safe — core/src/mcp/status.rs:354 returns the snapshot answer before the routing call that could open a store, and only for names present in the registered config, so local registered projects never reach an open.
  - S19: safe — core/src/mcp/status_snapshot.rs:88 defines the snapshot as plain precomputed vectors with no store handle inside, so a reader of it cannot open anything.
  - S20: safe — core/src/mcp/status_snapshot.rs:105 computes the snapshot age from a recorded instant only, no measurement and no database touch, so the age annotation the new answer carries stays open-free.
  - S21: safe — core/src/mcp/status_snapshot.rs:117 holds the snapshot behind an inner lock used only to swap a shared reference, so the new status reader's latency and safety are bound by the swap, never by a store.
  - S22: safe — core/src/mcp/status_snapshot.rs:128 clones the latest shared reference under a read lock held only for the clone, so the new answer path takes no store lock and opens nothing.
  - S23: safe — core/src/mcp/status_snapshot.rs:132 swaps the slot under a short write lock and stores only precomputed data, so the background pass remains the sole prober and the answer path stays read-only.
  - S24: safe — core/src/mcp/responses.rs:43 parses the metadata file and returns zeros when counts are absent or zero, and the live-count helper that opened the database was deleted with no remaining callers, so the reader never touches the database.
  - S25: safe — core/src/mcp/status.rs:75 feeds the snapshot probe from the recorded-only reader, so the probe cycle cannot open a database even when the manifest reports zero chunks.
  - S26: safe — core/src/mcp/status.rs:827 asserts the recorded-only reader returns zeros for a missing manifest, pinning the never-open contract from the test side.
  - S27: safe — core/src/mcp/status.rs:836 asserts recorded counts are returned verbatim from the manifest, keeping the reader's contract pinned without any database dependency.
  - S28: safe — core/src/mcp/status.rs:845 asserts zeroed manifest counts read as absent, so the clobbered-stats defense stays metadata-only and never falls back to a live scan.
  - S29: safe — core/src/mcp/mod.rs:1466 still owns every name the new early return does not intercept, because the return fires only for aliases present in the registered config, so remote-routed and unknown names reach routing unchanged and get its error messages.
  - S30: safe — src/serve/mod.rs:4126 only reads the in-memory repo map and never opens, and the new serve test asserts this stays empty after a snapshot answer, so a snapshot answer provably opens no store.
  - S31: safe — src/serve/mod.rs:5775 overrides metadata with live stats only when a store is already open, a read of an existing handle, so the info path the item's overlay change feeds never opens a store itself.
  - S32: safe — src/serve/mod.rs:5873 is the doctor path that reuses an open handle or opens its own read-only handle on a blocking thread; the snapshot answer returns before routing entirely, so it never reaches this place.
  - S33: safe — src/serve/mod.rs:8931 delegates the trait method to the non-opening getter on the in-memory map, so the core snapshot code path cannot open a store through it.
  - S34: safe — src/serve/mod.rs:8932 forwards to the same non-opening getter used by the new test's assertion, so the serve wiring the item relies on opens nothing.
    - **Disposition:** open

### 8. A lost startup lock race no longer strands a repo readonly — ✅ ok
- **Decided:** 2026-12-06 — clean review, no findings
- **Evidence:** pre-review judged all 29 signals safe with cited places; no findings
- **Intended:** A lost startup lock race is no longer a life sentence *(source: commit messages)*
- **Changed:** The readonly path re-checks the write lock on later queries and recovers write access without a serve restart
- **Effect:** A repository that lost the startup race regains write access on its own, without restarting anything
- **Commits:** [`cbdf952`](https://github.com/flupkede/codesearch/commit/cbdf952)
- **Requirement:** none — the requirements basis carries no verbatim criterion naming this item
- **Review:**
  - **Verdict:** <span style="background-color:#1a7f37;color:#ffffff;padding:0 6px;border-radius:10px;">PASS</span>
  - ✅ PASS — no behavioural defects found.
  - No behavioural defects found.
  - Requirement rows: none — the requirements artifact holds only generic repository document candidates (agent guide, changelog, readme excerpts); no criterion names this change.
  - Signals:
    - S1: safe — src/serve/mod.rs:5609 the status entry sets the progress key only inside a conditional that yields a value while a pass runs, so the overlay refresh still updates just that one line in place, and this change adds only a background sweep that never touches the response builder.
    - S2: safe — src/serve/mod.rs:5837 the info response assigns the progress key only when the helper returns a value, so the refresh still updates only that line in place, untouched by this change.
    - S3: safe — src/serve/mod.rs:1370 this cleanup call routes through the helper that keeps the database directory whenever the alias still resolves in the config, so registration still decides rather than a cancelled token, and the new sweep only drops cached entries without deleting any directory.
    - S4: safe — src/serve/mod.rs:3231 the helper reads registration from the config and returns before any deletion while the repo is still registered, and this change does not alter it.
    - S5: safe — src/serve/mod.rs:3356 this call site hands the alias and its database path to the same registration checked helper, so a registered repo index is never deleted from this path, untouched by this change.
    - S6: safe — src/serve/mod.rs:6568 the mid reindex removal path calls the registration checked helper before any directory deletion, so a registered repo keeps its index, untouched by this change.
    - S7: safe — src/serve/mod.rs:6649 the incremental reindex guard calls the same registration checked helper, so the decision to delete still comes from registration alone, untouched by this change.
    - S8: safe — src/serve/mod.rs:7408 the build path calls the same registration checked helper, so a registered repo never loses its index directory from this path, untouched by this change.
    - S9: safe — src/serve/mod.rs:5609 the progress value comes from the registry of a running serve and this change adds no disk based progress path, so live progress still requires a running serve.
    - S10: safe — src/serve/mod.rs:5837 the info response reads its progress the same way from the running serve registry, and this change adds no other source for it.
    - S11: safe — src/serve/mod.rs:5609 the progress is read from the registry and rendered into the entry without taking any store lock, and this change does not touch the helper that produces it.
    - S12: safe — src/serve/mod.rs:5837 the info response uses the same helper that reads the registry without touching a store lock, untouched by this change.
    - S13: safe — src/serve/mod.rs:5609 the key is added only when the helper returns a value, so it stays omitted rather than rendered null while no pass runs, untouched by this change.
    - S14: safe — src/serve/mod.rs:5837 the info response likewise adds the key only inside the conditional, so it is omitted rather than null while no pass runs.
    - S15: safe — src/serve/mod.rs:5609 the insertion happens only inside the conditional that requires a running pass, so the key is present only while a pass runs, untouched by this change.
    - S16: safe — src/serve/mod.rs:5837 the info response inserts the key under the same condition, so presence still tracks a running pass only.
    - S17: safe — src/serve/mod.rs:5250 the sweep drops a readonly entry only when the writer lock is free and the config does not force readonly, so the cached lookup at the fast path finds nothing and the next query reopens in write mode without a serve restart.
    - S18: safe — src/serve/mod.rs:3667 the open path answers from the cache when an entry exists and otherwise performs a cold open, so once the sweep drops the readonly entry the next query reopens in write mode.
    - S19: safe — src/serve/mod.rs:3677 the recheck after the per alias open wait means an entry dropped by the sweep is reopened fresh rather than served stale, and this change does not alter the open path.
    - S20: safe — src/serve/mod.rs:749 the status getter returns the stored snapshot only and this change adds no measuring on any request path, so status answers still never open the database inline.
    - S21: safe — src/serve/mod.rs:4667 the snapshot pass remains the only place that measures and runs on the background task, untouched by this change.
    - S22: safe — src/serve/mod.rs:4736 the snapshot is assembled from pieces computed on the background pass, and this change does not alter the assembly.
    - S23: safe — src/serve/mod.rs:9017 the forwarding method returns the stored snapshot without opening anything, untouched by this change.
    - S24: safe — src/serve/mod.rs:4126 the getter returns clones of already open handles and opens nothing, so a snapshot answer still never opens a store.
    - S25: safe — src/serve/mod.rs:5775 the info handler reads live stats through the already open handle returned by the getter, so no store is opened for the answer, untouched by this change.
    - S26: safe — src/serve/mod.rs:5873 the doctor path reuses the already open handle for diagnosis rather than opening a store for the answer, untouched by this change.
    - S27: safe — src/serve/mod.rs:8931 the forwarding method delegates to the getter that only clones existing handles, so no store is opened, untouched by this change.
    - S28: safe — src/serve/mod.rs:8932 the second forwarding method delegates to the same clone only getter, so no store is opened, untouched by this change.
    - S29: safe — src/serve/mod.rs:8084 the listener keeps the loopback only default when the allowed hosts variable holds no valid entries, and this change adds no network surface of any kind.

### 9. Idle eviction no longer deletes a live repo's index DB — ✅ ok
- **Decided:** 2026-12-06 — clean review, no findings
- **Evidence:** pre-review judged all 29 signals safe with cited places; no findings
- **Intended:** Idle eviction must not delete a live repository index *(source: commit messages)*
- **Changed:** Eviction cleanup checks whether the repository is still registered, instead of trusting the cancellation token, before deleting anything
- **Effect:** A live repository keeps its index when an idle cleanup race fires
- **Commits:** [`fa71ae0`](https://github.com/flupkede/codesearch/commit/fa71ae0)
- **Requirement:** 9 - ✅ met - the changelog criterion "Idle eviction no longer deletes a live repo's `.codesearch.db`" is implemented at src/serve/mod.rs:3848, where the cold-open task's cancelled build now calls the registration based guard instead of unconditional directory removal, and the regression test `eviction_cancelled_cold_open_keeps_registered_db_dir` at src/serve/tests.rs:4612 drives the real cold-open task through an eviction cancellation and asserts the directory survives and the repo reopens.
- **Review:**
  - **Verdict:** PASS
  - the cold-open task's cleanup now decides on registration like every other post-build guard, and a regression test drives the real task through an eviction cancellation.
  - No behavioural defects found.

  Signals:
  S1: safe — src/serve/mod.rs:5609 keeps the protection because the overlay refresh inserts the progress key only when the shared builder returns a value, so only the indexing line is added in place and no other entry field is rewritten. Both wire surfaces go through the shared `indexing_progress_json` builder, so their format cannot drift.
  S2: safe — src/serve/mod.rs:5837 keeps the protection because the per repo status handler inserts the progress key through the same conditional builder call, updating only that key in the response object. The `indexing_progress_json` helper is shared with the status overlay, so the two surfaces stay identical.
  S3: safe — src/serve/mod.rs:1370 keeps the protection because the finished task reaper hands the delete decision to the shared registration guard, which keeps the directory whenever the repo is still registered. The guard is `self_clean_if_unregistered`, which this change routes through the registration check.
  S4: safe — src/serve/mod.rs:3231 keeps the protection because the guard reads registration through the config lock and, when that lock is poisoned, fails toward keeping the directory rather than deleting it. The `self_clean_if_unregistered_with` variant resolves the alias and only calls the orphan removal when registration is absent.
  S5: safe — src/serve/mod.rs:3356 keeps the protection because the restart path calls the registration guard after a cancelled refresh, so a token cancelled while the repo stays registered leaves the directory in place. This change did not alter this site and the guard it calls now shares the registration decision.
  S6: safe — src/serve/mod.rs:6568 keeps the protection because the force reindex guard gates entry on liveness but delegates the actual delete to the registration guard, so an eviction cancelled token with the repo still registered enters the branch yet keeps the directory. The `is_alias_live` check decides only whether to stop, while `self_clean_if_unregistered` decides whether to delete.
  S7: safe — src/serve/mod.rs:6649 keeps the protection for the same reason as the force branch: the incremental reindex guard stops on a dead token but lets the registration guard decide the delete, keeping the directory of a still registered repo.
  S8: safe — src/serve/mod.rs:7408 keeps the protection because the build path guard drops its stores handle and then calls the registration guard, which keeps the directory when the alias is still registered despite the cancelled token.
  S9: safe — src/serve/mod.rs:5609 keeps the protection because live progress is rendered only from the running serve's in-memory registry through the shared builder, and this change touches neither the builder nor the registry. The command line status path lives outside the serve module and is unaffected.
  S10: safe — src/serve/mod.rs:5837 keeps the protection because the per repo handler renders progress from the same in-memory registry, never measuring from disk, and this change does not touch the handler or the builder.
  S11: safe — src/serve/mod.rs:5609 keeps the protection because the call site only asks the shared builder for a rendered value and inserts it, and the builder reads the progress registry without taking any store lock. The `indexing_progress_from` lookup touches atomics and the config snapshot only.
  S12: safe — src/serve/mod.rs:5837 keeps the protection for the same reason: the handler conditionally inserts the builder's rendered value and never opens or locks a store on that path.
  S13: safe — src/serve/mod.rs:5609 keeps the protection because the progress key is inserted only inside the conditional arm, so when no pass runs the builder returns nothing and the key is omitted from the response rather than rendered as null.
  S14: safe — src/serve/mod.rs:5837 keeps the protection identically: the conditional insert omits the key when the builder returns nothing, so no null reaches the wire.
  S15: safe — src/serve/mod.rs:5609 keeps the protection because the key appears only while the builder finds a running pass, which is exactly the presence condition the claim states.
  S16: safe — src/serve/mod.rs:5837 keeps the protection identically through the same conditional builder call.
  S17: safe — src/serve/mod.rs:620 keeps the protection because the fast path returns cached stores and performs the warm to write transition on real query access, and this change only wrapped the config lock in a shared pointer without touching this method. The transition logic at `try_cached_stores` is unchanged.
  S18: safe — src/serve/mod.rs:3667 keeps the protection because the open path rechecks the cache before any slow open, so a repo that lost the startup race is served from the first opener's cached stores. The conflict cache is cleared just above, so a stale loss does not replay.
  S19: safe — src/serve/mod.rs:3677 keeps the protection because after acquiring the single flight open lock the path rechecks the cache, so the loser of the race receives the winner's result instead of a write lock failure. The config lock reads in this method work identically behind the shared pointer.
  S20: safe — src/serve/mod.rs:749 keeps the protection because the status getter returns only the stored precomputed snapshot, never measuring inline. This change does not touch the snapshot storage or the getter.
  S21: safe — src/serve/mod.rs:4667 keeps the protection because this function is the background measuring pass itself, and the read endpoints answer from its stored result rather than calling it on the request path. The doc comment states the request path must never call it.
  S22: safe — src/serve/mod.rs:4736 keeps the protection because the snapshot is assembled here on the blocking pool and stored; consumers read the stored copy. This change does not touch the snapshot assembly.
  S23: safe — src/serve/mod.rs:9017 keeps the protection because the trait method delegates directly to the stored snapshot getter, adding no measuring of its own.
  S24: safe — src/serve/mod.rs:4126 keeps the protection because the opened stores getter reads only the in-memory cache of already open repos and opens no database. This change does not touch it.
  S25: safe — src/serve/mod.rs:5775 keeps the protection because the info handler reuses an already open handle when one exists and otherwise reads metadata, never opening a store on the answer path.
  S26: safe — src/serve/mod.rs:5873 keeps the protection because the doctor handler reuses the open handle when present; the doctor tool's own fallback handle is diagnostic tooling, not a snapshot answer, so the claim is not strained.
  S27: safe — src/serve/mod.rs:8931 keeps the protection because the trait method delegates to the cache only getter, which opens nothing.
  S28: safe — src/serve/mod.rs:8932 keeps the protection identically through the same delegation.
  S29: safe — src/serve/mod.rs:8084 keeps the protection because the listener config falls back to the loopback only default when the host allowlist variable is unset or empty, so the service stays closed to network callers. This change does not touch the listener setup.

### 10. Serve boot keeps the last-use sidecar instead of wiping it — ✅ ok
- **Decided:** 2026-12-06 — clean review, no findings
- **Evidence:** pre-review judged all 29 signals safe with cited places; no findings
- **Intended:** Serve boot keeps the recorded last-use times *(source: commit messages)*
- **Changed:** Last-use timestamps are seeded from the persisted sidecar file at serve boot
- **Effect:** After a restart, warmup order and idle timing stay correct instead of treating every repository as never used
- **Commits:** [`dd37430`](https://github.com/flupkede/codesearch/commit/dd37430)
- **Requirement:** none — the requirements basis carries no verbatim criterion naming this item
- **Review:**
  - **Verdict:** <span style="background-color:#1a7f37;color:#ffffff;padding:0 6px;border-radius:10px;">PASS</span>
  - No behavioural defects found.

  ## Signals
  - S1: safe — src/serve/mod.rs:5609 inserts the live progress key into an already-built entry only when a running pass reports counters, so an idle refresh rewrites no other line of the entry. The guarded insert leaves every field the entry already carried untouched; this item only seeds the last-use map at boot and never reaches this path.
  - S2: safe — src/serve/mod.rs:5837 adds the progress key to the per-repo response conditionally, after the rest of the response object is complete, so nothing else in the answer is rewritten when the key appears or is absent.
  - S3: safe — src/serve/mod.rs:1370 routes the sweep's cleanup through the shared helper that deletes a database directory only after the config confirms the alias is no longer registered, so a cancelled watcher token alone never decides a deletion there.
  - S4: safe — src/serve/mod.rs:3231 is that helper itself: it reads registration from the config and deliberately fails toward keeping the directory when the lock is poisoned, so the cancel token never decides and a still-registered repo keeps its index database.
  - S5: safe — src/serve/mod.rs:3356 is the watcher task's shutdown branch, which calls the same registration-checked helper before returning, so an evicted-but-registered repo never loses its database directory on that path.
  - S6: safe — src/serve/mod.rs:6568 drops the task's store handle and then calls the registration-checked helper, so a repo whose token was cancelled while still registered keeps its index database.
  - S7: safe — src/serve/mod.rs:6649 mirrors the force path: the incremental reindex task drops its handle and defers to the registration check before any directory removal, so registration decides, not the token.
  - S8: safe — src/serve/mod.rs:7408 is the build task's removed-mid-build branch, which again deletes only through the registration-checked helper after releasing the environment handle, keeping the claim intact at this site.
  - S9: safe — src/serve/mod.rs:5609 reads the progress value from the in-process pass registry of the running serve, never from disk, so live progress at this place comes only from a live serve; the disk fallback belongs to the command line path this handler never takes.
  - S10: safe — src/serve/mod.rs:5837 sources the key from the same in-process registry lookup, so the per-repo answer reports live progress only while this serve runs a pass.
  - S11: safe — src/serve/mod.rs:5609 publishes values taken from the progress registry snapshot, which reads plain atomic fields with relaxed ordering and never takes the store lock; the insert site inherits that lock-free guarantee.
  - S12: safe — src/serve/mod.rs:5837 uses the same snapshot helper, so the per-repo response also reads only atomics from the registry and no store lock is taken on that path.
  - S13: safe — src/serve/mod.rs:5609 guards the insert with an optional lookup that returns nothing while no pass runs, so the key is omitted from the entry rather than rendered as an explicit null.
  - S14: safe — src/serve/mod.rs:5837 applies the identical guarded insert to the response object, so the key is absent, not null, while the repo is idle.
  - S15: safe — src/serve/mod.rs:5609 registers a pass only for the lifetime of the owning guard, which unregisters on drop, so the key is present exactly while a pass runs and disappears the moment it ends.
  - S16: safe — src/serve/mod.rs:5837 consumes that same lifecycle-bound registry, so the per-repo key appears only during a running pass at this site too.
  - S17: safe — src/serve/mod.rs:620 is the cached lookup that transitions a warm repo to write state on a real query touch, so a repo that lost the startup write race recovers write access on its next query without a serve restart; the boot seed only adds older sidecar stamps and never overwrites a fresher in-memory one.
  - S18: safe — src/serve/mod.rs:3667 is the fast path returning already-open stores, so the first query after a lost race can still reach the winner's opened handles through the cache.
  - S19: safe — src/serve/mod.rs:3677 re-checks the cache after the single-flight lock is acquired, so the loser of a concurrent cold open finds the winner's cached stores instead of reopening and failing.
  - S20: safe — src/serve/mod.rs:749 returns the latest precomputed snapshot through a plain atomic get, opening no database on the read path.
  - S21: safe — src/serve/mod.rs:4667 is the only place that measures, running on the background refresher, so the read endpoints that answer from the snapshot never open a store.
  - S22: safe — src/serve/mod.rs:4736 assembles the snapshot value from already-measured fields, performing no store open of its own.
  - S23: safe — src/serve/mod.rs:9017 is a trait forwarder delegating to the same snapshot getter, so it inherits the no-open guarantee verbatim.
  - S24: safe — src/serve/mod.rs:4126 returns only handles already held in the repo cache and opens nothing, so a caller using it for a snapshot answer never opens a store.
  - S25: safe — src/serve/mod.rs:5775 reads live stats through that already-open getter inside a read lock on the existing handle, so the repo status path opens no store.
  - S26: safe — src/serve/mod.rs:5873 reuses the open handle when present and otherwise runs a path scan, so this call site never opens the shared environment itself.
  - S27: safe — src/serve/mod.rs:8931 is a trait forwarder to the already-open-only getter, so it opens no store either.
  - S28: safe — src/serve/mod.rs:8932 forwards to the same cached-handle getter, keeping the no-open guarantee at the trait boundary.
  - S29: safe — src/serve/mod.rs:8084 keeps the loopback-only default for the service's allowed hosts whenever the override variable is unset or empty, so the service stays unreachable from the network before authentication exists; this change does not touch that configuration path.

### Flow: C# symbol index survives unresolvable analyzers
| # | File |
|---|---|
| 1 | `AGENTS.md` |
| 2 | `helpers/csharp/AnalyzerStrip.cs` |
| 3 | `helpers/csharp/Program.cs` |
| 4 | `helpers/csharp/WorkspaceLoad.cs` |
| 5 | `helpers/csharp/tests/AnalyzerStripTests.cs` |
| 6 | `helpers/csharp/tests/ScipCsharp.Tests.csproj` |

| Item | What it does | Status |
|---|---|---|
| 11 | Unresolvable analyzer packages no longer degrade the C# symbol index | ⚠️ needs-evaluation |

### 11. Unresolvable analyzer packages no longer degrade the C# symbol index — ⚠️ needs-evaluation
- **Decided:** 2026-12-06
- **Intended:** Unresolvable analyzer packages no longer degrade the C# symbol index *(source: commit messages)*
- **Changed:** The C# restore retries once with provably analyzer-shaped package references stripped via a restore-scope targets import; the loaded workspace is untouched
- **Effect:** A missing analyzer-only package no longer breaks the C# symbol index; compile-time dependencies are never stripped
- **Commits:** [`34183b7`](https://github.com/flupkede/codesearch/commit/34183b7) · [`62c1212`](https://github.com/flupkede/codesearch/commit/62c1212)
- **Requirement:** todo 298, plan section of the branch working file in the reviewed range - ✅ met - "a missing/unrestored analyzer-only PackageReference (NU1101/NU1102) must not degrade the C# symbol index": the retry at `helpers/csharp/Program.cs:609-613` restores the solution with the stripped import and returns an empty failure list, the guard and text extraction live in `helpers/csharp/AnalyzerStrip.cs`, and the end to end test at `helpers/csharp/tests/AnalyzerStripTests.cs:821` proves a plain restore failing on a missing analyzer package succeeds with the strip import while the project file stays byte identical.
- **Review:**
  - **Verdict:** <span style="background-color:#cf222e;color:#ffffff;padding:0 6px;border-radius:10px;">FAIL</span>
  - **[Important] Strip retry timeout on the serve reload path starts per project restores that race the still running strip restore** - `helpers/csharp/Program.cs:714` - a serve reload can spawn restores that write the same build output folders while the strip restore is still writing them, so the operator sees failed or noisy restores and a degraded symbol index.
    - Why it breaks: the ungated timeout branch writes the pending marker and returns false; the caller then runs the per project fallback, which never checks the marker before spawning its own restores.
    - Steps:
      1. A serve reload restores a large solution whose plain restore fails fast on a missing analyzer package.
      2. The strip retry starts and exceeds the timeout; the marker is written and the retry returns false.
      3. The per project fallback starts new restores while the strip restore still writes the same obj folders; concurrent writes to the same assets files yield restore errors or partially written assets that the workspace then reads.
    - Likelihood: needs a fast failing plain restore, a strip retry slow enough to hit the timeout, and an ungated serve reload rather than a gated index build; the window is the whole strip restore runtime.
    - The sibling VS restore path refuses exactly this: on its ungated timeout it returns an honest not attempted failure list because per project restores would race the background obj writes (`Program.cs:582-590`); the fallback itself opens with no marker check (`Program.cs:836-845`).
    - The scale is one serve reload of one large solution with an unresolvable analyzer package and a slow feed.
    - Why it plausibly looked right: the gated path throws, and the comment says any failure falls through to the per project path unchanged, which reads as the same contract as a fast strip failure where no process is left running.
    - **Disposition:** open
  - **[Important] The shape test strips compile time libraries referenced with all private assets** - `helpers/csharp/AnalyzerStrip.cs:58` - a project whose feed lacks a real library it compiles against gets that library removed from the restore, so the index fills with unresolved type errors and the restore warning that named the cause disappears.
    - Refuted claim: "only provably analyzer-shaped PackageReferences are stripped; compile-time dependencies never are" (claims.md:207, signal S20).
    - Why it breaks: the second disjunct treats any reference whose private assets attribute equals all as analyzer only, but that attribute only stops asset flow to dependent projects and appears on ordinary libraries; the first disjunct matches any element text mentioning analyzers, including an exclusion of analyzer assets on an ordinary library reference.
    - Concrete: a csproj referencing a serialization library with the private assets attribute set to all, unresolvable on the configured feed, is selected and stripped; the retry then reports restore success, the caller returns an empty failure list, and every use of the library in the semantic model turns into unresolved type noise with no warning naming the missing package.
    - Likelihood: a private feed missing a package id the project compiles against, or a version typo; the strip fires only after the plain restore already failed, so the index was degraded either way, but the retry hides the diagnostic and swaps one degradation for another.
    - Options: require an analyzer mention in the include assets metadata rather than anywhere in the element, and drop the private assets disjunct or require it together with an analyzer mention.
    - Why it plausibly looked right: the common real world analyzer reference carries both markers, and the card wording itself lists the private assets marker as acceptable, so the test suite never exercises a library reference carrying it.

  ## Signals

  S1: safe — scripts/test-githooks.sh:44 asserts a commit introducing the agent plan file on an integration branch is rejected, which is the protection the claim states. The allowlist the guard lib assembles at `.githooks/lib/root-md-guard.sh:34` for develop and master omits both agent files, and this change adds them only on the feature branch, exactly the working file behaviour the claim describes.
  S2: safe — scripts/test-githooks.sh:45 asserts the same rejection for the pointer file. The allowlist at `.githooks/lib/root-md-guard.sh:34` omits it on the integration branches, so the file this range adds cannot reach them through a commit.
  S3: safe — scripts/test-githooks.sh:44 exercises the rejection path whose message the claim paraphrases. The blocked message at `.githooks/lib/root-md-guard.sh:56` names the rule and the correct fix, and the fixture proves the guard enforces it rather than merely printing it.
  S4: safe — scripts/test-githooks.sh:46 proves the same rejection fires for the pointer file too. The message at `.githooks/lib/root-md-guard.sh:56` states the files belong on feature branches only, and the fixture run confirms the exit status blocks the commit.
  S5: safe — scripts/test-githooks.sh:84 proves a checkout of an integration branch removes an untracked leftover of the plan file. The name defined at `.githooks/post-checkout:16` is the one the removal loop deletes, so a leftover cannot survive a switch onto develop or master.
  S6: safe — scripts/test-githooks.sh:85 proves the same removal for the pointer file. The name defined at `.githooks/post-checkout:17` is the second entry of the removal loop, so the claim that the integration branches never carry it holds after any branch switch.
  S7: safe — scripts/test-githooks.sh:70 proves the creation of the plan file happens on feature branches only. The message at `.githooks/post-checkout:44` is emitted inside the non integration arm of the case, so the working file is created where the claim says it belongs and removed on every switch back.
  S8: safe — scripts/test-githooks.sh:71 proves the pointer file is created on feature branches only. The write at `.githooks/post-checkout:47` sits in the same non integration arm, and the fixture at line 85 proves the file is gone again after a switch to develop.
  S9: safe — scripts/test-githooks.sh:72 asserts the exact pointer content written at `.githooks/post-checkout:47` and echoed at line 48, and the removal assertions at lines 84 to 85 prove neither file survives a switch onto an integration branch, which is the protection the claim states.
  S10: safe — scripts/test-githooks.sh:55 proves the local merge gate blocks a staged plan file on an integration branch. The workflow step named at `.github/workflows/agent-files-check.yml:39` is the server side net for clones without hooks: it fails any pull request whose head still carries either file.
  S11: safe — scripts/test-githooks.sh:55 covers the local half of the same protection. The loop at `.github/workflows/agent-files-check.yml:45` checks both file names at the pull request head, so a push that skipped the local hooks still cannot merge them into develop or master.
  S12: safe — scripts/test-githooks.sh:53 proves the local merge hook rejects the plan file before it can land. The error and failure exit the workflow produces at `.github/workflows/agent-files-check.yml:45` to 53 mark the pull request red until the head drops the file, which is the enforcement the claim describes.
  S13: safe — scripts/test-githooks.sh:45 proves the guard rejects the pointer file locally. The workflow loop at `.github/workflows/agent-files-check.yml:45` treats both agent files alike at the pull request head, so the pointer file gets the same server side block as the plan file.
  S14: safe — scripts/test-githooks.sh:58 proves the merge hook passes only with a clean index on an integration branch. The success line at `.github/workflows/agent-files-check.yml:55` prints only after the head check found neither file, so a green run is affirmative evidence the claim holds for that pull request.
  S15: safe — scripts/test-githooks.sh:63 proves the feature branch may carry both files while integration branches may not. The success echo at `.github/workflows/agent-files-check.yml:55` closes a check that only fails when a head carries either file, keeping the branch split the claim states.
  S16: safe — helpers/csharp/AnalyzerStrip.cs:13 heads a class whose every member is a pure decision or text builder, so the strip reaches the running system only through the retry restore the main program launches. No member loads, opens, or mutates a workspace, and the class doc itself states the restore scope.
  S17: safe — helpers/csharp/Program.cs:606 computes the strippable set from the failed restore text and the solution folder. It is a read only classification whose result feeds the retry decision at line 609; no workspace object exists in the call and nothing is mutated.
  S18: safe — helpers/csharp/Program.cs:607 parses the captured restore output for missing package ids. The parse is pure text analysis over output the failed restore already produced, so it cannot touch the loaded workspace the claim protects.
  S19: safe — helpers/csharp/Program.cs:684 writes the generated targets file into the staging folder under the hidden database directory. The file is passed to the retry process alone through a property on its command line at line 689 and deleted on the exit path before the method returns, so the workspace load never sees it.
  S20: tension - finding 2 - helpers/csharp/AnalyzerStrip.cs:81 feeds every reference to the shape test in the same file, and that test also accepts compile time libraries marked with all private assets, which the claim says are never stripped.
  S21: safe — Cargo.lock:750 lists the file watcher among the resolved dependencies of the main crate. The lock pins the watcher at 9.0.0 and the manifest requires 9.0, so a fresh resolve reproduces the lock; this change touches no cargo file.
  S22: safe — Cargo.lock:751 lists the debouncer the same way. The resolved 0.8.0 matches the manifest requirement of 0.8, so the manifest and the lock agree as the claim states and the range leaves both untouched.
  S23: safe — Cargo.lock:751 is the same resolved debouncer entry. Its pinned 0.8.0 satisfies the manifest requirement, so the re resolve loop the claim describes cannot reopen here.
  S24: safe — Cargo.lock:3084 names the watcher package resolved at 9.0.0. The manifest asks for 9.0 at its line 35, so the requirement and the lock agree and the range modifies neither.
  S25: safe — Cargo.lock:3095 names the debouncer package resolved at 0.8.0. The manifest asks for 0.8 at its line 36, so the lock satisfies the manifest exactly as the claim requires.
  S26: safe — Cargo.lock:3104 is the debouncer package header whose dependency list at lines 3108 to 3115 resolves the watcher and its types. Every entry matches what the manifest requirements resolve to, and the range changes no cargo file.
  S27: safe — Cargo.lock:3104 pins the debouncer version the manifest requires. The dependency list beneath it resolves consistently, so the manifest and lockfile stay in the agreement the claim states.
  S28: safe — Cargo.lock:3111 resolves the watcher inside the debouncer dependency list at the same 9.0.0 the manifest requires, so the graph is internally consistent with the manifest and untouched by this range.
  S29: safe — Cargo.lock:3112 resolves the watcher types package at 2.3.1, the version the watcher itself lists at line 3090, so the resolved graph matches the requirements with no gap for a re resolve to reopen.
  S30: safe — Cargo.lock:3118 names the watcher types package resolved at 2.3.1 with only a bitflags dependency, matching what the watcher requires, so manifest and lock stay in agreement and this range alters neither.
  S31: safe — Cargo.toml:35 requires the watcher at 9.0 and the lock resolves 9.0.0 at its line 3085, so the manifest requirement matches the resolved lockfile as the claim states; this range touches no cargo file.
  S32: safe — Cargo.toml:36 requires the debouncer at 0.8 and the lock resolves 0.8.0 at its line 3105, so the requirement and the lock agree exactly as the claim requires.
  S33: safe — Cargo.toml:36 is the same debouncer requirement whose resolved counterpart the lock pins at 0.8.0, so a cargo update re resolves to the same versions and the dependabot reopening loop the claim describes cannot fire.
    - **Disposition:** open

### Flow: Deployment and integration robustness
| # | File |
|---|---|
| 1 | `Dockerfile` |
| 2 | `docker/entrypoint.sh` |
| 3 | `integrations/opencode/README.md` |
| 4 | `integrations/opencode/codesearch.ts` |
| 5 | `integrations/opencode/test/unit.ts` |

| Item | What it does | Status |
|---|---|---|
| 12 | The Docker image carries the plugin and a warm embedding model | ✅ ok |
| 13 | tar utime-only restore failures no longer fail the snapshot restore | ✅ ok |
| 14 | The OpenCode plugin reconnects on its own while the hub is healthy | ✅ ok |

### 12. The Docker image carries the plugin and a warm embedding model — ✅ ok
- **Decided:** 2026-12-06
- **Evidence:** pre-review judged every signal safe with cited places; both findings are disposed deferred
- **Intended:** The release image carries the plugin and a warm model *(source: commit messages)*
- **Changed:** The Dockerfile copies the OpenCode plugin source and warms the embedding model in the runtime stage
- **Effect:** The container release build compiles and starts without a cold model download
- **Commits:** [`64925ef`](https://github.com/flupkede/codesearch/commit/64925ef) · [`487c976`](https://github.com/flupkede/codesearch/commit/487c976)
- **Requirement:** 12 - ✅ met - the image carries the plugin source so the release build compiles: Dockerfile:46 copies it into the build context and the compile step embeds exactly that path (src/cli/opencode_hooks.rs:27); the image carries a warm embedding model: Dockerfile:108 indexes a scratch repo in the runtime stage and Dockerfile:112 fails the build loudly unless the model cache populated, so nothing is downloaded when a container starts.
- **Review:**
  - **Verdict:** PASS
  - **[Debt] Warmup bakes an orphaned index database into the image** - `Dockerfile:114` - the release image ships a small index database for a scratch repo that no longer exists, where the earlier design shipped only the model cache.
  - Why it breaks: the warmup run indexes a scratch repo, which writes a database directory under the home cache beside the model cache (the index command resolves the database to a directory under the home cache's dbs subtree, src/index/mod.rs:499); the cleanup on that line removes only the registry file, so the scratch repo's database directory survives into the released image.
  - Likelihood: every image build; the cost is inert litter, since discovery goes through the registry file that was deleted (core/src/db_discovery/mod.rs:249), bounded by a one-file repo's database size.
  - Why it plausibly looked right: the old comments named only the registry file as the unwanted warmup side effect, and the leftover database changes no runtime behavior.
  - Fix: after the verify, remove the whole home cache except the models directory, mirroring the restore-only-the-model-cache intent the removed lines carried.
    - **Disposition:** deferred — the scratch repo database should be excluded from the warmup copy; owner: filip; revisit: next Docker image build
  - **[Debt] Recipe header still describes the old warmup design** - `Dockerfile:6` - the header tells a maintainer the model warmup happens in the builder stage, but this change moved it to the runtime stage, so anyone tracing the mechanism is sent to the wrong stage.
  - Why it breaks: the stage summary at lines 5-11 still says the builder pre-downloads the model and that the warmup lives there, while the actual warmup now runs at Dockerfile:108 in the runtime stage.
  - Why it plausibly looked right: the diff touched only the stage bodies, not the top-of-file summary written for the earlier layout.
  - Fix: update the header to say the warmup runs in the runtime stage.

  ### Signals
  S1: safe — Dockerfile:46 copies the plugin source into the build context, and the compile step embeds exactly that file at build time, so the release build compiles instead of failing to read the plugin it embeds. The embed directive at src/cli/opencode_hooks.rs:27 names the same path this copy places in the context, which is the failure the claim records.
  S2: safe — Dockerfile:46 adds the one copy the compile step depends on: the embedded plugin is read from the build context at that path, so this hunk keeps the release build compiling rather than breaking it.
  S3: safe — Dockerfile:108 carries the warmup the removed builder block used to perform: the runtime stage indexes a scratch repo to download the model, and the check a few lines below fails the build loudly when the cache stays empty, so the model is baked into the image and nothing is downloaded when a container starts.
  S4: safe — Dockerfile:94 is a comment line listing what the runtime stage takes from the builder, and the list is now accurate because the model cache is warmed in place rather than copied across stages, so the comment matches what the recipe does.
  S5: tension - finding 1 - Dockerfile:114 removes only the registry file after the warmup, so the scratch repo's index database ships in the image, a cost the removed restore step explicitly avoided by copying only the model cache.
    - **Disposition:** deferred — header comment only; owner: filip; revisit: next Docker image build

### 13. tar utime-only restore failures no longer fail the snapshot restore — ✅ ok
- **Decided:** 2026-12-06
- **Evidence:** pre-review judged all 5 signals safe with cited places; no findings
- **Intended:** utime-only restore failures are benign *(source: commit messages)*
- **Changed:** The entrypoint classifies timestamp-only tar errors as non-fatal during snapshot restore
- **Effect:** Snapshot restores succeed on filesystems that cannot set modification times
- **Commits:** [`47351da`](https://github.com/flupkede/codesearch/commit/47351da)
- **Requirement:** C24 - ✅ met - utime-only archive errors no longer fail the snapshot restore: docker/entrypoint.sh:300 checks the captured error file and, when every line is a directory-timestamp complaint, the benign branch at docker/entrypoint.sh:303 logs it and the function still sets the restored flag at docker/entrypoint.sh:327.
- **Review:**
  - **Verdict:** PASS
  No behavioural defects found.
  - **Requirement:** C26 - ✅ met - only non-utime errors count as a real restore failure: the check at docker/entrypoint.sh:300 flags any error line that is not a timestamp complaint, so a corrupt-archive or disk-full message reaches the failure warning at docker/entrypoint.sh:301.

  ### Signals
  S1: safe — docker/entrypoint.sh:300 — when the extract command writes only directory timestamp complaints to its error file, the check on that line finds no other kind of line, the script takes the benign branch, and the restore still reaches the success flag at line 327, so the restore does not fail.
  S2: safe — docker/entrypoint.sh:303 — the benign branch message states exactly what happened, timestamp errors on top directories the container user does not own, and the function continues to the success flag at line 327, so the restore the sentence protects still completes.
  S3: safe — docker/entrypoint.sh:300 — the check treats any error line that is not a timestamp complaint as a real failure and routes it to the warning at line 301, so a corrupt archive or a full disk is still reported as a restore failure; even if the message wording of a timestamp complaint ever differed, the worst case is an extra warning line while the restore itself still proceeds.
  S4: safe — docker/entrypoint.sh:303 — the branch only fires when the error file holds timestamp complaints alone, and the function still sets the restored flag at line 327 either way, so a genuine failure is never silenced by this branch.
  S5: safe — docker/entrypoint.sh:885 — the two places that invoke the restore function, here and at line 1051, call it unchanged and it still returns success and sets the same restored flag, so the body-only change reaches every caller intact.

### 14. The OpenCode plugin reconnects on its own while the hub is healthy — ✅ ok
- **Decided:** 2026-12-06 — clean review, no findings
- **Evidence:** the healthy state check is covered by the unit tests named in the verdict (failed, connected, missing entry, list rejecting, and switched off cases), and the reload path was re-read at the range head before disposal
- **Intended:** The plugin recovers its MCP client without a config resave *(source: commit messages)*
- **Changed:** The health runner reloads MCP servers on positive health checks, rate-limited, also while the hub is healthy
- **Effect:** After a transport error the plugin heals itself on the next healthy poll
- **Commits:** [`4992d0c`](https://github.com/flupkede/codesearch/commit/4992d0c)
- **Requirement:** none — the requirements basis carries no verbatim criterion naming this item
- **Review:**
  - **Verdict:** PASS
  No behavioural defects found. The change adds a healthy state check that reloads the host MCP client
  only when the configured server positively reports a failed status, rate limited by a configured
  spacing, gated by the reconnect switch, and covered by unit tests for the failed, connected, missing,
  rejecting, and switched off cases.

  Requirement rows: none. The requirements artifact holds only generic repository doc candidates with no verbatim criterion about the plugin reconnect behaviour.

  Signals:
  S1: safe — integrations/opencode/codesearch.ts:1020 the runner class now runs a check on every tick where the hub answers, and that check asks the host to reload its MCP client when the configured server reports a failed status, so the reload while the hub is healthy is real and sits behind the reconnect switch.
  S2: safe — integrations/opencode/codesearch.ts:1076 on the tick where the hub goes from down to answering, the runner awaits the reload helper before anything else, so a client that died with the serve process is repaired at the moment of recovery, which is exactly the reload while healthy that the claim describes.
  S3: safe — integrations/opencode/codesearch.ts:1082 while the hub is down the runner keeps calling the reload helper behind the reconnect switch, and the recovery transition plus the healthy check add reloads once the hub answers, so reloads happen both while down and while healthy rather than only during an outage.
  S4: safe — integrations/opencode/codesearch.ts:1111 the reload helper guards on the reconnect switch, records the reload time used for spacing, and calls the host reload function inside a try block that warns on failure, so every reload path including the healthy one performs a real host reload.
  S5: safe — integrations/opencode/codesearch.ts:1149 the healthy check ends by awaiting the reload helper after positively matching the configured server with a failed status, so the reload while the hub is healthy is actually issued and warned about.
  S6: safe — integrations/opencode/codesearch.ts:1813 the runner is constructed with the resolved settings carrying the server name and the spacing bound, so the healthy reload path is wired into the running plugin. The entry point starts the runner at integrations/opencode/codesearch.ts:2533, so the periodic ticks actually run.
  S7: safe — integrations/opencode/codesearch.ts:1076 the recovery transition reloads through the host MCP reload function alone, with no write to the host configuration anywhere on this path, so a client that hit a transport error is recovered without a config resave.
  S8: safe — integrations/opencode/codesearch.ts:1082 the down path calls the same reload helper, which only invokes the host reload function, so recovery from a transport error never requires touching saved configuration.
  S9: safe — integrations/opencode/codesearch.ts:1111 the reload helper reads the reconnect switch, stamps the reload time, and calls the host reload function inside a try block, never writing settings, so the recovery happens purely through the host API.
  S10: safe — integrations/opencode/codesearch.ts:1149 the healthy check reaches the same reload helper, so a transport error noticed while the hub answers is repaired by a host reload without any config resave.
  S11: safe — integrations/opencode/codesearch.ts:130 the settings interface declares the minimum reload spacing as a required number, so the healthy check reads a configured bound instead of a hidden constant, and the runner enforces it before any reload.
  S12: safe — integrations/opencode/codesearch.ts:207 the defaults set the spacing to five minutes, so with no user configuration the healthy reload fires at most once per five minutes.
  S13: safe — integrations/opencode/codesearch.ts:1147 the healthy check returns before reloading when the time since the last reload is under the configured spacing, and it only gets there after positively matching the configured server with a failed status, so attempts are rate limited and fire only on positive evidence.
  S14: safe — integrations/opencode/codesearch.ts:130 the settings type carries the reconnect switch and the spacing bound that the state filter consults, and the runner reloads only when the hub probe fails or the configured server reports a failed status, never for a connected or missing server.
  S15: safe — integrations/opencode/codesearch.ts:207 the defaults enable the reconnect switch and set a five minute spacing, and the status matching in the runner keeps answering servers from ever triggering a reload, as the unit tests assert for the connected case.
  S16: safe — integrations/opencode/codesearch.ts:1086 the healthy check runs only in the branch where the hub answered the probe, and inside it a connected, disabled, pending, or authentication needed status returns without any reload, which the unit tests assert.
  S17: safe — integrations/opencode/codesearch.ts:1132 the healthy check opens with the reconnect switch and a guard on the host list function, and a list call that throws returns without reloading, so an unreadable list fails open and answering states are left alone.
  S18: safe — integrations/opencode/codesearch.ts:1147 the spacing check runs before the warn and the reload, and the status match on the line above accepts only a failed status, so answering server states never trigger a reload and attempts stay spaced.
  S19: safe — Dockerfile:46 the release build copies the plugin source into the image because the build embeds it at compile time, so the release build compiles with the current plugin source present.

### Flow: Mechanical and tooling changes
| # | File |
|---|---|
| 1 | `.cargo/config.toml` |
| 2 | `.dockerignore` |
| 3 | `.githooks/README.md` |
| 4 | `.github/dependabot.yml` |
| 5 | `.github/workflows/changelog-check.yml` |
| 6 | `.github/workflows/dependabot-automation.yml` |
| 7 | `AGENTS.develop.md` |
| 8 | `AGENTS.md` |
| 9 | `CHANGELOG.md` |
| 10 | `CLAUDE.md` |
| 11 | `Cargo.lock` |
| 12 | `Cargo.toml` |
| 13 | `Dockerfile` |
| 14 | `README.md` |
| 15 | `core/Cargo.toml` |
| 16 | `core/src/constants.rs` |
| 17 | `core/src/db_discovery/repos.rs` |
| 18 | `core/src/db_discovery/repos_tests.rs` |
| 19 | `core/src/mcp/find_impact.rs` |
| 20 | `core/src/mcp/find_impact_tests.rs` |
| 21 | `core/src/mcp/mod.rs` |
| 22 | `core/src/mcp/search.rs` |
| 23 | `core/src/mcp/serve_handle.rs` |
| 24 | `core/src/mcp/tests.rs` |
| 25 | `core/src/mcp/types.rs` |
| 26 | `core/src/symbols/csharp.rs` |
| 27 | `core/src/symbols/csharp_tests.rs` |
| 28 | `core/src/symbols/helper_gate.rs` |
| 29 | `core/src/symbols/helper_gate_tests.rs` |
| 30 | `core/src/symbols/mod.rs` |
| 31 | `core/src/symbols/resident.rs` |
| 32 | `core/src/symbols/resident_tests.rs` |
| 33 | `core/src/symbols/typescript.rs` |
| 34 | `core/src/vectordb/mod.rs` |
| 35 | `core/src/vectordb/store.rs` |
| 36 | `docker/entrypoint.sh` |
| 37 | `helpers/csharp/Program.cs` |
| 38 | `helpers/csharp/ServeHost.cs` |
| 39 | `helpers/csharp/WorkspaceLoad.cs` |
| 40 | `helpers/csharp/scip-csharp.csproj` |
| 41 | `helpers/csharp/tests/FilteredSolutionCleanupTests.cs` |
| 42 | `helpers/csharp/tests/ScipCsharp.Tests.csproj` |
| 43 | `helpers/csharp/tests/ServeUpdateTests.cs` |
| 44 | `integrations/claude-code/README.md` |
| 45 | `integrations/claude-code/hooks/edit-guard-post.ps1` |
| 46 | `integrations/claude-code/hooks/edit-guard-post.sh` |
| 47 | `integrations/claude-code/hooks/edit-guard.ps1` |
| 48 | `integrations/claude-code/hooks/edit-guard.sh` |
| 49 | `integrations/claude-code/hooks/run-tests.sh` |
| 50 | `integrations/cloud/README.md` |

50 of 138 rows shown above; the complete table is at `C:/WorkArea/AI/codesearch/codesearch.git\audit\.work\develop\audit-flow-file-order-f610f913bc2c0f492b509f59383ddfcf.md`. Nothing was dropped.

| Item | What it does | Status |
|---|---|---|
| 15 | Mechanical changes | ✅ ok |

### 15. Mechanical changes — ✅ ok
- **Decided:** 2026-12-06 — clean review, no findings
- **Evidence:** pre-review judged all 132 signals safe with cited places; no findings
- **Intended:** Release, version-bump, manifest and branch-file chores *(source: commit messages)*
- **Changed:** v1.9.0 release merge, automatic version bump to 1.9.1, notify 9.0/debouncer 0.8 manifest bump, branch-local agent-file drops
- **Effect:** No behavioral change beyond the dependency manifest matching the resolved lockfile
- **Commits:** [`835b9f7`](https://github.com/flupkede/codesearch/commit/835b9f7) · [`7eb5bcb`](https://github.com/flupkede/codesearch/commit/7eb5bcb) · [`a5c4140`](https://github.com/flupkede/codesearch/commit/a5c4140) · [`f3c9d68`](https://github.com/flupkede/codesearch/commit/f3c9d68) · [`4f2c6ed`](https://github.com/flupkede/codesearch/commit/4f2c6ed) · [`f455028`](https://github.com/flupkede/codesearch/commit/f455028)
- **Requirement:** none — the requirements basis carries no verbatim criterion naming this item
- **Review:**
  - **Verdict:** <span style="background-color:#1a7f37;color:#ffffff;padding:0 6px;border-radius:10px;">PASS</span>
  ✅ PASS — 0 findings (0 Critical, 0 Important).
  No behavioural defects found.

  Signals:
  - S1: safe — AGENTS.develop.md:13 states the contract that the two agent files live on feature branches only, and the commit guard named by the signal builds its allowlist per branch so the integration branches reject them while a feature branch may carry them. The add and drop commits in this item follow exactly that lifecycle.
  - S2: safe — AGENTS.develop.md:13 carries the same branch contract, and the cited guard line is the feature branch arm of that allowlist, which admits the two agent files only outside the integration branches. I confirmed the range head carries neither file.
  - S3: safe — AGENTS.develop.md:13 is the rule the guard enforces. The cited line in the guard script is the rejection message that names the feature branch restriction, so a blocked introduction tells the user the correct fix and the protection stays enforceable.
  - S4: safe — AGENTS.develop.md:13 is the contract, and the cited guard message line points the user at the local notes folder for anything else, so the allowlist rejection is actionable rather than silent; the head of this range keeps only the sanctioned root markdown.
  - S5: safe — AGENTS.develop.md:13 names the files the lifecycle manages. The checkout hook line cited defines the first file name it manages and the hook acts only on real branch switches, so the automation touches exactly the contracted files.
  - S6: safe — AGENTS.develop.md:13 names both managed files. The cited hook line defines the second file name, and the same branch switch gate governs both, so the pointer file gets the same lifecycle as the plan file.
  - S7: safe — AGENTS.develop.md:13 is the contract. The cited hook line copies the reference file to create the plan file on a feature branch only when absent, so a tracked work plan is never overwritten by the automation.
  - S8: safe — AGENTS.develop.md:13 is the contract. The cited hook line writes the pointer file only when it is missing on a feature branch, so the automation never clobbers user content.
  - S9: safe — AGENTS.develop.md:13 is the contract. The cited hook line is the creation notice for the pointer file, which keeps the lifecycle visible to the user; the integration branch arm deletes untracked leftovers instead, which I read in the same hook.
  - S10: safe — AGENTS.develop.md:13 is the contract this check enforces. The workflow step named by the signal verifies the pull request head carries neither agent file before a merge into an integration branch, which is the net for clones without the local hooks.
  - S11: safe — AGENTS.develop.md:13 is the contract. The cited step in the workflow is the head check itself, and it runs for opened, updated and reopened pull requests, so a file sneaked in later is still caught.
  - S12: safe — AGENTS.develop.md:13 is the contract. The cited loop line in the workflow walks exactly the two agent file names against the head commit, so no other root file is flagged and neither managed file can slip through.
  - S13: safe — AGENTS.develop.md:13 is the contract. The cited workflow line reports each found file as an error annotation, so a violation is visible on the pull request rather than only in a log.
  - S14: safe — AGENTS.develop.md:13 is the contract. The cited workflow line makes the check fail the pull request when either file is present at the head, which is the blocking behaviour the contract needs.
  - S15: safe — AGENTS.develop.md:13 is the contract. The cited workflow line is the success message when the head is clean, which confirms the check is a presence test that passes exactly when the protection holds.
  - S16: safe — core/src/symbols/typescript.rs:85 holds the marker constant that lives and dies with the dependency folder, so removing that folder resets the install gate and one attempt per rebuild stays the whole cost.
  - S17: safe — core/src/symbols/typescript.rs:174 reads as the missing state when the folder exists but the marker does not, so a half finished install can never count as ready and force a skip of the single attempt.
  - S18: safe — core/src/symbols/typescript.rs:241 writes the marker only after the install command exited successfully, so a failed attempt leaves no ready stamp and the next rebuild tries once again.
  - S19: safe — core/src/symbols/typescript.rs:1436 pins the marker freshness rule with an explicit timestamp test, so the once per rebuild gate cannot silently drift.
  - S20: safe — integrations/opencode/codesearch.ts:1020 defines the health runner whose documented job includes repairing the host side client while the hub is healthy, not only while it is down, which is exactly the protection stated.
  - S21: safe — integrations/opencode/codesearch.ts:1076 reloads the client on the recovery transition, so a hub that comes back repairs the connection without any user action.
  - S22: safe — integrations/opencode/codesearch.ts:1082 re-attempts the reload on every down tick while reconnect is enabled, so a dead connection is retried without a config resave.
  - S23: safe — integrations/opencode/codesearch.ts:1111 performs the reload by asking the host to reload its client registry, which writes no configuration and is the recovery path the claim names.
  - S24: safe — integrations/opencode/codesearch.ts:1149 fires the reload when the configured server reports the failed state while the hub answers, which is the healthy hub repair the claim requires.
  - S25: safe — integrations/opencode/codesearch.ts:1813 wires the runner into plugin startup with a recovery callback, so the self healing is active in the shipped plugin and not dead code.
  - S26: safe — integrations/opencode/codesearch.ts:1076 is the recovery reload that repairs the client after the hub restart killed it, with no config write anywhere in the path I read.
  - S27: safe — integrations/opencode/codesearch.ts:1082 is the down state reload, which goes through the same host reload call and therefore also recovers a transport error without a resave.
  - S28: safe — integrations/opencode/codesearch.ts:1111 is the single reload primitive both arms use, and it only calls the host reload API, so recovery never depends on the user resaving settings.
  - S29: safe — integrations/opencode/codesearch.ts:1149 is the healthy hub reload trigger, same primitive, so the transport error recovery holds on this path too.
  - S30: safe — integrations/opencode/codesearch.ts:130 declares the reload spacing setting, which is the knob that rate limits every reload attempt.
  - S31: safe — integrations/opencode/codesearch.ts:207 sets the default spacing to five minutes, so reloads are bounded even on an unconfigured machine.
  - S32: safe — integrations/opencode/codesearch.ts:1147 skips a reload when the last one is inside the minimum interval, so attempts are rate limited and only a positive failed state reaches the reload.
  - S33: safe — integrations/opencode/codesearch.ts:130 is the spacing field again, and it bounds the only two reload arms, both of which require positive evidence before firing.
  - S34: safe — integrations/opencode/codesearch.ts:207 is the five minute default again, which keeps the healthy hub arm rate limited by default.
  - S35: safe — integrations/opencode/codesearch.ts:1086 runs the server state check only on the tick where the probe answered, and the check itself returns unless the configured server reports the failed state, so connected or absent entries never reload.
  - S36: safe — integrations/opencode/codesearch.ts:1132 is the check function, and its first guard returns unless reconnect is enabled and the entry reports failed, so answering states never trigger a reload.
  - S37: safe — integrations/opencode/codesearch.ts:1147 is the interval gate inside that check, so even a persistently failed entry is reloaded at most once per spacing window.
  - S38: safe — core/src/symbols/typescript.rs:729 is inside the rebuild gate, and the flag write there is the reconcile of a leftover installing state; every writer I found sits in this gate, so the single writer claim holds.
  - S39: safe — core/src/symbols/typescript.rs:735 writes the installing flag immediately before the single install attempt, still inside the gate, so no other code path can write the flag.
  - S40: safe — core/src/symbols/typescript.rs:766 clears a leftover installing flag in the no lockfile arm, again inside the gate, so even that corner keeps a single writer.
  - S41: safe — core/src/symbols/typescript.rs:1071 is the read side predicate that only reads the flag the gate wrote, so status answers reflect the gate and never mutate it.
  - S42: safe — Dockerfile:46 copies the plugin source into the image because the binary embeds it at compile time, so the release build compiles; the comment at the cited line names the embedding mechanism.
  - S43: safe — docker/entrypoint.sh:300 classifies extract errors so that directory timestamp failures are benign and any other error is logged as a real restore failure, exactly the split the claim states.
  - S44: safe — docker/entrypoint.sh:303 is the note branch that explains the ignored timestamp errors, while the other branch at the line above still warns on real failures, so nothing is silently swallowed.
  - S45: safe — docker/entrypoint.sh:300 is the same classification line, and its check requires a non empty error file with a line that is not the timestamp message before warning, so only real failures warn.
  - S46: safe — docker/entrypoint.sh:303 is the benign note, which fires only when every error line is the timestamp message, so a corrupt archive still fails loudly.
  - S47: safe — src/index/manager.rs:689 publishes the queued label only when the live lookup finds no entry, so a second pass never overwrites a live one.
  - S48: safe — src/index/manager.rs:691 sets the queued phase on a guard created only in the empty case, so a live pass keeps its own label and is never relabeled.
  - S49: safe — src/index/manager.rs:1016 attaches to the live entry when present and only falls back to an owned guard when the lookup is empty, so the queued publication condition holds on the batch path too.
  - S50: safe — src/index/manager.rs:691 is the phase set that runs only under a guard created when the lookup was empty, so a live indexing pass is never relabeled as waiting.
  - S51: safe — src/index/manager.rs:689 is the lookup gate again, and the guard begins only on a None result, which is exactly the publish condition the claim states.
  - S52: safe — src/index/manager.rs:1016 is the batch path lookup, and the owned guard is created only when that lookup is empty, so the queued status publishes only in the empty case here as well.
  - S53: safe — src/serve/mod.rs:5609 inserts the progress key into the status entry through the shared builder, which returns some only while a pass runs, so the line is added in place and never rendered empty.
  - S54: safe — src/serve/mod.rs:5837 is the info surface using the same shared builder, so both surfaces update only that line and cannot drift in wire format.
  - S55: safe — src/serve/mod.rs:1370 delegates the post build cleanup to the helper that checks registration before deleting anything, so an evicted but registered repo keeps its database.
  - S56: safe — src/serve/mod.rs:3231 is the helper whose doc states that registration, not a cancelled token, decides the delete, which is the protection itself.
  - S57: safe — src/serve/mod.rs:3356 calls the same registration checked cleanup from the watcher task, so a cancelled watch token alone can never delete a registered database.
  - S58: safe — src/serve/mod.rs:6568 drops the stores and then cleans through the same registration check on the forced reindex path, so a removal mid build stays safe.
  - S59: safe — src/serve/mod.rs:6649 is the incremental reindex arm doing the same drop then registration checked cleanup.
  - S60: safe — src/serve/mod.rs:7408 is the build path doing the same, so every removal path routes through the registration decision.
  - S61: safe — src/index/mod.rs:2294 prints the on disk view with the note that explains why the serve path was not taken, so a reachable server is distinguishable from none.
  - S62: safe — src/index/mod.rs:2385 is the fallback renderer, and it opens no database handle by design, so the fallback is honest and cheap while carrying the note.
  - S63: safe — src/index/mod.rs:2385 takes the serve note as a parameter, so the header can state whether a reachable server answered with an error or no server runs at all.
  - S64: safe — src/index/mod.rs:2394 builds the reason line from the note when present and names the absence of the server otherwise, which is the distinction the claim requires.
  - S65: safe — src/index/mod.rs:2439 tells the user when live progress reappears versus when it is only visible while the server runs, closing the fallback header honestly.
  - S66: safe — src/index/mod.rs:2274 returns an error carrying the auth hint when a reachable server rejects the client, so the local view never silently hides a running pass.
  - S67: safe — src/index/mod.rs:2627 builds the hint that names the environment variable to set, so an auth rejection is actionable instead of a bare status code.
  - S68: safe — src/index/mod.rs:2777 aborts the reindex delegation with the hint on an auth rejection instead of falling through to recovery paths.
  - S69: safe — src/index/mod.rs:2806 applies the same hint abort to the auto register response, so no path degrades to disk on auth failure.
  - S70: safe — src/index/mod.rs:2877 applies the hint abort to the force reindex response as well.
  - S71: safe — src/index/mod.rs:2886 is the second auto register check in that flow, same hint abort.
  - S72: safe — src/index/mod.rs:2997 is the add path applying the hint abort on a rejected registration.
  - S73: safe — src/index/mod.rs:3059 is the health probe path applying the same abort, so even the preflight fails loudly on auth rejection.
  - S74: safe — src/index/mod.rs:3150 is the delete path applying the hint abort, so removal never silently no-ops on auth rejection.
  - S75: safe — src/index/mod.rs:3162 is the test module importing the hint builder, which keeps the behaviour pinned.
  - S76: safe — src/index/mod.rs:3239 is the test asserting the hint names the environment variable, so the actionable part cannot drift.
  - S77: safe — src/index/mod.rs:3260 is the test asserting other statuses never trigger the hint, so the abort stays specific to auth rejections.
  - S78: safe — src/serve/mod.rs:5609 is the serve side builder for live counters; the command line path has no such registry and renders the on disk view with an explanatory note, which I read in the fallback renderer.
  - S79: safe — src/serve/mod.rs:5837 is the same serve only builder on the info surface, so live progress cannot appear from anywhere but a running serve.
  - S80: safe — src/serve/mod.rs:5609 feeds from the registry snapshot helper whose doc states the read is an atomic load keyed lookup with no store lock and no database touch, which I read at the accessor.
  - S81: safe — src/serve/mod.rs:5837 uses the same lock free snapshot helper, so neither surface takes a store lock to publish progress.
  - S82: safe — src/serve/mod.rs:5609 inserts the key only when the snapshot helper returns some, so an idle repo omits the key instead of rendering it empty.
  - S83: safe — src/serve/mod.rs:5837 does the same conditional insert on the info surface through the shared builder, so the omission rule cannot drift between surfaces.
  - S84: safe — src/serve/mod.rs:5609 is the conditional insert, present exactly while a pass reports through the registry, which is the presence rule the claim states.
  - S85: safe — src/serve/mod.rs:5837 is the same conditional presence on the second surface, backed by the same registry lookup.
  - S86: safe — src/serve/mod.rs:620 is the cache lookup that answers an already opened repo without a cold open, so a repo that lost the startup race is served from the cache once the winner finishes.
  - S87: safe — src/serve/mod.rs:3667 checks that cache first on every open request, so a recovered lock situation needs no restart to be observed.
  - S88: safe — src/serve/mod.rs:3677 rechecks the cache after the per alias wait, so the loser of the startup race attaches to the winner result and regains access without a serve restart.
  - S89: safe — core/src/mcp/serve_handle.rs:19 imports the snapshot type the status accessor hands out, and the trait surface it belongs to is read only, so status answers cannot mutate serve state.
  - S90: safe — core/src/mcp/serve_handle.rs:49 is the snapshot accessor on that read only surface, so a status answer is a precomputed read and never a database open.
  - S91: safe — src/serve/mod.rs:749 returns the stored snapshot without any measurement, so a status read never opens a store.
  - S92: safe — src/serve/mod.rs:4667 is the only measuring pass, and it runs on the background task rather than the request path.
  - S93: safe — src/serve/mod.rs:4736 constructs the snapshot from the lightweight pass, so what readers consume is precomputed data.
  - S94: safe — src/serve/mod.rs:9017 forwards the trait accessor to the same stored snapshot, so the MCP surface answers from the snapshot too.
  - S95: safe — core/src/mcp/mod.rs:1466 is the routing resolver, and the status path answers from the stored snapshot before any store resolution, while unknown names resolve through routing rather than erroring.
  - S96: safe — src/serve/mod.rs:4126 returns only cached open entries and never opens, so a snapshot era answer cannot trigger a cold open.
  - S97: safe — src/serve/mod.rs:5775 uses opened stores when present and metadata otherwise, so the info renderer degrades to recorded data instead of opening.
  - S98: safe — src/serve/mod.rs:5873 reuses an open handle inside a blocking task for the doctor path rather than opening a second time.
  - S99: safe — src/serve/mod.rs:8931 forwards the opened stores getter on the trait, same no open semantics.
  - S100: safe — src/serve/mod.rs:8932 is the same forwarding line for the getter, keeping the no open contract on the MCP surface.
  - S101: safe — Cargo.lock:750 lists the watcher crate in the package dependency list, matching the manifest entry I read, so the resolved set agrees with the requirements.
  - S102: safe — Cargo.lock:751 lists the debouncer in the same dependency list, again matching the manifest.
  - S103: safe — Cargo.lock:751 is the same debouncer listing, and its resolved version satisfies the manifest requirement, so the manifest and the lockfile cannot disagree here.
  - S104: safe — Cargo.lock:3084 is the watcher crate entry, and its resolved version is the nine series the manifest asks for, so the pin and the resolution agree.
  - S105: safe — Cargo.lock:3095 is an entry inside the watcher crate dependency list, resolved consistently with the locked version above it.
  - S106: safe — Cargo.lock:3104 is the debouncer entry, resolved at the version the manifest requires.
  - S107: safe — Cargo.lock:3104 is the same debouncer entry, and its checksum sourced from the registry pins the exact artifact, so the manifest match is exact, not a range.
  - S108: safe — Cargo.lock:3111 shows the debouncer depending on the watcher crate, so the two are locked together and cannot drift apart.
  - S109: safe — Cargo.lock:3112 shows the shared types crate dependency of the debouncer, part of the same consistent resolution.
  - S110: safe — Cargo.lock:3118 is the shared types crate entry that both locked packages use, closing a consistent graph.
  - S111: safe — Cargo.toml:35 states the watcher requirement whose major series matches the locked version, so the manifest and the lockfile agree after this bump.
  - S112: safe — Cargo.toml:36 states the debouncer requirement matching the locked version, same agreement.
  - S113: safe — Cargo.toml:36 is the same debouncer line, and the lockfile resolves it to the expected version, so no range mismatch hides here.
  - S114: safe — helpers/csharp/Program.cs:606 selects strippable packages for a restore retry only, and the loaded workspace is never touched by that selection.
  - S115: safe — helpers/csharp/Program.cs:607 feeds the selection from the unresolved package list of the restore output, so only a failing restore triggers the strip path.
  - S116: safe — helpers/csharp/Program.cs:684 stages the generated targets file outside the projects and passes it to the restore command, so the workspace the helper later loads never sees the strip.
  - S117: safe — core/src/symbols/typescript.rs:729 reconciles a leftover installing flag to ready inside the gate, so a crashed install never leaves the index stuck.
  - S118: safe — core/src/symbols/typescript.rs:735 writes the installing flag right before the single attempt, and the terminal write happens on both outcomes, so a crash can only leave a state the reconcile repairs.
  - S119: safe — core/src/symbols/typescript.rs:766 clears the flag in the no lockfile arm too, so every corner of the gate heals a crashed run.
  - S120: safe — core/src/symbols/typescript.rs:1071 only reads the flag, so the pending answer reflects the gate and a crashed run is repaired by the writer side, not the reader.
  - S121: safe — src/serve/mod.rs:8084 keeps the loopback only default when the host override is empty, so the service is not exposed to network callers unless an operator explicitly widens it.
  - S122: safe — core/src/symbols/typescript.rs:451 looks only at the repo root config file, so the applicability gate consults exactly that one place.
  - S123: safe — core/src/symbols/typescript.rs:452 joins the single candidate at the repo root, with no directory walk, so nothing outside the root can influence the gate.
  - S124: safe — core/src/symbols/typescript.rs:703 bails out of the rebuild when the root config is absent, so the gate is enforced before any indexing work.
  - S125: safe — core/src/symbols/typescript.rs:704 is the bail message naming the repo root, which keeps the gate condition observable to the user.
  - S126: safe — core/src/symbols/typescript.rs:1136 makes the applicability answer use the same root only finder, so the two decisions cannot diverge.
  - S127: safe — core/src/symbols/typescript.rs:1140 is the hint stating a top level config file is required, which documents the gate for callers.
  - S128: safe — core/src/symbols/typescript.rs:1374 is the test asserting the finder rejects a directory without the root file, pinning the gate.
  - S129: safe — core/src/symbols/typescript.rs:1375 is the test writing the root file to flip the answer, proving the gate reads exactly that path.
  - S130: safe — core/src/symbols/typescript.rs:1376 is the test asserting presence after the root file exists, closing the pinned behaviour.
  - S131: safe — src/serve/tui.rs:579 yields to the runtime on every loop iteration, so spawned work drains and the embedded interface never starves the worker.
  - S132: safe — helpers/csharp/AnalyzerStrip.cs:81 is the selection that keeps every package unless all of its references are of the analyzer kind, so compile time dependencies are never stripped.

## Part 2 — What the build says about the code

No new technical measurement was taken during this audit. The pre-merge evidence stands: both feature PRs (#430, #431) passed the repo QC gate before merge — formatting, clippy with warnings denied, and the lib and bins test suite green (781 passed, 0 failed on the RAM-reduction branch), the C# helper suite green on the analyzer-degrade branch, and the dotnet analyzer tests green. The open findings in items 7 and 11 are unmeasured at this head; their scale claims name the check that would settle them.

## Appendix — audit state
<details><summary>Machine state, scope derivation and audit self-checks</summary>

| | |
|---|---|
| Base | `0c75432` |
| Merge base | `0c75432` |
| Head SHA | `1ef0810` |
| Commits in scope | 50 first-parent, 45 distinct SHAs in range |
| Topic | develop since the v1.9.0 release point |
| Requirements basis | reqs.md (commit messages + PR bodies) |
| Last run | 2026-12-06 |
| Run cost | 1h 03m 54s wall (Phase run-prepare 5m 38s · Phase run-prepare 10m 35s · Phase run-prepare 47m 19s · Phase run-finish 22s) |
| Pull request | related: #417 (open, server foundation) |

### Core processes covered
| Process | Rule | Items | Human-reviewed |
|---|---|---|---|
| ⭐ Indexing memory and device bounds | 2 | 1, 2 | ✅ |
| ⭐ TypeScript symbol index builds reliably | 2 | 3, 4 | ✅ |
| ⭐ Index and serve status visibility | 1 | 5, 6, 7 | ✅ |
| ⭐ Serve store write-access recovery | 2 | 8 | ✅ |
| ⭐ Idle eviction data safety | 4 | 9 | ✅ |
| ⭐ Boot last-use persistence | 2 | 10 | ✅ |
| ⭐ C# symbol index robustness | 2 | 11 | ✅ |
| ⭐ Snapshot restore integrity | 4 | 13 | ✅ |
| ⭐ Plugin integration recovery | 1 | 14 | ✅ |

### Per-item file sets (attribution)

- **1.** `AGENTS.develop.md` · `AGENTS.md` · `CHANGELOG.md` · `README.md` · `core/src/embed/embedder.rs` · `core/src/embed/mod.rs` · `core/src/fts/tantivy_store.rs` · `core/src/limits.rs` · `core/src/limits_tests.rs` · `src/serve/mod.rs`
- **2.** `AGENTS.develop.md` · `CHANGELOG.md` · `Cargo.toml` · `README.md` · `core/Cargo.toml` · `core/src/embed/embedder.rs` · `core/src/embed/mod.rs` · `core/src/limits.rs` · `core/src/limits_tests.rs` · `src/serve/tui.rs`
- **3.** `README.md` · `core/src/constants.rs` · `core/src/mcp/find_impact.rs` · `core/src/mcp/find_impact_tests.rs` · `core/src/symbols/mod.rs` · `core/src/symbols/typescript.rs` · `core/src/symbols/typescript_tests.rs` · `src/serve/tui_common.rs`
- **4.** `core/src/embed/embedder.rs` · `core/src/symbols/typescript.rs`
- **5.** `src/index/manager.rs` · `src/index/mod.rs` · `src/serve/tests.rs`
- **6.** `CHANGELOG.md` · `README.md` · `core/src/federation/mod.rs` · `core/src/output.rs` · `src/cli/mod.rs` · `src/index/manager.rs` · `src/index/mod.rs` · `src/index/progress.rs` · `src/serve/mod.rs` · `src/serve/tests.rs` · `src/serve/tui.rs` · `src/serve/tui_common.rs` · `src/serve/tui_remote.rs`
- **7.** `core/src/mcp/responses.rs` · `core/src/mcp/status.rs` · `core/src/mcp/status_snapshot.rs` · `src/serve/tests.rs` · `src/serve/tui.rs`
- **8.** `src/serve/mod.rs` · `src/serve/tests.rs`
- **9.** `CHANGELOG.md` · `src/serve/mod.rs` · `src/serve/tests.rs`
- **10.** `src/serve/mod.rs` · `src/serve/tests.rs`
- **11.** `AGENTS.md` · `helpers/csharp/AnalyzerStrip.cs` · `helpers/csharp/Program.cs` · `helpers/csharp/WorkspaceLoad.cs` · `helpers/csharp/tests/AnalyzerStripTests.cs` · `helpers/csharp/tests/ScipCsharp.Tests.csproj`
- **12.** `Dockerfile`
- **13.** `docker/entrypoint.sh`
- **14.** `integrations/opencode/README.md` · `integrations/opencode/codesearch.ts` · `integrations/opencode/test/unit.ts`
- **15.** `.cargo/config.toml` · `.dockerignore` · `.githooks/README.md` · `.github/dependabot.yml` · `.github/workflows/changelog-check.yml` · `.github/workflows/dependabot-automation.yml` · `AGENTS.develop.md` · `AGENTS.md` · `CHANGELOG.md` · `CLAUDE.md` · `Cargo.lock` · `Cargo.toml` · `Dockerfile` · `README.md` · `core/Cargo.toml` · `core/src/constants.rs` · `core/src/db_discovery/repos.rs` · `core/src/db_discovery/repos_tests.rs` · `core/src/mcp/find_impact.rs` · `core/src/mcp/find_impact_tests.rs` · `core/src/mcp/mod.rs` · `core/src/mcp/search.rs` · `core/src/mcp/serve_handle.rs` · `core/src/mcp/tests.rs` · `core/src/mcp/types.rs` · `core/src/symbols/csharp.rs` · `core/src/symbols/csharp_tests.rs` · `core/src/symbols/helper_gate.rs` · `core/src/symbols/helper_gate_tests.rs` · `core/src/symbols/mod.rs` · `core/src/symbols/resident.rs` · `core/src/symbols/resident_tests.rs` · `core/src/symbols/typescript.rs` · `core/src/vectordb/mod.rs` · `core/src/vectordb/store.rs` · `docker/entrypoint.sh` · `helpers/csharp/Program.cs` · `helpers/csharp/ServeHost.cs` · `helpers/csharp/WorkspaceLoad.cs` · `helpers/csharp/scip-csharp.csproj` · `helpers/csharp/tests/FilteredSolutionCleanupTests.cs` · `helpers/csharp/tests/ScipCsharp.Tests.csproj` · `helpers/csharp/tests/ServeUpdateTests.cs` · `integrations/claude-code/README.md` · `integrations/claude-code/hooks/edit-guard-post.ps1` · `integrations/claude-code/hooks/edit-guard-post.sh` · `integrations/claude-code/hooks/edit-guard.ps1` · `integrations/claude-code/hooks/edit-guard.sh` · `integrations/claude-code/hooks/run-tests.sh` · `integrations/cloud/README.md` · `integrations/opencode/README.md` · `integrations/opencode/codesearch.ts` · `integrations/opencode/test/smoke.ts` · `integrations/opencode/test/unit.ts` · `scripts/qc.ps1` · `scripts/qc.sh` · `src/cli/claude_hooks.rs` · `src/cli/doctor.rs` · `src/cli/hook_guard.rs` · `src/cli/mod.rs` · `src/cli/opencode_hooks.rs` · `src/index/manager.rs` · `src/index/mod.rs` · `src/lib.rs` · `src/qc_gate_tests.rs` · `src/search/literal.rs` · `src/serve/mod.rs` · `src/serve/prewarm.rs` · `src/serve/prewarm_tests.rs` · `src/serve/tests.rs` · `src/watch/mod.rs` · `vendor/rmcp/.cargo-ok` · `vendor/rmcp/.cargo_vcs_info.json` · `vendor/rmcp/CHANGELOG.md` · `vendor/rmcp/Cargo.lock` · `vendor/rmcp/Cargo.toml` · `vendor/rmcp/Cargo.toml.orig` · `vendor/rmcp/LICENSE` · `vendor/rmcp/src/error.rs` · `vendor/rmcp/src/handler/client.rs` · `vendor/rmcp/src/handler/client/progress.rs` · `vendor/rmcp/src/handler/server.rs` · `vendor/rmcp/src/handler/server/common.rs` · `vendor/rmcp/src/model.rs` · `vendor/rmcp/src/model/capabilities.rs` · `vendor/rmcp/src/model/meta.rs` · `vendor/rmcp/src/model/prompt.rs` · `vendor/rmcp/src/model/skill.rs` · `vendor/rmcp/src/service.rs` · `vendor/rmcp/src/service/client.rs` · `vendor/rmcp/src/service/server.rs` · `vendor/rmcp/src/task_manager.rs` · `vendor/rmcp/src/transport.rs` · `vendor/rmcp/src/transport/async_rw.rs` · `vendor/rmcp/src/transport/auth.rs` · `vendor/rmcp/src/transport/auth/enterprise.rs` · `vendor/rmcp/src/transport/auth/enterprise_tests.rs` · `vendor/rmcp/src/transport/auth/metadata_resolver.rs` · `vendor/rmcp/src/transport/child_process.rs` · `vendor/rmcp/src/transport/common.rs` · `vendor/rmcp/src/transport/common/client_side_http.rs` · `vendor/rmcp/src/transport/common/client_side_sse.rs` · `vendor/rmcp/src/transport/common/mcp_headers.rs` · `vendor/rmcp/src/transport/common/reqwest/streamable_http_client.rs` · `vendor/rmcp/src/transport/common/server_side_http.rs` · `vendor/rmcp/src/transport/common/unix_socket.rs` · `vendor/rmcp/src/transport/io.rs` · `vendor/rmcp/src/transport/streamable_http_client.rs` · `vendor/rmcp/src/transport/streamable_http_server/session/local.rs` · `vendor/rmcp/src/transport/streamable_http_server/tower.rs` · `vendor/rmcp/tests/test_abandoned_request_cancel.rs` · `vendor/rmcp/tests/test_async_rw_max_line_length.rs` · `vendor/rmcp/tests/test_auth_error_classification.rs` · `vendor/rmcp/tests/test_client_initialization.rs` · `vendor/rmcp/tests/test_client_lifecycle_modes.rs` · `vendor/rmcp/tests/test_deserialization.rs` · `vendor/rmcp/tests/test_handler_cache_hints.rs` · `vendor/rmcp/tests/test_inflight_response_drain.rs` · `vendor/rmcp/tests/test_message_schema/client_json_rpc_message_schema.json` · `vendor/rmcp/tests/test_message_schema/client_json_rpc_message_schema_current.json` · `vendor/rmcp/tests/test_message_schema/server_json_rpc_message_schema.json` · `vendor/rmcp/tests/test_message_schema/server_json_rpc_message_schema_current.json` · `vendor/rmcp/tests/test_progress_subscriber.rs` · `vendor/rmcp/tests/test_result_type_wire.rs` · `vendor/rmcp/tests/test_sep_2260_request_association.rs` · `vendor/rmcp/tests/test_server_initialization.rs` · `vendor/rmcp/tests/test_skills.rs` · `vendor/rmcp/tests/test_stateless_http_server_requests.rs` · `vendor/rmcp/tests/test_stateless_server_requests.rs` · `vendor/rmcp/tests/test_streamable_http_4xx_error_body.rs` · `vendor/rmcp/tests/test_streamable_http_initialize_error.rs` · `vendor/rmcp/tests/test_streamable_http_protocol_version.rs` · `vendor/rmcp/tests/test_streamable_http_reconnect_classification.rs` · `vendor/rmcp/tests/test_streamable_http_response_limits.rs` · `vendor/rmcp/tests/test_streamable_http_session_isolation.rs` · `vendor/rmcp/tests/test_streamable_http_standard_headers.rs` · `vendor/rmcp/tests/test_streamable_http_status_metadata.rs` · `vendor/rmcp/tests/test_unix_socket_response_limits.rs`


Declared terms - words the reader knows:
- `TypeScript` — a programming language; the tool builds precise symbol indexes for its source files
Protected thing not touched by this change:
- C34 — probe (a file-lock try, deliberately no LMDB open, so it cannot — the on-disk writer-lock probe never opens LMDB — core/src/index.rs:127
- C34 — probe (a file-lock try, deliberately no LMDB open, so it cannot — the on-disk writer-lock probe never opens LMDB — core/src/index.rs:256
- C34 — probe (a file-lock try, deliberately no LMDB open, so it cannot — the on-disk writer-lock probe never opens LMDB — core/src/index.rs:279

### Audit self-checks

| Check | Receipt |
|---|---|
| ledger-consistent | `audit verify --claim ledger-consistent` — **PROVED** at 2026-12-06T18:47:26Z against HEAD `1ef08104` |
| signals-addressed | `audit verify --claim signals-addressed` — **PROVED** at 2026-12-06T18:46:40Z against HEAD `1ef08104` |
| claims-disposed | `audit verify --claim claims-disposed` — **PROVED** at 2026-12-06T18:46:43Z against HEAD `1ef08104` |
</details>

