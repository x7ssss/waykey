# WayKey

WayKey is a lightweight Wayland-native keyboard remapper, hotstring expander, and macro daemon for Linux, officially targeting KDE Plasma 6 Wayland (other Wayland compositors run in global-only mode). Built in Rust with a separate software-rendered Slint GUI (0 MB VRAM) and KDE system tray.

Author: x7sss
License: GNU General Public License v3.0 (GPL-3.0-only). See [LICENSE](LICENSE).

## Install

### 1. Runtime dependencies

Install `wl-clipboard` for clipboard-based hotstrings (multiline text, Unicode, and long replacements):

Arch / CachyOS:

```bash
sudo pacman -S wl-clipboard
```

Fedora:

```bash
sudo dnf install wl-clipboard
```

Debian / Ubuntu:

```bash
sudo apt install wl-clipboard
```

### 2. Recommended: Pre-built binary install

Download the latest `waykey-v*-linux-x86_64.tar.gz` archive from [Releases](https://github.com/x7ssss/waykey/releases), extract it, and run `./install.sh`:

```bash
tar -xzf waykey-v0.1.0-linux-x86_64.tar.gz
cd waykey-v0.1.0-linux-x86_64
./install.sh
```

Grant your user non-root access to `/dev/input` and `/dev/uinput`:

```bash
sudo install -Dm644 packaging/99-waykey.rules /etc/udev/rules.d/99-waykey.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
sudo usermod -aG input "$USER"
```

(Alternatively, run `./install.sh --system` to execute those three `sudo` commands automatically.)

Log out and back in so the `input` group membership takes effect, then enable and start the user service:

```bash
systemctl --user enable --now waykeyd.service
```

Make sure `~/.local/bin` is in your `PATH`.

### 3. Optional: Build from source

Build dependencies on Debian/Ubuntu: `pkg-config`, `libxkbcommon-dev`, `libwayland-dev`, `libfontconfig1-dev`, `libudev-dev`.
On Arch/CachyOS: `pkgconf`, `libxkbcommon`, `wayland`, `fontconfig`.

```bash
git clone https://github.com/x7ssss/waykey.git
cd waykey
cargo build --release
./scripts/install.sh
```

Then run the `udev` and `usermod` steps above (or pass `--system` to `./scripts/install.sh`), log out and back in, and enable `waykeyd.service`.

## Security & Permissions

Adding your user to the `input` group lets any process running as your user read raw keyboard events from `/dev/input/event*`. This is the same trade-off made by other user-space remappers such as `kanata` and `espanso`, and avoids running the daemon as `root`. On systems using `systemd-logind`, you can also grant active-session access to `/dev/uinput` with `TAG+="uaccess"` in `/etc/udev/rules.d/99-waykey.rules` if you prefer session-scoped access to `uinput`.

## Conflicts

Stop `keyd`, `kanata`, `interception-tools`, or any other daemon that exclusively grabs `/dev/input/event*` devices before starting `waykeyd`. Running multiple `evdev` grabbers at the same time can cause missed key releases and stuck modifiers.

## Custom Hardware Filtering

If you have foot pedals, macro pads, or extra HID devices that you want to skip or target specifically, set `exclude_devices` or `include_devices` under `[general]` in `~/.config/waykey/config.toml` (for example, `exclude_devices = ["Foot Pedal"]` or `include_devices = ["Keychron"]`). `exclude_devices` takes precedence over `include_devices`.

## Emergency Kill-Switch

Press `LCtrl + Space + Esc` at any time to immediately stop `waykeyd`, release all grabbed input devices, release any held virtual keys, and exit. This kill-switch is hardcoded in the raw `evdev` loop and does not depend on your config file.

## GUI and AutoHotkey (.ahk) Import

Open the configuration GUI by running `waykey-gui`, launching **WayKey** from your application menu, or left-clicking the WayKey icon in the KDE system tray.

You can import existing AutoHotkey (`.ahk`) hotstrings, remaps, and simple hotkeys either from the GUI (**Import .ahk**) or from the command line:

```bash
waykeyctl import-ahk path/to/script.ahk --dry-run
waykeyctl import-ahk path/to/script.ahk
```

Configuration is stored in `~/.config/waykey/config.toml`.

## CLI Control

Control the running `waykeyd` daemon with `waykeyctl`:

```bash
waykeyctl status   # Show daemon state, active window, and loaded rule counts
waykeyctl pause    # Pass all keyboard input through untouched
waykeyctl resume   # Resume remaps, hotstrings, and macros
waykeyctl reload   # Hot-reload config.toml and Lua scripts
waykeyctl doctor   # Check /dev/input, /dev/uinput, wl-clipboard, and socket health
```

## Contact & Support

Questions or bug reports? Open an issue on GitHub or reach out on Discord: `x7sss`.

## License

Copyright (C) 2026 x7sss. WayKey is licensed under the GNU General Public License v3.0. See [LICENSE](LICENSE) for details.
