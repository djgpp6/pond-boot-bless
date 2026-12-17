#!/bin/sh
# FAT32 atomic environment-block test for pond-boot-bless.
#
# Mounts a FAT32 image and runs the helper's real init/arm/clear/bless
# operations against it. This exercises write_atomic() on the filesystem used
# by the EFI System Partition instead of copying files with mtools.
#
# Requires root (or passwordless sudo) for a loop mount. If the environment
# cannot mount a loop device the script prints SKIP and exits 0. Set
# POND_REQUIRE_FAT32_TEST=1 (or run under CI) to make that a hard failure.
set -eu

ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
if [ -n "${POND_BOOT_BLESS_BIN:-}" ]; then
  BIN="$POND_BOOT_BLESS_BIN"
elif [ -n "${CARGO_TARGET_DIR:-}" ]; then
  BIN="$CARGO_TARGET_DIR/debug/pond-boot-bless"
else
  BIN="$ROOT/target/debug/pond-boot-bless"
fi

missing=""
for tool in mkfs.vfat mount umount grub-editenv dd sha256sum; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    missing="$missing $tool"
  fi
done
if [ -n "$missing" ]; then
  if [ "${POND_REQUIRE_FAT32_TEST:-0}" = "1" ] || [ -n "${CI:-}" ]; then
    echo "FAIL: FAT32 atomic test cannot run; missing:$missing" >&2
    exit 1
  fi
  echo "SKIP: FAT32 atomic test not run; missing:$missing"
  exit 0
fi

SUDO=""
if [ "$(id -u)" -ne 0 ]; then
  if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
    SUDO="sudo"
  else
    if [ "${POND_REQUIRE_FAT32_TEST:-0}" = "1" ] || [ -n "${CI:-}" ]; then
      echo "FAIL: FAT32 atomic test requires root or passwordless sudo" >&2
      exit 1
    fi
    echo "SKIP: FAT32 atomic test requires root or passwordless sudo"
    exit 0
  fi
fi

if [ ! -x "$BIN" ]; then
  cargo build --offline --manifest-path "$ROOT/Cargo.toml" >/dev/null
fi

