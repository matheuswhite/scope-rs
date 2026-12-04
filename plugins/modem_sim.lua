-- The modem auto_test.lua expects, on the `sim` port (see plugins/README.md).

local scope = require("scope")
local sim = scope.sim

local M = {
    config = { recv_as_string = true },
}

-- What a modem registered on an LTE network answers, by command.
local REPLIES = {
    ["AT"] = "OK",
    ["AT+CPIN?"] = "+CPIN: READY\r\n\r\nOK",
    ["AT+CSQ"] = "+CSQ: 20,99\r\n\r\nOK",
    ["AT+CEREG?"] = "+CEREG: 0,1\r\n\r\nOK",
    ["AT+COPS?"] = "+COPS: 0,0,\"Simulated\",7\r\n\r\nOK",
    ["AT+CGDCONT?"] = "+CGDCONT: 1,\"IP\",\"internet\",\"0.0.0.0\",0,0\r\n\r\nOK",
}

local received = ""

-- A modem ends a command at the carriage return, and echoes it back (ATE1)
-- before its reply.
local function answer(cmd)
    local reply = REPLIES[cmd:upper()] or "ERROR"
    sim.send(cmd .. "\r\r\n" .. reply .. "\r\n")
end

function M.on_sim_recv(data)
    received = received .. data
    while true do
        local cr = received:find("\r", 1, true)
        if cr == nil then
            break
        end
        local cmd = received:sub(1, cr - 1):gsub("\n", "")
        received = received:sub(cr + 1)
        if cmd ~= "" then
            answer(cmd)
        end
    end
end

return M
