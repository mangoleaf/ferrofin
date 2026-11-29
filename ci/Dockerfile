# CI base image: the pinned Rust toolchain plus the tools every Rust CI job needs,
# baked in so lint/coverage don't reinstall them on each pipeline run. Built and
# pushed by the `ci-image` job to $CI_REGISTRY_IMAGE/ci:rust-1.100.1 whenever this
# file or rust-toolchain.toml changes; lint/coverage use it as their `image:`. Keep this in step with
# rust-toolchain.toml; bump the tag (ci:rust-<version>) whenever the toolchain moves.
# The base names the minor line: the official image trails a Rust patch release by days, and
# rust-toolchain.toml names the exact compiler (scripts/ci-config-check.sh checks both).
FROM rust:1.100-trixie

# At the root, rustup takes the compiler rust-toolchain.toml names in every directory without a
# toolchain file of its own, so the target and the tools below go to that compiler, and the jobs'
# checkouts find it installed.
COPY rust-toolchain.toml /rust-toolchain.toml

# The pinned compiler with the components rust-toolchain.toml lists: rustfmt + clippy (lint) and
# llvm-tools-preview (coverage instrumentation). wasm32-wasip2 builds the WASM example plugin
# (crates/ferrofin-wasm's FERROFIN_WASM_GUEST_TESTS=1 end-to-end test — the WIT contract anchor).
RUN rustup toolchain install && rustup target add wasm32-wasip2

# cmake and nasm build libjpeg-turbo, which the lint and coverage jobs do with
# scripts/libjpeg-turbo.sh before they compile (nasm assembles its x86-64 SIMD; the script fails
# the build without it). Same packages as the root Dockerfile.
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake nasm \
 && rm -rf /var/lib/apt/lists/*

# cargo-nextest (test runner) + cargo-llvm-cov (coverage). We deliberately avoid
# cargo-binstall / GitHub release downloads here: those 503 / rate-limit from CI
# runners. cargo-nextest ships an official (Cloudflare-backed) tarball at
# get.nexte.st; cargo-llvm-cov is built from crates.io. Both sidestep github.com.
RUN curl -LsSf --retry 5 --retry-all-errors --proto '=https' --tlsv1.2 \
      https://get.nexte.st/latest/linux \
    | tar zxf - -C "$CARGO_HOME/bin" \
 && cargo install --locked cargo-llvm-cov \
 && rm -rf "$CARGO_HOME/registry"

# The `dependencies` job's tools (cargo-deny, cargo-machete, cargo-about) and the `vet` job's
# cargo-vet, at the versions GitHub's `dependencies` and `vet` jobs pin in ci.yml. Built from
# crates.io for the same reason as cargo-llvm-cov. cargo-about's binary is behind its `cli` feature,
# which the others lack, so it is installed on its own.
RUN cargo install --locked cargo-deny@0.20.2 cargo-machete@0.9.2 cargo-vet@0.10.3 \
 && cargo install --locked --features cli cargo-about@0.9.3 \
 && rm -rf "$CARGO_HOME/registry"

# Smoke-check the tools exist at build time (fails the image build if any is missing).
RUN cargo nextest --version && cargo llvm-cov --version && cargo deny --version && cargo machete --version \
 && cargo vet --version && cargo about --version && rustfmt --version && cargo clippy --version && cmake --version && nasm -v
