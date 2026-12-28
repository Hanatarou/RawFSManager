#!/bin/bash
# Builds and installs the newer judge tools the tests use (CI and developer
# machines). One section per argument: btrfs | xfs | f2fs | makefs | apfsprogs.
# Everything goes to /usr/local (PREFIX), which comes before /usr on the PATH,
# so the tests find the new tool first. Needs root (or sudo) for the install.
#   tools/install_judges.sh btrfs xfs f2fs makefs
# Sections are self-contained; each one clones into its own new, empty
# directory under $WORK (default /tmp/rawfs-judges).
set -euo pipefail
PREFIX=${PREFIX:-/usr/local}
WORK=${WORK:-/tmp/rawfs-judges}
JOBS=${JOBS:-$(nproc)}
SUDO=""
[ "$(id -u)" = 0 ] || SUDO=sudo
mkdir -p "$WORK"
# The sections are defined below; they run from this EXIT trap, once the whole
# file has been read, so new sections can be appended at the end of the file.
ARGS=("$@")
[ "$#" -gt 0 ] || { echo "usage: $0 btrfs|xfs|f2fs|makefs|apfsprogs..." >&2; exit 2; }
trap 'rc=$?; [ "$rc" = 0 ] || exit "$rc"; for s in "${ARGS[@]}"; do "section_$s"; done' EXIT

section_btrfs() {
    # btrfs-progs 6.7+ : simple quotas (-O squota), zoned checks. Tests:
    # btrfs_squota (RAWFS_BTRFS_NEW may name another directory).
    $SUDO apt-get install -y --no-install-recommends build-essential autoconf automake libtool pkg-config \
        git e2fslibs-dev libext2fs-dev libblkid-dev uuid-dev zlib1g-dev liblzo2-dev libzstd-dev libudev-dev \
        libattr1-dev libacl1-dev libsqlite3-dev
    local d="$WORK/btrfs-progs"; rm -rf "$d"
    git clone -q --depth 1 --branch v7.3 https://github.com/kdave/btrfs-progs.git "$d"
    (cd "$d" && ./autogen.sh && ./configure --prefix="$PREFIX" --disable-documentation --disable-python 2>&1 | tail -3 && make -j"$JOBS" && $SUDO make install && $SUDO ldconfig)
}

section_xfs() {
    # xfsprogs 6.13+ : parent pointers (mkfs.xfs -n parent=1) and their
    # xfs_repair checks, xfs_db features. Tests: xfs_pptr, xfs_attri, xfs_rtg
    # (RAWFS_XFSPROGS_NEW may name another directory).
    $SUDO apt-get install -y --no-install-recommends build-essential autoconf automake libtool pkg-config \
        git gettext libinih-dev liburcu-dev libblkid-dev uuid-dev libedit-dev libicu-dev libattr1-dev libdevmapper-dev
    local d="$WORK/xfsprogs"; rm -rf "$d"
    git clone -q --depth 1 --branch v7.3.0 https://git.kernel.org/pub/scm/fs/xfs/xfsprogs-dev.git "$d"
    (cd "$d" && make configure && ./configure --prefix="$PREFIX" --sbindir="$PREFIX/sbin" --bindir="$PREFIX/bin" \
        --enable-editline=yes --disable-static && make -j"$JOBS" && $SUDO make install && $SUDO ldconfig)
}

section_f2fs() {
    # f2fs-tools of git (1.17): device_alias, 16 KiB blocks, packed_ssa.
    # Tests: f2fs_alias, f2fs_bigblock, f2fs_addr32 (RAWFS_F2FSTOOLS_NEW).
    $SUDO apt-get install -y --no-install-recommends build-essential autoconf automake libtool pkg-config \
        git uuid-dev libblkid-dev liblzo2-dev liblz4-dev zlib1g-dev
    local d="$WORK/f2fs-tools"; rm -rf "$d"
    git clone -q https://git.kernel.org/pub/scm/linux/kernel/git/jaegeuk/f2fs-tools.git "$d"
    (cd "$d" && git checkout -q d458300e8ec354403b3746dd36f673c731ad6b06 && ./autogen.sh && \
        ./configure --prefix="$PREFIX" --sbindir="$PREFIX/sbin" --without-selinux && make -j"$JOBS" && $SUDO make install && $SUDO ldconfig)
}

