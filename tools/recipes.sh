#!/usr/bin/env bash
# Recreates the test images, one lane per kind of machine. Output goes to
# $RAWFS_FIXTURES_OUT (default target/images); fixtures/ is never written.
# A recipe that fails does not stop the others; its log stays in $OUT/logs.
#
#   sudo -E env "PATH=$PATH" tools/recipes.sh LANE
#
# LANE: host vm zfs reiser4 freebsd netbsd. macOS recipes run on a Mac
# (.github/workflows/images.yml).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; T="$ROOT/tools"; F="$ROOT/fixtures"; cd "$ROOT"
export RAWFS_WORK="${RAWFS_WORK:-$ROOT/.base-work}"
export RAWFS_FIXTURES_OUT="${RAWFS_FIXTURES_OUT:-$ROOT/target/images}"
OUT="$RAWFS_FIXTURES_OUT"; mkdir -p "$OUT/logs"
FAILED=()

r() { # name command...
  local n=$1 t=$SECONDS; shift
  # a recipe that "skips" made nothing: that is a failure here
  # many recipes go on after an error: a missing file or tool is one too
  if "$@" > "$OUT/logs/$n.log" 2>&1 &&
     ! grep -qE "^skipping|^skip: |can't open file|command not found|MOUNT.?FAILED|^Traceback" "$OUT/logs/$n.log"; then echo "$n: ok ($((SECONDS - t))s)"
  else echo "$n: FAILED ($((SECONDS - t))s), see logs/$n.log"; FAILED+=("$n"); fi
}
vm_up() { [ -x "$RAWFS_WORK/vm2/vmq.sh" ] || bash "$T/vm2/setup.sh" "$RAWFS_WORK/vm2"; }
# in the test machine, which does not see this shell's environment
V() {
  local j rc; j=$(mktemp /tmp/rawfs-vm.XXXXXX.sh)
  printf '#!/bin/sh\nexport RAWFS_FIXTURES_OUT=%q RAWFS_WORK=%q REISERFS_KO=%q\nexec bash %q\n' \
    "$RAWFS_FIXTURES_OUT" "$RAWFS_WORK" "${REISERFS_KO:-}" "$1" > "$j"
  "$RAWFS_WORK/${VM:-vm2}/vmq.sh" "$j"; rc=$?; rm -f "${j:?}"; return $rc
}
# the 5.15 machine (classic HFS, ReiserFS: tools/vm2/setup_old.sh)
old_up() { [ -f "$RAWFS_WORK/vm515/reiserfs.ko" ] || bash "$T/vm2/setup_old.sh" "$RAWFS_WORK/vm515"; }
old_stop() { [ ! -e "$RAWFS_WORK/vm515/q/READY" ] || touch "$RAWFS_WORK/vm515/q/STOP"; }
reiserfs() { VM=vm515 REISERFS_KO="$RAWFS_WORK/vm515/reiserfs.ko" V "$F/reiserfs/gen.sh"; }
# The general recipes (tools/make_test_images*.sh) name some images as a
# family's gen.sh does, so they get their own folder.
extra() { RAWFS_FIXTURES_OUT="$OUT/extra" "$@"; }
apfsprogs() {
  local d="$RAWFS_WORK/ref/apfs/apfsprogs"
  [ -x "$d/apfsck/apfsck" ] && [ -x "$d/apfs-snap/apfs-snap" ] && return 0
  [ -d "$d" ] || git clone -q --depth 1 https://github.com/linux-apfs/apfsprogs "$d" || return 1
  make -C "$d/apfsck" && make -C "$d/mkapfs" && make -C "$d/apfs-snap"
}
# the guest makes the plain images, the host adds the LUKS layer
luks_zfs() {
  V "$T/make_luks_zfs_linux.sh" || return 1
  local d="$OUT/luks" i
  "$T/luks_wrap.sh" "$d/luks-zfs-0.img" "$d/luks-zfs-plain-0.img" "$d/luks-zfs-1.img" "$d/luks-zfs-plain-1.img" &&
  for i in 0 1; do gzip -9f "$d/luks-zfs-$i.img" && rm -f "$d/luks-zfs-plain-$i.img" || return 1; done
}
# a script made to be run.sh of a FreeBSD job
bsd() {
  local j; j=$(mktemp -d /tmp/rawfs-bsd.XXXXXX)
  cp "$T/$1" "$j/run.sh" && "$T/fbsd_job.sh" "$j" && mkdir -p "$OUT/ufs" && cp -r "$j/res/." "$OUT/ufs/"
  local rc=$?; rm -rf "${j:?}"; return $rc
}

