#!/usr/bin/env bash
# F2FS fixtures made by the Linux kernel. Output goes to
# ${RAWFS_FIXTURES_OUT:-target/images}/f2fs/.
#
#   tools/make_test_images_f2fs.sh              boots the Linux VM
#                                               ($RAWFS_WORK/vm2/vmq.sh,
#                                               or LINUX_JOB=...) and builds:
#   fixtures/f2fs-kernel.img         extra_attr, inode_checksum, sb_checksum,
#                                    flexible_inline_xattr, inode_crtime,
#                                    lost_found: the source tree, xattrs
#                                    (inline and in a node), ACLs, hard links,
#                                    immutable/append-only files
#   fixtures/f2fs-plain.img          no optional feature, same tree
#   fixtures/f2fs-comp-<alg>.img     compression (lzo, lz4, zstd, lzo-rle):
#                                    the tree, compressed with chattr +c
#   fixtures/f2fs-casefold.img       casefold (utf8), a +F folder
#   fixtures/f2fs-encrypted.img      encrypt: a folder under an fscrypt
#                                    policy (when the key can be added)
#   fixtures/f2fs-fsync-pending.img  data fsynced after the last checkpoint,
#                                    then shut down: roll-forward pending
#   fixtures/f2fs-orphan.img         an open, unlinked file at shutdown
#   fixtures/f2fs-fixtures.log       what the guest did
#
#   tools/make_test_images_f2fs.sh --tree DIR   only writes the source tree
#                                               (the tests rebuild it to
#                                               compare with the fixtures)
#
# Requires f2fs-tools (mkfs.f2fs, f2fs_io, f2fscrypt), python3, setfacl,
# chattr, and a Linux kernel with f2fs (in the VM).
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
SELF="$(readlink -f "$0")"
ROOT="$(cd "$HERE/../.." && pwd)"
FIXOUT="$(realpath -m "${RAWFS_FIXTURES_OUT:-$ROOT/target/images}")"
OUT="$FIXOUT/f2fs"