section_makefs() {
    # NetBSD's makefs (ffs images of a directory tree, UFS1/UFS2, both byte
    # orders). Test: ufs_read::ufs_netbsd_makefs_images. Debian and Ubuntu
    # ship it as the package `makefs` (universe on Ubuntu).
    $SUDO apt-get install -y --no-install-recommends makefs
    local d="$WORK/makefs-probe"; rm -rf "$d"; mkdir -p "$d/tree"; echo probe > "$d/tree/f"
    makefs -t ffs -o version=2,density=4096 -s 16m "$d/probe.img" "$d/tree" >/dev/null
    rm -rf "$d"
    # NetBSD's fsck_ffs for Linux (built from the NetBSD sources by
    # judge_ufs42.sh): the judge of the 4.2BSD, big-endian and WAPBL UFS
    # tests (ufs_old42, ufs_oldfs, ufs_roundtrip, ufs_wapbl...). The tests
    # find it at /usr/local/bin/fsck_ffs_netbsd when RAWFS_NBSD_FSCK is unset.
    local here; here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    BUILD_ONLY=1 "$here/judge_ufs42.sh" "$WORK/ufs42-judge"
    $SUDO install -m 755 "$WORK/ufs42-judge/fsck_ffs" "$PREFIX/bin/fsck_ffs_netbsd"
}

section_apfsprogs() {
    # mkapfs + apfsck from linux-apfs/apfsprogs (master). Older tagged
    # versions (v0.2.1 and the distro packages) reject what the newest mkapfs
    # writes, so the tests need master. The Makefiles default DESTDIR to ~,
    # hence DESTDIR=/ with absolute BINDIR/MANDIR.
    local d="$WORK/apfsprogs"; rm -rf "$d"
    git clone -q --depth 1 https://github.com/linux-apfs/apfsprogs "$d"
    for t in mkapfs apfsck; do
        make -C "$d/$t" -j"$JOBS"
        $SUDO make -C "$d/$t" install DESTDIR=/ BINDIR="$PREFIX/bin" MANDIR="$PREFIX/share/man/man8"
    done
    command -v mkapfs apfsck
}

# The sections below are only for the image recipes (tools/recipes.sh).

section_lzfse() {
    $SUDO apt-get install -y --no-install-recommends build-essential git
    local d="$WORK/lzfse"; rm -rf "$d"
    git clone -q https://github.com/lzfse/lzfse "$d"
    (cd "$d" && git checkout -q e634ca58b4821d9f3d560cdc6df5dec02ffc93fd && make -j"$JOBS" INSTALL_PREFIX="$PREFIX" && $SUDO make INSTALL_PREFIX="$PREFIX" install)
}

section_libewf() {
    # the Ex01 writer (the distribution's 2014 build cannot write it); kept
    # apart in $PREFIX/ewf2 so it does not replace the distribution's tools
    $SUDO apt-get install -y --no-install-recommends build-essential zlib1g-dev curl
    local d="$WORK/libewf"; rm -rf "$d"; mkdir -p "$d"
    curl -sSfL -o "$d/src.tar.gz" https://github.com/libyal/libewf/releases/download/20240506/libewf-experimental-20240506.tar.gz
    echo "247d8ee9572392a2404be514d1137f099970f41f240c1134ddc3f04322281c67  $d/src.tar.gz" | sha256sum -c -
    tar -C "$d" -xzf "$d/src.tar.gz"
    (cd "$d/libewf-20240506" && ./configure --prefix="$PREFIX/ewf2" --disable-python && make -j"$JOBS" && $SUDO make install)
}

