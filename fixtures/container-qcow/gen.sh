#!/usr/bin/env bash
# QCOW2 and VMDK container fixtures: small disk images, each holding a real
# ext4 file system (mke2fs -d) with deterministic files, made by the real
# tools (qemu-img 8.x, e2fsprogs). Needs qemu-img, qemu-io, mke2fs, python3,
# xz. Nothing here runs at test time.
#
#   fixtures/container-qcow/gen.sh qcow2   -> qcow2-images.tar.xz
#   fixtures/container-qcow/gen.sh vmdk    -> vmdk-images.tar.xz
#   fixtures/container-qcow/gen.sh         both
#
# Every image is a 16 MiB disk (the VMDK multi-extent ones 2080 MiB, sparse)
# holding tree t0, t1 or t2 (see tools/base/data.py below); `images.tsv` says which and
# the SHA-256 of the whole virtual disk, as `qemu-img convert -O raw` makes it.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
WHAT="${1:-all}"
WORK="$(mktemp -d /tmp/container-qcow.XXXXXX)"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
DEST="$FIXOUT/container-qcow"; mkdir -p "$DEST"
source "$ROOT/tools/par.sh"
trap 'rm -rf "$WORK"' EXIT
export SOURCE_DATE_EPOCH=1700000000 E2FSPROGS_FAKE_TIME=1700000000

TREES="$WORK/trees"
mkdir -p "$TREES"
python3 -I - "$ROOT/tools/base" "$TREES" <<'EOF'
import hashlib, os, sys
sys.path.insert(0, sys.argv[1])
from data import blob
out = sys.argv[2]

def tree(name, changes):
    root = os.path.join(out, name)
    files = {}
    files["hello.txt"] = b"hello from the container fixtures\n"
    for n in [0, 1, 511, 512, 513, 4095, 4096, 4097, 65535, 65536, 65537, 131072, 1000003]:
        files["files/f%d" % n] = blob("f%d" % n, n)
    files["dir/sub/deep/leaf.bin"] = blob("leaf", 3000)
    files["big.bin"] = blob("big", 1572864)
    files["wipe.bin"] = blob("wipe", 1048576)
    files["changed.bin"] = blob("changed-a", 300000)
    files.update(changes(files))
    manifest = []
    for path, data in sorted(files.items()):
        full = os.path.join(root, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "wb") as f:
            f.write(data)
        os.utime(full, (1700000000, 1700000000))
        manifest.append("%s  %d  /%s" % (hashlib.sha256(data).hexdigest(), len(data), path))
    with open(os.path.join(out, name + ".manifest"), "w") as f:
        f.write("\n".join(manifest) + "\n")

tree("t0", lambda f: {})
tree("t1", lambda f: {
    "wipe.bin": bytes(len(f["wipe.bin"])),
    "changed.bin": blob("changed-b", 300000),
    "new.txt": blob("new", 20000),
})
tree("t2", lambda f: {
    "wipe.bin": bytes(len(f["wipe.bin"])),
    "changed.bin": blob("changed-b", 300000),
    "new.txt": blob("new", 20000),
    "hello.txt": b"hello again, third layer\n",
    "files/f512": blob("f512-v2", 512),
})
EOF
find "$TREES" -exec touch -h -d @1700000000 {} +

mkfs_tree() { # mkfs_tree TREE
    local t=$1
    truncate -s 16M "$WORK/$t.raw"
    mke2fs -q -F -t ext4 -L qcowfix -U 11111111-2222-3333-4444-555555555555 \
        -E hash_seed=aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee,lazy_itable_init=0,lazy_journal_init=0 \
        -d "$TREES/$t" "$WORK/$t.raw"
    e2fsck -fn "$WORK/$t.raw" > /dev/null
}
for t in t0 t1 t2; do par mkfs_tree "$t"; done
par_wait
# a raw file converted to raw is itself: hashed once
T0SHA="$(sha256sum "$WORK/t0.raw" | cut -d' ' -f1)"

# one folder per family, packed on its own; both unpack into container-qcow/
fresh_out() { # fresh_out FAMILY
    OUT="$WORK/$1/container-qcow"
    mkdir -p "$OUT"
    cp "$TREES"/t?.manifest "$OUT/"
    : > "$OUT/$1-images.tsv"
}

# whole-disk hash as qemu-img sees it
disk_sha() { # disk_sha FILE [FORMAT]
    local j="$WORK/judge-$BASHPID.raw"
    qemu-img convert -O raw ${2:+-f $2} "$1" "$j"
    sha256sum "$j" | cut -d' ' -f1
    rm -f "$j"
}
note() { # note NAME TREE FORMAT DESCRIPTION  (hashes the disk into a line of its own)
    local sha; sha="$(disk_sha "$OUT/$1" "$3")"
    printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$sha" "$4" > "$WORK/$FAMILY.lines/$1"
}

