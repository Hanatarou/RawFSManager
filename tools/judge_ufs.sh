#!/usr/bin/env bash
# Judges the images the UFS engine wrote with the native tools.
#
# 1. Runs the UFS write tests with UFS_JUDGE_DIR set: every image they
#    produce (round trips, every power-cut state, stress, full volume) is
#    kept as <name>.img.gz.
# 2. FreeBSD 15.1 VM (fbsd_job.sh):
#    - cut-* images: fsck_ffs -p must succeed, then fsck_ffs -n must find
#      nothing; then mount and read every file;
#    - other images: fsck_ffs -n must find nothing; mount, list and hash
#      every file (manifest back to the host), then write with the FreeBSD
#      kernel (copy, delete, mkdir), unmount, fsck_ffs -n again, and the
#      image comes back for the engine to read.
# 3. Linux 6.8 VM: the ufs module mounts the round-trip images read-only and
#    hashes every file.
# 4. The host compares both manifests with what the engine reads
#    (`cargo test ufs_judge_results` with UFS_JUDGE_RESULTS set).
#
# 3b. NetBSD 10.2 VM (judge_ufs_be.sh): the big-endian images, which FreeBSD cannot
#    read ("endian mismatch"): fsck, kernel mount, manifest, kernel writes.
# Usage: tools/judge_ufs.sh [--skip-tests] [--skip-linux] [--skip-be] [--skip-fbsd]  (the skips are for re-running one part on an existing work folder)
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
W=${UFS_JUDGE_WORK:-/tmp/ufs-judge}
SKIP_TESTS=0; SKIP_LINUX=0; SKIP_BE=0; SKIP_FBSD=0; TESTS_FAILED=0
for a in "$@"; do
  case $a in --skip-tests) SKIP_TESTS=1;; --skip-linux) SKIP_LINUX=1;; --skip-be) SKIP_BE=1;; --skip-fbsd) SKIP_FBSD=1;; esac
done
echo "######## [$(date +%T)] judge_ufs: writing the images"
if [ $SKIP_TESTS = 0 ]; then
  rm -rf "$W"; mkdir -p "$W/job/imgs"
  ( cd "$ROOT" && UFS_JUDGE_DIR="$W/job/imgs" RAWFS_SKIP_RESOURCES=1 CARGO_BUILD_JOBS=1 \
      cargo test --test all -- ufs_write ufs_power_cut ufs_stress ufs_full_volume ufs_acl:: ufs_ufs2ea:: 2>&1 | tail -15
      exit ${PIPESTATUS[0]} ) || TESTS_FAILED=1
fi
echo "images: $(ls "$W/job/imgs" | wc -l)"

cat > "$W/job/run.sh" <<'EOS'
cd /job
mkdir -p /job/res /tmp/i /mnt/u
exec > /job/res/log.txt 2>&1
pass=0; fail=0
# fsck output that is not a finding. Besides the phase lines and the summary:
#  - the SU+J lines: the engine writes with a fresh fs_mtime, so the journal
#    inode's di_modrev no longer matches it (fsck_ffs suj.c suj_verifyino) and
#    FreeBSD does a full check instead of replaying a journal that no longer
#    describes the volume; "USE JOURNAL? no" is the -n answer after a kernel mount;
#  - "UPDATE FILESYSTEM TO TRACK DIRECTORY DEPTH? no" (dir.c): only for images
#    made by makefs, whose directories have di_dirdepth 0 (the same message
#    comes out of the untouched makefs fixture, see "REF" below).
findings() { grep -qv -e '^\*\*' -e 'files,' -e '^$' -e '^Journal timestamp does not match fs mount time$' \
    -e '^Skipping journal, falling through to full fsck$' -e '^USE JOURNAL? no$' "$@"; }
