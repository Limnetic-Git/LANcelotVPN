#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

UNIT=/etc/systemd/system/lancelot.service
DESKTOP=/usr/local/share/applications/lancelot.desktop

case "${1:-}" in
  "") ;;
  --uninstall)
    sudo systemctl disable --now lancelot.service || true
    sudo rm -f "$UNIT" "$DESKTOP" /usr/local/bin/lancelot-client /usr/local/bin/lancelot-gui
    sudo systemctl daemon-reload
    echo "Удалено. Настройки и ключ устройства остались в /var/lib/lancelot"
    echo "Для полной очистки (включая состояние и TUN): ./clean-linux.sh"
    exit 0
    ;;
  --purge)
    exec "$(dirname "${BASH_SOURCE[0]}")/clean-linux.sh"
    ;;
  *)
    echo "Использование: ./install-linux.sh [--uninstall|--purge]"
    echo "Ставит демон LANcelot (systemd) и GUI для текущего пользователя."
    echo "  --uninstall  удалить сервис и бинарники (состояние остаётся)"
    echo "  --purge      полная очистка, включая состояние и TUN-интерфейс"
    [[ "$1" == "-h" || "$1" == "--help" ]] && exit 0
    exit 1
    ;;
esac

if [[ "$EUID" -eq 0 ]]; then
  echo "Запусти без sudo: демоном сможет управлять тот, кто его установил." >&2
  exit 1
fi

cargo build --release -p lancelot-client -p lancelot-gui

UNIT_TMP="$(mktemp)"
trap 'rm -f "$UNIT_TMP"' EXIT
sed -e "s/^User=.*/User=$(id -un)/" -e "s/^Group=.*/Group=$(id -gn)/" \
  packaging/lancelot.service > "$UNIT_TMP"

sudo install -Dm755 -t /usr/local/bin target/release/lancelot-client target/release/lancelot-gui
sudo install -Dm644 "$UNIT_TMP" "$UNIT"
sudo install -Dm644 packaging/lancelot.desktop "$DESKTOP"
sudo systemctl daemon-reload
sudo systemctl enable lancelot.service
sudo systemctl restart lancelot.service

echo "Готово. Открой LANcelot из меню приложений или командой lancelot-gui"
echo "Журнал демона: journalctl -u lancelot -f"
