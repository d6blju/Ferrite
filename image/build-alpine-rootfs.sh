#!/usr/bin/env bash
# Build Ferrite read-only Alpine rootfs/squashfs image and persistent sparse data disk.
set -euo pipefail

OUT_DIR="${1:-./out}"
DATA_DISK_GB="${DATA_DISK_GB:-20}"
MAX_SYS_MB="${MAX_SYS_MB:-50}"

mkdir -p "$OUT_DIR"

echo "[1/3] Building Alpine container image via image/Dockerfile.alpine..."
docker build -f image/Dockerfile.alpine -t ferrite-rootfs:latest .

CID=$(docker create ferrite-rootfs:latest)
trap 'docker rm -f "$CID" >/dev/null 2>&1 || true' EXIT

ROOTFS_TAR="$OUT_DIR/ferrite-rootfs.tar"
docker export "$CID" -o "$ROOTFS_TAR"

if command -v mksquashfs >/dev/null 2>&1; then
    ROOTFS_DIR="$OUT_DIR/rootfs-tree"
    rm -rf "$ROOTFS_DIR"
    mkdir -p "$ROOTFS_DIR"
    tar -xf "$ROOTFS_TAR" -C "$ROOTFS_DIR"
    SQUASH="$OUT_DIR/ferrite-system.squashfs"
    mksquashfs "$ROOTFS_DIR" "$SQUASH" -comp zstd -noappend
    rm -rf "$ROOTFS_DIR"
    SIZE_MB=$(( $(stat -c%s "$SQUASH") / 1024 / 1024 ))
    echo "[2/3] Built read-only system disk $SQUASH (${SIZE_MB}MB, limit=${MAX_SYS_MB}MB)"
    if [ "$SIZE_MB" -gt "$MAX_SYS_MB" ]; then
        echo "WARNING: system image ${SIZE_MB}MB exceeds target ${MAX_SYS_MB}MB" >&2
    fi
else
    echo "[2/3] mksquashfs not found; exported rootfs tar at $ROOTFS_TAR"
fi

DATA_IMG="$OUT_DIR/ferrite-data.img"
truncate -s "${DATA_DISK_GB}G" "$DATA_IMG"
echo "[3/3] Created sparse persistent data disk $DATA_IMG (logical=${DATA_DISK_GB}G)"
