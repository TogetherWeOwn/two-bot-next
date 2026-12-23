FROM node:24-bookworm-slim AS stage
RUN apt-get update && apt-get install -y --no-install-recommends iproute2 && rm -rf /var/lib/apt/lists/*

# The production builder (crates/music-worker/Dockerfile) without libdave, with the compiler that rust-toolchain.toml pins.
FROM rust:1.100-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86 AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_TOOLCHAIN=1.100.0
RUN rustup toolchain install --profile minimal "$RUSTUP_TOOLCHAIN"
# One player test runs the Worker under Node.
COPY --from=stage /usr/local/bin/node /usr/local/bin/node
