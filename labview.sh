#!/usr/bin/env bash
# Launcher for the labview egui app on NixOS.
# winit dlopens wayland/xkbcommon libs that aren't on the default linker path,
# so point LD_LIBRARY_PATH at the store paths.
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -f "$DIR/labview" ]; then
  BIN="$DIR/labview"          # standalone bundle layout
  # files copied via FAT32/usb lose the exec bit — restore it, and if the
  # filesystem can't, run the binary through its dynamic loader instead
  if [ ! -x "$BIN" ]; then
    chmod +x "$BIN" 2>/dev/null || true
  fi
elif [ -x "$DIR/target/release/labview" ]; then
  BIN="$DIR/target/release/labview"
else
  BIN="$DIR/target/debug/labview"
fi

WAYLAND_LIB="$(ls -d /nix/store/*-wayland-1.*/lib 2>/dev/null | grep -v '\-dev' | sort -V | tail -1)"
XKB_LIB="$(ls -d /nix/store/*-libxkbcommon-*/lib 2>/dev/null | grep -v '\-dev' | sort -V | tail -1)"

if [ -z "${WAYLAND_LIB:-}" ] || [ -z "${XKB_LIB:-}" ]; then
  echo "warning: could not locate wayland/xkbcommon libs in /nix/store" >&2
fi

export LD_LIBRARY_PATH="${WAYLAND_LIB:-}:${XKB_LIB:-}:${LD_LIBRARY_PATH:-}"
# collapse any empty/double entries
export LD_LIBRARY_PATH="$(echo "$LD_LIBRARY_PATH" | tr ':' '\n' | grep -v '^$' | paste -sd:)"

if [ ! -x "$BIN" ]; then
  # no exec bit and chmod didn't help — invoke via the ELF interpreter
  LOADER="$(readelf -l "$BIN" 2>/dev/null | awk '/interpreter/{print $NF}' | tr -d '[]')"
  if [ -n "${LOADER:-}" ] && [ -e "$LOADER" ]; then
    exec "$LOADER" "$BIN" "$@"
  fi
fi

exec "$BIN" "$@"
