#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"

echo "=== WayKey User-Session Installer ==="
echo "1. Installing udev rule to /etc/udev/rules.d/99-waykey.rules (requires sudo)..."
sudo install -Dm644 "${SCRIPT_DIR}/99-waykey.rules" /etc/udev/rules.d/99-waykey.rules
sudo udevadm control --reload-rules
sudo udevadm trigger

echo "2. Adding current user (${USER}) to the 'input' group..."
sudo usermod -aG input "${USER}"

echo "3. Installing default config (if not present)..."
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/waykey"
mkdir -p "${CONFIG_DIR}/scripts"
if [ ! -f "${CONFIG_DIR}/config.toml" ]; then
    cp "${REPO_ROOT}/examples/default_config.toml" "${CONFIG_DIR}/config.toml"
    cp "${REPO_ROOT}/examples/scripts/window_macros.lua" "${CONFIG_DIR}/scripts/window_macros.lua"
    echo "   Created ${CONFIG_DIR}/config.toml"
else
    echo "   Keeping existing ${CONFIG_DIR}/config.toml"
fi

echo "4. Installing systemd --user unit..."
SYSTEMD_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
mkdir -p "${SYSTEMD_DIR}"
install -m644 "${SCRIPT_DIR}/waykeyd.service" "${SYSTEMD_DIR}/waykeyd.service"
systemctl --user daemon-reload

echo ""
echo "Done! Log out and back in for the 'input' group to take effect, then run:"
echo "  waykeyctl doctor"
echo "  waykeyd --dry-run --config \"${CONFIG_DIR}/config.toml\""
echo "  systemctl --user enable --now waykeyd"
