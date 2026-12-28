#!/usr/bin/env bash
# The whole strict suite: the program's tests and every kernel/checker judge,
# nothing allowed to skip. Built once, and a step that passed is not run again
# while the sources stay the same.
#
#   sudo -E env "PATH=$PATH" tools/suite.sh [--all] [LANE...]
#
# LANE: program host vm zfs bsd (default: all five; vm is vm-f2fs, vm-xfs and
# vm-other together). The lanes run side by side on 4 or more processors (PAR=0
# or PAR=1 overrides). PROGRAM_ARGS narrows the program lane to a group of
# tests. --all forgets what passed. "prepare" only builds what the lanes share
# (checkers, test machine, tests).
# Logs: $SUITE_OUT (default target/suite), one per step, with its time.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; T="$ROOT/tools"; cd "$ROOT"
OUT="$(realpath -m "${SUITE_OUT:-$ROOT/target/suite}")"; W="$OUT/work"
export RAWFS_WORK="${RAWFS_WORK:-$ROOT/.base-work}"
export RAWFS_REQUIRE_TOOLS=1 RAWFS_REQUIRE_FIXTURES=1 RAWFS_SKIP_RESOURCES=1
# the judges never rewrite the stored test images
export NO_FIXTURES=1
export UFS42_JUDGE="${UFS42_JUDGE:-$RAWFS_WORK/ufs42-judge}"
[ "$(id -u)" = 0 ] || { echo "suite: needs root (loop devices, mounts)"; exit 2; }

ALL=0; LANES=()
for a in "$@"; do
  case $a in --all) ALL=1;; program|host|vm|vm-f2fs|vm-xfs|vm-other|zfs|bsd|prepare) LANES+=("$a");; *) echo "suite: unknown argument $a"; exit 2;; esac
