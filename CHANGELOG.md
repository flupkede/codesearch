# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

<!--
Convention: there is no `[Unreleased]` staging section. New entries are added
directly under the heading for the current pending version (the one
`Cargo.toml` on `develop` is presently building toward — patch auto-bumps on
every PR merge, see RELEASING.md). That section keeps accumulating entries as
more PRs land; when the release is actually tagged, the same section is
finalized in place with a date — no renaming/migration step needed.
-->

## [2.0.1]

### Changed

- **CI runs ~15 min instead of ~36 min.** The xunit suite's `dotnet restore`
  spawns now pass `-m:1 -nr:false` (leftover MSBuild nodes held the child's
  pipes open to EOF, so every suite waited out the 15-min node idle timeout —
  213 tests run in 14 s now); the C# integration step runs only the
  `symbols_csharp_test` suite it exists for instead of every integration test;
  the C# change gate diffs `origin/develop...HEAD` on topic branches (a
  cancelled earlier push can no longer lose the C# run) and also reacts to
  `core/src/symbols/`, the test file and `ci.yml`; `cargo fmt` runs first on
  test-linux so a formatting error fails in seconds; every CI job carries
  `timeout-minutes: 30` so a new hang fails instead of hiding. The auto bump
  commit (PAT push, re-triggers CI and CodeQL) gets its own concurrency group
  and is skipped by every job, so exactly one CI and one CodeQL run validate
  each merge; CodeQL drops its `cargo build` step (Rust analysis is build-mode
  `none` now) and cargo caching moves to `Swatinem/rust-cache` (pinned by SHA),
  whose lock-key fallback stops the version bump from orphaning a ~2.3 GB
  cache entry on every merge.

### Fixed

- **Regex literal search with multi-byte UTF-8 no longer panics the serve.** A regex query containing a multi-byte char (e.g. `§`) crashed the search worker with `end byte index 21 is not a char boundary`: `extract_bm25_query_from_regex` and `regex_has_anchorable_token` walked the pattern byte by byte and sliced the string at raw byte indices. Both now iterate chars, so slices always land on char boundaries and alphanumeric runs are classified per real char. The two-char token floor now counts chars, and the never-panic proptest covers the extractor too.

### Added

- **Index Info shows four pipeline states.** The local overlay always displays `Scanning (fs)`, `Embedding`, `Symbol index` and `Symbol embedding`. Scanning and embedding derive from the existing progress phases, per-language SCIP statuses keep their detail, and symbol embedding is marked `n/a` because SCIP stores symbols in LMDB, not vectors.

- **Phase-1 warmup queue shows `wait`.** Repositories selected for the startup warmup now display `wait` before their turn; repositories skipped by the age gate stay `idle`. Existing `open`/`indexing`/`error` states take precedence, completion or cancellation clears the label, and HTTP, the embedded and standalone TUIs and MCP status share it. Aggregate MCP status counts waiting DB-backed repositories as indexed and searchable.

