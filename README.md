# XD Linux & `xd-init`

A lightweight, systemd-inspired Linux init system (`xd` + `xdctl`) written in Rust, paired with a pure-Rust custom boot image processor (`xd-bootimg`), animated framebuffer splash (`xd-splash`), and bootable Linux ISO builder.

## Features
- **PID 1 Init (`xd`)**: Unit files (`/etc/xd/units/*.unit`), `After=`/`Requires=` dependency resolution, process supervision (`Restart=always|on-failure|no`), per-unit log capture (`/run/xd/logs/`), and Unix socket IPC (`/run/xd/xd.sock`).
- **Smart CLI (`xdctl`)**: `status`, `list`, `start`, `stop`, `restart`, `enable`, `disable`, `reload`, `logs`, `bootlog`, `tree`, `poweroff`, `reboot`, `halt` — with command aliases, prefix matching, and typo suggestions.
- **Pure-Rust Boot Splash (`xd-bootimg` + `xd-splash`)**: Uses `boot/cat.gif` by default to generate a GRUB2 splash (`splash.tga`), animated Linux framebuffer splash (`/dev/fb0`), and 24-bit ANSI console fallback. Press **`ESC`** during boot to view live boot logs (`dmesg` + `/run/xd/boot.log`).
- **Bootable ISO Builder**: `./build-iso.sh` creates `dist/xd-linux.iso` and `./run-qemu.sh` boots it in QEMU.

## Quick Start
```bash
# Optional: set a custom boot image (.gif, .bmp, .ppm)
./add-boot-image.sh boot/cat.gif

# Build the bootable Linux ISO
./build-iso.sh

# Boot in QEMU (graphical or --nographic)
./run-qemu.sh
```
