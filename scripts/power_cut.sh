#!/usr/bin/env bash
# Cuts the power (simulated) right after unpakt says an app is installed or
# removed, and checks that what it said is still true afterwards.
#
#   sudo scripts/power_cut.sh target/debug/unpakt
#
# Works on an ext4 image in a temporary directory: the kernel's shutdown ioctl
# drops everything that was not flushed, then the image is mounted again.
# Needs root, loop devices, mkfs.ext4 and python3.
set -euo pipefail

unpakt=$(realpath "$1")
work=$(mktemp -d)
mnt=$work/mnt
trap 'mountpoint -q "$mnt" && umount "$mnt"; rm -rf "$work"' EXIT
mkdir "$mnt"

check() { # check <what> <command...>
  local what=$1
  shift
  "$@" || { echo "FAILED CHECK: $what" >&2; exit 1; }
  echo "ok   $what"
}

build() { # build <version>: a tarball with one program and a few data files
  local dir=$work/src-$1/pcapp n
  mkdir -p "$dir/bin" "$dir/lib"
  printf '#!/bin/sh\necho %s\n' "$1" >"$dir/bin/pcapp"
  chmod 755 "$dir/bin/pcapp"
  for n in 1 2 3 4 5; do head -c 200000 /dev/urandom >"$dir/lib/$n.dat"; done
  tar -C "$work/src-$1" -czf "$work/pcapp-$1.tar.gz" pcapp
}

start() { # a fresh, empty home on its own filesystem
  truncate -s 200M "$work/disk"
  mkfs.ext4 -qF "$work/disk"
  mount -o loop "$work/disk" "$mnt"
  export UNPAKT_ROOT=$mnt/home UNPAKT_PACKAGEKIT=0
  mkdir "$UNPAKT_ROOT"
  sync -f "$mnt"
}

power_cut() {
  python3 - "$mnt" <<'PY'
import fcntl, os, struct, sys
EXT4_IOC_SHUTDOWN, NOLOGFLUSH = 0x8004587D, 2
fcntl.ioctl(os.open(sys.argv[1], os.O_RDONLY), EXT4_IOC_SHUTDOWN, struct.pack("I", NOLOGFLUSH))
PY
  umount "$mnt"
  mount -o loop "$work/disk" "$mnt"
}

apps() { echo "$UNPAKT_ROOT/.local/share/unpakt/apps"; }
intact() { diff -r "$work/src-$1/pcapp" "$(apps)/pcapp/current/"; }
runs() { [ "$("$UNPAKT_ROOT/.local/bin/pcapp")" = "$1" ]; }

build 1.0
start
"$unpakt" add --yes "$work/pcapp-1.0.tar.gz"
power_cut
check "the app is still listed" grep -q pcapp <("$unpakt" list)
check "every installed file survived" intact 1.0
check "its command runs" runs 1.0

"$unpakt" remove --yes pcapp
power_cut
check "a removed app is not listed" test -z "$("$unpakt" list)"
check "a removed app left no files" test ! -e "$(apps)/pcapp"
umount "$mnt"
echo "all checks passed"
