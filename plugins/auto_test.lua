local scope = require("scope")
local at = scope.codec.at
local serial = scope.serial
local test = scope.test

local M = {
    config = {
        error_pattern = "ERROR|\\+CME ERROR: .*",
        default_timeout = 500,
        test_timeout = 10000,
    },
}

local function query(cmd)
    local lines, err = serial.send_and_wait(cmd)
    test.assert(lines, cmd .. " failed: " .. tostring(err))

    local response, why = at.decode(lines, cmd)
    test.assert(response, why)

    return response
end

function M.setup_suite()
    local lines, err = serial.send_and_wait("AT")
    if lines == nil then
        test.skip("the modem does not answer AT (" .. err .. ")")
    end

    return { apn = "internet" }
end

function M.test_sim_ready()
    test.assert_eq(query(at.encode_read("+CPIN")).code, "READY")
end

function M.test_signal()
    local csq = query("AT+CSQ")
    -- 27.007: an RSSI of 99 is "not known or not detectable".
    if csq.rssi == 99 then
        test.skip("no signal")
    end
    test.assert(csq.rssi >= 10, "weak signal: rssi " .. csq.rssi)
end

function M.test_registered()
    local cereg = query(at.encode_read("+CEREG"))
    test.assert_opt(cereg.stat, { 1, 5 }, at.text("CEREG", "stat", cereg.stat))
end

function M.test_on_lte()
    test.assert_eq(query(at.encode_read("+COPS")).act, 7, "not on E-UTRAN")
end

function M.test_apn(fixture)
    local contexts = query(at.encode_read("+CGDCONT"))
    test.assert(contexts[1], "context 1 is not defined")
    test.assert_eq(contexts[1].apn, fixture.apn)
end

return M
