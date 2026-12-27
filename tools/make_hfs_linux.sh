# Runs in a Linux VM with the hfs module (Ubuntu mainline 6.19) and hfsprogs
# (mkfs.hfs): classic HFS volumes written by the kernel driver.
# Output: hfs-<n>.img and hfs-<n>.manifest (path, size, sha256) in $OUT, else
# ${RAWFS_FIXTURES_OUT:-target/images}.
#   a: 64 MB, folders, names with accents and case, files in several extents
#   b: 400 MB (bigger allocation blocks) and a 30 MB file
[ -n "${BASH_VERSION:-}" ] || exec bash "$0" "$@"
set -ex
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/make_test_images_common.sh"
. "$HERE/par.sh"
# fixtures/hfs/gen.sh reads /tmp/hfsout: a link to the output folder, unless OUT was chosen
if [ -z "${OUT:-}" ] && [ ! -e /tmp/hfsout ]; then recipe_out; ln -sfn "$OUT" /tmp/hfsout; fi
recipe_out "${OUT:-}"
W=/mnt/hfsw; mkdir -p $W; mount -t tmpfs -o size=1000M tmpfs $W
modprobe hfs || true
# w PATH SEED SIZE [PATH SEED SIZE ...]: the files, in this order
w() { python3 -c "
import os,random,sys,struct
a=[os.fsencode(x) for x in sys.argv[1:]]
for p,s,n in zip(a[0::3],a[1::3],a[2::3]):
    r=random.Random(int(s)); n=int(n); unit=r.randbytes(200)
    out=bytearray()
    i=0
    while len(out)<n:
        out+=struct.pack('<Q',i)+unit; i+=1
    with open(p,'wb') as f: f.write(bytes(out[:n]))" "$@"; }
build() {
  local n=$1 mb=$2 top=$W M=$W/mnt-$1 L k files=() gone=()
  local W=$top/$n   # this image's own folder and mount point
  mkdir -p $W $M; truncate -s ${mb}M $W/d.img
  mkfs.hfs -v Classic$n $W/d.img || exit 1
  L=$(losetup -f --show $W/d.img)
  mount -t hfs $L $M || { dmesg | tail -5; exit 1; }
  mkdir $M/Docs $M/Docs/Sub $M/Apps
  w $M/Docs/readme.txt 1 5000; w $M/Docs/Sub/deep.bin 2 123456; w $M/zero.bin 3 0
  w $M/one.bin 4 1; w $M/Apps/blk.bin 5 1536; w $M/Apps/blk1.bin 6 1537
  # the kernel keeps the MacRoman bytes of a name as they are (no codepage module)
  A=$(printf '\200pfel'); B=$(printf '\212rger'); R=$(printf 'r\216sum\216.txt'); E1=$(printf '\203COLE'); E2=$(printf '\203cole2')
  O=$(printf '\316uvre'); U=$(printf '\206n\225'); F=$(printf 'file \226')
  w "$M/Zebra" 7 100; w "$M/apple" 8 200; w "$M/$A" 9 300; w "$M/$B" 10 400
  w "$M/$R" 11 500; w "$M/$E1" 12 600; w "$M/$E2" 13 700; w "$M/$O" 14 800
  mkdir "$M/$U"; w "$M/$U/$F" 15 900
  # fragment the free space, then a big file that needs many extents
  for k in $(seq 1 80); do files+=($M/frag$k.bin $((100+k)) 20000); done; w "${files[@]}"
  (cd $M && rm $(seq -f frag%g.bin 1 2 80))
  w $M/Docs/many-extents.bin 99 1300000
  if [ $n = b ]; then
    w $M/big.bin 5 30000000
  fi
  sync -f $M
  python3 - $M $OUT/hfs-$n <<'PY'
import os,sys,hashlib
root=os.fsencode(sys.argv[1]); out=sys.argv[2]
files=[];dirs=[]
for d,ds,fs in os.walk(root):
    for x in ds: dirs.append(os.path.relpath(os.path.join(d,x),root))
    for x in fs:
        p=os.path.join(d,x); data=open(p,'rb').read()
        files.append((os.path.relpath(p,root),len(data),hashlib.sha256(data).hexdigest()))
with open(out+'.manifest','w') as f:
    for p,n,h in sorted(files): f.write('%s\t%d\t%s\n'%(p.hex(),n,h))
with open(out+'.dirs','w') as f:
    for p in sorted(dirs): f.write(p.hex()+'\n')
PY
  umount $M; losetup -d $L
  fsck.hfs -n $W/d.img | tail -3
  cp --sparse=always $W/d.img $OUT/hfs-$n.img
  rm -rf "${W:?}"
}
par build a 64
par build b 400
par_wait
umount $W
echo done