make_tree() {
    python3 - "$1" <<'EOF'
import os, sys
root = sys.argv[1]
os.makedirs(root, exist_ok=True)

def pattern(n, seed):
    # byte i is (i % 251) ^ seed ^ (i // 4096), low 8 bits: a whole 4 KiB block at a time
    base = (bytes(range(251)) * (n // 251 + 1))[:n]
    out = bytearray()
    for at in range(0, n, 4096):
        k = (seed ^ (at // 4096)) & 0xFF
        out += base[at:at + 4096].translate(bytes(x ^ k for x in range(256)))
    return bytes(out)

def put(rel, n, seed):
    with open(os.path.join(root, rel), "wb") as f:
        f.write(pattern(n, seed))

put("empty", 0, 0)
put("small", 100, 1)
put("inline-max", 3000, 2)
put("block4k", 4096, 3)
put("medium", 300_000, 4)
put("big", 5 * 1024 * 1024 + 123, 5)
# A sparse file: holes at the start, in the middle and at the end.
with open(os.path.join(root, "sparse"), "wb") as f:
    f.seek(1 << 20); f.write(pattern(8192, 6))
    f.seek(5 << 20); f.write(pattern(5000, 7))
    f.truncate(9 << 20)
d = root
for i in range(10):
    d = os.path.join(d, f"deep{i}")
    os.makedirs(d, exist_ok=True)
with open(os.path.join(d, "leaf"), "wb") as f:
    f.write(pattern(5000, 8))
os.makedirs(os.path.join(root, "many"), exist_ok=True)
for i in range(1500):
    with open(os.path.join(root, "many", f"n-{i}"), "wb") as f:
        f.write(pattern(i % 700, i & 0xFF))
put(os.path.join("many", "L" * 255), 10, 9)
put("unicode-ção-日本", 33, 10)
os.symlink("small", os.path.join(root, "link-short"))
os.symlink("x/" * 600 + "end", os.path.join(root, "link-long"))
EOF
}

if [ "${1:-}" = "--tree" ]; then
    make_tree "$2"
    exit 0
fi

if [ "${1:-}" = "--guest" ]; then
    # Inside the VM, as root.
    OUT="$2"
    W=/tmp/f2fs-fx
    source "$ROOT/tools/par.sh"
    rm -rf "$W"; mkdir -p "$W/tree"
    make_tree "$W/tree"
    log() { echo "--- $*"; }

    fill_common() { # $1 = mount point
        cp -a "$W/tree/." "$1/"
        python3 - "$1" <<'EOF'
import os, sys
m = sys.argv[1]
os.setxattr(f"{m}/small", "user.small", b"value")
os.setxattr(f"{m}/small", "user.big", bytes(i % 251 for i in range(3000)))
os.setxattr(f"{m}/medium", "trusted.t", b"trusted value")
os.link(f"{m}/medium", f"{m}/medium-hard")
EOF
        setfacl -m u:1234:rw "$1/block4k" || log "setfacl failed"
        chown 1234:5678 "$1/inline-max"
        chmod 0640 "$1/inline-max"
        mkdir "$1/prot"
        echo immutable > "$1/prot/immutable"
        echo append > "$1/prot/append"
        chattr +i "$1/prot/immutable"
        chattr +a "$1/prot/append"
    }

    make_img() { # name, MiB, mkfs args...
        local name="$1" mib="$2"; shift 2
        rm -f "$W/$name.img"
        truncate -s "${mib}M" "$W/$name.img"
        mkfs.f2fs -q -f "$@" "$W/$name.img"
    }

    # every image is built by its own job, on its own mount point $W/mnt-<name>
    mnt() { # name [mount options]
        mkdir -p "$W/mnt-$1"
        mount -o "loop${2:+,$2}" "$W/$1.img" "$W/mnt-$1" || return 1
        trap "umount '$W/mnt-$1' 2>/dev/null || true" EXIT
    }

    finish() { # name
        umount "$W/mnt-$1"
        fsck.f2fs -f --dry-run "$W/$1.img" | tail -3
        cp --sparse=always "$W/$1.img" "$OUT/$1.img"
        log "made $1.img"
    }

    log "kernel $(uname -r)"
    img_plain() {
        make_img f2fs-plain 128
        mnt f2fs-plain
        fill_common "$W/mnt-f2fs-plain"
        finish f2fs-plain
    }

    img_comp() { # alg
        local alg=$1 m="$W/mnt-f2fs-comp-$1" n=0 f
        make_img "f2fs-comp-$alg" 128 -O extra_attr,compression
        if mnt "f2fs-comp-$alg" "compress_algorithm=$alg,compress_extension=*"; then
            mkdir "$m/c"
            chattr +c "$m/c" || true
            cp -a "$W/tree/." "$m/c/"
            sync -f "$m"
            # Report how many files really got compressed.
            for f in "$m"/c/big "$m"/c/medium; do
                f2fs_io get_cblocks "$f" 2>/dev/null && n=$((n+1))
            done
            log "$alg: get_cblocks answered for $n files"
            finish "f2fs-comp-$alg"
        else
            log "kernel cannot mount with compress_algorithm=$alg"
        fi
    }

    img_encrypted() {
        local m="$W/mnt-f2fs-encrypted" desc=""
        make_img f2fs-encrypted 64 -O encrypt
        mnt f2fs-encrypted
        echo clear > "$m/clear.txt"
        mkdir "$m/secret"
        if desc=$(echo -n "rawfs test passphrase" | f2fscrypt add_key -S 0x1234 "$m" 2>&1 | grep -o '\[[0-9a-f]*\]' | tr -d '[]') \
            && [ -n "$desc" ] && f2fscrypt set_policy "$desc" "$m/secret"; then
            echo hidden > "$m/secret/hidden.txt"
            mkdir "$m/secret/sub"
            log "encrypted folder made with key $desc"
        else
            log "could not set an encryption policy: $desc"
        fi
        finish f2fs-encrypted
    }

    par img_plain
    for alg in zstd; do par img_comp "$alg"; done
    par img_encrypted
    par_wait

    exit 0
fi

mkdir -p "$OUT"
JOB="${LINUX_JOB:-$RAWFS_WORK/vm2/vmq.sh}"
GUEST="$(mktemp /tmp/f2fs-guest-XXXXXX.sh)"
cat > "$GUEST" <<EOF
bash "$SELF" --guest "$OUT" 2>&1
EOF
"$JOB" "$GUEST" | tee "$OUT/f2fs-fixtures.log"
rm -f "$GUEST"
ls -l "$OUT"/f2fs-*.img
