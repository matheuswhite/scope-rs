require("scope")._init_config(M)

-- Exiting from a plugin skips scope's own exit, which restores the terminal.
os.exit = function()
    error("os.exit is not available to plugins: quit scope with !exit, or run a suite with --test", 2)
end
