#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ISO="$ROOT_DIR/dist/xd-linux.iso"

if [[ ! -f "$ISO" ]]; then
    echo "ISO not found at $ISO — building first..."
    "$ROOT_DIR/build-iso.sh"
fi

if [[ "${1:-}" == "--nographic" ]]; then
    exec qemu-system-x86_64 \
        -m 512M \
        -cdrom "$ISO" \
        -boot d \
        -nographic
else
    exec qemu-system-x86_64 \
        -m 512M \
        -cdrom "$ISO" \
        -boot d \
        -vga std
fi
