#!/bin/bash
# vmq.sh SCRIPT — runs SCRIPT as root in the persistent VM, prints its output,
# exits with its status. Starts the VM if it is not up.
D="$(cd "$(dirname "$0")" && pwd)"
Q=$D/q; S=$(realpath "$1")
[ -e $Q/READY ] || { [ -e /tmp/vmserve2.pid ] && kill -0 $(cat /tmp/vmserve2.pid) 2>/dev/null || $D/vmserve.sh
  while [ ! -e $Q/READY ]; do sleep 2; done; }
N=$(date +%s%N)-$$; echo "$S" > $Q/$N.tmp; mv $Q/$N.tmp $Q/$N.job
while [ ! -e $Q/$N.done ]; do sleep 0.5; done
cat $Q/$N.out; R=$(cat $Q/$N.done); rm -f $Q/$N.out $Q/$N.done; exit $R
