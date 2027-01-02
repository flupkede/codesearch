# AGENTS.develop.md

This file is the **develop-branch reference** for all coding agents.
It is committed on `develop` and merged from every feature branch.

`AGENTS.md` and `CLAUDE.md` are **branch-local working files**: committed on the
feature branch while building, dropped before the PR merges — they never appear
on `develop` or `master`. See *For agents starting a new feature branch* below.

## Setup (once per machine)

```bash
git config core.hooksPath .githooks
```

This enables the hooks: `post-checkout` auto-creates `AGENTS.md` (from this
file) and the `CLAUDE.md` pointer on feature branches, `pre-commit` runs
`cargo fmt` + the root-md allowlist guard (branch-aware, see below), `pre-push`
blocks direct pushes to `master`. See `.githooks/README.md`.

## For agents starting a new feature branch

If `AGENTS.md` was not auto-created by the hook, create it manually:

```bash
cp AGENTS.develop.md AGENTS.md
```

Then append your work plan as a `## Plan` section at the end of `AGENTS.md`.
Leave the architecture sections intact — they provide context.

**Commit `AGENTS.md`/`CLAUDE.md` on the feature branch as you work** — the plan
travels through the PR and survives branch switches.

**At the end of the branch, before the PR (the changelog moment):**
1. Update `## Active feature branches` below (remove this branch)
2. Add one line to `## Changelog highlights`
3. Add the CHANGELOG.md entry under the pending-version heading (functionality changes only — pure tooling/docs churn gets the `no-changelog` PR label instead; workflow changes like this one never go in the changelog)
4. Drop the branch-local files and commit:
   `git rm AGENTS.md CLAUDE.md` → `chore: drop branch-local agent files`

Enforced mechanically (forgetting step 4 cannot leak the files):
- `pre-commit` rejects introducing root `AGENTS.md`/`CLAUDE.md` on
  `develop`/`master` (direct commits and conflict resolutions).
- `pre-merge-commit` runs the same guard on the merge result — a clean
  merge never invokes pre-commit.
- The `agent-files-check` CI workflow flags any PR into `develop`/`master`
  whose head still carries them.

**No active work plan lives here.** Feature branches carry their own `AGENTS.md`.
This file contains only architecture, conventions, and changelog.

---

## ⚠️ Branching & PR workflow (READ FIRST)

This repo uses a **`develop`-based** gitflow. The GitHub default branch is `master` (`origin/HEAD → origin/master`), but `master` is **NOT** the integration branch.

- **Integration branch = `develop`.** All feature/fix/release branches merge into `develop`.
- **ALL PRs target `develop`** — pass `--base develop` to `gh pr create`. NEVER target `master` (releases only, cut at release time).
- **Merge style:** feature/fix → `develop` = merge commits (`--merge`); `develop` → `master` release PR = **squash**, with `--body "$(scripts/release-coauthors.sh)"` so contributors stay credited on the default branch.
- **Review requirement** is enforced by a repo ruleset. As repo owner, override with `gh pr merge <n> --merge --admin --delete-branch`.
- Before creating a PR, **verify the base**: `gh pr view <n> --json baseRefName`. If it says `master`, retarget: `gh pr edit <n> --base develop`.
- **Release squashes regress the merge-base** → a release PR may fail with "cannot be cleanly created" even when content is fine. Fix: cut `release/vX.Y.Z` off develop, run `git merge -s ours origin/master` in it, verify the diff vs master is the intended release delta, PR that into master. Never merge master into develop directly.
- **CI follow-up is mandatory.** After every push to `develop`, watch the CI run to conclusion (`gh run list --branch develop` → `gh run watch <id> --exit-status`; two workflows per sha: "CI" and "CodeQL"). A failed run is fixed in the SAME session: `gh run view <id> --log-failed`, fix the errors at the root cause, push, watch again. Never push onto a red `origin/develop` — the pre-push hook blocks it — and never leave a red run "for later": a red linux CI sat unfixed for three days because every session pushed on top without looking.

Common mistake: a subagent creates a PR with no explicit `--base`, the tooling picks `master` (GitHub default), and the PR lands against the wrong branch. Always specify `--base develop`.

---

## What codesearch is

A fast, local, offline MCP server for semantic code search. Single Rust binary.
No Docker, no cloud, no external services. Designed for coding agents (OpenCode,
Claude Code, Claude Desktop) that need to search and navigate large codebases efficiently.

Core stack: Tantivy (BM25 FTS) + arroy (HNSW vectors) + fastembed/ONNX (embeddings) +
tree-sitter (AST chunking) + LMDB (persistent storage) + rmcp 1.5.0 (MCP protocol).
Hybrid BM25 + vector search fused via RRF.

## MCP tools

Five tools exposed to agents:

| Tool | Description |
|---|---|
| `search` | Hybrid semantic + BM25 search. Requires `project` or `group` in multi-repo mode. |
| `find` | Symbol navigation: definition, usages, imports, dependents. Requires scope. |
| `explore` | File outline or similar-chunk lookup. Requires scope. |
| `get_chunk` | Retrieve a chunk by ID with optional context lines. Requires `project` in multi-repo mode. |
| `status` | Index and project status. Lightweight (no DB open) when called without scope. |

All tools return `scope_required` structured errors in multi-repo mode when no `project`
or `group` is specified, with `available_projects`, `available_groups`, and `hint_for_agent`.

## Multi-repo serve mode

`codesearch serve` starts an MCP HTTP server on `127.0.0.1:{port}` (default 39725).
Multiple repos register via `repos.json` with aliases. Agents route queries per-alias
or per-group.

**Repo lifecycle:**
- `Warm` — DB open, vector index ready, no FSW. State after background warmup or fan-out open.
- `Write` — Warm + file system watcher running. Transitions from Warm on first explicit project query.
- `Readonly` — Another process holds the write lock.
- `Idle` (status string was `Closed`) — Evicted by idle reaper after `REPO_IDLE_TIMEOUT_SECS` (30 min default) of inactivity; index stays on disk, stores auto-reopen on the next query.

