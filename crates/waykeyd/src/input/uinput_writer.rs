use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{
    AttributeSet, BusType, EventType, InputEvent as EvdevEvent, InputId, Key, RelativeAxisType,
};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::time::Duration;
use tracing::{info, warn};
use waykey_core::{
    InputError, InputEvent, InputSink, KeyCode, KeyState, VIRTUAL_DEVICE_NAME, VIRTUAL_PRODUCT_ID,
    VIRTUAL_VENDOR_ID, VIRTUAL_VERSION,
};

/// Upper bound of standard Linux keyboard keycodes (`KEY_ESC = 1` through `KEY_MICMUTE = 248`).
///
/// Covers all standard keyboard keys (letters, digits, punctuation, `KEY_SPACE`, `KEY_ENTER`,
/// `KEY_BACKSPACE`, modifiers, F1-F24, international keys like `KEY_102ND`, and media keys)
/// without enabling touch/gamepad `BTN_*` bits that would misclassify the device in `libinput`.
pub const STANDARD_KEYBOARD_KEY_MAX: u16 = 248;

/// Settle delay after creating the virtual `uinput` device so `libinput` / KWin / Hyprland
/// finishes enumerating it before any physical device is grabbed or event is forwarded.
pub const UINPUT_SETTLE_DELAY: Duration = Duration::from_millis(150);

/// Build the full `AttributeSet<Key>` registered on WayKey's virtual `uinput` device.
pub fn uinput_supported_keys() -> AttributeSet<Key> {
    let mut keys = AttributeSet::<Key>::new();
    for code in 1..=STANDARD_KEYBOARD_KEY_MAX {
        keys.insert(Key::new(code));
    }
    for &code in KeyCode::ALL {
        keys.insert(Key::new(code.to_evdev_code()));
    }
    keys
}

/// Convert a normalized [`InputEvent`] into the raw `evdev` payload events to pass to
/// [`VirtualDevice::emit`].
///
/// Note: `evdev::uinput::VirtualDevice::emit` automatically appends a single
/// `EV_SYN / SYN_REPORT / 0` after the slice, so payload events MUST NOT include a
/// trailing `SYN_REPORT` (which would otherwise emit duplicate `SYN_REPORT`s).
pub fn to_uinput_payload(event: InputEvent) -> Vec<EvdevEvent> {
    match event {
        InputEvent::Key { code, state } => vec![EvdevEvent::new(
            EventType::KEY,
            code.to_evdev_code(),
            state.to_evdev_value(),
        )],
        InputEvent::MouseMove { dx, dy } => {
            let mut out = Vec::with_capacity(2);
            if dx != 0 {
                out.push(EvdevEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_X.0,
                    dx,
                ));
            }
            if dy != 0 {
                out.push(EvdevEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_Y.0,
                    dy,
                ));
            }
            out
        }
        InputEvent::MouseWheel { delta } => {
            if delta == 0 {
                Vec::new()
            } else {
                vec![EvdevEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_WHEEL.0,
                    delta,
                )]
            }
        }
        InputEvent::MouseHWheel { delta } => {
            if delta == 0 {
                Vec::new()
            } else {
                vec![EvdevEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_HWHEEL.0,
                    delta,
                )]
            }
        }
        InputEvent::Raw {
            event_type,
            code,
            value,
        } => {
            // Do not forward hardware EV_MSC scancodes or raw EV_SYN frames:
            // EV_MSC is not registered on the virtual device, and VirtualDevice::emit
            // already appends SYN_REPORT to every emitted event frame.
            if event_type == EventType::MISC.0 || event_type == EventType::SYNCHRONIZATION.0 {
                Vec::new()
            } else {
                vec![EvdevEvent::new(EventType(event_type), code, value)]
            }
        }
        // Every emitted event above is already terminated with a single SYN_REPORT by
        // `VirtualDevice::emit`; skip redundant standalone Sync markers.
        InputEvent::Sync => Vec::new(),
    }
}