section_caff4() {
    # aff4imager of c-aff4, with the fixes it needs for today's spdlog and fmt
    $SUDO apt-get install -y --no-install-recommends build-essential autoconf automake libtool pkg-config git \
        libraptor2-dev libspdlog-dev libfmt-dev libtclap-dev uuid-dev liburiparser-dev zlib1g-dev liblz4-dev libsnappy-dev
    local d="$WORK/c-aff4"; rm -rf "$d"
    git clone -q https://github.com/Velocidex/c-aff4 "$d"
    (cd "$d" && git checkout -q 63c9b2c352f9f74fc14c874063c03b06c4d1065c
    sed -i 's|^#ifdef _WIN32$|#include <spdlog/sinks/stdout_sinks.h>\n#include <spdlog/sinks/stdout_color_sinks.h>\n#ifdef _WIN32|' aff4/libaff4.cc
    sed -i '0,/#include "spdlog\/spdlog.h"/s||#include "spdlog/spdlog.h"\n#include "spdlog/sinks/basic_file_sink.h"|' aff4/aff4_imager_utils.cc
    sed -i 's/simple_file_sink_mt/basic_file_sink_mt/g' aff4/aff4_imager_utils.cc
    # the recipe's disk is small: without this it goes in as one zip member
    sed -i 's/input_stream->Size() < 10 \* 1024 \* 1024/input_stream->Size() < 1/' aff4/aff4_imager_utils.cc
    sed -i 's/it\.first, it\.second\.map_offset, it\.second\.target_offset,/it.first, +it.second.map_offset, +it.second.target_offset,/; s/it\.second\.length, it\.second\.target_id);/+it.second.length, +it.second.target_id);/' aff4/aff4_map.cc
    sed -i '0,/^#include/s//#include <climits>\n#include/' aff4/aff4_symstream.cc
    sed -i '/libaff4-c\.cc/d' aff4/Makefile.am    # the C API is not needed
    autoreconf -fi && ./configure CPPFLAGS=-DFMT_DEPRECATED_OSTREAM=1 LIBS=-lfmt && make -j"$JOBS" -C aff4
    $SUDO ./libtool --mode=install install -m 755 aff4/aff4imager "$PREFIX/bin/aff4imager"
    $SUDO ./libtool --mode=install install aff4/libaff4.la "$PREFIX/lib/libaff4.la"
    $SUDO ldconfig)
    "$PREFIX/bin/aff4imager" --version
}

section_pyaff4() {
    # its own requirements do not install on a current Python (--no-deps), and
    # CryptoPlus, imported for encrypted volumes only, is left as a stub
    $SUDO apt-get install -y --no-install-recommends python3-pip python3-yaml libsnappy-dev
    $SUDO pip install --break-system-packages --no-deps pyaff4
    $SUDO pip install --break-system-packages pybindgen
    $SUDO pip install --break-system-packages future rdflib intervaltree lz4 python-snappy expiringdict six cryptography \
        pynacl fastchunking blake3 passlib pycryptodome
    local s; s=$(python3 -c 'import sysconfig; print(sysconfig.get_path("purelib"))')
    $SUDO mkdir -p "$s/CryptoPlus/Cipher"
    $SUDO touch "$s/CryptoPlus/__init__.py"
    echo 'python_AES = None' | $SUDO tee "$s/CryptoPlus/Cipher/__init__.py" >/dev/null
    python3 -c 'import pyaff4.container'
}

section_vdo() {
    # vdoformat and the other user-space tools of dm-vdo
    $SUDO apt-get install -y --no-install-recommends build-essential git uuid-dev zlib1g-dev libdevmapper-dev libdevmapper-event1.02.1
    local d="$WORK/vdo"; rm -rf "$d"
    git clone -q https://github.com/dm-vdo/vdo "$d"
    (cd "$d" && git checkout -q cfe0eeb14e28e4f90b45d57d4cd8355dfa33c30f && make -j"$JOBS" && $SUDO make install)
    command -v vdoformat
}

section_cryptsetup() {
    # cryptsetup of git: no release yet (2.8.9 included) can format or open a
    # LUKS2 volume with cmac(aes) integrity. Test: luks_integrity, which uses it
    # for that case only; the distribution's cryptsetup stays in the PATH.
    $SUDO apt-get install -y --no-install-recommends build-essential git autoconf automake libtool gettext \
        autopoint pkg-config libdevmapper-dev libssl-dev libpopt-dev libjson-c-dev uuid-dev libblkid-dev
    local d="$WORK/cryptsetup"; rm -rf "$d"
    git clone -q https://gitlab.com/cryptsetup/cryptsetup.git "$d"
    (cd "$d" && git checkout -q 5884d43fca874a64d1fbab3e951ee30433d07133 && ./autogen.sh && \
        ./configure --disable-shared --enable-static --disable-asciidoc --disable-ssh-token \
            --disable-external-tokens --disable-nls && make -j"$JOBS" cryptsetup && \
        $SUDO install -D -m 755 cryptsetup "$PREFIX/libexec/rawfs/cryptsetup")
    "$PREFIX/libexec/rawfs/cryptsetup" --version
}
