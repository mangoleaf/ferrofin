#!/usr/bin/env bash
# Packs a built x86_64 ferrofin-server into an AppImage: one file that runs on most Linux desktops
# without installing anything, beside the release tarball. It carries what the tarball carries,
# the binary and its license files (LICENSE, copyright, THIRD-PARTY-NOTICES.txt), plus the
# .desktop entry and icon an AppImage needs. Like the tarball, it brings neither ffmpeg nor the
# jellyfin-web client: docs/INSTALL.md says where the server finds them.
#
#   scripts/appimage.sh <ferrofin-server> <output directory>
#
# Writes ferrofin-<version>-x86_64.AppImage and its .sha256 into the output directory, the version
# being what the binary's --version names (the release tag, in release.yml). Needs mksquashfs
# (squashfs-tools), curl and target/THIRD-PARTY-NOTICES.txt (scripts/third-party-notices.sh).
#
# The runtime, the small program at the head of every AppImage that mounts the rest, is the
# release of AppImage/type2-runtime pinned below by tag and SHA-256, downloaded once into
# ${XDG_CACHE_HOME:-~/.cache}/ferrofin-appimage and checked on every run. Moving the pin: take
# RUNTIME_SHA256 from the release's own asset list
# (`gh api repos/AppImage/type2-runtime/releases/tags/<tag>`, the digest of runtime-x86_64).
set -euo pipefail

RUNTIME_TAG=20251108
RUNTIME_SHA256=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d

die() {
  echo "appimage.sh: $*" >&2
  exit 1
}

[ $# -eq 2 ] || die "usage: scripts/appimage.sh <ferrofin-server> <output directory>"
bin=$1
dist=$2
root="$(cd "$(dirname "$0")/.." && pwd)"
notices=$root/target/THIRD-PARTY-NOTICES.txt

[ -f "$bin" ] || die "$bin: no such file"
# ELF, 64-bit, and e_machine (bytes 18-19, little-endian) 0x3e: x86-64. The runtime is x86_64 only.
[ "$(od -An -tx1 -N5 "$bin" | tr -d ' \n')" = 7f454c4602 ] \
  && [ "$(od -An -tx1 -j18 -N2 "$bin" | tr -d ' \n')" = 3e00 ] \
  || die "$bin is not an x86_64 Linux binary"
[ -s "$notices" ] || die "$notices is missing: run scripts/third-party-notices.sh first"
command -v mksquashfs >/dev/null || die "mksquashfs is missing: install squashfs-tools"

sha256() {
  sha256sum "$1" | cut -d' ' -f1
}

cache=${XDG_CACHE_HOME:-$HOME/.cache}/ferrofin-appimage
runtime=$cache/runtime-x86_64-$RUNTIME_TAG
mkdir -p "$cache"
if [ ! -f "$runtime" ] || [ "$(sha256 "$runtime")" != "$RUNTIME_SHA256" ]; then
  rm -f "$runtime"
  curl -fsSL --retry 5 --retry-all-errors -o "$runtime.partial" \
    "https://github.com/AppImage/type2-runtime/releases/download/$RUNTIME_TAG/runtime-x86_64"
  if [ "$(sha256 "$runtime.partial")" != "$RUNTIME_SHA256" ]; then
    rm -f "$runtime.partial"
    die "the downloaded runtime does not have the pinned SHA-256 ($RUNTIME_SHA256): not packing"
  fi
  mv "$runtime.partial" "$runtime"
fi

version=$("$bin" --version | awk '{ print $NF }')
[ -n "$version" ] || die "$bin --version names no version"
name=ferrofin-$version-x86_64.AppImage

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app=$work/Ferrofin.AppDir
mkdir -p "$app/usr/bin" "$app/usr/share/applications" "$app/usr/share/doc/ferrofin"
install -m 755 "$bin" "$app/usr/bin/ferrofin-server"
ln -s usr/bin/ferrofin-server "$app/AppRun"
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
install -m 644 "$root/LICENSE" "$root/contrib/debian/copyright" "$notices" "$app/usr/share/doc/ferrofin/"

mksquashfs "$app" "$work/squashfs" -root-owned -noappend -comp zstd -quiet -no-progress >/dev/null
cat "$runtime" "$work/squashfs" >"$work/$name"
chmod 755 "$work/$name"
# The AppImage has to start the binary it carries. Extracted, not mounted: CI runners may have no FUSE.
packed=$(APPIMAGE_EXTRACT_AND_RUN=1 "$work/$name" --version)
[ "$packed" = "$("$bin" --version)" ] || die "the AppImage answers '$packed', not what $bin does"

mkdir -p "$dist"
mv "$work/$name" "$dist/$name"
(cd "$dist" && sha256sum "$name" >"$name.sha256")
echo "$dist/$name"
