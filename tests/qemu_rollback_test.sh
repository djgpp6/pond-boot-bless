#!/bin/sh
# End-to-end QEMU/OVMF rollback test for pond-boot-bless.
#
# Proves with a headless serial console:
#   Boot 1: pending -> trying, picks trial-entry
#   Boot 2 (unblessed): trying -> fallback, picks fallback-entry
#   Boot 3: stays fallback, picks fallback-entry
#   Blessed run: pending -> trying -> bless -> idle, next boot keeps trial-entry
#
# The test grubx64.efi is built from ONLY Pond's exact 29 modules (see
# /tmp/pond_arch.md, grub/PKGBUILD _efi_modules). If the host GRUB package
# does not ship Pond's custom `efibootnext` module, a placeholder module with
# that name is used so the exact module list still builds. The placeholder is
# never called by the test configuration.
#
# If QEMU, OVMF firmware, mtools or GRUB tools are missing the script prints
# SKIP and exits 0. Set POND_REQUIRE_QEMU_TEST=1 (or run under CI) to make
# missing dependencies a hard failure instead.
set -eu

ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
if [ -n "${POND_BOOT_BLESS_BIN:-}" ]; then
  BIN="$POND_BOOT_BLESS_BIN"
elif [ -n "${CARGO_TARGET_DIR:-}" ]; then
  BIN="$CARGO_TARGET_DIR/debug/pond-boot-bless"
else
  BIN="$ROOT/target/debug/pond-boot-bless"
fi

# Pond's exact 29 GRUB modules from grub/PKGBUILD _efi_modules.
POND_MODULES="normal configfile echo test search linux chain efifwsetup loadenv efibootnext reboot part_gpt part_msdos fat btrfs ext2 gfxterm gfxmenu png font efi_gop all_video memdisk tar search_fs_uuid boot gzio gettext terminal"

missing=""
for tool in qemu-system-x86_64 grub-mkimage mkfs.vfat mcopy mmd timeout; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    missing="$missing $tool"
  fi
done

OVMF_CODE=""
OVMF_VARS=""
for pair in \
  "/usr/share/OVMF/OVMF_CODE.fd:/usr/share/OVMF/OVMF_VARS.fd" \
  "/usr/share/OVMF/OVMF_CODE_4M.fd:/usr/share/OVMF/OVMF_VARS_4M.fd" \
  "/usr/share/edk2/ovmf/OVMF_CODE.fd:/usr/share/edk2/ovmf/OVMF_VARS.fd" \
  "/usr/share/edk2/x64/OVMF_CODE.4m.fd:/usr/share/edk2/x64/OVMF_VARS.4m.fd" \
  "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd:/usr/share/edk2-ovmf/x64/OVMF_VARS.fd"
do
  code="${pair%%:*}"
  vars="${pair##*:}"
  if [ -f "$code" ] && [ -f "$vars" ]; then
    OVMF_CODE="$code"
    OVMF_VARS="$vars"
    break
  fi
done
if [ -z "$OVMF_CODE" ]; then
  missing="$missing OVMF-firmware"
fi

if [ -n "$missing" ]; then
  if [ "${POND_REQUIRE_QEMU_TEST:-0}" = "1" ] || [ -n "${CI:-}" ]; then
    echo "FAIL: QEMU rollback test cannot run; missing:$missing" >&2
    exit 1
  fi
  echo "SKIP: QEMU rollback test not run; missing:$missing"
  exit 0
fi

if [ ! -x "$BIN" ]; then
  cargo build --offline --manifest-path "$ROOT/Cargo.toml" >/dev/null
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT INT TERM

ESP_IMG="$WORK/esp.img"
ENV_HOST="$WORK/grubenv"
VARS_COPY="$WORK/OVMF_VARS.fd"
MARKER="$WORK/rolled-back"
FALLBACK_MARKER="$WORK/fallback-marker"
GRUB_MOD_DIR="${POND_GRUB_MOD_DIR:-/usr/lib/grub/x86_64-efi}"

fail() {
  echo "FAIL: $*" >&2
  for log in "$WORK"/boot*.log; do
    if [ -f "$log" ]; then
      echo "--- $log ---" >&2
      cat "$log" >&2
    fi
  done
  exit 1
}

# Confirm the test module list is exactly Pond's 29 modules.
# shellcheck disable=SC2086
set -- $POND_MODULES
[ "$#" -eq 29 ] || fail "Pond module list has $# entries, expected 29"

