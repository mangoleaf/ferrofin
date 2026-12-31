# Release image of the Ferrofin server:
#   - the ferrofin-server binary (built from this workspace),
#   - ffmpeg/ffprobe (scan probes with ffprobe, transcode needs ffmpeg),
#   - 7z with Debian's non-free RAR plugin (7zip-rar), which reads RAR comic covers,
#   - jellyfin-web (served at /web).
#
# A plain `docker build .` is fully self-contained: the `web-build` and
# `runtime-build` stages below build jellyfin-web and the ffmpeg runtime from
# public sources. CI keeps its fast path by overriding WEB_IMAGE/RUNTIME_IMAGE
# with prebuilt base images (ci/web.Dockerfile, ci/runtime.Dockerfile — same
# contents, baked once); BuildKit then skips the unused local stages entirely.
# NOTE: kaniko does NOT skip unused stages by default — the CI service-image
# build MUST pass `--skip-unused-stages=true` or it rebuilds jellyfin-web from
# source every release (see .gitlab-ci.yml).
ARG WEB_IMAGE=web-build
ARG RUNTIME_IMAGE=runtime-build

# ── jellyfin-web, built from source (skipped when CI passes WEB_IMAGE) ──
# When this moves, re-check the logo files the JavaScript Injector replaces against
# the new build's /web listing (crates/ferrofin-extensions/src/javascript_injector/logo.rs):
# a renamed file is no longer replaced, with no error.
ARG JELLYFIN_WEB_VERSION=12.4
FROM node:24-trixie AS web-source
ARG JELLYFIN_WEB_VERSION
# webpack's production build is memory-hungry; give Node headroom.
ENV NODE_OPTIONS=--max-old-space-size=4096
WORKDIR /web
# jellyfin-web pulls a couple of deps from github.com archive URLs that ECONNRESET;
# raise npm's fetch retries and retry `npm ci` so a transient blip doesn't fail the build.
#
# JELLYFIN_VERSION becomes the bundle's build version (__JF_BUILD_VERSION__), which
# is also the buster of the query cache jellyfin-web saves in the browser: unset, it
# is "Release" forever and a saved cache outlives every upgrade. Jellyfin's own
# image sets it to the web version too, so the cache drops whenever the bundled
# jellyfin-web changes (not on a Ferrofin release that keeps the same web version).
# Keep this in sync with ci/web.Dockerfile.
RUN git clone --depth 1 --branch "v${JELLYFIN_WEB_VERSION}" \
      https://github.com/jellyfin/jellyfin-web.git . \
 && npm config set fetch-retries 5 fetch-retry-mintimeout 20000 fetch-retry-maxtimeout 120000 \
 && n=0; until npm ci --no-audit --no-fund; do \
      n=$((n+1)); [ "$n" -ge 5 ] && echo "npm ci failed after $n attempts" && exit 1; \
      echo "npm ci failed, retry $n/5 after 15s"; sleep 15; \
    done \
 && JELLYFIN_VERSION="${JELLYFIN_WEB_VERSION}" npm run build:production
FROM scratch AS web-build
COPY --from=web-source /web/dist /dist

# ── ffmpeg runtime base (skipped when CI passes RUNTIME_IMAGE) ──────────
# jellyfin-ffmpeg over Debian's ffmpeg: SIMD single-pass tonemapping and a
# current libx264 — the difference on 4K HDR transcode start times. It is also
# built --enable-chromaprint, which is what the intro skipper fingerprints
# with; libchromaprint-tools would add an unused fpcalc fallback and Debian's
# separate FFmpeg libraries. Keep this runtime in sync with ci/runtime.Dockerfile.
# curl and gnupg are only needed to import the repository key; purge them and
# their unused dependencies in the installation layer.
# 7z reads RAR comic covers; Debian ships its RAR decoders in 7zip-rar, from the
# non-free component. Ferrofin runs 7z as a separate program and links nothing.
FROM debian:trixie-slim AS runtime-build
# Intel OpenCL Tone mapping dependencies (same pinned releases as the official
# jellyfin/jellyfin image). jellyfin-ffmpeg8 advertises the OpenCL hwaccel and
# tonemap_opencl filter, so Ferrofin selects the OpenCL tone-mapping chain
# (opencl=ocl@va) for HDR sources on Intel; without the ICD ffmpeg exits with
# "Failed to get number of OpenCL platforms: -1001 / No such device".
# https://github.com/intel/compute-runtime/releases
ARG GMMLIB_VER=22.10.0
# >= Gen12 graphics (current)
ARG IGC2_VER=2.41.5
ARG IGC2_BUILD=22716
ARG NEO_VER=26.35.39758.10
# <= Gen11 graphics (legacy)
ARG IGC1_LEGACY_VER=1.0.17537.24
ARG NEO_LEGACY_VER=24.35.30872.36

