# syntax=docker/dockerfile:1
# Base images are pinned by digest. To bump one, resolve the tag and replace the digest:
#   docker buildx imagetools inspect rust:1.99-bookworm      (at least rust-version in Cargo.toml; Dependabot bumps it)
#   docker buildx imagetools inspect debian:bookworm-slim
FROM rust:1.99-bookworm@sha256:e6f2cff35d0f309acf8433b4f05878ed77092602c5065cc81801177da0bb3a9c AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin layerpack \
 && cp target/release/layerpack /usr/local/bin/layerpack

FROM debian:bookworm-slim@sha256:7c7b2c966bc9ee8cedfeef67e0e279108992c77681fa595db4a9d65c06ccc587
LABEL org.opencontainers.image.title="layerpack-builder" \
      org.opencontainers.image.description="Layerpack: daemonless app-to-OCI-image builder" \
      org.opencontainers.image.source="https://github.com/olimpiacloud/layerpack" \
      org.opencontainers.image.licenses="Apache-2.0 OR MIT"
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates git python3 make g++ pkg-config xz-utils zstd tini \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/layerpack /usr/local/bin/layerpack
RUN ln -s layerpack /usr/local/bin/acropolis
ENV LAYERPACK_HOME=/var/lib/layerpack
ARG PREWARM="node:lts,go:latest,bun:latest,uv:latest,python:3.13"
# The store keeps the downloaded toolchain archives (go, node, bun, uv: ~165 MB, already compressed, so the same
# again in the pushed image); the extracted toolchains are all a build uses.
RUN layerpack prewarm --tools "$PREWARM" && rm -rf /var/lib/layerpack/store
# Image steps (Python, Ruby, PHP, Java, .NET, Elixir) put an overlayfs upper dir under work/, and the kernel
# refuses one on the container's own overlayfs root: the volume keeps it on the host filesystem.
VOLUME /var/lib/layerpack/work
# Runs as root on purpose: builds need mount and PID namespaces and overlayfs (CAP_SYS_ADMIN), and write
# layers with the app's ownership. Isolation comes from one throwaway container per build.
# tini as PID 1 forwards SIGTERM and reaps orphans of unisolated build steps.
ENTRYPOINT ["/usr/bin/tini", "--", "layerpack"]
