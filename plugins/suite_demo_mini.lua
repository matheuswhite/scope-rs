-- A short suite whose panel stacks below suite_demo's: `!plugin load
-- plugins/suite_demo_mini.lua`, then `!test suite_demo_mini` (it runs next).
local sys = require("scope").sys
local test = require("scope").test

local M = {}

local CASES = 300
local STEP_MS = 20

for i = 1, CASES do
    M[string.format("test_case_%03d", i)] = function()
        sys.sleep_ms(STEP_MS)

        if i % 13 == 0 then
            test.skip("every 13th case is skipped")
        end

        test.assert(i % 5 ~= 0, "every 5th case fails")
    end
end

return M
