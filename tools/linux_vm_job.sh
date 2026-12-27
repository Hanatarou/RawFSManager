#!/usr/bin/env bash
# Runs SCRIPT as root in a Linux 6.8 judge VM and prints its output. The VM is
# this job's own: a private copy ($RAWFS_WORK/vm_ufs) of the $RAWFS_WORK/vm2
# scripts (host root shared over 9p, tools/vm2/README.md), with its own job
# queue and pid file so that VMs of other jobs are never touched or fed. It is
# started for the job and only the qemu started here is killed afterwards:
# there is to be one qemu at a time.
# Usage: tools/linux_vm_job.sh /abs/path/script.sh
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -uo pipefail
V=$RAWFS_WORK/vm_ufs; Q=$V/q; P=/tmp/vmserve-ufs.pid
if [ ! -f "$V/vmq.sh" ]; then
  mkdir -p "$V"
  for f in kv initrd.gz guest_prep.sh guest_serve.sh vmq.sh vmserve.sh; do cp $RAWFS_WORK/vm2/$f "$V/$f"; done
  ln -sfn $RAWFS_WORK/vm2/x "$V/x"
  sed -i "s#/tmp/vmserve2.pid#$P#g" "$V/vmq.sh" "$V/vmserve.sh"
fi
if { [ -e "$P" ] && kill -0 "$(cat "$P")" 2>/dev/null; }; then
  echo "judge VM of this job already running (pid $(cat "$P"))" >&2; exit 1
fi
rm -f "$Q/READY"
"$V/vmserve.sh"
mine=$(cat "$P")
"$V/vmq.sh" "$1"; rc=$?
pkill -P "$mine" 2>/dev/null; kill "$mine" 2>/dev/null; rm -f "$Q/READY" "$P"
exit $rc