case "${1:-}" in
  host)
    for d in btrfs romfs container-dmg container-forensic container-qcow container-vhd; do
      r "$d" bash "$F/$d/gen.sh"
    done
    r luks bash "$T/make_luks_fixtures.sh"
    r luks-btrfs bash "$T/make_luks_btrfs_multi.sh"
    r bzip2-randomised python3 -I "$T/make_bzip2_randomised.py"
    r test-images extra bash "$T/make_test_images.sh" ;;
  vm)
    r machine vm_up && r apfsprogs apfsprogs
    for d in apfs f2fs hfsplus undelete-btrfs undelete-f2fs undelete-xfs; do
      r "$d" bash "$F/$d/gen.sh"
    done
    r xfs V "$F/xfs/gen.sh"
    r machine-old old_up
    r hfs env LINUX_JOB="$RAWFS_WORK/vm515/vmq.sh" bash "$F/hfs/gen.sh"
    r reiserfs reiserfs
    old_stop
    for s in dirty_f2fs dirty_f2fs_cf dirty_xfs ext4_fc_linux btrfs_log_linux \
             test_images_apfs_multi test_images_apfs_snap; do
      r "$s" bash "$T/make_$s.sh"
    done
    for s in f2fs_zoned_linux xfs_quota_linux xfs_quota_v4_linux xfs_rt_linux xfs_rtg_linux; do
      r "$s" V "$T/make_$s.sh"
    done
    # in the test machine: its kernel has the dm, md and vdo targets
    for d in lvm lvm_cow md vdo; do r "$d" V "$F/$d/gen.sh"; done
    for s in crypt_fixtures crypt_cf crypt_pw; do r "$s" V "$T/make_${s}_linux.sh"; done
    for s in apfs f2fs xfs; do r "test-images-$s" extra bash "$T/make_test_images_$s.sh"; done
    r test-images-hfsplus extra bash "$T/make_test_images_hfsplus.sh" ;;
  zfs)
    r machine vm_up && r zfs-module bash "$T/vm2/build_zfs.sh" "$RAWFS_WORK/vm2"
    r zfs bash "$F/zfs/gen.sh"
    r test-images-zfs extra bash "$T/make_test_images_zfs.sh"
    for s in class clone feat multivdev quota resume zil; do r "zfs-$s" V "$T/make_zfs_${s}_linux.sh"; done
    r crypt-zfs V "$T/make_crypt_zfs_linux.sh"
    r luks-zfs luks_zfs
    r undelete-zfs bash "$F/undelete-zfs/gen.sh" ;;
  reiser4) r reiser4 bash "$F/reiser4/gen.sh" ;;
  freebsd)
    r ufs bash "$F/ufs/gen.sh"
    r ufs-bsdlabel bash "$F/ufs/gen-bsdlabel.sh"
    r test-images-ufs extra bash "$T/make_test_images_ufs.sh"
    for s in acl nfs4 gjournal; do r "ufs-$s" bsd "make_ufs_${s}_freebsd.sh"; done ;;
  netbsd)
    r nbsd-live bash "$T/nbsd_prep_live.sh"
    r undelete-ufs bash "$F/undelete-ufs/gen.sh"
    r nbsd162-prep bash "$T/nbsd162_prep.sh"
    for s in old wapbl wapbl_small; do r "ufs-$s" bash "$T/make_ufs_${s}_netbsd.sh"; done ;;
  *) echo "usage: tools/recipes.sh host|vm|zfs|reiser4|freebsd|netbsd" >&2; exit 2 ;;
esac
[ ${#FAILED[@]} = 0 ] || { echo "failed: ${FAILED[*]}"; exit 1; }