/// Virtual Linux `uinput` keyboard + relative mouse emitter with stuck-key protection.
pub struct UinputWriter {
    device: Mutex<VirtualDevice>,
    pressed_raw_keys: Mutex<HashSet<u16>>,
}

impl UinputWriter {
    /// Create and register the WayKey virtual `uinput` device (`0x1209:0x574B`).
    pub fn new() -> Result<Self, InputError> {
        let keys = uinput_supported_keys();
        let keys_count = keys.iter().count();

        let mut rel_axes = AttributeSet::<RelativeAxisType>::new();
        rel_axes.insert(RelativeAxisType::REL_X);
        rel_axes.insert(RelativeAxisType::REL_Y);
        rel_axes.insert(RelativeAxisType::REL_WHEEL);
        rel_axes.insert(RelativeAxisType::REL_HWHEEL);
        rel_axes.insert(RelativeAxisType::REL_WHEEL_HI_RES);
        rel_axes.insert(RelativeAxisType::REL_HWHEEL_HI_RES);

        let input_id = InputId::new(
            BusType::BUS_VIRTUAL,
            VIRTUAL_VENDOR_ID,
            VIRTUAL_PRODUCT_ID,
            VIRTUAL_VERSION,
        );

        let builder = VirtualDeviceBuilder::new()
            .map_err(|e| InputError::Backend(format!("failed to open /dev/uinput: {e}")))?;

        let device = builder
            .name(VIRTUAL_DEVICE_NAME)
            .input_id(input_id)
            .with_keys(&keys)
            .map_err(|e| InputError::Backend(format!("failed to register uinput keys: {e}")))?
            .with_relative_axes(&rel_axes)
            .map_err(|e| InputError::Backend(format!("failed to register uinput rel axes: {e}")))?
            .build()
            .map_err(|e| {
                InputError::Backend(format!("failed to build virtual uinput device: {e}"))
            })?;

        info!(
            name = VIRTUAL_DEVICE_NAME,
            vendor = format_args!("{:#06x}", VIRTUAL_VENDOR_ID),
            product = format_args!("{:#06x}", VIRTUAL_PRODUCT_ID),
            keys_registered = keys_count,
            rel_axes = "REL_X,REL_Y,REL_WHEEL,REL_HWHEEL,REL_WHEEL_HI_RES,REL_HWHEEL_HI_RES",
            "created virtual uinput device"
        );

        Ok(Self {
            device: Mutex::new(device),
            pressed_raw_keys: Mutex::new(HashSet::new()),
        })
    }

    fn track_pressed_key(&self, event: InputEvent) {
        match event {
            InputEvent::Key { code, state } => {
                let mut pressed = self.pressed_raw_keys.lock();
                match state {
                    KeyState::Pressed | KeyState::Repeat => {
                        pressed.insert(code.to_evdev_code());
                    }
                    KeyState::Released => {
                        pressed.remove(&code.to_evdev_code());
                    }
                }
            }
            InputEvent::Raw {
                event_type,
                code,
                value,
            } if event_type == EventType::KEY.0 => {
                let mut pressed = self.pressed_raw_keys.lock();
                if value == 0 {
                    pressed.remove(&code);
                } else {
                    pressed.insert(code);
                }
            }
            _ => {}
        }
    }
}

impl InputSink for UinputWriter {
    fn emit(&self, event: InputEvent) -> Result<(), InputError> {
        self.track_pressed_key(event);

        let payload = to_uinput_payload(event);
        if payload.is_empty() {
            return Ok(());
        }

        let mut dev = self.device.lock();
        dev.emit(&payload)
            .map_err(|e| InputError::Backend(format!("uinput emit failed: {e}")))
    }

    fn emit_batch(&self, events: &[InputEvent]) -> Result<(), InputError> {
        if events.is_empty() {
            return Ok(());
        }

        // Hold the device mutex across the entire batch so concurrent macro/hotstring tasks
        // cannot interleave events mid-batch, while still terminating each EV_KEY / frame
        // with its own SYN_REPORT in exact order.
        let mut dev = self.device.lock();
        for &event in events {
            self.track_pressed_key(event);
            let payload = to_uinput_payload(event);
            if !payload.is_empty() {
                dev.emit(&payload)
                    .map_err(|e| InputError::Backend(format!("uinput emit failed: {e}")))?;
            }
        }
        Ok(())
    }

