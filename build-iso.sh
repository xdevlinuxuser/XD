#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INITRAMFS="$ROOT_DIR/build/initramfs"
ISO_DIR="$ROOT_DIR/build/iso"
DIST_DIR="$ROOT_DIR/dist"
OUT_ISO="$DIST_DIR/xd-linux.iso"

echo "==> [1/5] Building xd-init (xd, xdctl, xd-splash, xd-bootimg)..."
cargo build --release --manifest-path "$ROOT_DIR/xd-init/Cargo.toml"
REL="$ROOT_DIR/xd-init/target/release"

if [[ ! -f "$ROOT_DIR/boot/splash.tga" || ! -f "$ROOT_DIR/rootfs/etc/xd/splash.fb" ]]; then
    echo "==> [1.5/5] Generating default boot splash from boot/cat.gif..."
    "$ROOT_DIR/add-boot-image.sh" "$ROOT_DIR/boot/cat.gif"
fi

echo "==> [2/5] Assembling initramfs..."
rm -rf "$INITRAMFS" "$ISO_DIR"
mkdir -p "$INITRAMFS"/{bin,sbin,etc,proc,sys,dev,run,tmp,var/log,root,usr/lib}
ln -sf usr/lib "$INITRAMFS/lib"
ln -sf usr/lib "$INITRAMFS/lib64"
ln -sf lib "$INITRAMFS/usr/lib64"
mkdir -p "$ISO_DIR/boot/grub" "$DIST_DIR"

cp "$REL/xd" "$INITRAMFS/sbin/xd"
cp "$REL/xdctl" "$INITRAMFS/sbin/xdctl"
cp "$REL/xd-splash" "$INITRAMFS/sbin/xd-splash"
chmod 755 "$INITRAMFS/sbin/xd" "$INITRAMFS/sbin/xdctl" "$INITRAMFS/sbin/xd-splash"

# Kernel executes /init as PID 1
ln -sf /sbin/xd "$INITRAMFS/init"

# BusyBox + applet symlinks
BUSYBOX_BIN="$(command -v busybox)"
cp "$BUSYBOX_BIN" "$INITRAMFS/bin/busybox"
chmod 755 "$INITRAMFS/bin/busybox"
for app in $("$BUSYBOX_BIN" --list); do
    if [[ ! -e "$INITRAMFS/bin/$app" && ! -e "$INITRAMFS/sbin/$app" ]]; then
        ln -sf /bin/busybox "$INITRAMFS/bin/$app"
    fi
done

# Copy required shared libraries for xd, xdctl, xd-splash, and busybox
copy_deps() {
    local bin="$1"
    ldd "$bin" 2>/dev/null | awk '
        /=> \// { print $3 }
        /^\t\// { print $1 }
    ' | while read -r lib; do
        if [[ -f "$lib" ]]; then
            local base
            base="$(basename "$lib")"
            local dest="$INITRAMFS/usr/lib/$base"
            if [[ ! -f "$dest" ]]; then
                cp -L "$lib" "$dest"
                chmod 755 "$dest"
            fi
        fi
    done
}

copy_deps "$INITRAMFS/sbin/xd"
copy_deps "$INITRAMFS/sbin/xdctl"
copy_deps "$INITRAMFS/sbin/xd-splash"
copy_deps "$INITRAMFS/bin/busybox"

# Overlay rootfs/ (units, rc, shutdown, motd, splash.fb, splash.ansi)
cp -a "$ROOT_DIR/rootfs/." "$INITRAMFS/"
chmod 755 "$INITRAMFS/etc/xd/rc" "$INITRAMFS/etc/xd/shutdown"

echo "==> [3/5] Packing initramfs.cpio.gz..."
(
    cd "$INITRAMFS"
    find . -print0 | cpio --null -o --format=newc --quiet | gzip -9 > "$ISO_DIR/boot/initramfs.img"
)

echo "==> [4/5] Copying kernel and GRUB2 boot splash..."
KERNEL="${XD_KERNEL:-}"
if [[ -z "$KERNEL" ]]; then
    KERNEL="$(ls -1 /boot/vmlinuz-* 2>/dev/null | sort -V | tail -n 1 || true)"
fi
if [[ -z "$KERNEL" || ! -r "$KERNEL" ]]; then
    echo "Error: no readable kernel found in /boot/vmlinuz-* (set XD_KERNEL=/path/to/vmlinuz)" >&2
    exit 1
fi
cp "$KERNEL" "$ISO_DIR/boot/vmlinuz"
cp "$ROOT_DIR/boot/splash.tga" "$ISO_DIR/boot/grub/splash.tga"

cat > "$ISO_DIR/boot/grub/grub.cfg" <<'EOF'
set timeout=5
set default=0

insmod all_video
insmod gfxterm
insmod tga

set gfxmode=1024x768,auto
set gfxpayload=keep
terminal_output gfxterm

background_image /boot/grub/splash.tga

set menu_color_normal=white/black
set menu_color_highlight=black/light-cyan

menuentry "XD Linux (xd-init + Custom Splash)" {
    linux /boot/vmlinuz quiet loglevel=1 vga=791
    initrd /boot/initramfs.img
}

menuentry "XD Linux (Serial Console / QEMU -nographic)" {
    linux /boot/vmlinuz console=ttyS0,115200 loglevel=3
    initrd /boot/initramfs.img
}
EOF

echo "==> [5/5] Building bootable ISO with grub-mkrescue..."
if command -v mformat >/dev/null 2>&1; then
    grub-mkrescue -o "$OUT_ISO" "$ISO_DIR" 2>&1 | tail -n 5
else
    grub-mkrescue -d /usr/lib/grub/i386-pc -o "$OUT_ISO" "$ISO_DIR" 2>&1 | tail -n 5
fi

echo ""
echo "Done! Bootable ISO created at:"
echo "  $OUT_ISO ($(du -h "$OUT_ISO" | cut -f1))"
echo "Test it with:"
echo "  ./run-qemu.sh              # Graphical (GRUB + animated cat.gif splash)"
echo "  ./run-qemu.sh --nographic  # Serial console"
