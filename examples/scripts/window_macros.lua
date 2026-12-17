-- Example WayKey Lua 5.4 macro script

function on_macro_trigger()
    local win = waykey.active_window()
    waykey.log("Macro triggered in app: " .. win.app_id)

    -- Small relative mouse nudge
    waykey.mouse_move(10, -5)
    waykey.sleep(10)
    waykey.mouse_move(-10, 5)

    -- Send a chord and type a short greeting
    waykey.send({"LCtrl", "A"})
    waykey.type_text("hi")
end
