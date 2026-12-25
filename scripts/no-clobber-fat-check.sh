#!/usr/bin/env bash
# The real-filesystem check of `--no-clobber` where hard links do not exist
# (L2-WRT-023, L3-RS-017). It mounts a FAT image, which Linux will not hard-link
# on, and runs the decoder there:
#
#   1. the filesystem refuses a hard link (else this check proves nothing);
#   2. `decode --no-clobber` is refused, exit 1, naming the way out, and leaves
#      nothing on the filesystem -- no output, no empty file, no temp, no probe;
#   3. `--no-clobber --separate-errors --allow-partial` is refused the same way;
#   4. without `--no-clobber` the same decode succeeds there.
#
# The Rust unit tests reach the same refusal through a test seam; this is the
# kernel's own FAT driver saying no. Needs sudo (loop mount) and mkfs.vfat.
#
# Usage: scripts/no-clobber-fat-check.sh path/to/aero1553
set -euo pipefail

bin=$(realpath "$1")
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
mnt="$work/fat"

cleanup() {
    if mountpoint -q "$mnt"; then sudo umount "$mnt"; fi
    rm -rf "$work"
}
trap cleanup EXIT

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

# A recording: the conformance suite's three-record IRIG input.
python3 - "$root/tests/conformance/inputs/basic-multi-record.hex" "$work/in.mie" <<'EOF'
import sys
digits = "".join("".join(l.split("#")[0].split()) for l in open(sys.argv[1]))
open(sys.argv[2], "wb").write(bytes.fromhex(digits))
EOF

truncate -s 32M "$work/fat.img"
mkfs.vfat "$work/fat.img" >/dev/null
mkdir "$mnt"
sudo mount -o "loop,uid=$(id -u),gid=$(id -g)" "$work/fat.img" "$mnt"

# 1. The premise: this filesystem cannot link.
touch "$mnt/a"
if ln "$mnt/a" "$mnt/b" 2>/dev/null; then
    fail "FAT accepted a hard link; the check would prove nothing"
fi
rm -f "$mnt/a"
echo "ok: the FAT mount refuses hard links"

expect_refused() {
    local label=$1
    shift
    local code=0
    "$bin" decode "$work/in.mie" "$@" 2>"$work/stderr" || code=$?
    [ "$code" -eq 1 ] || { cat "$work/stderr" >&2; fail "$label: exit $code, expected 1"; }
    grep -q -- "--no-clobber needs a hard link" "$work/stderr" \
        || { cat "$work/stderr" >&2; fail "$label: the refusal does not name its cause"; }
    grep -q -- "or drop --no-clobber" "$work/stderr" \
        || { cat "$work/stderr" >&2; fail "$label: the refusal does not name the way out"; }
    local left
    left=$(ls -A "$mnt")
    [ -z "$left" ] || fail "$label: left on the filesystem: $left"
    echo "ok: $label is refused, exit 1, nothing left behind"
}

# 2 and 3.
expect_refused "decode --no-clobber" -o "$mnt/out.csv" --no-clobber
expect_refused "decode --no-clobber --separate-errors --allow-partial" \
    -o "$mnt/out.csv" --no-clobber --separate-errors --allow-partial

# 4. Without the flag nothing changes: the decode writes there.
"$bin" decode "$work/in.mie" -o "$mnt/out.csv" 2>"$work/stderr" \
    || { cat "$work/stderr" >&2; fail "decode without --no-clobber failed"; }
"$bin" decode "$work/in.mie" -o "$work/ref.csv"
cmp -s "$mnt/out.csv" "$work/ref.csv" || fail "the FAT output differs from the reference"
echo "ok: without --no-clobber the decode writes to FAT as anywhere else"
