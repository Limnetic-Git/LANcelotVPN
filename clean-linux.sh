#!/usr/bin/env bash
set -euo pipefail

# Полная очистка LANcelot (и остатков старого RustLAN) на Linux:
# останавливает сервис, удаляет TUN-интерфейс, состояние и установленные файлы.

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  cat <<'EOF'
Использование: ./clean-linux.sh
Полностью удаляет LANcelot: сервис systemd, TUN-интерфейс lancelot0,
состояние (/var/lib/lancelot, /var/lib/lancelot-cli), бинарники и ярлык.
Также чистит остатки старого RustLAN.
EOF
  exit 0
fi

if [[ "$EUID" -eq 0 ]]; then
  echo "Запусти без sudo: скрипт сам вызовет sudo там, где нужно." >&2
  exit 1
fi

echo "==> Останавливаю сервисы"
sudo systemctl disable --now lancelot.service 2>/dev/null || true
sudo systemctl disable --now rustlan.service 2>/dev/null || true

echo "==> Завершаю процессы"
pkill -f lancelot-client 2>/dev/null || true
pkill -f lancelot-gui 2>/dev/null || true
pkill -f vpn-client 2>/dev/null || true

echo "==> Удаляю TUN-интерфейсы"
for iface in lancelot0 rustlan0; do
  sudo ip link delete "$iface" 2>/dev/null || true
done

echo "==> Удаляю состояние и файлы"
sudo rm -rf /var/lib/lancelot /var/lib/lancelot-cli /run/lancelot
sudo rm -rf /var/lib/rustlan /var/lib/rustlan-cli /run/rustlan
sudo rm -f /etc/systemd/system/lancelot.service \
           /etc/systemd/system/rustlan.service \
           /usr/local/bin/lancelot-client \
           /usr/local/bin/lancelot-gui \
           /usr/local/bin/vpn-client \
           /usr/local/bin/rustlan-gui \
           /usr/local/share/applications/lancelot.desktop \
           /usr/local/share/applications/rustlan.desktop
sudo systemctl daemon-reload
sudo systemctl reset-failed lancelot.service 2>/dev/null || true
sudo systemctl reset-failed rustlan.service 2>/dev/null || true

echo "==> Проверка"
if ip link show lancelot0 >/dev/null 2>&1; then
  echo "Внимание: интерфейс lancelot0 всё ещё существует" >&2
else
  echo "Интерфейс lancelot0 удалён"
fi
if [[ -f /etc/systemd/system/lancelot.service ]]; then
  echo "Внимание: юнит lancelot.service всё ещё существует" >&2
else
  echo "Сервис lancelot.service удалён"
fi
echo "Готово. Теперь можно распаковать архив и запустить ./lancelot-gui как на чистой машине."
