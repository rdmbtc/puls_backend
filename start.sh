#!/usr/bin/env bash
set -euo pipefail

APP_DIR="${PULS_APP_DIR:-/opt/puls-backend}"

if [ -f "$APP_DIR/.env" ]; then
  set -a
  # shellcheck disable=SC1091
  source "$APP_DIR/.env"
  set +a
fi

BIN="$APP_DIR/rust/app/target/release/server"
if [ ! -x "$BIN" ] && [ -x "/usr/local/bin/puls-server" ]; then
  BIN="/usr/local/bin/puls-server"
fi

if [ ! -x "$BIN" ]; then
  cargo build --release --manifest-path "$APP_DIR/rust/app/Cargo.toml"
fi

exec "$BIN" "$@"
