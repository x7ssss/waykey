#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

# Detect whether we are running from an extracted pre-built release tarball
# (binaries in the same directory as install.sh) or from a source checkout
# (scripts/install.sh with binaries in target/release/).
if [[ -x "${SCRIPT_DIR}/waykeyd" && -x "${SCRIPT_DIR}/waykeyctl" && -x "${SCRIPT_DIR}/waykey-gui" && -d "${SCRIPT_DIR}/packaging" ]]; then
    BUNDLE_ROOT="${SCRIPT_DIR}"
    BIN_SRC="${SCRIPT_DIR}"
    PREBUILT=1
else
    BUNDLE_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
    BIN_SRC="${BUNDLE_ROOT}/target/release"
    PREBUILT=0
fi

INSTALL_SYSTEM=0
FORCE_BUILD=0

for arg in "$@"; do
    case "$arg" in
        --system)
            INSTALL_SYSTEM=1
            ;;
        --build)
            FORCE_BUILD=1
            ;;
        -h|--help)
            cat <<'EOF'
Usage: install.sh [--build] [--system]

Options:
  --build   Run `cargo build --release` before installing (source checkout only)
  --system  Also run sudo commands to install the udev rule and add $USER to the `input` group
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

if [[ "${PREBUILT}" -eq 0 ]]; then
    if [[ "${FORCE_BUILD}" -eq 1 ]] || [[ ! -x "${BIN_SRC}/waykeyd" ]] || [[ ! -x "${BIN_SRC}/waykeyctl" ]] || [[ ! -x "${BIN_SRC}/waykey-gui" ]]; then
        echo "Building release binaries..."
        (cd "${BUNDLE_ROOT}" && cargo build --release)
    fi
fi

mkdir -p "${BIN_DIR}" "${CONFIG_DIR}" "${SYSTEMD_DIR}" "${APPLICATIONS_DIR}" "${ICONS_DIR}"

install -m 0755 "${BIN_SRC}/waykeyd" "${BIN_DIR}/waykeyd"
install -m 0755 "${BIN_SRC}/waykeyctl" "${BIN_DIR}/waykeyctl"
install -m 0755 "${BIN_SRC}/waykey-gui" "${BIN_DIR}/waykey-gui"
ln -sfn "${BIN_DIR}/waykeyd" "${BIN_DIR}/waykey"

install -m 0644 "${BUNDLE_ROOT}/packaging/waykey.svg" "${ICONS_DIR}/waykey.svg"
sed "s|^Exec=waykey-gui$|Exec=${BIN_DIR}/waykey-gui|" "${BUNDLE_ROOT}/packaging/waykey.desktop" > "${APPLICATIONS_DIR}/waykey.desktop"
chmod 0644 "${APPLICATIONS_DIR}/waykey.desktop"
echo "Installed desktop entry:  ${APPLICATIONS_DIR}/waykey.desktop"

if [[ ! -f "${CONFIG_DIR}/config.toml" ]]; then
    install -m 0644 "${BUNDLE_ROOT}/examples/config.toml" "${CONFIG_DIR}/config.toml"
    echo "Installed starter config: ${CONFIG_DIR}/config.toml"
else
    echo "Keeping existing config:  ${CONFIG_DIR}/config.toml"
fi

if [[ -f "${BUNDLE_ROOT}/examples/script.lua" ]]; then
    if [[ ! -f "${CONFIG_DIR}/script.lua" ]]; then
        install -m 0644 "${BUNDLE_ROOT}/examples/script.lua" "${CONFIG_DIR}/script.lua"
        echo "Installed starter script: ${CONFIG_DIR}/script.lua"
    else
        echo "Keeping existing script:  ${CONFIG_DIR}/script.lua"
    fi
fi

install -m 0644 "${BUNDLE_ROOT}/packaging/waykeyd.service" "${SYSTEMD_DIR}/waykeyd.service"
echo "Installed user service:   ${SYSTEMD_DIR}/waykeyd.service"

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload || true
fi

if [[ "${INSTALL_SYSTEM}" -eq 1 ]]; then
    echo "Installing udev rule and adding ${USER} to the 'input' group (sudo)..."
    sudo install -Dm644 "${BUNDLE_ROOT}/packaging/99-waykey.rules" /etc/udev/rules.d/99-waykey.rules
    sudo udevadm control --reload-rules
    sudo udevadm trigger
    sudo usermod -aG input "${USER}"
    echo "System setup complete. Log out and back in for the 'input' group change to take effect."
else
    cat <<EOF

User-level installation complete:
  - ${BIN_DIR}/waykeyd (symlinked as ${BIN_DIR}/waykey)
  - ${BIN_DIR}/waykeyctl
  - ${BIN_DIR}/waykey-gui
  - ${APPLICATIONS_DIR}/waykey.desktop
  - ${ICONS_DIR}/waykey.svg
  - ${SYSTEMD_DIR}/waykeyd.service

Run these commands once to grant non-root /dev/input and /dev/uinput access:
  sudo install -Dm644 "${BUNDLE_ROOT}/packaging/99-waykey.rules" /etc/udev/rules.d/99-waykey.rules
  sudo udevadm control --reload-rules && sudo udevadm trigger
  sudo usermod -aG input "\$USER"

Then log out and back in, verify with:
  ${BIN_DIR}/waykeyctl doctor

And enable the user service:
  systemctl --user enable --now waykeyd.service
EOF
fi
