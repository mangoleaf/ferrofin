# jellyfin-web prep image — builds the pinned jellyfin-web ONCE so the service
# image (root Dockerfile) doesn't run npm/webpack on every build; it just
# `COPY --from` this image's /dist. Built + pushed by the `web-image` CI job to
# $CI_REGISTRY_IMAGE/ci:web-<JELLYFIN_WEB_VERSION>-ferrofin1, rebuilt only when this file
# or the patch or version changes (else on demand via REBUILD_WEB_IMAGE).
#
# The final image is FROM scratch and carries only /dist (the built static
# client), so it's a tiny COPY source (~tens of MB, no node/toolchain).
ARG JELLYFIN_WEB_VERSION=12.4
FROM node:24-trixie AS build
ARG JELLYFIN_WEB_VERSION
# webpack's production build is memory-hungry; give Node headroom so CI doesn't OOM.
ENV NODE_OPTIONS=--max-old-space-size=4096
WORKDIR /web
# jellyfin-web pulls a couple of deps straight from github.com archive URLs, which
# ECONNRESET / socket-hang-up from CI. Raise npm's fetch retries and wrap `npm ci`
# in a retry loop so a transient network blip doesn't fail the whole image build.
#
# JELLYFIN_VERSION becomes the bundle's build version (__JF_BUILD_VERSION__), which
# is also the buster of the query cache jellyfin-web saves in the browser: unset, it
# is "Release" forever and a saved cache outlives every upgrade. Jellyfin's own
# image sets it to the web version too, so the cache drops whenever the bundled
# jellyfin-web changes (not on a Ferrofin release that keeps the same web version).
# Keep this in sync with the root Dockerfile.
RUN git clone --depth 1 --branch "v${JELLYFIN_WEB_VERSION}" \
      https://github.com/jellyfin/jellyfin-web.git . \
 && npm config set fetch-retries 5 fetch-retry-mintimeout 20000 fetch-retry-maxtimeout 120000 \
 && n=0; until npm ci --no-audit --no-fund; do \
      n=$((n+1)); [ "$n" -ge 5 ] && echo "npm ci failed after $n attempts" && exit 1; \
      echo "npm ci failed, retry $n/5 after 15s"; sleep 15; \
    done
COPY ci/ferrofin-version.patch /tmp/ferrofin-version.patch
RUN git apply /tmp/ferrofin-version.patch \
 && JELLYFIN_VERSION="${JELLYFIN_WEB_VERSION}" npm run build:production
# build:production emits the static client bundle to /web/dist.
# The client's license, and where its source is, travel with it: every artifact that copies /dist
# passes them on. Keep this in sync with the root Dockerfile.
RUN cp LICENSE /tmp/ferrofin-version.patch dist/ \
 && echo "jellyfin-web ${JELLYFIN_WEB_VERSION}: https://github.com/jellyfin/jellyfin-web/tree/v${JELLYFIN_WEB_VERSION}" \
      > dist/SOURCE.txt \
 && echo "Ferrofin dashboard changes: apply ferrofin-version.patch with git apply before building." >> dist/SOURCE.txt

FROM scratch
COPY --from=build /web/dist /dist
