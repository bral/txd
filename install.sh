#!/bin/sh
set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
MANIFEST="$SCRIPT_DIR/txd/Cargo.toml"

if ! command -v cargo >/dev/null 2>&1; then
  printf 'error: cargo not found on PATH. Install Rust via https://rustup.rs and re-run.\n' >&2
  exit 1
fi

if [ ! -f "$MANIFEST" ]; then
  printf 'error: %s not found\n' "$MANIFEST" >&2
  exit 1
fi

printf 'Building txd (release)...\n'
cargo build --release --manifest-path "$MANIFEST"

SRC="$SCRIPT_DIR/txd/target/release/txd"
if [ ! -f "$SRC" ]; then
  printf 'error: expected release binary at %s\n' "$SRC" >&2
  exit 1
fi

INSTALL_DIR="${TXD_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$INSTALL_DIR"

DEST="$INSTALL_DIR/txd"
TMP="$DEST.tmp.$$"
trap 'rm -f "$TMP"' EXIT INT TERM

cp "$SRC" "$TMP"
chmod 755 "$TMP"

if [ "$(uname -s)" = "Darwin" ]; then
  # Ad-hoc sign the staged copy before atomic swap so macOS arm64 AMFI never
  # invalidates an in-place vnode signature (SIGKILL / Killed: 9).
  codesign -s - -f "$TMP" >/dev/null 2>&1
fi

mv -f "$TMP" "$DEST"
trap - EXIT INT TERM

printf '✔ Installed txd to %s\n' "$DEST"

case ":${PATH:-}:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    printf '\nNote: %s is not on your PATH. Add it to your shell profile:\n' "$INSTALL_DIR"
    printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
    ;;
esac

printf '\nNext steps in any Git repository:\n'
printf '  txd init --mcp && txd doctor\n'
