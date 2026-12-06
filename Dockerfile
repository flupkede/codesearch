# syntax=docker/dockerfile:1
#
# codesearch federation cloud image.
#
# Multi-stage:
#   1. builder   — compile the release binary
#   2. runtime   — slim Debian + git + azcopy + the binary, and warm the
#                  fastembed model cache IN PLACE (fast, offline cold starts;
#                  no HuggingFace dependency at runtime). The warm-up lives
#                  here, not in the builder: ACR's classic builder cannot
#                  reliably COPY --from a chained (FROM builder) stage.
#
# Runs `docker/entrypoint.sh`, which syncs the source corpus from Azure Blob
# (SAS URL) into /data and serves it. See docs/federation-cloud-deployment.md.

# ---------------------------------------------------------------------------
# 1. Builder
# ---------------------------------------------------------------------------
# trixie (glibc 2.41), NOT bookworm (2.36): the prebuilt onnxruntime pulled by
# `ort` references glibc-2.38+ C23 symbols (__isoc23_strtoll), so linking on
# bookworm fails. Runtime stage matches (trixie) so the binary loads at runtime.
FROM rust:1-trixie AS builder
WORKDIR /src

# System deps for the build: onnxruntime (ort/fastembed) + TLS for reqwest.
RUN apt-get update && apt-get install -y --no-install-recommends \
        pkg-config libssl-dev cmake \
    && rm -rf /var/lib/apt/lists/*

# Cache dependencies separately from source for faster rebuilds.
# Workspace members (core/, server/) must be present: cargo resolves the
# whole workspace before building the root binary.
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY core ./core
COPY server ./server
# [patch.crates-io] in Cargo.toml redirects rmcp to the vendored copy; cargo
# refuses to resolve when the patch path is missing from the build context.
COPY vendor ./vendor
# Hook scripts are embedded at compile time via include_str! in
# src/cli/claude_hooks.rs (path ../../integrations/claude-code/hooks/*). They
# MUST be present in the build context or the release compile fails with
# "couldn't read ... No such file or directory". Only this subtree is needed.
COPY integrations/claude-code/hooks ./integrations/claude-code/hooks
# Same include_str! mechanism for the OpenCode plugin (src/cli/opencode_hooks.rs).
COPY integrations/opencode/codesearch.ts ./integrations/opencode/codesearch.ts
# build.rs sets CARGO_PKG_VERSION_FULL (consumed by env!() in main.rs/cli). It
# shells out to git for the commit count/hash but falls back to "0"/"unknown"
# when .git is absent (it is — excluded by .dockerignore), so the build is
# reproducible without the repo history.
# Build only the main binary (the C# helper is not needed for docs federation).
# NOTE: no BuildKit `--mount=type=cache` here — ACR Tasks uses the classic
# builder, which rejects `--mount`. ACR builds fresh each run anyway.
RUN cargo build --release --bin codesearch \
    && cp /src/target/release/codesearch /usr/local/bin/codesearch \
    # Stage any onnxruntime shared lib emitted next to the binary so the
    # runtime image can load it (ort dynamic-link layout).
    && mkdir -p /out/lib \
    && (find /src/target/release -maxdepth 2 -name 'libonnxruntime*.so*' -exec cp {} /out/lib/ \; || true)

# ---------------------------------------------------------------------------
# 2. Runtime
# ---------------------------------------------------------------------------
FROM debian:trixie-slim AS runtime
ENV HOME=/home/app \
    LD_LIBRARY_PATH=/usr/local/lib \
    CODESEARCH_SERVE_PORT=39725 \
    DATA_DIR=/data

# Runtime deps: TLS roots, git (KB pull), libgomp (onnxruntime), curl (probe loop),
# jq (index-job marks DOCS vendors read-only in repos.json).
# No libssl: reqwest uses rustls (Cargo.toml), so no OpenSSL at runtime.
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates git libgomp1 curl jq \
    && rm -rf /var/lib/apt/lists/*

# azcopy (single static binary from Microsoft).
RUN set -eux; \
    arch="$(dpkg --print-architecture)"; \
    case "$arch" in \
      amd64) azurl="https://aka.ms/downloadazcopy-v10-linux" ;; \
      arm64) azurl="https://aka.ms/downloadazcopy-v10-linux-arm64" ;; \
      *) echo "unsupported arch: $arch" >&2; exit 1 ;; \
    esac; \
    curl -fsSL "$azurl" -o /tmp/azcopy.tgz; \
    tar -xzf /tmp/azcopy.tgz -C /tmp; \
    cp /tmp/azcopy_linux_*/azcopy /usr/local/bin/azcopy; \
    chmod +x /usr/local/bin/azcopy; \
    rm -rf /tmp/azcopy*

# Non-root user.
RUN useradd --create-home --home-dir /home/app --shell /usr/sbin/nologin app

# Binary + onnxruntime lib + entrypoint.
COPY --from=builder /usr/local/bin/codesearch /usr/local/bin/codesearch
COPY --from=builder /out/lib/ /usr/local/lib/
# Pre-warm the embedding model IN the runtime stage — no cross-stage COPY.
# ACR's classic builder cannot export a cross-stage `COPY --from` of a large
# builder-stage layer ("failed to get layer <sha>: layer does not exist" — it
# already broke on the symlinked model dir, then on the tarball workaround).
# Warming here avoids the builder hand-off entirely while keeping the same
# guarantee: no HuggingFace dependency at runtime. Indexing a throwaway repo
# forces fastembed to download the default model into ~/.codesearch/models;
# index-add's decorative U+2795 (➕) output crashes `az acr build`'s cp1252 log
# streamer, so silence it and HARD-VERIFY the cache populated instead.
# Every other warmup side effect (registry, index db, logs) is removed after —
# the image ships only the model cache, mirroring the old copy-only-the-model
# intent; the final chown fixes the root-owned cache.
RUN set -eux; \
    mkdir -p /tmp/warm; \
    printf '# warmup\nhello world\n' > /tmp/warm/README.md; \
    codesearch index add /tmp/warm > /dev/null 2>&1 || true; \
    test -d /home/app/.codesearch/models && [ -n "$(ls -A /home/app/.codesearch/models)" ] \
        || { echo 'ERROR: warmup did not populate /home/app/.codesearch/models' >&2; exit 1; }; \
    rm -rf /tmp/warm; \
    find /home/app/.codesearch -mindepth 1 -maxdepth 1 ! -name models -exec rm -rf {} +
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh \
    && mkdir -p /data \
    && chown -R app:app /home/app /data

USER app
WORKDIR /home/app
EXPOSE 39725

# Liveness probe target (also configured on the ACA app):
#   GET /healthz -> 200 {"status":"ok"} (unauthenticated)
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