- **Rust resident freshness for `find_impact` (todo #384).** A resident rust-analyzer no longer
  answers from a stale view: every query first diffs the working tree against the batch
  rebuild's start (a new START meta key) and forwards changed/deleted files to the resident
  (`didOpen`/`didChange` with text — `didChangeWatchedFiles` alone is not guaranteed to apply
  before the next answer); a changed `Cargo.toml`/`Cargo.lock` evicts it and the query answers
  `unavailable`. Answers carry a `resident` field (`live`/`not_loaded`/`unavailable`/`disabled`,
  omitted for other languages): with `live`, `index_stale` alone does not require a refresh. A
  stale definition anchor relocates through `textDocument/documentSymbol` (container-narrowed,
  fail-closed); position queries into changed files skip the stored position table; names and
  positions the batch index never saw answer key-less from the resident (references when unique,
  candidates with file and line when not, `busy` while it indexes). One Rust resident max, and a
  Rust batch rebuild evicts it first and runs under its own cap-1 gate. Peak-memory measurement
  harness included; measured on this repo: 4.44 GB after load, 5.09 GB after an edit — above the
  3 GiB default cap (see todo #390).
- **Per-solution restore record in the C# helper (todo #377 stages 1+5).** `scip-csharp` no longer
  repeats a restore chain that cannot succeed: while the installed-SDK list and restore-input
  CONTENTS (csproj, `packages.lock.json`, `packages.config`, walk-up inputs) are unchanged and each
  recorded project's assets state still matches, its projects are settled — the chain is skipped
  with one `[INFO]` line naming the retry time (record expiry: 1 h when the output names
  NU1801/NU1301, else 24 h) and only uncovered projects run the per-project fallback. The chain is
  bounded to 2x the step timeout, a gated per-project timeout writes the record from its completed
  attempts before the exit-75 gate (the next run resumes fallback-only instead of restarting the
  chain), and restore failures carry `Attempted`/`ErrorCode` with the first error classified over
  stdout AND stderr.
- **LAN opt-in for `codesearch-server` (`--allow-lan` / `CODESEARCH_ALLOW_LAN`).** The server still
  binds loopback only by default; opting in allows a non-loopback `--listen` and disables the
  Host/Origin anti-rebinding guard for that bind (the guard is anti-rebinding, not auth — it is
  meaningless on a chosen LAN address). An invalid combination (non-loopback listen without the
  opt-in) fails fast at startup with a message naming the flag. README documents the LAN-exposure
  security note.
- **Docker deployment for the server**: `docker/server.Dockerfile` + `docker/compose.server.yml`
  with a digest-pinned ParadeDB (pgvector/pg_search) and an init SQL for the schema.
- **`scripts/publish-corpus.sh`**: generic corpus publisher — walks a git checkout and PUTs each
  file to the server's document endpoint via curl `@file` (rawfile body), skipping non-UTF-8
  files.
- **Agent-facing hint for degraded C# restores (todo #377).** A dead private feed can fail each
  project's own `dotnet restore` while the helper still produces an index from surviving
  assets — and the agent working in the repo never learned: the helper's own policy forbids
  `[WARN]` for environment state, so the failures vanished as `[INFO]` lines the hub drops. The
  helper now emits bounded typed `[RESTORE-DEGRADED]` stderr lines (a count line, ≤3 project
  lines with the first error, an overflow line); the hub captures them beside the index
  warnings, parses a `RestoreDegraded` record and persists it in
  `scip_meta[restore_degraded]` (write-or-clear on every rebuild). One shared rendering surfaces
  it everywhere: a clause on the `status` message, a `doctor` Warn row, and a once-per-process
  advisory note on scopeable answers — never a ⚠ icon, never a classify-ladder state, never a
  store failure in `qualify_empty_result`.

### Fixed

- **Nested registered repos are no longer double-watched and double-indexed (todo #362).** A repo
  registered inside another registered repo's root was walked AND watched by the parent too: both
  indexes paid the full flush tail (metadata scan, removal work, HNSW rebuild) for the child's
  files, and group searches returned the same content twice. The parent's FileWalker now prunes
  the subtrees of other registered roots at `filter_entry`, before descending, and the parent's
  FileWatcher drops those events at classification in both `poll_events` and the debouncer path —
  deliberately outside `is_watchable`, whose Remove arm bypasses it, so child deletions never
  enter `files_to_remove` either. Both gates mirror the longest-root-wins semantics
  `containing_repo_alias` already applies to query routing and share one component-boundary,
  UNC- and case-tolerant `path_contains` (moved from serve to `core::file`). Registration stays
  allowed (worktree discovery already refuses nesting); the exclusion set is read from
  `repos.json` at each walk/watcher construction. Registering or unregistering a repo inside a
  live parent's root restarts that parent's FSW: immediately over the serve's own add/remove
  paths, and for a removal via a direct `repos.json` edit at the next reaper sweep (an addition
  via a direct edit lands when the parent's watcher is next recreated); a parent that is
  mid-indexing defers its restart to the next sweep. An existing parent index keeps its
  already-indexed child content (removal
  detection is tracked-but-not-on-disk), so run one
  `codesearch index reindex --force` per affected parent (CLI, TUI or HTTP) to purge it.

- **Fresh worktrees index in seconds instead of ~25 min (todo #392).** The persistent
  embedding cache sat at its 200,000-entry cap and evicted the lexicographically-lowest
  hashes first, so entries written moments earlier were evicted again right away: on a
  29k-chunk repo ~81% of chunks could never hit, and two same-repo worktrees indexed after each
  other took 25 and 24 min with zero reuse. `PersistentEmbeddingCache` now keeps an
  insertion-order LMDB index (`insertion_order`: zero-padded seq -> hash), evicts
  oldest-first and trims to 90% of the cap so it does not re-run on every batch; caches
  written by older binaries rebuild the index on open and stay readable. The default cap
  rises to 1,000,000 entries (~3.2 GB at the measured ~3.2 KB per entry;
  `CODESEARCH_EMBEDDING_CACHE_MAX_ENTRIES` still overrides). Per-pass persistent-cache
  hit/miss counts now log at info level, and the serve worktree-seed message no longer
  claims the cache is "already warm" without checking. Measured: the second
  worktree of the same repo drops from ~24 min to 25 s (28,260 of 28,260 chunks cache hits).

- **The GPU duty cap now bounds ALL background embedding together, not each pass
  separately.** The yielding pool paused each pass proportionally to its own batch time
  but outside the service lock, so concurrent passes (`CODESEARCH_INDEX_JOBS` allows 2+)
  filled each other's pauses and the iGPU sat at ~100% despite the target — two
  ~14-minute refreshes at once stalled desktop composition machine-wide. Every GPU
  mini-batch now runs under one process-wide budget (`embedder::GpuDutyBudget`): a batch
  of `busy` pushes the next allowed start to `end + busy × (1/duty − 1)`, with the guard
  held across wait + embed + account, so the combined busy share converges to
  `CODESEARCH_GPU_DUTY_TARGET` regardless of pass count. Interactive query embeds bypass
  the budget (small and latency-sensitive); the fixed `CODESEARCH_EMBED_PAUSE_MS` pause
  is unchanged.
- **A timed-out LMDB compaction no longer hangs its caller's runtime.** `compact_bounded`
  dropped the compact task's `JoinHandle` on timeout, detaching the still-running copy; the
  `#[tokio::test]` runtime drop joins in-flight blocking tasks, so a wedged copy hung
  `test-windows` for 56 min until job cancel. `CompactBounded::TimedOut` now carries the
  handle (polled by `&mut`, so the timeout leaves it in hand): both production `TimedOut`
  arms log the abandoned run's eventual outcome — making the promised "retry once the
  holder drops" observable in the serve log — and the bounded-compact test drains the
  leaked run under a 60 s bound on a dedicated runtime whose `shutdown_timeout` leaks a
  wedged copy's thread, so the failure names the error and the process still exits.
- **C# helper runs no longer leave MSBuild worker nodes behind.** Every `scip-csharp` spawn
  (index, find-refs, resident serve) now runs in a Windows Job Object with
  `KILL_ON_JOB_CLOSE`, and the hub closes the handle once the child is reaped
  — the kernel then sweeps the whole process tree. Before, every run orphaned its
  `dotnet.exe MSBuild.dll /nodemode:1` nodes plus one conhost each, which idle-drain for
  minutes: 19 runs on one busy worktree stacked ~1500 nodes ≈ 30 GB RAM. Restores now run
  with `-m:1 -nr:false` (no worker-node fleet per restore), the one-shot C# paths share the
  batch adapters' 900 s wall-clock budget (a wedged run is killed instead of blocking its
  helper-gate slot forever), a resident whose handshake fails no longer leaks a half-ready
  helper, and all helper descendants share one hidden console instead of one conhost per
  process.
- **TypeScript installs and helper runs are bounded and never leak (todo #377
  items 33-36, 41).** `run_install` and the `scip-typescript` index invocation
  run through the shared `spawn_capped`/`wait_deadline`/`reap_on_deadline`
  tail: a kill-on-close Job Object, the `scip_helper_timeout_secs()` budget
  and a null stdin (a piped stdin made some CLIs wait on a terminal read
  that never came). A failed package-manager run is remembered in `scip_meta`
  (time, lockfile and `node_modules` mtimes, the original warning): the next
  rebuild skips the package manager instead of paying minutes for the same
  failure, a changed lockfile retries, the skip expires after 1 h, and a
  manual install is adopted only after the helper produced a parsed index —
  every bail arm (timeout, spawn failure, corrupt output) leaves the record
  standing. A helper timeout also persists its warning on the durable
  index-warnings channel, so answers from the still-live previous index say
  why it is stale.
- **A slow `dotnet restore` no longer blocks the hub.** When the C# helper leaves a restore
  running in the background (exit 75), the hub kept waiting on the output pipes that restore had
  inherited: no time limit, helper slot occupied, and the restore-pending state only visible once
  the restore was over. It now returns at once and lets the restore finish on its own.
- **Index progress no longer hits 100% while the last batch is still embedding.** The per-file
  counter advanced the moment a file was read into the batch, so the TUI/status line showed
  `262/262 files (100%)` with the elapsed clock still ticking for minutes while the CPU twin
  finished the slow embed work. Files and chunks now advance together, per completed batch
  embed — 100% means the embedding is done and only the publish + HNSW `finalizing` tail
  remains after it.
- **Ignored-path churn no longer pays a full HNSW rebuild per flush.** Watcher removal events
  arrive ungated by design (a Windows directory delete reports only the directory path, so a
  watchable gate there could drop tracked-file cleanup), so delete waves for build scratch and
  `.tmp` logs reached the flush with zero tracked targets — and a removal-only flush rebuilt the
  vector graph anyway. The rebuild now runs only when the batched removal actually removed
  something; observed as a permanent ~1 core on a repo whose sibling session churned scratch,
  with every repo showing ready in the TUI.
- **The degraded-restore hint now survives a dead feed and clears when followed.** The
  write-or-clear record was cleared by the next rebuild while the feed was still dead: a failed
  `dotnet restore` still writes fresh `project.assets.json`, so the freshness gate skipped
  re-attempting and the rebuild re-observed nothing. The gate now also reads
  `obj/project.nuget.cache` (`"success": false` re-triggers the restore). The per-project
  fallback and the VS MSBuild step classify restore errors over stdout AND stderr (NU11xx/NU13xx
  land on stdout — measured), so the record carries the real first error, and `doctor` shows it.
  While a feed stays dead, that re-trigger repeats the whole restore chain on every helper load;
  on a solution whose per-project fallback outlasts the restore timeout budget (300 s default),
  the hub's three retries exhaust and indexing waits for the feed — the per-solution restore
  record planned for card #377 removes the repeat. Following the hint now clears it: `refresh_symbol_index` no longer answers `fresh` at the same
  HEAD while a record is set (the hint names it after `dotnet restore`), `status` and
  `refresh_symbol_index` no longer burn the once-per-process advisory note (they route but
  never render routing warnings), and the note names its repo. A failed refresh also stopped
  posing as a rebuild: the local path never unwrapped the rebuild's own `Result` from the task
  layer, and the serve path verified only the stored sha — on both, a failed pass over an index
  already at HEAD answered `rebuilt`. The pass result now reaches the answer: `failed`, with
  the error chain.

## [2.0.0]

Major bump for the companion `codesearch-server` stage (upstream #384 stage 2): a second, **optional** binary with its own PostgreSQL storage. The major version marks the new stage, not a breaking change — the local CLI keeps its storage format, commands and behavior, and nothing about it changes. Running the server is an opt-in scenario: it requires PostgreSQL with pgvector/pg_search, listens on loopback only, and existing local indexing and searching work exactly as before without it.

### Added

- **Self-protection deny guards, opt-in (`CODESEARCH_DENY_GUARDS=1`).** Three
  fixed rules, in the claude `grep-guard` hook's Bash path and the opencode
  plugin's bash `execute.before` path with identical denial messages, protect
  codesearch itself: a kill of the codesearch process
  (`taskkill`/`Stop-Process`/`pkill` naming codesearch), a start of
  `codesearch serve`, and a delete of a live `.codesearch.db` are denied with
  a message naming the rule, why it exists and what to do instead
  (`codesearch index rm` releases the LMDB handle; that sanctioned form stays
  allowed, as does `he rule show`). Patterns match the raw command
  case-insensitively, so quoting cannot bypass them; in the plugin the rules
  work in every `guards.mode`, registering the hook even in `off` mode.
  Default off: without the variable behaviour is unchanged.
- **Idle repos wake on a branch switch.** A registered repo only polled its git HEAD while open in `Write` state, so a switch while the repo sat Warm/evicted stayed invisible until the next MCP call cold-opened it — observed as a 33-minute embedding run starting the moment a status query arrived. The serve now runs a throttled wake sweep (`CODESEARCH_WAKE_POLL_SECS`, default 15 s, `CODESEARCH_WAKE_ENABLED` kill-switch) that spawn-free reads each unwatched repo's HEAD file (worktree-resolved, same resolution the file watcher uses); a detected switch waits out the same 60 s quiet window the branch flush uses — repeated switches coalesce into one reindex, with a 10-min staleness cap — then the hub opens the repo exactly like a first call, converging both indexes with the restore gate riding along. Same-branch commits deliberately do not wake (they need a git spawn per poll; the cold-open refresh heals them as before), and federated peers are never polled.
- Separate `codesearch-server` foundation for upstream #384 stage 2: loopback HTTP publication/search with PostgreSQL pgvector and pg_search 0.27.1, server-side embeddings and database embedding cache, persistent repository/file sync state, transactional replacement/deletion and stale-writer revision checks. The local CLI remains unchanged. This stage has no authentication and must not be exposed to untrusted callers; see `server/README.md`.

### Fixed

- **The FSW start wedge is fixed: a stuck watcher start can no longer hold the LMDB env past eviction.** Three layers (todo #330, 2026-12-10 opencode incident). The debouncer is built with `NoCache` instead of the Windows/macOS default `FileIdMap`, whose `add_path` is an uncancellable `follow_links` walk over the whole watched tree — on a junction-heavy checkout (bun node_modules, ~5k reparse points) that walk ran for minutes inside `start_watching` while holding the watcher mutex, so the FSW task never reached its event loop (rename stitching is not needed: the pipeline already handles remove+create). The start also runs via `spawn_blocking` and `select!`s against the cancel token, so a stuck start owns only the watcher Arc while the task's store Arcs drop on cancel, and `start_watching` logs its begin with the repo label so residual slowness is visible before it wedges anything. And when eviction's bounded join still times out, the eviction is deferred — the repo is re-inserted as Warm so it stays open and queryable and the next query re-arms the watcher through the existing Warm→Write transition, the join is retried on the next reaper sweep, and the survivor warning names the holder with deferred context — instead of leaving the repo removed, reopenable into the double-open guard and cached Conflicted for as long as the holder lives; completed evictions only feed the compaction/unload passes, and a repo unregistered mid-join (an `index rm` racing the sweep) gets no resurrected state. A transient env holder that drops on its own keeps the old complete-then-warn behavior.

- **The auto-compact wedge is fixed: a wedged LMDB write lock can no longer hold the compact's copy-source env open forever.** Two layers (todo #334, 2026-12-12 opencode incident — an idle eviction was followed by the auto-compact opening the repo's env as "compact copy source" and blocking forever inside `env.copy_to_file` on the DB write lock, leaving the repo unwritable until a serve restart, with no start log and no timeout). `compact_db_dir` now refuses with a named-holder error when an in-process env is open at the exact db_dir level — new `env_holders_of_exact`, which unlike the starts_with-based `open_holders_under` does not count held `scip/` subenvs, so repos with resident C# workspaces stay compactable; a concurrent open racing the check is arbitrated by the existing double-open guard. And both compact routes (manual `compact_repo` and the idle-reaper's auto-compact) run under a hard timeout (300 s + 20 s/100 MB, cap 1800 s): the manual endpoint surfaces the timeout as an error, the auto-compact logs its start (alias + size) and warns on timeout — the next sweep retries, where the holder guard refuses while the stuck thread lives — and the auto path now mirrors the manual path's `close_shared_envs_under` teardown.

- **A cold open no longer leaves the symbol index on the old branch, and "ready" never hides a broken symbol index.** The cold-open chain was text-only — no HEAD check, no symbol rebuild, no restore gate — and `probe_csharp_index` answered Ready from helper-present + index-file-exists alone; on a C# worktree a single search after a branch switch rebuilt the text index while the SCIP index stayed on the old branch ("degraded · 21h") beside a "✓ ready" row. The watcher now compares each stored SCIP head against the current HEAD once at open and queues the same full rebuild a branch flush runs (restore gate and retry included; unknown heads never trigger, and `heal_missing_symbol_index` stays NoIndex-only); the index-state ladder lives once on the `SymbolIndexer` trait (`classify`) and both `symbol_index_status` and the probe consume it, so text-ready with a stale/degraded/restore-pending symbol index reads Partial, never a bare ready — the MCP status ready message names the symbol state; the Warm→Write transition now runs the initial text refresh the cold-open path already had.

- **`CODESEARCH_DIRECTML_DEVICE` accepts an adapter name, not just an index.** DXGI enumeration order is boot- and driver-dependent on hybrid laptops, so an index pin can silently move to another physical GPU after a reboot (observed: a serve pinned to "device 1" landed on the discrete NVIDIA after the adapter order flipped). A non-numeric value is now a case-insensitive substring of the DXGI adapter description (`intel`, `nvidia`, `uhd 770`), resolved at embedder init; zero matches and ambiguity are errors listing the candidates, never a silent pick. The startup log names the resolved adapter and its index for every mode ("'intel' matched DXGI device 0 (Intel(R) UHD Graphics 770)"), so a moved index pin is visible; a negative index is still an error naming the variable.
- Server publication rejects malformed notebooks without replacing prior index state, orders unique shared cache insertions to avoid reversed-key deadlocks, and provides bounded repository keyset pagination. Split chunks now retain inclusive physical source-line ranges, including fragments of long lines; notebook coordinates remain explicitly synthetic.
- Server documents now preserve extracted documentation for BM25 and embeddings, with cache keys derived from final prepared input (including long-function split headers). The v2 document fingerprint refuses earlier databases until intentional reindex into a fresh database; no automatic reset/migration. Loopback HTTP now rejects hostile/malformed Host and browser Origin values before all routes, without adding authentication.

## [1.9.9] - 2026-12-09

### Added

- **`CODESEARCH_DIRECTML_DEVICE` pins the DirectML adapter.** DirectML's default adapter selection is driver-dependent on hybrid laptops (the "device 0 = iGPU" assumption was a one-machine observation), so embedding could land on the discrete GPU and pay PCIe for every spill. The knob pins the DXGI adapter index; the serve startup log names the active mode ("driver default selection" / "pinned to DXGI device N") so the choice is verifiable in Task Manager's Compute engine. An invalid value is an error naming the variable, never a silent default.

- **`CODESEARCH_GPU_DUTY_TARGET` caps background embedding's GPU share (default 0.9).** A background pass that runs the (often shared) iGPU at 100% makes desktop composition perceptible; after each GPU mini-batch the yielding pool now pauses proportionally to the measured batch time (`batch_time × (1/duty − 1)`), so the pass occupies at most the configured fraction of the GPU's wall time while the VRAM guard and batch sizing stay untouched. `1.0` restores the old unthrottled behavior; CPU embedding keeps the fixed `CODESEARCH_EMBED_PAUSE_MS` pause.

### Fixed

- **Peer secrets can live in the environment instead of plaintext `repos.json`: `remote add --api-key-env VAR`.** The peer entry stores only the variable *name* (`api_key_env`), resolved at request time — an inline `api_key` still wins, a named-but-unset variable sends no key and the remote's own 401 surfaces through federation's warning path, and the two `remote add` key flags are mutually exclusive. All federation call sites (`post_search`, `get_chunk`, `send_management`) and the standalone-TUI key resolution now go through `effective_api_key()`; `GET /remotes` projects the variable name (never a value) alongside the existing api_key-less view.

- **Literal zero-hit notes state what actually ran.** The relaxed OR fallback said "showing relaxed OR results" over an empty list, the raw chunk-content scan said "showing … scan results" when the scan found nothing, and a bare zero hit inherited "Top result has weak BM25 score" from a top result that did not exist — an agent reading only the note then retried or escaped to grep. Every note branch now matches the actual state; the CLI banner and grep-format output carry the same split.

## [1.9.8] - 2026-12-09

### Added

- **RAM-reduction knobs.** The ONNX arena allocator is off by default (opt back in with `CODESEARCH_ONNX_ARENA=1`); `serve` unloads embedding models idle longer than `CODESEARCH_EMBED_UNLOAD_IDLE_SECS` (default 1800 s, 0 = never); the FTS index compacts to a single segment once a commit leaves more than `CODESEARCH_FTS_MAX_SEGMENTS` behind (default 8, 0 = off); the FTS writer heap is configurable via `CODESEARCH_FTS_WRITER_MB` (default 50 MB, floor 15 MB).

- **TypeScript dependency auto-install gate.** `scip-typescript` drives `tsc`, so a repo without installed dependencies could never build a symbol index — the run failed instantly and the index stayed `absent` forever. When a TS rebuild starts and `node_modules` is missing or older than the lockfile, the adapter now runs the lockfile-matched install itself: `bun install --frozen-lockfile` (`bun.lock`/`bun.lockb`), `pnpm install --frozen-lockfile` (`pnpm-lock.yaml`), `npm ci` (`package-lock.json`). One attempt per rebuild — no retry loop; a failure degrades to stale-but-usable (the previous index stands, the failure travels as an index warning and a persisted `failed` state, never a red error). Repos without a recognized lockfile are never auto-installed. Postinstall scripts run (no `--ignore-scripts`): esbuild-class packages need them to place their native binary, and without it `tsc` cannot run — the committed lockfile is the supply-chain boundary. A leftover `installing` state from a crashed run is reconciled at the next rebuild entry, so the pending flag can never stick.

- **`install-pending` index state, surfaced end-to-end.** While the install runs, `symbol_index_status` reports `install-pending` (priority above `absent`), `find_impact` attaches a "dependency install in progress — answer from the previous index" warning beside the C# restore-pending one, the TUI info overlay renders the yellow state line, and the MCP tool description names the state so callers can branch on it.

- **Selective TypeScript indexing via `tsconfig.scip.json`.** A repo-root `tsconfig.scip.json` (machine-local; keep it out of version control in your own repos) overrides the root `tsconfig.json` for the SCIP run, passed as the positional project argument; without the override the invocation is byte-identical to before. `tsc` follows imports, so a narrow `include` still pulls the transitive closure — measured on a large TS monorepo, the selective tsconfig turned a 19-minute OOM-crashing run (exit 134, partial index) into a complete 3.7-minute one.

- **GPU embedding via DirectML (Windows), on by default.** Local ONNX embedding inference now runs on the DirectML execution provider with CPU fallback — no configuration needed; `CODESEARCH_DEVICE=cpu` opts out, `gpu` forces with a warning when the build lacks the provider. Deployed builds need `DirectML.dll` next to the binary (the deploy script copies executables only). A VRAM guard shrinks each mini-batch by its longest text (`batch ≤ 64 × (512/est_tokens)²`): measured on a hybrid laptop, DirectML collapses to 5x-slower-than-CPU when a batch's fp32 attention footprint (batch × seq²) exceeds free VRAM (D3D12 system-memory heaps over PCIe — 128 × seq 512 took 31.9 s per batch on GPU vs 6.5 s on CPU), while below the limit the GPU is ~4x faster per chunk with near-zero CPU. With the guard, index runs of 10,562 chunks measured a consistent 11-18% less CPU time; wall time stayed within run-to-run noise. Default DirectML device 0 (the iGPU on hybrid laptops) measured better than forcing the discrete adapter, which pays PCIe per spill plus wake-up and session compile. An explicit `CODESEARCH_BATCH_SIZE` still wins over the static cap; the longest-text guard always applies. Values below 16 fall back to the adaptive default.

- **Live indexing progress: `codesearch index status <alias>` and a live TUI info line.** Indexing passes publish X-of-Y counters (phase, files done/total with %, embedded chunks, elapsed) to an in-process registry — atomic loads only, never the store lock, so progress costs the indexing pass nothing. `GET /status` and `GET /repos/{alias}/info` carry an optional `indexing_progress` object (absent when idle). The CLI command shows it serve-first and falls back to on-disk totals plus a writer-lock probe (no LMDB open) when the serve is down; a 401 aborts with the auth hint instead of silently degrading. The TUI info overlay (`i`) shows the same line for local repos and peer mounts alike, refreshing every 5 s while open.

- **Queued indexing passes are visible.** A pass waiting for a free heavy-job slot (`CODESEARCH_INDEX_JOBS`) now publishes a `queued` phase, so the TUI table shows `⏳ wait` instead of a misleading `idx`, and `index status` reports `Status: waiting` with the queue age. A live pass of the same repo is never relabeled as waiting.

- **find_impact latency tripwire in `/status` (todo #317).** Per repo: wall-clock latency of the `find_impact` REST mirror (call count, slow calls over 2 s, last/max), the cold-open counter (the "Opened repo in write mode" storm signal), and the HNSW `needs_build` sample recorded at every cold open. Gate starvation and cold-open storms now read as rising numbers on the dashboard instead of requiring forensic serve-log analysis; `find_impact` and `graph_needs_build` keys are omitted until first observation.

- **Interactive reserve slot on the heavy-job gate (todo #317).** Heavy jobs are admitted in two classes: background (serve-start warmup, idle-repo watcher batches; standalone and tests) stays capped at `CODESEARCH_INDEX_JOBS` concurrent runs, while a repo that served a real tool call within the last 5 minutes classifies as interactive and may also take one reserved extra slot — so the repo an audit is actively querying never queues behind a warmup storm (the incident: 17 queued full builds). Total concurrency is bounded at `index_jobs + 1`; a background waiter cancelled mid-acquire hands its class slot back.

### Changed

- **`CODESEARCH_INDEX_JOBS` defaults to 2** (was 1). Embedding already serialises on the per-model mutex, so a second background job mostly overlaps CPU-bound phases with the other's embedding waits; the post-#317 memory work (batch caps, arena off, model reaping) lowered the per-job footprint enough to make the extra concurrent job safe. Set `CODESEARCH_INDEX_JOBS=1` on constrained machines.

### Fixed

- **`index rm` releases a running serve's handles — the worktree is deletable again (2026-12-08 worktree-cleanup pattern).** After an `index rm` that did not reach the running serve (a direct repos.json edit, `--keep-config`, serve briefly unreachable at rm time), the repo stayed open — LMDB mmap plus the FSW task's directory-watch handle on the worktree — until its 30-minute idle eviction or a lucky query, and an agent deleting that worktree right after tripped over both. The reaper now reloads repos.json even when no query comes and drains removed repos (cancel, drop, bounded FSW join); a query naming a removed alias drains the ghost inline and fails as unknown instead of serving the still-open entry; `--keep-config` delegates to serve (`DELETE ?keep_config=true` skips only the unregister step — files deleted, handles released, registration kept) instead of falling back to the CLI's local path that cannot release serve's handles; and `reload_if_changed` no longer detaches the FSW task inline, the unbounded drain that held the env and the watch handle past the removal.

- **Idle-eviction LMDB wedge: a repo could render ✗ error until serve restarted (2026-12-08 opencode incident, todo #131 wedge family).** Idle eviction detached the cancelled FSW task and dropped its handle, so the task's `Arc<SharedStores>` clones kept the LMDB env open for an unbounded drain window. A query arriving in that window cold-opened the repo, tripped the registry's double-open guard and cached `Conflicted`, which then failed every retry while the holder lived — the permanent wedge the single-flight fix (todo #131) cannot cure, because the blocker is a leaked handle, not a racing opener. Eviction now joins the cancelled task (bounded by `BG_TASK_COOPERATIVE_TIMEOUT_SECS`, reusing `await_fsw_shutdown`) before returning; a holder that survives the join is named in one warning line with its exact registry description (the old `warn_if_still_held` was gated on live index tasks and missed every other holder shape); a reopen blocked by an in-process holder reports the real cause — holder names, automatic retry, restart advice — instead of blaming "another codesearch process" it told you to stop; and `warmup_repo` clears a stale cached conflict before its fast path, the same stale-failure rule `get_or_open_stores` already applies, so a repo that is only ever warmed no longer replays a cached error for the serve lifetime.

- **Cold-opened stores are published before the HNSW build wait (todo #317).** A cold open whose graph needed a rebuild held the new stores unpublished for the whole build — minutes under a warmup wave — so every query for that repo waited or fell back while the index was actually complete and answerable. The freshly opened stores now enter the registry before the permit wait and the build, pinned by a test asserting the `ColdOpen` marker ends once the `Write` entry is published.

- **Dead-but-registered MCP sessions answer 404 instead of 500 (vendored rmcp).** A session worker that exits on its own leaves its registration behind (only `close_session` unregisters), so the next client request passed the `has_session` check and then failed inside the session send with `SessionServiceTerminated` — a 500 that derails clients instead of sending them into reinitialize. The `SessionManager` trait gained `is_session_gone`, and the streamable-HTTP layer answers that classification with the spec-mandated 404 Not Found on the request, notification and standalone-stream paths.

- **The idle reaper no longer evicts a repo whose initial refresh is still running.** The lazy-open initial refresh publishes a progress entry but takes no indexing marker, so the reaper's `is_indexing` check missed it — a first refresh that outlasted the idle timeout was evicted mid-embedding, and the eviction killed the refresh's FTS commit with `os error 5`. The eviction sweep also consults the in-process progress registry for the repo's db and restarts the idle clock while a pass is live.

- **Idle eviction no longer deletes a live repo's `.codesearch.db`.** The cold-open FSW task's post-build guard treated "cancel token cancelled" as "the repo was removed" and deleted the DB directory unconditionally — but idle eviction cancels that same token while the repo stays registered, so a healthy index could be wiped mid-serve: the next query reopened a missing database and the repo answered "no index" until a full force reindex. The guard now shares the other post-build guards' `self_clean_if_unregistered` decision — the registration check, not the token, decides — reached through an `Arc` clone of the config lock captured into the task, with a regression test that drives the real cold-open task through an eviction cancellation and asserts the directory survives and the repo reopens.

- **Serve boot no longer wipes `access_times.json`.** The idle reaper persisted the in-memory last-use map verbatim every 5 minutes, and that map starts empty at boot — a restart with no tool calls in the first interval wrote `{}` over the sidecar, and the next boot's warmup age gate then marked every registered repo stale, warming nothing until each was queried. The map is now seeded from the sidecar at boot, before the reaper's first tick; a fresher in-memory stamp still wins.

- **TUI arrow-key responsiveness.** The serve TUI slept an unconditional 500 ms after every event poll, so navigation always lagged ~0.6 s. The sleep is gone; the 100 ms `event::poll` timeout paces the loop and keypresses interrupt it.

- **Snapshot status answers record on the serve dashboard again.** The single-project snapshot branch returns before routing, and routing was the only place a per-repo tool call was recorded — so an agent actively polling `status(project)` left the dashboard's last-tool-call and call-count columns stale. The snapshot branch records the call itself (an in-memory write; the never-open-a-store contract is unchanged and still test-pinned).

- **Analyzer-strip restore hardening (audit findings).** The strip-retry shape test now requires the full VS analyzer-template shape — `IncludeAssets` naming analyzers together with `PrivateAssets=all` — instead of accepting either marker alone: ordinary libraries carry `PrivateAssets="all"` (it only stops asset flow to dependents) and may exclude analyzer assets by name, and stripping one traded a NU1101 restore failure for silent CS0246 noise with the diagnostic gone. And an ungated strip-restore timeout no longer falls through to per-project restores: the strip restore keeps writing the same `obj/` assets files, so the fallback raced it — the caller now returns an honest per-project "not attempted" reason, the same contract as the VS-MSBuild timeout arm.

- **The GPU flag now reflects a provider that can actually run.** `GPU_ACTIVE` was set when the DirectML execution provider was pushed onto the provider list, but the session decides placement later — a Windows host whose `DirectML.dll` cannot load silently ran the CPU provider with GPU-sized mini-batches and a GPU log, halving CPU throughput. The provider is now pushed only when the DirectML runtime is loadable from `LoadLibrary`'s search path (beside the binary, then the system directory), with an info log naming the missing runtime.

- **Concurrent same-repo passes can no longer blank each other's progress.** The queued-pass publication and the batch attach checked the live registry and then registered in two separate steps; two overlapping passes could both see an empty registry and the live pass lost its visible progress for the rest of its run. The registry gained an atomic check-and-insert (`begin_if_absent`), and both call sites use it.

- **The idle reaper unloads embedding models off the async worker.** `unload_idle` dropped the ONNX sessions inline on the reaper's Tokio worker, stalling every task scheduled behind it for the teardown duration (seconds per reap); it now runs in a blocking task, and the sweep body is extracted so the wiring is directly testable.

- **The release image ships only the model cache from warmup.** The warmup run's index database survived into the image beside the model cache (inert litter — discovery goes through the removed registry file); the cleanup now strips the whole home cache except `models`, and the stage header no longer describes the builder-stage warmup the recipe replaced.

## [1.9.0] - 2026-12-02

### Added

- **`codesearch hooks opencode install`**: the OpenCode integration now has a one-command installer, mirroring `hooks claude install`. The plugin (`integrations/opencode/codesearch.ts`) is embedded in the binary at compile time, so a machine without a source checkout gets the full wiring — user scope (`~/.config/opencode/plugins/`) by default, `--project` for `.opencode/plugins/`. A rerun overwrites the file with the binary's own copy; previously the plugin could only be installed by a manual copy from a source checkout.

- **The OpenCode installer now also writes the plugin's settings file when it is missing.** A user-scope install that finds no `~/.config/opencode/codesearch.json` writes a small documented JSONC template (guard mode pinned, comments pointing at the README reference) — previously the plugin silently ran on built-in defaults and the file the block messages name as the escape hatch did not exist. An existing file is never touched; `--project` installs skip the write because the plugin only ever reads the user-scope path; deleting the file falls back to the plugin defaults.

- **Serve's periodic registry heal now also discovers worktrees that were never registered.** The post-checkout hook is fire-and-forget, so a `git worktree add` whose POST lands in a serve restart window (dead port, no listener) leaves no registration and no trace — the worktree stays unsearchable until someone notices. Every `WORKTREE_DISCOVERY_INTERVAL_SECS` (60 s) the status-refresher pass lists the worktrees of each registered repo (`git worktree list --porcelain -z`, one spawn per repo, bare/prunable entries dropped) and routes the roots no alias covers through the ordinary add-repo path — so the throwaway guards, the tombstone refusal and the index build behave exactly as if the hook had fired, and a discovered worktree joins its clone's family identity and worktree-expanding groups automatically. Hook parity is exact: hidden components, OS-temp paths and `index rm --forget` tombstones are skipped silently. Consequence worth knowing: a plain `index rm` of a worktree whose sibling stays registered now returns within one interval (it already returned on that worktree's next checkout); `--forget` is the way to keep one out. The first pass runs one interval after boot, clear of the startup phases.

- **`GET /indexing` long-polls, so the grep guard waits on the event that the index settled instead of re-probing every 3s.** The guard held a grep for up to 120s and asked `/indexing` again every 3s while a refresh was in flight: up to 40 requests, and a model told to "retry in a moment" after each edit. `ServeState` now carries a `tokio::sync::Notify` that every indexing-marker transition fires (begin/end, the watcher callback, stale-marker eviction, the finished-task reap), and `?wait=<seconds>` (clamped to 300; a non-finite value is treated as no wait, since `Duration::from_secs_f64` panics on NaN) registers on it before reading state, so a change between read and await is not lost, then answers the moment the repo settles or at the deadline. `wait=0` or no parameter keeps the old immediate answer, and the response gains `waited_ms` so a caller can tell a hub that honours the wait from one that ignores it. The OpenCode plugin issues that single request and falls back to short probes only for a hub without `waited_ms`; the Claude Code hooks are unchanged and can adopt `?wait=` to drop their loop.

- **Registering a path that contains a hidden (dot-prefixed) folder is refused at both registration sites** (the serve's `POST /repos` and the CLI's `index add`, with `force=true`/`--force` as the escape hatch). A hidden component anywhere in the path — `Temp/.tmpXXXX/wt` scratch checkouts, `.opencode/worktrees`, CI dot-folders — marks a throwaway tree: the post-checkout hook already skips these, and the registration sites now refuse them too, so a direct `index add` or POST can no longer index one. Linked worktrees at ordinary paths stay deliberately indexable: every worktree is its own branch's corpus (searched via its own alias or a worktree-expanding group); an earlier draft of this change refused those — inverted, and reverted before release.

- **serve preloads resident C# workspaces for the most recently used repos.** After the startup symbol pass, up to `CODESEARCH_SCIP_MAX_RESIDENT` workspaces are loaded ahead of the first `find_impact` call; `CODESEARCH_SCIP_RESIDENT_PREWARM=0` disables it.

### Changed

- **The OpenCode plugin's guard default is enforced (`prune`), not advisory (`nudge`).** A machine that installed the plugin but never wrote `~/.config/opencode/codesearch.json` ran on the `nudge` default: the guard injected a prose tip while raw `grep`/`glob` kept flowing — the "prose rule, not enforced" gap, observed live on an agent machine that had done everything the installer asked. The built-in default is now `prune`: `grep`/`glob` are removed from the tool map while the hub answers `/healthz` and the directory maps to a registered repo, the shell-grep bypass is denied on covered targets, and every path still fails open the moment the hub is unreachable (the tools return, and the guidance says so). An invalid `guards.mode` value now falls back to `prune` for the same reason; `guards.mode: "nudge"` (or `CODESEARCH_PLUGIN_GUARDS=nudge`) restores the old advisory behavior explicitly.

- **Dependency wave (dependabot #407, hand-landed):** ctrlc 3.5.3, regex 1.13.2, tree-sitter-php 0.25.2, tree-sitter-proto 0.6.1, fastembed 7.8.0. fastembed 7.8 dropped its tokenizers `onig` selection, so `codesearch-core` now pins `tokenizers` with `default-features = false, features = ["onig"]` — tokenizers' defaults enable `esaxx_fast`, whose esaxx-rs hardcodes `static_crt(true)` and fails `/failifmismatch` against ort_sys' dynamic CRT on MSVC. **clap stays pinned at `=4.6.7`:** 4.6.8+ stack-overflows the CLI on Windows at startup before any output (`codesearch --model not-a-model search query`); reproduced with 4.6.9 and 4.6.10, clean on 4.6.7.

- **The local QC gate builds what CI builds.** `scripts/qc.ps1`/`qc.sh` ran every cargo command on the root package only (no `--workspace`) and `-Fast` skipped the integration tests, so the core crate's tests and all integration tests were never compiled locally — CI went red on each push while the gate reported "mirrors CI". Both scripts now run CI's commands verbatim (workspace-wide fmt/check/clippy/lib tests; the integration tests and the `load-dynamic` clippy in full mode), and `-Fast` compiles the integration tests instead of skipping them. `src/qc_gate_tests.rs` pins the scripts to the workflow's cargo commands.

- **A newly registered repo builds its symbol indexes alongside its text embed, not after it.** The add-repo background task ran `maybe_rebuild_symbols` only after the full chunk+embed pass, so a cold worktree waited out minutes of embedding before its C# symbols even started — the wall-time cost behind "we verliezen teveel tijd" on every fresh worktree. The symbol pass now spawns concurrently with the embed: the SCIP store is a separate LMDB env, the helper gate bounds the C# side while the job gate bounds the embed, and the owner-scoped Symbol marker nests with the task's Reindex marker exactly as the FSW path already relies on. A repo whose symbol index is already fresh still skips the rebuild (the gate decides), so re-registering an indexed repo costs nothing extra.

- **The watcher bounds symbol-rebuild volume, not just concurrency.** Git HEAD-moves are debounced like file changes — the same 60 s quiet window, plus a 10-min staleness cap (`SCIP_BRANCH_DEBOUNCE_MAX_MS`) so a continuous storm still flushes — and the debounced branch refresh runs detached, where it previously ran inline in the watcher loop and once blocked polling for 10 minutes. Above `CSHARP_MAX_INCREMENTAL_GROUPS` (4) `.csproj` groups one full solution rebuild replaces the N cold incremental runs (each pays 16–67 s `workspace_open`; 16 groups cost ~10 min and a Full ran afterwards anyway). `CSHARP_SCIP_CONCURRENCY` defaults to 2: the helper gate serialises per worktree root, so the second slot is cross-worktree only and two compiles of one solution stay impossible. A 110-move/hour merge-script storm that produced 39 builds / 66 min now costs one text refresh + one full rebuild per quiet period.

- **All Claude Code guard hooks run natively**: `codesearch hook grep-guard`,
  `subagent-preamble`, `web-guard`, `edit-guard` / `edit-guard-post` replace
  the per-call pwsh/bash script spawns (~7.4 s per Edit on Windows → single
  fast process, no shell, no jq, no spawned `git`); `hooks claude install`
  registers the binary's own subcommands, writes no script files at all, and
  migrates away every pre-native script registration on re-install.
  Behaviour is the script twins verbatim (kind table, 300 s window, MultiEdit
  all-paths, marker sources 1/1b/2/3, fail-open, atomic state writes;
  grep-guard's /healthz + /indexing probes, wait cap and Bash grep-family
  detector; web-guard's mount topic scoping and 5-minute retry cache; the
  preamble's marker idempotency; the preamble skips empty prompts, which
  the twins rewrite but which fail downstream regardless), with one
  deliberate divergence: the native grep-guard issues a single long-poll
  `/indexing?wait=<cap>` request (PR above) instead of the twins' 3 s probe
  loop — it denies the moment the rebuild lands, opens Grep on a hold that
  expires still-indexing, and falls back to short probes only for a hub
  without `waited_ms`. The `.ps1`/`.sh`
  twins stay in `integrations/claude-code/hooks/` as the contract reference
  for the script-based install path.

- **The C# resident helper applies file edits in place after a Files rebuild instead of reloading the solution.** Project-file changes, update errors and timeouts (`CODESEARCH_SCIP_RESIDENT_UPDATE_TIMEOUT_SECS`, default 30) still reload.

- **`find_impact` infers `language` from `symbol_key`, the file extension, or the single applicable indexer.** An undecided call returns `retry_with` entries to copy verbatim.

### Fixed

- **`Indexing` stays lit for the whole duration of overlapping watcher work.** The watcher's text-indexing flows — the detached HEAD-move refresh, FSW batch flushes and the symbol rebuild pass — all signal through one `IndexingOwner::Watcher` marker per repo, a boolean: whichever flow finished first cleared it for the rest. Since the branch refresh became a detached task (2026-11-24) it runs beside the loop again, and a 758-second refresh healing 1241 files (13,198 chunks on 12 cores) read "idle" from the moment the two-minute symbol rebuild beside it finished — in the TUI, in `/status` (`text_indexing: 0`) and for every marker consumer (the reindex 409 guard, `GET /indexing?wait=`). The callback now counts open windows per alias and the marker stands until the last one closes; an unbalanced end cannot wrap the count, and a leaked begin (a flow that panicked between its two calls) ages out with the marker's own timeout instead of keeping the label lit for the life of the process.

- **The C# column no longer reads `ready` while the text index is being rebuilt.** A repo with an existing C# index showed `ready` through a whole watcher text refresh — the column probed only the symbol side, so a branch switch that re-embedded thousands of chunks left the C# column claiming a settled index while `text_indexing` was visibly running. Where a C# index state exists, the column now reads `indexing` while the embedder runs (and through the display hold) and returns to `ready` only once the text index has settled; a bare `.sln` without a C# index state still never lights the column.

- **The KB git credential is no longer persisted in uploaded snapshots**
  (privately reported as GHSA-pxrc-5gh7-28qj). The cloud entrypoint authenticated
  git by splicing the PAT into the clone URL, so every snapshot carried the token
  in `custom-kb/.git/config` — and since the re-vendor wave, in
  `repos_meta.git_remote` inside `repos.json` as well. The PAT now flows only
  through a per-command credential helper (`GIT_PAT`, never on argv), snapshots
  exclude `.git`, a restored working tree without `.git` is re-attached from a
  fresh clone, recorded remote URLs are stripped at capture and healed on load,
  and the restore scrubs `repos.json` (+`.bak`) of embedded credentials.
  Deployments should rotate the PAT they configured before this fix.
- Cloud index-job: restored snapshots no longer dead-lock the readiness wait
  (serve's warmup age gate is pinned off in job mode), indexes whose HNSW graph
  no longer loads are force-rebuilt and re-verified before upload, repos the
  idle reaper closed are poked back open, and the Docker build carries the
  vendored rmcp again.

- **Recreated-path re-queues pass the watcher's gates, and the watcher now loads parent `.gitignore` files.** `requeue_recreated_removals` (the todo #277 removal-vs-recreation reconciliation) re-queued any removed path that was back on disk without re-running the gates a Create event passes, so delete+recreate churn over build output re-entered the text batch ungated — every binary read failed UTF-8 and warned (measured 2026-11-25: 811 warns/day from one worktree's bin/Debug churn, 141 in a single 208-file flush, plus 2100 from a registered subdirectory's scratch dir). A re-queued path is a create: it now passes the same `is_watchable` gate (gitignore, include list, skip lists, language), and a gate-rejected path keeps its removal — stale chunks stay deleted, nothing resurrects through the side door. The ignore side had the same walker/watcher drift: `build_gitignore` collected only the registered root's own ignore files while the walker (ignore crate, `parents(true)`) also applies every parent `.gitignore` up to the git root, so a registered subdirectory of a repo — a tool dir whose repo-root `.gitignore` carries the blanket hidden-dir rule — was watched with no ignore rules at all. The watcher now collects parent `.gitignore` files from the registered root up to the git root, added topmost-first so nearer files keep precedence.

- **The group-search test fixtures no longer fail on the transient Windows FTS commit race.** The fixtures committed their FTS docs with a bare `commit()`; under load the AV/Search-Indexer segment race (os error 5) discarded the writer and the suite failed at random. They now redrive the pass — re-add the doc on a fresh writer, commit — on the same `is_transient_fts_commit_error` classifier the production paths use (`retry_on_transient_fts`), with fixture-sized backoffs.

- **A semantic search against a repo whose first index build is still running answers with a wait state, not a bare error.** The store reports `Index not built. Call build_index() after inserting chunks.` until the HNSW graph exists — it is built once, after the last embed batch — and the search path surfaced that string verbatim as the tool's answer, so during a cold worktree's first build every semantic query "failed" and the calling agent fell back to grep for half an hour (field incident, WT3). The `Index not built` chain is now classified as first-build-in-progress on BOTH scopes: single-project (`mode="semantic"` answers a scoped "still building — retry in a few minutes / pass `wait_secs` / use `mode=\"literal\"`" note, hybrid/auto keep their FTS results with the same clear warning) and group fan-out (pending legs get the scoped message/warning per alias instead of surfacing the raw per-repo error; `wait_secs` is honored there too — each pending leg is waited out and retried once). The new optional `wait_secs` parameter (clamped to `SEARCH_WAIT_MAX_SECS`=120, under typical MCP client timeouts) has the call wait on the same `Notify` every indexing-marker change fires — then answer normally the moment the build lands; a settled wait whose retry still reports unbuilt (a build whose final `build_index()` failed) re-classifies to the pending answer instead of the bare error. The wait primitive lives on `ServeHandle` (`wait_indexing_settled`, default false for local stdio mode) and mirrors `GET /indexing?wait=`'s register-before-read loop.

- **A transiently failing `git rev-parse` no longer triggers phantom full-refresh storms.** `GitHeadWatcher::check` compared `(head_content, resolved_commit)` with plain inequality, so a commit hash resolving to `None` under git contention (a runner hammering the same repository) flapped against the cached `Some` and reported a "Git branch changed" on every other poll — each report re-running a full incremental refresh. On a large worktree the refreshes outran convergence: the text index stayed hours stale and searches silently served pre-refresh content while the symbol index stayed fresh. A failed resolution is now *unknown, skip the cycle* (pure `classify_head_change`, matrix-tested): the cache keeps its resolved value, a first successful resolution adopts silently, and only a moved commit or a changed HEAD file reports. Every scopeable answer (`search`/`find`/`explore`/`get_chunk`) also gains a routing note naming queried repos whose refresh is in flight, so an agent can tell "not in the index yet" from "not in the code" — sourced from the same incident, where the calling agent had to fall back to git diffs.

- **Security (Aikido/RUSTSEC wave):** root `Cargo.lock` bumps cookie 0.18.3 / url 2.5.9 / rustix 1.1.6 (RUSTSEC-2026-0594/0592/0486); `rmcp` re-vendored 3.5.0 → 3.9.0 — clearing its three DOS advisories — with the `[codesearch bridge]` re-applied verbatim in `negotiate_protocol_version` (pinned by `tests/mcp_protocol_bridge.rs`) and the shipped vendor lock freshly resolved (webpki-root-certs, rustls-webpki, quinn-udp, ctutils, tokio, rustix, url); the C# helper takes a direct `Microsoft.Build.Tasks.Core` 17.14.8 reference (CVE-2025-26646) that wins over the vulnerable transitive 17.7.2 while Roslyn stays pinned at 4.13.0. Upstream-pinned leftovers (rand 0.9.5, weezl, moxcms, lzma-rust2, unmaintained bincode/paste) are ignored in Aikido with per-finding reasons: each is held by a dependency ceiling (hf-hub/tokenizers/tantivy pin `rand ^0.9`; image 0.25.10 / ort-sys rc.15 pin the rest), and the two SAST path-traversal groups are false positives under the documented local-tool threat model (`PathGuard` already guards the .NET sites).

- **`System.Security.Cryptography.Pkcs` + `System.Security.Cryptography.Xml` pinned to 9.0.23 in both helper projects (GHSA-846f-f764-76mx / CVE-2026-84008 and GHSA-23rf-6693-g89p / CVE-2026-50648, NU1903 high).** `SignedCms.CheckSignature` re-parses attacker-controlled X.509 data with quadratic CPU cost, `EncryptedXml` consumes unbounded crafted encrypted XML; both ride in transitively via `Microsoft.Build.Tasks.Core`/Pkcs, and direct references win by nearest-wins the same way the Tasks.Core 17.14.8 fix does.

- **The resident C# helper reloads on unknown non-`.cs` changes (razor, cshtml, editorconfig) instead of ignoring them, and `find_impact` candidates after a language pick contain only that language's keys.**

- **Non-C# file changes (docs, text) never reach the resident C# helper or trigger a reload.**

- **scip-csharp helper work is bounded per machine and per worktree.** Index runs, one-shot find-refs and resident spawns share one process-wide gate (`CSHARP_SCIP_CONCURRENCY` jobs, default 2) and run one at a time per worktree root, while separate worktrees of one repo still run in parallel; a resident workspace dropped by a rebuild has exited before its replacement spawns, and a Files rebuild invalidates only the ref-cache keys it affects instead of the whole cache.

- **`find_solution` no longer returns the scip-csharp helper's own transient filtered solutions.** `OpenSolutionFilteredAsync` writes `<base>-filtered-<guid>.sln` next to the real solution and keeps it on disk for the entire minutes-long workspace load; on NTFS it enumerates before the real `.sln` (`'-' < '.'`), so a lookup racing an in-flight load "discovered" the transient file, spawned a resident workspace keyed on it, and that helper's own filtered write became the next discovery input — a chain (`X.sln` → `X-filtered-g1.sln` → `X-filtered-g1-filtered-g2.sln` → …) where every generation is a distinct `WorkspacePool` key with its own resident `scip-csharp serve` process, blowing past `SCIP_MAX_RESIDENT_WORKSPACES` (spawn admission runs at install time, after the minutes-long load, so N concurrent generations all load in parallel). Six live helpers were observed on one repo within six minutes. Discovery now skips any `.sln` whose stem ends in `-filtered-<32-hex guid>`, which also re-aligns `rebuild`'s pool-eviction key with the spawn key (an evict for the real solution never matched a chained resident, so stale workspaces survived rebuilds) and lets the existing `CleanupStaleFilteredSolutions` hygiene purge any leftovers a hard-killed load leaves behind.

- **Worktrees under a hidden folder no longer get auto-registered and indexed.** The global `post-checkout` hook (installed by `codesearch hooks git install`) already skipped throwaway checkouts under the OS temp dir, but agent-managed worktrees live elsewhere — typically `.opencode/worktrees/<name>` inside the repo — and still landed in `repos.json` as indexes for trees that die with the session. The hook block now also skips any checkout whose path contains a hidden folder segment (a path component starting with `.`); already-installed hooks pick the new block up through serve's startup self-heal.

## [1.8.11] - 2026-11-19

### Fixed

- **The Claude Code `edit-guard` no longer permanently wedges `.cs` edits when the C# symbol index is missing.** `edit-guard-post` attributed its "consulted" markers only to file-ish input fields (`file`/`path`/`file_path`) — but `find_impact`'s schema names its target `symbol_name` and carries no path, so a C# consultation (the exact call `edit-guard` demands for `.cs`) never wrote a marker: every `.cs` edit in a registered repo was denied forever, retry-loop included. Markers are now attributed from three sources: the file-ish input fields (unchanged, for older schemas); every path the tool *response* mentions — `path`/`file` fields at any depth, including inside the JSON-stringified MCP text envelope or a string `tool_response`, with serve-style alias-prefixed/project-relative paths joined onto the registered root of the call's `project` alias — so one consultation marks every file it listed instead of re-consulting per file; and a repo-level marker on the project's registered root when the response carries no path at all (empty result / "no SCIP backend"), which `edit-guard` accepts for any file in that repo for the 5-minute window. New shared helpers `registered_project_root`/`resolve_result_path` (bash + PowerShell twins) do the alias→root resolution. Calls scoped with `cwd` instead of `project` (serve-mode agents) resolve the same way against the cwd repo's registered root — response paths mark files, a pathless consultation marks the repo root — and the path-like `find(symbol=<path>, kind="usages")` call the guard itself demands marks the path it names, while response values without a path shape (bare symbol strings) write no bogus `<root>/<symbol>` keys. Not covered: `CODESEARCH_SERVER` pure-remote setups have no local registry to resolve against, so there the guard still requires a file-ish input field.

## [1.8.6]

### Fixed

- **A deleted worktree's `.codesearch.db` no longer stays locked by the serve hub.** Deleting a worktree whose index the hub had open stopped at the LMDB files and left a directory containing nothing but `.codesearch.db`; because that path technically exists, reconcile kept the alias registered while the shared SCIP env stayed pinned in the strong env cache, locking `scip/data.mdb`/`lock.mdb` until the next serve restart. Reconcile now reclaims such leftover shells (unregister + evict, unless a build is running), releases shared envs whose directory vanished outright, and finishes the interrupted deletion including the empty parent folder — `wt remove` and Explorer deletes complete without a restart.
- **Temp-dir checkouts no longer pollute the global `repos.json`.** The machine-global `post-checkout` hook (installed by `codesearch hooks git install` via `core.hooksPath`) auto-registered every `git checkout`/`git worktree add` with a running serve — including throwaway test fixtures and scratch worktrees under the OS temp directory, whose registrations outlived their directories as stale aliases (`wt`, `wt-2`, …) that no cleanup could keep up with. Three layers: the hook block now skips checkouts under `$TMPDIR`/`$TMP`/`$TEMP` (plus `/tmp` and `%LOCALAPPDATA%\Temp` fallbacks), `POST /repos` refuses paths under the OS temp dir with `400` unless `force=true`, and `ReposConfig::reconcile` drops a temp-dir registration whose path no longer exists (a missing non-temp path is still kept — it may be a temporarily unmounted volume).

## [1.8.0]

### Changed

- **The codebase is now a Cargo workspace: `codesearch` (CLI) + `codesearch-core` + a `codesearch-server` placeholder.** The shared library — chunking + tree-sitter, the embedding stack (fastembed/OpenAI/LMDB cache), retrieval (vector/BM25/RRF/rerank), the SCIP symbol layer, federation, db-discovery, and the MCP protocol layer — moved to `codesearch-core` (version 0.1.0, unpublished); the CLI keeps the LMDB storage backend, serve orchestration (axum/TUI/watch), index lifecycle and command wiring, and re-exports the moved modules under their old `codesearch::` paths, so downstream `use` paths are unchanged. MCP handlers address the serve orchestrator through a new `ServeHandle` trait (the CLI's `ServeState` implements it) instead of the concrete type. Shared dependency specs live in `[workspace.dependencies]`; the tree-sitter grammars and other core-only deps left the CLI manifest. CI runs the test/clippy matrix workspace-wide and the Docker image copies the member crates. No behavior change — CLI surface, storage formats and MCP protocol are identical.

- **Precomputed references are enforced; the lazy pre-warm path is removed.** A `lazy` refs-coverage stamp — a full-scope rebuild that produced no references (pre-2.1 `scip-csharp` helpers) — now reads as stale, so serve rebuilds such an index once with the current helper instead of running the hours-long `batch-find-refs` pre-warm after every start (measured ~38 min per 5000 symbols on large multi-project C# solutions). Project-scoped rebuilds (file incrementals, single-project) stamp a new `incremental` coverage that stays fresh: queries resolve cache misses on demand as before. `CSHARP_PREWARM_ENABLED` and the whole phase-3 pre-warm machinery are gone.

### Fixed

- **Test checkouts under the OS temp dir no longer register with serve via the post-checkout hook.** The machine-global hook POSTed every branch checkout and `git worktree add` to serve — including throwaway test fixtures and scratch worktrees under `%TEMP%`, whose registrations outlived their directories and reappeared as ghost worktree rows after every test run. Three layers close it: the generated hook block skips checkouts under `TMPDIR`/`TMP`/`TEMP` (plus `/tmp` and `%LOCALAPPDATA%/Temp`), comparing both sides in 8.3 short form via `cygpath -m -d` so a native-spawned short TEMP (`C:\...\DEVELT~1\...`) still matches a long checkout path; `POST /repos` refuses temp-dir paths with 400 unless `force=true` (ordered after the tombstone guard so a tombstoned alias keeps its specific refusal); and `ReposConfig::reconcile` drops a temp-dir registration whose path is gone (missing non-temp paths still stay — possibly an unmounted volume). Fixture paths in `repos_tests.rs` moved off `/tmp/*` so Linux CI doesn't prune them mid-test.
- **The warmup age gate finally gates: a warmup open no longer re-stamps "last used = now".** `warmup_repo` fed `touch_access`, which refreshed the persisted `access_times.json` for every repo it opened — so on every boot the whole registry received a fresh timestamp, `CODESEARCH_WARMUP_MAX_AGE_DAYS` read it and skipped nothing, and every repo warmed again (self-sustaining). Warmup now starts only the reaper's idle clock (`touch_access_cold`); the persisted sidecar learns last use from REAL queries, reindexes and registrations only. One-time data fix: the polluted sidecar was reset, so the gate takes effect on the first boot with the fix (still-recent real usage warms; anything untested for 5 days lazy-opens on its first call).
- **The phase-2 symbol rebuild pass honours the warmup age gate — startup no longer compiles every stale C# solution.** With the age gate keeping phase-1 from opening unused repos, phase-2 still queued a full scip-csharp rebuild (whole-solution compile, ~2 min, ~10 cores) for EVERY stale C# repo on every serve start; two concurrent helpers starved opens and searches behind the process-wide job permit until queries timed out ("Repository still being opened (waited 20s)"). Phase-2 now partitions candidates through the same `access_times.json` gate: unused repos are not eagerly rebuilt — they serve their existing index and converge via watcher/branch changes or an explicit reindex. The wave also defers to foreground: a rebuild slot parks while genuine tool calls are flowing (`most_recent_tool_call`, 30s quiet window), so a search on a not-yet-opened repo wins against the wave, and cold opens probe `index_health` BEFORE taking the process-wide job permit — an open whose persisted graph is already usable never queues behind a heavy job at all. `CODESEARCH_PHASE2_SYMBOL_REBUILD=0` skips the pass entirely, and `CSHARP_SCIP_CONCURRENCY` defaults to 1 (was 2): one solution compile at a time.
- **The scip-csharp helper version warning compares against the real product version again.** After the workspace split the check compared the helper's version against `codesearch-core`'s own 0.x `CARGO_PKG_VERSION`, warning on every correctly-deployed helper ("reports v1.8.5 … but codesearch is v0.1.0"). The CLI now injects its version into core at startup (`set_app_version`); the check falls back to core's own version only when nothing was injected.
- **scip-csharp tests (and CI) can no longer silently evaluate with the wrong .NET SDK band.** The runner image ships a .NET 11 SDK (11.0.100) alongside 10.x since 2026-11-15, and `dotnet` resolves the latest installed one — the 11.0.100 Razor source generator cannot be driven by the helper's pinned Roslyn 4.13 and produced NO output (its failure was invisible: the generator driver's run diagnostics were discarded), so `BlazorFixture_GeneratorRunResolvesCodeBehindMembers` failed with CS0103 cascades while the identical local Windows run passed. The repo now carries a root `global.json` pinning the 10.0.4xx band (`rollForward: latestFeature`), which makes every dotnet command — restore, test, and the shipped helper's existing global.json-pin SDK registration, which was dormant because no pin file existed — resolve the pinned band; the test workspace now registers the pinned SDK explicitly (same rule as `TryRegisterMsBuild`) and logs which one it chose; the generator driver's error/warning run diagnostics render as an `[INFO]` line naming the project. CI pins the integration job's SDK to the same exact version.
- **The default build stops with guidance on CPUs without AVX2 instead of dying with SIGILL.** Before any local ONNX consumer initializes (embedder and neural reranker), the shared pre-flight checks AVX2 on x86_64 and exits with an error that names the fix — build with `--no-default-features --features load-dynamic` and set `ORT_DYLIB_PATH` to an official ONNX Runtime release — instead of letting the prebuilt binaries crash with an illegal instruction at first use (reported on a Xeon E5-2640; follows up on the `load-dynamic` opt-in build).
- **The serve startup no longer opens every registered repo.** Phase-1 warmup now applies an age gate (`CODESEARCH_WARMUP_MAX_AGE_DAYS`, default 5, `0` = warm everything): repos whose persisted last use is older — including repos never used since the sidecar existed — stay cold and lazy-open on the first tool call that names them. Warming all registered repos mapped every index into the working set at boot (26 repos → ~17 GB of file-backed cache with a ~0.3 GB private heap), which looked like a memory leak. Stale-but-registered repos whose path is gone are still unregistered by the status-refresh self-heal.
- **The Claude Code edit-guard gates code files only; docs and config are never blocked.** A `Write` to a `.md` file in a registered repo used to demand a codesearch consultation first — the per-extension catch-all treated every non-SCIP extension as consult-worthy, so editing a doc, config or data file meant a pointless `find kind="usages"` round-trip on a path a usages lookup can never answer for. The guard now derives a consultation kind per path: `find_impact` for SCIP-backed languages (`.cs .ts .tsx .mts .cts`), `find(kind="usages")` for other source code — mirroring the code-bearing classes of the indexer's own extension map, including `.sql`, `.ipynb` code cells and `.razor`/`.cshtml` — and no kind at all for docs/markup/config, which pass without any marker. The gate keys on extension only, so filename-mapped code files (`Dockerfile`, `Makefile`) pass too. Hook twins stay behaviorally equivalent; allow cases (`.md`, `.json`) and deny cases (`.razor`, `.sql`, `.ipynb`) are pinned in `run-tests.sh`.
- **The grep guards scope by the command's target, not by the session directory.** Reported live: a session inside the indexed `kcharts` project had every shell `grep` denied, including one run in `/tmp` over freshly downloaded docs and one in a *different* indexed repo (`platform/audits`), with a message telling it to search `kcharts`. The OpenCode plugin's bash guard now parses the command into pipeline segments, resolves each grep's path operands against the tool's `workdir` and any leading `cd DIR &&`, and only acts when a target lands inside a registered repo — naming that repo's alias and root path in the message. The native `grep`/`glob` guards follow the same rule from their own `path` input. Both Claude Code hook twins (`grep-guard.sh`, `grep-guard.ps1`) resolve a Bash grep's operands the same way instead of assuming the session cwd; with no operand the old cwd behaviour stands.
- **A shell grep used as a stream filter is no longer denied.** `find . -type f | grep -v '^./.git/'` and `git log | grep -i fix` read no files: they cannot be the code-search workload the guard exists to reroute, so they pass in every mode. Shell redirections (`2>/dev/null`, `> out.txt`, `2>&1`, `< file`) are parsed as operators, not path operands — a redirect target used to be resolved as a project path (reported: `.../druid/2>/dev/null` blamed on `kcharts`). Grep that does read files (a path operand, `-r`/`-R`, behind `xargs`, or no stdin and no operand) is still inspected inside an indexed project. Quoted pattern mentions are still not invocations.
- **The shell-grep guard follows `guards.mode` instead of always denying.** In the default `nudge` mode a shell grep of an indexed project now RUNS and gets the one-time tip naming the covering project: the intent is "try codesearch first", not "block grep". `prune` and `block` still deny it, because those modes hide or disable the native tools and the shell would be a trivial bypass. The tip and the denial both follow the command's own target, so a grep in `/tmp` or in a sibling repo is never blamed on the session's project.
- **Shell-grep targets keep their case and follow Windows mount forms.** `resolveShellPath` used the comparison normalizer, which lowercases on Windows, and the guard shows its targets to the user and asserts them in the unit table; it now normalizes lexically with the case intact (coverage matching normalizes both sides anyway) and strips a `\\?\` prefix. On Windows only, Git Bash (`/c/dir`) and WSL-style (`/mnt/c/dir`) operands resolve to the drive they name instead of staying POSIX-absolute, which had let an in-repo grep written in mount form slip past `guards.mode: "block"`; on a POSIX host both are real absolute paths the registry stores as such, so they are left alone.

### Added

- **`codesearch index compact <alias>` + POST /repos/{alias}/compact + TUI `C`: LMDB maintenance (the SQL VACUUM).** An LMDB file never shrinks — deletions only grow the freelist, and the file keeps its all-time high-water size forever. Before the batched re-index wave every changed file drove a full HNSW graph rebuild, which drove multi-GB high-water marks (a real repo measured 8.1 GB against 3.4 GB for a fresh build of the same corpus; 59% of its pages were dead). Compaction opens the env, `copy_to_file(CompactionOption::Enabled)`s the live pages, and atomically two-phase-swaps the fresh copy in (rollback rename, Windows rename-retry budget, crash-safe at every step), raises the persisted map to ~2× the live size and stamps `last_compact_unix_ms` into metadata.json. The idle reaper auto-compacts repos evicted after `CODESEARCH_COMPACT_INTERVAL_DAYS` (default 5, 0 = off; 30 s settle delay, skipped when re-opened meanwhile); both TUIs surface `C`-compact on the selected repo and the info panel shows the last compact per repo.
- **`index rm --forget` tombstones an alias so it stays removed.** A removed repo that kept coming back (whatever re-adds it — a script, a hook, an unnoticed CLI) can now be buried: `codesearch index rm <alias> --forget` records the alias in `~/.codesearch/removed_aliases.json`, and every later re-registration attempt — serve `POST /repos` and the local `index add` build path alike — is refused with a conflict that names the removal date, instead of silently resurrecting hours of index work. `codesearch index add --force` overrides the guard and clears the marker as a side effect of the successful registration. Writing the tombstone file is panic-guarded under test the same way `ReposConfig::save` protects the real registry.
- **Serve logs an audit trail of repo mutations with the caller named.** Every mutating HTTP request (add/remove/reindex/reload — POST/DELETE/PUT/PATCH outside `/health`) now logs who made it: the request line gains the peer socket plus the client's `User-Agent` and `X-Codesearch-Client` header, and every codesearch CLI/federation client attaches that header automatically (own pid, parent pid — the process that spawned the CLI, e.g. an MCP server or script — and executable name). Per-handler `AUDIT` lines record WHAT: `add` (alias, resolved path, model, force), `remove` (alias, whether the DB actually deleted), `reindex` (force/symbols flags). Together this turns the serve log into an answer for "who re-registered this repo" instead of a wall of anonymous `POST /repos → 202` lines.

- **Registering an umbrella directory warns about the git repos below it.** `codesearch index add` on a parent that contains nested git roots now lists them and suggests registering each child (plus a group for cross-repo search); the OpenCode plugin's scope block calls out a session that sits in its own git repo but is covered only as part of a parent project. Both address the `kcharts` registration shape: the parent index silently covers a child's files under the parent's ignore rules and alias.
- **Opt-in `load-dynamic` build for CPUs without AVX2.** The prebuilt ONNX Runtime that `ort` downloads at build time requires AVX2 on x86_64, so codesearch died with `SIGILL` on older CPUs (reported on a Xeon E5-2640) the moment it embedded. `cargo build --release --no-default-features --features load-dynamic` builds a binary that loads ONNX Runtime at runtime from `ORT_DYLIB_PATH` instead, for example Microsoft's official 1.31.x release, which selects its CPU code paths at runtime. A missing or too-old library fails with an error that names the path and `ORT_DYLIB_PATH` rather than a panic inside `ort`. The default build is unchanged: the new `download-binaries` default feature enables the same `ort`/`fastembed` features as before. See README → *CPUs without AVX2*.

### Changed

- **Phase-1 warmup orders by last use, not registry order.** After a restart `codesearch serve` walked registered repos in effectively random (HashMap) order, so the repos an agent was actively querying reliably warmed last and sat Idle while unused ones warmed first. `touch_access` now also records wall-clock last-use in a persisted sidecar (`~/.codesearch/access_times.json`, written on the 5-min reaper cadence and at shutdown via the atomic JSON writer, pruned to registered aliases); phase-1 sorts most-recently-used first, with never-used aliases last and alias-ascending ties. A first query on any repo still opens it on demand — the order only decides what is ready before you ask.

## [1.7.12]

### Added

- **Worktree registration seeds its parent index.** `POST /repos` for a git worktree of a registered main checkout now builds the parent index first when the parent has no usable one. The persistent embedding cache is global and content-hash keyed, so the parent's embeddings make the worktree's unchanged chunks cache hits instead of fresh ONNX runs — a fresh worktree no longer re-embeds the whole tree. Parent failures never block the child, and an already-usable parent index is left alone.

### Changed

- **FSW removal waves are batched.** Deleting files used to cost a ~1 MB `FileMetaStore` load+save, one LMDB transaction per chunk, and a tantivy commit per file (35–87s per removal batch under build contention, serve log 10/11). The watcher now removes the whole wave in one metadata load/save, one vector delete and one FTS commit. Directory removals also work for real: the prefix was matched against tracked keys with the absolute path, so `rm -rf` waves never removed their tracked children.
- **Refresh batches default to a 4096-chunk cap** (`CODESEARCH_MAX_CHUNKS_PER_BATCH`, previously 0 = uncapped). One 13k-chunk ImportData file rode a whole build against `MDB_MAP_FULL` twice and survived only on its final insert retry; the cap bounds per-batch peak memory while oversized single files still insert whole via the insert's resize retry. `0` keeps disabling it.

## [1.7.11]

### Changed

- **FSW event batches and branch refreshes re-index through the serve build path's bounded batch loop.** Changed files used to be re-indexed one by one — per file an embed call, two ~1 MB `FileMetaStore` load+save cycles, a tantivy commit and an O(repo-size) arroy graph rebuild inline on the async executor — ~3s per file on a 41k-chunk repo and far worse while other builds compete. All three callers (serve incremental refresh, the watcher event batch, the branch refresh) now share `index_files_in_batches`: one embed pass, one vector insert, one FTS commit and one metadata save per bounded batch, with a single HNSW build after the last batch. Unreadable files are skipped with their metadata untouched, model unavailability degrades to warn-and-continue as before, and a failed batch publish rolls the batch's fresh vector ids back.

## [1.7.6]

### Added

- **The serve hub resolves `project` from the client's working directory (worktree-safe scoping).** On the first tool call the hub asks the MCP client for its roots and maps a root that exactly matches one registered `project_path` to that index (case-insensitive on Windows, unified separators; zero or multiple matches keep the `scope_required` behaviour). An explicit `project` that differs from the working directory's own index is served with a `warnings` entry naming both aliases, so an agent reasoning over the wrong checkout gets told instead of misled. Because real clients (Claude Code, opencode) send no roots over direct HTTP, the stdio proxy (`codesearch mcp`) now advertises the roots capability and answers `roots/list` with its own working directory — clients configured through the shim get correct worktree scoping automatically. `get_chunk` narrows its fan-out via roots (touch=false preserved); status keeps the full hub overview.

### Changed

- **Worktree-safe scoping now also works for remote-HTTP clients: every scopeable tool accepts a `cwd` argument.** Real MCP clients never send roots over direct HTTP, so root-based resolution alone could not help the common topology. An agent now passes its absolute working directory on search/find/find_impact/explore/get_chunk and the hub scopes to that directory's own registered index (exact normalized match; precedence: explicit `project`/`group` wins, then roots, then `cwd`). Querying an explicit project that differs from the working directory surfaces the mismatch as a `warnings` entry.

## [1.7.10]

### Fixed

- **Cross-project not-found answers no longer claim "store(s) in scope failed" for advisory routing notes.** The project/root mismatch note rode the same warnings vec the empty-result qualification counts, so every miss from a session whose working directory has its own index read as "not trustworthy — 1 store(s) in scope failed" while every store had answered — and `retry_hint` suppressed legitimate tool hints on it. Routing warnings are now marked and rendered as plain `Note:` lines; only real store failures produce the trustworthiness warning (`ambiguous_chunk_payload`'s "candidate list is incomplete" claim got the same treatment).
- **The grep-guard hooks (Claude Code, both Windows and macOS/Linux twins) now wait out a mid-rebuild index instead of deadlocking the session.** A full refresh keeps `/healthz` green while every codesearch call times out, so denying grep in that exact window blocked the only working tool. The hooks poll `GET /indexing?path=<repo>` until the rebuild lands (then deny with "retry codesearch now"), and open grep past `CODESEARCH_GREP_GUARD_WAIT_MS` (default 120s, `0` = the legacy instant wait-and-retry instruction). The `/indexing` probes forward the bearer key on network-bound serves.

### Changed

- **The OpenCode plugin's guards apply the same rebuild wait** before denying `grep`/`glob`/shell-grep: configurable via `guards.rebuildWaitMs` (default 120000 ms) or `CODESEARCH_PLUGIN_REBUILD_WAIT_MS` / `CODESEARCH_GREP_GUARD_WAIT_MS`; older serves without the endpoint deny immediately as before. See `integrations/opencode/README.md`.
- **Version suffix now dates builds:** `+<count>` became `+<count>.<YYYYMMDD>` of the HEAD commit (source-dating, not wall-clock), so a week-old install reads as a week old: `codesearch 1.7.10+1724.20261107`.

## [1.7.9]

### Fixed

- **Migrated to the sysinfo 0.40 fallible `System` constructors.** sysinfo 0.40 removed the infallible `System::new()`/`new_with_specifics()` in favour of `try_new()` variants; all call sites now handle construction failure explicitly instead of relying on removed APIs.

### Changed

- **Dependency bumps: sysinfo 0.39.6→0.40.1, tree-sitter-dart 0.2.0→0.3.0, and a cargo minor-and-patch group update (4 crates) — no API changes on our call sites beyond the sysinfo migration above.**

## [1.7.5]

### Changed

- **File-watcher text indexing no longer flushes on every brief editing pause: the batch quiet gate rose from 2 s to 5 s (env `CODESEARCH_FSW_TEXT_QUIET_MS`, floor 250 ms).** Under continuous editing every pause of 2 s or more closed the gate, and each flush cost an embedding burst on all cores plus a FTS/vector commit — a busy editing session pinned the serve process at ~10 cores. Flushes now fire only after 5 s of true quiet: a measured edit storm (12 bursts) dropped from 12 embedding waves to a single end-of-session flush.

- **Symbol rebuilds coalesce instead of stacking.** Watcher flushes (C# incremental, TypeScript, restore-input FULL, branch-change FULL) that land while a rebuild is already running now merge into one follow-up pass per repo instead of queueing duplicate rebuilds behind the guard. A restore-input FULL absorbs pending C# work, a branch-change FULL absorbs everything, and pending TypeScript work is never absorbed by a C#-only restore FULL (it runs as its own pass right after).

### Added

- **The serve status keeps a repo at "Indexing" for 5 s after watcher activity ends.** The status snapshot samples every ~2 s, so a 1–2 s flush landed between samples and an actively-edited repo read "Idle" while embedding burned CPU. Display-only: the reindex 409 guard still reads the live markers exclusively.

### Fixed

- **scip-csharp cleans up stale filtered-solution leftovers.** Every solution load writes a `<name>-filtered-<guid>.sln` next to the real solution and deletes it afterwards — but a crash before that delete left it behind in the repo. Creating a new filtered solution now sweeps older `<name>-filtered-*.sln` leftovers first (case-insensitive, best-effort, count to stderr).

## [1.7.4] - 2026-10-28

### Added

- **Optional OpenAI-compatible embedding provider.** Keep local/offline fastembed by default, or configure one remote strategy (including LiteLLM/Bedrock proxies) with environment-only credentials, bounded batches, retries and deadlines. Setup/doctor support remote probes without model downloads. Index metadata and embedding caches isolate provider/model/dimension/input settings; changing strategy requires a `--force` rebuild. Failed embedding batches preserve completed files and previous versions of unfinished files.

- **Space toggles collapse/expand of worktree families and peer groups in the serve TUI.** The family tree made big fleets longer than one screen, and there was no way to hide what you were not working on. Space resolves the selected row's group (a family main, a peer header, or a child walking back to its anchor) and toggles it; collapsed groups hide their children from the rendered rows while the anchor row stays selectable so space expands again. The footer gains a space hint; the remote dashboard has no grouping, so space is a no-op there.

- **PageUp/PageDown page through the repo table.** The selection moves by one page — the frame's body height minus the table header chrome, captured during draw — clamped to the row range; a page at or above the row count degenerates to Home/End. Wired into both the embedded and the remote dashboard loops.

### Changed

- **The local repo Info overlay (`i`) builds off the UI loop.** Its file/meta reads ran synchronously in the event loop and blocked every redraw, making arrow-key navigation feel slow whenever an overlay was requested. The build now runs in a background task and arrives over the existing doctor channel, tagged with a generation so a superseded request can never apply; the overlay appears when ready.

### Fixed

- **Dependency bumps: fastembed 7.3→7.5 (Qwen3 reranker: f32 scores without padding, long-text kept-prefix tokenization, shared prompt head per score call) and uuid minor/patch — no API changes on our call sites.**

- **The serve TUI could delete the wrong repository.** The render shows tree-ordered rows (worktrees grouped under their main, peers grouped), but the ShowInfo/RunDoctor/ForceReindex/Remove actions resolved the selected row's index against the unordered registry snapshot — so on a grouped view the confirmation dialog could name (and, once confirmed, remove) a different repo than the row under the cursor. All four action arms now resolve through the rendered rows; remote rows flash a "not supported" hint instead. Peer mounts group in the same tree style: multi-mount peers get a synthetic header row naming the federated peer and its server **hostname** (`<remote-name>/<hostname>`, parsed from the peer URL; no host in the URL falls back to the remote name alone — a group label, so its stat cells render empty), and each of its mounts is `|`-indented beneath it showing the bare repository name — no mount reads as another's parent and the remote name no longer masquerades as part of a repo name.

- **Repos registered before identity capture now join their worktree family after a serve restart.** Startup backfills the missing git common-dir identities for every registered repo (previously only group members were backfilled during group resolution), so the TUI family tree groups all worktrees under their real main even when the main predates identity capture.

- **Stale registrations now disappear on their own.** Serve unregisters a repo whose stored path is gone and unrelocatable — at startup, and again on every background status refresh — instead of keeping it listed forever as a `not indexed` ghost until someone ran `codesearch index prune` by hand. Moved repos are still relocated first via their git-remote identity, and the manual verb stays available for the same sweep while serve is not running.

- **The serve TUI no longer decays into unreadable columns, and worktree families render as a tree.** The family note ("worktree of …", up to ~40 chars) was budgeted into the alias column, so on busy fleets the alias column overflowed and ratatui clipped every column from the left. The note now renders in its own dim "Worktree" column (capped at 30 chars with ellipsis), long aliases middle-ellipsis instead of clipping, and the column-width budget accounts for the lock column and ratatui's inter-column spacing. Worktrees now group under their main tree with a `|` indent (families anchor at the main's position; orphans stay indented at the tail), the note text is the bare main alias, and `groups list` renders `alias (main)`. Also fixes main-tree election when the main repo was registered before identity capture existed (identity-less mains now win the exact `.git`-path match over a shortest-path worktree).

## [1.7.2] - 2026-10-27

### Added

- **The CLI can now do what the MCP tool can: literal search.** `codesearch search` gained `--literal` (Tantivy primitives directly — no embeddings, no fusion, no model load), `--phrase` (true adjacent multi-word phrases) and `--regex` (matches analyzed tokens, never raw text — punctuation never reaches the token index). A separator-spanning pattern like `ref:classification\s+search=` has anchorable tokens but the token combination never co-occurs, so the BM25 token-regex returned 0 hits while the text existed; both the CLI and the MCP `literal` tool now fall back to a raw chunk-content scan when the token-regex matches nothing, reporting the results as unranked with an explicit `scan_fallback` note. Guidance (plugin + docs) now states the discipline: `phrase` only for true adjacent phrases, `regex` only within a single token.

## [1.7.1] - 2026-10-27

### Fixed

- **Shell grep through the Bash tool no longer bypasses the codesearch-first guards.** Both guard surfaces only watched the native Grep/Glob tools, so a raw `grep`/`rg` in a shell command ran the exact workload the guards exist to reroute (reported live: `grep | head -200 --include="*.cs"` between codesearch calls). The opencode plugin now denies bash-tool commands invoking `grep`/`egrep`/`fgrep`/`zgrep`/`rg` on covered, live repos in every guard mode except `off` (`guards.bash: false` or `CODESEARCH_PLUGIN_BASH_GUARD=0` to opt out) and appends the one-per-session tip when a shell grep slips through while the hub is down; the Claude Code grep-guard hook fires on the Bash tool via the same detector (`Grep` matcher widened to `Grep|Bash`, and re-running the installer upgrades an existing settings.json entry in place). The detector strips quoted spans and compares whole tokens (`echo "grep"`, `progress`, `rgx` pass; pipes, `git grep`, `/usr/bin/grep.exe`, `$()` and backtick substitution deny). Also fixes a latent plugin leak where `resolveSettings` mutated the shared `DEFAULTS` object, so one session's env overrides leaked into every later session in the same process.

## [1.7.0] - 2026-10-26

### Added

- **Worktree groups: registering one member of a git-worktree family makes the whole family searchable as one unit.** Coders work in git worktrees of the same repo, and until now a group had to enumerate each worktree alias by hand — miss one and its code is invisible to every group search. Each registered repo now records its git identity (`git rev-parse --git-common-dir`, with a filesystem-only fallback reading `.git`/`gitdir:`/`commondir` when git cannot run), captured at registration and lazily backfilled for pre-existing entries; the identity is persisted, so a deleted main tree keeps its family. Group resolution expands to every registered repo sharing a member's identity — default on, per-group opt-out via `groups_meta.expand_worktrees` / `codesearch groups add --no-worktrees`, and `@peer` refs plus the virtual `all` group are untouched. Search results collapse exact duplicates within a family (key: family + relative path + content hash) across all three multi-repo paths — semantic, hybrid, literal — keeping the best score, recording alternate origins in `also_in`, and backfilling the freed slots to the requested limit, so a family of four worktrees no longer floods the top-N with the same hit. Provenance is annotation-only and flat where machine-readable: local group hits carry `source` (the origin alias), collapsed hits list `also_in`, status reports `worktree_of`, scope errors list `worktree_families`, and the TUI repo table plus `codesearch groups list` render `main (+ N worktrees)` / `wt (worktree of main)`.

### Changed

- **OpenCode plugin: syntax-shaped queries are routed to ast-grep tools, but only when the host exposes them.** codesearch matches text, not code structure, so the injected guidance now adds one routing line (and the block-mode denial one alternative line) pointing at ast-grep tools such as `ast_grep_search`/`ast_grep_edit` — gated per request on the assembled tool map, so environments without an ast-grep integration see unchanged guidance and no one is pointed at tools they do not have. Unit and smoke coverage pin both the mention and its absence.

### Fixed

- **Read-only vector stores open again after the heed 0.23 bump.** The bump's database-open shims commit their own read transaction per named database (heed 0.23 requires that commit to persist the dbi handles env-globally), but `VectorStore::open_readonly` still opened its data-read transaction BEFORE those commits — a transaction started earlier does not know the handles, so the first data read failed with a bare EINVAL (os error 22). Every `repo_read_only` repo (the whole remote DOCS corpus on the serve replica) failed to open since the bump; the write path already ordered its creates before its bootstrap transaction. The `readonly_reopen` regression test pins the ordering and is green again — it has been the one red test in CI since the bump landed.

- **A cross-shard LMDB registry deadlock is closed, and every symbol query now opens its named databases before starting its read transaction.** `open_holders_under` iterated the registry (holding a shard read guard) while probing the shared-env cache (another shard lock) — the exact inverse of `get_or_open_shared_env`'s populate path, which holds the shared-env write guard across `TrackedEnv::open` → `register()`; concurrent first-symbol-query + idle-eviction/busy-status could block both forever with no timeout. The registry iteration now collects candidates first and probes the cache with no lock held. The heed-0.23 migration mechanically rewrote ~20 symbol-query sites in the C#/TypeScript adapters leaving `env.read_txn()` above the new `open_named_db` calls — one handle-generation behind, the same shape as the readonly EINVAL — masked only because the shared-env init pre-creates all six named databases before any query. Every site now opens before the txn, and a reopen-without-init pin test fails with the live EINVAL under the old order for both adapters.

- **The serve hub no longer leaks Windows kernel mutex handles until the OS handle table saturates and the hub dies.** Two stacked causes, both measured live on a hub that crashed with `os error 1450` (`Insufficient system resources`) and tokio `failed to spawn thread` after holding the process-limit 2²⁴ ≈ 16.7M handles. (1) LMDB's Windows port (lmdb-master-sys 0.2.6, heed 0.23's backend) leaks two anonymous kernel mutex handles per `mdb_env_open`: the env's reader/writer-lock mutexes are created unconditionally but `mdb_env_close` destroys only the resize mutex. (2) The shared SCIP env cache held only `Weak` references by design, so the environment died between operations and every later query re-opened it — ~250 opens/sec on a busy hub, ≈1.7M opens ≈ 3.4M leaked handles, saturating the handle table in about a day. The cache now holds strong references: the SCIP env lives for the process lifetime and `mdb_env_open` runs once per directory (the leak drops to ~2 handles per rebuild, the env-open count itself). A new `close_shared_envs_under` releases the cached env before every in-process DB-directory delete (`index rm`/`clear`/force rebuild in the CLI; `remove_repo`, corruption format-recovery and the orphan-cleanup backstop in serve — the cache-only env would otherwise lock the directory forever), and `open_holders_under` no longer counts a cache-only env as a holder, so idle eviction and the held-in-process status keep their old semantics. The timing after the heed 0.23 bump was churn volume, not new code: lmdb-master-sys 0.2.6 predates the bump and is still the latest release; an upstream fix remains the endgame for the residual per-open leak.

## [1.6.1]

### Fixed

- **`POST /repos` adopts an index that is already on disk instead of clearing and re-embedding it.** Registering a repo (`codesearch index add`, the git-hook path, or a script adding many repos at once) unconditionally ran the destructive force reindex, so a repo that already had a valid `.codesearch.db` — for example one indexed directly before being registered — lost its index and had to re-embed every file, serialized behind the process-wide job gate. The local `codesearch index add` path already reused an existing index; the serve path now matches it. A new index (no `metadata.json`) and an explicit model change still take the force-rebuild path, because changing the embedding model invalidates every stored vector.

- **Adopting an index on `POST /repos` no longer rebuilds the HNSW graph a second time.** The adoption path's incremental refresh already rebuilds the index once under the job gate; the add-repo task still re-ran a full graph build afterwards, doubling the work (serialized behind the job gate) for an identical result. The extra build now runs only on the force-rebuild path, which builds no index internally.

- **The C# helper now evaluates with the SDK pinned by `global.json`, not the machine's default.** `dotnet build` resolves the pinned SDK from the muxer, but the helper registered MSBuild from the default SDK — on machines whose default is newer than the repo's pin (Visual Studio 2026 RC ships the .NET 11 RC), every project evaluated under the wrong SDK and the symbol index degraded with evaluation failures no actual build shows (duplicate `Compile` items, unresolvable project references). The helper now picks the installed SDK the same way the muxer would (exact pin → same minor → same major) and falls back to discovery only when nothing matches.

## [1.6.0] - 2026-10-18

### Fixed

- **The status CPU now reports the whole process tree, not just the server.** The status snapshot measured the serve process alone — during a rebuild wave the scip-csharp helper and its dotnet children do the heavy lifting, so the reported CPU read near-zero exactly when the machine was busy. The snapshot now refreshes all processes, walks the serve process's descendant tree and sums their usage.

- **Razor-generated code references now resolve to the .razor/.cshtml source lines, like VS's ctrl-click.** The C# helper recorded symbol positions with the raw `GetLineSpan()`, so references living inside Razor source-generated trees pointed at generated virtual paths — and since the Razor SDK moved to in-memory source generators (no more `obj/razor/*.g.cs` on disk), those references vanished from rebuilt indexes entirely (find_impact on a ViewModel lost its view-code references). The helper now uses `GetMappedLineSpan()` for both the document path and the ranges: `#line` directives resolve every generated-tree position back to the .razor/.cshtml source file and line, hidden regions keep the last mapping (Roslyn semantics), and trees with no directives at all are dropped. The SCIP symbol indexes get their own builder stamp (`SCIP_INDEX_BUILDER_VERSION`, now `2026-10.2`) so a deployed binary rebuilds them without a text re-embed wave — the text index keeps comparing the unchanged `INDEX_BUILDER_VERSION`.

- **A failed FTS commit no longer leaves the index in mixed generations.** On Windows an indexer/AV filter holding a freshly created tantivy segment file makes the FTS commit fail (os error 5) and the writer is discarded by design — but the per-file incremental paths inserted the new chunks into the vector store first with no rollback, so the failed attempt's ids were orphaned (never in file_meta) while the tracked generation was already deleted: search (FTS) and get_chunk (vector) then disagreed and stale lines kept coming back (seen live on a customer worktree). Three layers now: the per-file paths redrive on the transient race like force reindex already did; a failed publish rolls the fresh chunk ids back out of both stores (file_meta stays old, so the next pass heals clean); and the refresh sweep deletes untracked vector chunks and re-indexes live files whose tracked ids went missing, so already-corrupted indexes heal on the next refresh without a force reindex. get_chunk also warns when the source file is newer than the last indexing write. The fts/ subdir is now marked hidden on Windows too.

- **MCP tools now declare `readOnlyHint` annotations, so Claude Code plan mode auto-allows them.** None of the six tools (`search`, `find`, `explore`, `get_chunk`, `status`, `find_impact`) set rmcp `annotations`, and plan mode only auto-allows MCP tools that declare `readOnlyHint: true` — every codesearch call in plan mode was blocked or prompted (in `-p` mode it failed outright), in the main session and in subagents alike. All six are read-only index queries; they now declare `read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false`, and the 6-tool registration test pins the hint so a future tool cannot ship without it.

- **A force reindex now rebuilds the SCIP symbol indexes too.** `n` in the serve TUI and `codesearch index -f` promised "rebuild everything" but dated from before the symbol indexes existed: the HTTP handler forced the symbol pass only behind the separate `?symbols=true` flag (so a fresh SCIP gate — no `.cs` changes — skipped it), and the TUI's force reindex never ran a symbol pass at all. Field effect: after Razor joined the text index, `find_impact` kept answering from ~19-hour-old references. Force now implies symbols (`finish_force_reindex` is the shared tail of the HTTP and TUI force paths: fresh FSW, then a forced, gate-bypassing symbol pass); `?symbols=true` stays the explicit no-force symbol-only trigger, and a plain reindex stays gate-driven. Local CLI builds (`index -f --local` / delegation failure) still build no symbols — serve owns the symbol pipeline there.

- **Razor markup is now indexed: `.razor` / `.cshtml` ride the text-fallback chunker.** Neither extension had a language mapping, so every Razor file was skipped — field test 2026-10-16 on a customer MVC repo: 9 `.cshtml` files on disk, 0 in the index, and component usage findable only through generated `obj/**/*_razor.g.cs` lines. Both extensions now map to the Html variant (no extractor → text chunking): directives (`@model`, `@inject`, `@page`) and component tags become searchable, without running the C# tree-sitter parser on markup. The watcher and indexer gates key off the same mapping, so incremental reindex covers Razor automatically. Existing indexes keep their chunks until the next reindex. Related deliberate exclusions: `obj/` is now always excluded (always .NET build output — generated code can no longer leak in even when a repo's `.gitignore` misses it), and `.g.cs` / `.designer.cs` suffixes are skipped as generated (the watch layer always claimed `.designer.cs` was excluded; the list never had it). `bin/` is deliberately **not** excluded — several ecosystems keep real scripts there — so the accidental `.g.cs` coverage disappears by design: the real `.razor` files are searchable now.

- **`GET /status` and the MCP `status` tool always answer, even under a heavy rebuild wave.** They used to measure inline in the request path: per registered repo several filesystem probes plus a SCIP LMDB env open and a sysinfo refresh, synchronous on async workers that a rebuild wave (dotnet restore + scip-csharp children) starves — with 28 repos one call took tens of seconds and polling clients (remote TUI, calling agents) piled up and timed out; the project list died the same death. Now a single background task measures (on the blocking pool, one pass at a time — under load the cadence stretches instead of piling measuring tasks onto a starved machine) and stores a snapshot whose readers answer in microseconds. Every answer carries `snapshot_age_secs` (staleness is visible, never a hang) and a `load` summary (`text_indexing` / `symbol_indexing` / `errored` / `refresh_interval_secs`) so calling agents can throttle themselves; before the first pass completes they answer `"starting"` immediately. Cadence: `CODESEARCH_STATUS_REFRESH_SECS`, default 2s.

- **File metadata is persisted once per index batch instead of once per pass.** The vector and FTS stores already commit per batch, but the file-meta cache was only written at the very end of a refresh pass — a serve restart (or a failed FTS commit) mid-pass left the meta empty while chunks existed, and the next open then wiped the whole store and re-embedded everything again. The meta now follows the stores' own commit granularity, and `save()` writes atomically (tmp + rename) so a crash mid-write can never truncate the file.

- **Index caches are no longer wiped on every binary swap.** The chunk file-meta cache and the SCIP symbol meta were stamped with the full package version (`CARGO_PKG_VERSION_FULL`), which the bump-bot moves on every merged PR — so every rebuilt binary treated every repo's indexes as foreign and re-embedded/re-built the whole fleet at each serve restart (field incident 14–15 Oct 2026: ten patch bumps in one day). The stamp is now a hand-bumped generation marker (`2026-10.1`) that changes ONLY when chunker or SCIP conventions actually change; one final full rebuild migrates existing caches. The transient Windows FTS-commit lock race (AV/Search-Indexer holding fresh Tantivy segment files) also gets a second, longer redrive (5s then 20s, was a single 5s pass) and now covers the warmup incremental refresh as well — the two paths whose builds died in the field, leaving repos registered with 0 chunks.

- **The serve TUI/`/status` repo label no longer flips to `idle` while a rebuild is still queued.** Phase-2 pre-marks queued C# rebuilds in the per-language status cache, but the repo-level label waited for the `active_reindexes` marker that only appears when the task actually starts — so during a startup rebuild wave most repos read `idle` with only the C# column showing indexing. A resolved `Indexing` language status now also holds the repo label at `indexing`; it returns to idle/open when the rebuild completes. Queued pre-marks are cleared on the phase-2 skip paths (unresolvable/missing repo) so a skipped rebuild cannot show indexing forever.

- **C# restore-pending retries capped at 3 attempts with exponential backoff, and restore exhaustion renders as a warning instead of an error.** A hung `dotnet restore` burned 20 retries × 60s before the rebuild gave up — and then flagged the index red as if broken. Now: 3 attempts with doubling waits (60s + 120s by default, base tunable via `CODESEARCH_RESTORE_RETRY_INTERVAL_SECS`), after which the rebuild stops with a typed `RestoreExhaustedError`, LMDB stays untouched and the previous index keeps serving. Exhaustion surfaces as yellow `C#⚠ partial` with the reason on every serve path (reindex trigger, FSW full and grouped incremental rebuilds); a real failure still renders red, and a later clean rebuild clears the warning back to Ready.

- **`index add` / `index reindex` stop instead of building locally when the serve reports the alias is already indexing.** A transport-level delegation failure can mean the first POST landed and its 202 never reached the client (field case: the follow-up call got 409 "reindex already in progress", then the CLI built locally anyway and died on the Tantivy lockfile while the serve's own pass was running). On that specific 409 the CLI now exits with "let it finish" guidance; other delegation failures keep the previous local fallback (a registered-but-idle repo indexes locally fine — the pre-push gate depends on it). `--local` remains the explicit escape hatch.

- **Status no longer reports "ready" while a rebuild is running.** MCP `status` (project and group) answers "building" during a rebuild, and the TUI C#/TypeScript indicators show indexing instead of "ready" from an old on-disk index; the fresh-index route and pre-warm no longer set Ready mid-build.

- **The index database directory is now marked hidden on Windows.** The dot in `.codesearch.db` means nothing to Windows: the Search indexer crawled it like any folder, and its scanner holding a freshly created Tantivy segment file is the transient commit race behind the field incidents (os error 5). The indexer skips hidden directories (the `.git` convention), so `SharedStores` now marks the db dir hidden on creation and on every read-write open — existing directories are fixed on the next serve start, best-effort and idempotent.

- **Vanishing repos: failed first builds keep the registration and the transient FTS commit race gets one full-pass retry.** Two field incidents traced to the same root: an indexer (Defender/Search) holds a freshly created Tantivy segment file while the commit opens it (os error 5/32/33), and the add-repo task then silently unregistered the repo and let self-cleanup delete its DB dir — the 202 response was the operator's last word. Now: (1) a full reindex pass is redriven once after a 5s backoff when it fails on exactly that transient class (a pass is idempotent — clear + rebuild — where a commit retry on a half-joined writer is never safe); (2) a failed first build keeps the repo registered with a loud, actionable error (`codesearch index reindex <alias>` heals in place) instead of vanishing.

- **scip-csharp: projects already loaded through a ProjectReference are no longer added twice.** The per-project fallback re-opened them, causing `already part of the workspace` failures and cross-project references missing from the index.

- **NuGet feed failures and the BuildHost `XMakeElements` crash are logged as `[INFO]`, not index warnings.** They are environment issues; an affected project is skipped in the index and the INFO line records it.

- **Serve: `q` quits while a C# rebuild waits for `dotnet restore`.** The restore wait polls the shutdown flag and the runtime gives blocking tasks a 5 s grace, instead of joining a rebuild parked for up to 20 minutes.

- **scip-csharp: MSBuild check advisories and BuildHost shutdown chatter no longer surface as index warnings.** Two more noise classes were observed pinning the serve TUI's ⚠ on healthy-but-advised repos: MSBuild check advisories escalated to load "failures" (live: the Grpc.Net.ClientFactory 2.63 version check — product guidance, the project loads fine and the index is unaffected) and BuildHost crash aftermath (`[BuildHost PID N] Exception while shutting down…` / `…not responding`, which trail the failure the load exception already reports and double-count it). Both demote to `[INFO]` in the WorkspaceFailed handler, extending the audit-advisory policy: the index-warning channel carries index health only. The live shapes are pinned verbatim in WorkspaceNoiseTests.

- **Serve TUI: symbol-index warnings are fully readable and copyable.** The Info overlay (`i`) clipped long warning lines at the modal border — the exact feed URLs that explain a degraded C# index were cut off mid-address. Modal content now wraps instead of clipping (the modal grows with the wrapped rows, capped at the terminal), and the key-hint footer moved to the border's bottom title so it stays visible even when wrapped content fills the screen. A new `c` key on the Info overlay copies the repo alias plus every stored warning line to the OS clipboard (PowerShell `Set-Clipboard` with explicit UTF-8 stdin on Windows, `pbcopy`/`wl-copy`/`xclip`/`xsel` elsewhere — no new dependency), with the outcome shown as a feedback line in the overlay. Works in both the embedded serve TUI and the standalone remote TUI.

- **C# indexes are never built while a NuGet restore is still running, and restore freshness now honours central package management.** Under CPM a version bump in `Directory.Packages.props` left `obj/project.assets.json` looking fresh, Roslyn missed the package assemblies, and the degraded index stored CS0246 cascades (seen live on `Azure.Response` unresolved). `NeedsRestore` now treats assets as stale when any `Directory.Packages.props`, `Directory.Build.props`, `Directory.Build.targets`, `NuGet.config` or `global.json` found walking up from the project to the repo root is newer than the assets. When the bounded restore wait expires, the helper no longer loads the workspace degraded: it records the still-running restore in an out-of-repo marker, prints one `[RESTORE-PENDING]` line, writes no output, and exits 75 — and the Rust host maps that to a distinct outcome that retries the same rebuild scope with a bounded backoff (interval tunable via `CODESEARCH_RESTORE_RETRY_INTERVAL_SECS`), leaving the previous good index live and LMDB untouched. `find_impact` answers from the previous index with one explicit "restore in progress" warning; lazy find-refs during a pending restore persists an INCOMPLETE warning and caches nothing; the serve file watcher now triggers a full C# rebuild when a restore input changes, and a resident workspace refuses to come up mid-restore so no answer from a workspace loaded during a restore can be cached. A restore that itself fails (non-zero exit) is not pending: the previous degraded-with-warning behaviour stays.

- **Group fan-out hits resolve in their origin store, with the alias-prefixed path.** Chunk ids are per-repo counters, so across a group every repo answers for id 0 and any two non-empty repos collide. The fan-out helpers deduplicated by (alias, chunk_id) but flattened to bare results, so every downstream resolver probed all stores and kept the first get_chunk(id) hit — the alphabetically-first repo stole the hit, the true definition died in the KINDS filter, unrelated content rode the stolen score, and group paths never picked up their alias prefix. MultiReadOutcome now carries SourcedResult{alias, result} from the helpers themselves: find definition/usages, literal search (BM25 and scan paths), group semantic in all three modes ((alias, chunk_id) interned to unique synthetic ids for the bare-u32 RRF fusion), graph imports/dependents/similar, explore outline dedup and get_chunk auto-routing all resolve the chunk only in its origin store and prefix the path from that store's alias; merge_exact_into_fts gains a (alias, chunk_id)-keyed sibling for the group lexical path.

- **Mixed-model groups warn that scores are not comparable.** A group whose repos embed with different models answers with cosine distances from different vector spaces, which the merged ranking presents as one scale — an agent reading the top hit's score as "strongest match overall" is comparing coordinates from unrelated spaces. The group path now collects the distinct models that actually answered and appends a warning naming every one of them; RRF fusion in auto/hybrid partially hides the problem by fusing ranks only, so semantic_mode's raw cosine scores are where it bites hardest.

- **Literal search relaxes to OR when the exact AND query matches nothing.** Business queries arrive as sentences, and a chunk holding most of their terms is a better answer than silence. When the conjunctive pass returns nothing and the query carries at least two significant (non-stopword) terms, the search retries as a disjunction and keeps candidates covering 60% of those terms (minimum two); coverage counts terms in the stored searchable_text (signature + docstring + content — the same fields the relaxed pass queries and rescues by), with a bare-content fallback for legacy blobs, so a candidate rescued BY its signature is no longer dropped by a gate that only read its content. The response flags relaxed_fallback and explains the mode in a note. Single-term queries never relax, so an empty answer for an unknown identifier stays an honest refusal.

- **All responses emit 1-based line numbers.** A symbol defined on the first line of a file used to show start_line 0. The chunkers emit 1-based editor lines — the same convention the SCIP position index and find_impact position queries use — and every response surface passes them through unchanged (semantic funnel, literal match lines, find, explore outline, get_chunk, similar chunks, imports, CLI renderer); intermediate vectordb results, store metadata, chunk-internal context slicing and SCIP-based positions stay untouched. The Chunk doc comment pins the convention, and an end-to-end test ties the real chunker to the get_chunk response so the two ends cannot drift apart again (an earlier draft of this batch added a +1 at every emit boundary on top of 0-based chunkers; once the chunkers moved to 1-based that double-converted every line, which the merge reconciled to emit-passthrough).

- **get_chunk reads surrounding context from the owning repo's root.** Chunk paths are stored project-relative, and the group-scoped answer rewrites them with the alias prefix before the context read — which then joined the prefixed path onto the serve process's own project root, a location that never exists. Every group-mode get_chunk with context_lines therefore answered "source file not readable, returning indexed content only", always. The context read now resolves the pre-prefix stored path against the owning alias's root from the routing context (`alias_roots`), keeping the historical join only for stdio single-repo mode where it was already correct.

- **Optional min_score threshold for semantic search, with an explicit refusal.** Nearest-neighbour search always answers something, so junk queries got confidently scored garbage and negative probes looked like weak hits. Hits below the opt-in threshold are dropped in the single funnel every local mode shares, and an answer emptied by the filter carries a note naming the threshold instead of reading as "no match in the index"; scores are mode-specific (cosine similarity for semantic_mode="semantic", RRF points for auto/hybrid/lexical) and the parameter docs spell out both scales. Federated group/project queries now forward the threshold to every leg and surface each leg's refusal note in `warnings` (the local leg hardcoded None and the peer body omitted the field, so both silently ignored it); literal mode has no calibratable scale and refuses the parameter by name instead of silently dropping it. Default behaviour is unchanged.

- **Debounced config persist no longer clobbers racing registrations.** The persist worker cloned its config snapshot and wrote repos.json without the config lock, so a POST /repos landing in that window existed only in memory while the stale snapshot hit disk — every reader-side reload_if_changed then trusted the fresh mtime as an external edit and swapped the disk copy in, silently dropping the registration (alias 404s in /info while its build ended with "repo removed or cancelled mid-index"). persist_config now adopts its own write's mtime so an internal persist never masquerades as an external edit, and the persist pass re-verifies memory against the snapshot after each write, rewriting until the file converges.

- **DB directories that survive the delete budget are quarantined.** When remove_repo's delete retries expired with the directory still held by an external process, it stayed in place as a fully valid index: the next registration adopted its stale metadata.json as false readiness, group fan-outs served an empty or stale store, and re-registration against legacy data ended in arroy EINVAL. The survivor is renamed to a .codesearch.db.removed-<unix_ms> sibling instead (atomic on unix; live holders keep their fds and exit with them), so a fresh registration builds from scratch; deferred cleanups owned by a running index task are excluded, and the DELETE response reports status "removed_db_quarantined" with a db_quarantined field so the caller sees the honest outcome. serve also sweeps the `.removed-*` remnants on startup (best-effort delete, failures warn): the sibling was left "for manual cleanup", and manual cleanup never happened — every budget-expired delete leaked a full stale index copy forever.

- **The db_discovery verbatim-path registration test is platform-independent.** register() stores the canonical form by contract, and on macOS the tempdir sits behind the /var -> /private/var TMPDIR symlink, so the byte-exact comparison against the raw path was testing an OS quirk rather than the invariant and always failed there. The input is pre-canonicalized (safe_canonicalize is idempotent on a canonical path), so any remaining byte difference is a genuine rewrite.

- **Crash-atomic file metadata with .bak recovery.** file_meta.json was written with plain truncate-and-write on the FSW update path that saves after every indexed file — a wide window for an unclean shutdown to leave a zero-byte or torn file. The pilot hit exactly this: warmup marked every file of a repo Changed (323/323 files fully re-embedded) or failed the incremental refresh outright, and a corrupt file never self-heals, so warmup kept skipping the repo until the file was deleted by hand. save now keeps one best-effort .bak generation, writes a pid+counter-unique temp sibling (the refresh task and FSW updates may save the same repo concurrently), fsyncs and renames with a bounded retry; load_or_create falls back to the .bak generation with a warning, and only when no generation parses does it degrade to an empty store — letting the callers' guard clear the vector/FTS stores deliberately and re-index instead of poisoning warmup with a permanent hard error.

- **codesearch setup --model persists the choice and serve adopts it.** setup downloaded the model and silently forgot it, so a bare codesearch serve fell back to the built-in default for every new index and the operator re-typed --model embeddinggemma-q4 on every serve launch. The choice persists to <codesearch_home>/default_model.json (tmp+fsync+rename) and serve adopts it when its own --model flag is absent (the flag still wins); serve also runs an offline pre-flight probe of the effective default (flag > persisted > built-in) against the hf-hub cache layout fastembed downloads into, warning up front with the setup hint instead of surfacing the absence mid-warmup as parallel index jobs hitting the network behind a proxy.

- **Managed post-checkout hooks are regenerated on serve startup.** codesearch hooks git install was the only writer, so blocks written by older binaries stayed stale in every repo forever — the pilot kept 515 of them, and the only upgrade path was re-running the install command per repo by hand. serve now refreshes codesearch-managed blocks for all registered repos in a background spawn_blocking pass at startup: an outdated managed region is rewritten to this build's block in place (idempotent), repos with no hook or a foreign hook are left untouched, failures warn and never block startup.

- **--global index stores live under CODESEARCH_HOME with collision-proof slugs.** They leaked into a hardcoded ~/.codesearch.dbs that ignored the CODESEARCH_HOME relocation knob every other global artifact honours, and named each store directory by the bare project file_name — two same-named projects at different paths silently shared one store. New stores go to <codesearch_home>/dbs/<name>-<path-digest>, with the historic layout still winning when it already exists so old indexes stay reachable; get_global_db_path no longer registers the project in repos.json (discovery and serve only ever look at <project>/.codesearch.db, so a running serve built a second, empty local store while the global one sat unused), and rm detects a real global store by existence and actually deletes its files instead of printing Global-index-removed over surviving data.

- **Per-model embedding init locks and a bounded model-load timeout (CODESEARCH_MODEL_LOAD_TIMEOUT_SECS).** A cold-cache model resolves through hf-hub, and on networks that black-hole the model host that fetch never completes and never errors; the old get() held the services map lock across the whole load, so one wedged fetch poisoned every embedding query — the whole-night serve stall. The map lock now covers lookups only, loading runs under a per-model init lock (double-checked after acquisition), and the load is bounded (default 600 s), failing fast with a hint to pre-populate the cache via codesearch setup; on timeout the loader thread is leaked deliberately — it holds no pool locks. Search callers get get_if_cached(), a pure lookup that never initialises.

- **Interactive fan-outs try-lock past busy stores instead of queueing behind indexing.** Group fan-outs waited up to STORE_LOCK_WAIT_SECS (300 s) per busy store and waits sum — a handful of repos held by an indexing run stalled every other repo answer. Every interactive multi-repo fan-out now try-locks each store through one shared helper and skips busy repos with a warning naming them: semantic search in all modes, find (definition/usages, imports, dependents), explore similar, get_chunk's candidate scan, and the literal BM25/tokenless metadata reads; single-project queries keep the bounded wait — there is no fan-out to wedge behind. A repo whose model was not loaded turned the first semantic query into a network fetch of model files, unbounded on a proxied network, holding the map lock and poisoning unrelated queries: search now accepts only loaded models or models provably on disk (is_model_in_cache) — groups skip such repos with one warning per distinct model (FTS fusion still covers them in hybrid/auto/lexical), a lone project fails fast with a setup hint, and the no-download gate guards the serve/MCP query paths (the CLI search command manages its own model loading). embed_query now runs ONNX inference in spawn_blocking instead of pinning the async worker for the whole pass.

- **Idle MCP sessions are reaped after 30 minutes.** keep_alive=None assumed TCP liveness would reap dead clients, but a wedged request keeps its socket and its session worker alive indefinitely (observed active_sessions=4 with a single client, each leaked session pinning an FIFO-serialized rmcp task). 30 minutes of idle is far beyond any local interactive pause yet guarantees a stuck session — and its queued requests — eventually goes away without a serve restart.

- **Empty stores answer queries instead of erroring.** An indexing run that ends with zero embeddable files never builds the arroy tree, and search() treated the missing graph as a hard error — a group fan-out reported each of the pilot's 31 empty repos as a per-repo failure on every semantic query. A chunkless store now returns an empty result (last-chunk probe: chunks present without a graph is a genuinely broken state and stays a loud error), so empty repos read as "no hits there", like they always did on the FTS path.

- **Visible shutdown notice after q.** q is the only graceful-exit trigger — no SIGINT/SIGTERM handler exists, and while the TUI holds raw mode Ctrl-C is not even delivered as a signal. After q, axum waits out open MCP SSE sessions (long-lived, they never close on their own) until the 3 s forced-exit deadline, which from the restored terminal reads as a hung process; the natural reflex — a second Ctrl-C, delivered once raw mode is off — hard-kills serve mid-drain. The TUI now prints right after restoring the terminal how many sessions are being drained and that the process exits by itself, so the pause is visibly bounded.

- **Ignore-sensitive tests are hermetic against a developer's global .codesearchignore.** The walker and watcher tests walk tempdirs and assert exact file sets and matcher presence, but FileWalker/FileWatcher also load the machine's global ignore — so a developer who actually customizes that file got permanent red local runs (the pilot's list starts with *.bin, which pruned test.bin before the binary check ever ran, and any global file at all broke the no-matcher assertion) while CI, with a clean home, stayed green. Both test families now pin CODESEARCH_HOME and its HOME/USERPROFILE fallback to fresh empty directories via the crate's #[serial] + EnvRestore idiom.

- **Serve no longer parks 9 tantivy OS threads per warm repo (~4.5k resident threads on a 500-repo pool).** Every open store held an eager IndexWriter — 3 indexing workers sized from the CPU count, a segment updater and a 4-thread merge pool that NoMergePolicy never schedules — plus a reader-side meta.json poller waking ~2x/s, all idle forever in a search-only pool while observability tools (ps -M, sample) choked on the thread census. The FTS writer is lazy again: it materializes only on the first actual write; readers of self-owned stores switch to ReloadPolicy::Manual because every commit path already reloads its own reader explicitly, and only genuinely externally-written readonly stores keep the OnCommitWithDelay watcher; a created writer now runs one worker and one merge thread instead of tantivy's derived defaults. Cross-process locking is unchanged (the codesearch-level .writer.lock still guards the database), and this process's own commits stay immediately visible to its searches.

- **Blazor/Razor projects no longer produce false "Compilation errors" index warnings.** The workspace load never ran source generators, so Razor components' generated partial halves were missing and every code-behind use of an `@code` member collapsed into CS0103/CS0115 cascades while `dotnet build` stayed clean. `scip-csharp` now drives the project's source generators itself (with a tolerant loader for analyzers built against a newer Roslyn than the pinned one) and indexes the generated output compilation; a failed generator pipeline falls back to the plain compilation and downgrades the resulting diagnostics to INFO notes instead of warnings. The index-warning lead entry no longer asserts a user-fixable build problem — it distinguishes real breaks from tool-side gaps — and error specimens are truncated at word boundaries instead of mid-identifier.

### Changed

- **scip-csharp retries the solution restore with the VS MSBuild when the CLI SDK set cannot target the repo.** When `dotnet restore` fails on SDK resolution (NETSDK1045 — CLI SDKs older than the repo's TFM — or an unsatisfiable `global.json`; detection reads stdout AND stderr, because NETSDK1045 prints to stdout on current hosts), the helper locates the newest VS MSBuild via vswhere and retries the restore once with `MSBuild -t:restore` — VS ships its own MSBuild + SDK targets independent of `C:\Program Files\dotnet`, so it restores solutions the CLI cannot even evaluate. Timeout keeps the existing pending-marker/gated-exit-75 contract (a hung VS restore is never killed); on VS failure the per-project fallback still runs. The workspace-load MSBuild registration is now capability-aware too: when every CLI SDK instance is older than the repo's raw-text TFM floor (max over all `TargetFrameworks` + the nearest `global.json` major), the highest VS instance is registered instead — otherwise an SDK 8 instance would evaluate net10 projects into certain NETSDK1045 load failures even with fresh assets. On healthy machines the choice is unchanged (single-SDK machines byte-identical; multi-SDK machines now deterministically take the highest qualifying SDK, was first-enumerated). Motivated by the 2026-10-15 field incident: a hollow `10.0.101` SDK dir left the CLI blind to net10 on a machine where VS built fine, degrading every net10 repo's symbol index to "0 projects loaded".

- **The serve TUI status column no longer shows `Indexing` for a pure symbol (SCIP) rebuild.** Only text-indexing flows (startup warmup, file-watcher batches, explicit reindex) light the general repo label; a C#/TypeScript symbol rebuild — including a long restore-pending retry loop — drives only the language columns, so a busy C# pass can no longer read as "the normal index is stuck behind the SCIP index". A queued phase-2 rebuild stays visible in the C# column only. The `/status` wire vocabulary is unchanged. A repo whose index is on disk but which is not loaded renders `Idle` again — the interim `idx` rendering read as active indexing on done, non-SCIP repos.

- **C# `find_impact` answers from precomputed references.** References are computed at index time (index format 2.1) instead of a slow lazy lookup on every query.

- **find_impact position queries that resolve to no symbol now return an error with a hint.** Previously they returned an empty references list, which looked like "no callers".

### Added

- **A `.codesearchinclude` whitelist can now restrict indexing to matching files.** Next to the ignore machinery there was no way to say "index ONLY these". When a `.codesearchinclude` exists at the repo root (plus a global `~/.codesearch/.codesearchinclude`, lowest precedence), a file is indexed only when the file itself or an ancestor matches its gitignore-style rules (`src/` covers `src/a/b.rs`), and a `!`-rule un-includes again (last match along the component chain wins, mirroring gitignore order). Ignore rules still win first — an include can never resurrect an ignored file — and an absent or empty list keeps the historical behavior. Both gates share the semantics: the walker (the gate runs after the ignore machinery, before the binary probe, counted in the skipped-ignored stat) and the watcher's `is_watchable`, so incremental reindex follows the same whitelist.

- **Symbol-index status surfaces.** The chunk fields on `/repos/:alias/info` and the Info overlay said nothing about the SCIP index that `find_impact` uses, so an agent could not tell a working symbol index from an absent/stale/degraded one before trusting `references: []`. Every info surface now carries `symbol_index[]` — per language a `state` (`ready` / `degraded` / `stale` / `restore-pending` / `absent` / `not-applicable`), the index age and applicability — composed from the same on-disk meta the rebuild gates act on (new shared collector `symbol_index_status`, C# freshness override `index_matches_builder` mirroring the rebuild gate). `find_impact` resolved/empty answers embed the same array (applicable languages only) and the tool description tells agents to check it before concluding "no callers"; both serve TUIs render the status lines with state coloring. Remote-TUI deserialization tolerates older peers (missing field → empty section; null age → unknown).

## [1.5.2] - 2026-10-05

### Fixed

- **Restore runs only when package assets are missing or stale, and warning-severity workspace diagnostics no longer count as index warnings.** Restoring on every reindex was far too heavy for multi-repo hubs and big solutions legitimately exceed any fixed timeout (`dotnet restore did not finish within 300s` was observed live). Now the helper checks each project's `obj/project.assets.json` against its .csproj and restores only when evidence demands it (the steady state of an actively developed repo is a no-op), the kill timeout is tunable via `CODESEARCH_RESTORE_TIMEOUT_SECS`, and restore uses `--ignore-failed-sources` so an unreachable private feed cannot block indexing. Separately, warning-severity workspace diagnostics (e.g. "Found project reference without a matching metadata reference" for excluded or external projects) are benign resolution notes — they log at INFO and no longer pin the repo's index warning; only true load failures (minus NuGet audit advisories) still do.
- **C# symbol indexing restores packages before the workspace load, and NuGet audit advisories no longer count as index warnings.** The design-time load does not restore: with stale or missing `project.assets.json`, package-typed references collapsed into CS0246 cascades that flagged whole solution families as degraded (⚠ in the serve TUI) even though `dotnet build` succeeds. The helper now runs `dotnet restore` before opening the solution (bounded, best effort — a failed restore logs and continues, degraded indexing beats no indexing), and when the bounded wait expires the restore is **not killed**: it keeps running in the background, this load proceeds degraded, and the next reindex picks up the fresh assets — a killed restore would waste all of its work and re-pay the same wait on every subsequent reindex. NuGet vulnerability advisories surfacing as Msbuild "failures" are filtered from the warning channel: they are security notes for the product, not index-health signals. Compiler *warnings* were already never counted; genuine project compilation errors still are, and indexing stays as complete as the broken projects allow.

### Changed

- **Dependency refresh:** libc 0.2.190, rmcp 3.5.0, uuid 1.27.0 (#305).

## [1.5.1] - 2026-10-04

### Added

- **`codesearch setup` — download embedding models, and a relocatable global root via `CODESEARCH_HOME`.** The stubbed setup command now resolves `--model` through the shared model parser (unknown names error with the valid list), downloads into the global models cache with a visible progress bar (runtime paths stay silent), and probe-embeds one query so a broken download fails in setup instead of mid-indexing. `CODESEARCH_HOME` relocates the entire global root (repos.json, models cache, logs, serve_url, global ignore/extensions) and is honoured by the hub, db-discovery, every Claude Code guard hook and the OpenCode plugin, with tests pinning each layer. *(Contributed by @belovaf in #298 — in the same PR: find-impact warnings that no longer promise rebuilds nothing will run, group-fan-out hits attributed to their repo, and dependency-lockfile indexing exclusions.)*

*A big thank-you to belovaf ([@belovaf](https://github.com/belovaf)) for his first contribution to this release — a careful, well-tested feature plus four quality fixes landed in one go.*

### Fixed

- **Queued reindexes are no longer cancelled as "leaked", and an unjoinable index task can no longer wedge a hub.** With the process-wide job gate (`CODESEARCH_INDEX_JOBS=1`, the default), tasks queued behind a long-running job held their `active_reindexes` markers past `MAX_INDEXING_SECS` without renewing them, so the lazy stale-marker check evicted the markers and cancelled the parked tasks — leaving empty stores and in-process LMDB handles that made later writes fail with "Database is locked by another process" until a serve restart. Separately, `await_index_task` removed the task entry *before* waiting and dropped the `JoinHandle` on timeout, so a task too deep in the uninterruptible `build_index` to cancel kept its `Arc<SharedStores>` and the single job permit invisibly; the job-gate wait ignored cancellation, parking cancelled tasks on the gate; and `remove_repo` / format recovery could delete the DB directory out from under a still-running task. Now: a marker backed by a live tracked `Reindex` task is renewed (with a throttled wedge warning) instead of reaped; gate acquisition is cancellation-aware (`JobAcquire`) so cancelled or removed queued jobs abort and release their stores; a task that cannot be joined stays tracked and is reaped by a periodic sweeper that also deletes orphaned DB directories and re-asserts cancellation for removed repos; DB deletion is deferred while the task runs; format recovery refuses to wipe in that state; and stale markers from other owners are still evicted.

## [1.5.0] - 2026-10-03

### Added

- **Settable indexing/refresh limits: `CODESEARCH_INDEX_JOBS`, `CODESEARCH_EMBED_THREADS`, `CODESEARCH_EMBED_PAUSE_MS`, `CODESEARCH_MIN_FREE_MB`, `CODESEARCH_MAX_CHUNKS_PER_BATCH` (serve flags `--index-jobs`, `--embed-threads`, `--embed-pause-ms`, `--min-free-mb`).** A multi-repo hub used to start one full refresh/reindex/HNSW-build pass per repo the moment that repo had work, so a mass `git pull`, a burst of first queries or several HTTP reindexes ran many CPU-heavy passes at once, held many file/chunk windows in memory, and queued the (already serialised) ONNX inference behind all of them. A process-wide job gate now bounds concurrent heavy repo jobs (default **1**; queries never take it), the ONNX session's intra-op thread count can be capped (`CODESEARCH_EMBED_THREADS`, previously always all cores), background embedding releases the model lock once per mini-batch with an optional duty-cycle pause so interactive query embeddings are not stuck behind a whole batch, the read/chunk window can be capped by chunks as well as files, and a job can wait for a free-memory floor before starting. See the README section "Indexing limits" for recommended values.
- **OpenCode plugin integration (`integrations/opencode/`).** codesearch's MCP `initialize` instructions are advisory and connection-scoped: they cannot resolve the session directory to a registered project, see a `grep` return nothing, recover a dead serve hub, notice an unregistered worktree, or keep file outlines alive across compaction. The new self-contained OpenCode v2 plugin (no runtime dependencies, fail-open throughout) adds host-side behaviour around the same MCP server: it resolves the working directory to a project alias and injects scope-aware guidance once per session, turns a zero-hit `grep`/`glob` into index hits, offers `nudge`/`prune`/`block` codesearch-first guards that deny only while the hub is confirmed reachable and the repo is registered, probes `/healthz` and asks OpenCode to reload failed MCP servers (with optional local `codesearch serve` auto-start), warns when a registered index is empty or model-less, notes just-edited files while the watcher catches up, captures `explore` outlines into the compaction prompt, and registers `/codesearch`, `/codesearch-status` and `/codesearch-index` commands, a `codesearch_scope` tool and a `codesearch` skill. Includes a config reference, install/usage docs and a mock-host smoke test.

*A big thank-you to Don Bowman ([@donbowman](https://github.com/donbowman)) for his outstanding, highly value-adding contributions to this release — the indexing-limits rework (#294) and the OpenCode plugin integration (#295), follow-up fixes included.*
- **Always-on symbol indexes (C# + TypeScript).** Symbol (SCIP) indexes are no longer a manual or incidental artifact: serve warmup, cold opens, file-watcher batches and reindexes each drive a per-language symbol pass wherever chunk indexes are built, so `find_impact` evidence exists without a separate rebuild step. Startup inspects the on-disk symbol indexes with a builder-version stamp and rebuilds those an older binary produced (degraded retry instead of a hard failure), so a upgraded serve never answers from stale symbol data.

### Changed

- **`codesearch serve` runs heavy repo jobs one at a time by default (`CODESEARCH_INDEX_JOBS=1`).** Warmup, cold opens, file-watcher batches and reindexes now queue behind a running refresh instead of all running at once; raise the value deliberately on machines with cores and memory to spare. Standalone `codesearch index` / `codesearch mcp` runs are unchanged (no gate is attached). `CODESEARCH_EMBED_THREADS` unset keeps the previous ONNX default (all cores), so single-repo index throughput is unchanged unless the variable is set.
- **`find_impact` is honest about partial evidence; the TUI says how healthy the symbol indexes are.** Index-level rebuild warnings (non-compiling C# projects, swallowed resolution failures, non-zero `scip-typescript` exits) ride the `find_impact` answer as an additive `warnings` array instead of vanishing into the log. The scip-csharp helper's workspace-load diagnostics are aggregated into a single warnings line and never escalate to errors during workspace load. The serve TUI's symbol-index indicators use severity language: a degraded C# index renders red (`C#⚠`) and the info line names the failures.
- **Cloud image: build locally, not via `az acr build`.** The Dockerfile's builder stage compiles the release binary and warms up the embedding model before tarring — memory/disk-heavy, and ACR Basic/Standard build agents reliably fail the model-tar layer after a ~25 min compile (confirmed twice). `integrations/cloud/README.md` now documents building with local Docker Desktop and `docker push` instead.

### Fixed

- **SCIP key-format 2.0 regression: simple-name extraction now strips parameters before segmenting.** Fully qualified symbol keys that carry parameter types (real C# methods do) segmented on the parameter list instead of the path segments, producing wrong simple names for the affected symbols.

## [1.4.11]

### Changed

- **Repo state `Closed` renamed to `Idle`; the aggregated hub status now reports `indexed: true` + `status: "ready"` as soon as any repo has an index on disk.** After the idle reaper evicted a repo's stores (30 min inactivity by default), the repo reported state `Closed`, and when ALL repos were evicted the hub-level `index_status` answered `indexed: false` / `idle` — which small-model MCP clients read as "index unavailable" and fell back to raw grep, even though every index was intact on disk and the next query would reopen it (first query slightly slower). The state is now `Idle` (wire string `"idle"`; a peer still sending legacy `"closed"` renders identically), and the aggregated status distinguishes three cases: any on-disk index → `indexed: true`, `"ready"`, message naming Open/Warm/Idle counts with the auto-reopen hint; repos registered but nothing on disk → `no_index`; no repos registered → `no_repos`. Per-project statuses, reaper timing and behavior are unchanged.

## [1.4.10] - 2026-09-26

### Changed

- **⚠️ MIGRATION — chunk paths are stored project-relative; every existing index re-embeds ONCE on first refresh with this binary.** Chunk metadata, tantivy documents and the file-meta store now key files by their path relative to the codebase root instead of the absolute path, making a built database portable across machines and mount points (the cloud snapshot only worked before because build path and serve path happened to be identical). Consequence, by design: an existing database's absolute-path entries no longer match the new relative keys, so the first incremental refresh sees every file as changed and re-chunks + re-embeds the whole corpus one time (expect a full-reindex-length CPU/embedding burst per repo; orphaned absolute-path entries are cleaned as deleted). After that one pass, incremental behaviour is identical to before — refreshes are again change-only. **Tooling impact:** paths RETURNED by search results, `stats` and the TUI change from absolute to `<alias>/<relative>`; paths SUPPLIED to tools still accept both forms — absolute needles are relativised internally (`normalize_tool_path`), so feeding a returned relative path or an old absolute path back into `chunks_for_file`/`get_chunk` keeps working. The SCIP/symbol index uses its own separate key space and is untouched.

### Added

- **`codesearch index add --local` — build in-process, never delegating to a running serve.** Deliberate local builds (snapshot assembly, CI, offline tooling) previously either raced the serve delegation or had to fake a dead port; `--local` skips delegation explicitly. Pair it with `CODESEARCH_REPOS_CONFIG` (existing override, honours load AND save) to keep build registrations out of a developer's live `~/.codesearch/repos.json` entirely — the docs-harvester's `index-local` pipeline does exactly that for strict hub separation.
- **Non-TTY index runs write a clean `build.log`.** When stdout is not a terminal (CI, piped runs), phase lines are also written ANSI-free to `<project>/.codesearch.db/build.log`; `--log-file` forces a location on any run.

### Fixed

- **Incremental refresh reuses the serve hub's embedding pool (todo #135).** The refresh path constructed its own fastembed pool alongside the serve pool, doubling model memory per repo and re-initialising ONNX on every refresh; it now shares the serve pool. Single-serve runs are unchanged.
- **`current_git_head` no longer leaks caller `GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE`/`GIT_OBJECT_DIRECTORY` into the queried repo.** A `codesearch index` invocation from inside a git hook (QC gate) inherits the hook's git environment and answered with the HOOK's repo state instead of the target project's, producing wrong head SHAs and spurious rebuild decisions; the four variables are stripped before `git rev-parse`.
- **`prefix_path_with_alias` no longer mis-detects absolute paths on Linux.** It used `Path::has_root()`, which only recognizes a Windows drive-letter path (`C:/...`) as rooted when the binary itself runs on Windows; on the Linux CI runner an out-of-root Windows path was treated as relative and wrongly alias-prefixed. Replaced with a platform-independent textual check.

## [1.4.9] - 2026-09-23

### Changed

- **fastembed 6.1.0 → 7.0.1.** Major bump of the embedding backend. Upstream renamed the `InitOptions` type alias to `TextInitOptions`; `embed/embedder.rs` migrates to the new name. No behavior change: same model set, same `FASTEMBED_CACHE_DIR` handling, the CPU execution provider still uses the arena allocator.

- **rmcp 3.3.0 → 3.4.0.** MCP SDK minor bump. The deprecated `ServerInfo` alias is now `ServerConfig`; renamed in the serve hub (`mcp/mod.rs`) and the stdio proxy (`mcp/proxy.rs`). Handshake, session semantics and tool responses are unchanged.

- **CI actions refreshed: actions/checkout 4.3.1 → 7.0.1, github/codeql-action 3 → 4.** Workflow-only; no product code touched.

## [1.4.4]

### Fixed

- **A resident C# workspace can no longer answer `find_impact` from source that predates the latest change.** The resident Roslyn workspace pool (todo #115) is keyed only by solution path and reused across `find_refs` calls, with no tie to repo state beyond an idle TTL. A symbol rebuild advanced `index_head_sha` to the new commit, but the resident workspace kept answering from the compilation loaded before it — a newly extracted method's call site went missing from `find_impact` with `index_head_sha == current_head_sha` and no warning (found via todo #165's end-to-end test). `WorkspacePool::evict` now runs at the end of every rebuild, full or incremental; a per-solution generation counter closes the window where a spawn already in flight for that solution would otherwise still install stale. `scip_ref_cache` is now also cleared in full on every incremental rebuild (previously only full rebuilds did): the old selective invalidation could purge a cache entry whose *existing* reference list pointed at a changed file, but could never catch an unrelated cached symbol gaining a brand-new reference *from* that file — reading the new content is Roslyn's job, not the cache's, so the selective scheme was removed once the blanket clear subsumed it.

- **LMDB keys may now be ~1980 bytes instead of 511 — C# symbol rebuilds stop failing on their own signatures.** heed's `longer-keys` feature builds LMDB with `MDB_MAXKEYSIZE=0`, deriving the limit from the page size. The scip-csharp helper writes fully qualified parameter types into the SCIP key, so real methods reach 912 bytes (`MasterDataSyncService#EnhanceCountryProductAsync(System.Collections.Generic.List<global::…>)`); at 511 LMDB answered `MDB_BAD_VALSIZE`, which failed the entire rebuild for that repo and — until the classifier learned better — wiped and reindexed the whole database, on every serve start, for five repos at a time. A key that still exceeds the limit is now skipped with a counted warning instead of failing the rebuild: `find_impact` loses that one symbol, the other ~40 000 are indexed. Note: a build without the feature cannot read the long keys this one writes.

- **A repo is wiped at most once per process for "storage-format corruption".** `MDB_BAD_VALSIZE` was read as "data written by an older arroy/heed major" and answered with a full wipe + rebuild. On 2026-09-17 the same five C# repos were wiped twice in one day: the second failure hit a database this process had created hours earlier, so the error was written by the *current* binary (LMDB rejects an empty or >511-byte key), not by an old format. Each misdiagnosis cost ~20 minutes of reindex per repo and re-armed itself on the next symbol rebuild. A second format recovery for the same alias is now refused and reported as a writer bug, the raw LMDB error is logged instead of only the conclusion, and every SCIP `put` carries its table name plus the offending key's size so the next occurrence names its own cause.

- **The last MDB_MAP_FULL retry no longer fails in silence.** After two resize doublings the third attempt returned its error without a single log line, which is why a wedged insert looked exactly like a crash (a 3.4 GB database at 0 chunks, no error in the log). All three retry loops — insert, delete and index build — now log the final give-up with the map size and the batch size, and announce each retry. A failed attempt also hands back the chunk ids it consumed: the transaction aborted, so the retry no longer pushes the id space (and arroy's item range) further out on every round.

- **A leaked indexing task no longer keeps a repo's LMDB env and writer lock open forever.** Evicting a stale `active_reindexes` marker only corrected what the TUI and the reindex guard believed — the background task behind it kept running and kept the `Arc<SharedStores>` it captured, so the env and `.writer.lock` stayed held for the process lifetime. The repo then logged as idle and "DB closed" while every write (`reindex`, format recovery, `POST /repos`) failed with "Database is locked by another process", indefinitely: observed on a repo left at 0 chunks for two days after a format-recovery rebuild wedged. The staleness check now cancels the task's token (cooperatively — the handle is still never aborted), format recovery reports a cancelled rebuild as a failure instead of logging "rebuild complete" over an empty index, and idle eviction warns with the holder list when the env is still open after the repo was evicted. The post-build self-cleanup that deletes an orphaned `.codesearch.db` now keys on the alias actually being gone from the config instead of on a cancelled token — a cancelled token no longer implies "repo removed", so the old rule would have wiped a live repo's index whenever a rebuild outlived its 30-minute marker.

## [1.4.3] - 2026-09-17

### Security

- **Dependency refresh: h2, rustls, quinn-proto, zerovec-derive, moka.** A semver-safe `cargo update` lifts 126 packages within their existing requirements, clearing five open advisories without code changes: h2 0.4.15→0.4.19 (Aikido 41883526), rustls 0.23.42→0.23.45 (RUSTSEC-2026-0285), quinn-proto 0.11.16→0.11.18 (Aikido 41883527), zerovec-derive 0.11.3→0.11.6 (Aikido 41883531) and moka 0.12.15→0.12.16 (Aikido 41297220). fastembed/ort are deliberately kept at 5.17.3/rc.12 — 5.17.4 hard-requires the unstable ort rc.13 API break, which moves in its own PR.

- **rmcp 1.8.0 → 3.3.0 — clears the five Aikido advisories on the MCP SDK (34247111).** Behavior-identical upgrade: the legacy `initialize` handshake and session semantics stay the default (`ProtocolVersion::LATEST` remains 2025-11-25); the 2026-07-28 stateless lifecycle is opt-in upstream and deliberately not enabled here. Code impact stayed small because the `#[tool_router]`/`#[tool_handler]` macros absorb the new MRTR response enums: `Content`/`RawContent` are now `ContentBlock`, the constructors-only impl takes `#[tool_router(allow_empty)]`, the stdio proxy's manual `call_tool` returns `CallToolResponse`, and content assertions drop the removed `.raw` projection.

### Changed

- **ort rc.13 + fastembed 5.17.4 (ONNX runtime refresh).** fastembed 5.17.4 hard-requires ort 2.0.0-rc.13, so both move together. rc.13 renamed the CPU execution provider (`CPUExecutionProvider` → `ort::ep::CPU`); the embedder's import and construction follow, builder chain unchanged (arena allocator still on). Scope note: ort-sys rc.13 still pins `lzma-rust2 ^0.15`, so the lzma-rust2 0.16.5 advisory (Aikido 37515813) remains open until upstream bumps its build dependency.

- **Vector-index stack aligned on rand 0.10: arroy 0.5→0.8, heed 0.20→0.22.** The direct `rand` requirement moves to 0.10.2 — the major rmcp already uses — instead of pinning three rand majors side by side in the lock. arroy 0.8 and heed 0.22 follow because arroy 0.8 hard-requires both (`rand ^0.10.2`, `heed ^0.22.1`); no call-site changes were needed beyond silencing heed's `EnvFlags::NO_TLS` deprecation (same LMDB `MDB_NOTLS` flag, same behavior — the type-state `Env<WithoutTls>` migration is deferred). heed-types 0.21, roaring 0.11 and ordered-float 5 ride along transitively. Note: the rand 0.9.5 Aikido flagged rides the fastembed→hf-hub/tokenizers chain and clears with the fastembed 6 major, not with this change.

- **Embedding stack majors: fastembed 6.1, hf-hub 1.0, ndarray 0.17.** Zero call-site changes — the codesearch embedder sits on fastembed's `ModelType`/`InitOptions` surface, which 6.1 kept stable. Scope note: fastembed 6.1 still resolves `image 0.25`, so the weezl 0.1.12/moxcms 0.8.1 advisories (Aikido 30640676/37515815) remain open until fastembed adopts image 0.26+; likewise rand 0.9.5 stays via hf-hub 0.5/tokenizers.

- **tantivy 0.22 → 0.26 with graceful FTS reset.** The collector API changed so `TopDocs::with_limit` needs `.order_by_score()` at the three call sites. Because tantivy cannot open index files written by an older major, an unreadable FTS index is now wiped and recreated as a fresh empty index instead of failing the whole DB open — the FTS index is derived data, BM25 results rebuild on the next (re)index, and a warning is logged pointing at `codesearch index`. Vector search and all non-FTS paths are unaffected; pinned by a regression test that feeds the store a corrupt `meta.json`.

- **TUI stack majors: ratatui 0.30, crossterm 0.29.** Zero call-site changes — the serve TUI sits on stable surface (`CrosstermBackend`, `Terminal`, `TableState`, `Paragraph`, `Layout`). This removes the last lru 0.12.5 path (ratatui's chain now carries lru 0.18.4; tantivy stays on the 0.16.4 that upstream 0.26 pins).

- **axum 0.7 → 0.8.** The only breaking surface hit: path parameters changed syntax from `:param` to `{param}` — all route registrations (`/repos/:alias*`, `/chunk/:id`) and the shared `CHUNK_PATH` constant move to brace syntax, including the federation client's URL templating that derives from the same constant. Extractors, middleware and `axum::serve` compile unchanged; the serve + federation test suites exercise the rebuilt router end-to-end.

- **thiserror 1.0 → 2.0 (direct).** Drop-in for all error enums (`#[error]`, `#[from]` unchanged); tantivy's chain still carries thiserror 1.x transitively until upstream moves.

- **File-watch stack majors: notify 6.1 → 8.2, notify-debouncer-full 0.3 → 0.7.** The debouncer absorbed `Watcher` into `Debouncer` itself (`debouncer.watch()/unwatch()` replace `.watcher().watch()`), and root cache tracking is now automatic, so the explicit `cache().add_root()` call goes away. The watcher's cache type now follows upstream's per-platform recommendation (`RecommendedCache`: `FileIdMap` on Windows/macOS, `NoCache` on Linux — file-ID tracking is an internal rename-detection optimization; event mapping never reads file IDs directly). Also removes `mio 0.8.11` from the lock entirely (it rode the Linux-only inotify 0.9 path; notify 8 uses inotify 0.11).

- **tree-sitter 0.26 → 0.27, tree-sitter-proto 0.4 → 0.6.** Zero call-site changes — the chunker sits on the stable `Parser`/`Language` surface and grammars load through the ABI-stable `LANGUAGE.into()` (`tree-sitter-language`) route, so all 17 grammar crates stay pinned while the core moves a major.

- **Small majors batch: dirs 7, sha2 0.11, scip 0.10, sysinfo 0.39; dead `tower`/`tower-http` direct deps removed.** dirs/scip/sysinfo were drop-in. sha2 0.11's digest arrays no longer implement `LowerHex`, so the two hash-to-hex sites (`file_meta.rs`, `chunker/mod.rs`) hex-encode the digest bytes explicitly — output unchanged. `tower` and `tower-http` were declared as direct dependencies but never imported anywhere (CORS/trace middleware never wired in); removing them shrinks the direct dependency surface (both remain in the lock transitively via axum/reqwest/hf-hub, which is upstream's business).

### Fixed

- **Serve auto-recovers LMDB storage-format corruption with a sequential wipe + rebuild.** After the arroy 0.5→0.8 / heed 0.20→0.22 major upgrades, every repo whose on-disk database was written by the previous binary failed its symbol rebuild with `MDB_BAD_VALSIZE: Unsupported size of key/DB name/data, or wrong DUPFIXED size` (observed on all C# repos after deploy). When a symbol rebuild now fails with that error class, serve wipes the repo's DB directory — closing the LMDB envs first via the same eviction sequence `remove_repo` uses, with the same bounded retry for transient Windows lock holders — and force-reindexes it through the existing force-reindex machinery, whose store-open path recreates everything on the new formats. Recoveries are queued and processed strictly **one repo at a time**: each rebuild runs a full CPU-bound embed pass, so parallel recoveries would thrash the machine. Read-only repos are skipped with a pointer to the owning writer. This closes the gap the tantivy FTS graceful reset (above) already covered on the FTS side — the vector/symbol stores now self-heal the same upgrade boundary instead of staying red until an operator force-reindexes by hand.

### Fixed

- **Dependency batch: criterion 0.8, serial_test 4, indicatif 0.18, colored 3 (dependabot majors) + CI actions refresh.** The four cargo majors were drop-in for lib/bins; benches and dev-test surface absorbed the criterion 0.5→0.8 and serial_test 3→4 API moves. The five GitHub Actions bumps (upload-artifact v7, download-artifact v8, cache v6, setup-dotnet v6, action-gh-release v3) are the dependabot-proposed SHA pins. dependabot itself now targets develop permanently (`target-branch` in the default-branch config): its rebases used to reset the base to master, tripping the `check-source-branch` guard.

- **Federated chunk fetch works again — URL residue and project-scope routing (todo #153).** Two independent defects: (1) the peer URL for a `chunk_ref` fetch was built by replacing `{id` without the closing brace, so the constructed path carried a stray `}` (`/chunk/2058%7D`) that real peers answered with 400 Bad Request — axum's `{id}` parameter happily swallowed the stray brace into the captured value, which is exactly why the mock-based tests never caught it; the replacement now covers the full `{id}` placeholder, pinned by a test whose route echoes back the exact path it was hit on. (2) `get_chunk` with `project=<peer>/<alias>` plus a plain `chunk_id` died in local routing with "Unknown alias" — mounted remote projects are now routed through the same federated fetch search uses (local aliases still win a name clash), so both `chunk_ref` and `project=`+`chunk_id` forms work against remote peers.

## [1.3.19]

### Changed

- **`find_impact` never silently picks a symbol or an adapter.** An ambiguous name (overloads, multiple definitions on one line) now returns a structured ambiguity envelope with sorted candidates instead of the shortest fuzzy match; an explicit `symbol_key` request field selects an exact candidate (mutually exclusive with `symbol_name` / `file`+`line`), and every resolved answer names its canonical key in the new additive `resolved_symbol` field. With more than one language index installed and no `language` given, the tool asks which one instead of silently using the first (todo #139).

### Added

- **`find_impact` surfaces partial results.** Index warnings — non-compiling C# projects, swallowed reference-resolution exceptions, `scip-typescript` non-zero exits with usable output — now persist (C#: alongside the cached refs in the same transaction; TS: in the index meta) and ride the answer as an additive `warnings` array instead of vanishing into the log, so consumers such as the `audit` binary's `impact`/`removals` never read incomplete evidence as zero (todo #139).

- **Claude Code web-guard hook is topic/mount-scoped.** Only queries about the mounted products reach the web guard, and the retry cache is keyed per mount.

- **`codesearch serve --model X` sets the default model for newly created indexes.** Previously `--model` was inert on `serve` (each repo's query model comes from its own `metadata.json`); now it is the model a repo is indexed with when it is added through serve without an explicit model — `POST /repos`, including the `codesearch index add` path delegated to a running serve — so an operator can make a non-default model the norm without passing `--model` on every add. An index that already records its own model is never overridden (an explicit `model` in the request still wins). Serve reports the default in `GET /status` as `default_model` and at startup. It is deliberately **not** the query fallback for a repo whose `metadata.json` records no model: a legacy index built before the model-recording contract is queried with the built-in 384-dim default, and the search response carries a warning naming the assumed model and the re-index command. Following the serve default there would break a legacy repo the instant an operator set `--model` to a model of another dimension (a 384-dim index queried with a 768-dim model fails), and degrade it silently for a same-dimension model.

### Fixed

- **`status` no longer reports `ready` for an index that cannot be searched.** Readiness keyed only off `total_chunks`, so a repo mid-rebuild — chunks inserted, `build_index()` not yet run — reported `status: "ready"` / "Index is ready for searching." while every search failed with `Index not built. Call build_index() after inserting chunks.` Both the single-repo and group status paths now require the vector index (`stats.indexed`) to be built before reporting `ready`, otherwise they report `building` with a message that says the vector index is not built. A store that failed to report stats is still surfaced separately (degraded-ready with `warnings`), never misread as "not built".

- **Adding a repo with `--model` now creates the index at that model's dimension.** `POST /repos` — the path `codesearch index add --model …` delegates to when serve is running — opened the store with the default 384-dim dimension and applied the model override only to `metadata.json` afterwards. The background reindex then embedded 768-dim EmbeddingGemma vectors into a 384-dim store and indexed nothing: the `.codesearch.db` directory existed, `stats` showed the new dimension, and no files were indexed. The store is now opened at the override's dimension.

- **The CLI no longer downgrades a non-default index to the 384-dim default.** `codesearch index` resolved its embedding model as `--model`-or-`ModelType::default()` and never consulted the model recorded in the index's `metadata.json`, so re-indexing a repo built with EmbeddingGemma embedded 384-dim MiniLM vectors against a 768-dim store (and `FileMetaStore` logged "Model changed, full re-index required", wiping the file metadata). The CLI now resolves the recorded model through the same helper the serve/watcher paths use; an explicit `--model` that disagrees is rejected with a pointer to `--force`. Relatedly, `codesearch stats`, `get_db_stats` and the repo listing opened the vector store with a hardcoded 384, so `Dimensions:` always read 384 for every index — they now read the recorded dimensions.

- **`status(kind="index")` reports the routed repo's model, not the service default.** The `model` field was the service's own model (the hardcoded default in serve mode) while `dimensions` came from live store stats, so every repo read `minilm-l6-q` regardless of what it was indexed with. It now resolves per repo for `project=`, and reports the common model — or `mixed` — for a group.

- **Serve mode embeds each query with its target repo's indexed model.** The multi-repo MCP service built its shared embedder from `ModelType::default()` (384-dim MiniLM) and ignored both `--model` and the `model_short_name` each index records, so every semantic query against an index rebuilt with a 768-dim model (EmbeddingGemma) failed with `Query embedding dimension mismatch: expected 768, got 384` — and a same-dimension mismatch would have silently compared incomparable vector spaces. The service now resolves the model per routed repo (the same `metadata.json` contract the indexing path already followed) through a per-model `EmbeddingServicePool`; group fan-out embeds the query once per distinct model and searches each store with its own. (See the `serve --model` default for newly created indexes under **Added**.)

- **Persisted helper-exit warnings are platform-stable — Linux CI green again.** `ExitStatus`'s `Display` renders `exit code: N` on Windows but `exit status: N` on Unix, so the non-zero-exit warning the TypeScript symbol indexer persists into its meta table disagreed with its own regression test on Linux, failing `test-linux`/`csharp-integration-tests` deterministically since #238. A shared `exit_status_text()` renders `exit code: N` on every platform (signal-terminated processes fall back to the platform string), applied to the persisted TS warning and the C#/TS helper log lines, pinned by a cross-platform unit test.

- **C# canonical symbol keys no longer collapse distinct declarations.** Generic arity (``M`1``), the full containing-type chain and fully qualified parameter types are part of the key again, so overloads that previously shared one identity keep their own. The index version is bumped to 2.0 with a key-format stamp in the index meta: a stale-format index reports as absent and rebuilds once on upgrade (todo #139).

## [1.3.16]

### Added

- **REST `/find-impact` endpoint (HTTP mirror of the `find_impact` MCP tool).** The read-only REST surface (`/search`, `/find`, `/explore`, `/chunk/:id`) now also mirrors `find_impact`: POST a `FindImpactRequest` body (`symbol_name`, or `file`+`line`; optional `language`, `project`, `group`) and receive the tool's JSON payload — busy envelope and `index_head_sha`/`current_head_sha` freshness fields included. Same auth class as the other REST mirrors: open on localhost binds, bearer key on network binds. Lets non-MCP clients — notably the `audit` binary — consume SCIP reference evidence without an MCP session.

## [1.3.15]

### Added

- **`edit-guard` — a fourth Claude Code guard hook: edits now require a codesearch consultation first.** On `Edit`/`Write`/`MultiEdit` against a file in a codesearch-registered repo, the hook denies the edit unless codesearch was consulted for that exact path within the last 5 minutes: `find_impact` for SCIP-backed languages (`.cs .ts .tsx .mts .cts`), `find(kind="usages")` for everything else. Markers are recorded by `edit-guard-post`, the first Claude Code `PostToolUse` hook in this repo: it fires on every `find_impact` call and every `find(kind="usages")` (kind check done script-side — matchers only see tool names), counts any outcome ("no results" and "no SCIP backend" included, so the guard can never wedge permanently), and prunes expired entries on write. The guard accepts ANY marker for the path within the window and fails open on unregistered repos, non-git paths and a crashed hook; missing/corrupt state counts as not consulted (deny on covered repos, allow everywhere else). Shared target-resolution/coverage helpers moved into `codesearch-common.sh/.ps1` (grep-guard sources them too; its PowerShell twin is thereby ported off the last `.codesearch.db`/Windows-only-path coverage signals, closing the #199 gap). The native installer writes the new scripts plus a `PostToolUse` registration, idempotent by exact command as before; the subagent preamble gained an EDIT RULE line. Hook self-tests: `bash integrations/claude-code/hooks/run-tests.sh` (todo #134).

## [1.3.14]

### Fixed

- **Concurrent cold opens no longer wedge a repo behind the LMDB double-open guard.** Two overlapping first opens of the same repo (e.g. a `find_impact` racing its own retry) could both reach `try_open_stores`; the loser tripped the double-open guard and cached `Conflicted`, which the self-heal could never cure while the winner held its env — the repo stayed broken until a serve restart (2026-09-08 incident, todo #131). Cold opens are now single-flight per alias in `ServeState`: the loser waits on a per-repo lock and then hits the winner's cache entry. Covers both cold-open entry points (`get_or_open_stores`, `warmup_repo`); the fast path stays lock-free.

## [1.3.13]

### Fixed

- **scip-csharp stderr no longer scrambles the serve TUI.** The resident `scip-csharp serve` helper inherited the host's stderr, so MSBuild workspace diagnostics (e.g. project-load failures from stale NuGet restore state) were sprayed raw over the TUI, bypassing the file-only serve logger. Helper stderr is now piped and drained through tracing, with helper `[WARN]`/`[Failure]` lines classified as warn level across all invokers (index, find-refs, batch-find-refs, serve) — workspace-load errors land in the codesearch log and surface as warnings instead of corrupting the terminal.

## [1.3.10] - 2026-09-03

### Added

- **Resident SCIP helper for `find_impact` (C#).** `scip-csharp serve` loads the Roslyn workspace once and answers find-refs requests over a JSON-lines protocol; a `WorkspacePool` caps resident workspaces (default 2, per-workspace heap cap, idle teardown). `find_impact` consults the pool first and keeps the one-shot spawn as fallback.
- **Local MCP ownership and readiness controls.** `codesearch mcp --mode local --readonly` serves an index without taking the writer lock or starting refresh/file-watcher tasks; `--require-ready` refuses to start on a missing, empty, partial or otherwise unusable index. Both fail explicitly outside local mode, where they cannot govern a remote serve process.

### Changed

- **`find_impact` stays responsive and truthful on cold caches.** Lookups run under a configurable budget; on overrun a structured busy answer (`retry_after_seconds`) is returned while the lookup continues in the background, so a retry gets progress or the warm result. Failures are typed (`failed`/`stale`) with actionable hints, and results carry `index_head_sha` vs `current_head_sha` so index drift is surfaced instead of guessed at.
- **`find` kind=`usages` discloses its lexical nature.** Results are re-ordered code-first before the limit is applied, C#/TS hits carry a `note` naming the `find_impact` upgrade path, and the tool description states the caveat outright.
- **build.ps1 writes cargo output to a repo-local `.tmp/build-<mode>.log`** (printed afterwards) and warns — never kills — when cargo/rustc processes are already running.

### Fixed

- **Local stdio MCP no longer masks search errors with `LMDB double-open prevented`.** A failed read on the live shared store preserves the original error instead of attempting a second database open.
- **SCIP symbol index: concurrent queries and rebuilds no longer fail each other.** All SCIP opens share one LMDB environment per index directory, and error states are cleared on eviction/force-reindex so the TUI no longer shows a permanently frozen failure.
- **`index rm` on Windows (os error 32).** Dropping the tracked LMDB environment now actually closes the heed env, so `data.mdb`/`lock.mdb` are released immediately instead of staying locked for the process lifetime.

## [1.3.3] - 2026-08-18

### Added

- **Pre-commit hook enforces the root-md allowlist**: a commit adding a root-level `*.md` outside the allowlist is rejected with a pointer to `.docs/`. Stray root docs and the tracked `docs/` folder were dissolved into gitignored `.docs/`.

### Fixed

- **grep-guard resolves Grep coverage from the search target and serve-hub registration** instead of the hook's cwd and `.codesearch.db` presence: absolute POSIX paths are detected correctly, coverage follows `repos.json` registration (a nested unregistered clone counts as uncovered), and the resolver fails open.
- **`index rm` against a running serve completes the file delete without stopping serve.** The DELETE client gets its own derived 80s timeout, and the retry loop awaits in-process LMDB holder drain instead of backing off blindly.
- **`index rm` no longer claims "DB deleted" when serve could not delete the files** — a `db_deleted: false` response surfaces as a warning naming the leftover directory and the recovery path.

## [1.3.0] - 2026-08-15

### Added

- **`GET /indexing?path=...`** — per-repo freshness probe (`covered`/`indexing`), and the grep-guard hook now waits-and-retries while a branch-switch reindex is in flight instead of forcing a grep fallback. Repo resolution follows the grep target rather than the hook's cwd.
- **CI checks that every PR into `develop` touches `CHANGELOG.md`** (visible-not-blocking; deliberate skips require the `no-changelog` label). Env-mutating tests are now `#[serial]` with panic-safe restore.

### Fixed

- **Federated peers retry transient scale-to-zero responses (502/503/504, bounded)** inside the active tool call — a cold-starting peer surfaces as a short delay with a clear "retry in ~30s" hint instead of a raw non-JSON error. Non-transient statuses and transport errors are not retried.
- **`index rm` end-to-end acceptance path pinned by a real integration test**: CLI → health probe → DELETE → serve deletes the DB dir without being stopped → clean "Unknown alias" afterwards.

## [1.2.10] - 2026-08-12

### Fixed

- **MSYS POSIX paths (`/c/Users/...`) no longer create junk `<drive>:\c\Users\...` directories on Windows.** `translate_msys_path` + `normalize_user_path` are applied at every user-supplied path boundary; fixes the orphan `C:\c\...` index pollution.
- **A repo that failed to open once no longer stays broken until restart** — a cached `Conflicted` state is dropped on the next access and the open is genuinely retried.
- **Federated peers are truly never polled on a timer.** The 1.2.0 cadence fix still woke the cloud peer (the poll itself was ingress traffic, plus a keep-warm fallback amplified non-tool-call wakes). The TUI discovery tick is now config-only (zero HTTP); peers are contacted only by a real tool call or the explicit info overlay.
- **`MDB_MAP_FULL` on large corpora** — LMDB mapsize cap raised to 16GB (runtime-overridable), and the persistent embedding cache now auto-resizes instead of silently degrading to cache misses.
- **build.ps1 self-heals `core.bare=false`** before invoking cargo (VS Code's git integration intermittently flips the hybrid checkout bare, aborting every build).

## [1.2.0] - 2026-08-03

**TypeScript & Protobuf indexing, remote-TUI auth, cloud + cancellation hardening.** First minor bump since the 1.1.0 federation release: TypeScript joins `find_impact` via SCIP, Protobuf is now a tree-sitter-indexed language, the standalone remote TUI works against authenticated serves, and the embedded serve TUI stops waking scale-to-zero cloud peers — plus a cloud-serve OOM/read-only fix, honest index-cancellation, and a self-cleanup backstop for orphaned index dirs.

### Added

- **TypeScript SCIP symbol indexing for `find_impact` (#167).** `.ts` / `.tsx` / `.mts` / `.cts` files now get the same symbol-precise call-graph C# already had: `find_impact` returns file/line-accurate references for TypeScript symbols. A new `TypeScriptSymbolIndexer` (mirroring the C# adapter) drives Sourcegraph's `scip-typescript` via `npx` — a single-pass defs+refs write into LMDB, so `find_references` is a pure read with no subprocess. The file watcher debounces a TS rebuild on `.ts` changes and branch switches, and the serve TUI shows a TS symbol-index indicator next to the C# one. No binary is shipped in the release bundle: `npx` resolves `scip-typescript` on the host, and when `npx` is absent the indexer reports unavailable so MCP degrades gracefully to the lexical `find kind="usages"` fallback.
- **Protobuf (`.proto`) as a first-class indexed language — Niveau 1 (#162, #175).** `.proto` files are now parsed with [`tree-sitter-proto`](https://crates.io/crates/tree-sitter-proto) and chunked along `message` / `enum` / `service` / `rpc` boundaries instead of falling back to naive line-windowing. Definition chunks classify as Struct (`message`), Enum (`enum`), Interface (`service`), Method (`rpc`), and preceding `//` / `/* */` comments are captured as docstrings. This is text-aware indexing only — symbol-level precision (`find_impact` / call-graph for protobuf, "Niveau 2") is deferred until a motivating gRPC/Kafka-schema corpus exists, since there is no `scip-protobuf` emitter today.
- **Standalone remote TUI (`codesearch serve tui --url ...`) now works against authenticated remote serves (#182).** Previously it did an unauthenticated `/health` check with no way to pass a key, so it failed with 401 against any auth-required serve (e.g. the cloud peer). It now resolves the API key for the given URL from `repos.json` (`remotes.*.url` match) or a new `--api-key` CLI override, reusing the existing `build_serve_client_with_key` helper — the same `Authorization: Bearer` header the federation client already uses, so no new auth mechanism was invented. The authenticated client is passed through to all TUI actions (status/info/doctor/reindex/remove/reload), with clear, distinct error messages for "no key configured" vs. "key rejected (401)". No behavior change for local (non-authed) serves.

### Changed

- **Test-suite reorg (710 → ~604 tests, no coverage lost) (#180).** Extracted embedded `#[cfg(test)]` blocks out of bloated `mod.rs` files into sibling `_tests.rs` files (mcp/serve/search/cache/db_discovery); collapsed ~109 near-duplicate predicate tests into table-driven tests; centralized a repeated test helper (`state_with_repo`). Also closed 3 coverage gaps found during the pass: `repo_read_only` force-reindex refusal, a federation slow-peer → `Unreachable` timeout, and a `remove_repo`-during-active-build end-to-end race.
- **`codesearch remote available` / `index list --remote` now tolerate an unreachable peer (#164).** Both commands write-through-cache a peer's alias list on success and fall back to the last-known list (instead of hard-failing) when the peer is unreachable; `reconcile()` prunes cache entries for peers that no longer exist.

### Fixed

- **Cloud serve OOM crash-loop + read-only search regression (#177).** The federation peer's heavy DOCS corpus couldn't run inside a 1 vCPU / 2 GiB serve replica: write-mode warmup of six vendor repos peaked at 1.94 GiB and crashed (exit 137). Fixed with a per-repo `repo_read_only` flag — the indexer job builds write-mode then marks DOCS read-only before snapshotting; serve restores read-only and skips warmup entirely (0.1 GiB steady-state). Also fixes a latent LMDB bug this exposed: `open_readonly` opened DB handles inside a transaction it then `drop()`ped instead of `commit()`ted, so LMDB closed them and every read-only store returned a bare `EINVAL (os error 22)` on first use — shipped since the initial commit, only visible once read-only became a permanent code path. Ghost-vendor (vanished source) and dead-vendor (empty index) pruning so one bad vendor can't veto a snapshot publish. Structurally closes the "a store that fails mid-request renders as an ordinary empty/short result" defect class via `respond_with_items()` / `respond_with_object()` (the warnings channel is a required parameter, not an optional field), `qualify_empty_result()`, and a `#[must_use]` `MultiReadOutcome`; and enforces caller-facing literal line-continuation correctness via `tests/caller_facing_literals.rs`.
- **Index cancellation was a no-op for freshly-added repos; `remove_repo` reported "DB deleted" while the task kept writing (#178).** Diagnosed from a runaway `codesearch serve` (6 GB RSS, 40-52% CPU, machine unresponsive): `remove_repo`'s `CancellationToken` was never passed into the spawned task and the `JoinHandle` was never registered, so `cancel()` fired into the void and the DB dir was deleted under a still-writing task (Windows sharing violation → swallowed `warn!`). The token is now threaded through `force_reindex` / incremental refresh and checked inside the per-batch embed loop; `add_repo_handler` registers the handle so `remove_repo` actually cancels + awaits it; an early-bail guard prevents a removed alias being resurrected by its own in-flight task; and `remove_repo` now reports the DB-delete result honestly (`db_deleted: true|false` + reason). Test cache isolation also fixed — tests no longer write into the real `~/.codesearch/embedding_cache/`.
- **Orphaned `.codesearch.db` dirs left behind by cancelled in-build index tasks (#179).** The await-shutdown from #178 dropped the `JoinHandle` on its timeout — in Tokio this only **detaches** a task, it doesn't cancel it, and a task parked inside the synchronous arroy `build_index` (on a `spawn_blocking` thread) has no cancellation point. So the detached task held its LMDB handle open and the `.codesearch.db` dir stayed undeletable after removal. Added a self-cleanup backstop: the detached uninterruptible-build task drops its LMDB handle (closing the env synchronously) and deletes the orphaned dir right after releasing it — wired into all six build paths (add / reindex-force / TUI reindex post-build, FSW-refresh, primary FSW warmup, incremental-reindex). The delete is deadline-bounded (60s) and retries only on lock-class errors; already-gone is treated as success.
- **Embedded serve TUI polled a federated peer's `/status` every 30s regardless of its scale-to-zero configuration.** This defeated Azure Container Apps scale-to-0 for the cloud peer, since the background polling itself was enough ingress traffic to keep the replica perpetually warm. The TUI now polls a mounted peer at the serve's own configured `idle_suspend_secs` cadence (1h on the cloud deploy) instead of a hardcoded interval. Federated peer activity in the TUI now renders as `-` when stale (>5min since the last successful poll) rather than showing a misleadingly-fresh value, and a new `remote_peer_activity` map in `ServeState` triggers an immediate, event-driven refresh of the specific peer whenever the operator performs a federated search/get_chunk — so activity is never more stale than the operator's own last interaction. Local (non-federated) repos are entirely unaffected. *(Superseded in 1.2.4 — this cadence still woke the peer; see below.)*
- **Embedded serve TUI poked each federated peer's `/status` once on startup.** The scale-to-zero cadence fix above still left the discovery task firing its first poll immediately on startup (poll-then-sleep), so simply restarting the local serve pinged every federated peer once just to fill the dashboard — waking the cloud peer for no real reason. The first discovery cycle now builds the remote-project rows from config alone (no HTTP) and ships them with an empty refresh-time map, so every federated peer renders as stale `-` immediately; the first real `/status` refresh comes only from either the hourly cadence tick or an activity poke (a real federated tool call). Local repos are entirely unaffected. *(Superseded in 1.2.4 — see below.)*
- **Watcher-triggered reindexes were invisible in the serve TUI, and branch switches never rebuilt symbols.** Three related gaps in the `codesearch serve` file watcher: (1) the ordinary text-batch reindex (the most common watcher activity) never signalled the TUI, so editing a file showed nothing in the status column even though the index updated — despite the callback's own doc claiming it fired on "batch flushes"; (2) a C# symbol rebuild toggled only the general repo-state label, never the C#-specific indicator, so that column never showed "Indexing" during the (30–90s) rebuild; (3) a git **branch switch** refreshed only the text index and discarded the buffered `.cs`/`.ts` events without rebuilding symbols, leaving `find_impact` serving references from the previous branch until the next incidental `.cs` edit or a serve restart. Now: the text-batch flush toggles the TUI "Indexing" label; the C# notifier is a 3-state signal (`Started`/`Succeeded`/`Failed`) so the C# indicator shows "Indexing" for the rebuild duration; and a branch switch triggers a full C#/TypeScript symbol rebuild. Watcher symbol-rebuild log lines now carry the repo label for multi-repo attribution.
- **`model: unknown` on indexes created via the serve / git-hook path (git worktrees especially).** When a repo was registered through `POST /repos` (the git-hook flow), the vector store was opened first and `ensure_schema_version` pre-created a `metadata.json` containing only `schema_version` — no model fields. The force-reindex path then saw the file already existed and skipped stamping the default model, so the index was left with no `model_short_name`. Every reader reported `model: unknown`, and that sentinel disabled the empty-index live-chunk-count self-heal, making a perfectly good worktree index look empty so agents fell back to grep. The serve/git-hook and incremental-refresh paths now always stamp the resolved model. As part of the fix, the model→metadata stamp (`model_short_name`/`model_name`/`dimensions`) is consolidated into a single `ModelType::write_metadata_fields` source of truth across all five index-creation sites — which also corrects a pre-existing drift where the auto-create-DB path wrote the Debug variant name (e.g. `AllMiniLML6V2Q`) as `model_name` instead of the real model name. Existing worktree indexes need one reindex to pick up the stamped model.
- **Flaky `force_reindex_stamps_model_when_metadata_has_only_schema_version` test on Windows under parallel `cargo test`.** `atomic_write_json`'s `fs::rename(&tmp_path, path)` could race a Windows AV/Search-Indexer handle hold on the destination file, failing with `Access is denied (os error 5)` under parallel test execution. Added `is_transient_rename_error()` (classifies raw OS errors 5/32/33 — ACCESS_DENIED/SHARING_VIOLATION/LOCK_VIOLATION — plus a message-hint fallback, mirroring the existing `ServeState::is_db_locked_error` pattern) and wrapped the rename in a bounded retry (up to 5 attempts, 20ms backoff) for transient errors only. Validated with `cargo test --lib --bins` across 6 runs (default and `--test-threads=32`), all green.
- **claude-code grep-guard hook leaked `grep` on every low-confidence codesearch result.** The hook blocked the first `Grep` on an indexed repo path but auto-unblocked the *same* query when retried within 5 minutes — intended as the "codesearch found nothing, fall back to grep" path. But a low-confidence or empty codesearch result is a *successful* call meaning "reformulate the query", not a dead server, so the retry-cache let `grep` through whenever a query merely scored below the relevance floor (e.g. punctuation-heavy or alternation patterns). Replaced the retry-cache with an active liveness probe: the hook now GETs the serve hub's unauthenticated `/healthz` endpoint (base URL from `CODESEARCH_SERVER`, else `127.0.0.1:$CODESEARCH_SERVE_PORT`, else the compiled default `:39725`) and keeps `grep` blocked whenever the server answers, allowing it only when the probe fails — i.e. codesearch is genuinely down. Both the PowerShell and bash hooks are updated (the bash hook now also requires `curl`), and the deny message steers to `find`/`explore`/single-clean-term reformulation instead of promising an auto-unblock.

## [1.1.31] - 2026-07-23
- Security hardening sweep (Aikido): path-traversal fixes in `index` + `scip-csharp`, ANSI/control-sequence injection stripped from indexed content, `.git`/`node_modules` rejected as project roots, Unix path-cache key collision; `rmcp` 1.5.0 → 1.8.0 (3 CVEs) plus ~100 transitive dependency bumps. Also added EmbeddingGemma retrieval support (#155), `CODESEARCH_ALLOWED_HOSTS` / `CODESEARCH_DISABLE_HOST_VALIDATION` (#149), and `raise_fd_limit()` at serve startup (#150); fixed a multi-byte UTF-8 panic in search snippets (#148).

## [1.1.30] - 2026-07-10
- Added a user-configurable extension→language map (#138) at `~/.codesearch/extensions.json` (or `$CODESEARCH_EXTENSION_MAP`), letting a codebase opt in a non-standard extension (the reported case: legacy PHP in `*.inc`); user entries take precedence over the built-in extension table.

## [1.1.29] - 2026-07-10
- **Project-level federation + cloud reindex hardening.** Opt-in `remote_mounts` allowlist with `codesearch remote available|mount|unmount|mounts`; a mounted project is addressable as `project=<peer>/<alias>` and `@peer` group fan-out is restricted to mounts; TUI renders mounts with a Remote Mount info panel. Cloud indexer rebuilt as one sequential federated project per vendor (fixes the OOM-kill on reindex), image now built with BuildKit. Fixed `hooks git install` from worktrees (`core.hooksPath`, hook chaining, msys path) and `filter_path` returning zero results on federated/mounted *and* serve-routed local projects.

## [1.1.0] - 2026-07-01
- **Federation release.** Remote peer search fan-out (`search`/`get_chunk` over TLS, RRF-merged, never hard-fails), `--remote <peer>` index management (`list/add/rm/reindex`), split cloud indexer/serve topology, README `## Security` section; fixed `active_sessions` overflow to `u64::MAX`, `index rm <alias>` OS-path fallback bug, added `ls` alias.

## [1.0.212] - 2026-06-21
- Added reserved virtual `all` group (#131, always resolves to every registered repo); improved MCP agent discoverability instructions (#130, `INSTRUCTIONS_TEMPLATE` + README "Agent Guidance"); fixed `index add/rm/reindex` missing `CODESEARCH_SERVE_API_KEY` header on delegated serve requests (#132).

## [1.0.209] - 2026-06-17
- Fixed repos stuck showing "Indexing" forever in the TUI: `active_reindexes` `DashSet` leaked entries on task panic/cancellation. Replaced with a self-healing `DashMap<String, Instant>` that lazily evicts stale entries (`CODESEARCH_MAX_INDEXING_SECS`, default 30 min).

## [1.0.208] - 2026-06-14
- Fixed `doctor` LMDB double-open in the embedded TUI (live-stats registry fallback); documented develop-based gitflow in `AGENTS.md`/`AGENTS.develop.md`.

## [1.0.207] - 2026-06-12
- Added `serve --host`, global `.codesearchignore`, Jupyter/Dart language support, TUI `r` (remove) key, and git worktree auto-index hook; fixed LMDB reopen "already opened with different options" 500 and FSW repo-local `.codesearchignore`/`.git/info/exclude` loading.

## [1.0.171] - 2026-06-04
- Security hardening: API key auth on management endpoints, path-containment allowlist (`CODESEARCH_ALLOWED_ROOTS`), C# path-traversal and command-injection fixes, and GitHub Actions pinned to SHAs with least-privilege permissions.

## [1.0.162] - 2026-06-02
- Eliminated flaky Windows relocation tests via a `rename_retry()` exponential back-off helper (432 passed / 0 failed).

## [1.0.160] - 2026-06-02
- Offloaded `evaluate_csharp_rebuild`/`build_index` to `spawn_blocking`, stopped holding the config write-lock during git/fs I/O, routed `reload_if_changed` through `safe_canonicalize`, extracted+tested `ensure_hnsw_index_if_needed`, made cancellation finalisation best-effort.

## [1.0.156] - 2026-06-02
- Fixed `reconcile_all_paths` blocking the Tokio runtime (now `spawn_blocking`); Phase 1 auto-prune now honours `config_path_override` via `persist_config`.

## [1.0.154] - 2026-06-02
- Fixed Windows CI path-comparison failures by canonicalizing discovered paths via `safe_canonicalize()` (8.3 short-name → long-name).

## [1.0.153] - 2026-06-02
- Added auto-prune of stale repos during Phase 1 warmup; fixed missing `YELLOW` var in `scripts/qc.sh`.

## [1.0.152] - 2026-06-02
- Added best-effort relocation of moved/renamed repos and `codesearch index prune`; REMOVED user-settable `--alias`/`-a` flag from `index add` (alias always derived from dir name); corrupt `repos.json` now reconciled instead of crashing.

## [1.0.146] - 2026-06-02
- Added semantic Markdown chunking via the tree-sitter-md block grammar; corrected README language table (15 tree-sitter languages).

## [1.0.142] - 2026-06-01
- Fixed serve unresponsive during startup warmup by offloading heavy sync work (FileWalker, HNSW `build_index`, ONNX embedding) to `spawn_blocking`; serve now answers `/health` and accept-and-defers `POST /repos` immediately.

## [1.0.141] - 2026-06-01
- CLI now waits patiently (≤~2 min) instead of aborting when serve is warming up; 409 on a missing DB now retried as `POST /repos/{alias}/reindex?force=true`.

## [1.0.140] - 2026-06-01
- Eliminated the last raw `.canonicalize()` by routing `get_db_path_smart` through the central `safe_canonicalize()`.

## [1.0.139] - 2026-06-01
- Added central `safe_canonicalize()`/`strip_unc_prefix()` in `crate::cache`, replaced 16+ raw `.canonicalize()` call sites, and documented the policy in `AGENTS.md` with 6 regression tests.

## [1.0.138] - 2026-06-01
- Fixed `\\?\` UNC paths stored in `repos.json` causing "Database not found" (prefix stripped at registration); fixed the 500 "Database not found" reindex local-duplicate fallback (now auto-registers via serve).

## [1.0.137] - 2026-06-01
- CLI no longer silently creates a local duplicate when serve is busy (health probe now distinguishes refused vs listening-but-unresponsive); fixed brand-new-repo "Database is locked" 500 (writer lock acquired after dir creation); serve config writes honour the configured path override; added regression guards.

## [1.0.135] - 2026-05-27
- Fixed MCP local/stdio mode erroring on `project`/`group` params (now ignored with warning, closes #65); fixed `YELLOW` var in `scripts/qc.sh`; `protect-master.yml` now allows `release/*` branches.

## [1.0.132] - 2026-05-22
- Added tree-sitter grammars for Bash/Ruby/PHP/YAML/JSON (14 langs total), bash QC/bump scripts + platform-aware pre-push hook, CodeQL config; raised SCIP LMDB map_size 64→512 MB; fixed LMDB double-open races (`TrackedEnv` runtime guard) and several explore/FSW/TUI status bugs.

## [1.0.97] - 2026-05-15
- Fixed CLI auto-register retry race (no longer re-reindexes before the LMDB DB exists); pinned toolchain for `cargo fmt` CI.

## [1.0.96] - 2026-05-14
- Fixed `add_repo_handler` deadlock by moving indexing to a `tokio::spawn` background task and returning `202 Accepted` immediately (fixes "fresh install → serve hangs").

## [1.0.95] - 2026-05-14
- Added `POST /reload` endpoint and TUI `[s]` key for manual `repos.json` reload; CLI auto-registers on 404 with a running serve (no local-duplicate fallback).

## [1.0.94] - 2026-05-08
- Added C# `scip-csharp` helper, `-with-csharp` release variants, and `.cs` watcher debounce (60s quiet period). BREAKING: LMDB format change — existing `scip` databases require a full rebuild (auto-triggered on first `find_impact`/`reindex?symbols=true`). Plus many `find_impact`, regex-literal, O(1) lookup, and reindex fixes.

## [1.0.93] - 2026-05-08
- Added local QC gate (`scripts/qc.ps1`) mirroring CI + pre-push hook, and CodeQL config; fixed gitignore directory-pattern matching (`obj/`, `bin/`, `.claude/`) and clippy lints.

## [1.0.81] - 2026-05-02
- Added `codesearch serve tui` standalone sub-action, `serve --no-tui`, and `GET /status`; fixed idle eviction for warmed-but-never-queried repos and Ctrl-C no longer quits the TUI.

## [1.0.77] - 2026-05-01
- Removed stale planning documents (`.docs/`) and old benchmark results (`benchmarks/`) from the repository.

## [1.0.74] - 2026-05-01
- Removed the 30-minute MCP session keep_alive timeout; sessions now live until TCP dies (correct for a local single-user long-running serve).

## [1.0.72] - 2026-05-01
- Initial multi-repo release: multi-repo `serve` (HTTP/SSE, per-project/group routing, RRF cross-repo search), stdio MCP proxy with client-side auto-reconnect, tree-sitter chunking (9 langs), persistent SHA-256 embedding cache, repository groups, re-tuned RRF, and LMDB resize crash fix (#30, `MDB_MAP_FULL`).

[1.5.2]: https://github.com/flupkede/codesearch/compare/v1.5.1...v1.5.2

[1.5.1]: https://github.com/flupkede/codesearch/compare/v1.5.0...v1.5.1

[1.5.0]: https://github.com/flupkede/codesearch/compare/v1.4.9...v1.5.0

[1.4.9]: https://github.com/flupkede/codesearch/compare/v1.4.4...v1.4.9
[1.0.171]: https://github.com/flupkede/codesearch/compare/v1.0.162...v1.0.171
[1.0.162]: https://github.com/flupkede/codesearch/compare/v1.0.160...v1.0.162
[1.0.160]: https://github.com/flupkede/codesearch/compare/v1.0.156...v1.0.160
[1.0.156]: https://github.com/flupkede/codesearch/compare/v1.0.154...v1.0.156
[1.0.154]: https://github.com/flupkede/codesearch/compare/v1.0.153...v1.0.154
[1.0.153]: https://github.com/flupkede/codesearch/compare/v1.0.152...v1.0.153
[1.0.152]: https://github.com/flupkede/codesearch/compare/v1.0.146...v1.0.152
[1.0.146]: https://github.com/flupkede/codesearch/compare/v1.0.142...v1.0.146
[1.0.142]: https://github.com/flupkede/codesearch/compare/v1.0.141...v1.0.142
[1.0.141]: https://github.com/flupkede/codesearch/compare/v1.0.140...v1.0.141
[1.0.140]: https://github.com/flupkede/codesearch/compare/v1.0.139...v1.0.140
[1.0.139]: https://github.com/flupkede/codesearch/compare/v1.0.138...v1.0.139
[1.0.138]: https://github.com/flupkede/codesearch/compare/v1.0.137...v1.0.138
[1.0.137]: https://github.com/flupkede/codesearch/compare/v1.0.135...v1.0.137
[1.0.135]: https://github.com/flupkede/codesearch/compare/v1.0.132...v1.0.135
[1.0.132]: https://github.com/flupkede/codesearch/compare/v1.0.97...v1.0.132
[1.0.97]: https://github.com/flupkede/codesearch/compare/v1.0.96...v1.0.97
[1.0.96]: https://github.com/flupkede/codesearch/compare/v1.0.95...v1.0.96
[1.0.95]: https://github.com/flupkede/codesearch/compare/v1.0.94...v1.0.95
[1.0.94]: https://github.com/flupkede/codesearch/compare/v1.0.93...v1.0.94
[1.0.93]: https://github.com/flupkede/codesearch/compare/v1.0.81...v1.0.93
[1.0.81]: https://github.com/flupkede/codesearch/compare/v1.0.77...v1.0.81
[1.0.77]: https://github.com/flupkede/codesearch/compare/v1.0.74...v1.0.77
[1.0.74]: https://github.com/flupkede/codesearch/compare/v1.0.72...v1.0.74
[1.0.72]: https://github.com/flupkede/codesearch/releases/tag/v1.0.72