WORK="$(mktemp -d)"
MNT="$WORK/mnt"
IMG="$WORK/esp.img"
MOUNTED=0
cleanup() {
  if [ "$MOUNTED" = "1" ]; then
    $SUDO umount "$MNT" 2>/dev/null || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

mkdir -p "$MNT"
dd if=/dev/zero of="$IMG" bs=1M count=40 status=none
mkfs.vfat -F 32 -n PONDTEST "$IMG" >/dev/null
if ! $SUDO mount -o loop,uid="$(id -u)",gid="$(id -g)" "$IMG" "$MNT" 2>"$WORK/mount.err"; then
  if [ "${POND_REQUIRE_FAT32_TEST:-0}" = "1" ] || [ -n "${CI:-}" ]; then
    echo "FAIL: cannot mount FAT32 image: $(cat "$WORK/mount.err")" >&2
    exit 1
  fi
  echo "SKIP: cannot mount FAT32 image: $(cat "$WORK/mount.err")"
  exit 0
fi
MOUNTED=1

ENV="$MNT/EFI/pond/grubenv"
GRUB_CFG="$WORK/grub.cfg"
MARKER="$WORK/rolled-back"

cat > "$GRUB_CFG" <<'EOF'
menuentry 'Pond' --id 'trial-entry' {
  linux /vmlinuz
}
menuentry 'Pond LTS' --id 'fallback-entry' {
  linux /vmlinuz-lts
}
EOF

assert_grubenv() {
  if ! grub-editenv "$ENV" list | grep -qx "$1"; then
    echo "grub-editenv list:" >&2
    grub-editenv "$ENV" list >&2 || true
    fail "grub-editenv did not report $1"
  fi
}

assert_grubenv_absent() {
  if grub-editenv "$ENV" list | grep -q "^$1="; then
    fail "grub-editenv unexpectedly reported $1"
  fi
}

assert_block_size() {
  size="$(wc -c < "$ENV" | tr -d ' ')"
  [ "$size" -eq 1024 ] || fail "environment block is $size bytes, expected 1024"
}

echo "== TEST: init on FAT32 =="
"$BIN" init --env "$ENV" >/dev/null
assert_block_size
assert_grubenv "pond_boot_state=idle"
"$BIN" status --env "$ENV" --json | grep -q '"state":"idle"' \
  || fail "status did not report idle after init"

echo "== TEST: arm on FAT32 =="
"$BIN" arm --target trial-entry --fallback fallback-entry --id gen-1 \
  --grub-cfg "$GRUB_CFG" --env "$ENV" >/dev/null
assert_block_size
assert_grubenv "pond_boot_state=pending"
assert_grubenv "pond_boot_target=trial-entry"
assert_grubenv "pond_boot_fallback=fallback-entry"
assert_grubenv "pond_boot_id=gen-1"

echo "== TEST: bless trying -> idle on FAT32 =="
grub-editenv "$ENV" set pond_boot_state=trying
"$BIN" bless --env "$ENV" --marker "$MARKER" >/dev/null
assert_block_size
assert_grubenv "pond_boot_state=idle"
[ ! -e "$MARKER" ] || fail "bless wrote fallback marker for trying state"

echo "== TEST: bless fallback -> marker on FAT32 =="
grub-editenv "$ENV" set pond_boot_state=fallback
"$BIN" bless --env "$ENV" --marker "$MARKER" >/dev/null
assert_block_size
assert_grubenv "pond_boot_state=fallback"
[ -f "$MARKER" ] || fail "bless on fallback did not write marker"

echo "== TEST: clear on FAT32 =="
"$BIN" clear --env "$ENV" >/dev/null
assert_block_size
assert_grubenv "pond_boot_state=idle"
assert_grubenv_absent pond_boot_target
assert_grubenv_absent pond_boot_fallback
assert_grubenv_absent pond_boot_id

echo "== TEST: failed write preserves existing block on FAT32 =="
"$BIN" arm --target trial-entry --fallback fallback-entry --id gen-good \
  --grub-cfg "$GRUB_CFG" --env "$ENV" >/dev/null
BEFORE="$(sha256sum "$ENV" | awk '{print $1}')"

# Fill the filesystem so creating/writing the temporary block fails.
# Shrink the write size until even a single-byte append fails, then verify
# that no space remains. This is deterministic for every FAT cluster size.
FILLER="$MNT/filler"
dd if=/dev/zero of="$FILLER" bs=1M status=none 2>/dev/null || true
for block_size in 64K 4K 512 1; do
  while dd if=/dev/zero bs="$block_size" count=1 status=none >> "$FILLER" 2>/dev/null; do :; done
done
if dd if=/dev/zero bs=1 count=1 status=none >> "$FILLER" 2>/dev/null; then
  fail "could not fill FAT32 filesystem: space remained for another byte"
fi

if "$BIN" arm --target trial-entry --fallback fallback-entry --id gen-full \
  --grub-cfg "$GRUB_CFG" --env "$ENV" >/dev/null 2>"$WORK/full.err"; then
  fail "arm succeeded on a full filesystem"
fi
AFTER="$(sha256sum "$ENV" | awk '{print $1}')"
[ "$BEFORE" = "$AFTER" ] || fail "failed write changed the existing environment block"
assert_grubenv "pond_boot_state=pending"
assert_grubenv "pond_boot_target=trial-entry"
if find "$MNT/EFI/pond" -name '.*.tmp.*' | grep -q .; then
  fail "failed write left a temporary file behind"
fi
rm -f "$FILLER"

echo "== TEST: leftover partial temp file is ignored on FAT32 =="
printf 'partial' > "$MNT/EFI/pond/.grubenv.tmp.99999.0"
assert_grubenv "pond_boot_state=pending"
"$BIN" status --env "$ENV" --json | grep -q '"state":"pending"' \
  || fail "status failed with a stale temp file present"
"$BIN" clear --env "$ENV" >/dev/null
assert_block_size
assert_grubenv "pond_boot_state=idle"
rm -f "$MNT/EFI/pond/.grubenv.tmp.99999.0"

echo "PASS: FAT32 atomic environment-block test"
