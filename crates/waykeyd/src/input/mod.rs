pub mod evdev_reader;
pub mod uinput_writer;

pub use evdev_reader::{
    convert_evdev_event, wait_for_idle_keys, EvdevInputSource, IdleWaitOutcome, IDLE_POLL_INTERVAL,
    IDLE_WAIT_TIMEOUT,
};
pub use uinput_writer::{UinputWriter, UINPUT_SETTLE_DELAY};
