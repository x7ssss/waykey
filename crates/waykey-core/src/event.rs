use crate::keycodes::KeyCode;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Unique vendor ID (pid.codes open hardware VID) assigned to WayKey's virtual `uinput` device.
pub const VIRTUAL_VENDOR_ID: u16 = 0x1209;
/// Unique product ID ("WK" in ASCII) assigned to WayKey's virtual `uinput` device.
pub const VIRTUAL_PRODUCT_ID: u16 = 0x574B;
/// Device version for WayKey's virtual `uinput` device.
pub const VIRTUAL_VERSION: u16 = 0x0001;
/// Canonical name of WayKey's virtual `uinput` device.
pub const VIRTUAL_DEVICE_NAME: &str = "WayKey Virtual Input";
/// Substring used as a secondary safety match to identify WayKey's virtual device.
pub const VIRTUAL_DEVICE_NAME_PREFIX: &str = "WayKey Virtual";

/// Press/release/repeat state for a key or mouse button event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyState {
    Released,
    Pressed,
    Repeat,
}

impl KeyState {
    /// Convert a Linux `evdev` `EV_KEY` value (`0`, `1`, `2`) into [`KeyState`].
    pub const fn from_evdev_value(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::Released),
            1 => Some(Self::Pressed),
            2 => Some(Self::Repeat),
            _ => None,
        }
    }

    /// Convert [`KeyState`] back into a Linux `evdev` `EV_KEY` value (`0`, `1`, `2`).
    pub const fn to_evdev_value(self) -> i32 {
        match self {
            Self::Released => 0,
            Self::Pressed => 1,
            Self::Repeat => 2,
        }
    }
}

/// Normalized input event flowing through the WayKey pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    Key {
        code: KeyCode,
        state: KeyState,
    },
    MouseMove {
        dx: i32,
        dy: i32,
    },
    MouseWheel {
        delta: i32,
    },
    MouseHWheel {
        delta: i32,
    },
    /// Lossless passthrough for additional `evdev` events (`EV_ABS`, `EV_MSC`, hi-res scroll,
    /// or unmapped keycodes) so grabbed composite devices never silently drop frames.
    Raw {
        event_type: u16,
        code: u16,
        value: i32,
    },
    Sync,
}

impl InputEvent {
    /// Convenience constructor for a key press event.
    #[inline]
    pub const fn key_down(code: KeyCode) -> Self {
        Self::Key {
            code,
            state: KeyState::Pressed,
        }
    }

    /// Convenience constructor for a key release event.
    #[inline]
    pub const fn key_up(code: KeyCode) -> Self {
        Self::Key {
            code,
            state: KeyState::Released,
        }
    }
}

/// Metadata describing an `evdev` input device for filtering and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub path: PathBuf,
    pub name: String,
    pub vendor: u16,
    pub product: u16,
    /// Device supports any `EV_KEY` event (keyboard keys, consumer keys, or mouse buttons).
    pub supports_keys: bool,
    /// Device supports standard alphanumeric keyboard keys (`KEY_A`..`KEY_Z`, `KEY_ENTER`, `KEY_SPACE`).
    pub supports_keyboard_keys: bool,
    /// Device supports relative pointer axes (`EV_REL`).
    pub supports_relative: bool,
    /// Device supports `EV_ABS` touchpad, touchscreen, drawing tablet, or gamepad/joystick axes.
    pub supports_abs_pointer_or_gamepad: bool,
}

/// Returns `true` if the device matches WayKey's own virtual `uinput` device signature.
///
/// The `evdev` scanner MUST unconditionally skip any device for which this returns `true`
/// in order to prevent infinite feedback loops.
pub fn is_virtual_waykey_device(info: &DeviceInfo) -> bool {
    (info.vendor == VIRTUAL_VENDOR_ID && info.product == VIRTUAL_PRODUCT_ID)
        || info.name.contains(VIRTUAL_DEVICE_NAME_PREFIX)
}

/// Returns `true` if the device is a pointer-only interface (e.g., standalone mouse or a
/// composite keyboard's `"Evision AK820 Mouse"` sub-interface) with no keyboard keys
/// and no `EV_ABS` touchpad/tablet/gamepad axes.
pub fn is_pointer_only_device(info: &DeviceInfo) -> bool {
    info.supports_relative && !info.supports_keyboard_keys && !info.supports_abs_pointer_or_gamepad
}

/// Determines whether `waykeyd` should exclusively grab (`EVIOCGRAB`) a given input device.
///
/// When `grab_pointer_devices` is `false` (no config rule intercepts mouse buttons) and
/// `include_devices` is empty, pointer-only interfaces are skipped so they go directly
/// to libinput/compositor with zero overhead.
pub fn should_grab_device(
    info: &DeviceInfo,
    include_devices: &[String],
    exclude_devices: &[String],
) -> bool {
    should_grab_device_with_options(info, include_devices, exclude_devices, true)
}

/// Extended device filter that grabs real keyboards by default, excludes `EV_ABS`
/// touchpads/touchscreens/tablets/gamepads and non-keyboard key devices (e.g. power buttons),
/// and optionally grabs pointer-only mouse interfaces when a config rule intercepts mouse buttons.
pub fn should_grab_device_with_options(
    info: &DeviceInfo,
    include_devices: &[String],
    exclude_devices: &[String],
    grab_pointer_devices: bool,
) -> bool {
    // Unconditional infinite-loop protection: never grab our own virtual uinput device.
    if is_virtual_waykey_device(info) {
        return false;
    }

    // Only grab devices that emit keyboard/button or relative pointer events.
    if !info.supports_keys && !info.supports_relative {
        return false;
    }

    let name_lower = info.name.to_ascii_lowercase();

    // Explicit exclusions always win.
    if exclude_devices
        .iter()
        .any(|pat| !pat.is_empty() && name_lower.contains(&pat.to_ascii_lowercase()))
    {
        return false;
    }

    // If include_devices is non-empty, require at least one substring match.
    if !include_devices.is_empty() {
        return include_devices
            .iter()
            .any(|pat| !pat.is_empty() && name_lower.contains(&pat.to_ascii_lowercase()));
    }

    // Explicitly exclude EV_ABS touchpads, touchscreens, drawing tablets, and gamepads by default.
    if info.supports_abs_pointer_or_gamepad {
        return false;
    }

    // Grab real keyboards (devices advertising standard alphanumeric keyboard keys).
    if info.supports_keyboard_keys {
        return true;
    }

    // Grab pointer-only interfaces (e.g. mice) only when a rule intercepts mouse buttons.
    if grab_pointer_devices && is_pointer_only_device(info) {
        return true;
    }

    false
}
