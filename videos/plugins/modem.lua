-- The suite of the 016_test demo, run against `fake_modem` from lib.sh.
local scope = require("scope")
local at = scope.codec.at
local serial = scope.serial
local test = scope.test

local M = {
    config = {
        error_pattern = "ERROR|\\+CME ERROR: .*",
        default_timeout = 500,
    },
}

local function query(cmd)
    local lines, err = serial.send_and_wait(cmd)
    test.assert(lines, cmd .. " failed: " .. tostring(err))

    local response, why = at.decode(lines, cmd)
    test.assert(response, why)

    return response
end

local CHECKS = {
    {
        "sim_ready",
        function()
            test.assert_eq(query("AT+CPIN?").code, "READY")
        end,
    },
    {
        "signal",
        function()
            local csq = query("AT+CSQ")
            -- 27.007: an RSSI of 99 is "not known or not detectable".
            if csq.rssi == 99 then
                test.skip("no signal")
            end
            test.assert(csq.rssi >= 10, "weak signal: rssi " .. csq.rssi)
        end,
    },
    {
        "registered",
        function()
            local cereg = query("AT+CEREG?")
            test.assert_opt(cereg.stat, { 1, 5 }, at.text("CEREG", "stat", cereg.stat))
        end,
    },
    {
        "on_lte",
        function()
            test.assert_eq(query("AT+COPS?").act, 7, "not on E-UTRAN")
        end,
    },
}

local ROUNDS = 24

for round = 1, ROUNDS do
    for k, check in ipairs(CHECKS) do
        local index = (round - 1) * #CHECKS + k
        M[string.format("test_%03d_%s", index, check[1])] = function()
            check[2]()
        end
    end
end

return M
