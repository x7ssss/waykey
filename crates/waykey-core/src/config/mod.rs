pub mod loader;
pub mod schema;

pub use loader::{
    load_config_or_default, save_config_atomic, CompiledConfig, CompiledHotkey, CompiledHotstring,
    CompiledLuaCall, CompiledMacroAction, CompiledRemap, ConfigError,
};
pub use schema::{
    Config, GeneralConfig, HotkeyRule, HotstringRule, InjectMode, MacroAction, MouseButton,
    RemapRule, DEFAULT_TERMINAL_APP_IDS,
};
