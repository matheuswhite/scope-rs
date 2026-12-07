coroutine.create(function(tests, stop_message, stopping)
  local scope = require("scope")
  local status, res = pcall(scope.test._run_suite, M, tests, stop_message, stopping)
  if not status then
    scope.log.error(tostring(res))
  end
end)
