#!/usr/bin/env bash
# Writes contrib/appimage/FFMPEG-NOTICES.txt: where the source of the AppImage's ffmpeg is, and the
# licenses of it and of the libraries linked into it. Run it when FFMPEG_VERSION in
# scripts/appimage.sh moves, read what changed, and commit the result. Needs the network, git and
# curl. Nothing it downloads is run.
#
# The ffmpeg is jellyfin-ffmpeg's portable build, whose archive has no license file. Its source names
# the repository and the commit of every library the build links, in builder/scripts.d: the license
# files are taken from those commits. A library without one stops this: add its file to `extra`.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
version=$(sed -n 's/^FFMPEG_VERSION=//p' "$root/scripts/appimage.sh")
url=https://github.com/jellyfin/jellyfin-ffmpeg
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mkdir "$work/ffmpeg" "$work/texts"
curl -fsSL --retry 5 "$url/archive/refs/tags/v$version.tar.gz" | tar -xz -C "$work/ffmpeg" --strip-components=1

# Scripts of libraries the linux64-gpl build does not link: other platforms' (mingw, Ne10, rkmpp,
# rkrga), one turned off (mfx), and those whose headers it needs only (X11, libva, libdrm: the host's
# are loaded when a device is opened).
unused='/10-|/45-x11/|/50-vaapi/|ne10|rkmpp|rkrga|mfx'

# License files to take beside the ones at the top of a repository, of code it carries that is linked
# too. Of those at the top, the GPL texts xz and gmp carry for parts not linked are left out.
extra() {
  case $1 in
    freetype) echo docs/FTL.TXT ;;
    libvpx) echo third_party/libyuv/LICENSE third_party/x86inc/LICENSE ;;
    openmpt) echo include/minimp3/LICENSE include/miniz/LICENSE ;;
    nv-codec-headers) echo include/ffnvcodec/nvEncodeAPI.h ;;
    shaderc) echo third_party/LICENSE.glslang third_party/LICENSE.spirv-tools ;;
    SVT-AV1) echo third_party/fastfeat/LICENSE third_party/safestringlib/LICENSE ;;
    x265) echo source/dynamicHDR10/LICENSE.txt source/dynamicHDR10/json11/LICENSE.txt ;;
  esac
}

# The words of a file: the copies of one license differ in their line breaks.
words() {
  tr -d '[:space:]\f' <"$1" | sha256sum
}

# text <library> <file> <label>: adds the file to the texts, or the name of the one it repeats.
declare -A seen
seen[$(words "$root/LICENSE")]="Ferrofin's LICENSE"
text() {
  local sum
  sum=$(words "$2")
  if [ -n "${seen[$sum]:-}" ]; then
    printf -- '---- %s: the same text as %s\n\n' "$3" "${seen[$sum]}"
    return
  fi
  seen[$sum]="$1's $3"
  printf -- '---- %s\n\n' "$3"
  case $2 in
    *.h) sed '/\*\//q' "$2" ;; # its license is its first comment
    *) tr -d '\r\f' <"$2" ;;
  esac
  printf '\n'
}

heading() {
  local rule
  rule=$(printf '=%.0s' {1..80})
  printf '%s\n%s\n%s\n\n' "$rule" "$1" "$rule"
}

# library <name> <repository> <commit>
library() {
  local dir=$work/$1 files file
  [ ! -e "$dir" ] || return 0
  mkdir "$dir"
  case $2 in
    https://svn.*) # LAME: the file at that revision, over HTTP
      curl -fsSL --retry 5 -o "$dir/COPYING" "${2/\/trunk/\/!svn\/bc\/$3\/trunk}/COPYING" ;;
    *)
      git init -q "$dir"
      git -C "$dir" fetch -q --depth 1 "$2" "$3"
      git -C "$dir" -c advice.detachedHead=false checkout -q FETCH_HEAD ;;
  esac
  files=$(find "$dir" -maxdepth 1 -type f -printf '%f\n' | LC_ALL=C sort | sed -n -E \
    '/^COPYING\.?L?GPLv|^COPYINGv|^license-checker/d; /^(licen[sc]e|copying|copyright|notice|patents)/Ip')
  files="$files $(extra "$1")"
  [ -n "${files// /}" ] || { echo "ffmpeg-notices.sh: $1 ($2) has no license file: see extra()" >&2; exit 1; }
  printf '  %-20s %-41s %s\n' "$1" "$3" "$2" >>"$work/list"
  heading "$1" >>"$work/texts/all"
  for file in $files; do text "$1" "$dir/$file" "$file" >>"$work/texts/all"; done
}

# submodule <library> <path>: the repository and commit of one of its git submodules.
submodule() {
  library "$(basename "$2")" "$(git config -f "$work/$1/.gitmodules" "submodule.$2.url")" \
    "$(git -C "$work/$1" rev-parse "HEAD:$2")"
}

heading jellyfin-ffmpeg >"$work/texts/all"
for file in LICENSE.md COPYING.LGPLv2.1 debian/copyright; do
  text jellyfin-ffmpeg "$work/ffmpeg/$file" "$file" >>"$work/texts/all"
done
scripts=$work/ffmpeg/builder/scripts.d
while read -r script; do
  for n in '' 2; do
    repo=$(sed -n "s/^SCRIPT_REPO$n=\"\(.*\)\"$/\1/p" "$scripts/$script")
    commit=$(sed -n -E "s/^SCRIPT_(COMMIT|REV)$n=\"(.*)\"$/\2/p" "$scripts/$script")
    [ -z "$repo" ] || library "$(basename "$repo" .git)" "$repo" "$commit"
  done
done < <(cd "$scripts" && find . -name '*.sh' | grep -v -E "$unused" | LC_ALL=C sort)
# Code those libraries take from elsewhere. Their other submodules are for tests, or generate code.
submodule libplacebo 3rdparty/fast_float
submodule zimg graphengine
library SPIRV-Headers https://github.com/KhronosGroup/SPIRV-Headers.git \
  "$(sed -n "s/.*'spirv_headers_revision': '\(.*\)'.*/\1/p" "$work/shaderc/DEPS")"
# What loads the host's libraries; the build takes its newest commit.
library Implib.so https://github.com/yugr/Implib.so master

{
  cat <<EOF
Third-party notices of the ffmpeg in the AppImage

A Ferrofin AppImage carries ffmpeg and ffprobe, in usr/lib/jellyfin-ffmpeg, from Jellyfin's portable
build of jellyfin-ffmpeg $version, as that project published it:

  $url/releases/tag/v$version

They are covered by the GNU General Public License, version 3 or later, whose text is Ferrofin's own
LICENSE. Their source, with Jellyfin's changes (debian/patches) and the scripts that build them
(builder), is

  $url/archive/refs/tags/v$version.tar.gz

The libraries built into them, some as headers only, are listed here with the commit that build takes
from each, as its builder/scripts.d names them (of Implib.so, the newest on the day of the build). Their
notices are below. GCC's own libraries, libgcc and libstdc++, are linked in too, under the GNU General
Public License with the GCC Runtime Library Exception. The graphics drivers' libraries (libva, libdrm,
NVIDIA's and Intel's) are not inside: ffmpeg loads the ones installed on the host.

EOF
  cat "$work/list"
  printf '\n'
  cat "$work/texts/all"
} >"$root/contrib/appimage/FFMPEG-NOTICES.txt"
echo "$root/contrib/appimage/FFMPEG-NOTICES.txt"
