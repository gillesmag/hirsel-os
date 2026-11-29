#!/usr/bin/env bash
# Assemble a real bare-metal UEFI-bootable GPT disk image for Hirsel-OS Desktop (x86-64).
# Uses Fuchsia's official `make-fuchsia-vol` + compiled Gigaboot UEFI bootloader (`fuchsia-efi.efi`)
# to create a compliant FAT32 ESP (`EFI/BOOT/BOOTX64.EFI`), A/B/R Zircon + VBMeta slots,
# ABR `durable_boot` metadata, and unsparsed Fxfs workstation volume.
#
# Usage:
#   ./scripts/build_uefi_usb.sh [output_image_path]
#   sudo dd if=out/hirsel-desktop-uefi.img of=/dev/sdX bs=4M status=progress conv=fsync
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FUCHSIA="$ROOT/third-party/fuchsia"
BUILD_DIR="$FUCHSIA/out/hirsel-desktop.x64"
PB_DIR="$BUILD_DIR/obj/products/hirsel_desktop/hirsel_desktop.x64/product_bundle"
PB_SYS="$PB_DIR/system_a"
PB_REC="$PB_DIR/system_r"
OUT_IMG="${1:-$ROOT/out/hirsel-desktop-uefi.img}"
FXFS_RAW="$ROOT/out/hirsel-desktop-fxfs.raw"
CMDLINE_FILE="$ROOT/out/hirsel-desktop-uefi.cmdline"

MAKE_VOL="$BUILD_DIR/host_x64/make-fuchsia-vol"
MKFS_FAT="$BUILD_DIR/host_x64/mkfs-msdosfs"
EFI_BIN="$BUILD_DIR/kernel.efi_x64/fuchsia-efi.efi"

if [[ ! -f "$PB_SYS/fuchsia.zbi" || ! -f "$PB_SYS/fxfs.sparse.blk" ]]; then
  echo "ERROR: Product bundle not found at $PB_SYS. Run 'just build-desktop' first." >&2
  exit 1
fi

if [[ ! -x "$MAKE_VOL" || ! -x "$MKFS_FAT" ]]; then
  echo "=== Building host tools (make-fuchsia-vol + mkfs-msdosfs) ==="
  (
    cd "$FUCHSIA"
    PATH="$FUCHSIA/.jiri_root/bin:$PATH" \
      fx --dir out/hirsel-desktop.x64 build --host //tools/make-fuchsia-vol //zircon/third_party/uapp/mkfs-msdosfs
  )
fi

if [[ ! -f "$EFI_BIN" ]]; then
  echo "=== Building Gigaboot UEFI bootloader (fuchsia-efi.efi) ==="
  (
    cd "$FUCHSIA"
    PATH="$FUCHSIA/.jiri_root/bin:$PATH" \
      fx --dir out/hirsel-desktop.x64 build '//src/firmware/gigaboot/cpp:fuchsia-efi(//src/firmware/gigaboot/cpp:kernel.efi_x64)'
  )
fi

mkdir -p "$(dirname "$OUT_IMG")" "$ROOT/out"

echo "=== 1. Unsparsing Fxfs workstation volume ==="
python3 "$ROOT/scripts/unsparse_fxfs.py" "$PB_SYS/fxfs.sparse.blk" "$FXFS_RAW"

# Bare-metal UEFI kernel cmdline embedded in ESP
cat > "$CMDLINE_FILE" <<'EOF'
zircon.nodename=hirsel-desktop
EOF

ZIRCON_R="$PB_SYS/fuchsia.zbi"
VBMETA_R="$PB_SYS/fuchsia.vbmeta"
if [[ -f "$PB_REC/zedboot.zbi" && -f "$PB_REC/zedboot.vbmeta" ]]; then
  ZIRCON_R="$PB_REC/zedboot.zbi"
  VBMETA_R="$PB_REC/zedboot.vbmeta"
fi

# Calculate exact compact image size:
#   64 MiB ESP + 3x64 MiB A/B/R ZBI + VBMeta + misc + unsparsed Fxfs (~2048 MiB) + 128 MiB slack
FXFS_BYTES="$(stat -c '%s' "$FXFS_RAW")"
IMG_BYTES=$(( FXFS_BYTES + 400 * 1024 * 1024 ))
# Round up to 4 MiB boundary
IMG_BYTES=$(( ((IMG_BYTES + 4194303) / 4194304) * 4194304 ))

rm -f "$OUT_IMG"
echo "=== 2. Assembling bare-metal UEFI GPT image via make-fuchsia-vol ==="
"$MAKE_VOL" \
  --arch x64 \
  --mkfs-msdosfs "$MKFS_FAT" \
  --bootloader "$EFI_BIN" \
  --cmdline "$CMDLINE_FILE" \
  --zbi "$PB_SYS/fuchsia.zbi" \
  --zedboot "$ZIRCON_R" \
  --zircon-a "$PB_SYS/fuchsia.zbi" \
  --vbmeta-a "$PB_SYS/fuchsia.vbmeta" \
  --zircon-b "$PB_SYS/fuchsia.zbi" \
  --vbmeta-b "$PB_SYS/fuchsia.vbmeta" \
  --zircon-r "$ZIRCON_R" \
  --vbmeta-r "$VBMETA_R" \
  --abr-boot a \
  --abr-size 67108864 \
  --efi-size 67108864 \
  --use-fxfs \
  --fxfs "$FXFS_RAW" \
  --resize "$IMG_BYTES" \
  --verbose \
  "$OUT_IMG"

rm -f "$FXFS_RAW" "$CMDLINE_FILE"
echo "=== Done ==="
ls -lh "$OUT_IMG"
echo "Flash to USB 3.0 drive with:"
echo "  sudo dd if=$OUT_IMG of=/dev/sdX bs=4M status=progress conv=fsync"
