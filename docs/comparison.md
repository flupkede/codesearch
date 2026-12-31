# How codesearch compares

Named comparison against the tools people actually weigh it against. Facts as of December 2026; check the linked repos before you decide, they all move fast. No sales pitch here: the "where others win" section is as real as the rest.

## The field

The MCP code-search category exploded in late 2025 / early 2026. Most new projects share the same baseline stack (Rust + tree-sitter + BM25 + embeddings + MCP) and differ in what sits on top. The tools below cover the four shapes worth comparing:

- [codesearch](https://github.com/flupkede/codesearch): this project. Multi-repo semantic search, hybrid retrieval, symbol navigation, offline by default.
- [serena](https://github.com/oraios/serena): symbol-level retrieval *and* editing for agents, built on language servers (LSP).
- [code-search-mcp](https://github.com/esanmohammad/code-search-mcp): local semantic + exact search with a symbol graph (callers, callees, blast radius).
- grep-wrapper MCP servers (ripgrep wrappers): no index, text search exposed to the agent.
- hosted code search (Sourcegraph Cody and similar): search and context as a service.

## Comparison

| | codesearch | serena | code-search-mcp | grep wrappers | hosted (Cody) |
|---|---|---|---|---|---|
| Retrieval | Hybrid: local embeddings + BM25, RRF fusion | LSP symbols, no text index | Hybrid: semantic + exact | Text only | Text + semantic, service-side |
| Multi-repo | Serve mode, fan-out, cross-repo RRF, federation | Per-project contexts | Single repo | Whatever grep sees | Yes, at scale |
| Symbols | find (def/usages/imports/dependents), find_impact via SCIP | Full LSP precision, per language | Call graph, dead code, blast radius | None | Symbols at scale |
| Editing | No | Yes, refactors included | No | No | No |
| Index | LMDB + Tantivy, lazy watchers | None (LSP runs live) | Own index | None | Service-side |
| Offline | Yes, CPU-only, one-time model download | Yes (LSP servers local) | Yes | Yes | No |
| Cost | Free, Apache-2.0 | Free | Free | Free | Per seat |
| Footprint | Hundreds of MB | Python + one LSP per language | Small | Tiny | Zero local, all cloud |

## Where codesearch wins

- Multi-repo is the default mode, not an afterthought: one serve hub, repo groups, cross-repo RRF ranking, peer federation.
- One tool for semantic search, literal/regex, symbols and impact analysis: the agent does not juggle four servers.
- Token discipline: `compact=true` returns metadata, `get_chunk` fetches code on demand. Agents that dump full snippets burn context; this one does not.
- Offline by default on a CPU. No Docker, no GPU, no model pulled at first run behind your back.

## Where others win

- serena edits code: refactors, symbol-level modifications, debugging. codesearch is read-only by design. Serena's LSP precision per language also beats tree-sitter chunking where a mature language server exists.
- code-search-mcp resolves JS/TS imports through tsconfig paths and bundler aliases, and its symbol graph names dead code and blast radius directly. codesearch's `find_impact` needs a SCIP backend per language (C# and TypeScript today) and says so when it does not have one.
- grep wrappers need zero indexing and are never stale. An index is always a little behind the working tree; a grep never is.
- Cody-class hosted search has scale, polish and someone else on pager duty. Your code leaves your machine to get it.

## Pick

- Many repos, local-first, agent does the reading: codesearch.
- Agent should edit and refactor, one project at a time: serena.
- Blast-radius analysis on a JS/TS monorepo: code-search-mcp.
- Zero setup, text only, small repo: a grep wrapper.
- Enterprise scale, code may leave the building: hosted.

They also stack: serena for editing plus codesearch for multi-repo search is a working combination, not a rivalry.
