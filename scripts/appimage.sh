#!/usr/bin/env bash
# Packs a built x86_64 ferrofin-server into an AppImage: the whole server in one file, which runs on
# most Linux desktops without being installed. It carries what the release tarball carries, the
# binary and its license files (LICENSE, copyright, THIRD-PARTY-NOTICES.txt), plus the jellyfin-web
# client, Jellyfin's ffmpeg and ffprobe, the .desktop entry and icon an AppImage needs, and the
# notices of that ffmpeg and of the AppImage runtime (contrib/appimage/).
#
#   scripts/appimage.sh <ferrofin-server> <web client directory> <output directory>
#
# The web client is the one our Docker image serves, with its license and the address of its source:
# /usr/share/ferrofin/web in the image (release.yml takes it from there), or <dir>/dist after
#   docker build --target web-build --output type=local,dest=<dir> .
#
# Writes two files into the output directory, each with a .sha256, the version being what the
# binary's --version names (the release tag, in release.yml):
#   ferrofin-<version>-x86_64.AppImage
#   ferrofin-<version>-appimage-sources.tar.gz   the source of the runtime and of libfuse, which it
#                                                links statically and the LGPL covers
# Needs mksquashfs (squashfs-tools), curl, xz and target/THIRD-PARTY-NOTICES.txt
# (scripts/third-party-notices.sh).
#
# The runtime, the small program at the head of every AppImage that mounts the rest, is the
# release of AppImage/type2-runtime pinned below by tag and SHA-256. The ffmpeg is the portable build
# of jellyfin-ffmpeg, pinned the same way: it needs nothing but glibc 2.28, less than the server does.
# These and the two source archives are downloaded once into
# ${XDG_CACHE_HOME:-~/.cache}/ferrofin-appimage and checked on every run.
#
# Moving the runtime's pin: take a dated tag, never `continuous`, whose files are replaced in place.
# RUNTIME_SHA256 is in the release's own asset list
# (`gh api repos/AppImage/type2-runtime/releases/tags/<tag>`, the digest of runtime-x86_64); check
# the .sig beside it against the project's signing key. RUNTIME_COMMIT is the tag's commit, and
# RUNTIME_SOURCE_SHA256 the `sha256sum` of GitHub's archive of it (the URL below). LIBFUSE_VERSION and
# LIBFUSE_SHA256 are in its scripts/common/install-dependencies.sh. Then bring
# contrib/appimage/RUNTIME-NOTICES.txt up to the libraries that build links (src/runtime/Makefile;
# zlib's and zstd's versions are among the binary's `strings`), and docs/SUPPLY_CHAIN.md, which
# records what was checked for the current pin.
#
# Moving ffmpeg's: take the newest release of the line the image installs (jellyfin-ffmpeg8).
# FFMPEG_SHA256 is in the release's asset list
# (`gh api repos/jellyfin/jellyfin-ffmpeg/releases/tags/v<version>`, the digest of
# jellyfin-ffmpeg_<version>_portable_linux64-gpl.tar.xz). Then run scripts/ffmpeg-notices.sh, and
# bring docs/SUPPLY_CHAIN.md up to it.
set -euo pipefail
umask 022 # the modes packed are the ones a user gets

RUNTIME_TAG=20251108
RUNTIME_SHA256=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
RUNTIME_COMMIT=dd6cebedcbddde9c82f89b011e8e1d40b6e43868
RUNTIME_SOURCE_SHA256=f5fec23be76e50e2445ed2d018bac49b367490fc483c62c4637e99ec705d27ba
LIBFUSE_VERSION=3.15.0
LIBFUSE_SHA256=70589cfd5e1cff7ccd6ac91c86c01be340b227285c5e200baa284e401eea2ca0
FFMPEG_VERSION=8.1.4-1
FFMPEG_SHA256=76c57d490b07fdcba9b36f1537350a7dae02fc3680a11563b113e8a3057f3d55

die() {
  echo "appimage.sh: $*" >&2
  exit 1
}