**Idle reaper** runs every `REAPER_INTERVAL_SECS` (5 min). Evicts repos not queried within timeout.
All opens update `last_access` so the reaper can track every open.

**Fan-out rule:** `get_chunk` and group queries use `touch=false` → repos open as Warm only,
no FSW spawned. Only explicit `project=` queries use `touch=true` → Warm→Write transition.

## TUI

`codesearch serve` with a TTY starts an embedded ratatui TUI (repo table, status, CPU).
Without TTY: headless, logs only.

- `codesearch serve --no-tui` — suppress TUI even with TTY
- `codesearch serve tui [--url http://...]` — standalone TUI via HTTP polling of `GET /status`

## HTTP endpoints (serve mode)

| Endpoint | Method | Description |
|---|---|---|
| `/health` | GET | Health check JSON |
| `/status` | GET | Lightweight repo state snapshot for TUI polling |
| `/repos` | POST | Register + index + warmup a new repo |
| `/repos/:alias` | DELETE | Stop FSW, evict, unregister, delete DB |
| `/repos/:alias/reindex` | POST | Incremental or force reindex (background) |
| `/repos/:alias/compact` | POST | LMDB VACUUM — rewrite `data.mdb` live-pages-only (synchronous) |
| `/mcp` | GET/POST | MCP streamable HTTP endpoint |

## Supported languages

17 tree-sitter grammars (table in README.md). `find_impact` has SCIP symbol
precision for four languages: C# (bundled `scip-csharp`, resident helper via
its `serve` subcommand), TypeScript (`npx scip-typescript`), Rust
(`rust-analyzer scip`, resident rust-analyzer pool) and Python (`scip-python`,
batch only). C#/TS rebuild automatically via the watcher; Rust/Python are
on-demand only (`refresh_symbol_index`, `index reindex --symbols`). Protobuf
is text-aware chunking only.

## Release artifacts

GitHub Actions produces release binaries per tag (plain + `-with-csharp`
variants): `codesearch-{windows-x86_64.zip,linux-x86_64.tar.gz,macos-arm64.tar.gz}`.
Single-file native binaries, no runtime dependencies. All three platforms
build on every tag push; on a manual `workflow_dispatch` the macOS job can be
skipped via its `include_macos` input (cost knob, default on).

---

## Current state

- **Version:** `Major.Minor.Patch` (semver). Patch auto-bumps +1 on every PR merged to `develop` (`.github/workflows/bump-develop.yml`); minor bumps manually at release (`scripts/bump-version.sh --type minor`, resets patch→0). Per-commit uniqueness: `build.rs` `+<commit_count>`. See `RELEASING.md`.
- **Validation, tiered (same script in hook and CI, see `.github/workflows/ci.yml`):**
  iteration = `cargo check` for the type loop; commit = fmt (pre-commit);
  push = `pwsh -NoProfile -File scripts/qc.ps1 -Changed` — fmt + `cargo check --workspace` +
  `cargo clippy --workspace --lib --bins -- -D warnings` + tests mapped from the changed files
  (sibling `<name>_tests.rs` unit suites, changed `tests/<x>.rs` integration binaries,
  `qc_gate_tests::` when the gate machinery itself changes, lib-suite floor on Cargo/toolchain
  changes or an unknown diff);
  PR = `pwsh -NoProfile -File scripts/qc.ps1 -Full` locally (optional), CI's `pull_request`
  run (full clippy incl. `--all-targets` and load-dynamic on Linux; every lib and integration
  test on Linux + Windows) is the gate that counts. A fix still lands with a test that fails without
  it — write it with the fix; it runs at the next push (its file changed) and always at the PR.
  No `--release` builds during the fix loop.
- **Deploy:** `..\copy-to-common.ps1` builds + copies both binaries to `~/.local/bin/`.

## Implemented features (orientation only — narratives live in CHANGELOG.md)

