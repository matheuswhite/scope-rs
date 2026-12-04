-- Manual test bench for issue #275 (long lines wrap, scrolling counts rows).
--
--   !plugin load plugins/wrap_demo.lua
--   !wrap_demo help
--
-- Every command only logs and/or sends TX lines, so no device is needed (with
-- no port connected, TX lines are still shown, plus a one-time "Not connected"
-- warning). For RX lines, load plugins/wrap_demo_device.lua on the simulated
-- port instead: `scope --plugin plugins/wrap_demo_device.lua serial sim 115200`.
--
-- Lines are built from a ruler: a `.` per character and, at every 10th, the
-- tens digit, so you can read off how far a row got and spot a lost or
-- repeated character at a wrap point.
local scope = require("scope")
local log = scope.log
local serial = scope.serial
local sys = scope.sys
local fmt = scope.fmt

--- `serial.send` takes bytes, not a string, on this version of scope.
local function send(text)
    serial.send(fmt.to_bytes(text))
end

local M = {}

--- `n` characters of ruler, prefixed by `tag`: `tag....1.........2.........`.
local function ruler(tag, n)
    local out = { tag }
    local used = #tag
    local i = used
    while used < n - 3 do
        i = i + 1
        used = used + 1
        out[#out + 1] = (i % 10 == 0) and tostring((i // 10) % 10) or "."
    end
    out[#out + 1] = "END"
    return table.concat(out)
end

local function number(value, default, name)
    if value == nil or value == "" then
        return default
    end
    local n = tonumber(value)
    if n == nil or n < 1 or n ~= math.floor(n) then
        log.error(name .. " must be a positive whole number, got: " .. tostring(value))
        return nil
    end
    return math.floor(n)
end

local STEPS = [[
wrap_demo: checklist (run each, then look at the screen)
 1. !wrap_demo long [n=400]       a log line wider than the screen wraps; every char is there, ends in END
 2. !wrap_demo tx [n=400]         the same as a sent (TX) line; the timestamp is only on the first row
 3. !wrap_demo edges              lines of width-1, width, width+1: no blank row, no lost char
 4. !wrap_demo multiline          one log with line breaks: one row each, no literal \r\n at the end
 5. !wrap_demo quoted             a quoted "OK\r\n" inside a log stays visible (it is data)
 6. !wrap_demo levels             long lines at every level; `!log level` should hide/show them with no gap
 7. !wrap_demo fill [n=120] [every=4]   history of short and long lines: PageUp/Down, wheel, Home/End
 8. !wrap_demo tall [rows=60]     ONE line taller than the screen: wheel/PageUp walk through it row by row
 9. !wrap_demo needle             a search term at the start, middle and end of long lines (Ctrl+F: needle)
10. !wrap_demo fancy              wrapped line with colours (ANSI), accents and control bytes
11. !wrap_demo stream [n=200] [ms=50]   long lines keep arriving: scroll up to freeze, the view must hold
12. !wrap_demo ruler [n=400]      just the ruler, for checking resize: drag the window narrower/wider

Things to try on the result of 7/8/11:
 - wheel up / down; PageUp / PageDown; Alt+PageUp / Alt+PageDown (jump to start / end)
 - drag a selection across wrapped rows, Ctrl+C, paste it: must be one unbroken line
 - right-click on a continuation row: the yellow timestamp is on the first row; Tab / Shift+Tab
 - Ctrl+F search (try a hit deep in a tall line), Enter / Up / Down to move between hits
 - resize the terminal window while at the bottom and while scrolled up
 - run with `-c 100` (capacity) and use 7 / 11 to rotate the buffer under a frozen view
 - Ctrl+L clears everything]]

function M.help()
    for line in STEPS:gmatch("[^\n]+") do
        log.info(line)
    end
end

function M.long(n)
    n = number(n, 400, "n")
    if n then
        log.info(ruler("log:", n))
    end
end

function M.tx(n)
    n = number(n, 400, "n")
    if n then
        send(ruler("tx:", n))
    end
end

function M.ruler(n)
    n = number(n, 400, "n")
    if n then
        log.info(ruler("ruler:", n))
    end
end

--- Widths around the text area. The text width is the terminal width minus 15,
--- so pass it when you know it: `!wrap_demo edges 145` on a 160-column terminal.
function M.edges(width)
    width = number(width, nil, "width")
    if not width then
        log.warning("edges needs the text width: terminal columns minus 15 (160 columns -> `!wrap_demo edges 145`)")
        return
    end
    for _, n in ipairs({ width - 1, width, width + 1, width * 2, width * 2 + 1 }) do
        log.info(string.format("(%d) ", n) .. ruler("w:", n - #string.format("(%d) ", n)))
    end
end

function M.multiline()
    log.warning("first piece of a multi-line log\nsecond piece, no trailing break shown\n" .. ruler("third:", 300))
    log.error("error with\ntwo lines")
end

function M.quoted()
    log.info('expected "OK\\r\\n", got "ERROR\\r\\n" (the \\r\\n inside quotes must stay visible)')
    log.info("expected { a = 1, b = " .. ruler("x", 250) .. " }, got { a = 1, b = 2 }")
end

function M.levels()
    log.debug(ruler("debug:", 350))
    log.info(ruler("info:", 350))
    log.success(ruler("success:", 350))
    log.warning(ruler("warning:", 350))
    log.error(ruler("error:", 350))
    log.info("short line after the five long ones")
end

function M.fill(n, every)
    n = number(n, 120, "n")
    every = number(every, 4, "every")
    if not (n and every) then
        return
    end
    for i = 1, n do
        if i % every == 0 then
            send(ruler(string.format("L%04d-long:", i), 150 + (i % 7) * 120))
        else
            send(string.format("L%04d short", i))
        end
    end
    log.success(string.format("fill: %d lines, every %dth long", n, every))
end

function M.tall(rows)
    rows = number(rows, 60, "rows")
    if rows then
        -- 200 chars per row is at least a row on any terminal up to 215 columns
        -- wide, so the line takes at least `rows` rows and is taller than the screen.
        send(ruler("TALL:", rows * 200))
        log.success("tall: one line, about " .. rows .. "+ rows. PageUp / wheel to walk to its first row (TALL:)")
    end
end

function M.needle()
    local width = 120
    send("needle at the very start " .. ruler("a:", width * 3))
    send(ruler("b:", width * 2) .. " needle in the middle " .. ruler("c:", width * 2))
    send(ruler("d:", width * 5) .. " needle at the very end")
    send("short line, needle")
    log.success("needle: search with Ctrl+F for `needle` (4 hits); Enter / Down moves between them")
end

function M.fancy()
    local esc = string.char(27)
    local red, reset = esc .. "[31m", esc .. "[0m"
    send(
        red .. "red " .. reset .. "açaí, ñandú, 日本語 " .. string.char(1, 2, 3)
            .. " " .. ruler("tail:", 300) .. " \x7f\x80\xff end of line"
    )
    log.success("fancy: toggle special characters with Ctrl+H and the display mode with Ctrl+P (ASCII / UTF-8 / HEX)")
end

function M.stream(n, ms)
    n = number(n, 200, "n")
    ms = number(ms, 50, "ms")
    if not (n and ms) then
        return
    end
    log.info(string.format("stream: %d long lines, one every %dms. Scroll up now to freeze the view", n, ms))
    for i = 1, n do
        send(ruler(string.format("S%04d:", i), 200 + (i % 5) * 90))
        sys.sleep_ms(ms)
    end
    log.success("stream: done")
end

return M
