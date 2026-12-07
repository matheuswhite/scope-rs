pub mod bridge;
pub mod engine;
pub mod installed;
pub mod line_waiter;
pub mod messages;
pub mod method_call;
pub mod rx_lines;
pub mod shell;
pub mod stdlib;
pub mod suite;

use crate::infra::LogLevel;
use crate::infra::logger::Logger;
use crate::plugin::method_call::PluginMethodCallArgs;
use bridge::PluginEngineGate;
use method_call::{Entry, PluginMethodCall, SuiteRunner};
use mlua::{Function, IntoLua, IntoLuaMulti, Lua, LuaOptions, Table, Value};
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Flags the other tasks set to break into Lua code that never yields, such
/// as an endless loop in a test: the plugin engine itself is stuck in it then.
#[derive(Default)]
pub struct PluginInterrupt {
    /// Scope is exiting: the running suite stops at once.
    pub exiting: AtomicBool,
    /// `!test stop`: the running test is interrupted until its result is in.
    pub stop_suite: AtomicBool,
}

pub const SUITE_STOPPED: &str = "the suite was stopped by !test stop";

/// Why the running suite's Lua code must stop now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Interruption {
    Exiting,
    Stopped,
    /// The test ran past its `config.test_timeout`, in ms.
    TimedOut(u64),
}

impl Interruption {
    /// Whether it also breaks into the runner in `scope.lua`: a stop or a
    /// timeout ends only the test, so that the runner still reports it.
    pub fn stops_the_runner(self) -> bool {
        matches!(self, Self::Exiting)
    }
}

impl fmt::Display for Interruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exiting => write!(f, "scope is exiting"),
            Self::Stopped => write!(f, "{SUITE_STOPPED}"),
            Self::TimedOut(ms) => write!(f, "the test ran past config.test_timeout ({ms} ms)"),
        }
    }
}

/// Where the running suite is, as its runner reports it.
#[derive(Default)]
struct TestState {
    /// When the running test must end, and its `config.test_timeout` in ms.
    deadline: Option<(Instant, u64)>,
    /// In `setup_suite` or a test: `!test stop` never breaks into a teardown.
    stoppable: bool,
}

type SharedTestState = Arc<Mutex<TestState>>;

pub struct Plugin {
    name: Arc<String>,
    filepath: PathBuf,
    lua: Rc<Lua>,
    log_level: LogLevel,
    /// The method calls this instance started that have not finished yet.
    calls: HashSet<u64>,
    interrupt: Arc<PluginInterrupt>,
    test: SharedTestState,
    scope_module: Arc<str>,
    unload_mode: PluginUnloadMode,
    logger: Logger,
}

#[derive(Clone, Copy)]
pub enum PluginUnloadMode {
    None,
    Unload,
    Reload,
}

/// Functions the engine or the test runner calls by name, so they are not
/// commands: the lifecycle and event hooks, and the suite's fixtures.
const HOOKS: &[&str] = &[
    "on_load",
    "on_unload",
    "on_serial_connect",
    "on_serial_disconnect",
    "on_serial_send",
    "on_serial_recv",
    "on_serial_recv_byte",
    "on_serial_recv_line",
    "on_rtt_connect",
    "on_rtt_disconnect",
    "on_rtt_send",
    "on_rtt_recv",
    "on_rtt_recv_byte",
    "on_rtt_recv_line",
    "setup_suite",
    "teardown_suite",
    "setup_test",
    "teardown_test",
];

fn is_hook(name: &str) -> bool {
    HOOKS.contains(&name)
}

fn is_test(name: &str) -> bool {
    name.strip_prefix(suite::TEST_PREFIX)
        .is_some_and(|short| !short.is_empty())
}