# Build a 40 MiB FAT32 ESP image with a fixed volume ID and install GRUB plus
# config. 40 MiB keeps the FAT32 cluster count above OVMF's minimum.
dd if=/dev/zero of="$ESP_IMG" bs=1M count=40 status=none
mkfs.vfat -F 32 -n PONDESP -i 12340000 "$ESP_IMG" >/dev/null
mmd -i "$ESP_IMG" ::/EFI ::/EFI/BOOT ::/EFI/pond

# Use a module directory that overlays the host's x86_64-efi modules. If the
# host lacks Pond's efibootnext module, synthesize a named placeholder from
# the harmless `true` module so grub-mkimage can build the exact 29-module
# image. The drop-in does not call efibootnext.
if [ -f "$GRUB_MOD_DIR/efibootnext.mod" ]; then
  MKIMAGE_DIR="$GRUB_MOD_DIR"
else
  command -v objcopy >/dev/null 2>&1 \
    || fail "host GRUB lacks efibootnext.mod and objcopy is not installed"
  [ -f "$GRUB_MOD_DIR/true.mod" ] \
    || fail "host GRUB lacks both efibootnext.mod and true.mod"
  MKIMAGE_DIR="$WORK/grub-modules"
  mkdir -p "$MKIMAGE_DIR"
  for f in "$GRUB_MOD_DIR"/*; do
    ln -s "$f" "$MKIMAGE_DIR/$(basename "$f")"
  done
  rm -f "$MKIMAGE_DIR/efibootnext.mod" "$MKIMAGE_DIR/moddep.lst"
  cp "$GRUB_MOD_DIR/true.mod" "$MKIMAGE_DIR/efibootnext.mod"
  printf 'efibootnext\0' > "$WORK/modname.bin"
  objcopy --update-section ".modname=$WORK/modname.bin" \
    "$MKIMAGE_DIR/efibootnext.mod"
  cp "$GRUB_MOD_DIR/moddep.lst" "$MKIMAGE_DIR/moddep.lst"
  echo 'efibootnext:' >> "$MKIMAGE_DIR/moddep.lst"
  echo "NOTE: host GRUB lacks efibootnext.mod; using a named placeholder module"
fi

# shellcheck disable=SC2086
grub-mkimage -O x86_64-efi -d "$MKIMAGE_DIR" -o "$WORK/grubx64.efi" -p /EFI/pond \
  $POND_MODULES
mcopy -i "$ESP_IMG" "$WORK/grubx64.efi" ::/EFI/pond/grubx64.efi
mcopy -i "$ESP_IMG" "$WORK/grubx64.efi" ::/EFI/BOOT/BOOTX64.EFI

# Generate the drop-in output with a fake grub-probe for the FAT volume ID.
cat > "$WORK/fake-grub-probe" <<'EOF'
#!/bin/sh
case "$1" in
  --target=fs) echo "fat" ;;
  --target=fs_uuid) echo "1234-0000" ;;
  *) exit 1 ;;
esac
EOF
chmod +x "$WORK/fake-grub-probe"
POND_GRUB_PROBE="$WORK/fake-grub-probe" POND_ESP_DIR="$ESP_IMG" \
  sh "$ROOT/grub/07_pond_boot_bless" > "$WORK/dropin.cfg"

{
  cat <<'EOF'
set timeout=0
set default=0
EOF
  cat "$WORK/dropin.cfg"
  cat <<'EOF'
menuentry "Pond trial" --id trial-entry {
  echo "PICKED=trial-entry"
  reboot
}
menuentry "Pond fallback" --id fallback-entry {
  echo "PICKED=fallback-entry"
  reboot
}
EOF
} > "$WORK/grub.cfg"
mcopy -i "$ESP_IMG" "$WORK/grub.cfg" ::/EFI/pond/grub.cfg

put_env() {
  mcopy -o -i "$ESP_IMG" "$ENV_HOST" ::/EFI/pond/grubenv
}

get_env() {
  mcopy -n -o -i "$ESP_IMG" ::/EFI/pond/grubenv "$ENV_HOST"
}

assert_state() {
  wanted="$1"
  get_env
  status_out="$("$BIN" status --env "$ENV_HOST" --json)"
  case "$status_out" in
    *"\"state\":\"$wanted\""*) ;;
    *) fail "expected state $wanted, got: $status_out" ;;
  esac
}

run_qemu() {
  log="$1"
  cp "$OVMF_VARS" "$VARS_COPY"
  timeout 60 qemu-system-x86_64 \
    -machine q35 -m 256 -nographic -no-reboot \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$VARS_COPY" \
    -drive format=raw,file="$ESP_IMG" \
    -net none > "$log" 2>&1 || true
}

run_qemu_ro() {
  log="$1"
  cp "$OVMF_VARS" "$VARS_COPY"
  timeout 60 qemu-system-x86_64 \
    -machine q35 -m 256 -nographic -no-reboot \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$VARS_COPY" \
    -drive if=none,id=esp_ro,format=raw,readonly=on,file="$ESP_IMG" -device virtio-blk-pci,drive=esp_ro \
    -net none > "$log" 2>&1 || true
}

assert_log() {
  log="$1"
  wanted="$2"
  if ! grep -q -- "$wanted" "$log"; then
    fail "expected '$wanted' in $log"
  fi
}

echo "== TEST: arm and unblessed rollback =="
"$BIN" init --env "$ENV_HOST" >/dev/null
"$BIN" arm --target trial-entry --fallback fallback-entry --id gen-1 \
  --grub-cfg "$WORK/grub.cfg" --env "$ENV_HOST" >/dev/null
put_env

# Boot 1: pending -> trying, boots trial-entry.
run_qemu "$WORK/boot1.log"
assert_log "$WORK/boot1.log" "PICKED=trial-entry"
assert_state trying
echo "Boot 1: pending -> trying, PICKED=trial-entry"

# Boot 2: unblessed, trying -> fallback, boots fallback-entry.
run_qemu "$WORK/boot2.log"
assert_log "$WORK/boot2.log" "PICKED=fallback-entry"
assert_state fallback
echo "Boot 2: trying -> fallback, PICKED=fallback-entry"

# bless on fallback writes the marker and keeps state fallback.
"$BIN" bless --env "$ENV_HOST" --marker "$FALLBACK_MARKER" >/dev/null
[ -f "$FALLBACK_MARKER" ] || fail "fallback bless did not write marker"
assert_state fallback

# Boot 3: stays fallback, boots fallback-entry.
run_qemu "$WORK/boot3.log"
assert_log "$WORK/boot3.log" "PICKED=fallback-entry"
assert_state fallback
echo "Boot 3: stays fallback, PICKED=fallback-entry"

echo "== TEST: blessed run =="
"$BIN" clear --env "$ENV_HOST" >/dev/null
"$BIN" arm --target trial-entry --fallback fallback-entry --id gen-2 \
  --grub-cfg "$WORK/grub.cfg" --env "$ENV_HOST" >/dev/null
put_env
rm -f "$MARKER"

# Boot 1 of blessed run: pending -> trying, boots trial-entry.
run_qemu "$WORK/boot_bless1.log"
assert_log "$WORK/boot_bless1.log" "PICKED=trial-entry"
assert_state trying
echo "Blessed Boot 1: pending -> trying, PICKED=trial-entry"

# Host bless turns trying -> idle, with no fallback marker.
"$BIN" bless --env "$ENV_HOST" --marker "$MARKER" >/dev/null
[ ! -e "$MARKER" ] || fail "bless wrote fallback marker for state trying"
put_env
assert_state idle
echo "bless: trying -> idle"

# Next boot stays idle and keeps trial-entry.
run_qemu "$WORK/boot_bless2.log"
assert_log "$WORK/boot_bless2.log" "PICKED=trial-entry"
assert_state idle
[ ! -e "$MARKER" ] || fail "idle boot wrote fallback marker"
echo "Blessed Boot 2: stays idle, PICKED=trial-entry"

echo "== TEST: read-only ESP save_env failure refuses trial boot =="
"$BIN" clear --env "$ENV_HOST" >/dev/null
"$BIN" arm --target trial-entry --fallback fallback-entry --id gen-ro \
  --grub-cfg "$WORK/grub.cfg" --env "$ENV_HOST" >/dev/null
put_env
run_qemu_ro "$WORK/boot_ro.log"
assert_log "$WORK/boot_ro.log" "failed to persist trying state"
assert_log "$WORK/boot_ro.log" "PICKED=fallback-entry"
assert_state pending
echo "Read-only ESP: refused trial boot, PICKED=fallback-entry, state stayed pending"

echo "PASS: QEMU rollback test"
