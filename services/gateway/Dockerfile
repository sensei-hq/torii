# torii-gateway — the central Rust/Axum inference gateway.
# Cloud/HTTP-only (no local-engine/llama.cpp), so a plain multi-stage Rust build.
#
# Build from the REPO ROOT (the workspace):  docker build -f services/gateway/Dockerfile .
# (Fly.io: `fly deploy` uses this via fly.toml's [build].dockerfile.)
#
# For a manual deploy, pass the revision so /health can report it:
#   fly deploy --build-arg GIT_SHA=$(git rev-parse --short HEAD)
# Fly's GitHub webhook builds take no local args, so those report commit "unknown";
# `built_at` still identifies the build, which is what staleness checks need.

# ---- builder ---------------------------------------------------------------
# Rust 1.85+ required — the sensei-vault crate is edition 2024 (stabilized in 1.85). Pinned to
# match the dev toolchain (1.97) so the prod build mirrors local.
FROM rust:1.97-slim-bookworm AS builder
# build-essential + cmake + clang: aws-lc-sys (pulled via rustls / aws-sdk-bedrockruntime)
# compiles a C lib with CMake and may run bindgen (needs libclang). The slim image lacks them.
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential ca-certificates clang cmake git libssl-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build

# Copy the workspace. Only torii-gateway is compiled (`-p`); the Tauri desktop member is
# dropped from the manifest below, so its sources aren't needed in the image. `crates/` IS
# needed — the gateway depends on `crates/tools` (X1 MCP runtime), a path member Cargo must
# read + build; omitting it fails the workspace load ("failed to read crates/tools/Cargo.toml").
COPY Cargo.toml Cargo.lock ./
COPY services ./services
COPY crates ./crates

# Prep the workspace manifest for a cloud-only gateway build:
#  1. Drop the `apps/desktop/src-tauri` workspace member — the Tauri desktop app. Cargo parses
#     EVERY member even for `-p torii-gateway`, and that member's [lib] source isn't copied,
#     so keep it out of `members` entirely (the gateway doesn't depend on it).
# Prep the workspace manifest for a cloud-only gateway build, then build the gateway
# (not the Tauri desktop member): drop the `apps/desktop/src-tauri` workspace member — the Tauri desktop app. Cargo parses
#     EVERY member even for `-p torii-gateway`, and that member's [lib] source isn't copied,
#     so keep it out of `members` entirely (the gateway doesn't depend on it).
# Build identity for /health. `.dockerignore` excludes .git (36 MB of context, and copying it
# would bust layer caching every commit), so build.rs cannot ask git here — pass the SHA in:
#
#   fly deploy --build-arg GIT_SHA=$(git rev-parse --short HEAD)
#
# Left unset (Fly's GitHub webhook builds, which take no local args) /health reports
# commit "unknown"; `built_at` still identifies the build, which is the staleness signal.
ARG GIT_SHA=unknown
ENV GIT_SHA=$GIT_SHA

RUN sed -i -E 's#"apps/desktop/src-tauri",[[:space:]]*##' Cargo.toml && \
    cargo build --release -p torii-gateway -p torii-cli && \
    cp target/release/torii-gateway /torii-gateway && \
    cp target/release/torii /torii-cli

# ---- runtime ---------------------------------------------------------------
FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates libssl3 && rm -rf /var/lib/apt/lists/* && \
    useradd -r -u 10001 torii
COPY --from=builder /torii-gateway /usr/local/bin/torii-gateway
# AG-16/AG-11 (#51/#48): the same image runs the worker (`torii worker serve`) beside the
# API — TORII_PROCESS=worker selects it in the entrypoint below (fly.worker.toml).
COPY --from=builder /torii-cli /usr/local/bin/torii
USER torii
# Bind 0.0.0.0 so the platform proxy can reach the container; PORT from the host (Fly 8080).
# XDG_CACHE_HOME: dbd's GitHub-tarball cache (startup auto-provision) needs a writable dir; the
# `torii` user has no HOME, so point it at /tmp (world-writable).
ENV HOST=0.0.0.0 PORT=8080 TORII_ENV=prod XDG_CACHE_HOME=/tmp/.cache
EXPOSE 8080
ENTRYPOINT ["/bin/sh", "-c", "if [ \"$TORII_PROCESS\" = \"worker\" ]; then exec /usr/local/bin/torii worker serve \"$@\"; else exec /usr/local/bin/torii-gateway \"$@\"; fi", "--"]
