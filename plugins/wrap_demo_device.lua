-- A fake device for looking at RX lines that wrap (issue #275). It runs on the
-- `sim` port, so it needs the build with the simulated port (PR #274/#277):
--
--   scope --plugin plugins/wrap_demo_device.lua serial sim 115200
--
-- Then type one of the commands below in the command bar and press Enter; the
-- "device" answers with received (RX) lines, framed at `\n` like a real one.
-- Unlike a log, an RX line is never split on its own: a `\r\n` ends it and
-- stays visible (dim) at its end, and a line wider than the screen wraps.
local scope = require("scope")
local log = scope.log
local sim = scope.sim

local M = {
    config = { recv_as_string = true },
}

local ESC = string.char(27)
local function color(code, text)
    return ESC .. "[" .. code .. "m" .. text .. ESC .. "[0m"
end

local function reply(...)
    for _, line in ipairs({ ... }) do
        sim.send(line .. "\r\n")
    end
end

--- A run of `n` characters that tells columns apart (see wrap_demo.lua).
local function ruler(tag, n)
    local out, used = { tag }, #tag
    while used < n - 3 do
        used = used + 1
        out[#out + 1] = (used % 10 == 0) and tostring((used // 10) % 10) or "."
    end
    out[#out + 1] = "END"
    return table.concat(out)
end

local COMMANDS = {}

COMMANDS.help = function()
    reply(
        "commands: help boot json ver at hexdump ansi partial flood burst wide",
        "  boot     a Zephyr-style boot log, some lines wider than the screen",
        "  json     one long telemetry line (JSON, no breaks)",
        "  ver      a few short lines in a row",
        "  at       AT+COPS=? style reply with many operators on one line",
        "  hexdump  16-byte rows, then one row of a very long dump",
        "  ansi     a colored line wider than the screen (colors must survive the wrap)",
        "  partial  a long line WITHOUT \\n: shows up after the 1s idle flush",
        "  flood    200 long lines in a burst (try scrolling up while it runs)",
        "  burst    30 lines at 20 per second, a slower stream",
        "  wide     lines of 100..400 characters, each tagged with its length"
    )
end

COMMANDS.boot = function()
    reply(
        color("1;32", "[00:00:00.004,000] <inf> main: *** Booting Zephyr OS build v3.7.0 ***"),
        color("0;32", "[00:00:00.120,000] <inf> flash: Device 0x2000a1c0 ready, size 0x00400000, page 0x1000"),
        color("0;33", "[00:00:00.310,000] <wrn> net_if: iface 0x20001f40 has no IPv6 address yet; waiting for the router advertisement (RA timeout 4000 ms, retries 3) before bringing the interface up"),
        "[00:00:00.511,000] <inf> modem: IMEI 358123456789012, ICCID 8935711234567890123F, firmware nrf9160_1.3.5 built Mar  2 2024 11:08:51 with arm-none-eabi-gcc 12.2.1",
        color("0;31", "[00:00:00.742,000] <err> cloud: connect failed: host=mqtt.example.com port=8883 err=-111 (connection refused) after 3 attempts, next try in 30 s"),
        "[00:00:01.000,000] <inf> app: ready"
    )
end

COMMANDS.json = function()
    local items = {}
    for i = 1, 14 do
        items[#items + 1] = string.format('{"ch":%d,"v":%.3f,"unit":"mV","ok":%s}', i, i * 12.345, i % 5 ~= 0 and "true" or "false")
    end
    reply('{"id":"dev-01","ts":1764864000,"fw":"1.3.5","samples":[' .. table.concat(items, ",") .. '],"end":"END"}')
end

COMMANDS.ver = function()
    reply("scope-sim 1.0", "build 2026-12-04", "ok")
end

COMMANDS.at = function()
    local ops = {}
    for i = 1, 12 do
        ops[#ops + 1] = string.format('(2,"Operator %02d","OP%02d","7240%d",7)', i, i, i % 10)
    end
    reply("+COPS: " .. table.concat(ops, ",") .. ",,(0-4),(0-2)", "", "OK")
end

COMMANDS.hexdump = function()
    local row = {}
    for i = 0, 15 do
        row[#row + 1] = string.format("%02x", (i * 17) % 256)
    end
    for off = 0, 0x30, 16 do
        reply(string.format("%08x  %s", off, table.concat(row, " ")))
    end
    local long = {}
    for i = 0, 119 do
        long[#long + 1] = string.format("%02x", (i * 7) % 256)
    end
    reply("00000040  " .. table.concat(long, " "))
end

COMMANDS.ansi = function()
    reply(
        color("1;36", "cyan bold ") .. color("33", "yellow ") .. color("35", ruler("magenta:", 220)) .. color("32", " green tail ") .. ruler("plain:", 120)
    )
end

COMMANDS.partial = function()
    sim.send(ruler("no newline yet:", 260))
    log.info("partial: sent 260 characters without \\n; the line appears after about a second")
end

COMMANDS.flood = function()
    for i = 1, 200 do
        reply(ruler(string.format("flood %03d:", i), 120 + (i % 6) * 60))
    end
end

COMMANDS.burst = function()
    scope.sys.sleep_ms(0)
    for i = 1, 30 do
        reply(ruler(string.format("burst %02d:", i), 180 + (i % 4) * 80))
        scope.sys.sleep_ms(50)
    end
end

COMMANDS.wide = function()
    for n = 100, 400, 50 do
        reply(ruler(string.format("(%d) ", n), n))
    end
end

local pending = ""

function M.on_sim_recv(data)
    pending = pending .. data
    while true do
        local stop = pending:find("[\r\n]")
        if stop == nil then
            break
        end
        local cmd = pending:sub(1, stop - 1):lower():gsub("^%s+", ""):gsub("%s+$", "")
        pending = pending:sub(stop + 1)
        if cmd ~= "" then
            local run = COMMANDS[cmd]
            if run then
                run()
            elseif cmd:sub(1, 2) == "at" then
                reply(cmd:upper(), "OK")
            else
                reply("unknown command: " .. cmd .. " (try: help)")
            end
        end
    end
end

return M
