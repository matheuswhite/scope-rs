-- Fills the test panel without a device: `!plugin load plugins/suite_demo.lua`,
-- then `!test suite_demo`.
local sys = require("scope").sys
local test = require("scope").test

local M = {}

-- With the 4 tests written out below, the suite has 4000.
local CASES = 3996
local STEP_MS = 5

function M.test_arithmetic()
    sys.sleep_ms(STEP_MS)
    test.assert_eq(2 + 2, 4)
end

function M.test_cops_reply()
    sys.sleep_ms(STEP_MS)
    test.assert_re('+COPS: 0,0,"VIVO",7', [[\+COPS: \d,\d,".*",7]])
end

function M.test_known_failure()
    sys.sleep_ms(STEP_MS)
    test.assert_eq({ 1, 2 }, { 1, 3 }, "lists differ")
end

function M.test_no_device()
    test.skip("no device attached")
end

for i = 1, CASES do
    M[string.format("test_case_%04d", i)] = function()
        sys.sleep_ms(STEP_MS)

        if i % 41 == 0 then
            test.skip("every 41st case is skipped")
        end

        test.assert(i % 97 ~= 0, "every 97th case fails")
        test.assert(i < 2400 or i > 2480, "cases 2400 to 2480 fail")
    end
end

return M
