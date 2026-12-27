#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  cat <<'EOF'
Использование: ./run-server.sh [адрес:порт]
По умолчанию слушает 0.0.0.0:51820 (можно задать через LANCELOT_BIND).
EOF
  exit 0
fi

BIND_ADDR="${1:-${LANCELOT_BIND:-0.0.0.0:51820}}"
BIN="target/release/lancelot-server"

if [[ ! -x "$BIN" ]] || command -v cargo >/dev/null; then
  cargo build --release -p lancelot-server
fi

exec "$BIN" "$BIND_ADDR"
