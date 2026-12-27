#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

SERVER="${LANCELOT_SERVER:-89.110.90.193:51820}"
ROOM="${LANCELOT_ROOM:-}"
PASSWORD="${LANCELOT_PASSWORD:-}"

usage() {
  cat <<'EOF'
Использование:
  ./run-client.sh [-s <ip:port>] -r <комната> [-p <пароль>]

Пароль лучше передавать через LANCELOT_PASSWORD или ввести интерактивно
(без -p скрипт запросит его скрытым вводом).

Переменные окружения:
  LANCELOT_SERVER    Адрес сервера (по умолчанию 89.110.90.193:51820)
  LANCELOT_ROOM      Название комнаты
  LANCELOT_PASSWORD  Пароль комнаты
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -s|--server)
      SERVER="${2:-}"
      shift 2
      ;;
    -r|--room)
      ROOM="${2:-}"
      shift 2
      ;;
    -p|--password)
      PASSWORD="${2:-}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Неизвестный аргумент: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [[ -z "$SERVER" || -z "$ROOM" ]]; then
  echo "Нужно указать комнату (-r)." >&2
  usage >&2
  exit 1
fi

if [[ -z "$PASSWORD" ]]; then
  read -r -s -p "Пароль комнаты '$ROOM': " PASSWORD
  echo
  if [[ -z "$PASSWORD" ]]; then
    echo "Пароль не может быть пустым." >&2
    exit 1
  fi
fi

BIN="target/release/lancelot-client"
if [[ ! -x "$BIN" ]] || command -v cargo >/dev/null; then
  # Собираем до sudo, чтобы target/ не принадлежал root
  cargo build --release -p lancelot-client
fi

export LANCELOT_PASSWORD="$PASSWORD"

if [[ "$EUID" -eq 0 ]]; then
  exec "$BIN" --server "$SERVER" --room "$ROOM"
else
  exec sudo --preserve-env=LANCELOT_PASSWORD "$BIN" --server "$SERVER" --room "$ROOM"
fi