- **Federation** — `codesearch remote add/rm/list/mounts`; `@peer` group fan-out; mounted projects addressable as `project=<peer>/<alias>`; TUI mount management with live status. Remote write verbs (`add`, `reindex --force`) need a read-write peer; `rm` is not durable across a cold start.
- **Cloud indexer-job split** — heavy build job uploads a snapshot, light serve restores it. DOCS repos are `repo_read_only` in `repos.json`; only `custom-kb` stays writable with a bounded incremental reindex per KB `git pull`.
- **`find_impact`** — SCIP-precise transitive call-sites (C#, TypeScript), ambiguity envelope, partial-results warnings, freshness fields. On `busy: true` sleep `retry_after_seconds` and retry the SAME call (busy is progress, never a reason to fall back to text search); `index_head_sha` vs `current_head_sha` drift is surfaced, never auto-reindexed.
- **REST mirrors** — read-only HTTP mirrors of the MCP tools incl. `/find-impact`.

## ⚠️ Design constraint — never poll a federated peer

**A federated peer is NEVER contacted on a timer.** Each poll wakes the peer's
scale-to-zero replica, which then self-warms its full idle window (measured ~50%
duty cycle from zero searches). Shipped twice (PR #181/#184), reverted twice —
do not re-attempt. Local repos may be polled in the background; peers are
contacted only by a real federated tool call (activity poke) or the explicit
TUI `i` overlay. The TUI discovery tick is config-only (zero HTTP).

## Open TODOs

- **Low severity:** literal-mode snippets for markdown chunks sometimes show the chunk's opening line instead of the matched line (the `match_info.unwrap_or_else` fallback), making true hits look like false negatives.

---

## Key conventions for agents

- **Branch from develop**, never from master. Feature branches: `features/<name>` (or `fix/`, `chore/`).
- **Cargo.toml version** on develop may be one version ahead of the deployed binary — that is expected due to `copy-to-common.ps1` deploy hook. Never flag as inconsistency.
- **Always fix bugs you encounter — including pre-existing ones** the current branch did not introduce. Clean code and tests are the bar: a fix lands with a test that fails without it (reintroduce the defect, watch it fail — the proof rule under *Search errors*).
- **Never write separate `AGENTS_xxx.md` sibling files** unless explicitly requested. OpenCode reads `AGENTS.md` only. Out-of-repo planning goes to `C:\WorkArea\AI\codesearch\instructions\`.
- **Root file hygiene (markdown)**: root markdown is allowlisted — `AGENTS.develop.md`, `README.md`, `README_CSharp.md`, `CHANGELOG.md`, `RELEASING.md` always; `AGENTS.md` and `CLAUDE.md` on **feature branches only** (branch-local, dropped at finalization — the pre-commit guard rejects them on `develop`/`master`). Anything else (diagnoses, plans, test scenarios, worklogs) goes into `.docs/` (gitignored, local-only). Enforced by the `pre-commit` root-md allowlist guard and the `agent-files-check` CI workflow.
- **Path normalization**: all path comparisons must go through a single normalize utility. Windows UNC prefixes (`\\?\C:\`), backslash/forward-slash mismatches, and worktree `.git` file resolution have each caused subtle bugs in the past.
- **ONNX arena allocator**: off by default (`CODESEARCH_ONNX_ARENA=1` re-enables it); when on it grows via `kNextPowerOfTwo` and never returns memory to the OS (~2 GB during indexing on the CPU execution provider). GPU mode (DirectML, default on Windows — `CODESEARCH_DEVICE=cpu` opts out) sidesteps the arena for inference but loads `DirectML.dll` via the default loader order (beside the binary, or the Windows 10 1903+ inbox copy in `System32` — no extra file on an up-to-date Windows; `PATH`-only copies are deliberately not probed), and its mini-batches are bounded by the longest-text VRAM guard (README → *GPU embedding*): a batch whose fp32 attention footprint (batch × seq²) exceeds free VRAM collapses to 5x-slower-than-CPU via D3D12 system-memory heaps.
- **Full-index embedding budget**: force/new-repo/first-build passes embed on the CPU-pinned twin (never the iGPU — that stays free for interactive traffic) and respect the two-core desktop reserve; `CODESEARCH_FULL_INDEX_BOOST=1` claims all cores for unattended rebuilds. Branch switches are the exception: they run all-cores (the operator is blocked waiting for search). The TUI info overlay's `b` hot-switches a RUNNING pass to all cores without restarting it (`POST /repos/{alias}/boost`); the live progress line shows the placement as `[GPU]`/`[CPU]`/`[CPU·boost]`.
- **Git worktrees**: `find_git_root` returns the worktree directory itself. Each worktree is a separate indexable repo. Groups can be used to search across worktrees of the same base repo.

## Runtime locations

- **Runtime dir**: `C:\Users\develterf\.local\bin\` — contains `codesearch.exe` and `helpers/csharp/scip-csharp.exe`. This is where `codesearch serve` runs from.
- **Build:** via `build.ps1` (repo root) — it self-heals the bare-flag quirk and sets `CARGO_TARGET_DIR` so `target/` stays outside the repo. Debug-only (issue #192): `-Release` is refused, release artifacts come from CI; rust-lld is pinned in `.cargo/config.toml` (bin rebuild ~2x faster).
- **Build dir**: `target/release/` — lives **outside the repo** (set via `CARGO_TARGET_DIR`). For compilation only. Never run codesearch from this location.
- **Logs**: `~\.codesearch\logs\` — codesearch writes structured logs here during serve. Check these for startup errors, rebuild failures, and helper detection messages.

## Deploying to runtime

- `..\copy-to-common.ps1` — builds and copies **both** `codesearch.exe` and `scip-csharp.exe` to `~/.local/bin/` (the common execution dir). Use this to update the runtime binaries. **No `--release` builds — always dev/debug.**
- The C# helper is built via: `dotnet publish helpers/csharp/scip-csharp.csproj -r win-x64 --self-contained -c Release`
- Helper output must be **single-file only**: `scip-csharp.exe` (+ optional `.pdb`). The `.csproj` has `PublishSingleFile=true`.
- Do NOT copy framework DLLs, `BuildHost-*` dirs, or `.dll.config` files to the runtime location.

## Notes for agents

- **Before direct git work in this checkout, force `git config core.bare false`.** This repo is a bare+working-tree hybrid (`codesearch.git` holds a full checkout) and VS Code's git integration intermittently resets `core.bare` to `true` on ref changes, breaking every git operation outside `build.ps1`/`copy-to-common.ps1` (both self-heal it before building). Symptom: "fatal: this operation must be run in a work tree" from an otherwise intact checkout.
- **Never use the bundled `codesearch` binary to investigate this repo** (it is the project under development). Use codesearch MCP tools first for discovery (this repo is indexed as `codesearch-git`); `grep`/`Read` for exact refs, other git refs, or when MCP returns nothing.
- **Tests live in sibling `_tests.rs` files**, table-driven preferred over near-duplicate per-case fns.
- **Tests that set env vars must be `#[serial]`** and set them via `crate::testing::EnvRestore` — cargo runs tests as parallel threads of one process, so an unserialised `set_var` races every reader.
- **Never call `.canonicalize()`** — use `safe_canonicalize()`.
- **Windows transient rename errors** (os error 5/32/33 from AV/Search-Indexer races): classify with `is_transient_rename_error()` / `ServeState::is_db_locked_error` and wrap in a bounded retry. Never retry non-transient errors.
- **Counter-then-teardown races:** a background task tearing down state guarded by an in-flight counter must take the write lock BEFORE checking the counter and hold it across check + clear. Consumers increment the counter before acquiring the resource, so `counter == 0` under the write lock proves no consumer exists.

### LMDB rules

- **One `EnvOpenOptions::open()` per directory per process.** All access via `get_or_open_stores()` → `Arc<SharedStores>`; SCIP opens share a per-directory env (`get_or_open_shared_env`).
- **Open every env with `BASE_ENV_FLAGS`** (`src/lmdb_registry.rs`) — heed refuses to reopen one path with different options.
- **Commit, never drop, a txn whose DB handle you keep** — an aborted txn's DBI is closed by LMDB; using it later yields a bare `EINVAL`.
- **A dropped `TrackedEnv` must close via `prepare_for_closing()`** — heed's `OPENED_ENV` cache keeps a clone, so a plain drop never runs `mdb_env_close` and Windows keeps the files locked for the process lifetime (the `index rm` os-error-32 bug).

### Search errors must not become empty results

Never `unwrap_or_default()` a store error on a search path — "no results" and "store down" must stay distinguishable. This defect was re-introduced across sibling handlers in seven review rounds; it is a class, not a site:

- Render error chains with `{:#}`, never `{}`. Pass "not found" claims through `qualify_empty_result()`; never state a diagnosis you did not verify.
- The rule covers EVERY MCP handler: `find`, `get_chunk`, `explore`, `find_imports`, `find_dependents`, and the single-store `project=` paths.
- **Warnings channels must terminate** on every path that writes to them, and the read must be reachable from the last write.
- **Every `for store in stores` fan-out opens its `*_warnings` channel before the loop.** `Err(_)` over a store result is banned: bind it, render `{e:#}`, carry it. `MultiReadOutcome` is `#[must_use]`.
- **Take the channel as a parameter** — use `respond_with_items()` / `respond_with_object()`, which cannot be called without the channel.
- **New response shapes use the shared exits, not hand-rolled ones.** `serde_json::json!` renders `None` as an explicit `null`, so conditional keys must be *inserted*, not set.
- **Suppress `suggested_tool` when warnings are present.**
- **Verify a batch edit by re-running its detector over the whole file**, including the lines the edit added.
- **Before claiming a test pins a fix, reintroduce the defect and watch it fail.**
- **A caller-facing literal wrapped across lines needs a `\` continuation** — enforced by `tests/caller_facing_literals.rs`.

---

## Active feature branches (not yet merged)

| Branch | Description |
|---|
| `features/wake-on-branch-switch` | todo #329 wake sweep + todo #330 FSW-start wedge fix |

---

## Changelog highlights (recent)

- **Pending** — nested registered repos are no longer double-watched and double-indexed (todo #362): the parent's FileWalker prunes other registered roots' subtrees before descending and its FileWatcher drops their events at classification (both `poll_events` and the debouncer path, outside `is_watchable` so the Remove arm is covered), mirroring longest-root-wins query routing through one shared component-boundary `path_contains`; registration stays allowed, and an existing parent index purges its already-indexed child content on a one-time `index reindex --force`.

- **Pending**: the local Index Info overlay always shows `Scanning (fs)`, `Embedding`, `Symbol index` and `Symbol embedding` together. Symbol embedding stays `n/a` because SCIP stores symbols in LMDB, not vectors.

- **Pending** — phase-1 warmup shows `wait` for selected repos: age-gate-skipped repos stay `idle`, existing `open`/`indexing`/`error` states take precedence, and completion or cancellation clears the pending label across HTTP, both TUIs and MCP status.

- **Pending** — fresh worktrees index in seconds instead of ~25 min (todo #392): the persistent embedding cache evicted lowest-hashes-first at its 200k cap, so freshly written entries died immediately (~81% of chunks could never hit; two same-repo worktrees reused nothing); eviction now walks a new insertion-order LMDB index oldest-first with a 90% low-water trim (legacy caches rebuild the index on open, and the sequence is allocated inside the write txn so serve + a CLI index can share one cache), the default cap rises to 1M entries (~3.2 GB), per-pass hit/miss counts log at info level, and the worktree-seed message no longer claims an unchecked warm cache. Measured: second same-repo worktree 25 s at 28,260/28,260 cache hits.

- **Pending** — the GPU duty cap now bounds ALL background embedding together (fix/gpu-duty-governor): the old per-pass pause slept outside the service lock, so concurrent passes (`CODESEARCH_INDEX_JOBS` = 2+) filled each other's pauses and the iGPU sat at ~100% despite `CODESEARCH_GPU_DUTY_TARGET` (two ~14-min refreshes stalled desktop composition) — every GPU mini-batch now runs under one process-wide budget whose guard is held across wait + embed + account, interactive query embeds bypass it, and the README's stale "default 0.9" is corrected to the real 0.6.
- **Pending** — TypeScript installs and helper runs are bounded and never leak (todo #377 items 33-36, 41): `run_install` and the `scip-typescript` index invocation run through the shared `spawn_capped`/`wait_deadline`/`reap_on_deadline` tail (Job Object, helper budget, null stdin); a failed install is remembered in `scip_meta` — skip on unchanged inputs, retry on a changed lockfile, 1 h skip expiry, manual-install adopt deferred until the helper produced a parsed index — and helper timeouts persist their warning on the durable index-warnings channel.

- **Pending** — CI runs ~15 min instead of ~36 min (todo #383, chore/ci-speed): test-suite restores pass `-m:1 -nr:false` (leftover MSBuild nodes held the child's pipes open, so the xunit suite waited out the 15-min node idle timeout — 213 tests now run in 14 s), the C# integration step runs only the `symbols_csharp_test` suite it exists for, the C# change gate diffs `origin/develop...HEAD` on topic branches and also reacts to `core/src/symbols/` + the test file + `ci.yml`, `cargo fmt` runs first on test-linux, every CI job carries `timeout-minutes: 30`, the auto bump commit gets its own concurrency group and is skipped by every job (exactly one CI + one CodeQL run per merge), CodeQL drops its `cargo build` step (build-mode `none`), and cargo caching moves to `Swatinem/rust-cache` (pinned by SHA) whose lock-key fallback stops the version bump from orphaning a ~2.3 GB cache entry.

- **Pending** — a timed-out LMDB compaction no longer hangs its caller's runtime (fix/compact-bounded-drain): `CompactBounded::TimedOut` carries the still-running compact's JoinHandle instead of detaching it, the bounded-compact test drains the leaked run under a 60s bound on a dedicated runtime whose shutdown_timeout leaks a wedged copy's thread (CI's test-windows hung 56 min on a wedged copy), and both production TimedOut arms log the abandoned run's eventual outcome.
- **Pending** — per-solution restore record in scip-csharp (todo #377 stage 5, with stage 1): a valid record (fingerprint over SDK list + restore-input CONTENTS, assets-state match, 1 h expiry on NU1801/NU1301 else 24 h) settles its projects — a dead feed no longer re-runs the restore chain on every helper load; a gated exit-75 writes the record from its completed attempts first, so the next run resumes fallback-only instead of restarting the chain and stalling at the hub's three retries.

- **Pending** — the degraded-restore hint can be trusted end to end (todo #377, reviewer-xt round 2): the record survives a dead feed (`obj/project.nuget.cache` `"success": false` re-triggers the restore) and carries the real first error (restore errors classified over stdout AND stderr — NU11xx/NU13xx land on stdout); the hint clears when followed (`refresh_symbol_index` never answers `fresh` at the same HEAD while a record is set, the once-per-process note is never burned unseen and names its repo); a failed refresh pass answers `failed` instead of posing as `rebuilt` (local: the rebuild `Result` was never unwrapped from the task layer; serve: the pass result never reached the sha-only verify). Known limit until stage 5's per-solution restore record: while a feed stays dead, the re-trigger repeats the whole chain per load, and a solution whose per-project fallback outlasts the restore budget stalls indexing at retry exhaustion.

- **Pending** — degraded C# restores surface as an agent-facing hint (todo #377): the helper emits bounded typed `[RESTORE-DEGRADED]` stderr lines (count + ≤3 projects with their first error + overflow), the hub persists a `RestoreDegraded` record in `scip_meta[restore_degraded]` (write-or-clear per rebuild) and one shared rendering surfaces it on `status`, a `doctor` Warn row and a once-per-process advisory note on scopeable answers — environment state, never a ⚠ icon or ladder state.

- **Pending** — C# helper tree-reaping: every scip-csharp spawn (index, find-refs, resident serve) runs in a kill-on-close Windows Job Object so MSBuild worker nodes left behind by a finished run are reaped at handle-close instead of idle-draining for minutes (19 runs on one busy worktree stacked ~1500 orphaned nodes ≈ 30 GB); restores use `-m:1 -nr:false`, the C# one-shot paths share the 900 s wall-clock budget, and helper descendants share one hidden console instead of a conhost each.

- **Pending** — index progress counts files per completed batch embed instead of at read time: the live line no longer sits at 100% with the clock ticking while the last (slowest) batch is still embedding.

- **Pending** — first proptest layer (128 generated cases per property): chunker contract (1-based ranges, hash consistency, minified/cap skip-whole guards, determinism, verbatim bodies), literal-query auto-promotion (promoted pattern always compiles, never loses a literal match, whitespace widening) and RRF/cosine scoring (formula + bookkeeping, single-list order, bounds, k-flattening, symmetry, scale-invariance, exact zero-vector score); the three drifting `cosine_similarity` copies consolidate into one zero-guarded `pub fn` in `embed`.

- **Pending** — upstream #384 stage 2: separate loopback-only `codesearch-server` HTTP binary owns PostgreSQL pgvector/pg_search persistence, server-side embeddings, database cache and transactional revision-CAS file publication. Local CLI storage and behavior remain unchanged; authentication/federation/publication scheduling are deferred.

- **Pending** — FSW start wedge fixed (todo #330): the debouncer drops the Windows/macOS FileIdMap for NoCache so `FileWatcher::start` no longer walks the whole tree following junctions; every watcher start (pre-start and the FSW task's own) runs cancellably via spawn_blocking + select! (a stuck start owns only the watcher Arc, the task's store Arcs drop on cancel); and a timed-out eviction join defers — the repo is re-inserted as Warm (stays open and queryable, the next query re-arms the watcher) and the join is retried on the next sweep — instead of leaving it removed, reopenable into the double-open guard and cached Conflicted.

- **Pending** — idle repos wake on a branch switch (todo #329): a throttled HEAD-file sweep (`CODESEARCH_WAKE_POLL_SECS`/`CODESEARCH_WAKE_ENABLED`) detects switches on unwatched repos spawn-free, debounces with the shared branch-flush window, and opens the repo like a first call so both indexes converge with the restore gate; the ready verdict folds the symbol state in via the one `SymbolIndexer::classify` ladder, and an open-time drift check queues the full symbol rebuild when the stored SCIP head differs from the current HEAD.

- **Pending** — `CODESEARCH_DIRECTML_DEVICE` accepts an adapter-name substring (`intel`, `nvidia`) beside the DXGI index: enumeration order is boot-dependent on hybrids, so an index pin silently moved to the discrete GPU after a reboot; a name pin resolves against the DXGI adapter descriptions at init (zero/ambiguous matches error listing candidates), and the startup log names the resolved adapter for every mode.

- **Pending** — `CODESEARCH_DIRECTML_DEVICE` pins the DirectML adapter: the driver-default selection is machine-dependent on hybrid laptops (the "device 0 = iGPU" note was a one-machine assumption — a serve landed on the discrete RTX, 1.9 GiB VRAM, PCIe spills), so the DXGI index can be pinned and the serve startup log names the active mode ("driver default selection" / "pinned to DXGI device N"); invalid values error naming the variable, never a silent default. `CODESEARCH_GPU_DUTY_TARGET` (default 0.9) additionally caps background embedding's GPU wall-time share with a batch-proportional pause, so a full index run no longer hammers a shared iGPU to 100%.

- **Pending** — peer secrets via environment variable: `remote add --api-key-env VAR` stores only the variable name in `repos.json` and resolves the secret at request time (inline `api_key` wins, unset var sends no key, both flags mutually exclusive); all federation call sites and the standalone-TUI key resolution go through `effective_api_key()`, and literal zero-hit notes now state what actually ran instead of claiming results over an empty list.

- **Pending** — `index rm` releases a running serve's handles (2026-12-08 worktree-cleanup pattern): the reaper picks up repos.json edits with no query needed and drains removed repos with a bounded FSW join, a query for a removed alias fails as unknown instead of serving the ghost, and `--keep-config` delegates to serve (`?keep_config=true`) so the worktree is deletable right after the rm.

- **Pending** — idle-eviction LMDB wedge fixed (2026-12-08 opencode incident, todo #131 wedge family): eviction joins the cancelled FSW task (bounded) instead of detaching it, so a query can no longer cold-open against the task's still-held env and wedge the repo ✗-red until a serve restart; surviving in-process holders are named in one warning line, an own-holder reopen failure reports the real cause instead of "another codesearch process", and `warmup_repo` clears stale cached conflicts like `get_or_open_stores`.

- **Pending** — idle-reaper hardening: the reaper no longer evicts a repo whose lazy-open initial refresh is still running (progress-entry liveness beside the indexing markers), and vendored-rmcp sessions whose worker died while still registered answer the MCP-spec 404 instead of a 500, so clients reinitialize instead of derailing.

- **Pending** — audit debt fixes: the GPU embedding flag now requires a loadable DirectML runtime (no more GPU caps and GPU log on CPU-fallback hardware), the progress registry's check-and-insert is atomic so concurrent same-repo passes cannot blank each other's live progress, the idle reaper unloads embedding models in a blocking task instead of stalling its Tokio worker, and the Docker warmup ships only the model cache with a header that matches the runtime-stage design.

- **Pending** — audit fixes on the three open findings: snapshot `status(project)` records on the serve dashboard again (routing was the only recorder, the snapshot branch skipped it); the analyzer-strip shape test requires the full analyzer-template shape (`IncludeAssets` naming analyzers + `PrivateAssets=all` — either marker alone strips ordinary libraries); an ungated strip-restore timeout degrades with an honest not-attempted reason instead of starting per-project restores that race the strip restore's obj writes.

- **Pending** — OpenCode plugin guard default flipped from advisory `nudge` to enforced `prune`, and `hooks opencode install` writes a documented settings template when `~/.config/opencode/codesearch.json` is missing — an installed-but-unconfigured plugin no longer leaves grep/glob unguarded; prune still engages only while the hub answers `/healthz` and the repo is registered (fail-open unchanged).

- **Pending** — `Indexing` stays lit while overlapping watcher flows run: the detached HEAD-move refresh, FSW flushes and the symbol pass shared one boolean `Watcher` marker, so the symbol pass finishing first cleared it for a 13-minute text refresh healing 1241 files — TUI, `/status`, the reindex 409 guard and `GET /indexing?wait=` all read idle on 12 cores; the callback now counts open windows per alias (a leaked begin ages out with the marker timeout), and the C# column defers `ready` while the embedder runs where a C# index state exists.

- **Pending** — KB git PAT kept out of uploaded snapshots (private report GHSA-pxrc-5gh7-28qj): per-command credential helper instead of URL splicing, `.git` excluded from snapshots, stored remote metadata scrubbed at capture/load/restore; index-job readiness unblocked for restored snapshots (warmup age gate pinned off, HNSW graph repair + idle-reaper poke); Docker build fixed for the vendored rmcp.

- **Pending** — dependabot automation repaired: `gh pr merge --auto` failed for every dependabot PR under the develop ruleset (`enablePullRequestAutoMerge` denied for GITHUB_TOKEN, and the ruleset has no required status checks so `--auto` would have merged red CI — observed live on #407); the workflow now approves minor/patch bumps and merges only after `gh pr checks --watch` reports every check green, major bumps still wait for a human; changelog-check reads the `no-changelog` label live via the API instead of the stale `labeled`-webhook payload that kept dependency PRs visibly red.

- **Pending** — recreated-path requeues gated + parent .gitignore rules loaded: `requeue_recreated_removals` re-ran no watchable gate, so delete+recreate churn over build output re-entered the text batch ungated (811 UTF-8 read warns/day on one worktree's bin/Debug, 141 in one flush; 2100 from a registered subdir's `.tmp/` scratch whose repo-root rules the watcher never saw); a recreated path is a create — same `is_watchable` gate, the removal stands when rejected — and `build_gitignore` now collects parent `.gitignore` files up to the git root, mirroring the walker's `parents(true)`.

- **Pending** — watcher bounds symbol-rebuild volume: Git HEAD-moves debounced (60 s quiet, 10-min staleness cap, refresh detached instead of inline-blocking the loop), >4 .csproj groups fall back to one Full build instead of N cold runs, and `CSHARP_SCIP_CONCURRENCY` defaults to 2 (per-root serialisation keeps the second slot cross-worktree only) — a 110-move/h merge storm cost 39 builds / 66 min; now one text refresh + one full rebuild per quiet period.

- **Pending** — WT2 stale-index incident fixed: a transiently failing `git rev-parse` made `GitHeadWatcher` report a phantom "Git branch changed" on every other poll (a 40-minute full-refresh storm during which the text index never converged and searches silently served hours-old content) — a failed resolution is now "unknown, skip the cycle" (`classify_head_change`, matrix-tested); and every scopeable answer (search/find/explore/get_chunk) carries a routing note naming queried repos whose refresh is in flight, so "not in the index yet" is distinguishable from "not in the code".

- **Pending** — security wave (Aikido/RUSTSEC): root-lock cookie/url/rustix bumps, `rmcp` re-vendored 3.5.0 → 3.9.0 with the codesearch bridge re-applied and a fresh vendor lock (webpki-root-certs, rustls-webpki, quinn-udp, ctutils, tokio, rustix, url), and a direct `Microsoft.Build.Tasks.Core` 17.14.8 reference in the C# helper (CVE-2025-26646; Roslyn stays 4.13). Aikido-unfixable pins (rand/weezl/moxcms/lzma-rust2/bincode/paste) and both SAST groups are ignored in the dashboard with per-finding reasons.

- **Pending** — all Claude Code guard hooks run natively: `codesearch hook grep-guard` / `subagent-preamble` / `web-guard` / `edit-guard` / `edit-guard-post` subcommands replace the per-call pwsh/bash script spawns (~7.4 s per Edit → single fast process), `hooks claude install` registers the binary's own subcommands, writes no script files and migrates pre-native script registrations away on re-install.

- **Pending** — grep-guard allows md/log greps: an all-`.md`/`.log` grep of covered paths — shell operands, a native Grep file path, or a glob/include filter whose final component selects only md/log — is allowed outright before any hub probe, in the Rust hook and the OpenCode plugin alike; mixed md+code targets stay denied and the denial names the allowance. The superseded script-guard twins and hook installers (`integrations/claude-code/hooks/`, its `install.{sh,ps1}`) are removed: the twins had already drifted (no exemption) and the installers registered what the native install migrates away; the root release installers are untouched.

- **Pending** — hidden-folder registrations refused: paths with a dot-prefixed component (`.tmpXXXX` scratch, `.opencode/worktrees`) get no index at either registration site (serve `POST /repos` + CLI `index add`, force override), matching the post-checkout hook's skip; linked worktrees at ordinary paths stay indexable.

- **Pending** — resident C# helper applies Files-rebuild edits in place (project-file changes, errors and timeouts still reload), serve prewarms resident workspaces for the most recently used repos (`CODESEARCH_SCIP_RESIDENT_PREWARM`), and `find_impact` infers `language` or returns `retry_with` entries to copy verbatim.

- **Pending** — scip-csharp helper work bounded: index runs, one-shot find-refs and resident spawns share one process-wide gate (`CSHARP_SCIP_CONCURRENCY`, default 2) and run one at a time per worktree root (worktrees of one repo stay parallel); an evicted resident has exited before its replacement spawns; a Files rebuild invalidates only the affected ref-cache keys.

- **Pending** — leftover worktree shells self-heal: a directory reduced to nothing but its `.codesearch.db` (a removal stopped at the LMDB files the hub held) is unregistered, its shared LMDB envs released and the leftover deleted on the next reconcile pass, instead of locking `scip/data.mdb`/`lock.mdb` until serve restart.

- **Pending** — temp-dir checkouts stop polluting the global repos.json: the post-checkout hook block skips TEMP-rooted checkouts (8.3 short-form matched via cygpath), POST /repos refuses them (force=true escape), and reconcile drops registrations whose temp path is gone.

- **Pending** — warmup age gate: repos unused for more than `CODESEARCH_WARMUP_MAX_AGE_DAYS` (default 5, 0 = off) are not opened by the serve startup warmup — they lazy-open on the first tool call. Bounds the mapped-index working set on machines with many registered repos.

- **Pending** — CI/test SDK discipline: repo-root `global.json` pins the 10.0.4xx SDK band (the runner images ship a .NET 11 SDK whose Razor generator the helper's pinned Roslyn 4.13 cannot drive — it ran without output), the test workspace registers the global.json-resolved SDK explicitly, and the helper's generator driver surfaces internally failing generators as `[INFO]` lines.

- **Pending** — `index rm --forget` tombstones an alias: re-registration via `POST /repos` or `index add` is refused (409, removal date named) until `index add --force` clears the marker; tombstones live in `~/.codesearch/removed_aliases.json`.

- **Pending** — edit-guard gates code files only: docs/markup/config edits in a registered repo pass without a codesearch consultation (the `.md` misfire); other source code incl. `.sql`, `.ipynb` cells and `.razor`/`.cshtml` still requires `find_impact`/`find kind="usages"` per the SCIP split.

- **Pending** — opt-in `load-dynamic` build (`--no-default-features --features load-dynamic`) loads ONNX Runtime from `ORT_DYLIB_PATH` at runtime, so codesearch runs on x86_64 CPUs without AVX2 (the prebuilt ORT dies there with SIGILL); the default build's feature set is unchanged.

- **Pending** — refs-coverage enforced: a `lazy` stamp (full-scope rebuild without references) reads as stale and gets one symbol rebuild, so indexes converge to precomputed references; the hours-long lazy batch-find-refs pre-warm is removed, and project-scoped rebuilds stamp a new `incremental` coverage (fresh, on-demand misses).

- **Pending** — phase-1 warmup orders most-recently-used first (persisted `access_times.json` sidecar) instead of effectively random registry order, so the repos an agent actively uses are warm right after a restart.

- **Pending** — FSW removal waves batched: one metadata load/save, one vector delete and one FTS commit per wave instead of per chunk/per file; directory removals now actually take their tracked children (the absolute-prefix bug).

- **Pending** — refresh batches default to a 4096-chunk cap (was uncapped), bounding per-batch peak memory; oversized single files still insert whole via the map-full resize retry.

- **Pending** — registering a git worktree of a registered main checkout builds the parent index first when unusable, seeding the global embedding cache so the worktree's unchanged chunks are cache hits.

- **Pending** — FSW + branch-refresh re-index batched: one embed/FTS-commit/metadata-save per bounded batch and a single HNSW build per wave, replacing the per-file embed + save + commit + O(repo-size) graph-rebuild path (~3s/file at 41k chunks, minutes under build contention).

- **Pending** — optional OpenAI-compatible remote embeddings: one active strategy, runtime dimensions, provider-aware setup/doctor, cache isolation and failure-safe incremental replacement; switching requires `--force`

- **v1.7.6 (pending)** — serve hub resolves `project` from the client working directory: MCP roots when the client sends them, plus an agent-supplied `cwd` argument on every scopeable tool (remote-HTTP clients never send roots) — worktree-safe scoping; explicit-project mismatch surfaces as a `warnings` entry

- **v1.7.5 (pending)** — FSW text quiet-gate 2s→5s (env `CODESEARCH_FSW_TEXT_QUIET_MS`) + symbol-rebuild coalescing end the per-edit CPU storms; repo status holds "Indexing" 5s after activity; scip-csharp sweeps stale filtered-.sln leftovers

- **v1.7.3 (pending)** — serve self-heals its registry: a repo whose path is gone and unrelocatable is unregistered at startup and on every status refresh, no more manual `codesearch index prune`
- **v1.6.0** — status CPU = whole serve process tree (incl. scip/dotnet children) instead of the serve process alone
- **v1.6.0** — Razor refs mapped to source: helper emits `GetMappedLineSpan()` paths/lines (#line → .razor/.cshtml), SCIP stamp split (`SCIP_INDEX_BUILDER_VERSION`) so symbol rebuilds skip the text re-embed wave
- **v1.6.0** — FTS commit-failure hardening: per-file transient redrive, crash-safe vector rollback, mixed-generation sweep in refresh, stale note on get_chunk
- **v1.6.0** — `.codesearchinclude` whitelist: when present (repo root or `~/.codesearch/`), only matching files are indexed; ignore rules still win, absent list = historical behavior
- **v1.6.0** — MCP tools declare `readOnlyHint` annotations: Claude Code plan mode auto-allows all six tools instead of prompting every call
- **v1.6.0** — force reindex (`n`, `index -f`) rebuilds the SCIP symbol indexes too — shared `finish_force_reindex` tail for HTTP + TUI; `?symbols=true` stays symbol-only, plain reindex stays gate-driven
- **v1.6.0** — Razor searchable: `.razor`/`.cshtml` via text chunking (Html variant); `obj/`, `.g.cs`, `.designer.cs` excluded as generated
- **v1.6.0** — /status + MCP status answer from a background snapshot (never measure inline): always responsive under rebuild waves, with `snapshot_age_secs` + a `load` summary for calling agents (`CODESEARCH_STATUS_REFRESH_SECS`, default 2s)
- **v1.5.31 (pending)** — scip-csharp VS-MSBuild restore fallback: NETSDK1045-class CLI SDK gaps (hollow SDK dir, net10-only-in-VS) retry via vswhere + `MSBuild -t:restore`, and MSBuild registration picks a VS instance when no CLI SDK can target the repo
- **v1.5.31 (pending)** — serve TUI status: `Indexing` only for real text indexing (pure SCIP rebuilds drive the C#/TS columns only); resting repos read `Idle` again
- **v1.5.16 (pending)** — C# restore-pending retries 20×60s → 3 attempts with exponential backoff; restore exhaustion renders as yellow C#⚠ partial on every serve path instead of a red error
- **v1.5.6 (pending)** — scip-csharp demotes MSBuild check advisories + BuildHost shutdown chatter from index warnings
- **v1.5.15 (pending)** — CLI add/reindex refuse to build locally when the serve reports the alias already indexing (409 two-writer case); other delegation failures keep the local fallback
- **v1.5.14 (pending)** — db dir marked hidden on Windows: the Search indexer no longer crawls `.codesearch.db` (structural fix for the scanner race on fresh Tantivy segments)
- **v1.5.13 (pending)** — symbol-index status (ready/stale/degraded/absent) on REST info, both TUIs and every find_impact answer; vanishing-repo fix: transient FTS commit race gets one full-pass retry and failed first builds keep the repo registered
- **v1.5.5** — serve TUI: symbol-index warnings wrap instead of clipping and `c` copies them to the clipboard
- **v1.5.4** — restore gate: CPM-aware restore freshness (Directory.Packages.props etc.), restore-pending exit 75 with host-side bounded retry, previous index stays live during restore, watcher fires full C# rebuild on restore-input changes
- **v1.4.4** — resident C# workspace pool no longer serves stale `find_impact` results after a rebuild: `WorkspacePool::evict` bumps a per-solution generation counter closing a spawn-in-flight race, and `scip_ref_cache` is now cleared unconditionally on both full and incremental rebuilds
- **v1.3.37** — per-index embedding models end-to-end: serve queries, `POST /repos` and CLI index/stats/status honour the model each index records in its `metadata.json`; `serve --model` sets the default for newly created indexes; unrecorded indexes are queried with the built-in model plus a caller-facing warning; mid-rebuild indexes no longer report ready (PR #248)
- **v1.3.23–v1.3.36** — dependency + platform wave: rmcp 3.3, fastembed 6.1 + ort rc.13, tantivy 0.26, axum 0.8, ratatui 0.30 + crossterm 0.29, thiserror 2, notify 8, tree-sitter 0.27, dirs/sha2/scip/sysinfo refresh + dependabot (weekly); clears the open Aikido/RUSTSEC advisories
- **v1.3.19** — `find_impact` ambiguity envelope + `resolved_symbol`; partial-results `warnings`; C# symbol-key uniqueness (index v2.0)
- **v1.3.16** — REST `/find-impact` endpoint
- **v1.3.3** — federation hardening release

Older entries: see `CHANGELOG.md`.

## Plan

`fix/mcp-regex-char-boundary` — serve panic at `core/src/mcp/mod.rs:805`
(`end byte index 21 is not a char boundary; it is inside '§'`).

- [x] Diagnose: `extract_bm25_query_from_regex` and `regex_has_anchorable_token`
  walk `pattern.as_bytes()` (`bytes[i] as char`) and slice `&pattern[start..i]`
  at raw byte indices — multi-byte UTF-8 in a regex query panics or misclassifies.
- [ ] Rewrite both char-based; `regex_has_disjunctive_or` stays byte-based
  (compares ASCII metachars only — safe, commented).
- [ ] Regression tests: multi-byte table cases + call `extract_bm25_query_from_regex`
  in the `pure_literal_helpers_never_panic` proptest (its generators already emit
  full-unicode strings; the panic escaped because extract was never called there).
- [ ] Proof: new tests fail on the old code, pass on the fix; `qc.ps1 -Changed` green.
- [ ] Changelog entry, then drop the branch-local files.
