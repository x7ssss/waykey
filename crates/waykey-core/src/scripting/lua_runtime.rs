use crate::clipboard::ClipboardBackend;
use crate::config::InjectMode;
use crate::engine::inject_text;
use crate::event::InputEvent;
use crate::io::InputSink;
use crate::keycodes::KeyCode;
use crate::window::SharedActiveWindow;
use mlua::{Function, HookTriggers, Lua, LuaOptions, StdLib, Table, VmState};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::info;

/// Structured errors returned by the embedded Lua 5.4 runtime.
#[derive(Debug, Error)]
pub enum LuaError {
    #[error("failed to read Lua script '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("Lua runtime error: {0}")]
    Runtime(#[from] mlua::Error),
    #[error("Lua function '{func}' not found in '{path}'")]
    FunctionNotFound { path: String, func: String },
}

/// Runtime dependencies exposed to Lua scripts via the global `waykey` table.
#[derive(Clone)]
pub struct LuaContext {
    pub sink: Arc<dyn InputSink>,
    pub clipboard: Arc<dyn ClipboardBackend>,
    pub active_window: SharedActiveWindow,
    pub default_inject_mode: InjectMode,
    pub cancel: CancellationToken,
}

/// Sandboxed Lua 5.4 scripting engine (`mlua` vendored).
pub struct LuaRuntime;

impl LuaRuntime {
    /// Create a hardened sandboxed Lua 5.4 VM (no `os`, `io`, `package`, `debug`, `require`,
    /// `dofile`, `loadfile`, `load`, `collectgarbage`, or `string.dump`).
    fn create_sandboxed_vm() -> Result<Lua, LuaError> {
        let libs = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE;
        let lua = Lua::new_with(libs, LuaOptions::default())?;

        let globals = lua.globals();
        for forbidden in [
            "os",
            "io",
            "require",
            "dofile",
            "loadfile",
            "load",
            "collectgarbage",
        ] {
            globals.set(forbidden, mlua::Value::Nil)?;
        }
        if let Ok(string_tbl) = globals.get::<Table>("string") {
            string_tbl.set("dump", mlua::Value::Nil)?;
        }

        Ok(lua)
    }

    /// Validate that a Lua file compiles cleanly in the sandbox and defines global `func_name`.
    pub fn validate_file(path: impl AsRef<Path>, func_name: &str) -> Result<(), LuaError> {
        let path_ref = path.as_ref();
        let source = std::fs::read_to_string(path_ref).map_err(|source| LuaError::Io {
            path: path_ref.display().to_string(),
            source,
        })?;

        let lua = Self::create_sandboxed_vm()?;
        // Register an empty placeholder `waykey` table so top-level references during load don't fail.
        let stub_table = lua.create_table()?;
        lua.globals().set("waykey", stub_table)?;

        lua.load(&source)
            .set_name(path_ref.display().to_string())
            .exec()?;

        let globals = lua.globals();
        match globals.get::<Option<Function>>(func_name)? {
            Some(_) => Ok(()),
            None => Err(LuaError::FunctionNotFound {
                path: path_ref.display().to_string(),
                func: func_name.to_string(),
            }),
        }
    }

    /// Load and execute `func_name` from a Lua script file asynchronously.
    pub async fn execute_file(
        path: impl AsRef<Path>,
        func_name: &str,
        ctx: LuaContext,
    ) -> Result<(), LuaError> {
        let path_ref = path.as_ref();
        let source = tokio::fs::read_to_string(path_ref)
            .await
            .map_err(|source| LuaError::Io {
                path: path_ref.display().to_string(),
                source,
            })?;

        Self::execute_source(&source, &path_ref.display().to_string(), func_name, ctx).await
    }

    /// Execute `func_name` from an in-memory Lua source string asynchronously.
    pub async fn execute_source(
        source: &str,
        chunk_name: &str,
        func_name: &str,
        ctx: LuaContext,
    ) -> Result<(), LuaError> {
        let lua = Self::create_sandboxed_vm()?;

        // Install a periodic VM instruction hook so even a runaway `while true do end`
        // Lua script aborts immediately when the kill-switch or shutdown cancels `ctx.cancel`.
        let hook_cancel = ctx.cancel.clone();
        lua.set_hook(
            HookTriggers::new().every_nth_instruction(10_000),
            move |_lua, _debug| {
                if hook_cancel.is_cancelled() {
                    Err(mlua::Error::RuntimeError(
                        "Lua script cancelled by WayKey shutdown/kill-switch".to_string(),
                    ))
                } else {
                    Ok(VmState::Continue)
                }
            },
        );

        Self::register_waykey_api(&lua, ctx)?;

        lua.load(source).set_name(chunk_name).exec()?;

        let func = lua
            .globals()
            .get::<Option<Function>>(func_name)?
            .ok_or_else(|| LuaError::FunctionNotFound {
                path: chunk_name.to_string(),
                func: func_name.to_string(),
            })?;

        func.call_async::<()>(()).await?;
        Ok(())
    }

