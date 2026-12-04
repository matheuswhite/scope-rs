coroutine.create(function(tests, stop_message)
  local scope = require("scope")
  local status, res = pcall(scope.test._run_suite, M, tests, stop_message)
  if not status then
    scope.log.error(tostring(res))
  end
end)