done
[ ${#LANES[@]} -gt 0 ] || LANES=(program host vm zfs bsd)
mkdir -p "$OUT" "$W"
NOW=$(find src tests tools lang Cargo.toml -type f -print0 | sort -z | xargs -0 sha256sum | sha256sum)
[ $ALL = 0 ] && [ "$(cat "$OUT/stamp" 2>/dev/null)" = "$NOW" ] || rm -f "$OUT"/*.ok
echo "$NOW" > "$OUT/stamp"; rm -f "$OUT"/*.failed

# step NAME strict|tests COMMAND...: strict also fails on a "skipping" line.
step() {
  local name=$1 kind=$2; shift 2
  [ -e "$OUT/$name.ok" ] && { echo "$name: passed before"; return 0; }
  local t=$SECONDS rc=0
  "$@" > "$OUT/$name.log" 2>&1 || rc=$?
  if [ "$kind" = strict ] && grep -q '^skipping' "$OUT/$name.log"; then rc=1; fi
  local took=$((SECONDS - t))
  if [ $rc = 0 ]; then echo "$took" > "$OUT/$name.ok"; echo "$name: ok (${took}s)"
  else : > "$OUT/$name.failed"; echo "$name: FAILED (${took}s), see $OUT/$name.log"; fi
  return 0
}
# A host test that prepares images, then a script inside the judge VM.
in_vm() {
  local script=$1 job="$W/$2.job.sh"; shift 2
  printf '#!/bin/sh\nexec bash %q %s\n' "$script" "$*" > "$job"; chmod +x "$job"
  "$RAWFS_WORK/vm2/vmq.sh" "$job"
}
# the test machine, with the APFS and ZFS drivers built for its kernel
vm_up() {
  [ -x "$RAWFS_WORK/vm2/vmq.sh" ] || bash "$T/vm2/setup.sh" "$RAWFS_WORK/vm2" || return 1
  bash "$T/vm2/build_zfs.sh" "$RAWFS_WORK/vm2"
}
ufs42() { [ -x "$UFS42_JUDGE/fsck_ffs" ] || "$T/judge_ufs42.sh" "$UFS42_JUDGE"; }
# runs tests of one judge; a filter that matches nothing is a failure
t() {
  local out rc=0
  out=$(cargo test --test all "$@" 2>&1) || rc=$?
  printf '%s\n' "$out"
  grep -q "test result: ok. [1-9]" <<< "$out" || { echo "skipping: no test ran"; rc=1; }
  return $rc
}

# judge_apfs.sh takes its apfsck from here
apfsck_src() {
  local d="$RAWFS_WORK/ref/apfs/apfsprogs"
  [ -x "$d/apfsck/apfsck" ] && return 0
  [ -d "$d" ] || git clone -q --depth 1 https://github.com/linux-apfs/apfsprogs "$d" || return 1
  make -C "$d/apfsck" && make -C "$d/mkapfs"
}
alias_judge() {
  mkdir -p "$W/alias" && F2FS_JUDGE_DIR="$W/alias" t f2fs_alias_judge_prepare -- --ignored &&
  sed 's|^T=.*|T=/usr/local/sbin|' "$T/judge_f2fs_alias.sh" > "$W/alias.sh" && in_vm "$W/alias.sh" alias "$W/alias"
}
f2fs_recover() { RAWFS_F2FS_RECOVER_JUDGE=prepare t f2fs_recover_judge_prepare && in_vm "$T/judge_f2fs_recover.sh" frec; }
f2fs_zoned() { mkdir -p "$W/fz" && RAWFS_JUDGE_DIR="$W/fz" t f2fs_zoned::zoned_judge_prepare -- --ignored && in_vm "$T/judge_f2fs_zoned.sh" fz "$W/fz"; }
xfs_judge() { RAWFS_XFS_JUDGE=prepare t xfs_judge_prepare && in_vm "$T/judge_xfs.sh" xfs && t xfs_judge_readback; }
xfs_recover() { RAWFS_XFS_RECOVER_JUDGE=prepare t xfs_recover_judge_prepare && in_vm "$T/judge_xfs_recover.sh" xrec; }
rename_judge() { mkdir -p "$W/ren" && RAWFS_KEEP_DIR="$W/ren" t rename_ && in_vm "$T/judge_rename.sh" ren "$W/ren"; }

# Three tests need the kernel's device-mapper and its ciphers. Where this kernel
# lacks them they run inside the test machine instead.
DM_TESTS="luks_serpent_twofish_ripemd luks_integrity_matches cmac_matches_the_kernel"
# The AEAD ciphers also need algif_aead, which some distributions keep the host
# from loading; the test machine has its own kernel and loads it.
aead_here() { python3 -c 'import socket; socket.socket(38, socket.SOCK_SEQPACKET).bind(("aead", "gcm(aes)"))' 2>/dev/null; }
dm_here() { modprobe dm_crypt 2>/dev/null; dmsetup targets 2>/dev/null | grep -q '^crypt ' && aead_here; }
dm_judge() {
  cargo test --no-run || return 1
  [ -x "$RAWFS_WORK/vm2/vmq.sh" ] || vm_up || return 1
  local bin lib job="$W/dm.job.sh"
  bin=$(cargo test --no-run --test all --message-format=json 2>/dev/null |
    sed -n 's/.*"executable":"\([^"]*\/all-[^"]*\)".*/\1/p' | tail -1)
  lib=$(cargo test --no-run --lib --message-format=json 2>/dev/null |
    sed -n 's/.*"executable":"\([^"]*\/rawfscore-[^"]*\)".*/\1/p' | tail -1)
  [ -x "$bin" ] && [ -x "$lib" ] || { echo "skipping: no test program"; return 1; }
  # the images go to memory: cryptsetup's direct I/O fails on the shared folder
  cat > "$job" <<EOS
#!/bin/sh
for m in algif_skcipher algif_hash algif_aead serpent_generic twofish_generic rmd160 xts cbc essiv hmac gcm ccm ctr seqiv echainiv cmac authenc authencesn chacha chacha_generic chacha20poly1305 dm_crypt dm_integrity; do modprobe -i \$m 2>/dev/null; done
cd $ROOT
mkdir -p /tmp/dmtmp; mountpoint -q /tmp/dmtmp || mount -t tmpfs -o size=1g none /tmp/dmtmp
export TMPDIR=/tmp/dmtmp DM_DISABLE_UDEV=1 RAWFS_REQUIRE_TOOLS=1 RAWFS_REQUIRE_FIXTURES=1 RAWFS_SKIP_RESOURCES=1 PATH=/usr/local/sbin:\$PATH
$lib cmac_matches_the_kernel --test-threads=1 --nocapture || exit 1
exec $bin $DM_TESTS --test-threads=1 --nocapture
EOS
  chmod +x "$job"; "$RAWFS_WORK/vm2/vmq.sh" "$job"
}

lane_program() {
  step ufs-checker tests ufs42
  local name=program
  [ -z "${PROGRAM_ARGS:-}" ] || name="program-$(cksum <<< "$PROGRAM_ARGS" | cut -d' ' -f1)"
  # the whole run, or a run given as what to leave out, includes the dm tests
  local args=${PROGRAM_ARGS:-} dm=0
  case $args in ''|'-- --skip '*)
    if ! dm_here; then
      dm=1; args=${args:---}
      for n in $DM_TESTS; do args+=" --skip $n"; done
    fi;;
  esac
  # shellcheck disable=SC2086
  RAWFS_NBSD_FSCK="$UFS42_JUDGE/fsck_ffs" step "$name" tests cargo test $args
  [ $dm = 0 ] || step program-dm strict dm_judge
}
lane_host() {
  step btrfs-squota strict "$T/judge_btrfs_squota.sh"
  step btrfs-zoned strict "$T/judge_btrfs_zoned.sh"
  step md strict "$T/judge_md.sh" "$W/md"
  step f2fs-16k strict "$T/f2fs16k_runner.sh" "$W/f2fs16k"
}
lane_vm() { lane_vm-f2fs; lane_vm-xfs; lane_vm-other; }
lane_vm-f2fs() {
  step f2fs strict "$T/judge_f2fs.sh" "$W/f2fs"
  step f2fs-alias strict alias_judge
  step f2fs-recover strict f2fs_recover
  step f2fs-zoned strict f2fs_zoned
}
lane_vm-xfs() {
  step xfs strict xfs_judge
  step xfs-recover strict xfs_recover
  step xfs-rtg strict "$T/judge_xfs_rtg.sh" "$W/rtg"
}
lane_vm-other() {
  step hfs strict "$T/judge_hfs.sh" "$W/hfs"
  step hfsplus strict "$T/judge_hfsplus.sh" "$W/hfsplus"
  step crypt strict "$T/judge_crypt.sh" "$W/crypt"
  step rename strict rename_judge
  step apfsck tests apfsck_src
  step apfs strict "$T/judge_apfs.sh"
}
lane_zfs() {
  for j in zfs crypt_zfs zfs_degraded zfs_livelist zfs_zil; do
    step "$j" strict "$T/judge_$j.sh" "$W/$j"
  done
}
lane_bsd() {
  # judge_ufs_all covers the other UFS scripts; its first step is in `program`
  step ufs-checker-bsd tests ufs42
  UFS_SKIP_FIRST=1 step ufs-all tests "$T/judge_ufs_all.sh" "$W/ufs"
  step zfs-fbsd strict "$T/judge_zfs_fbsd.sh" "$W/zfs-fbsd"
}

start=$SECONDS
cargo test --no-run || exit 1
if [ "${LANES[*]}" = prepare ]; then
  step ufs-checker tests ufs42
  step vm-setup tests vm_up
  step apfsck tests apfsck_src
  if ls "$OUT"/*.failed >/dev/null 2>&1; then echo "suite: prepare FAILED"; exit 1; fi
  exit 0
fi
# before the lanes, so two of them never build it at once
case " ${LANES[*]} " in *" vm"*|*" zfs "*)
  rm -f "$OUT/vm-setup.ok"; step vm-setup tests vm_up
  [ -e "$OUT/vm-setup.ok" ] || exit 1;;
esac
if [ "${PAR:-$([ "$(nproc)" -ge 4 ] && echo 1 || echo 0)}" = 1 ]; then
  for l in "${LANES[@]}"; do "lane_$l" & done; wait
else
  for l in "${LANES[@]}"; do "lane_$l"; done
fi
echo "suite: $((SECONDS - start))s"
if ls "$OUT"/*.failed >/dev/null 2>&1; then echo "suite: FAILED: $(cd "$OUT" && ls ./*.failed | sed 's|\./||; s|\.failed||' | tr '\n' ' ')"; exit 1; fi
echo "suite: PASS"
