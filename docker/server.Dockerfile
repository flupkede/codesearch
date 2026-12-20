# codesearch-server image — LAN test deployment (todo #355 stage 2).
# The root Dockerfile is the federation cloud image; this one builds only the
# PostgreSQL-backed HTTP server crate. Default ONNX feature (download-binaries)
# statically links the runtime into the binary, so the runtime image needs no
# ML libraries — only CA certificates for the first model-artifact download.
# ONNX runtime prebuilts reference glibc >=2.38 symbols (__isoc23_*), so both
# stages run Debian trixie (glibc 2.41) — bookworm cannot link or run them.
FROM rust:1.99-slim-trixie AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates pkg-config libssl-dev g++ \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# No .cargo/: its only setting is the Windows rust-lld linker, irrelevant here.
# vendor/ is required for workspace resolution ([patch.crates-io] rmcp).
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY core ./core
COPY server ./server
COPY vendor ./vendor
RUN cargo build --release -p codesearch-server

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/codesearch-server /usr/local/bin/codesearch-server
EXPOSE 39726
ENTRYPOINT ["codesearch-server"]
