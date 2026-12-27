# Runtime base image — debian-slim + jellyfin-ffmpeg8 and the runtime libs the
# server needs (ffprobe for scan probes, ffmpeg for transcode, chromaprint for
# fingerprinting). Baked ONCE so the service image (root Dockerfile) doesn't
# re-run this ~150-package apt install on every build; it just `FROM`s this.
# Built + pushed by the `runtime-image` CI job to $CI_REGISTRY_IMAGE/ci:runtime-trixie-ffmpeg8,
# rebuilt only when this file changes (else on demand via REBUILD_RUNTIME_IMAGE).
# Bump the tag (ci:runtime-<...>) when the ffmpeg major or the base distro moves.
# Keep this runtime in sync with the root Dockerfile's runtime-build stage.
# Jellyfin FFmpeg supplies chromaprint; libchromaprint-tools would add an unused
# fpcalc fallback and Debian's separate FFmpeg libraries. curl and gnupg are
# only needed to import the repository key and are purged in the same layer.
# 7z reads RAR comic covers; Debian ships its RAR decoders in 7zip-rar, from the
# non-free component. Ferrofin runs 7z as a separate program and links nothing.
FROM debian:trixie-slim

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
