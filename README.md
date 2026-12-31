# codesearch

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](https://www.rust-lang.org/)
[![MCP server](https://img.shields.io/badge/MCP-server-8a2be2.svg)](https://modelcontextprotocol.io/)
[![GitHub release](https://img.shields.io/github/v/release/flupkede/codesearch?include_prereleases)](https://github.com/flupkede/codesearch/releases)
[![GitHub stars](https://img.shields.io/github/stars/flupkede/codesearch?style=social)](https://github.com/flupkede/codesearch/stargazers)

**Multi-repo semantic code search for AI agents — a Rust MCP server with vector + BM25 hybrid retrieval, symbol navigation, and cross-repository orchestration. Local and offline by default, with optional remote embeddings. No GPU or Docker required.**

codesearch gives AI agents (OpenCode, Claude Code, Cursor, and any MCP client) deep codebase understanding through 5 unified MCP tools. Index once, search semantically across multiple repositories simultaneously.

## Why codesearch?

- **Multi-repo serve mode**: Fan-out queries across repository groups with cross-repo RRF ranking
- **Hybrid retrieval**: Vector embeddings + BM25 full-text search fused with Reciprocal Rank Fusion
- **Symbol navigation**: Jump to definitions, find usages, trace imports and dependents — in the same tool
- **AST-aware chunking**: Tree-sitter parsing for 17 languages — chunks align to functions/classes (and Markdown sections), not arbitrary line ranges
- **Token-efficient**: Returns metadata by default; agents fetch full code only when needed via `get_chunk`
- **Lightweight footprint**: Hundreds of MB on disk, runs on CPU only; local embedding inference works offline after the one-time model download
- **Zero config for single repos**: `codesearch index && codesearch mcp` — done

## How does this compare?

The MCP code-search ecosystem grew rapidly in late 2025 / early 2026 and many projects share the same baseline stack (Rust + tree-sitter + BM25 + embeddings + MCP). codesearch's deliberate focus is:

| Focus area | codesearch | Typical alternative |
|---|---|---|
| Repository scope | Multi-repo serve with cross-repo RRF | Usually single repo at a time |
| Footprint | ~hundreds of MB, CPU-only, no Docker | GB-scale, GPU, Docker, or cloud |
| Enterprise / offline | Offline by default after one-time model download; optional remote embeddings | Often pulls models at first run |
| Symbol navigation | `find` (def/usages/imports/dependents) co-located with semantic search | Often a separate code-graph tool |
| Token cost per call | `compact=true` by default; chunks fetched on demand | Frequently dumps full snippets |

codesearch is intentionally narrower than full code-graph or knowledge-graph tools — it focuses on lightweight, multi-repo, MCP-native search, offline by default.

A named comparison against serena, code-search-mcp, grep wrappers and hosted search — including where they win — lives in [docs/comparison.md](docs/comparison.md).

### Local vs. remote embeddings

| Capability | Local embeddings (default) | Remote embeddings (opt-in) |
|---|---|---|
| Inference | fastembed / ONNX on your CPU | OpenAI-compatible HTTP endpoint |
| Network | Offline after one-time model download | Endpoint required for indexing and semantic search |
| Code privacy | Chunks and queries stay local for inference | Chunks and queries sent to endpoint and downstream backend |

See [Embedding model](#embedding-model) for configuration and reindexing requirements.

## Architecture

```mermaid
graph TB
    Agent[AI Agent / MCP Client] -->|MCP stdio or HTTP| Router{MCP Router}

    Router --> Search[search]
    Router --> Find[find]
    Router --> Explore[explore]
    Router --> GetChunk[get_chunk]
    Router --> FindImpact[find_impact]
    Router --> Status[status]

    Search -->|semantic| Semantic[arroy ANN + Tantivy BM25, RRF fusion]
    Search -->|literal| Literal[Tantivy FTS / regex, chunk scan fallback]
    Find --> SymbolIndex[Symbol index / dependency graph]
    Explore --> TreeSitter[Tree-sitter AST]
    FindImpact --> ScipLMDB[(SCIP symbols, LMDB)] --> CSharpHelper[scip-csharp / scip-typescript]
    Semantic --> LMDB[(LMDB + Tantivy index)]

    subgraph "Serve mode (multi-repo + federation)"
        ServeRouter[HTTP router] --> Repos[Repo A · B · N]
        ServeRouter -->|"@peer fan-out · TLS"| CloudPeer["Cloud serve peer, results merged via RRF"]
    end
    Router -->|client mode| ServeRouter
```

### Repository layout

The codebase is a Cargo workspace:

| Crate | Path | Contents |
|---|---|---|
| `codesearch` | `src/` | CLI binary + commands, LMDB storage backend, serve orchestration (axum REST, TUI, file watching), index lifecycle |
| `codesearch-core` | `core/` | Shared library: chunking, embeddings, retrieval (vector/BM25/RRF/rerank), SCIP symbols, federation, db-discovery, MCP protocol |
| `codesearch-server` | `server/` | Placeholder for the upcoming standalone HTTP serve binary (GH #384) |

The CLI re-exports the moved core modules under their historical `codesearch::` paths, so
`use codesearch::chunker::Chunk;` and friends keep working.

## Quick Start

### Install

One line — the installer asks for an install path on first use and updates an existing install in place (stopping a running serve from that directory first):

**Windows (PowerShell):**

```powershell
irm https://github.com/flupkede/codesearch/releases/latest/download/install.ps1 -OutFile install.ps1; .\install.ps1
```

**Linux / macOS (bash):**

```bash
curl -fsSLO https://github.com/flupkede/codesearch/releases/latest/download/install.sh && bash install.sh && rm install.sh
```

(The download-then-run form matters: piping straight into `bash` shares stdin with the script, which breaks the first-install path prompt.)

Downloads the `-with-csharp` build by default (codesearch + `scip-csharp`, self-contained); add `-NoCSharp` / `--no-csharp` for the base build. Archives carry a `.sha256` sidecar and the installer verifies it when present. `--destination <path>` / `-Destination <path>` skips the prompt.

<details>
<summary>Manual install — download pre-built binaries from <a href="https://github.com/flupkede/codesearch/releases">Releases</a></summary>

| Platform | Download |
|----------|----------|
| Windows x86_64 | `codesearch-windows-x86_64.zip` |
| Windows x86_64 + C# | `codesearch-windows-x86_64-with-csharp.zip` |
| Linux x86_64 | `codesearch-linux-x86_64.tar.gz` |
| Linux x86_64 + C# | `codesearch-linux-x86_64-with-csharp.tar.gz` |
| macOS ARM64 | `codesearch-macos-arm64.tar.gz` |
| macOS ARM64 + C# | `codesearch-macos-arm64-with-csharp.tar.gz` |

Unzip, put `codesearch(.exe)` on your `PATH`; for the C# builds keep `scip-csharp(.exe)` next to it.

</details>

Or build from source:

```bash
git clone https://github.com/flupkede/codesearch.git
cd codesearch
cargo build --release
```

#### CPUs without AVX2

The default build links the prebuilt ONNX Runtime that the `ort` crate downloads at build time. On x86_64 those binaries require AVX2, so on older CPUs (for example Sandy Bridge / Ivy Bridge Xeons) codesearch stops with an error naming the fix before it ever embeds — the prebuilt binaries would crash with `SIGILL` (illegal instruction) at first use. Microsoft's official ONNX Runtime releases pick their CPU code paths at runtime and run on these CPUs. Build with the `load-dynamic` feature to load such a release at runtime:

```bash
cargo build --release --no-default-features --features load-dynamic

# ONNX Runtime 1.31.x or newer (the API version this build targets)
curl -fsSLO https://github.com/microsoft/onnxruntime/releases/download/v1.31.0/onnxruntime-linux-x64-1.31.0.tgz
tar xzf onnxruntime-linux-x64-1.31.0.tgz
export ORT_DYLIB_PATH="$PWD/onnxruntime-linux-x64-1.31.0/lib/libonnxruntime.so"
```

`ORT_DYLIB_PATH` points at the ONNX Runtime shared library; a relative path is tried against the codesearch binary's directory first. When it is unset, `libonnxruntime.so` (`libonnxruntime.dylib`, `onnxruntime.dll`) is looked up on the system library search path. A missing library, or one older than 1.31, makes codesearch exit with an error that names the path it tried.

### Index a repository

```bash
# Register and index the current repo (adds to ~/.codesearch/repos.json)
codesearch index add

# Register and index a repo from outside the repo folder
codesearch index add /path/to/my-project

# Incremental update (only changed files)
codesearch index /path/to/my-project

# Full rebuild
codesearch index /path/to/my-project --force

# Live indexing progress for a registered repo (from the running serve)
codesearch index status my-project
```

`codesearch index add` is intended to be run from inside the repo you want to register — pass the path explicitly if launched from elsewhere. First-time indexing takes 2–5 minutes; subsequent runs are incremental (10–30s) and branch switches re-index automatically. Use `codesearch index list/rm/prune` to manage registrations (see [Serve Mode](#serve-mode-multi-repo)). `codesearch index status <alias>` shows live progress (phase, files X/Y with %, embedded chunks) from the running serve, or on-disk totals plus the lock state when it is down.

### Start the serve hub

```bash
codesearch serve          # TUI dashboard on 127.0.0.1:39725 (--no-tui for headless)
codesearch serve stop     # graceful stop of the running serve (the TUI `q` path)
```

`serve stop` finds the running instance via `~/.codesearch/serve_url` (or
`--port`), asks `POST /shutdown` and waits until the listener is gone; when
nothing is running it succeeds without error. Like the other management
commands it sends `CODESEARCH_SERVE_API_KEY` when the environment carries
one — a keyed serve rejects the shutdown without it.

This is the step that makes codesearch the default for everything beyond one repo: one process holds every registered repo, answers cross-repo group queries, and is what the agent guards resolve against. Agent config stays the same either way — `codesearch mcp` (`auto` mode) connects to this hub whenever it is running. See [Serve Mode (Multi-Repo)](#serve-mode-multi-repo) for registration, groups, worktrees and the TUI.

### Embedding model

The default quantized MiniLM model favors startup speed and a small download. For
multilingual text and notes, EmbeddingGemma 300M is available as a quantized ONNX
model with retrieval-specific query and document prompts:

```bash
codesearch --model embeddinggemma-q4 index /path/to/notes --force
```

Changing models requires a full reindex because embedding dimensions and vector
spaces are model-specific. Keep the same model selected for later indexing runs.
Search rejects a `--model` value that differs from the indexed model and points
to the required `--force` rebuild instead of mixing incompatible vector spaces.

By default, **fastembed** keeps all embedding inference local and offline (after
its one-time model download). Optional OpenAI-compatible HTTP embeddings use
**one active strategy** for the entire process/install, not per-repository
endpoints. No remote service is contacted unless explicitly configured.

For example, run a LiteLLM proxy with a Bedrock embedding deployment:

```yaml
# LiteLLM proxy config.yaml (AWS credentials belong to the proxy, not codesearch)
model_list:
  - model_name: bedrock-embed
    litellm_params:
      model: bedrock/amazon.titan-embed-text-v2:0
      aws_region_name: us-east-1
```

```bash
# Start your separately installed proxy with the configuration above:
# litellm --config config.yaml --port 4000
export CODESEARCH_EMBED_PROVIDER=openai
export CODESEARCH_EMBED_BASE_URL=http://127.0.0.1:4000/v1
# Optional for authenticated proxies; never pass a key as a command-line flag.
export CODESEARCH_EMBED_API_KEY='your-proxy-key'
codesearch --model bedrock-embed setup
codesearch --model bedrock-embed index /path/to/project --force
codesearch serve
```

The base URL must include the API prefix (for example `/v1`); codesearch appends
`/embeddings`. Credentials in URLs are rejected. `setup` probes the endpoint and
persists only nonsecret defaults; it downloads no local model. `doctor` validates
the active provider and probes remote inference. The key is read only from
`CODESEARCH_EMBED_API_KEY` and may be omitted for unauthenticated servers.
**Privacy:** remote mode sends source chunks and queries to the configured
endpoint and any backend it forwards to. Choose services appropriate for your
code's confidentiality requirements.

Changing provider, remote model, dimensions, prefixes or input limit requires
**`--force` reindexing every affected repository**. Incompatible indexes fail
clearly rather than silently mixing vector spaces. Keep the active remote
configuration available on subsequent runs. To return to local inference, set
`CODESEARCH_EMBED_PROVIDER=fastembed` and rebuild with `--force`.
Remote requests use bounded batches, concurrency, deadlines and retries for
429/5xx responses. Remote vectors are L2-normalized; local inputs and vectors
are unchanged. Oversized remote inputs are truncated at a UTF-8 boundary (not
skipped), so every successfully indexed file remains complete in text search.

In **local fastembed serve** mode the model is resolved **per repository**, from each index's own
metadata, not from a hub-wide setting: a hub may hold indexes built with
different models, and every query is embedded with the model of the repo it
targets (mixed-model groups are fine). `codesearch serve --model <name>` sets a
**default for newly created indexes**: a repo added without an explicit model
(e.g. `codesearch index add` with no `--model`, delegated to serve) is indexed
with it, and it is reported in `GET /status` as `default_model`. It never
overrides an index that already records its own model — to change an existing
repo's model, re-index that repo
(`codesearch --model <name> index <path> --force`) and restart serve. A repo
whose `metadata.json` records no model (a legacy index built before the
recording contract) is queried with the built-in 384-dim default rather than the
serve default, and the search response carries a warning naming the assumed model
and the re-index command.

### GPU embedding (DirectML, Windows only)

Local ONNX embedding inference runs on the DirectML execution provider
(Windows, any DX12 adapter) by default, with CPU fallback when the provider
is unavailable; set `CODESEARCH_DEVICE=cpu` to opt out (`gpu` warns instead
of falling back silently when the build has no GPU provider). No extra file
is needed on an up-to-date Windows: the loader finds the inbox `DirectML.dll`
that Windows 10 1903+ ships in `System32`. Only when that is missing or too
old, drop a newer `DirectML.dll` (from the [Microsoft.AI.DirectML](https://www.nuget.org/packages/Microsoft.AI.DirectML/)
NuGet package) next to the binary — a `PATH`-only copy is deliberately not
probed, so it does not enable the GPU flag.

On GPU the mini-batch is bounded twice: statically at 128, and dynamically by
the batch's longest text (`batch ≤ 64 × (512/est_tokens)²`, ~4 chars per
token). DirectML collapses when a batch's fp32 attention footprint
(batch × seq²) exceeds free VRAM: D3D12 falls back to system-memory heaps and
executes over PCIe. Measured on a hybrid laptop: 128 × seq 512 took 31.9 s
per batch on GPU vs 6.5 s on CPU, while 32 × seq 512 ran 3.4 s vs 13.4 s —
below the VRAM limit the GPU is ~4x faster per chunk with near-zero CPU.
With the guard, back-to-back index runs of 10,562 chunks measured a
consistent 11-18% less CPU time (218-235 vs 263-267 CPU-s — the offload
goal); wall time stayed within run-to-run noise on a machine in active use.
DirectML's default selection is driver-dependent on hybrids — it takes
whatever adapter the driver prefers, which is the discrete one on some
machines and the integrated one on others. On our measured hybrid laptop
the integrated device outperformed forcing the discrete adapter, which
pays PCIe for every spill plus wake-up and session compile. If the default
lands on the wrong adapter for your machine, pin it with
`CODESEARCH_DIRECTML_DEVICE` — either a DXGI index or (preferred) a
case-insensitive adapter-name substring like `intel` or `nvidia`, matched
against the DXGI adapter descriptions. DXGI enumeration order is
boot- and driver-dependent, so an index pin can silently move to another
physical GPU after a reboot; a name pin cannot. The serve log names the
resolved adapter for every mode ("driver default selection" /
"'intel' matched DXGI device 0 (Intel(R) UHD Graphics 770)" /
"pinned to DXGI device N (description)"), so a moved pin is visible in the
log; Task Manager's GPU numbering is performance-sorted, not DXGI order. An explicit `CODESEARCH_BATCH_SIZE` still
wins over the static cap; the longest-text guard always applies.

## MCP Configuration

codesearch connects to AI agents via MCP. Two modes:

| Mode | How | Best for |
|------|-----|----------|
| **Serve (HTTP)** | `codesearch serve` — multi-repo, TUI dashboard, lazy FSW | Everything else — the default |
| **Local (stdio)** | `codesearch mcp` — single repo, auto-index + file watching | Exactly one repo, one agent session |

**Rule of thumb: serve is the default; local stdio fits exactly one agent session in one repo — no worktrees.** Each local-stdio instance is a separate process with its own embedding-model load and its own index — a second session, a second repo, or a git worktree means a second model in RAM, no cross-repo search at all, and two stdio processes on the same repo fight over the LMDB write lock (the loser opens read-only). One serve process shares a single loaded model across every repo and worktree, answers group queries with cross-repo RRF (including groups spanning the worktrees of one base repo), seeds new worktree indexes from the parent's embedding cache, and is what the OpenCode plugin guards and the Claude Code guard hooks resolve against — without it, that enforcement layer stays inactive. The `mcp` command defaults to `auto`: it connects to serve when it is running and falls back to local stdio only when it is not, so the same agent config works either way.

### Serve / Multi-Repo

Start the server first, then connect your agent. The server manages all registered repos with a TUI dashboard, lazy filesystem watchers, and idle eviction.

```bash
# Start the server (default port 39725)
codesearch serve
```

**OpenCode 2** — connect via HTTP:

```json
{
  "mcp": {
    "codesearch": {
      "type": "remote",
      "url": "http://127.0.0.1:39725/mcp",
      "enabled": true
    }
  }
}
```

**Claude Code / Claude Desktop** — force serve connection via `--mode client`:

```json
{
  "mcpServers": {
    "codesearch": {
      "command": "codesearch",
      "args": ["mcp", "--mode", "client"]
    }
  }
}
```

> **Note:** In multi-repo mode, agents must specify `project` or `group` in tool calls. `status` always works without scope. `get_chunk` auto-routes when the chunk_id is unique across repos; if ambiguous, it returns candidates and requires `project`.

### Local / Single Repo

The agent spawns `codesearch mcp` as a subprocess. It auto-detects the nearest index and starts a file watcher. Fine for exactly one repo — for anything beyond that, see the rule of thumb above: run `serve` and every client below connects to it via `auto` mode anyway.

**OpenCode 2** — `~/.config/opencode/opencode.json` (or `opencode.jsonc`; project-level `.opencode/opencode.json`):

```json
{
  "mcp": {
    "codesearch": {
      "type": "local",
      "command": ["codesearch", "mcp"],
      "enabled": true
    }
  }
}
```

For structural enforcement (grep/glob guards, scope-aware guidance) install the plugin too: `codesearch hooks opencode install` — see [Agent Guidance](#agent-guidance-making-agents-use-codesearch-not-grep).

**Claude Code / Claude Desktop** — `~/.config/claude-code/config.json` or `claude_desktop_config.json` (identical schema):

```json
{
  "mcpServers": {
    "codesearch": {
      "command": "codesearch",
      "args": ["mcp"]
    }
  }
}
```

### Agent Guidance (making agents use codesearch, not grep)

codesearch publishes **instructions** to every MCP client on connect (via the `initialize` handshake) — *when* to reach for codesearch vs grep/glob, *which* tool to pick, and the serve-mode caveats. Most clients (OpenCode, Cursor) surface these automatically.

If your agent skips codesearch and falls back to grep/glob too often, paste this quickstart into its rules (`AGENTS.md` for Claude Code/OpenCode, `.cursorrules` for Cursor):

> Prefer codesearch for semantic, cross-file, or symbol-oriented lookup ("where is X implemented", "find usages of Y", "how does Z flow"). Use plain grep/glob for a single known file, trivial one-line edits, or exact literal searches. In remote-serve mode, returned paths are from the **server's** filesystem — read content via `get_chunk` rather than opening paths locally, and unindexed dirs (`.venv`, `node_modules`, `build/`) simply return nothing.

OpenCode 2: install the plugin — `codesearch hooks opencode install` (user scope, applies across all projects) — and it injects this guidance with the resolved project scope automatically. Claude Code reads a project-level `AGENTS.md`, so add it per-project (or symlink a shared one).

**Claude Code specifically** tends to ignore this advice more than other clients — its MCP tool schemas are deferred (an extra `ToolSearch` call is needed before codesearch tools are even callable), while Grep/Glob are always fully loaded and zero-friction, and spawned subagents don't inherit `AGENTS.md` or the MCP `initialize` instructions at all.

To make the preference **structural** instead of advisory, this repo ships five Claude Code hooks (four `PreToolUse` guards plus one `PostToolUse` companion):

- **`grep-guard`** — on `Grep`. Blocks a grep against an in-repo path when codesearch covers that repo, with a message telling the model how to load and call codesearch instead. Availability is detected via the repo's registration with the serve hub (`~/.codesearch/repos.json`, honoring the `CODESEARCH_REPOS_CONFIG` / `CODESEARCH_HOME` overrides) or `CODESEARCH_SERVER` for remote-serve setups — **not** by checking for a running process (the hub runs almost constantly) and **not** via a stale local `.codesearch.db`. Grep is auto-allowed **only when the hub is genuinely down**, established by a live probe of the unauthenticated `/healthz` endpoint; only a connection-level failure counts as down. A low-confidence or empty codesearch result is a *successful* call meaning "reformulate the query", so it does **not** open the escape hatch — the deny message steers to `find`/`explore`/a single clean term instead. Greps outside any registered repo are never blocked, and the hook fails open (never traps the model).
- **`edit-guard`** — on `Edit`/`Write`/`MultiEdit`. Blocks an edit to a code file in a codesearch-registered repo until codesearch was consulted for that exact path within the last 5 minutes — `find_impact` for SCIP-backed languages (`.cs .ts .tsx .mts .cts`), `find(kind="usages")` for other source code; docs, markup and config files (`.md`, `.json`, ...) are never gated, a usages lookup answers nothing there — making the caller-aware-editing protocol structural. Its companion **`edit-guard-post`** (`PostToolUse`) records the markers on every `find_impact` call and every `find(kind="usages")`; any outcome counts ("no results" included), so the guard can never wedge. Unregistered repos, non-git paths and hook failures fail open.
- **`subagent-preamble`** — on `Agent` (the subagent-spawn tool). Prepends a short codesearch preamble to every subagent prompt, since subagents otherwise don't inherit `AGENTS.md` or MCP instructions at all — including the edit-guard protocol above.
- **`web-guard`** — on `WebSearch`/`WebFetch`. When you have remote documentation projects mounted (`codesearch remote mount`, e.g. `cloud/inriver`, `cloud/example-dam`), it blocks the first web call with guidance to search those indexed mounts first — often more precise and current than the open web. Same 5-minute retry-escape; when no mounts are configured it does nothing.

Install (idempotent — user scope applies to every project; `--project` is this repo only):

```bash
codesearch hooks claude install            # preferred — self-contained, all platforms
codesearch hooks claude install --project  # project scope (./.claude)
```

The native command merges the registrations into `settings.json` — the guards are the binary's own subcommands, no source tree or copied files needed.

**OpenCode 2** gets the same structural treatment through the [OpenCode plugin](integrations/opencode/README.md) (OpenCode 2 only): it resolves the session directory to an indexed project, injects scope-aware guidance once per session, rescues empty greps with index hits, optionally prunes or blocks `grep`/`glob`, keeps the serve hub healthy (with optional auto-start), and adds `/codesearch*` commands, a `codesearch_scope` tool, a skill and compaction assistance. Install (idempotent — user scope applies to every project; `--project` is this repo only):

```bash
codesearch hooks opencode install             # user scope (~/.config/opencode/plugins)
codesearch hooks opencode install --project   # project scope (./.opencode/plugins)
```

The plugin is embedded in the binary — no source checkout needed, a rerun overwrites it with the binary's own copy. A user-scope install also writes the plugin's settings file (`~/.config/opencode/codesearch.json`, guards pinned to the enforced `prune` default) when it does not exist yet; deleting it falls back to the plugin's built-in defaults.

## MCP Tools Reference

### `search` — Code Search

| Parameter | Type | Description |
|-----------|------|-------------|
| `query` | string | Natural language, code snippet, regex, or exact term |
| `mode` | `"semantic"` \| `"literal"` | Search backend (default: semantic) |
| `filter_path` | string | Path prefix filter (semantic mode) |
| `file_glob` | string | Glob filter (literal mode), e.g. `"src/**/*.rs"` |
| `language` | string | Language filter (literal mode) |
| `regex` | bool | Treat query as regex (literal mode) |
| `phrase` | bool | Exact phrase match (literal mode) |
| `compact` | bool | Metadata only, no code (default: true) |
| `limit` | int | Max results (default: 10 semantic, 20 literal) |
| `project` | string | Target specific repo (multi-repo) |
| `group` | string | Search across repo group (multi-repo) |

> **`filter_path` semantics by routing mode:**
> - **Local** project (stdio, or `project=<local-alias>`/local group on a `serve` hub): `filter_path`
>   is a **repo-relative** prefix (e.g. `src`, `docs/api`) — matched against the routed project's own
>   root, not the `<alias>/…` prefix shown in results.
> - **Federated / mounted** project (`project=<peer>/<alias>` or an `@peer` group fan-out): `filter_path`
>   is matched **client-side on the namespaced result path** (`<peer>/<alias>/…`) — i.e. exactly the
>   path you see in the results — because the peer only matches its own un-namespaced store paths. The
>   hub over-fetches from the peer and post-filters.
>
> Both modes now work without any client-side workaround; earlier releases dropped every hit when
> `filter_path` was combined with a serve-routed or federated project.

**Semantic mode** combines vector similarity (fastembed) + BM25 lexical scoring + exact identifier boosting, fused with RRF. Best for conceptual queries and mixed natural-language + symbol searches.

**Literal mode** uses Tantivy FTS. Use `regex=true` for patterns with punctuation (`foo::bar`, `Vec<T>`). Use `phrase=true` for multi-word exact matches.

### `find` — Symbol Navigation

| Parameter | Type | Description |
|-----------|------|-------------|
| `symbol` | string | Symbol name or file path (for imports) |
| `kind` | `"definition"` \| `"usages"` \| `"imports"` \| `"dependents"` | Navigation type |
| `definition_kind` | string | Filter: Function, Class, Method, Struct, Trait, Enum, Interface |
| `project` / `group` | string | Multi-repo routing |

### `explore` — File Exploration

| Parameter | Type | Description |
|-----------|------|-------------|
| `target` | string | File path (outline) or chunk_id (similar) |
| `kind` | `"outline"` \| `"similar"` | Exploration type |
| `limit` | int | Max results for similar mode |
| `project` / `group` | string | Multi-repo routing |

**Outline** returns all top-level symbols in a file (kind, signature, line range).
**Similar** finds semantically related chunks to a given chunk_id.

### `get_chunk` — Read Code

| Parameter | Type | Description |
|-----------|------|-------------|
| `chunk_id` | int | Chunk ID from search/explore results |
| `context_lines` | int | Extra lines before/after (0-20, default: 0) |
| `project` | string | Disambiguate if chunk_id exists in multiple repos |

In multi-repo mode: auto-routes when chunk_id is unique; returns candidates list when ambiguous.

### `find_impact` — Symbol Reference Impact

Find all call-sites and references to a symbol with file/line precision — the recommended tool for "who calls X?" / "what breaks if I rename X?". Powered by per-language SCIP semantic analysis; precision backends ship per language: **C#** (bundled `scip-csharp` helper), **TypeScript** (via `npx scip-typescript`, resolved on the host on demand — no bundle shipped), **Rust** (`rust-analyzer scip`) and **Python** (`scip-python`). C#/TS indexes refresh automatically (watcher-driven); Rust/Python are on-demand only — their indexes build via `refresh_symbol_index` (below) or an explicit reindex, because a full helper run costs tens of seconds to minutes. When no backend is available for a language, `find_impact` reports it — fall back to `find kind="usages"` (lexical) only then.

| Parameter | Type | Description |
|-----------|------|-------------|
| `symbol_name` | string | Symbol name (e.g. `"FieldDefinition.Validate"`) |
| `file` | string | File path for position-based lookup |
| `line` | int | Line number for position-based lookup |
| `symbol_key` | string | Exact canonical SCIP key, e.g. one listed by an ambiguous answer; mutually exclusive with `symbol_name` and `file`+`line` |
| `language` | string | Optional; inferred when omitted (see below) |
| `project` / `group` | string | Multi-repo routing |

Returns a list of references with `file`, `start_line`, `end_line`, and `kind` (e.g. `"call"`, `"definition"`). Exposes `index_age_seconds` so agents can reason about staleness.

**Language inference.** `language` is rarely needed:

- An explicit `language` wins; if it contradicts a `symbol_key`'s scheme the call is refused with a message naming both.
- A `symbol_key` selects its owning indexer (scheme `csharp` or `scip-typescript`).
- A `file`+`line` lookup uses the file extension.
- A `symbol_name` is resolved by each applicable installed indexer; a single match decides.

A call that stays undecided returns a `retry_with` array: one entry per candidate language, each holding your original arguments plus `"language"`. Copy one entry verbatim as the next call.

> **Note:** SCIP precision needs a per-language helper on the host: C# via the `-with-csharp` release variant (or a separately installed `scip-csharp`); TypeScript via `npx` (fetches `scip-typescript` on first use); Rust via `rust-analyzer` (ships with the analyzer itself); Python via `npm install -g @sourcegraph/scip-python`. Without a backend for a language, `find_impact` returns a clear message; use `find kind="usages"` as the lexical fallback. See [C# Semantic Search](#c-semantic-search).

> **Refresh model per language.** C# and TypeScript rebuild automatically (watcher debounces; C# incremental per project, TypeScript full). Rust and Python are on-demand only: their batch helpers re-index the whole repo (measured: Python ~20 s for 47 files, Rust ~6 min for 250 files, 30 min and counting at zed scale), so `find_impact` answers from the stored index and flags `index_stale` when HEAD has moved; `refresh_symbol_index` brings them current. Between refreshes an optional resident rust-analyzer keeps working-tree edits current (`CODESEARCH_SCIP_RUST_RESIDENT`, default on). Its first load of a workspace takes minutes on a cold cargo target dir and never blocks a query: the bounded wait falls back to the stored index. Rust answers carry `"resident": "live" | "not_loaded" | "unavailable" | "disabled"` — the resident's part in the answer. With `live` the answer merged the resident's view of the current working tree, so `index_stale` alone does not require a refresh.

> **Precision limit (all backends).** A SCIP index records what the language's own analyzer can prove. References through untyped or dynamic code — duck typing, `getattr`/`setattr`, monkeypatching, reflection, string-based dispatch — are incomplete by nature. An empty result therefore never means "no callers": it means "no provable callers in the current index". Treat zero references on a symbol you suspect is used as UNKNOWN, and cross-check with `find kind="usages"` before declaring code dead.

**TypeScript dependency auto-install.** `scip-typescript` drives `tsc`, so a repo without installed dependencies can never build a symbol index. When a TS rebuild starts and `node_modules` is missing or older than the lockfile, the adapter runs the lockfile-matched install itself: `bun install --frozen-lockfile` (`bun.lock`/`bun.lockb`), `pnpm install --frozen-lockfile` (`pnpm-lock.yaml`), `npm ci` (`package-lock.json`). One attempt per rebuild — no retry loop; a failure leaves the previous index in place and surfaces as an index warning (`install-pending` while the install runs), never a hard error. Repos without a recognized lockfile are never auto-installed. Postinstall scripts run (no `--ignore-scripts`): esbuild-class packages need them to place their native binary, and without it `tsc` cannot run — treat the committed lockfile as the supply-chain boundary.

**Selective TypeScript indexing.** A repo-root `tsconfig.scip.json` (machine-local; keep it out of version control in your own repos) overrides the root `tsconfig.json` for the SCIP run. `tsc` follows imports, so a narrow `include` still pulls the transitive closure of what you point it at.

On a running `codesearch serve` the same lookup is available over plain REST — `POST /find-impact` with the identical request body, no MCP session required (same auth class as the other read-only REST endpoints).

### `refresh_symbol_index` — Bring Symbol Indexes Up To Date

Refresh one or every applicable language's symbol index of a project to its current git HEAD, blocking until done or a caller-given timeout. This is the explicit entry point for the on-demand backends (Rust, Python): their indexes never refresh automatically, so an agent that just pulled or switched branches calls this before trusting `find_impact` answers. C# and TypeScript ride the same call — the freshness check makes them a no-op unless a real refresh is due.

| Parameter | Type | Description |
|-----------|------|-------------|
| `language` | string | Optional; one language, or all applicable ones when omitted |
| `timeout_secs` | int | Per-language wait budget; default 900, `0` waits indefinitely (`CODESEARCH_SYMBOL_REFRESH_TIMEOUT_SECS` overrides the default) |
| `project` / `group` | string | Multi-repo routing |

Each language answers with a typed outcome: `fresh` (stored sha == HEAD — no helper ran; a set degraded-restore record is the exception: the index is then rebuilt even at the same HEAD), `rebuilt` (with the indexed HEAD sha, duration and any index warnings), `timed_out` (the rebuild keeps running in the background; a retry reports `busy` until the slot frees), `busy`, `failed`, `helper_missing` (with an install hint) or `not_applicable`. The answer is honest about partial work: a pass that finished but did not bring the index to HEAD reports `failed`, never `rebuilt` — and so does a pass that failed outright.

### `status` — Index Info

| Parameter | Type | Description |
|-----------|------|-------------|
| `kind` | `"index"` \| `"projects"` | What to query |
| `project` / `group` | string | Multi-repo routing |

## Serve Mode (Multi-Repo)

For working across multiple repositories simultaneously:

```bash
codesearch serve
```

This starts a background HTTP server with:
- **TUI dashboard** (ratatui) showing repo status, CPU usage, active sessions
- **Lazy filesystem watchers** — activated on first query per repo
- **Idle eviction** (30min) — unused repos are unloaded from memory
- **Session tracking** via MCP keep-alive

### TUI Keyboard Shortcuts

| Key | Action |
|-----|--------|
| `↑` / `↓` | Navigate repo list |
| `i` | Show info overlay (chunks, files, model, DB size; live indexing progress while a pass runs) |
| `d` | Run doctor diagnostics on selected repo |
| `n` | Force reindex selected repo |
| `c` | Compact selected repo's LMDB index (frees dead pages; see `codesearch index compact`) |
| `r` | Remove selected repo (with confirmation dialog) |
| `l` | Reload repos config from disk |
| `q` | Quit serve |

### Repository Registration

Repos are registered via `codesearch index add`:

```bash
# Register a repo (creates index + adds to ~/.codesearch/repos.json)
codesearch index add /path/to/my-project

# Remove a repo
codesearch index rm /path/to/my-project

# Free LMDB dead pages (VACUUM): rewrite data.mdb live-pages-only.
# The idle reaper does this automatically for active repos every
# CODESEARCH_COMPACT_INTERVAL_DAYS (default 5), after they go idle.
codesearch index compact my-project

# Remove AND tombstone the alias: re-registration via `index add` is
# refused until explicitly cleared with `index add --force`
codesearch index rm custom --forget

# List registered repos
codesearch index list

# Clean up stale entries (relocates moved repos, drops the rest;
# serve also does this itself at startup and on every status refresh)
codesearch index prune
```

A tombstoned alias (written to `~/.codesearch/removed_aliases.json`) stays
removed even when something tries to re-add it — the registration attempt is
refused with the removal date named, and `index add --force` clears the marker.

Serve reads `~/.codesearch/repos.json` on startup and manages all registered repos.

#### Moved, renamed or deleted repositories

If you rename or move a registered folder, serve does **not** crash. On startup
it tries to **relocate** each missing repo automatically: it captures every
repo's git remote (`remote.origin.url`) at registration, and on a missing path
it scans nearby folders (bounded depth, override with
`CODESEARCH_RELOCATE_MAX_DEPTH`, default `3`) for a git checkout with the same
remote. A single unambiguous match is rewritten into `repos.json`; otherwise the
entry is logged and skipped (never indexed against a dead path).

When a path is unrecoverable, serve now **unregisters it by itself** — at
startup, and again on every background status refresh — so a deleted repo or
worktree stops showing up as a `not indexed` ghost on its own (worktree deletion
fires no git hook, and `rm -rf` bypasses every observer, so serve reconciles
its own registry instead). `codesearch index prune` stays available as the
manual trigger for the same sweep, e.g. while serve is not running.

A hand-edited `repos.json` is also tolerated: empty entries, orphaned metadata,
and group references to unknown repos are cleaned up on load rather than
crashing.

### Groups

Groups let you search across related repositories:

```bash
codesearch groups add my-group --aliases repo1 repo2 repo3
codesearch groups list
```

Then in MCP tools: `group="my-group"` fans out the query to all repos in the group.

#### The `all` group

The name `all` is a **reserved virtual group** that always resolves to *every* registered repository — no setup required:

```
group="all"   # fans out to all repos, equivalent to listing every alias
```

- It is **not stored** in `repos.json` and always reflects the current set of registered repos (register or remove a repo and `all` updates automatically).
- It appears in `codesearch groups list` (marked `virtual`) and in the `scope_required` error's `available_groups`, so agents discover it without extra setup.
- It is **not the default** — when no `project`/`group` is specified in multi-repo mode, codesearch still returns `scope_required` (safe-by-default). Use `group="all"` explicitly when you want to search everywhere.
- `codesearch groups add all` and `codesearch groups remove all` are **rejected** — the name is reserved.

### Git Worktree Auto-Index

When using `git worktree add` to create parallel working directories, codesearch can auto-register new worktrees via a `post-checkout` git hook.

**Setup** (run inside any repo you want worktree auto-indexing for):

```bash
codesearch hooks git install
```

This installs a `post-checkout` hook that POSTs the worktree path to the running serve instance whenever a new worktree is checked out. The hook reads the serve URL from `~/.codesearch/serve_url` (`$CODESEARCH_HOME/serve_url` when the global root is relocated; automatically managed by `codesearch serve`).

The install target is resolved with `git rev-parse --git-path hooks`, so it honours `core.hooksPath` (and, inside a linked worktree, the shared common-dir hooks) rather than assuming `.git/hooks/`. An existing `post-checkout` is not overwritten — codesearch's logic is chained in as a marker-delimited block.

**How it works:**
1. `codesearch serve` writes its URL to `~/.codesearch/serve_url` (`$CODESEARCH_HOME/serve_url` when relocated) on startup (deletes on shutdown)
2. The `post-checkout` hook reads that file and POSTs the working directory to `POST /repos`
3. Serve registers the worktree path and begins indexing (deduped — won't re-register existing paths)
4. A lost POST self-heals: the hook is fire-and-forget, so a `git worktree add` during a serve restart window registers nothing. Every 60 s serve's worktree-discovery pass lists the worktrees of each registered repo and registers the roots no alias covers. To keep a worktree out on purpose, `codesearch index rm --forget` it — a plain `index rm` returns on the next pass, exactly as it would on that worktree's next checkout.

### Claude Code Guard Hooks

`codesearch hooks claude install` (`--project` for repo scope) installs the four `PreToolUse` guard hooks that steer agents to codesearch before `Grep`/`WebSearch`/`WebFetch`/`Edit`/`Write`/`MultiEdit`, plus the `PostToolUse` marker hook (`edit-guard-post`) that records the consultations `edit-guard` requires. See [Agent Guidance](#agent-guidance-making-agents-use-codesearch-not-grep) above for what each guard does.

### MCP Connection Modes

The `codesearch mcp` command supports three modes:

| Mode | Behavior |
|------|----------|
| `auto` (default) | Connects to serve if running, otherwise local stdio |
| `client` | Always connects to serve, fails if not running |
| `local` | Always uses local DB (classic single-repo stdio) |

```bash
codesearch mcp --mode client  # force serve connection
```

The serve endpoint is available at `/mcp` (Streamable HTTP transport).

### Federation (remote peers)

codesearch can fan-out read queries (`search`, `get_chunk`) to **remote peers** — other `codesearch serve` instances (e.g. a cloud-hosted docs/KB peer) — and merge results with local indexes via RRF. This lets a team share one knowledge base while each dev keeps code search local.

**Manage peer entries** (pure local config — does not call the remote):

```bash
codesearch remote add cloud \
  --url https://codesearch-serve.<env>.<region>.azurecontainerapps.io \
  --api-key-env API_KEY --timeout-secs 90   # secret read from the env var at request time
# (--api-key <key> stores the key in repos.json instead; the two flags are mutually exclusive)
codesearch remote list          # show configured peers
codesearch remote rm cloud      # remove a peer entry
```

A group then references a peer via `@`-prefix (`"groups": { "docs": ["@cloud"] }`), and `group="docs"` fans the query out over TLS. Remote misses never hard-fail — they degrade to local-only results with a `warnings` field.

**Manage indexes ON a peer** — the same `index` verbs, scoped with `--remote <peer>`:

```bash
# list the repos living on the cloud peer
codesearch index list --remote cloud

# register a path on the peer's filesystem (NOT your local FS)
codesearch index add /data/docs/vendor-docs --remote cloud

# remove a repo by its alias on the peer (NOT a local path)
codesearch index rm inriver --remote cloud

# trigger a background reindex of one repo on the peer
codesearch index reindex inriver --remote cloud          # incremental
codesearch index reindex inriver --remote cloud --force  # force full
```

- `--remote` resolves `<peer>` against the peers you configured with `codesearch remote add`. An unknown peer produces a clear error listing the known ones.
- With `--remote`, `add` takes a **path on the peer's filesystem** and `rm`/`reindex` take a **remote alias** (never your local path).
- Without `--remote`, every `index` command behaves exactly as today (local).
- `index list` and `index reindex` accept `--json` for agent-friendly output (**requires `--remote`**).
- The write verbs (`add`, `reindex`, `--force`) require the peer to hold the repo **read-write**. A read-only / restore-only peer (e.g. a snapshot-restore cloud serve) rejects them — `--force` returns a clean HTTP 500 with a message, and `add` (a full embed) may OOM or time out a small replica. Use them against a writable peer; `list` is always safe.

**Per-vendor layout on a peer.** Instead of registering one mixed corpus, register each vendor's sub-folder as its own repo so the peer's layout mirrors your local one. (Requires a **writable** peer — see the note above; a read-only restore-only peer rejects `add`.)

```bash
for v in vendor-a-docs vendor-b-docs vendor-c-docs; do
  codesearch index add "/data/docs/$v" --remote cloud
done
codesearch index list --remote cloud   # one alias per vendor
```

**Mounting a peer's projects (opt-in, query one by name).** Adding a peer does **not** expose its projects automatically — you pick the individual indexes you want. Inspect what a peer offers, then mount the ones you care about:

```bash
codesearch remote available cloud          # list the peer's projects, ✓ marks mounted
codesearch remote mount cloud/akeneo       # opt in to a single index
codesearch remote mounts                   # show what you've mounted
codesearch remote unmount cloud/akeneo     # opt back out
```

A **mounted** project is addressable directly as `project=<peer>/<alias>` — a 1-to-1 passthrough to that peer's index:

```bash
# search only the peer's akeneo docs, by name
codesearch search "import products" --project cloud/akeneo
```

The `remote_mounts` allowlist in `~/.codesearch/repos.json` is the single source of truth: a **non-mounted** project is unroutable (even if the peer exposes it), and a whole-peer `@peer` group reference (e.g. `docs → [@cloud]`) federates **only your mounted indexes** for that peer, not its whole corpus. Mounted projects are surfaced by `list_projects` (a `remote_projects` array) and advertised in the `scope_required` error, so agents can discover them.

In the `codesearch serve` TUI, mounts appear in **italic/cyan**, distinguishing them from local indexes. Press `i` on a mount to see its **Remote Mount** info (peer URL + peer-reported status); the local-index actions (`doctor` / `reindex` / `remove`) are shown struck-through/disabled for a mount, since they act on a local index and a mount has none — manage a peer's indexes with `--remote` (above) instead.

## CLI Reference

| Command | Description |
|---------|-------------|
| `codesearch index [PATH]` | Index a repo (incremental; `--force` for full rebuild) |
| `codesearch search <QUERY>` | CLI search (for testing). `--literal` runs the FTS primitives directly (no embeddings/model load); `--phrase` for true adjacent multi-word phrases; `--regex` matches analyzed tokens only — a separator-spanning pattern with zero hits auto-falls back to a raw chunk-content scan |
| `codesearch mcp` | Start MCP stdio server |
| `codesearch serve` | Start multi-repo HTTP server with TUI |
| `codesearch stats` | Show database statistics |
| `codesearch clear` | Delete index |
| `codesearch doctor` | Health check (model, index, config) |
| `codesearch setup` | Download embedding models |
| `codesearch cache stats\|clear` | Manage embedding cache |
| `codesearch groups list\|add\|remove` | Manage repository groups |
| `codesearch remote add\|list\|rm` | Manage federation peers (`--url`, `--api-key`, `--group`, `--into-group`, `--timeout-secs`) |
| `codesearch remote available\|mount\|mounts\|unmount` | Inspect a peer's projects and opt-in mount them as `<peer>/<alias>` |
| `codesearch index ... --remote <peer>` | Run `index list\|add\|rm\|reindex` against a peer's filesystem instead of local |
| `codesearch hooks git install` | Install git post-checkout hook for worktree auto-indexing |
| `codesearch hooks claude install` | Install Claude Code codesearch-first guard hooks into settings.json |

## Configuration

### Environment Variables

| Variable | Description |
|----------|-------------|
| `CODESEARCH_SERVE_PORT` | Serve mode port (default: 39725) |
| `CODESEARCH_SERVE_API_KEY` | API key for management endpoints + all endpoints when serve binds to a non-localhost address (unset = no auth) |
| `CODESEARCH_ALLOWED_ROOTS` | Semicolon-separated allowed roots for repo registration (unset = all allowed) |
| `CODESEARCH_ALLOWED_HOSTS` | Comma-separated hostname allowlist for the MCP streamable-HTTP transport (unset = loopback only: `localhost`, `127.0.0.1`, `::1`). Set this to your container/service hostname when serve runs behind a container network or reverse proxy — see [Security](#security). |
| `CODESEARCH_DISABLE_HOST_VALIDATION` | `1`/`true` disables the MCP transport's Host-header allowlist entirely (DNS-rebinding protection off). Only safe behind a reverse proxy/firewall that already restricts inbound Host headers — see [Security](#security). |
| `CODESEARCH_MCP_MODE` | MCP mode: auto, client, local |
| `CODESEARCH_HOME` | Relocate the entire global root (`repos.json`, models cache, logs, `serve_url`, global ignore/extension files) away from `~/.codesearch`. Must be an absolute path; unset = `~/.codesearch`. Per-file overrides like `CODESEARCH_REPOS_CONFIG` still win |
| `CODESEARCH_REPOS_CONFIG` | Path to repos.json |
| `CODESEARCH_REPO_IDLE_TIMEOUT_SECS` | Idle eviction timeout (default: 1800) |
| `CODESEARCH_WARMUP_MAX_AGE_DAYS` | Repos not used within this many days are not opened by the serve's startup warmup — they lazy-open on the first tool call that names them. `0` disables the gate and warms every registered repo (default: 5). Bounds the resident mapped-index footprint on machines with many registered repos. The same gate skips the phase-2 startup symbol rebuilds for unused repos — they converge via watcher/branch changes or an explicit reindex instead, and the rebuild wave parks while foreground queries are active (a search on an unopened repo has priority; cold opens only take the process-wide job permit when an HNSW build is actually needed) |
| `CODESEARCH_PHASE2_SYMBOL_REBUILD` | `0` skips the phase-2 startup symbol-rebuild pass entirely (rebuilds defer to the watcher, branch changes, or an explicit reindex). Useful when a registry of stale C# repos must not trigger solution-wide scip-csharp compiles right after boot |
| `CODESEARCH_COMPACT_INTERVAL_DAYS` | Idle-reaper auto-compact cadence: a repo evicted after being idle longer than this is compacted (LMDB `data.mdb` rewritten live-pages-only, freelist dead pages dropped — `last_compact_unix_ms` in its metadata.json tracks the run). `0` disables auto-compaction; `codesearch index compact <alias>` always works (default: 5, settle delay 30 s after eviction) |
| `CODESEARCH_STORE_LOCK_WAIT_SECS` | Bounded wait for a store's write lock before a single-project query reports the store busy (default: 300). Multi-repo fan-outs never wait — they skip the busy repo with a warning |
| `CODESEARCH_MODEL_LOAD_TIMEOUT_SECS` | Bound on a cold-cache embedding-model load (default: 600). On expiry the loader fails fast with a hint to pre-populate the cache via `codesearch setup`; search itself only uses models already loaded or provably on disk |
| `CODESEARCH_CACHE_MAX_MEMORY` | Embedding cache MB (default: 500) |
| `CODESEARCH_MAX_LMDB_MAP_SIZE_MB` | Hard cap (MB) for LMDB auto-resize on `MDB_MAP_FULL`, applied to both the vector store and the persistent embedding cache (default: 16384 = 16GB; clamped to at least 1024). Raise this for very large corpora (millions of chunks) that legitimately exceed the default cap — see #189. |
| `CODESEARCH_BATCH_SIZE` | Local ONNX embedding batch size (minimum 16; smaller or invalid values fall back to the adaptive default) |
| `CODESEARCH_EMBED_PROVIDER` | `fastembed` (default) or `openai`; one active strategy per process/install (`--embed-provider`) |
| `CODESEARCH_EMBED_BASE_URL` | Explicit OpenAI-compatible API base URL, e.g. `http://localhost:4000/v1`; no default (`--embed-base-url`) |
| `CODESEARCH_EMBED_API_KEY` | Optional bearer key for embedding requests; environment only, never persisted |
| `CODESEARCH_EMBED_DIMENSIONS` | Optional requested remote dimensions; otherwise discovered once by a probe (`--embed-dimensions`) |
| `CODESEARCH_EMBED_BATCH_SIZE` | Remote inputs per HTTP request (default: 32; `--embed-batch-size`) |
| `CODESEARCH_EMBED_TIMEOUT_SECS` | Remote operation deadline including queue/retries (default: 30; `--embed-timeout-secs`) |
| `CODESEARCH_EMBED_CONCURRENCY` | Max concurrent remote requests (default: 2; `--embed-concurrency`) |
| `CODESEARCH_EMBED_QUERY_PREFIX` | Remote query prefix (default: empty; `--embed-query-prefix`) |
| `CODESEARCH_EMBED_DOCUMENT_PREFIX` | Remote document prefix (default: empty; `--embed-document-prefix`) |
| `CODESEARCH_EMBED_MAX_INPUT_BYTES` | Remote UTF-8 input limit including prefix (default: 24000; `--embed-max-input-bytes`) |
| `CODESEARCH_INCREMENTAL_BATCH_SIZE` | Files read/chunked per incremental-refresh batch (default: 200) |
| `CODESEARCH_INDEX_JOBS` | Max concurrent heavy repo jobs — refresh / reindex / HNSW build — in one serve process (default: 2; a repo queried in the last 5 minutes gets one reserved extra slot; queries are never gated). See [Indexing limits](#indexing-limits) |
| `CODESEARCH_EMBED_THREADS` | ONNX intra-op threads per embedding session (unset = ONNX default, all cores) |
| `CODESEARCH_DEVICE` | `auto` (default: GPU with CPU fallback), `cpu`, or `gpu` — see [GPU embedding](#gpu-embedding-directml-windows-only) |
| `CODESEARCH_DIRECTML_DEVICE` | Pin the DirectML adapter by DXGI index or adapter-name substring like `intel` (unset = DirectML's driver-default selection, which is machine-dependent on hybrid laptops). DXGI order is boot-dependent, so prefer a name — the serve log names the resolved adapter and its index |
| `CODESEARCH_GPU_DUTY_TARGET` | Fraction of wall time ALL background embedding together may occupy on the GPU (default 0.6; every GPU mini-batch runs under one process-wide budget — a batch of `busy` pushes the next allowed start to `end + busy × (1/duty − 1)`, so concurrent passes share the budget instead of filling each other's pauses; `1.0` disables). CPU embedding keeps the fixed `CODESEARCH_EMBED_PAUSE_MS` pause |
| `CODESEARCH_EMBED_PAUSE_MS` | Pause (ms) between background embedding mini-batches, a duty cycle for shared machines (default: 0) |
| `CODESEARCH_MIN_FREE_MB` | Free-memory floor (MB) a heavy job waits for (max 30 s, then proceeds with a warning) before starting (default: 0 = disabled) |
| `CODESEARCH_MAX_CHUNKS_PER_BATCH` | Hard cap on chunks held in memory per refresh batch; splits the batch early (default: 0 = disabled) |
| `CODESEARCH_SCIP_CSHARP` | Override path to `scip-csharp` helper |
| `CSHARP_SCIP_CONCURRENCY` | Process-wide gate for scip-csharp runs (index, one-shot find-refs, resident spawns); default 2 — parallel across worktrees of different repos, never two compiles of one solution |
| `CODESEARCH_SCIP_LMDB_MAP_MB` | LMDB map size (MB) for the SCIP symbol store (default: 1024) |
| `CODESEARCH_SCIP_MAX_RESIDENT` | Max resident C# workspaces kept warm (default: 2) |
| `CODESEARCH_SCIP_WORKSPACE_HEAP_CAP` | Heap cap (bytes) for a resident C# workspace (default: ~1.5 GB) |
| `CODESEARCH_SCIP_WORKSPACE_IDLE_SECS` | Idle time before a resident C# workspace is evicted (default: 3600) |
| `CODESEARCH_SCIP_RESIDENT_UPDATE_TIMEOUT_SECS` | Bound (default: 30) on applying a Files rebuild to the resident C# helper in place; on timeout, error, or a project-file change the resident is reloaded instead |
| `CODESEARCH_SCIP_RESIDENT_PREWARM` | Default on, `0` disables. After the startup symbol pass, serve preloads resident C# workspaces for the most recently used C# repos, up to `CODESEARCH_SCIP_MAX_RESIDENT` |
| `CODESEARCH_EXTENSION_MAP` | Path to the extension→language map (default: `~/.codesearch/extensions.json`) — see [Extension map](#extension-map) |
| `ORT_DYLIB_PATH` | `load-dynamic` builds only: path of the ONNX Runtime shared library (1.31 or newer) — see [CPUs without AVX2](#cpus-without-avx2) |
| `CODESEARCH_FSW_TEXT_QUIET_MS` | File-watcher quiet window (ms) before a text re-embed batch runs (default: 5000) |
| `CODESEARCH_STATUS_REFRESH_SECS` | Cadence (secs) of the background /status snapshot the TUI and agents poll (default: 2) |
| `CODESEARCH_FIND_IMPACT_BUDGET_SECS` | Wall-clock budget for one `find_impact` call (default: 45) |
| `CODESEARCH_SYMBOL_REFRESH_TIMEOUT_SECS` | Default per-language wait budget for `refresh_symbol_index` (default: 900) |
| `CODESEARCH_GREP_GUARD_WAIT_MS` | How long the grep-guard waits for an in-flight index rebuild to settle before answering (grep-guard hooks only) |
| `CODESEARCH_MAX_INDEXING_SECS` | Upper bound on a single repo's indexing pass before it is marked failed (serve warmup) |
| `CODESEARCH_IDLE_SUSPEND_SECS` | Cloud serve: idle window before the keep-warm task stops self-pinging and lets the host scale to zero (default: 7200) |
| `CODESEARCH_MCP_PROXY_IDLE_DISCONNECT_SECS` | Client side of scale-to-zero: how long `codesearch mcp` keeps its HTTP session open while idle (default: 60) |
| `CODESEARCH_KEEP_WARM_URL` | Cloud serve: ingress URL the keep-warm task pings while active |
| `CODESEARCH_LOG_RETENTION_DAYS` / `CODESEARCH_LOG_MAX_FILES` / `CODESEARCH_LOG_CLEANUP_INTERVAL_HOURS` | Log rotation in `~/.codesearch/logs/` (defaults: 5 days / 5 files / cleanup hourly) |
| `RUST_LOG` | Log level (e.g. `codesearch=debug`) |

Knobs for heavy indexing work (`CODESEARCH_EMBED_PAUSE_MS`, `CODESEARCH_MIN_FREE_MB`, `CODESEARCH_MAX_CHUNKS_PER_BATCH`, `CODESEARCH_EMBED_UNLOAD_IDLE_SECS`, `CODESEARCH_FTS_WRITER_MB`, `CODESEARCH_FTS_MAX_SEGMENTS`, `CODESEARCH_ONNX_ARENA`) are documented with their defaults in [Indexing limits](#indexing-limits) below.

### Indexing limits

A serve hub with many repos used to start one full refresh/reindex/HNSW-build
pass per repo as soon as that repo had work. A mass `git pull`, a burst of
first queries, or several `POST /repos/:alias/reindex` calls therefore ran
many CPU-heavy passes at once, held many file/chunk windows in memory, and
queued the (already serialised) ONNX inference behind all of them. These knobs
bound that work; they are read at startup, so a shell or systemd unit can set
them without editing anything:

| Knob | Default | Effect |
|------|---------|--------|
| `CODESEARCH_INDEX_JOBS` | `2` | Max repos doing a background refresh / reindex / HNSW build at once. A repo queried in the last 5 minutes gets one reserved extra slot on top, so it never queues behind a warmup storm. Queries never take these slots. |
| `CODESEARCH_EMBED_THREADS` | unset (all cores) | ONNX intra-op threads per embedding session. |
| `CODESEARCH_INCREMENTAL_BATCH_SIZE` | `200` | Files read/chunked per refresh batch. |
| `CODESEARCH_MAX_CHUNKS_PER_BATCH` | `0` (off) | Split a batch early once it reaches this many chunks (a few huge files can produce more memory than many small ones). |
| `CODESEARCH_EMBED_PAUSE_MS` | `0` | Sleep this long between background embedding mini-batches (duty cycle). |
| `CODESEARCH_MIN_FREE_MB` | `0` (off) | A job waits (bounded to 30 s, then proceeds with a warning) until this much memory is free. |
| `CODESEARCH_ONNX_ARENA` | off | ONNX arena allocator for inference; `1`/`on` re-enables it (it never returns memory to the OS — ~2 GB while indexing). |
| `CODESEARCH_EMBED_UNLOAD_IDLE_SECS` | `1800` (0 = never) | Idle time before `serve` unloads an embedding model; the next query reloads it. |
| `CODESEARCH_FTS_WRITER_MB` | `50` (min 15) | FTS writer heap per thread; lowering it trades writer RAM for more, smaller segments. |
| `CODESEARCH_FTS_MAX_SEGMENTS` | `8` (0 = off) | Segment count past which a commit compacts the FTS index down to one segment. |

`codesearch serve` also accepts `--index-jobs`, `--embed-threads`,
`--embed-pause-ms` and `--min-free-mb`, which set the corresponding variable
for that process (flags win over the environment). Standalone `codesearch
index` and `codesearch mcp` runs have no job gate and keep their previous
behaviour; the embedding and batching variables still apply to them.

Example for a large shared machine (128 cores, ~30 repos, dozens of repos
indexed at once are the failure mode):

```ini
# ~/.config/systemd/user/codesearch.service.d/limits.conf
[Service]
Environment=CODESEARCH_INDEX_JOBS=1
Environment=CODESEARCH_EMBED_THREADS=8
Environment=CODESEARCH_INCREMENTAL_BATCH_SIZE=100
Environment=CODESEARCH_MAX_CHUNKS_PER_BATCH=5000
Environment=CODESEARCH_EMBED_PAUSE_MS=25
Environment=CODESEARCH_MIN_FREE_MB=4096
# C# SCIP helpers: default 2 — parallel across worktrees only, never
# two compiles of one solution. Set 1 for the old single slot.
Environment=CSHARP_SCIP_CONCURRENCY=2
```

### `.codesearchignore`

Place in repo root. Gitignore syntax. Excludes paths from indexing:

```gitignore
# Vendored code
vendor/
node_modules/
# Generated files
*.generated.cs
**/migrations/**
```

A **global** `.codesearchignore` can be placed at `~/.codesearch/.codesearchignore`. It applies to all repos with the lowest priority (repo-local `.codesearchignore`, `.gitignore`, and `.git/info/exclude` all override it). This is useful for patterns you want everywhere without modifying each repo.

### Extension map

By default codesearch recognises the fixed extension list in [Supported
Languages](#supported-languages); any other extension is `Unknown` and is
**skipped entirely** (never indexed). To teach codesearch about a non-standard
extension — or to deliberately remap a known one — drop a small JSON object at
`~/.codesearch/extensions.json` mapping extension → language name:

```json
{
  "inc": "php",
  "phtml": "php",
  "h": "cpp"
}
```

- Keys are file extensions, with or without a leading dot, case-insensitive
  (`"inc"`, `".inc"`, `".INC"` are equivalent). Only the **last** dot-suffix is
  matched, so `Foo.class.inc` maps via `"inc"`.
- Values are language names — the names from the table above plus common aliases
  (`php`, `cpp`/`c++`, `csharp`/`c#`, `golang`, `js`, `ts`, …), case-insensitive.
- The map applies to **all** indexed repos, and user entries **take precedence**
  over the built-ins (so `"h": "cpp"` overrides the default C mapping).
- It's fully optional and fail-safe: a missing, empty, or malformed file simply
  means "no overrides" and is logged, never fatal. Unknown language names are
  skipped with a warning.
- Set `CODESEARCH_EXTENSION_MAP` to load the file from a different path.

> This is the supported answer to "my PHP is in `*.inc` files" (issue #138):
> `.inc` is intentionally not a built-in because it's language-agnostic
> (assembly, SQL, C/PHP includes all use it), so you opt in per your codebase.

### `repos.json`

Located at `~/.codesearch/repos.json`. Managed by `codesearch index add/rm`. Contains repo aliases → paths and group definitions. See [Serve Mode](#serve-mode-multi-repo).

## Security

This section documents the security model of **federation / remote peers** — the largest network surface in codesearch — followed by serve access control.

### Serve access control

When `codesearch serve` is exposed beyond a single trusted user (shared dev machines, a network bind), two environment variables harden access:

- **`CODESEARCH_SERVE_API_KEY`** — gates access depending on how serve is bound:
  - **Non-localhost bind** (`--host 0.0.0.0`, a LAN IP, etc.) — **ALL endpoints** require the key (health, status, MCP search, and management). Setting this variable is *required* when binding to a non-localhost address; serve refuses to start without it.
  - **Localhost bind** (default) — only **management endpoints** (`POST /repos`, `DELETE /repos/:alias`, `POST /repos/:alias/reindex`, `POST /reload`) require the key. Health, status, and MCP search remain open.
  - Send the key on every request via `Authorization: Bearer <key>` or `X-API-Key: <key>`.
  - **Client side:** `codesearch index add/rm/reindex` delegate to a running serve, so the CLI must send the same key. Set `CODESEARCH_SERVE_API_KEY` in the client's environment (same value as the server) and the CLI attaches it automatically. Without it, delegation returns `401` and falls back to local indexing — which risks LMDB file-lock conflicts if serve is still running.
- **`CODESEARCH_ALLOWED_ROOTS`** — semicolon-separated list of filesystem roots. Repo registration is rejected for paths outside these roots. Prevents indexing arbitrary directories.

Both are backward compatible: unset means no restriction (on a localhost bind).

### MCP transport host allowlist (DNS-rebinding protection)

The MCP streamable-HTTP transport (via `rmcp`) validates the incoming `Host` header against an allowlist to defend against DNS-rebinding attacks. By default this allowlist is **loopback-only** (`localhost`, `127.0.0.1`, `::1`), which rejects requests carrying a container hostname or service-discovery name — a common trip-up in containerised/orchestrated deployments (Docker, Kubernetes, etc.) where the client connects via a non-loopback Host header.

- **`CODESEARCH_ALLOWED_HOSTS`** — comma-separated list of extra allowed hostnames (e.g. `codesearch-serve,codesearch-serve.internal`), replacing the loopback-only default. Prefer this over disabling validation.
- **`CODESEARCH_DISABLE_HOST_VALIDATION`** — set to `1` or `true` to disable Host-header validation entirely. This removes the DNS-rebinding protection outright; only use it when serve is already fenced off by a reverse proxy or network policy that restricts which Host headers can reach it.

Precedence: disable > custom allowlist > default (loopback-only).

### Hardening against path traversal and injection

Beyond the access-control gates above, codesearch applies several defense-in-depth mitigations at the filesystem and CLI boundary:

- Project-path resolution (`index`, repo registration) fails fast on an unresolvable/malformed path instead of silently falling back to the raw, unvalidated input.
- The `.NET` symbol-helper CLI (`scip-csharp`) canonicalizes every path argument (`--solution`, `--project`, `--output`, `--symbols-file`) before use.
- Registering a project root that is itself a VCS/build-artifact directory (`.git`, `.svn`, `node_modules`, etc.) is rejected, preventing accidental indexing/exposure of internal VCS metadata.
- Terminal output (search results, sync/reindex logs) strips ANSI/control-sequence injection from indexed file content before printing, so a maliciously crafted file can't manipulate the user's terminal.
- On Unix, path-cache keys no longer collapse a literal backslash in a filename with a path separator (a Windows-only normalization rule is now gated to Windows).

### Operational note: file-descriptor limits under process supervisors

`codesearch serve`'s file-descriptor demand scales with the number of registered repos (each warm repo holds LMDB + full-text-index + file-watcher handles). Under a process supervisor with a low default open-file limit (notably **macOS launchd**, default soft `ulimit -n 256`), a large repo count can silently exhaust file descriptors: `accept()` then fails with `EMFILE` and the daemon looks alive to its supervisor while refusing new connections. Serve now raises its own soft `RLIMIT_NOFILE` to the hard limit at startup (Unix only) and logs a warning if the effective limit still looks insufficient for the registered repo count — but if you see repeated `EMFILE`/"Too many open files" in the logs, raise the **hard** limit for the service (e.g. launchd `SoftResourceLimits`/`HardResourceLimits`, systemd `LimitNOFILE=`, or `ulimit -n` in the service's environment).

### Federation security model

Federation is **operator-to-operator**, not end-user-facing. The only inputs that decide *where* requests go and *which key* they carry are the peer entries you register locally with `codesearch remote add` (stored in `~/.codesearch/repos.json`). No search query, MCP argument, or remote response ever becomes a request target or selects a key.

- **Trust model.** Peers see your search queries (they must, to answer them) and return chunks. Register only peers whose operator you trust with that query visibility.
- **No SSRF from queries.** Outbound calls go solely to URLs you configured; a search term cannot redirect the client to an attacker host.

#### Secrets

- **Storage.** Each peer's `api_key` is stored in **plaintext** in `~/.codesearch/repos.json` (your home directory, outside any git repo — it is never committed). Protect it with filesystem permissions, the same way you would an SSH key or a `.env` file. Prefer the environment indirection instead: `codesearch remote add <name> --url … --api-key-env VAR_NAME` stores only the variable *name* in `repos.json` and resolves the secret at request time (`api_key_env`; an inline `api_key` always wins) — the value then lives wherever your secrets already live (shell profile, secret manager, CI variable). On the server side, inject the key from a secret store — the reference cloud deployment sets it as an Azure Container Apps secret (`secretref:api-key`), so it never sits in the image or in source.
- **Transport.** The key is sent only as an `Authorization: Bearer <key>` header, over HTTPS. Use `https://` peer URLs; the federation client uses **rustls with certificate verification enabled** — there is no certificate-bypass (`danger_accept_invalid_certs`) anywhere in the codebase.
- **Never in URLs or logs.** The key is not appended to query strings and is not written to logs; it lives only in the `Authorization` header of the in-flight request.

#### Redirects

The HTTP client follows up to 10 redirects by default (reqwest's standard policy) but **strips the `Authorization` header on cross-host redirects**. A peer that answers with a `3xx` to a different host therefore cannot exfiltrate the bearer token there; same-host redirects (e.g. path canonicalisation) preserve it. *Defense-in-depth:* if you suspect a peer's host or DNS has been compromised, rotate that peer's key.

#### Serve-side enforcement

The remote serve instance enforces its own auth on every inbound request from federation:

- **Non-localhost bind** (any cloud/LAN deployment): **all** endpoints — including `/search` and `/chunk/:id` — require the key. The reference cloud peer binds `0.0.0.0`, so every federation fan-out carries the key and is rejected without it.
- **Management endpoints** (`POST /repos`, `DELETE /repos/:alias`, `POST .../reindex`, `POST /reload`) require the key on every bind, localhost included.

The `@peer` fan-out attaches the configured key via the same `bearer_auth` path the local CLI uses, so it satisfies both layers automatically.

#### Write verbs (`index … --remote`)

`add`, `rm`, and `reindex` against a peer are **authenticated management calls**. They carry the key like any other request and the *peer* decides whether to act (a read-only / restore-only peer rejects writes — see [Federation](#federation-remote-peers)). The local CLI only sends a path or alias for the peer to act on; it executes nothing on your machine and writes nothing to your filesystem.

#### Cross-instance isolation

On fan-out, the client strips the local `project` and forces `group` to the value configured for that peer (or `all`). Projects are local to each instance, so this prevents one instance's project names from leaking into another's query namespace.

## C# Semantic Search

All C#-specific setup, operation, installation, and testing lives in [README_CSharp.md](README_CSharp.md).

If you do not work with C# repos, you can skip it entirely.

## Supported Languages

Tree-sitter AST-aware chunking:

| Language | Extensions |
|----------|-----------|
| Rust | `.rs` |
| Python | `.py`, `.pyw`, `.pyi` |
| JavaScript | `.js`, `.mjs`, `.cjs` |
| TypeScript | `.ts`, `.tsx`, `.jsx`, `.mts`, `.cts` |
| C | `.c`, `.h` |
| C++ | `.cpp`, `.cc`, `.cxx`, `.hpp`, `.hxx` |
| C# | `.cs` |
| Go | `.go` |
| Java | `.java` |
| Dart | `.dart` |
| Shell | `.sh`, `.bash`, `.zsh` |
| Ruby | `.rb`, `.rake` |
| PHP | `.php` |
| YAML | `.yaml`, `.yml` |
| JSON | `.json` |
| Markdown | `.md`, `.markdown`, `.txt` |
| Jupyter | `.ipynb` |
| Protobuf | `.proto` |

Markdown uses the tree-sitter-md **block** grammar — chunks align to sections,
headings, and code fences. Jupyter notebooks are parsed as JSON; code and
markdown cells are extracted, tagged with `[code]` or `[markdown]`, and
adjacent same-type cells under 50 lines are merged into single chunks.
All other text files use line-based chunking as fallback.

Files whose extension isn't recognised are treated as `Unknown` and **skipped
entirely** (not indexed). If your codebase uses a non-standard extension for a
supported language — e.g. legacy PHP in `*.inc` files, or `.h` you want parsed
as C++ — map it explicitly with the [extension map](#extension-map).

## Core Technology

| Component | Technology |
|-----------|-----------|
| Embedding | fastembed + ONNX Runtime (CPU) |
| Vector store | arroy (Approximate Nearest Neighbors) + LMDB |
| Full-text search | Tantivy (BM25, AND mode) |
| Chunking | Tree-sitter AST parsing |
| Incremental sync | SHA-256 content hashing |
| Caching | 3-layer: in-memory (Moka) → persistent disk → query cache |
| Schema | Versioned via `metadata.json` |

## Development

```bash
# Build
cargo build

# Run tests
cargo test

# Check + lint
cargo clippy --all-targets -- -D warnings

# Format
cargo fmt --all
```

## License

Apache-2.0

## Acknowledgements

This project is a fork of [demongrep](https://github.com/yxanul/demongrep) by [yxanul](https://github.com/yxanul). Huge thanks for building such a solid foundation.

Built with: [fastembed-rs](https://github.com/Anush008/fastembed-rs), [arroy](https://github.com/meilisearch/arroy), [tantivy](https://github.com/quickwit-oss/tantivy), [tree-sitter](https://tree-sitter.github.io/), [ratatui](https://github.com/ratatui/ratatui), [LMDB](http://www.lmdb.tech/).
