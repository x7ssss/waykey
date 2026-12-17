-- WayKey embedded Lua 5.4 example script
-- Runs in a sandboxed VM (no os/io/debug/package access).

function smart_snippet()
    local win = waykey.active_window()
    waykey.log("smart_snippet triggered in app_id=" .. win.app_id)

    if win.is_terminal then
        -- In terminals, run a quick status check
        waykey.type_text("git status -sb")
        waykey.send({"Enter"})
    elseif win.app_id == "firefox" then
        -- In Firefox, focus the URL bar and open a search
        waykey.send({"LCtrl", "L"})
        waykey.sleep(25)
        waykey.type_text("https://wiki.archlinux.org")
        waykey.send({"Enter"})
    else
        -- Fallback in any other window: small relative pointer nudge + text
        waykey.mouse_move(10, 0)
        waykey.sleep(20)
        waykey.mouse_move(-10, 0)
        waykey.type_text("WayKey macro active")
    end
end