    fn register_waykey_api(lua: &Lua, ctx: LuaContext) -> Result<(), LuaError> {
        let api: Table = lua.create_table()?;

        // waykey.send({"LCtrl", "C"})
        {
            let sink = Arc::clone(&ctx.sink);
            let send_fn = lua.create_function(move |_, keys_table: Table| {
                let mut codes = Vec::new();
                for pair in keys_table.sequence_values::<String>() {
                    let key_name = pair?;
                    let code = key_name
                        .parse::<KeyCode>()
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    codes.push(code);
                }
                for &code in &codes {
                    sink.emit(InputEvent::key_down(code))
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                }
                sink.emit(InputEvent::Sync)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                for &code in codes.iter().rev() {
                    sink.emit(InputEvent::key_up(code))
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                }
                sink.emit(InputEvent::Sync)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            })?;
            api.set("send", send_fn)?;
        }

        // waykey.key_down("LCtrl")
        {
            let sink = Arc::clone(&ctx.sink);
            let key_down_fn = lua.create_function(move |_, key_name: String| {
                let code = key_name
                    .parse::<KeyCode>()
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                sink.emit(InputEvent::key_down(code))
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                sink.emit(InputEvent::Sync)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            })?;
            api.set("key_down", key_down_fn)?;
        }

        // waykey.key_up("LCtrl")
        {
            let sink = Arc::clone(&ctx.sink);
            let key_up_fn = lua.create_function(move |_, key_name: String| {
                let code = key_name
                    .parse::<KeyCode>()
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                sink.emit(InputEvent::key_up(code))
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                sink.emit(InputEvent::Sync)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            })?;
            api.set("key_up", key_up_fn)?;
        }

        // waykey.type_text("hello")
        {
            let sink = Arc::clone(&ctx.sink);
            let clipboard = Arc::clone(&ctx.clipboard);
            let active_window = Arc::clone(&ctx.active_window);
            let mode = ctx.default_inject_mode;
            let cancel = ctx.cancel.clone();
            let type_text_fn = lua.create_async_function(move |_, text: String| {
                let sink = Arc::clone(&sink);
                let clipboard = Arc::clone(&clipboard);
                let win = active_window.read().clone();
                let cancel = cancel.clone();
                async move {
                    inject_text(&text, mode, sink, clipboard, win, cancel)
                        .await
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))
                }
            })?;
            api.set("type_text", type_text_fn)?;
        }

        // waykey.mouse_move(dx, dy)
        {
            let sink = Arc::clone(&ctx.sink);
            let mouse_move_fn = lua.create_function(move |_, (dx, dy): (i32, i32)| {
                sink.emit(InputEvent::MouseMove { dx, dy })
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                sink.emit(InputEvent::Sync)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            })?;
            api.set("mouse_move", mouse_move_fn)?;
        }

        // waykey.mouse_click("left" | "right" | "middle" | "side" | "extra")
        {
            let sink = Arc::clone(&ctx.sink);
            let mouse_click_fn = lua.create_function(move |_, button: String| {
                let code = match button.trim().to_ascii_lowercase().as_str() {
                    "left" => KeyCode::MouseLeft,
                    "right" => KeyCode::MouseRight,
                    "middle" => KeyCode::MouseMiddle,
                    "side" => KeyCode::MouseSide,
                    "extra" => KeyCode::MouseExtra,
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "unknown mouse button: '{other}'"
                        )));
                    }
                };
                sink.emit(InputEvent::key_down(code))
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                sink.emit(InputEvent::Sync)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                sink.emit(InputEvent::key_up(code))
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                sink.emit(InputEvent::Sync)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                Ok(())
            })?;
            api.set("mouse_click", mouse_click_fn)?;
        }

        // waykey.sleep(ms)
        {
            let cancel = ctx.cancel.clone();
            let sleep_fn = lua.create_async_function(move |_, ms: u64| {
                let cancel = cancel.clone();
                async move {
                    tokio::select! {
                        _ = cancel.cancelled() => Ok(()),
                        _ = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
                    }
                }
            })?;
            api.set("sleep", sleep_fn)?;
        }

        // waykey.active_window()
        {
            let active_window = Arc::clone(&ctx.active_window);
            let active_window_fn = lua.create_function(move |lua_ctx, ()| {
                let win = active_window.read().clone();
                let tbl = lua_ctx.create_table()?;
                tbl.set("app_id", win.app_id)?;
                tbl.set("title", win.title)?;
                tbl.set("is_terminal", win.is_terminal)?;
                Ok(tbl)
            })?;
            api.set("active_window", active_window_fn)?;
        }

        // waykey.log(msg)
        {
            let log_fn = lua.create_function(|_, msg: String| {
                info!(target: "waykey::lua", "{msg}");
                Ok(())
            })?;
            api.set("log", log_fn)?;
        }

        lua.globals().set("waykey", api)?;
        Ok(())
    }
}