pack() { # pack FAMILY
    (cd "$WORK/$1" && tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
        -cf - container-qcow | xz -9e > "$DEST/$1-images.tar.xz")
}

qcow2_family() {
    PAR_PIDS=()
    FAMILY=qcow2
    fresh_out qcow2
    mkdir -p "$WORK/qcow2.lines"
    cp "$WORK/t0.raw" "$OUT/t0.raw"
    cd "$OUT"
    conv() { # conv NAME SRC [convert options...]
        local name="$1" src="$2"
        shift 2
        par qemu-img convert -f raw -O qcow2 "$@" "$WORK/$src.raw" "$name"
    }
    conv q2-v3.qcow2 t0
    conv q2-v3-512.qcow2 t0 -o cluster_size=512
    conv q2-v3-4k.qcow2 t0 -o cluster_size=4096
    conv q2-v3-2m.qcow2 t0 -o cluster_size=2097152
    conv q2-v2.qcow2 t0 -o compat=0.10
    conv q2-v2-512.qcow2 t0 -o compat=0.10,cluster_size=512
    conv q2-lazy.qcow2 t0 -o lazy_refcounts=on
    conv q2-rc1.qcow2 t0 -o refcount_bits=1
    conv q2-rc8.qcow2 t0 -o refcount_bits=8
    conv q2-rc64.qcow2 t0 -o refcount_bits=64
    conv q2-c512-rc64.qcow2 t0 -o cluster_size=512,refcount_bits=64
    conv q2-c4k-rc2.qcow2 t0 -o cluster_size=4096,refcount_bits=2
    conv q2-zlib.qcow2 t0 -c
    conv q2-zlib-512.qcow2 t0 -c -o cluster_size=512
    conv q2-zlib-2m.qcow2 t0 -c -o cluster_size=2097152
    conv q2-zstd.qcow2 t0 -c -o compression_type=zstd
    conv q2-extl2.qcow2 t0 -o extended_l2=on
    conv q2-extl2-16k.qcow2 t0 -o extended_l2=on,cluster_size=16384
    conv q2-extl2-zlib.qcow2 t0 -c -o extended_l2=on,cluster_size=16384
    conv q2-prealloc-meta.qcow2 t0 -o preallocation=metadata
    # an internal snapshot, then a change in the free area of the active image
    snap() {
        qemu-img convert -f raw -O qcow2 "$WORK/t0.raw" q2-snap.qcow2
        qemu-img snapshot -c s1 q2-snap.qcow2
        qemu-io -c 'write -P 0xa5 15M 128k' q2-snap.qcow2 > /dev/null
    }
    par snap
    # external data file (plain, and one that must stay a valid raw image)
    conv q2-datafile.qcow2 t0 -o data_file=q2-datafile.data
    conv q2-datafile-raw.qcow2 t0 -o data_file=q2-datafile-raw.data,data_file_raw=on
    # backing chains: base (t0) <- mid (t1) <- leaf (t2)
    conv q2-base.qcow2 t0
    par_wait   # the overlays need their backing files
    conv q2-mid.qcow2 t1 -B q2-base.qcow2 -F qcow2
    conv q2-mid-v2.qcow2 t1 -B q2-base.qcow2 -F qcow2 -o compat=0.10
    conv q2-mid-512.qcow2 t1 -B q2-base.qcow2 -F qcow2 -o cluster_size=512
    conv q2-mid-extl2.qcow2 t1 -B q2-base.qcow2 -F qcow2 -o extended_l2=on,cluster_size=16384
    conv q2-mid-zlib.qcow2 t1 -B q2-base.qcow2 -F qcow2 -c
    conv q2-mid-raw.qcow2 t1 -B t0.raw -F raw
    par_wait
    conv q2-leaf.qcow2 t2 -B q2-mid.qcow2 -F qcow2
    par_wait
    # a backing file without its format extension (the signature decides)
    cp q2-mid.qcow2 q2-mid-nofmt.qcow2
    python3 -I - q2-mid-nofmt.qcow2 <<'EOF'
import struct, sys
f = open(sys.argv[1], "r+b")
d = f.read(65536)
hl = struct.unpack(">I", d[100:104])[0]
at = hl
while True:
    t, n = struct.unpack(">II", d[at:at + 8])
    if t == 0xE2792ACA:
        f.seek(at)
        f.write(struct.pack(">I", 0x12345678))
        break
    assert t != 0
    at += 8 + (n + 7) // 8 * 8
EOF
    # backing file that is not there, an encrypted image, the corrupt and dirty bits
    qemu-img create -q -f qcow2 -u -b q2-gone.qcow2 -F qcow2 q2-nobacking.qcow2 16M
    qemu-img create -q -f qcow2 --object secret,id=sec0,data=fixture \
        -o encrypt.format=luks,encrypt.key-secret=sec0,encrypt.iter-time=10 q2-luks.qcow2 16M
    conv q2-dirty.qcow2 t0 -o lazy_refcounts=on
    conv q2-corrupt.qcow2 t0
    par_wait
    python3 -I - q2-dirty.qcow2 q2-corrupt.qcow2 <<'EOF'
import struct, sys
for name, bit in ((sys.argv[1], 1), (sys.argv[2], 2)):
    f = open(name, "r+b")
    f.seek(72)
    v = struct.unpack(">Q", f.read(8))[0] | bit
    f.seek(72)
    f.write(struct.pack(">Q", v))
EOF

    # which tree each holds, and the SHA-256 of the whole virtual disk
    local notes=() img tree
    for img in q2-*.qcow2; do
        case "$img" in
            q2-dirty.qcow2|q2-corrupt.qcow2|q2-luks.qcow2|q2-nobacking.qcow2|q2-gone.qcow2) continue ;;
        esac
        tree=t0
        case "$img" in q2-mid*|q2-mid-*) tree=t1 ;; q2-leaf*) tree=t2 ;; esac
        notes+=("$img")
        par note "$img" "$tree" qcow2 "qemu-img convert"
    done
    par_wait
    for img in "${notes[@]}"; do cat "$WORK/qcow2.lines/$img"; done >> qcow2-images.tsv
    # the snapshot image holds t0 plus a pattern in its free area
    sed -i 's/^\(q2-snap.qcow2\t\)t0\t/\1t0+pattern\t/' qcow2-images.tsv
    # the dirty and corrupt images hold t0 (qemu-img would repair or refuse them)
    printf 'q2-dirty.qcow2\tt0\t%s\tdirty bit set\n' "$T0SHA" >> qcow2-images.tsv
    printf 'q2-corrupt.qcow2\tt0\t%s\tcorrupt bit set\n' "$T0SHA" >> qcow2-images.tsv
    printf 'q2-luks.qcow2\t-\t-\tencrypted (LUKS)\nq2-nobacking.qcow2\t-\t-\tbacking file missing\n' >> qcow2-images.tsv
    printf 't0.raw\tt0\t%s\tplain raw disk (the raw backing file)\n' "$T0SHA" >> qcow2-images.tsv
    cd "$WORK"
    pack qcow2
}

