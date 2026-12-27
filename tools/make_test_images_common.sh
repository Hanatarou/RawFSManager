# Shared by the image recipes (source it from bash; running it does nothing).
#
#   recipe_out [DIR]      sets OUT: DIR, else $RAWFS_FIXTURES_OUT, else
#                         target/images; never inside fixtures/ (the stored
#                         test images are not rewritten by any recipe)
#   recipe_input REL      the path of an input: in OUT if there, else in fixtures/
#   recipe_in_vm SCRIPT [ARGS]  unless already in a test machine, runs SCRIPT
#                         there ($LINUX_JOB or $RAWFS_WORK/vm2/vmq.sh) and exits
#                         (RAWFS_IN_VM=1: use this machine's kernel)
#   recipe_scratch [SIZE] sets SCRATCH: a new folder, a tmpfs when it can be
#                         mounted (loop images over 9p are slow)
# the PAR the caller chose, if any (par.sh, sourced later, fills in this machine's)
RECIPE_PAR="${PAR:-}"
RECIPE_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"

recipe_out() {
    OUT="$(realpath -m "${1:-${RAWFS_FIXTURES_OUT:-$RECIPE_ROOT/target/images}}")"
    case "$OUT/" in
        "$RECIPE_ROOT/fixtures/"*) echo "image recipes do not write into fixtures/: $OUT" >&2; exit 2;;
    esac
    mkdir -p "$OUT"
}

recipe_input() {
    if [ -e "$OUT/$1" ]; then echo "$OUT/$1"; else echo "$RECIPE_ROOT/fixtures/$1"; fi
}

recipe_in_vm() {
    if [ -n "${RAWFS_IN_VM:-}" ] || grep -qs 'runcmd=' /proc/cmdline; then return 0; fi
    local run="${LINUX_JOB:-${RAWFS_WORK:-$RECIPE_ROOT/.base-work}/vm2/vmq.sh}" job v rc=0
    command -v "$run" >/dev/null || {
        echo "no test machine at $run (bash tools/vm2/setup.sh), or set RAWFS_IN_VM=1 to use this kernel" >&2
        exit 1
    }
    job=$(mktemp /tmp/recipe-job-XXXXXX.sh)
    {
        echo '#!/bin/sh'
        echo 'export RAWFS_IN_VM=1'
        [ -z "$RECIPE_PAR" ] || printf 'export PAR=%q\n' "$RECIPE_PAR"
        for v in RAWFS_FIXTURES_OUT RAWFS_WORK BASE_OUT BASE_TOOLS; do
            [ -z "${!v:-}" ] || printf 'export %s=%q\n' "$v" "${!v}"
        done
        printf 'exec bash'; printf ' %q' "$@"; echo
    } > "$job"
    chmod +x "$job"
    "$run" "$job" || rc=$?
    rm -f "${job:?}"
    exit "$rc"
}

recipe_scratch() {
    SCRATCH=$(mktemp -d /tmp/recipe.XXXXXX)
    mount -t tmpfs -o size="${1:-1500M}" tmpfs "$SCRATCH" 2>/dev/null || true
    trap 'umount -l "${SCRATCH:?}" 2>/dev/null; rm -rf "${SCRATCH:?}"' EXIT
}
