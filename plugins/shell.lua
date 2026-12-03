local M = {}

local function request(req)
    local res = coroutine.yield(req)
    if type(res) == "table" and res.__error ~= nil then
        error(res.__error, 3)
    end
    return res
end

function M.run(cmd)
    local res = request({ ":shell.run", cmd })
    return res.stdout, res.stderr
end

function M.exist(program)
    local res = request({ ":shell.exist", program })
    return res.exist
end

return M