vmdk_family() {
    PAR_PIDS=()
    FAMILY=vmdk
    fresh_out vmdk
    mkdir -p "$WORK/vmdk.lines"
    cd "$OUT"
    vconv() { # vconv NAME SRC [convert options...]
        local name="$1" src="$2"
        shift 2
        par qemu-img convert -f raw -O vmdk "$@" "$WORK/$src.raw" "$name"
    }
    vconv v-mono-sparse.vmdk t0
    vconv v-mono-sparse-hw6.vmdk t0 -o adapter_type=lsilogic,hwversion=6
    vconv v-zeroed-grain.vmdk t0 -o zeroed_grain=on
    vconv v-mono-flat.vmdk t0 -o subformat=monolithicFlat
    vconv v-stream.vmdk t0 -c -o subformat=streamOptimized
    vconv v-stream-compat6.vmdk t0 -c -o subformat=streamOptimized,compat6=on
    # disks of more than 2 GB split in extents, with data past the first one
    cp --sparse=always "$WORK/t0.raw" "$WORK/t0big.raw"
    truncate -s 2080M "$WORK/t0big.raw"
    python3 -I - "$ROOT/tools/base" "$WORK/t0big.raw" <<'EOF'
import sys
sys.path.insert(0, sys.argv[1])
from data import blob
with open(sys.argv[2], "r+b") as f:
    for at, n in ((2070 << 20, 100000), ((2 << 30) - 1000, 5000), ((16 << 20) + 12345, 777)):
        f.seek(at)
        f.write(blob("tail%d" % at, n))
EOF
    vconv v-2gb-sparse.vmdk t0big -o subformat=twoGbMaxExtentSparse
    vconv v-2gb-flat.vmdk t0big -o subformat=twoGbMaxExtentFlat
    # differencing disks: base (t0) <- child (t1) <- grandchild (t2)
    vconv v-base.vmdk t0
    par_wait   # each differencing disk needs its parent
    vconv v-child.vmdk t1 -B v-base.vmdk -F vmdk
    vconv v-child-flatparent.vmdk t1 -B v-mono-flat.vmdk -F vmdk
    par_wait
    vconv v-grand.vmdk t2 -B v-child.vmdk -F vmdk
    par_wait
    # states: not closed cleanly, version 3, parent that changed, parent that is gone
    cp v-mono-sparse.vmdk v-unclean.vmdk
    cp v-mono-sparse.vmdk v-v3.vmdk
    cp v-child.vmdk v-child-stale.vmdk
    cp v-child.vmdk v-child-noparent.vmdk
    python3 -I - <<'EOF'
import struct
def patch(name, at, data):
    with open(name, "r+b") as f:
        f.seek(at)
        f.write(data)
patch("v-unclean.vmdk", 72, b"\x01")
patch("v-v3.vmdk", 4, struct.pack("<I", 3))
d = open("v-child-stale.vmdk", "rb").read(65536)
at = d.index(b"parentCID=") + 10
patch("v-child-stale.vmdk", at, b"deadbeef" if d[at:at + 8] != b"deadbeef" else b"cafef00d")
d = open("v-child-noparent.vmdk", "rb").read(65536)
at = d.index(b"v-base.vmdk")
patch("v-child-noparent.vmdk", at, b"v-gone.vmdk")
EOF
    # an empty disk whose grain directories point nowhere (the tables are made on the first write)
    qemu-img create -q -f vmdk v-nogt.vmdk 40M
    python3 -I - <<'EOF'
import struct
with open("v-nogt.vmdk", "r+b") as f:
    h = f.read(512)
    for off in (struct.unpack("<Q", h[48:56])[0], struct.unpack("<Q", h[56:64])[0]):
        f.seek(off * 512)
        f.write(b"\0" * 8)
EOF
    python3 -I "$HERE/handmade.py" "$OUT" "$WORK/t0.raw"

    local order=() n
    judged() { # judged NAME TREE   (qemu-img can read it)
        order+=("$1")
        par note "$1" "$2" "" judge
    }
    own() { # own NAME TREE SHA NOTE   (the hash is known, qemu-img cannot read it as it is)
        order+=("$1")
        printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" > "$WORK/vmdk.lines/$1"
    }
    for n in v-mono-sparse v-mono-sparse-hw6 v-zeroed-grain v-mono-flat v-stream v-stream-compat6 \
             v-base v-unclean v-v3 v-vmfs v-flat-offset v-vmfssparse v-sesparse v-stream-end v-cbt; do
        judged "$n.vmdk" t0
    done
    judged v-nogt.vmdk empty
    judged v-child.vmdk t1
    judged v-child-flatparent.vmdk t1
    judged v-grand.vmdk t2
    judged v-2gb-sparse.vmdk t0+big
    judged v-2gb-flat.vmdk t0+big
    own v-rdonly.vmdk t0 "$T0SHA" nojudge
    own v-paths.vmdk t0 "$T0SHA" nojudge
    own v-escape.vmdk t0 "$T0SHA" nojudge
    own v-mixed.vmdk t0 "$(cat "$WORK/t0.raw" /dev/zero | head -c $((20 << 20)) | sha256sum | cut -d' ' -f1)" nojudge
    own v-noaccess.vmdk t0 - nojudge
    own v-child-stale.vmdk - - refuse
    own v-child-noparent.vmdk - - refuse
    par_wait
    for n in "${order[@]}"; do cat "$WORK/vmdk.lines/$n"; done >> "$OUT/vmdk-images.tsv"
    cd "$WORK"
    # the 2 GB images are sparse
    (cd "$WORK/vmdk" && tar --sparse --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
        -cf - container-qcow | xz -9e > "$DEST/vmdk-images.tar.xz")
}

if [ "$WHAT" = qcow2 ] || [ "$WHAT" = all ]; then par qcow2_family; fi
if [ "$WHAT" = vmdk ] || [ "$WHAT" = all ]; then par vmdk_family; fi
par_wait

# MANIFEST.sha256: the tarballs and what is in them. A family built now is hashed
# from its work folder; the other one is unpacked from the newest tarball.
: > "$DEST/MANIFEST.sha256"
for t in qcow2 vmdk; do
    if [ -d "$WORK/$t/container-qcow" ]; then
        src="$DEST"; d="$WORK/$t"
    else
        src="$DEST"; [ -f "$src/$t-images.tar.xz" ] || src="$HERE"
        [ -f "$src/$t-images.tar.xz" ] || continue
        d="$(mktemp -d "$WORK/unpack.XXXXXX")"
        tar -xJf "$src/$t-images.tar.xz" -C "$d"
    fi
    (cd "$src" && sha256sum "$t-images.tar.xz") >> "$DEST/MANIFEST.sha256"
    (cd "$d" && find . -type f | sort | sed 's|^\./||' | xargs sha256sum) >> "$DEST/MANIFEST.sha256"
done
echo done