impl Plugin {
    /// `source_filepath` is where the plugin came from — it is stored as the
    /// plugin's identity and re-read on reload. `load_filepath` is where the
    /// code is actually read from and whose directory comes first in Lua's
    /// `package.path` (so `require("scope")` resolves against the `scope.lua`
    /// sitting next to it, not one in the working directory). They differ when
    /// the engine copies the plugin into the known plugins directory before
    /// loading it.
    pub fn new(
        name: Arc<String>,
        source_filepath: PathBuf,
        load_filepath: PathBuf,
        logger: Logger,
        interrupt: Arc<PluginInterrupt>,
    ) -> Result<Self, String> {
        let lua = Lua::new_with(mlua::StdLib::ALL_SAFE, LuaOptions::default())
            .map_err(|err| err.to_string())?;
        let plugin_dir = load_filepath.parent().unwrap_or(Path::new("/"));
        let code = std::fs::read_to_string(&load_filepath).map_err(|err| err.to_string())?;
        let search = format!("{}/?.lua", plugin_dir.to_string_lossy());
        // Lua names a required file "@" and the path entry, every "?" replaced.
        let scope_module = format!("@{}", search.replace('?', "scope")).into();
        {
            let package: Table = lua
                .globals()
                .get("package")
                .map_err(|err| err.to_string())?;
            let path: String = package.get("path").map_err(|err| err.to_string())?;
            package
                .set("path", format!("{search};{path}"))
                .map_err(|err| err.to_string())?;
        }
        let file = source_filepath
            .file_name()
            .map(|file| file.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{name}.lua"));
        {
            let returned: Value = lua
                .load(code)
                .set_name(format!("={file}"))
                .eval()
                .map_err(|err| err.to_string())?;
            let Value::Table(plugin_table) = returned else {
                return Err(format!(
                    "{file}: the plugin must return its table (is \"return M\" missing at the end?)"
                ));
            };
            lua.globals()
                .set("M", plugin_table)
                .map_err(|err| err.to_string())?;
        }
        lua.load(include_str!("plugin_setup.lua"))
            .set_name("=scope")
            .exec()
            .map_err(|err| err.to_string())?;

        Ok(Self {
            name,
            filepath: source_filepath,
            lua: Rc::new(lua),
            calls: HashSet::new(),
            interrupt,
            test: SharedTestState::default(),
            scope_module,
            log_level: LogLevel::Info,
            unload_mode: PluginUnloadMode::None,
            logger,
        })
    }

    pub fn is_user_command_valid(&self, user_command: &str) -> bool {
        self.defines(user_command)
    }

    /// Whether the plugin table has a function named `fn_name`.
    pub fn defines(&self, fn_name: &str) -> bool {
        let table: Table = self.lua.globals().get("M").unwrap();

        table.get::<_, Function>(fn_name).is_ok()
    }

    /// The functions of the plugin table, in the order they are defined.
    fn functions(&self) -> Vec<String> {
        let table: Table = self.lua.globals().get("M").unwrap();
        let mut functions = table
            .pairs::<Value, Value>()
            .filter_map(Result::ok)
            .filter_map(|(key, value)| {
                let (Value::String(key), Value::Function(function)) = (key, value) else {
                    return None;
                };

                Some((function.info().line_defined, key.to_str().ok()?.to_string()))
            })
            .collect::<Vec<_>>();
        functions.sort();

        functions.into_iter().map(|(_, name)| name).collect()
    }

    /// The plugin's `test_*` functions, in the order they are defined.
    pub fn tests(&self) -> Vec<String> {
        self.functions()
            .into_iter()
            .filter(|name| {
                name.strip_prefix(suite::TEST_PREFIX)
                    .is_some_and(|short| !short.is_empty())
            })
            .collect()
    }

    /// The commands `!<plugin> <command>` can call, in the order they are
    /// defined: the functions of the table that are neither hooks nor tests
    /// (issue #276).
    pub fn commands(&self) -> Vec<String> {
        self.functions()
            .into_iter()
            .filter(|name| !is_hook(name) && !is_test(name))
            .collect()
    }

    /// The descriptions in the plugin's `M.help` table (`command = "text"`),
    /// shown by `!help <plugin>`. Anything that is not a string pair is
    /// ignored; a `M.help` function is a command, not a table of texts.
    pub fn help_texts(&self) -> std::collections::HashMap<String, String> {
        let table: Table = self.lua.globals().get("M").unwrap();
        let Ok(help) = table.get::<_, Table>("help") else {
            return Default::default();
        };

        // Matched on the Lua type: converting to `String` would turn the
        // number `3` into "3".
        help.pairs::<Value, Value>()
            .filter_map(Result::ok)
            .filter_map(|pair| match pair {
                (Value::String(key), Value::String(text)) => Some((
                    key.to_str().ok()?.to_string(),
                    text.to_str().ok()?.to_string(),
                )),
                _ => None,
            })
            .collect()
    }

    /// Whether the plugin asked, through `M.config.recv_as_string`, to get
    /// received data as a Lua string instead of a list of bytes.
    pub fn recv_as_string(&self) -> bool {
        let table: Table = self.lua.globals().get("M").unwrap();

        table
            .get::<_, Table>("config")
            .and_then(|config| config.get::<_, bool>("recv_as_string"))
            .unwrap_or(false)
    }

    pub fn log_level(&self) -> LogLevel {
        self.log_level
    }

    pub fn set_log_level(&mut self, log_level: LogLevel) {
        self.log_level = log_level;
    }

    pub fn unload_mode(&self) -> PluginUnloadMode {
        self.unload_mode
    }

    pub fn set_unload_mode(&mut self, mode: PluginUnloadMode) {
        self.unload_mode = mode;
    }

    pub fn name(&self) -> Arc<String> {
        self.name.clone()
    }

    /// The file the plugin was loaded from, which a reload copies again.
    pub fn source(&self) -> &Path {
        &self.filepath
    }

    /// Arms the test's timeout and lets `!test stop` break into the test.
    pub fn begin_test(&self, timeout_ms: Option<u64>) {
        *self.test.lock().unwrap() = TestState {
            deadline: timeout_ms.map(|ms| (Instant::now() + Duration::from_millis(ms), ms)),
            stoppable: true,
        };
    }

    /// Disarms the timeout: the teardown that runs next is never stopped.
    pub fn end_test(&self) {
        *self.test.lock().unwrap() = TestState::default();
    }

    /// Whether `!test stop` may break into the running suite now.
    pub fn stoppable(&self) -> bool {
        self.test.lock().unwrap().stoppable
    }

    /// The running test's timeout in ms, once its deadline has passed.
    pub fn expired_test_timeout(&self, now: Instant) -> Option<u64> {
        expired(&self.test.lock().unwrap(), now)
    }

    /// The keys of `M.config` scope does not know, sorted.
    pub fn unknown_config_keys(&self) -> Vec<String> {
        self.lua
            .load(r#"return require("scope")._unknown_config_keys(M)"#)
            .eval::<Vec<String>>()
            .unwrap_or_default()
    }

    /// Whether the method call `method_id` was started by this instance and
    /// still runs.
    pub fn owns(&self, method_id: u64) -> bool {
        self.calls.contains(&method_id)
    }

    pub fn finished(&mut self, method_id: u64) {
        self.calls.remove(&method_id);
    }

    /// Gives up the method calls running now: their next request is refused.
    pub fn disown_calls(&mut self) -> HashSet<u64> {
        std::mem::take(&mut self.calls)
    }

    pub fn spawn_method_call(
        &mut self,
        gate: &mut PluginEngineGate,
        fn_name: &str,
        initial_args: impl for<'a> IntoLuaMulti<'a> + 'static,
        has_unpack: bool,
    ) {
        let entry = if has_unpack {
            Entry::Unpack
        } else {
            Entry::Args
        };

        self.spawn(gate, fn_name, initial_args, entry);
    }

    /// Runs `tests` (full `test_*` names) as a suite, and returns the id of the
    /// method call running it.
    pub fn spawn_test_suite(
        &mut self,
        gate: &mut PluginEngineGate,
        tests: Vec<String>,
    ) -> Option<u64> {
        *self.test.lock().unwrap() = TestState {
            deadline: None,
            stoppable: true,
        };
        let interrupt = self.interrupt.clone();
        let test = self.test.clone();
        let runner = SuiteRunner {
            interrupt: Arc::new(move || suite_interrupted(&interrupt, &test)),
            scope_module: self.scope_module.clone(),
        };
        self.spawn(
            gate,
            "test",
            (tests, SUITE_STOPPED),
            Entry::TestSuite(runner),
        )
    }

    /// Why this plugin's running suite must stop now, if it must.
    pub fn interruption(&self) -> Option<Interruption> {
        suite_interrupted(&self.interrupt, &self.test)
    }

    fn spawn(
        &mut self,
        engine_gate: &mut PluginEngineGate,
        fn_name: &str,
        initial_args: impl for<'a> IntoLuaMulti<'a> + 'static,
        entry: Entry,
    ) -> Option<u64> {
        if !matches!(self.unload_mode, PluginUnloadMode::None) {
            return None;
        }

        let gate = engine_gate.new_method_call_gate();
        let id = gate.id;
        PluginMethodCall::spawn(PluginMethodCallArgs {
            plugin_name: self.name.clone(),
            fn_name: fn_name.to_string(),
            lua: self.lua.clone(),
            initial_args,
            gate,
            logger: self.logger.clone().with_id(fn_name.to_string()),
            entry,
        });
        self.calls.insert(id);

        Some(id)
    }
}

/// Why the running suite's Lua code must stop now, if it must. A stop or a
/// timeout holds until the test's result is in, even if the test catches it.
fn suite_interrupted(interrupt: &PluginInterrupt, test: &SharedTestState) -> Option<Interruption> {
    if interrupt.exiting.load(Ordering::Relaxed) {
        return Some(Interruption::Exiting);
    }
    let test = test.lock().unwrap();
    if test.stoppable && interrupt.stop_suite.load(Ordering::Relaxed) {
        return Some(Interruption::Stopped);
    }
    expired(&test, Instant::now()).map(Interruption::TimedOut)
}

fn expired(test: &TestState, now: Instant) -> Option<u64> {
    test.deadline.and_then(|(at, ms)| (now >= at).then_some(ms))
}

/// Received bytes handed to a receive hook: a list of bytes, or a Lua string
/// when the plugin set `M.config.recv_as_string`.
pub struct RecvData {
    pub bytes: Vec<u8>,
    pub as_string: bool,
}

impl<'lua> IntoLua<'lua> for RecvData {
    fn into_lua(self, lua: &'lua Lua) -> mlua::Result<Value<'lua>> {
        if self.as_string {
            lua.create_string(&self.bytes).map(Value::String)
        } else {
            self.bytes.into_lua(lua)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc};

    use crate::infra::logger::Logger;

    use super::Plugin;
    use mlua::{Lua, LuaOptions, Table, Value};

    fn print_table(lua: Lua) {
        let table: Table = lua.globals().get("M").unwrap();
        let mut keys = vec![];

        for r in table.pairs() {
            let (k, _): (String, Value) = r.unwrap();

            keys.push(k);
        }
        keys.sort();

        assert_eq!(
            keys,
            ["data", "level", "on_serial_recv_line"]
                .into_iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn test_lua_load_plugin() {
        let lua = Lua::new_with(mlua::StdLib::ALL_SAFE, LuaOptions::default()).unwrap();
        let code = std::fs::read_to_string("plugins/echo.lua").unwrap();

        lua.load("package.path = package.path .. ';plugins/?.lua'")
            .exec()
            .unwrap();
        let table: Table = lua.load(code).eval().unwrap();
        lua.globals().set("M", table).unwrap();

        print_table(lua);
    }

    fn plugin_from(tag: &str, code: &str) -> Plugin {
        let dir = std::env::temp_dir().join(format!("scope-plugin-test-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        super::stdlib::provision(&dir).unwrap();
        let file = dir.join(format!("{tag}.lua"));
        std::fs::write(&file, code).unwrap();

        let plugin = Plugin::new(
            Arc::new(tag.to_string()),
            file.clone(),
            file,
            Logger::new("test".to_string()).0,
            Arc::default(),
        );
        let _ = std::fs::remove_dir_all(&dir);

        plugin.unwrap()
    }

    #[test]
    fn tests_are_listed_in_definition_order() {
        let plugin = plugin_from(
            "order",
            "local M = { test_ = 1 }\n\
             function M.test_zeta() end\n\
             function M.helper() end\n\
             function M.test_alpha() end\n\
             M.test_value = 3\n\
             return M\n",
        );

        assert_eq!(plugin.tests(), ["test_zeta", "test_alpha"]);
    }

    #[test]
    fn commands_are_the_functions_that_are_neither_hooks_nor_tests() {
        let plugin = plugin_from(
            "commands",
            "local M = {}\n\
             function M.on_load() end\n\
             function M.status() end\n\
             function M.on_serial_recv_line() end\n\
             function M.setup_suite() end\n\
             function M.test_alpha() end\n\
             function M.reboot() end\n\
             function M.test_() end\n\
             M.value = 3\n\
             return M\n",
        );

        // `test_` alone is not a test (see `tests`), so it stays a command.
        assert_eq!(plugin.commands(), ["status", "reboot", "test_"]);
    }

    #[test]
    fn help_texts_come_from_the_help_table_and_skip_what_is_not_text() {
        let plugin = plugin_from(
            "texts",
            "local M = { help = { status = 'Show it', odd = 3 } }\n\
             function M.status() end\n\
             return M\n",
        );

        assert_eq!(
            plugin.help_texts().get("status").map(String::as_str),
            Some("Show it")
        );
        assert_eq!(plugin.help_texts().len(), 1);
        assert_eq!(plugin.commands(), ["status"]);
    }

    #[test]
    fn a_help_function_is_a_command_with_no_texts() {
        let plugin = plugin_from("fnhelp", "local M = {}\nfunction M.help() end\nreturn M\n");

        assert!(plugin.help_texts().is_empty());
        assert_eq!(plugin.commands(), ["help"]);
    }

    #[test]
    fn a_plugin_without_commands_lists_none() {
        let plugin = plugin_from("bare", "return {}");

        assert!(plugin.commands().is_empty());
    }

    #[test]
    fn loading_gives_the_plugin_a_config_table_with_the_defaults() {
        let plugin = plugin_from("config", "return {}");
        let table: Table = plugin.lua.globals().get("M").unwrap();
        let config: Table = table.get("config").unwrap();

        assert_eq!(config.get::<_, u64>("default_timeout").unwrap(), 1000);
        assert!(!plugin.recv_as_string());
    }

    #[test]
    fn recv_as_string_follows_the_plugin_config() {
        let plugin = plugin_from("as-string", "return { config = { recv_as_string = true } }");

        assert!(plugin.recv_as_string());
    }

    #[test]
    fn the_plugin_directory_comes_first_in_the_lua_path() {
        let plugin = plugin_from("lua-path", "return {}");
        let package: Table = plugin.lua.globals().get("package").unwrap();
        let path: String = package.get("path").unwrap();
        let dir = std::env::temp_dir().join("scope-plugin-test-lua-path");

        assert!(
            path.starts_with(&format!("{}/?.lua;", dir.to_string_lossy())),
            "{path}"
        );
    }

    #[test]
    fn a_config_that_is_not_a_table_fails_the_load() {
        let dir = std::env::temp_dir().join("scope-plugin-test-bad-config");
        let _ = std::fs::remove_dir_all(&dir);
        super::stdlib::provision(&dir).unwrap();
        let file = dir.join("bad.lua");
        std::fs::write(&file, "return { config = true }").unwrap();

        let err = Plugin::new(
            Arc::new("bad".to_string()),
            file.clone(),
            file,
            Logger::new("test".to_string()).0,
            Arc::default(),
        )
        .err()
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            err.contains("M.config must be a table, not boolean"),
            "{err}"
        );
    }

    #[test]
    fn recv_data_becomes_a_string_or_a_list_of_bytes() {
        let lua = Lua::new();
        let check = lua
            .load("return function(data) return type(data), #data end")
            .eval::<mlua::Function>()
            .unwrap();
        let call = |as_string| {
            check
                .call::<_, (String, usize)>(super::RecvData {
                    bytes: b"OK\r\n".to_vec(),
                    as_string,
                })
                .unwrap()
        };

        assert_eq!(call(true), ("string".to_string(), 4));
        assert_eq!(call(false), ("table".to_string(), 4));
    }

    #[test]
    fn test_plugin_new() {
        let _plugin = Plugin::new(
            Arc::new("echo".to_string()),
            PathBuf::from("plugins/echo.lua"),
            PathBuf::from("plugins/echo.lua"),
            Logger::new("test".to_string()).0,
            Arc::default(),
        );
    }
}
