pub mod ahk_import;
pub mod clipboard;
pub mod config;
pub mod engine;
pub mod event;
pub mod io;
pub mod ipc;
pub mod keycodes;
pub mod scripting;
pub mod window;

pub use ahk_import::{
    import_ahk_file, import_ahk_str, parse_ahk_key_name, ImportReport, UnsupportedLine,
};
pub use clipboard::{ClipboardBackend, ClipboardError, ClipboardOp, MockClipboard};
pub use config::{
    load_config_or_default, save_config_atomic, CompiledConfig, CompiledLuaCall, Config,
    ConfigError, InjectMode,
};
pub use engine::{
    EngineOutput, HotstringEngine, HotstringExpansion, KillSwitchDetector, StateMachine,
    TextInjectError, XkbTracker, HARDCODED_KILL_SWITCH,
};
pub use event::{
    is_pointer_only_device, is_virtual_waykey_device, should_grab_device,
    should_grab_device_with_options, DeviceInfo, InputEvent, KeyState, VIRTUAL_DEVICE_NAME,
    VIRTUAL_DEVICE_NAME_PREFIX, VIRTUAL_PRODUCT_ID, VIRTUAL_VENDOR_ID, VIRTUAL_VERSION,
};
pub use io::{InputError, InputSink, InputSource, MockInputFeeder, MockInputSink, MockInputSource};
pub use ipc::{default_socket_path, DaemonStatus, IpcRequest, IpcResponse, KeyInspectEvent};
pub use keycodes::{KeyCode, KeyParseError};
pub use scripting::{LuaContext, LuaError, LuaRuntime};
pub use window::{
    is_terminal_app_id, matches_app_id, shared_active_window, ActiveWindow, ActiveWindowProvider,
    MockWindowHandle, MockWindowProvider, SharedActiveWindow, WindowError,
};
