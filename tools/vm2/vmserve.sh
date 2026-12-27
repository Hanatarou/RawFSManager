#!/bin/bash
D="$(cd "$(dirname "$0")" && pwd)"
Q=$D/q; mkdir -p $Q; rm -f $Q/*
KV=$(cat "$D/kv" 2>/dev/null || echo 6.19.14-061914-generic)
# the cd apart: "cd && qemu &" leaves a shell holding the caller's output
cd "$D" || exit 1
nohup qemu-system-x86_64 -m 2048 -smp 2 -cpu max $([ -w /dev/kvm ] && echo -enable-kvm) -nographic -no-reboot \
  -kernel x/boot/vmlinuz-$KV -initrd initrd.gz \
  -virtfs local,path=/,mount_tag=host,security_model=passthrough,id=host,multidevs=remap \
  -append "console=ttyS0 quiet panic=-1 runcmd=$D/guest_serve.sh" > /tmp/vmserve2.log 2>&1 &
echo $! > /tmp/vmserve2.pid
