#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BOOTIMG_BIN="$ROOT_DIR/xd-init/target/release/xd-bootimg"

if [[ $# -lt 1 ]]; then
    echo "Usage: $0 <image-file> [--build]"
    echo "Supported formats: .gif (static & animated), .bmp, .ppm"
    echo "Default boot image: boot/cat.gif"
    echo "Example: $0 boot/cat.gif --build"
    exit 1
fi

IMG_PATH="$1"
DO_BUILD="${2:-}"

if [[ ! -f "$IMG_PATH" ]]; then
    echo "Error: image not found: $IMG_PATH" >&2
    exit 1
fi

if [[ ! -x "$BOOTIMG_BIN" ]]; then
    echo "Building xd-bootimg (Rust)..."
    cargo build --release --manifest-path "$ROOT_DIR/xd-init/Cargo.toml" --bin xd-bootimg
fi

mkdir -p "$ROOT_DIR/boot" "$ROOT_DIR/rootfs/etc/xd"

"$BOOTIMG_BIN" "$IMG_PATH" \
    --tga "$ROOT_DIR/boot/splash.tga" \
    --fb "$ROOT_DIR/rootfs/etc/xd/splash.fb" \
    --ansi "$ROOT_DIR/rootfs/etc/xd/splash.ansi"

echo ""
echo "Custom boot image updated (pure Rust xd-bootimg)!"
echo "  GRUB2 splash : $ROOT_DIR/boot/splash.tga"
echo "  FB splash    : $ROOT_DIR/rootfs/etc/xd/splash.fb"
echo "  ANSI splash  : $ROOT_DIR/rootfs/etc/xd/splash.ansi"

if [[ "$DO_BUILD" == "--build" ]]; then
    exec "$ROOT_DIR/build-iso.sh"
else
    echo "Run ./build-iso.sh to rebuild dist/xd-linux.iso with the new boot image."
fi
