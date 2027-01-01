#!/usr/bin/env bats
# Tests for scripts/appimage.sh. Each test runs the script in a throwaway tree with a fake `curl`
# and an empty cache, so nothing is downloaded or packed: what is asserted is what the script
# refuses, and that a refusal leaves no AppImage behind.

setup() {
  TREE="$BATS_TEST_TMPDIR/tree"
  mkdir -p "$TREE/scripts" "$TREE/target" "$BATS_TEST_TMPDIR/bin"
  cp "$BATS_TEST_DIRNAME/../appimage.sh" "$TREE/scripts/"
  echo "notices" >"$TREE/target/THIRD-PARTY-NOTICES.txt"
  TAG=$(sed -n 's/^RUNTIME_TAG=//p' "$TREE/scripts/appimage.sh")
  export XDG_CACHE_HOME="$BATS_TEST_TMPDIR/cache"
  export CALLS="$BATS_TEST_TMPDIR/calls"
  DIST="$BATS_TEST_TMPDIR/dist"
  # Writes something that is not the runtime to the -o file, as a tampered mirror would.
  cat >"$BATS_TEST_TMPDIR/bin/curl" <<'FAKE'
#!/bin/sh
echo "$*" >>"$CALLS"
while [ $# -gt 0 ]; do
  [ "$1" = -o ] && out=$2
  shift
done
echo "not the runtime" >"$out"
FAKE
  # Present, so the tests do not depend on squashfs-tools; never reached.
  printf '#!/bin/sh\nexit 1\n' >"$BATS_TEST_TMPDIR/bin/mksquashfs"
  chmod +x "$BATS_TEST_TMPDIR/bin/curl" "$BATS_TEST_TMPDIR/bin/mksquashfs"
  PATH="$BATS_TEST_TMPDIR/bin:$PATH"
}

# An ELF header for a 64-bit binary of the given e_machine (two bytes, little-endian, as \x escapes).
elf() {
  printf '\177ELF\002\001\001\000\000\000\000\000\000\000\000\000\002\000%b' "$2" >"$1"
  head -c 64 /dev/zero >>"$1"
}

@test "a runtime download with another checksum is refused and nothing is packed" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\076\000'
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"does not have the pinned SHA-256"* ]]
  [[ "$(cat "$CALLS")" == *"/releases/download/$TAG/runtime-x86_64" ]]
  # Neither the bad download nor an AppImage stays: the next run downloads again.
  [ -z "$(ls -A "$XDG_CACHE_HOME/ferrofin-appimage")" ]
  [ ! -e "$DIST" ]
}

@test "a binary for another architecture is refused before any download" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\267\000' # aarch64
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"is not an x86_64 Linux binary"* ]]
  [ ! -e "$CALLS" ]
  [ ! -e "$DIST" ]
}

@test "without the third-party notices nothing is downloaded" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\076\000'
  rm "$TREE/target/THIRD-PARTY-NOTICES.txt"
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"run scripts/third-party-notices.sh first"* ]]
  [ ! -e "$CALLS" ]
}

@test "a missing argument is refused" {
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server"
  [ "$status" -eq 1 ]
  [[ "$output" == *usage* ]]
}
