# WayKey Engineering & Agent Guidelines (`AGENTS.md`)

This repository implements **WayKey**, a Wayland-first Linux AutoHotKey alternative written in Rust.

## Non-Negotiable Engineering Rules

1. **Zero Placeholders:** Never write `todo!()`, `unimplemented!()`, or stubbed functions in any source file. Every implemented module, CLI option, and config field must be wired end-to-end.
2. **Never Brick the User's Keyboard (Safety First):**
   - **Hardcoded Emergency Kill-Switch:** Detect `KEY_LEFTCTRL + KEY_SPACE + KEY_ESC` directly inside the raw `evdev` event loop *and* inside `StateMachine` before any config or macro logic executes. Triggering it immediately releases all `EVIOCGRAB` locks, releases all depressed virtual keys, and exits cleanly.
   - **Graceful Signal & Panic Handling:** On `SIGINT` / `SIGTERM` or panic, release all grabbed devices and emit key-up events for any currently depressed virtual keys so no modifier gets stuck.
   - **Infinite Loop Prevention:** Tag the virtual `uinput` device with vendor/product ID `0x1209:0x574B` and name `"WayKey Virtual Input"`. The `evdev` scanner MUST unconditionally ignore any device matching this signature.
3. **User-Session Architecture (No Root Daemon):**
   - `waykeyd` runs as a `systemd --user` service.
   - Hardware access to `/dev/input/event*` and `/dev/uinput` is granted via `packaging/99-waykey.rules` for the `input` group.
4. **Non-Blocking Hot Path:**
   - The core input loop MUST never block on macro `sleep_ms` delays or external I/O.
   - Timed macro playback runs on dedicated async tasks (`tokio::spawn`) that emit events back to the virtual `uinput` writer channel.
5. **Zero Unwraps on External Input:**
   - Never `.unwrap()` on user config, `evdev` reads, or external I/O. Return structured errors (`thiserror`/`anyhow`) and log via `tracing`.
6. **Headless Testability:**
   - Core logic, device filtering, kill-switch detection, config parsing, remapping, hotkeys, and macro playback MUST be 100% testable without root permissions or `/dev/uinput` using in-memory mock backends (`MockInputSource` / `MockInputSink`).

## Staged Build Plan

- **Stage 1 (Current):** Cargo workspace scaffold (`waykey-core`, `waykeyd`), `AGENTS.md`, packaging (`udev` rules, `systemd` user unit), and example config.
- **Stage 2 (Current):** `evdev` -> `uinput` input daemon (exclusive `EVIOCGRAB`, virtual device loop filter, hardcoded kill-switch, `SIGINT`/`SIGTERM` cleanup, `inotify` hotplugging), TOML config parser, remap/tap-hold/chorded-hotkey/macro engine, and headless unit tests.
- **Stage 3+ (Future):** Hotstrings (`xkbcommon`), clipboard injection, Lua 5.4 scripting (`mlua`), compositor active-window detection (Hyprland/Sway/KDE), and `waykeyctl` CLI + IPC.
