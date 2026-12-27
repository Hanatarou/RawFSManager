#!/bin/bash
# Kernel judge of the writes through an md array: the program writes files
# into arrays made by tools/make_md_linux.sh (test md_judge_prepare), then the
# Linux kernel assembles the members, must find the array clean with no parity
# or mirror mismatch (a `check` pass), and every file must read back with the
# hash the program recorded. Needs root, loop devices, mdadm, e2fsck, cargo.
# Where this machine's kernel has no md (some build machines), the check runs
# inside the test virtual machine (tools/vm2) on the images made here.
# Usage: tools/judge_md.sh [WORKDIR]   (--check DIR: only the kernel part)
set -e
for t in mdadm e2fsck losetup sha256sum; do
  command -v $t >/dev/null || { echo "skipping: $t is missing"; exit 0; }
done
[ "$(id -u)" = 0 ] || { echo "skipping: needs root"; exit 0; }
HERE="$(cd "$(dirname "$0")" && pwd)"; ROOT="$(dirname "$HERE")"
MD=/dev/md/rawfs_judge
loops=()
if [ "${1:-}" = --check ]; then
  J=$2
else
  command -v cargo >/dev/null || { echo "skipping: cargo is missing"; exit 0; }
  J=${1:-$(mktemp -d /tmp/mdjudge.XXXXXX)}; mkdir -p "$J"; J=$(realpath "$J")
  rm -rf "${J:?}"/*
  (cd "$ROOT" && MD_JUDGE_DIR=$J cargo test --test all md_raid::md_judge_prepare -- --ignored --nocapture)
  if [ ! -d /sys/module/md_mod ] && ! modprobe md_mod 2>/dev/null; then
    vm=${RAWFS_WORK:-$ROOT/.base-work}/vm2/vmq.sh
    [ -x "$vm" ] || { echo "skipping: this kernel has no md and there is no test VM"; exit 0; }
    printf '#!/bin/sh\nexec bash %q --check %q\n' "$HERE/judge_md.sh" "$J" > "$J/job.sh"; chmod +x "$J/job.sh"
    rc=0; "$vm" "$J/job.sh" || rc=$?
    [ -n "${1:-}" ] || rm -rf "$J"
    exit $rc
  fi
fi
cleanup() {
  umount /tmp/mdjudge-mnt 2>/dev/null || true
  mdadm --stop "$MD" 2>/dev/null || true
  for l in "${loops[@]}"; do losetup -d "$l" 2>/dev/null || true; done
  rm -rf /tmp/mdjudge-mnt
}
trap cleanup EXIT
fail=0; n=0
for dir in "$J"/*/; do
  [ -f "$dir/expect" ] || continue
  n=$((n+1))
  tag=$(basename "$dir")
  loops=()
  for img in $(ls "$dir"m*.img | sort -V); do loops+=("$(losetup -f --show "$img")"); done
  mdadm --assemble --run "$MD" "${loops[@]}" >/dev/null
  if [ -e /sys/block/$(basename "$(readlink -f $MD)")/md/sync_action ]; then
    s=/sys/block/$(basename "$(readlink -f $MD)")/md
    echo check > $s/sync_action
    while [ "$(cat $s/sync_action)" != idle ]; do sleep 0.2; done
    mm=$(cat $s/mismatch_cnt)
    [ "$mm" = 0 ] || { echo "FAIL $tag: mismatch_cnt=$mm"; fail=1; }
  fi
  e2fsck -fn "$MD" >/dev/null || { echo "FAIL $tag: e2fsck"; fail=1; }
  mkdir -p /tmp/mdjudge-mnt; mount -o ro "$MD" /tmp/mdjudge-mnt
  while read -r name sum; do
    got=$(sha256sum "/tmp/mdjudge-mnt$name" | cut -d' ' -f1)
    [ "$got" = "$sum" ] || { echo "FAIL $tag: $name"; fail=1; }
  done < "$dir/expect"
  umount /tmp/mdjudge-mnt
  mdadm --stop "$MD"
  for l in "${loops[@]}"; do losetup -d "$l"; done
  loops=()
  echo "checked $tag"
done
[ $n -gt 0 ] || { echo "FAIL: no array to check"; fail=1; }
[ "${1:-}" = --check ] || [ -n "${1:-}" ] || rm -rf "$J"
exit $fail