[ $# -eq 3 ] || die "usage: scripts/appimage.sh <ferrofin-server> <web client directory> <output directory>"
bin=$1
web=$2
dist=$3
root="$(cd "$(dirname "$0")/.." && pwd)"
notices=$root/target/THIRD-PARTY-NOTICES.txt
runtime_notices=$root/contrib/appimage/RUNTIME-NOTICES.txt
ffmpeg_notices=$root/contrib/appimage/FFMPEG-NOTICES.txt

[ -f "$bin" ] || die "$bin: no such file"
# ELF, 64-bit, and e_machine (bytes 18-19, little-endian) 0x3e: x86-64. The runtime is x86_64 only.
[[ "$(od -An -tx1 -N20 "$bin" | tr -d ' \n')" == 7f454c4602??????????????????????????3e00 ]] \
  || die "$bin is not an x86_64 Linux binary"
for file in index.html LICENSE SOURCE.txt; do
  [ -s "$web/$file" ] || die "$web/$file is missing: not a web client built by our Dockerfile"
done
[ -s "$notices" ] || die "$notices is missing: run scripts/third-party-notices.sh first"
command -v mksquashfs >/dev/null || die "mksquashfs is missing: install squashfs-tools"
command -v xz >/dev/null || die "xz is missing: install xz-utils"

sha256() {
  sha256sum "$1" | cut -d' ' -f1
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cache=${XDG_CACHE_HOME:-$HOME/.cache}/ferrofin-appimage
mkdir -p "$cache"

# fetch <name> <sha256> <url>: puts the file at $work/<name>, from the cache or the network. The
# copy checked is the copy used, and only a checked one enters the cache.
fetch() {
  [ ! -f "$cache/$1" ] || cp "$cache/$1" "$work/$1"
  if [ -f "$work/$1" ] && [ "$(sha256 "$work/$1")" = "$2" ]; then return; fi
  curl -fsSL --retry 5 --retry-all-errors -o "$work/$1" "$3"
  [ "$(sha256 "$work/$1")" = "$2" ] || die "$3 does not have the pinned SHA-256 ($2): not packing"
  cp "$work/$1" "$cache/$1.$$"
  mv "$cache/$1.$$" "$cache/$1"
}

github=https://github.com
runtime=runtime-x86_64-$RUNTIME_TAG
runtime_source=type2-runtime-$RUNTIME_TAG.tar.gz
libfuse=fuse-$LIBFUSE_VERSION.tar.xz
ffmpeg=jellyfin-ffmpeg_${FFMPEG_VERSION}_portable_linux64-gpl.tar.xz
fetch "$runtime" "$RUNTIME_SHA256" \
  "$github/AppImage/type2-runtime/releases/download/$RUNTIME_TAG/runtime-x86_64"
fetch "$runtime_source" "$RUNTIME_SOURCE_SHA256" \
  "$github/AppImage/type2-runtime/archive/$RUNTIME_COMMIT.tar.gz"
fetch "$libfuse" "$LIBFUSE_SHA256" \
  "$github/libfuse/libfuse/releases/download/fuse-$LIBFUSE_VERSION/$libfuse"
fetch "$ffmpeg" "$FFMPEG_SHA256" \
  "$github/jellyfin/jellyfin-ffmpeg/releases/download/v$FFMPEG_VERSION/$ffmpeg"
# The runtime names the commit it was built from: the source shipped beside it has to be that one.
grep -aqF "type2-runtime/commit/${RUNTIME_COMMIT:0:7}" "$work/$runtime" \
  || die "the pinned runtime was not built from RUNTIME_COMMIT ($RUNTIME_COMMIT): not packing"

version=$("$bin" --version | awk '{ print $NF }')
[ -n "$version" ] || die "$bin --version names no version"
name=ferrofin-$version-x86_64.AppImage
sources=ferrofin-$version-appimage-sources

app=$work/Ferrofin.AppDir
mkdir -p "$app/usr/bin" "$app/usr/lib/jellyfin-ffmpeg" "$app/usr/share/applications" \
  "$app/usr/share/doc/ferrofin" "$app/usr/share/ferrofin/web"
install -m 755 "$bin" "$app/usr/bin/ferrofin-server"
cp -R "$web/." "$app/usr/share/ferrofin/web/"
tar -xJf "$work/$ffmpeg" -C "$app/usr/lib/jellyfin-ffmpeg" ffmpeg ffprobe
# What an AppImage starts. It sets no other FERROFIN_* variable: each one overrides config.toml and
# the dashboard. So ffmpeg goes on PATH, where the server looks when none is configured. exec keeps
# the process the user started, so signals reach the server.
cat >"$app/AppRun" <<'EOF'
#!/bin/sh
here=$(dirname "$(readlink -f "$0")")
export FERROFIN_WEB_DIR="${FERROFIN_WEB_DIR:-$here/usr/share/ferrofin/web}"
export PATH="$here/usr/lib/jellyfin-ffmpeg:$PATH"
exec "$here/usr/bin/ferrofin-server" "$@"
EOF
chmod 755 "$app/AppRun"
cat >"$app/ferrofin.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Ferrofin
Comment=Jellyfin-compatible media server
Exec=ferrofin-server
Icon=ferrofin
Terminal=true
Categories=AudioVideo;Video;
X-AppImage-Version=$version
EOF
chmod 644 "$app/ferrofin.desktop"
cp -p "$app/ferrofin.desktop" "$app/usr/share/applications/"
install -m 644 "$root/docs/assets/ferrofin-logo.png" "$app/ferrofin.png"
ln -s ferrofin.png "$app/.DirIcon"
install -m 644 "$root/LICENSE" "$root/contrib/debian/copyright" "$notices" "$runtime_notices" \
  "$ffmpeg_notices" "$app/usr/share/doc/ferrofin/"

mksquashfs "$app" "$work/squashfs" -root-owned -noappend -comp zstd -quiet -no-progress >/dev/null
# Everything is finished in $out before anything enters the output directory.
out=$work/out
mkdir "$out"
cat "$work/$runtime" "$work/squashfs" >"$out/$name"
chmod 755 "$out/$name"
# The AppImage has to start the binary it carries. Extracted, not mounted: CI runners may have no FUSE.
packed=$(APPIMAGE_EXTRACT_AND_RUN=1 "$out/$name" --version) || die "the AppImage does not start"
[ "$packed" = "$("$bin" --version)" ] || die "the AppImage answers '$packed', not what $bin does"

mkdir "$work/$sources"
cp "$work/$runtime_source" "$work/$libfuse" "$runtime_notices" "$work/$sources/"
tar -czf "$out/$sources.tar.gz" -C "$work" "$sources"

(cd "$out" && for f in *; do sha256sum "$f" >"$f.sha256"; done)
mkdir -p "$dist"
mv "$out"/* "$dist/"
echo "$dist/$name"