RUN sed -i 's/^Components: main$/Components: main non-free/' /etc/apt/sources.list.d/debian.sources \
 && apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gnupg \
 && curl -fsSL https://repo.jellyfin.org/jellyfin_team.gpg.key \
      | gpg --dearmor -o /usr/share/keyrings/jellyfin.gpg \
 && echo "deb [signed-by=/usr/share/keyrings/jellyfin.gpg] https://repo.jellyfin.org/debian trixie main" \
      > /etc/apt/sources.list.d/jellyfin.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends jellyfin-ffmpeg8 7zip 7zip-rar \
 && ln -s /usr/lib/jellyfin-ffmpeg/ffmpeg /usr/local/bin/ffmpeg \
 && ln -s /usr/lib/jellyfin-ffmpeg/ffprobe /usr/local/bin/ffprobe \
 && if [ "$(dpkg --print-architecture)" = "amd64" ]; then \
      mkdir /tmp/intel-compute-runtime && cd /tmp/intel-compute-runtime \
      && curl -fsSLO https://github.com/intel/compute-runtime/releases/download/${NEO_VER}/libigdgmm12_${GMMLIB_VER}_amd64.deb \
      && curl -fsSLO https://github.com/intel/intel-graphics-compiler/releases/download/v${IGC2_VER}/intel-igc-core-2_${IGC2_VER}+${IGC2_BUILD}_amd64.deb \
      && curl -fsSLO https://github.com/intel/intel-graphics-compiler/releases/download/v${IGC2_VER}/intel-igc-opencl-2_${IGC2_VER}+${IGC2_BUILD}_amd64.deb \
      && curl -fsSLO https://github.com/intel/compute-runtime/releases/download/${NEO_VER}/intel-opencl-icd_${NEO_VER}-0_amd64.deb \
      && curl -fsSLO https://github.com/intel/intel-graphics-compiler/releases/download/igc-${IGC1_LEGACY_VER}/intel-igc-core_${IGC1_LEGACY_VER}_amd64.deb \
      && curl -fsSLO https://github.com/intel/intel-graphics-compiler/releases/download/igc-${IGC1_LEGACY_VER}/intel-igc-opencl_${IGC1_LEGACY_VER}_amd64.deb \
      && curl -fsSLO https://github.com/intel/compute-runtime/releases/download/${NEO_LEGACY_VER}/intel-opencl-icd-legacy1_${NEO_LEGACY_VER}_amd64.deb \
      && apt-get install -y --no-install-recommends -f ./*.deb \
      && cd / && rm -rf /tmp/intel-compute-runtime \
    ; fi \
 && apt-get purge -y --auto-remove -o APT::AutoRemove::RecommendsImportant=false curl gnupg \
 && rm -rf /var/lib/apt/lists/*

# ── prebuilt-or-local indirection ───────────────────────────────────────
FROM ${WEB_IMAGE} AS web

# ── server binary ───────────────────────────────────────────────────────
# The image names the minor line: the official image trails a Rust patch release by days, and
# rust-toolchain.toml names the exact compiler (scripts/ci-config-check.sh checks both).
FROM rust:1.100-trixie AS build
# cmake builds libjpeg-turbo (scripts/libjpeg-turbo.sh, below), and nasm assembles its
# x86-64 SIMD (the script fails the build without it; arm64 uses Neon intrinsics).
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake nasm \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# rustup installs the compiler rust-toolchain.toml names at its first use below, in a cached layer
# rather than in the server build's, so the tools and the server are built by the pinned compiler.
COPY rust-toolchain.toml rust-toolchain.toml
# cargo-auditable embeds the crate list in the binary (a .dep-v0 section) for `cargo audit bin`
# and image scanners; release.yml installs the same version. Before COPY, so a rebuild keeps it.
RUN cargo install --locked cargo-auditable@0.7.8
# cargo-about writes the third-party notices the image ships, as for the .deb and the release
# archives (scripts/third-party-notices.sh); ci.yml and release.yml install the same version. Its
# binary is behind the crate's `cli` feature.
RUN cargo install --locked --features cli cargo-about@0.9.3
# The libjpeg-turbo the binary links statically: the official release the script pins, checks and
# builds beside itself, in scripts/libjpeg-turbo.sh.out, which the build context never carries
# (.dockerignore). Before `COPY . .`, so a source change does not build it again.
COPY scripts/libjpeg-turbo.sh scripts/libjpeg-turbo.sh
RUN scripts/libjpeg-turbo.sh
COPY . .
# .git is excluded from the build context, so bake the release version in from
# the same SERVICE_VERSION build-arg CI already passes (empty for a local build,
# which ferrofin-health's build.rs treats as unset → crate version fallback).
ARG SERVICE_VERSION=
ENV FERROFIN_GIT_DESCRIBE=${SERVICE_VERSION}
# Strip the container binary while leaving local profiling builds unchanged (the record survives).
# What the image ships must link the pinned libjpeg-turbo, whatever the environment offered.
RUN CARGO_PROFILE_RELEASE_STRIP=symbols cargo auditable build --locked --release -p ferrofin-server \
 && scripts/libjpeg-turbo.sh --check target/release/ferrofin-server
RUN scripts/third-party-notices.sh

# ── runtime ─────────────────────────────────────────────────────────────
FROM ${RUNTIME_IMAGE}
COPY --from=build /src/target/release/ferrofin-server /usr/local/bin/ferrofin-server
COPY --from=web /dist /usr/share/ferrofin/web
# The licenses of the binary: Ferrofin's own and the third-party code it is built from.
COPY --from=build /src/contrib/debian/copyright /src/target/THIRD-PARTY-NOTICES.txt /usr/share/doc/ferrofin/
# The release version, passed from CI (--build-arg SERVICE_VERSION=<tag>). The
# binary reports it (falling back to the crate version when unset for local builds).
ARG SERVICE_VERSION=
ENV SERVICE_VERSION=$SERVICE_VERSION
# FERROFIN_WEB_DIR lives OUTSIDE /data on purpose: /data is a mounted volume that
# would shadow anything baked under it.
ENV FERROFIN_DATA_DIR=/data FERROFIN_BIND_ADDR=0.0.0.0 FERROFIN_PORT=8096 \
    FERROFIN_WEB_DIR=/usr/share/ferrofin/web
# Run as a fixed non-root UID (1000, the conventional first-user id media
# containers standardize on). /data is chowned BEFORE the VOLUME declaration so
# anonymous volumes inherit the ownership; bind mounts are the operator's job —
# chown them to 1000:1000 or override with `docker run --user`.
RUN useradd --uid 1000 --user-group --home-dir /data --no-create-home \
      --shell /usr/sbin/nologin ferrofin \
 && mkdir -p /data && chown ferrofin:ferrofin /data
USER ferrofin
# The commit the image was built from, for gates/run to check before it measures anything:
# docker build --build-arg SOURCE_COMMIT="$(git rev-parse HEAD)" -t <image> .
ARG SOURCE_COMMIT=
LABEL org.opencontainers.image.revision=$SOURCE_COMMIT
VOLUME /data
EXPOSE 8096 8920 7359/udp
ENTRYPOINT ["ferrofin-server"]