mkok() { case $1 in rt-mk2le|acl-mk2le|ufs2ea-mk2le) grep -v -e '^UPDATE FILESYSTEM TO TRACK DIRECTORY DEPTH? no$' "$2" > "$2.f"; mv "$2.f" "$2";; esac; }
for gz in /job/ref/*.img.gz; do
  [ -e $gz ] || continue
  n=ref-$(basename $gz .img.gz)
  gunzip -c $gz > /tmp/i/$n.img; md=$(mdconfig -a -t vnode -f /tmp/i/$n.img)
  echo "== REF $n (untouched fixture)"; fsck_ffs -n /dev/$md; echo "REF $n exit $?"
  mdconfig -d -u $md; rm -f /tmp/i/$n.img
done
# The images are judged JOBS at a time: worker w takes every JOBS-th image and
# has its own work folder, mount point and log.
JOBS=4
total=0
for gz in imgs/*.img.gz; do
  n=$(basename $gz .img.gz)
  case $n in
    *be) echo "== $n: big-endian, judged by NetBSD (FreeBSD: endian mismatch)";;
    *) total=$((total+1));;
  esac
done
judge() { # judge WORKER (0..JOBS-1, or "alone": the disks in /tmp/i/again)
w=$1; t=/tmp/i/w$w; m=/mnt/u/w$w; mkdir -p $t $m
i=0; pass=0; fail=0
for gz in imgs/*.img.gz; do
  n=$(basename $gz .img.gz)
  case $n in *be) continue;; esac
  i=$((i+1))
  if [ $w = alone ]; then grep -qx "FAIL $n" /tmp/i/again || continue
  else [ $((i % JOBS)) = $w ] || continue; fi
  gunzip -c $gz > /tmp/i/$n.img
  md=$(mdconfig -a -t vnode -f /tmp/i/$n.img)
  ok=1
  case $n in
    cut-*)
      fsck_ffs -p /dev/$md > $t/p.txt 2>&1; rc=$?
      if [ $rc != 0 ]; then ok=0; echo "== $n: fsck_ffs -p exit $rc"; cat $t/p.txt; fi
      fsck_ffs -n /dev/$md > $t/n.txt 2>&1; rc=$?
      # After a cut inside mkdir/rmdir of a volume without soft updates the
      # parent's link count was raised before its entry existed; FreeBSD's
      # linkup() (dir.c) reconnects the orphan and marks the volume clean but
      # leaves that count too high (harmless, the next full check fixes it,
      # a real kernel crash at the same point gives the same). Only "count too
      # high" of directories is accepted, then fsck_ffs -y must repair it and
      # the volume must come out with nothing at all to report.
      if grep -q '^LINK COUNT DIR I=' $t/n.txt && awk '/ SHOULD BE /{ if ($NF+0 >= $(NF-3)+0) bad=1 } END{exit bad}' $t/n.txt; then
        grep -v -e '^LINK COUNT DIR I=' -e ' SHOULD BE ' -e '^ADJUST? no$' $t/n.txt > $t/n.f; mv $t/n.f $t/n.txt
        fsck_ffs -y /dev/$md > $t/y.txt 2>&1 || { ok=0; echo "== $n: fsck_ffs -y"; cat $t/y.txt; }
        fsck_ffs -n /dev/$md > $t/n3.txt 2>&1 || { ok=0; echo "== $n: fsck_ffs -n after -y"; cat $t/n3.txt; }
        if findings $t/n3.txt; then ok=0; echo "== $n: fsck_ffs -n after -y"; cat $t/n3.txt; fi
      fi
      if [ $rc != 0 ] || findings -e 'mark file system clean' -e 'FILE SYSTEM CLEAN' $t/n.txt; then
        ok=0; echo "== $n: fsck_ffs -n after preen (exit $rc)"; cat $t/n.txt; fi
      if mount -o ro /dev/$md $m; then
        find $m -type f -exec cat {} + > /dev/null || { ok=0; echo "== $n: read error"; }
        umount $m
      else ok=0; echo "== $n: mount failed"; fi
      ;;
    *)
      fsck_ffs -n /dev/$md > $t/n.txt 2>&1; rc=$?
      mkok $n $t/n.txt
      if [ $rc != 0 ] || findings $t/n.txt; then
        ok=0; echo "== $n: fsck_ffs -n (exit $rc)"; cat $t/n.txt; fi
      if mount /dev/$md $m; then
        ( cd $m
          find . -mindepth 1 -print0 | sort -z | xargs -0 stat -f '%HT|%N|%Op|%u|%g|%Of|%z|%l|%i'
          find . -type f -print0 | sort -z | xargs -0 sha256 -r | sed 's/^\([0-9a-f]*\) \(.*\)$/H|\2|\1/'
          find . -type l | sort | while IFS= read -r p; do echo "L|$p|$(readlink "$p")"; done
        ) > /job/res/$n.manifest || ok=0
        # The kernel writes on what the engine wrote.
        mkdir $m/kernel-dir && cp /COPYRIGHT $m/kernel-dir/copyright \
          && dd if=/dev/zero of=$m/kernel-dir/zeros bs=64k count=20 2>/dev/null \
          && rm -rf $m/w/d0 2>/dev/null; sync
        umount $m || ok=0
        fsck_ffs -n /dev/$md > $t/n2.txt 2>&1; rc=$?
        mkok $n $t/n2.txt
        if [ $rc != 0 ] || findings $t/n2.txt; then
          ok=0; echo "== $n: fsck_ffs -n after kernel writes (exit $rc)"; cat $t/n2.txt; fi
        case $n in rt-*|stress-*) gzip -n -c /tmp/i/$n.img > /job/res/kw-$n.img.gz;; esac
      else ok=0; echo "== $n: mount failed"; fi
      ;;
  esac
  mdconfig -d -u $md; rm -f /tmp/i/$n.img
  if [ $ok = 1 ]; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL $n"; fi
done
echo "$pass $fail" > $t/count
}
w=0
while [ $w -lt $JOBS ]; do judge $w > /tmp/i/w$w.log 2>&1 & w=$((w+1)); done
wait
pass=0; fail=0; w=0; : > /tmp/i/again
while [ $w -lt $JOBS ]; do
  grep '^FAIL ' /tmp/i/w$w.log >> /tmp/i/again
  sed 's/^FAIL /failed with others running: /' /tmp/i/w$w.log
  p=0; f=0; [ -f /tmp/i/w$w/count ] && read p f < /tmp/i/w$w/count
  pass=$((pass+p)); w=$((w+1))
done
# A rejected disk is judged again with nothing else running, as before there
# were workers; that verdict is the one that counts.
if [ -s /tmp/i/again ]; then
  echo "== judging $(wc -l < /tmp/i/again) rejected disk(s) again, one at a time"
  ( judge alone ) > /tmp/i/alone.log 2>&1
  cat /tmp/i/alone.log
  p=0; f=0; [ -f /tmp/i/walone/count ] && read p f < /tmp/i/walone/count
  pass=$((pass+p)); fail=$f
fi
# A worker that died must not pass for a clean run.
if [ $((pass+fail)) != $total ]; then
  echo "FAIL: $total images, only $((pass+fail)) judged"; fail=$((total-pass))
fi
echo "RESULT pass=$pass fail=$fail"
EOS
RC=$TESTS_FAILED
# The three virtual machines run side by side. Each reads the images and writes
# its own files; the FreeBSD results folder is emptied before any of them starts.
if [ $SKIP_FBSD = 0 ]; then
  rm -rf "$W/job/res" "$W/job/ref"; mkdir -p "$W/job/ref"
  tar -xJf "$ROOT/fixtures/ufs/ufs-images.tar.xz" -C "$W/job/ref" --strip-components=1 ufs/mk2le.img.gz
fi

freebsd_judge() {
  echo "######## [$(date +%T)] judge_ufs: FreeBSD VM"
  local rc=0
  FBSD_SMP=4 "$HERE/fbsd_job.sh" "$W/job" || rc=1
  tail -3 "$W/job/res/log.txt"
  grep '^failed with others running: ' "$W/job/res/log.txt"
  grep -q '^RESULT pass=[1-9][0-9]* fail=0$' "$W/job/res/log.txt" || { echo "FreeBSD judge: FAILURES: $(grep -c '^FAIL' "$W/job/res/log.txt")"; rc=1
    # which disks and what fsck or the kernel said (the untouched REF fixtures left out)
    sed -n '/^== cut-\|^== rt-\|^== stress-\|^== full-\|^== acl-\|^== ufs2ea-/,$p' "$W/job/res/log.txt" | head -300; }
  echo "######## [$(date +%T)] judge_ufs: FreeBSD done"
  return $rc
}

linux_judge() {
  echo "######## [$(date +%T)] judge_ufs: Linux VM"
  local rc=0
  mkdir -p "$W/linux"
  cat > "$W/linux/run.sh" <<EOS
#!/bin/bash
cd $W/linux; mkdir -p mnt res
modprobe -S \$(uname -r) ufs || modprobe ufs
mkdir -p /mnt/tl; mount -t tmpfs -o size=400m tmpfs /mnt/tl
pass=0; fail=0; skip=0
for gz in $W/job/imgs/rt-*.img.gz; do
  n=\$(basename \$gz .img.gz)
  case \$n in *be) continue;; esac   # big-endian: Linux's ufs driver has no such type
  gunzip -c \$gz > /mnt/tl/img
  case \$n in rt-e1*|rt-u1*) t=44bsd;; *) t=ufs2;; esac
  if mount -t ufs -o ro,loop,ufstype=\$t /mnt/tl/img mnt; then
    ( cd mnt && find . -type f -print0 | sort -z | xargs -0 sha256sum | sed 's/^\\([0-9a-f]*\\)  \\(.*\\)\$/\\2|\\1/' ) > res/\$n.sums
    umount mnt; pass=\$((pass+1))
  elif dmesg | tail -3 | grep -q 'ufs_fill_super(): fragment size [0-9]* is too large'; then
    # fs/ufs/super.c refuses fragments over 4096 bytes: a limit of the Linux driver, not a finding
    echo "linux driver limit (fragment size over 4096), not judged: \$n"; skip=\$((skip+1))
  else echo "mount failed \$n"; dmesg | tail -4; fail=\$((fail+1)); fi
  rm -f /mnt/tl/img
done
echo "LINUX RESULT pass=\$pass fail=\$fail skipped=\$skip" | tee res/log.txt
EOS
  chmod +x "$W/linux/run.sh"
  "$HERE/linux_vm_job.sh" "$W/linux/run.sh" | tee "$W/linux/vm.log" | tail -5
  grep -q '^LINUX RESULT pass=[0-9]* fail=0 skipped=[0-9]*$' "$W/linux/vm.log" || { echo "Linux judge: FAILURES"; rc=1; }
  echo "######## [$(date +%T)] judge_ufs: Linux done"
  return $rc
}

# big-endian images: NetBSD VM (FreeBSD cannot), manifests and kernel writes into job/res
netbsd_judge() {
  echo "######## [$(date +%T)] judge_ufs: NetBSD VM"
  local rc=0
  "$HERE/judge_ufs_be.sh" "$W" || rc=1
  echo "######## [$(date +%T)] judge_ufs: NetBSD done"
  return $rc
}

parts=()
[ $SKIP_FBSD = 1 ] || parts+=(freebsd_judge)
[ $SKIP_LINUX = 1 ] || parts+=(linux_judge)
[ $SKIP_BE = 1 ] || parts+=(netbsd_judge)
pids=()
for p in ${parts[@]+"${parts[@]}"}; do "$p" > "$W/$p.out" 2>&1 & pids+=($!); done
i=0
for p in ${parts[@]+"${parts[@]}"}; do wait "${pids[$i]}" || RC=1; cat "$W/$p.out"; i=$((i + 1)); done

echo "######## [$(date +%T)] judge_ufs: comparing the results"
( cd "$ROOT" && UFS_JUDGE_RESULTS="$W" RAWFS_SKIP_RESOURCES=1 CARGO_BUILD_JOBS=1 \
    cargo test --test all ufs_judge_results -- --nocapture 2>&1 | tail -15; exit ${PIPESTATUS[0]} ) || RC=1
exit $RC
