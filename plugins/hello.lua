local serial = require("scope").serial
local fmt = require("scope").fmt

local M = {}

function M.on_serial_recv_line(msg)
    serial.send("Hello," .. fmt.to_str(msg))
end

return M
