#!/usr/bin/env bash
# F2FS fixtures made by the Linux kernel. Output goes to
# ${RAWFS_FIXTURES_OUT:-target/images} (names below).
#
#   tools/make_test_images_f2fs.sh              boots the Linux VM
#                                               ($RAWFS_WORK/vm2/vmq.sh,
#                                               or LINUX_JOB=...) and builds:
#   f2fs-kernel.img                  extra_attr, inode_checksum, sb_checksum,
#                                    flexible_inline_xattr, inode_crtime,
#                                    lost_found: the source tree, xattrs
#                                    (inline and in a node), ACLs, hard links,
#                                    immutable/append-only files
#   f2fs-plain.img                   no optional feature, same tree
#   f2fs-comp-<alg>.img              compression (lzo, lz4, zstd, lzo-rle):
#                                    the tree, compressed with chattr +c
#   f2fs-casefold.img                casefold (utf8), a +F folder
#   f2fs-encrypted.img               encrypt: a folder under an fscrypt
#                                    policy (when the key can be added)
#   f2fs-fsync-pending.img           data fsynced after the last checkpoint,
#                                    then shut down: roll-forward pending
#   f2fs-orphan.img                  an open, unlinked file at shutdown
#   f2fs-fixtures.log                what the guest did
#
#   tools/make_test_images_f2fs.sh --tree DIR   only writes the source tree
#                                               (the tests rebuild it to
#                                               compare with the fixtures)
#
# Requires f2fs-tools (mkfs.f2fs, f2fs_io, f2fscrypt), python3, setfacl,
# chattr, and a Linux kernel with f2fs (in the VM).
# Where the tools and virtual machines kept outside the project live.
RAWFS_TOOLS="$(cd "$(dirname "$0")/../tools" && pwd)"
RAWFS_WORK="${RAWFS_WORK:-$(dirname "$RAWFS_TOOLS")/.base-work}"
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/make_test_images_common.sh"
. "$HERE/par.sh"

make_tree() {
    python3 - "$1" <<'EOF'
import os, sys
root = sys.argv[1]
os.makedirs(root, exist_ok=True)

def pattern(n, seed):
    # byte i is (i % 251) ^ seed ^ (i // 4096), made a block at a time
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
    recipe_out "$2"
    recipe_scratch
    W=$SCRATCH
    mkdir -p "$W/tree"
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

    finish() { # name
        umount "$W/mnt-$1"
        fsck.f2fs -f --dry-run "$W/$1.img" | tail -3
        cp --sparse=always "$W/$1.img" "$OUT/$1.img"
        rm -f "${W:?}/${1:?}.img"
        log "made $1.img"
    }
    mnt() { # name [,mount options]: mounts $W/name.img on $M
        M="$W/mnt-$1"; mkdir -p "$M"
        mount -o "loop${2:-}" "$W/$1.img" "$M"
    }

    log "kernel $(uname -r)"
    plain_image() { # name, mkfs args...
        local name=$1; shift
        make_img "$name" 128 "$@"
        mnt "$name"
        fill_common "$M"
        finish "$name"
    }
    comp_image() { # algorithm
        local alg=$1 n=0 f
        make_img "f2fs-comp-$alg" 128 -O extra_attr,compression
        if mnt "f2fs-comp-$alg" ",compress_algorithm=$alg,compress_extension=*"; then
            mkdir "$M/c"
            chattr +c "$M/c" || true
            cp -a "$W/tree/." "$M/c/"
            sync -f "$M"
            # Report how many files really got compressed.
            for f in "$M"/c/big "$M"/c/medium; do
                f2fs_io get_cblocks "$f" 2>/dev/null && n=$((n+1))
            done
            log "$alg: get_cblocks answered for $n files"
            finish "f2fs-comp-$alg"
        else
            log "kernel cannot mount with compress_algorithm=$alg"
        fi
    }
    casefold() {
        make_img f2fs-casefold 64 -O casefold -C utf8
        mnt f2fs-casefold
        mkdir "$M/cf"
        chattr +F "$M/cf" || log "chattr +F failed"
        echo "mixed" > "$M/cf/MiXeD.txt"
        mkdir "$M/cf/SubDir"
        for i in $(seq 0 299); do echo "$i" > "$M/cf/File-$i"; done
        echo plain > "$M/plain.txt"
        finish f2fs-casefold
    }
    encrypted() {
        make_img f2fs-encrypted 64 -O encrypt
        mnt f2fs-encrypted
        echo clear > "$M/clear.txt"
        mkdir "$M/secret"
        if desc=$(echo -n "rawfs test passphrase" | f2fscrypt add_key -S 0x1234 "$M" 2>&1 | grep -o '\[[0-9a-f]*\]' | tr -d '[]') \
            && [ -n "$desc" ] && f2fscrypt set_policy "$desc" "$M/secret"; then
            echo hidden > "$M/secret/hidden.txt"
            mkdir "$M/secret/sub"
            log "encrypted folder made with key $desc"
        else
            log "could not set an encryption policy: $desc"
        fi
        finish f2fs-encrypted
    }
    par plain_image f2fs-kernel -O extra_attr,inode_checksum,sb_checksum,flexible_inline_xattr,inode_crtime,lost_found
    par plain_image f2fs-plain
    for alg in lzo lz4 zstd lzo-rle; do par comp_image "$alg"; done
    par casefold
    par encrypted
    # The two images below are about what is NOT yet checkpointed: nothing else
    # may run (or sync) while they are made.
    par_wait

    # fsync after the last checkpoint, then a shutdown without one.
    make_img f2fs-fsync-pending 64 -O extra_attr,inode_checksum
    mnt f2fs-fsync-pending
    echo before > "$M/before.txt"
    sync -f "$M"
    python3 - "$M" <<'EOF'
import os, sys
fd = os.open(f"{sys.argv[1]}/fsynced.txt", os.O_CREAT | os.O_WRONLY, 0o644)
os.write(fd, b"after the checkpoint\n" * 100)
os.fsync(fd)
os.close(fd)
EOF
    f2fs_io shutdown 2 "$M" || log "shutdown failed"
    umount "$M"
    cp --sparse=always "$W/f2fs-fsync-pending.img" "$OUT/"
    log "made f2fs-fsync-pending.img"

    # An unlinked file still open at shutdown: an orphan in the checkpoint.
    make_img f2fs-orphan 64 -O extra_attr,inode_checksum
    mnt f2fs-orphan
    echo keep > "$M/keep.txt"
    python3 - "$M" <<'EOF'
import os, subprocess, sys
m = sys.argv[1]
fd = os.open(f"{m}/orphan", os.O_CREAT | os.O_WRONLY, 0o644)
os.write(fd, b"x" * 100000)
os.fsync(fd)
os.unlink(f"{m}/orphan")
os.sync()
subprocess.run(["f2fs_io", "shutdown", "1", m])
os.close(fd)
EOF
    umount "$M"
    cp --sparse=always "$W/f2fs-orphan.img" "$OUT/"
    log "made f2fs-orphan.img"
    exit 0
fi

recipe_out
JOB="${LINUX_JOB:-$RAWFS_WORK/vm2/vmq.sh}"
GUEST="$(mktemp /tmp/f2fs-guest-XXXXXX.sh)"
cat > "$GUEST" <<EOF
${RECIPE_PAR:+PAR=$RECIPE_PAR} bash "$HERE/make_test_images_f2fs.sh" --guest "$OUT" 2>&1
EOF
"$JOB" "$GUEST" | tee "$OUT/f2fs-fixtures.log"
rm -f "$GUEST"
ls -l "$OUT"/f2fs-*.img
