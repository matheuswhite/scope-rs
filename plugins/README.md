# Plugin's Development Guide v1

Welcome to plugin's development guide v1. This document is going to guide you to develop plugins for `Scope` serial monitor tool. But, **What is a plugin**? A plugin is a script written in `lua` that adds new behaviors of the `Scope` serial monitor tool. You can imagine plugins as an external chip that you connect to a handheld tool to add a new feature to it.

Ok, you already know what is a plugin, and now you may be wondering: **What I can do with plugins?**. With plugins, you can:

- Simulate devices with automatic responses (see [Simulating a device](#simulating-a-device));
- Build test suites to send messages and check responses, automatically;
- Decode codified messages that coming from serial;
- Execute terminal programs inside `Scope`;
- And what your creativity and skill allow.

## Prerequisites

Plugins rely on the standard libraries — [scope.lua](scope.lua), [shell.lua](shell.lua) and the codecs in [codec/](codec) — which provide the `require("scope")`, `require("shell")` and `require("codec.at")` modules used throughout this guide.

You don't need to copy them next to your plugin. When you load a plugin, `Scope` copies it into `<config_dir>/scope/plugins/` and writes the standard libraries there alongside it, so `require(...)` resolves automatically. The standard libraries belong to the `Scope` version you run: a copy that differs from it is **rewritten on every load**, so don't edit them there. Because your plugin is loaded from that directory, `reload` re-copies it from the original path — keep editing the file you loaded and reload as usual. (These libraries also live in the `plugins` folder of the `Scope` repository if you want to read them.)

`<config_dir>` depends on the operating system:

| OS | Plugins directory |
| --- | --- |
| Linux | `~/.config/scope/plugins/` (or `$XDG_CONFIG_HOME/scope/plugins/`) |
| macOS | `~/Library/Application Support/scope/plugins/` |
| Windows | `%APPDATA%\scope\plugins\` |

A plugin is named after its file (`modem.lua` is the plugin `modem`), and its file must end by returning the plugin table (`return M`). `scope`, `shell` and `test` are reserved names: they belong to the standard library and to the `!test` command, so a plugin can't be called `scope.lua`, `shell.lua` or `test.lua`.

## Getting Started

The best way to understand how plugins works is seeing a simple sample running. You can copy the snippet below and save it at `hello.lua` or download it from [here](hello.lua).

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt

local M = {}

function M.on_serial_recv_line(msg)
    serial.send("Hello," .. fmt.to_str(msg))
end

return M
```

To execute this plugin you need to load it into the `Scope`. With the `Scope` open, you could type `!plugin load hello.lua`. If you remember the analogy of the chip and the handheld tool, then you need to insert the chip into handheld to it works. Likewise, we need to "insert" (or load) our plugin into our "handheld" (or the `Scope` program). With the plugin loaded, all messages will be replied. The replied message will have the following prefix: `Hello,`.

`!plugin load` lasts only for the current session. If a plugin is part of your everyday workflow, **install** it instead with `!plugin install hello.lua`: this loads it now and records it so every subsequent `Scope` session auto-loads it at start-up (the name is stored in `installed.toml`, next to the staged plugins in `<config_dir>/scope/plugins/`). An installed plugin is loaded at start-up from the file it was installed from, so your edits to it apply there too (from the staged copy, if that file is gone). Use `!plugin list` to see which plugins are loaded and which are installed, and `!plugin uninstall hello` to remove one from the auto-load set (it also deletes the staged copy; a plugin already running this session stays loaded until you `!plugin unload` it or restart).

## Hello, World

Let's break down each line of the sample above. At the first two lines we're importing the `serial` and `fmt` functions from the scope standard library. We need `serial` to interact with the current connected serial port, and `fmt` to turn bytes into text.

We create a local table at the fourth line. This local table is our plugin, and we name it `M` by a convention. We could name it as our plugin name `hello` for example. What's matter is the table must be returned at the end of file.

Through line 6 to 8 we write a function and there are two notes about this function: the function is associated to our plugin table, and it has a reserved name `on_serial_recv_line`. The former tell us that any function outside our plugin table will be ignored and the later tell us that this function will be called on every line received from serial interface (see [Receiving data](#receiving-data) for the other receive hook). Inside the function body, we're sending a message through serial, using `serial.send` function. As function argument, we're concatenating `"Hello,"` to the received message. The line arrives as a list of bytes (a table of numbers), which Lua can't concatenate to a string, so `fmt.to_str` turns it into a string first (or set `recv_as_string = true` in the [plugin configuration](#plugin-configuration) to receive strings). There are two other functions for serial interaction inside scope standard library: `serial.info` which returns the configured serial port and its baud rate; and `serial.recv` which waits and returns a tuple with the error and the received message. For `serial.recv`, you can pass a table as argument to specify what is the timeout to wait. If the timeout is reach, then the error returned isn't `nil`.

The last line is already explained: it returns our plugin table. Without this line, anything inside our plugin will have effect.

## Receiving data

Two hooks receive what the serial interface reads. Define either or both:

| Hook | Called | Argument |
| --- | --- | --- |
| `on_serial_recv_line(line)` | once per received line | list of bytes (table of numbers), ending in the `\n` (a `\r` before it is kept too) |
| `on_serial_recv_byte(byte)` | once per received byte | the byte, as a number (`0`-`255`) |

Set `recv_as_string = true` in the [plugin configuration](#plugin-configuration) to get the line as a Lua string instead (the same applies to `on_serial_recv` and to the data `serial.recv`/`rtt.recv` return); the byte hook always gets a number.

Both behave exactly the same in the TUI and in headless mode (`--headless`). A line is delivered only once its `\n` arrives: text the device leaves without a line break, like a shell prompt, never reaches `on_serial_recv_line` — use `on_serial_recv_byte` to see it as it arrives. A partial line still pending when the port disconnects is discarded, and so is one that grows past 64 KiB without a `\n`.

```lua
local log = require("scope").log
local fmt = require("scope").fmt

local M = { prompt = "" }

function M.on_serial_recv_line(line)
    log.info("line: " .. fmt.to_str(line))
end

function M.on_serial_recv_byte(byte)
    M.prompt = M.prompt .. string.char(byte)
end

return M
```

### Deprecated: on_serial_recv and on_rtt_recv

`on_serial_recv(msg)` and `on_rtt_recv(msg)` still work, but are deprecated and log a warning when the plugin is loaded. They get each message in the shape the interface happened to read it, which is not the same in both modes: a whole line in the TUI, but a single byte (serial) or a read chunk (RTT) in headless mode — so a plugin that parses lines breaks under `--headless`. Rename `on_serial_recv` to `on_serial_recv_line` (and `on_rtt_recv` to `on_rtt_recv_line`) to keep line-based code working in both modes.

## RTT

Scope can also operate using **RTT** (Real-Time Transfer). When the active interface is RTT, plugins can interact with it through the `rtt` module from the Scope standard library.

Import it like this:

```lua
local rtt = require("scope").rtt
```

As with the serial APIs, RTT messages are byte-oriented. Depending on the call site, data may arrive as a Lua string or as a list of bytes (a table of numbers). If you need to convert between them, first import the Scope standard library with `require("scope")`, then use the `fmt` helpers:

```lua
local scope = require("scope")
local fmt = scope.fmt

local as_string = fmt.to_str(msg)
local as_bytes = fmt.to_bytes("hello")
```

### rtt.info()

Returns information about the current RTT session.

- Returns: `target, channel`
    - `target` (string): RTT target name.
    - `channel` (number): active RTT channel.

Notes:

- If the active interface is **not** RTT, Scope returns an empty target (`""`) and channel `0`.

### rtt.send(msg)

Sends a message through the RTT interface.

- `msg`: string or list of bytes (table of numbers).
- Returns: nothing.

### rtt.recv(opts)

Waits for the next RTT message.

- `opts` (table):
    - `timeout_ms` (number, optional): how long to wait in milliseconds. If omitted, it waits indefinitely.
- Returns: `err, data`
    - `err`: `nil` on success, or a string on error (currently the most common value is `"timeout"`).
    - `data`: list of bytes (table of numbers), or a string with `recv_as_string`. On timeout, it is empty.

Important:

- If your plugin implements `on_rtt_recv_line` or `on_rtt_recv_byte`, it will still be called for the same incoming data that unblocks `rtt.recv`. Avoid processing the same data twice.
- `rtt.recv` requires the active interface to be RTT. If another interface is active, this call may wait indefinitely and never complete.

### rtt.read(opts)

Reads raw memory from the target via the RTT backend.

- `opts` (table):
    - `address` (number): memory address to read from.
    - `size` (number): number of bytes to read (maximum: `1024`).
- Returns: `err, data`
    - `err`: `nil` on success, or a string describing the failure.
    - `data`: list of bytes (table of numbers). On error, it is an empty list.

Notes:

- This call requires the active interface to be **RTT**. If Scope is running with another interface selected, the request will immediately fail with an error indicating that RTT is not the active interface. Use `rtt.info()` to detect whether RTT is active.
- Lua numbers are typically floating-point; very large addresses may lose precision. In practice, this works best for 32-bit addresses.

### Callback: on_rtt_recv_line(msg) and on_rtt_recv_byte(byte)

The RTT counterparts of [`on_serial_recv_line` and `on_serial_recv_byte`](#receiving-data), with the same guarantees: `on_rtt_recv_line` gets each complete line (terminator included), `on_rtt_recv_byte` gets each byte as a number, identically in the TUI and in headless mode. They are called only **while the active interface is RTT**.

```lua
local scope = require("scope")
local fmt = scope.fmt
local log = scope.log

local M = {}

function M.on_rtt_recv_line(msg)
        log.info("RTT: " .. fmt.to_str(msg))
end

return M
```

Notes:

- When the active interface is RTT, the `on_serial_recv_*` hooks are not called; RTT uses `on_rtt_recv_*` instead.
- `on_rtt_recv` (no suffix) is deprecated, for the same reason as [`on_serial_recv`](#deprecated-on_serial_recv-and-on_rtt_recv).

### Callback: on_rtt_send(msg)

If your plugin table defines `on_rtt_send`, Scope will call it automatically every time a message is sent to RTT **while the active interface is RTT**.

```lua
local scope = require("scope")
local fmt = scope.fmt
local log = scope.log

local M = {}

function M.on_rtt_send(msg)
        log.info("RTT sent: " .. fmt.to_str(msg))
end

return M
```

Notes:

- When the active interface is RTT, `on_serial_send` is not called; RTT uses `on_rtt_send` instead.

## Analytics Plugin

After understand the basic plugin sample shown above, let's move on to a more complex and functional sample. Let's build an analytics plugin. You can use the code of `hello.lua` as base and edit the same file or duplicate the file and rename it to `analytics.lua`. This plugin is going to count the number of times we receive and send a message through the serial port. We already use `on_serial_recv_line` on the previous sample to get the received messages. To get the messages sent we're going to use `on_serial_send` function. See the snippet below:

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt

local M = {}

function M.on_serial_recv_line(msg)
    serial.send("Hello," .. fmt.to_str(msg))
end

function M.on_serial_send(msg)

end

return M
```

Now, to count the messages sent and received let's create two variables to store these values. We could create this globally, however is better to create that inside our plugin table `M`. When the plugin is loaded by `Scope`, all global variable is lost, including the plugin table `M`. This is the reason because we return the plugin table `M`. So, the following snippet is going to show the two new variables: `recv` and `send`.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt

local M = {
    recv = 0,
    send = 0,
}

function M.on_serial_recv_line(msg)
    serial.send("Hello," .. fmt.to_str(msg))
end

function M.on_serial_send(msg)

end

return M
```

As we're planning, let's increase these values to register our analytics. So, inside `on_serial_recv_line` and `on_serial_send` function body we'll increase `recv` and `send` respectively. The bellow snippet shows where to increase these variables:

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt

local M = {
    recv = 0,
    send = 0,
}

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))
end

function M.on_serial_send(msg)
    M.send = M.send + 1
end

return M
```

Ok, we've already saved the amount of messages sent and received, however we can't access these values. To access these values we could save them into a file and saw it later. To save it into a file we're going to use the standard Lua file API. The following snippet is showing the new version of our plugin with file persistence.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt

local M = {
    recv = 0,
    send = 0,
}

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    local file = io.open('analytics.txt', 'w')
    file:write(tostring(M.send) .. '\n' .. tostring(M.recv))
    file:close()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    local file = io.open('analytics.txt', 'w')
    file:write(tostring(M.send) .. '\n' .. tostring(M.recv))
    file:close()
end

return M
```

If you notice, we're duplicating the file persistence code. Let's move it from functions body to its local own function.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt

local M = {
    recv = 0,
    send = 0,
}

local function save()
    local file = io.open('analytics.txt', 'w')
    file:write(tostring(M.send) .. '\n' .. tostring(M.recv))
    file:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    save()
end

return M
```

Our plugin is almost done. We've already counted and saved the collected values. But, there is a little issue here: each time we receive and send a message we're opening and closing a file. This slow down our plugin. To fix that we need to open and close the file once. For this feature we'll use two new functions: `on_load` and `on_unload`. The `on_load` is called when the plugin is loaded and `on_unloaded` is called when the plugin is unloaded or the scope is closed. In the next snippet we're going to open the file at `on_load` and close it at `on_unload`.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt

local M = {
    recv = 0,
    send = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    M.f = io.open('analytics.txt', 'w')
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    save()
end

return M
```

With that, we finish our analytics plugin. If you notice, we use a lot of functions that starts with `on_`. Functions inside our plugin's table that have `on_` prefix are called as **Event Callbacks**. The `Scope` calls these functions automatically when its conditions are matched. You shouldn't start your custom functions by `on_` to prevent confusion with event callbacks.

## Logs

There is a detail we don't check: the file open result. We need to check whether the result isn't `nil` and show an error to the user if it is. To show the error, we can import the `log` functions from scope standard library. These functions show messages inside the `Scope` main view (where the serial messages are displayed). As we need to show an error, we'll use the `log.error` function to print a message in red.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt
local log = require("scope").log

local M = {
    recv = 0,
    send = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    M.f = io.open('analytics.txt', 'w')

    if M.f == nil then
        log.error("File analytics.txt can't be opened")
    end
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    save()
end

return M
```

There are other functions to show messages to the user. Each level is shown on a background of its own color (the default colors; a [theme](../README.md) can change them):

| Function | Background |
| --- | --- |
| `log.debug` | dark gray |
| `log.info` | cyan |
| `log.success` | green |
| `log.warning` | yellow |
| `log.error` | red |

A plugin shows `info` and above by default, so `log.debug` messages are hidden until you lower its level with `!log <plugin> <level>`: `!log analytics debug` shows them all, `!log analytics error` hides everything but the errors. `!log system <level>` does the same for `Scope`'s own messages.

## Commands

We can enhance our plugin adding a way to print the amount of messages received and sent. To implement this feature, we can add a command to our plugin. To add a command to a plugin, you only need to add a function to the plugin's table. The function name will be the name of the command. Let's create a command called `data` to show the analytics values.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt
local log = require("scope").log

local M = {
    recv = 0,
    send = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    M.f = io.open('analytics.txt', 'w')

    if M.f == nil then
        log.error("File analytics.txt can't be opened")
    end
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    save()
end

function M.data()
    log.info("Tx: " .. tostring(M.send) .. ", Rx: " .. tostring(M.recv))
end

return M
```

To call this function we need to use `!` followed by: plugin's name, the command name and its arguments (split by spaces). For example, if your plugin name is `analytics.lua` you can call the `data` command using this command:

```
!analytics data
```

If you call this command, and it didn't work it's because you don't reload the plugin. Each change made inside the plugin's source code doesn't make effect until you reload the plugin. To reload the plugin (assuming its name as `analytics.lua`) you can run the command below:

```
!plugin load analytics.lua
```

The new version replaces the loaded one once the loaded one's `on_unload` returns. A `!plugin load` sent while the plugin is being unloaded reloads it instead, and a `!plugin unload` sent while it is being reloaded unloads it and drops the `!test` waiting for the reload.

## Regex

A good statistic for our analytics plugin is how many times a message that starts with `AT` appears. This is a good way to check how many AT commands has sent. First, let's import the regex functions from scope standard library.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt
local log = require("scope").log
local re = require("scope").re

local M = {
    recv = 0,
    send = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    M.f = io.open('analytics.txt', 'w')

    if M.f == nil then
        log.error("File analytics.txt can't be opened")
    end
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    save()
end

function M.data()
    log.info("Tx: " .. tostring(M.send) .. ", Rx: " .. tostring(M.recv))
end

return M
```

After that, let's add the variable `at` to our plugin table. This variable will count how many times we detect an AT command.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt
local log = require("scope").log
local re = require("scope").re

local M = {
    recv = 0,
    send = 0,
    at = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    M.f = io.open('analytics.txt', 'w')

    if M.f == nil then
        log.error("File analytics.txt can't be opened")
    end
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    save()
end

function M.data()
    log.info("Tx: " .. tostring(M.send) .. ", Rx: " .. tostring(M.recv))
end

return M
```

At `M.on_serial_send` we'll use the `re.match` function to check if the message starts with `AT`. The below snippet shows this inclusion.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt
local log = require("scope").log
local re = require("scope").re

local M = {
    recv = 0,
    send = 0,
    at = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    M.f = io.open('analytics.txt', 'w')

    if M.f == nil then
        log.error("File analytics.txt can't be opened")
    end
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    if re.match(msg, "AT.*") then
        M.at = M.at + 1
    end

    save()
end

function M.data()
    log.info("Tx: " .. tostring(M.send) .. ", Rx: " .. tostring(M.recv))
end

return M
```

We also could count the AT commands that contains `AT+`. However, the `+` character is a reserver symbol in regex. We could escape it using reverse slash `\` or using the `re.literal` function. This function will escape every special character for us.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt
local log = require("scope").log
local re = require("scope").re

local M = {
    recv = 0,
    send = 0,
    at = 0,
    at_plus = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    M.f = io.open('analytics.txt', 'w')

    if M.f == nil then
        log.error("File analytics.txt can't be opened")
    end
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    if re.match(msg, "AT.*") then
        M.at = M.at + 1
    end

    if re.match(msg, re.literal("AT+")) then
        M.at_plus = M.at_plus + 1
    end

    save()
end

function M.data()
    log.info("Tx: " .. tostring(M.send) .. ", Rx: " .. tostring(M.recv))
end

return M
```

If we add more patterns to match it'll become extensive and hard to maintain. There is a special function to help us. The function `re.matches` gets an input and matches against a list of pairs. Each pair must have a pattern followed by a function. If the pattern matches it'll call the associated function. Note that the `re.matches` will use the first matched pattern and will stop on that. The following snippet shows this function usage.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt
local log = require("scope").log
local re = require("scope").re

local M = {
    recv = 0,
    send = 0,
    at = 0,
    at_plus = 0,
    number = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    M.f = io.open('analytics.txt', 'w')

    if M.f == nil then
        log.error("File analytics.txt can't be opened")
    end
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    re.matches(msg,
        "AT.*", function(msg)
            M.at = M.at + 1
        end,
        re.literal("AT+"), function(msg)
            M.at_plus = M.at_plus + 1
        end,
        "\\d+", function(msg)
            M.number = M.number + 1
        end
    )

    save()
end

function M.data()
    log.info("Tx: " .. tostring(M.send) .. ", Rx: " .. tostring(M.recv))
end

return M
```

## Shell

If you need to call a shell command inside your lua plugin, import [shell.lua](shell.lua) with `require("shell")`. It has two functions: `shell.exist(program)` tells whether a program is on the `PATH`, and `shell.run(cmd)` runs a command (with `sh -c`, or `cmd /C` on Windows) and returns what it printed, `stdout, stderr`. Each call runs on its own: a `cd` or a variable set by one call doesn't carry over to the next.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt
local log = require("scope").log
local re = require("scope").re
local shell = require("shell")

local M = {
    recv = 0,
    send = 0,
    at = 0,
    at_plus = 0,
    number = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    M.f = io.open('analytics.txt', 'w')

    if M.f == nil then
        log.error("File analytics.txt can't be opened")
    end
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    re.matches(msg,
        "AT.*", function(msg)
            M.at = M.at + 1
        end,
        re.literal("AT+"), function(msg)
            M.at_plus = M.at_plus + 1
        end,
        "\\d+", function(msg)
            M.number = M.number + 1
        end
    )

    save()
end

function M.data()
    log.info("Tx: " .. tostring(M.send) .. ", Rx: " .. tostring(M.recv))
end

return M
```

Let's use `shell.run` to run an `echo` when the plugin loads, and show what it printed with `log.info`.

```lua
local serial = require("scope").serial
local fmt = require("scope").fmt
local log = require("scope").log
local re = require("scope").re
local shell = require("shell")

local M = {
    recv = 0,
    send = 0,
    at = 0,
    at_plus = 0,
    number = 0,
    f = nil
}

local function save()
    M.f:write(tostring(M.send) .. '\n' .. tostring(M.recv))
end

function M.on_load()
    local stdout = shell.run("echo Hello")
    log.info(stdout)

    M.f = io.open('analytics.txt', 'w')

    if M.f == nil then
        log.error("File analytics.txt can't be opened")
    end
end

function M.on_unload()
    M.f:close()
end

function M.on_serial_recv_line(msg)
    M.recv = M.recv + 1
    serial.send("Hello," .. fmt.to_str(msg))

    save()
end

function M.on_serial_send(msg)
    M.send = M.send + 1

    re.matches(msg,
        "AT.*", function(msg)
            M.at = M.at + 1
        end,
        re.literal("AT+"), function(msg)
            M.at_plus = M.at_plus + 1
        end,
        "\\d+", function(msg)
            M.number = M.number + 1
        end
    )

    save()
end

function M.data()
    log.info("Tx: " .. tostring(M.send) .. ", Rx: " .. tostring(M.recv))
end

return M
```

## System info

There is a set of functions to help the developer. This function are inside the `sys` of the scope standard library.

The function `os_name` returns the name of running operating system. If the OS is a Windows version, it'll return `windows` otherwise it'll return `unix`.

The function `sleep_ms` sleeps the current function for **x** milliseconds. Be careful with this function, because it could slow down the plugin execution.

And last but not least, we have the function `parse_args`. This is a helper function to check the input arguments of a custom command. It receives a list of tables. Each table check one argument. There are 2 mandatory fields for each table: `arg` which is the argument name and `ty`, its type. There are 3 possible values for `ty`: `string`, `number` and `boolean`. In addition to these mandatory fields, there are 2 other optional fields: `default` which replace a missing argument, and `validate` that runs to check if the input argument is valid. If it's not valid, so the `lua` assert is called and the command isn't run.

## Plugin configuration

A plugin can tune how `Scope` treats it through a `config` table in the plugin table. Define it with the table, or change its fields later (in `on_load`, in a command, in `setup_suite`…): `Scope` creates `M.config` before calling `on_load`, fills in the defaults for the fields you leave out, and reads each field when it is used.

```lua
local M = {
    config = {
        recv_as_string = true,
        default_timeout = 500,
    },
}

function M.on_load()
    M.config.error_pattern = "ERROR|\\+CME ERROR: .*"
end
```

| Field | Default | Meaning |
| --- | --- | --- |
| `recv_as_string` | `false` | Deliver received data as a Lua string instead of a list of bytes (see [Receiving data](#receiving-data)). |
| `default_timeout` | `1000` | Milliseconds `send_and_wait` waits when the call gives no timeout. |
| `default_expected` | `"OK"` | Pattern `send_and_wait` waits for when the call gives none. |
| `error_pattern` | none | Pattern of a line that makes `send_and_wait` fail at once. |
| `ignore_msg` | `{}` | Patterns of lines `send_and_wait` drops (e.g. the device's own logs). |
| `strip_msg` | `{}` | Patterns `send_and_wait` removes from every received line, wherever they appear (e.g. a shell prompt). |
| `ignore_echo` | `true` | Drop the device's echo of the message `send_and_wait` sent. |
| `sync_on_echo` | `true` | Drop the lines received before that echo, such as a late reply to an earlier command. A device that does not echo (`ATE0`) needs `false`, or every call times out. |
| `send_prefix` | none | Text `send_and_wait` puts before each message, followed by a space unless it already ends with one. |
| `send_quoted` | `false` | Put the message between double quotes, escaping the ones inside, before the prefix. |
| `line_ending` | `"\r\n"` | Text `send_and_wait` puts after each message. |
| `retries` | `0` | How many times `send_and_wait` sends the message again after a failure. |
| `retry_interval` | `1000` | Milliseconds between two attempts. |
| `retry_pattern` | none | Pattern of the error lines worth a retry; without it, every failure (timeout or error line) is retried. |
| `test_timeout` | none | Milliseconds a test may run before it fails, see [Tests](#tests). |

A key `Scope` does not know, like a misspelled `defualt_timeout`, is reported with a warning when the plugin loads and when its test suite starts.

## Sending data

`serial.send(msg)` and `rtt.send(msg)` take either a string or a list of bytes, and send it as is: `serial.send("AT\r\n")` and `serial.send({ 0x41, 0x54, 0x0d, 0x0a })` put the same bytes on the wire.

While the interface is not connected, what is sent is dropped, not queued: `Scope` warns once, and nothing goes out when it connects again.

### serial.send_and_wait(msg, expected, timeout_ms)

Sends `msg` and waits for the device to answer with a line matching `expected`. `rtt.send_and_wait` is the same over RTT.

- `msg`: string or list of bytes. With `config.send_quoted` it is put between quotes; then `config.send_prefix` (and a space) is put before it and `config.line_ending` after it.
- `expected` (optional): pattern of the line that ends the wait; `config.default_expected` (`"OK"`) when omitted.
- `timeout_ms` (optional): how long to wait; `config.default_timeout` when omitted.
- Instead of `expected` and `timeout_ms`, the second argument can be a table of options: `expected`, `timeout`, and any of `error_pattern`, `ignore_msg`, `strip_msg`, `ignore_echo`, `send_prefix`, `send_quoted`, `line_ending`, `retries`, `retry_interval`, `retry_pattern`, each overriding the [config](#plugin-configuration) field of the same name for this call. `serial.send_and_wait('AT+QESIM="list",1', { timeout = 10000 })` waits longer for one slow command.
- Returns: `lines, matched`
    - `lines`: the lines received between the send and the expected line, as strings without their `\r\n`.
    - `matched`: the expected line itself.
- On timeout, when a line matches `config.error_pattern`, or when the interface is not connected (or disconnects during the wait), it returns `nil` and the reason: `"timeout"`, the error line or `"disconnected"`. With `config.retries`, it first sends the message again, `config.retry_interval` milliseconds later, as long as the error line matches `config.retry_pattern` (without it, after any timeout or error line). A call that cannot be made, such as one with an invalid pattern, a bad option or on the wrong interface, raises a Lua error instead.

Mind the order of the results: `send_and_wait` returns the data first (`lines, err`), while `serial.recv` and `rtt.recv` return the error first (`err, data`).

Each received line is cleaned before it is matched or returned: ANSI color codes are removed, then every match of `config.strip_msg`, and trailing spaces. A line is then left out when it is empty, when it is the device's echo of what was sent (the message itself, or a line ending with a space and the message, as after a shell prompt; turn this off with `ignore_echo = false`), or when it matches `config.ignore_msg`. With `config.sync_on_echo` (the default), every line received before the echo is left out too: it was sent before the message, so it can't answer it. When a device that does not echo makes a call time out this way, `Scope` says so once, pointing at `sync_on_echo = false`.

Only one `send_and_wait` is on the wire at a time, whichever plugin calls it: a call made while another one waits is sent once that one ends, and its timeout starts when it is sent. After a call ends without its reply (a timeout, or the plugin being unloaded), the next one is sent only once the device has stayed quiet for 300 ms, or after 5 s at most; what the device sends meanwhile is dropped, so a reply that comes shortly after its timeout does not answer the next call. A reply that comes later than that still can, so give a slow command (like `AT+COPS=?`) a timeout long enough for its answer.

Each line the device sends meanwhile starts the 300 ms again, unless the failed call would have left it out (by `ignore_msg`, as its echo, or as a line before its echo). So a device that keeps sending other lines, such as unsolicited reports or its own logs, holds the next call for the whole 5 s after every failure, retries included: add those lines to `config.ignore_msg`.

The patterns are regular expressions (the same syntax as [Regex](#regex)) that must match the **whole** line, except `strip_msg`, which removes every match: `"OK"` matches `OK`, but not `+CPBR: 1,"BOOK"`. Write `.*` to match part of a line, e.g. `"\\+CME ERROR: .*"`.

```lua
local log = require("scope").log
local serial = require("scope").serial

local M = {
    config = {
        send_prefix = "modem at",
        send_quoted = true,
        strip_msg = { "uart:~\\$ ?" },
        error_pattern = "ERROR|\\+CME ERROR: .*|script is already running",
        retries = 2,
        retry_pattern = "script is already running",
    },
}

-- Sends 'modem at "AT+CSQ"\r\n'; on success, lines is { "+CSQ: 20,99" }.
function M.csq()
    local lines, err = serial.send_and_wait("AT+CSQ")
    if lines == nil then
        log.error("AT+CSQ failed: " .. err)
    end
end

return M
```

## Strings

`fmt.split(str, sep, max)` splits a string (or a list of bytes) at each `sep`, taken literally (not as a pattern), and returns the pieces as multiple values. Empty pieces are kept. `max` (optional) caps the number of pieces: the last one keeps the rest of the string.

```lua
local fmt = require("scope").fmt

local prefix, args = fmt.split('+COPS: 0,0,"TIM",7', ":", 2)  -- "+COPS", ' 0,0,"TIM",7'
local fields = { fmt.split("a,,b", ",") }                     -- { "a", "", "b" }
```

`fmt.starts_with(str, prefix)` and `fmt.ends_with(str, suffix)` tell whether a string (or a list of bytes) starts or ends with another one, taken literally.

## Tests

Every function of the plugin table whose name starts with `test_` is a test. Run them from the command bar:

| Command | Runs |
| --- | --- |
| `!test` | nothing: lists the loaded plugins that have tests |
| `!test <plugin>` | every test of the plugin |
| `!test <plugin> <test> ...` | only the tests named |
| `!test <test> ...` | the tests named, in the loaded plugin that defines them |
| `!test stop` | nothing: stops the running suite |

A test name may be written with or without the `test_` prefix (`!test cops` and `!test test_cops` are the same). A loaded plugin name wins over a test name; when two loaded plugins define the test, name the plugin. Calling a test as a regular command (`!at test_cops`) still runs the bare function, without the hooks below.

The tests run in the order they are defined, by the line of their `function`; tests created on the same line (in a loop) run in alphabetical order. One suite runs at a time, so that two suites never talk to the device at once: a `!test` given while another suite runs waits for it to end.

The asserts live in the `test` module of the standard library. A failed assert stops the test, which is reported as failed with the line of the assert:

| Function | Fails when |
| --- | --- |
| `test.assert(cond, msg)` | `cond` is `nil` or `false` |
| `test.assert_eq(actual, expected, msg)` | the values differ (tables are compared by content) |
| `test.assert_opt(value, options, msg)` | `value` is not one of the list `options` |
| `test.assert_re(value, pattern, msg)` | `value` does not match the regex `pattern` as a whole |
| `test.skip(reason)` | always: stops the test and reports it as skipped |

`msg` is optional. A Lua error raised by the test (`error(...)`, Lua's own `assert`, indexing `nil`, a library call with an argument it cannot take such as `log.info(nil)`…) also fails it. An assert inside a helper function reports the helper's line and the lines of the test that called it: `apn: 18 (called from 52): expected "internet", got ""`.

Four optional functions run around the tests:

| Function | Called |
| --- | --- |
| `setup_suite()` | once before the tests; what it returns is the *fixture*, passed to every test and hook |
| `setup_test(name, fixture)` | before each test |
| `teardown_test(index, total, name, result, fixture)` | after each test; `result` is `"pass"`, `"fail"` or `"skip"` |
| `teardown_suite(results, fixture)` | once after the tests |

`name` is the test name without the `test_` prefix. `results` has the counts `ok`, `fail`, `skip` and `total`, and `tests`: one table per test, in the order they ran, with the fields `name`, `result` and `message` (why it failed or was skipped; `nil` when it passed). So `results.tests[1].name` is the first test's name, and `results.tests[1][1]` is `nil`.

Without `teardown_test`/`teardown_suite`, `Scope` logs each result and a summary. A failing `setup_test` fails its test. An error in `teardown_test` is logged, but the test keeps its result. When `setup_suite` fails, no test runs: each one is counted as failed with the message `"not run: setup_suite failed"` (or skipped, with `"not run: setup_suite skipped the suite"`, when it calls `test.skip`), `teardown_test` is not called and `teardown_suite` still is.

### The test panel

While a suite runs, the TUI shows its progress in a panel at the top-right corner of the scrollback. The title counts the tests run (`123/300 modem`) and the bottom border counts the passes, failures and skips (`✓91 ✗23 ○9`). In between, each braille dot is one test, eight to a character: a character's dots are raised in gray until one of its tests runs, then only the dots of the tests that passed stay raised, in green. When the suite ends, the border turns green, or red if a test failed.

Each plugin gets its own panel, stacked below the others, and a new run of the same plugin replaces its panel. A long suite wraps into rows that start with the number of their first test, and follows the running test. The mouse wheel over a panel scrolls its rows; scrolling back down to the running test follows it again. Clearing the screen (`Ctrl+L`) closes the panels of the suites that ended. The headless mode has no panel: it logs each result.

[suite_demo.lua](suite_demo.lua) (4000 tests) and [suite_demo_mini.lua](suite_demo_mini.lua) fill the panel without a device: load both, then `!test suite_demo_mini` and `!test suite_demo`.

### Stopping a suite

`!test stop` stops the running suite: the test being run ends and is counted as skipped with the message `"the suite was stopped by !test stop"` (unless it had already ended), the tests after it are skipped with the message `"not run: the suite was stopped"`, and `teardown_suite` still runs. Every test that does not pass while the stop is pending is skipped, so one that catches the stop with `pcall` and then fails an assert is skipped too, and a stop during `setup_suite` skips the suite instead of failing it. It works whatever the test is doing, waiting on `send_and_wait` or `sys.sleep_ms`, or looping in Lua. A test that catches the stop is interrupted again until it ends, and its `send`, `recv` and `send_and_wait` calls raise the stop instead of reaching the device. `teardown_test` and `teardown_suite` are never interrupted: a stop that comes during a teardown lets it finish, calls to the device included, and the next test is not run. A second `!test stop` while the suite is stopping does nothing; quitting `Scope` ends a teardown that hangs. Suites waiting for their turn are dropped.

`config.test_timeout` sets how many milliseconds a test may run: past it, the test fails with `the test ran past config.test_timeout (… ms)` and the suite goes on with the next one. As with the stop, a test that catches the timeout is interrupted again until it ends, and its calls to the device raise the timeout. The value is read once, after `setup_suite`, and must be a whole number: otherwise no test runs (each one fails with `not run: config.test_timeout is not a whole number`) and `teardown_suite` still runs. It is unset by default, so a test can wait as long as its calls do.

Quitting `Scope` stops a running suite as well. A plugin can't quit `Scope` itself: `os.exit` raises an error.

The stop, the timeout and quitting can't interrupt Lua code running inside a coroutine that the test creates itself (`coroutine.create`, `coroutine.wrap`): they take effect once the coroutine yields or returns. A loop in there that never does keeps the suite, and `Scope`, from ending.

### Running a suite from the command line

`--plugin <FILE>` loads a plugin at start-up (repeat it to load several), and `--test "<args>"` runs a suite, as `!test <args>` would, and then quits:

```
scope --headless --plugin modem.lua --test modem serial /dev/ttyUSB0 115200
```

`Scope` waits up to 10 seconds for the interface to connect before it runs the suite. The exit code tells how it went: `0` when no test failed, `3` when one did, and `4` when the suite did not run to its end (no such test, a plugin that failed to load, a suite stopped). `1` and `2` are `Scope`'s own errors, as without `--test`: a failed start-up (a malformed `config.toml`, say) and a wrong argument, so a CI job can tell them from a failed test. A last line sums it up: `Test suite: 4 passed, 0 failed, 1 skipped`. When the output is not a terminal (a pipe, a CI log), `--headless` prints plain text, without colors.

### Example

[auto_test.lua](auto_test.lua) is a small suite for a cellular modem:

```lua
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

function M.test_registered()
    local cereg = query(at.encode_read("+CEREG"))
    test.assert_opt(cereg.stat, { 1, 5 }, at.text("CEREG", "stat", cereg.stat))
end

function M.test_apn(fixture)
    local contexts = query(at.encode_read("+CGDCONT"))
    test.assert(contexts[1], "context 1 is not defined")
    test.assert_eq(contexts[1].apn, fixture.apn)
end

return M
```

## Simulating a device

The `sim` port has no device behind it: a plugin plays the device. Open it as any port, `scope serial sim 115200` or `!serial connect sim 115200`. It connects at once, and a suite talks to it through `serial.send_and_wait` as it would to the real device, so suites can be written and run without hardware, on every OS.

Whatever `Scope` writes to the port (a line typed in the command bar, a plugin's `serial.send` or `send_and_wait`, a file sent with `!send_file`) reaches the `on_sim_recv(data)` of every loaded plugin, once per message written. `data` is a list of bytes, or a string with `config.recv_as_string`. The device answers with `sim.send(msg)`: `Scope` receives `msg` exactly as from a real port, so it is shown, split into lines for `on_serial_recv_line`, and matched by the waiting `send_and_wait`. `sim.send` only works on the `sim` port; elsewhere it logs a warning and sends nothing.

A device that echoes what it gets, as a modem does with `ATE1`, sends the echo itself before its reply; with a device that doesn't, set `config.sync_on_echo = false` in the suite (see [send_and_wait](#serialsend_and_waitmsg-expected-timeout_ms)).

[modem_sim.lua](modem_sim.lua) simulates the modem the [example suite](#example) expects:

```lua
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
    -- ...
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
    -- ... one answer per command ended by "\r"
end

return M
```

Run the suite against it, as a CI job would:

```
scope --headless --plugin modem_sim.lua --plugin auto_test.lua --test auto_test serial sim 115200
```

## Codecs

The `codec` table of the standard library encodes and decodes serial protocols.

### AT commands

`scope.codec.at` (also `require("codec.at")`) handles the AT commands of 3GPP TS 27.007.

`at.encode(cmd, ...)` builds a set or execute command, with `cmd` as written after `AT`: numbers are written as is, strings are quoted, `true`/`false` become `1`/`0` and `nil` leaves the parameter empty (trailing ones are dropped). `at.encode_read(cmd)` and `at.encode_test(cmd)` build the read (`?`) and test (`=?`) forms. No line ending is added: `send_and_wait` adds it.

```lua
at.encode("+CGDCONT", 1, "IP", "apn")  -- AT+CGDCONT=1,"IP","apn"
at.encode("+CIMI")                     -- AT+CIMI
at.encode("E0")                        -- ATE0
at.encode_read("+COPS")                -- AT+COPS?
at.encode_test("+COPS")                -- AT+COPS=?
```

`at.decode(lines, cmd)` turns a response into Lua tables:

- `lines` is the list of lines `send_and_wait` returned. The result is the response of the command: one table, or for a command that answers one line per entry (`+CGDCONT`, `+CGACT`, `+CGPADDR`), a list indexed by the command's key (`cid`): `contexts[1]` is context 1.
- `cmd` is the command sent. Always pass it: without it, `decode` reads the command from the `+NAME:` prefixes of the lines, so it can't decode a response without one (like the IMSI `AT+CIMI` answers), and it refuses a response that mixes in an unsolicited line (a `+CEREG:` that came among the `+COPS:` lines). `cmd` also picks the spec of a subcommand (see `at.define`).
- `lines` can also be a single line (string or list of bytes), decoded into one table.

Each table has the command `id` (without the `+`), a field per parameter holding its value, `params` (every value, by position) and `raw` (each parameter's text as received, by position and by field name). Quoted parameters become strings, unquoted numbers become integers. On failure `decode` returns `nil` and the reason. Given no lines at all, as when `send_and_wait` failed, it raises an error that names the failure: `at.decode: there is no response to decode (send_and_wait failed: timeout)`.

```lua
local lines = serial.send_and_wait("AT+COPS?")
local cops = at.decode(lines, "AT+COPS?")
-- cops.id == "COPS", cops.provider == "TIMBrasil", cops.act == 7
-- cops.raw.provider == '"TIMBrasil"', cops.params[4] == 7

lines = serial.send_and_wait("AT+CGDCONT?")
local contexts = at.decode(lines, "AT+CGDCONT?")
-- contexts[1].apn == "", contexts[1].pdp_type == "IP"

lines = serial.send_and_wait("AT+CIMI")
local cimi = at.decode(lines, "AT+CIMI")
-- cimi.imsi == "724041234567890"
```

Keep the lines in a variable, as above: `at.decode(serial.send_and_wait(cmd))` would also pass `send_and_wait`'s second result, the matched line, as `cmd`, which `decode` rejects with an error.

The commands below are decoded into named fields, and a value outside the range the standard defines makes `decode` fail. Any other `+NAME: ...` line is decoded into `params` only, and the final result codes (`OK`, `ERROR`, `NO CARRIER`, …) into `{ id = "OK" }`.

| Response | Fields |
| --- | --- |
| `+COPS` | `mode`, `format`, `provider`, `act` |
| `+CREG`, `+CGREG` | `n` (read response only), `stat`, `lac`, `ci`, `act` |
| `+CEREG` | `n` (read response only), `stat`, `tac`, `ci`, `act` |
| `+CSQ` | `rssi`, `ber` |
| `+CPIN` | `code` |
| `+CFUN` | `fun` |
| `+CGATT` | `state` |
| `+CGACT` | `cid`, `state` (one per context) |
| `+CGDCONT` | `cid`, `pdp_type`, `apn`, `pdp_addr`, `d_comp`, `h_comp` (one per context) |
| `+CGPADDR` | `cid`, `pdp_addr`, `pdp_addr_2` (one per context) |
| `AT+CIMI` | `imsi` |
| `+CME ERROR`, `+CMS ERROR` | `err` (a number, or the text in verbose mode) |

`lac`, `tac` and `ci` are hexadecimal strings in the response; their value is the number.

`at.text(id, field, value)` describes an enumerated value: `at.text("CEREG", "stat", 1)` is `"registered, home"`, `at.text("COPS", "act", 7)` is `"E-UTRAN"`. `at.esm_cause(cause)` describes a session management cause (3GPP TS 24.008 / 24.301), as `+CEER` reports it after a failed data call: `at.esm_cause(27)` is `"missing or unknown APN"`.

`at.define(id, spec)` declares how to decode another command, such as a vendor one. `id` is the name after `AT+`, or the name and its first parameter when the response changes with it (`'QCFG="roamservice"'`, matched against the `cmd` given to `decode`). `spec` lists the fields in order, as `{ name, kind, check, text = { [value] = description } }`, where `kind` is `"int"` (a number, quoted or not), `"str"` (text, quotes removed), `"hex"` (a hexadecimal string, as a number) or `"any"`, and `check` (optional) is a function that returns whether the value is valid. These options apply to the whole response:

| Option | Meaning |
| --- | --- |
| `list = true` | The command answers one line per entry: `decode` returns a list. |
| `key = "<field>"` | Index that list by this field instead of by position. |
| `unprefixed = true` | The lines carry no `+NAME:` prefix. |
| `required = <n>` | The first `n` fields must be present. |

```lua
at.define("QNWINFO", { { "act", "str" }, { "oper", "str" }, { "band", "str" }, { "channel", "int" } })
at.define('QCFG="roamservice"', { { "setting", "str" }, { "mode", "int" } })
at.define('QESIM="list"', {
    list = true,
    unprefixed = true,
    { "iccid", "str" }, { "state", "int" }, { "nickname", "str" }, { "provider", "str" },
})

local cmd = 'AT+QCFG="roamservice"'
local lines = serial.send_and_wait(cmd)
local roam = at.decode(lines, cmd)
-- roam.mode == 2
```

## API reference

Every module below comes from `require("scope")` (`local serial = require("scope").serial`), except `shell` (`require("shell")`) and `codec.at`, which is also `require("codec.at")`.

### Hooks

Functions of the plugin table that `Scope` calls by name. All are optional.

| Function | Called |
| --- | --- |
| `on_load()` / `on_unload()` | when the plugin is loaded / unloaded (or `Scope` quits) |
| `on_serial_connect(port, baud)` / `on_serial_disconnect(port, baud)` | when the serial port connects / disconnects; both arguments are strings |
| `on_serial_recv_line(line)` / `on_serial_recv_byte(byte)` | for each received line / byte, see [Receiving data](#receiving-data) |
| `on_serial_send(msg)` | for each message sent |
| `on_sim_recv(data)` | for each message written to the `sim` port, see [Simulating a device](#simulating-a-device) |
| `on_rtt_connect(target, channel)`, `on_rtt_disconnect(target, channel)`, `on_rtt_recv_line(line)`, `on_rtt_recv_byte(byte)`, `on_rtt_send(msg)` | the same, over [RTT](#rtt) |
| `setup_suite`, `setup_test`, `teardown_test`, `teardown_suite` | around the tests, see [Tests](#tests) |
| `test_<name>(fixture)` | by `!test`, see [Tests](#tests) |
| any other function `<name>(...)` | by `!<plugin> <name> <args>`, see [Commands](#commands) |

### serial

| Function | Returns |
| --- | --- |
| `serial.info()` | `port, baud_rate` |
| `serial.send(msg)` | nothing; `msg` is a string or a list of bytes, see [Sending data](#sending-data) |
| `serial.recv(opts)` | `err, data`: the next received message, waiting up to `opts.timeout_ms`; `err` is `nil`, `"timeout"` or `"disconnected"` |
| `serial.send_and_wait(msg, expected, timeout_ms)` | `lines, matched`, or `nil, reason`, see [send_and_wait](#serialsend_and_waitmsg-expected-timeout_ms) |

### sim

| Function | Returns |
| --- | --- |
| `sim.send(msg)` | nothing; `msg` (a string or a list of bytes) is received from the `sim` port, see [Simulating a device](#simulating-a-device) |

### rtt

| Function | Returns |
| --- | --- |
| `rtt.info()` | `target, channel` |
| `rtt.send(msg)` | nothing, see [rtt.send](#rttsendmsg) |
| `rtt.recv(opts)` | `err, data`, see [rtt.recv](#rttrecvopts) |
| `rtt.read(opts)` | `err, data`: target memory, see [rtt.read](#rttreadopts) |
| `rtt.send_and_wait(msg, expected, timeout_ms)` | as `serial.send_and_wait` |

### log

`log.debug(msg)`, `log.info(msg)`, `log.success(msg)`, `log.warning(msg)`, `log.error(msg)`: show `msg` in `Scope`, see [Logs](#logs).

### fmt

| Function | Returns |
| --- | --- |
| `fmt.to_str(val)` | a list of bytes as a string (other values through `tostring`) |
| `fmt.to_bytes(val)` | a string as a list of bytes |
| `fmt.split(str, sep, max)` | the pieces, as multiple values, see [Strings](#strings) |
| `fmt.starts_with(str, prefix)`, `fmt.ends_with(str, suffix)` | whether `str` starts / ends with the text |

### re

| Function | Returns |
| --- | --- |
| `re.match(str, pattern)` | whether `str` matches `pattern`, see [Regex](#regex) |
| `re.matches(str, pattern, fn, ...)` | nothing: calls the `fn` of the first pattern that matches |
| `re.literal(str)` | `str` with the regex special characters escaped |

### sys

| Function | Returns |
| --- | --- |
| `sys.os_name()` | `"windows"` or `"unix"` |
| `sys.sleep_ms(ms)` | nothing, after `ms` milliseconds |
| `sys.parse_args(args)` | the arguments of a command, checked and converted, see [System info](#system-info) |

### test

`test.assert(cond, msg)`, `test.assert_eq(actual, expected, msg)`, `test.assert_opt(value, options, msg)`, `test.assert_re(value, pattern, msg)` and `test.skip(reason)`, see [Tests](#tests).

### shell

| Function | Returns |
| --- | --- |
| `shell.run(cmd)` | `stdout, stderr` of the command, see [Shell](#shell) |
| `shell.exist(program)` | whether `program` is on the `PATH` |

### codec.at

| Function | Returns |
| --- | --- |
| `at.encode(cmd, ...)`, `at.encode_read(cmd)`, `at.encode_test(cmd)` | the AT command, see [AT commands](#at-commands) |
| `at.decode(lines, cmd)` | the decoded response, or `nil, reason` |
| `at.define(id, spec)` | nothing: declares how to decode a command |
| `at.text(id, field, value)` | the description of an enumerated value |
| `at.esm_cause(cause)` | the description of a session management cause |