    fn release_all_keys(&self) -> Result<(), InputError> {
        let keys: Vec<u16> = {
            let mut pressed = self.pressed_raw_keys.lock();
            let drained: Vec<u16> = pressed.iter().copied().collect();
            pressed.clear();
            drained
        };

        if keys.is_empty() {
            return Ok(());
        }

        info!(
            count = keys.len(),
            "releasing depressed virtual uinput keys before shutdown"
        );

        let mut raw = Vec::with_capacity(keys.len());
        for code in keys {
            raw.push(EvdevEvent::new(
                EventType::KEY,
                code,
                KeyState::Released.to_evdev_value(),
            ));
        }

        let mut dev = self.device.lock();
        dev.emit(&raw)
            .map_err(|e| InputError::Backend(format!("failed to release stuck virtual keys: {e}")))
    }

    fn pressed_modifiers(&self) -> Vec<KeyCode> {
        let mut mods: Vec<KeyCode> = self
            .pressed_raw_keys
            .lock()
            .iter()
            .filter_map(|&raw| KeyCode::from_evdev_code(raw))
            .filter(|k| k.is_modifier())
            .collect();
        mods.sort();
        mods
    }

    fn is_key_pressed(&self, code: KeyCode) -> bool {
        self.pressed_raw_keys.lock().contains(&code.to_evdev_code())
    }
}

impl Drop for UinputWriter {
    fn drop(&mut self) {
        if let Err(err) = self.release_all_keys() {
            warn!(error = %err, "best-effort virtual key release on drop failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uinput_keys_register_all_standard_keyboard_keys_including_space() {
        let keys = uinput_supported_keys();
        for expected in [
            Key::KEY_ESC,
            Key::KEY_SPACE,
            Key::KEY_ENTER,
            Key::KEY_BACKSPACE,
            Key::KEY_TAB,
            Key::KEY_LEFTCTRL,
            Key::KEY_LEFTSHIFT,
            Key::KEY_LEFTALT,
            Key::KEY_LEFTMETA,
            Key::KEY_A,
            Key::KEY_Z,
            Key::KEY_0,
            Key::KEY_9,
            Key::KEY_COMMA,
            Key::KEY_DOT,
            Key::KEY_SLASH,
            Key::KEY_102ND,
            Key::BTN_LEFT,
            Key::BTN_RIGHT,
        ] {
            assert!(
                keys.contains(expected),
                "expected uinput key {expected:?} to be registered"
            );
        }
    }

    #[test]
    fn uinput_payload_emits_single_ev_key_and_drops_redundant_msc_and_sync() {
        let down = to_uinput_payload(InputEvent::key_down(KeyCode::Space));
        assert_eq!(down.len(), 1);
        assert_eq!(down[0].event_type(), EventType::KEY);
        assert_eq!(down[0].code(), KeyCode::Space.to_evdev_code());
        assert_eq!(down[0].value(), 1);

        let up = to_uinput_payload(InputEvent::key_up(KeyCode::Space));
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].event_type(), EventType::KEY);
        assert_eq!(up[0].code(), KeyCode::Space.to_evdev_code());
        assert_eq!(up[0].value(), 0);

        let repeat = to_uinput_payload(InputEvent::Key {
            code: KeyCode::A,
            state: KeyState::Repeat,
        });
        assert_eq!(repeat.len(), 1);
        assert_eq!(repeat[0].value(), 2);

        // Hardware EV_MSC and standalone Sync must not generate extra empty SYN_REPORT frames.
        assert!(to_uinput_payload(InputEvent::Raw {
            event_type: EventType::MISC.0,
            code: 4,
            value: 0x7002c,
        })
        .is_empty());
        assert!(to_uinput_payload(InputEvent::Sync).is_empty());
    }
}
