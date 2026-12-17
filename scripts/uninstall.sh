#!/usr/bin/env bash
set -euo pipefail

REMOVE_SYSTEM=0

for arg in "$@"; do
    case "$arg" in
        --system)
            REMOVE_SYSTEM=1
            ;;
        -h|--help)
            cat <<'EOF'
Usage: scripts/uninstall.sh [--system]

Options:
  --system  Also remove /etc/udev/rules.d/99-waykey.rules via sudo and reload udev
EOF
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

BIN_DIR="${HOME}/.local/bin"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/waykey"
SYSTEMD_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user"
DATA_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}"
APPLICATIONS_DIR="${DATA_DIR}/applications"
ICONS_DIR="${DATA_DIR}/icons/hicolor/scalable/apps"

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now waykey.service 2>/dev/null || true
    systemctl --user disable --now waykeyd.service 2>/dev/null || true
fi

rm -f "${SYSTEMD_DIR}/waykey.service" "${SYSTEMD_DIR}/waykeyd.service"
rm -f "${BIN_DIR}/waykey" "${BIN_DIR}/waykeyd" "${BIN_DIR}/waykeyctl" "${BIN_DIR}/waykey-gui"
rm -f "${APPLICATIONS_DIR}/waykey.desktop" "${ICONS_DIR}/waykey.svg"

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload || true
fi

echo "Removed WayKey user binaries and systemd unit."
echo "User configuration preserved at: ${CONFIG_DIR}"

if [[ "${REMOVE_SYSTEM}" -eq 1 ]]; then
    sudo rm -f /etc/udev/rules.d/99-waykey.rules
    sudo udevadm control --reload-rules
    sudo udevadm trigger
    echo "Removed /etc/udev/rules.d/99-waykey.rules."
else
    cat <<'EOF'

To remove the system udev rule manually, run:
  sudo rm -f /etc/udev/rules.d/99-waykey.rules
  sudo udevadm control --reload-rules && sudo udevadm trigger
EOF
fi
