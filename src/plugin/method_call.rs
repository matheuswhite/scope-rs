#[allow(unused)]
use crate::debug;
use crate::{
    error,
    infra::logger::{LogLevel, Logger},
};

use super::{
    Interruption,
    bridge::PluginMethodCallGate,
    line_waiter::WaitError,
    messages::{PluginInternalRequest, PluginMethodMessage, PluginRequest, PluginResponse},
    shell::Shell,
};
use mlua::{Debug, Function, HookTriggers, IntoLuaMulti, Lua, MultiValue, Table, Thread, Value};
use regex::Regex;
use std::{rc::Rc, sync::Arc};

/// Why the coroutine must stop now, checked between Lua instructions.
pub type Interrupt = Arc<dyn Fn() -> Option<Interruption> + Send + Sync>;

/// What a test suite's coroutine needs to be interrupted.
#[derive(Clone)]
pub struct SuiteRunner {
    pub interrupt: Interrupt,
    /// The chunk name Lua gives the bundled `scope.lua`, `@<dir>/scope.lua`.
    pub scope_module: Arc<str>,
}

/// How often a test suite's `sys.sleep_ms` checks whether it was stopped.
const SLEEP_SLICE: std::time::Duration = std::time::Duration::from_millis(50);

/// The name of the `suite.lua` chunk; no plugin file can have it.
const RUNNER_CHUNK: &str = "=scope test runner";

/// How many Lua instructions a suite runs between two interrupt checks.
const HOOK_PERIOD: u32 = 10_000;

/// Checks the runner's interrupt every `period` instructions of the suite's
/// coroutine, and at every instruction while an interruption is pending.
fn set_suite_hook(thread: &Thread, runner: SuiteRunner, period: u32) {
    thread.set_hook(
        HookTriggers::new().every_nth_instruction(period),
        move |lua, debug| {
            let why = (runner.interrupt)();
            let next = if why.is_some() { 1 } else { HOOK_PERIOD };
            if next != period {
                set_suite_hook(&lua.current_thread(), runner.clone(), next);
            }

            match why {
                Some(why) if why.stops_the_runner() || !in_runner(&debug, &runner) => {
                    Err(mlua::Error::external(why.to_string()))
                }
                _ => Ok(()),
            }
        },
    );
}

/// Whether the hook broke into scope's test runner, in `suite.lua` or in the
/// bundled `scope.lua`, rather than into the plugin's own code.
fn in_runner(debug: &Debug, runner: &SuiteRunner) -> bool {
    debug
        .source()
        .source
        .is_some_and(|source| source == RUNNER_CHUNK || source == *runner.scope_module)
}

/// How the coroutine running a method call enters the plugin.
#[derive(Clone)]
pub enum Entry {
    /// `M.<fn_name>(args)`
    Args,
    /// `M.<fn_name>(table.unpack(args))`
    Unpack,
    /// The test runner of `scope.lua`, over the `test_*` names in the args,
    /// interruptible even inside Lua code that never yields.
    TestSuite(SuiteRunner),
}

pub struct PluginMethodCallArgs<T> {
    pub plugin_name: Arc<String>,
    pub fn_name: String,
    pub lua: Rc<Lua>,
    pub initial_args: T,
    pub gate: PluginMethodCallGate,
    pub logger: Logger,
    pub entry: Entry,
}

pub struct PluginMethodCall {
    plugin_name: Arc<String>,
    fn_name: Arc<String>,
    id: u64,
    gate: PluginMethodCallGate,
    #[allow(unused)]
    logger: Logger,
    /// Set for a test suite, whose `sys.sleep_ms` the interrupt also ends.
    interrupt: Option<Interrupt>,
}

impl PluginMethodCall {
    pub fn spawn<T: for<'a> IntoLuaMulti<'a> + 'static>(args: PluginMethodCallArgs<T>) {
        let PluginMethodCallArgs {
            plugin_name,
            fn_name,
            lua,
            initial_args,
            gate,
            logger,
            entry,
        } = args;
        let id = gate.id;

        let fn_name = Arc::new(fn_name);

        let sender = gate.sender.clone();
        let pmc = Self {
            plugin_name: plugin_name.clone(),
            fn_name: fn_name.clone(),
            id,
            gate,
            logger: logger.clone(),
            interrupt: match &entry {
                Entry::TestSuite(runner) => Some(runner.interrupt.clone()),
                Entry::Args | Entry::Unpack => None,
            },
        };

        tokio::task::spawn_local(async move {
            if let Err(err) = pmc.call_fn(&lua, initial_args, entry).await {
                error!(logger, "{}", err);
            }

            let _ = sender
                .send(PluginMethodMessage {
                    plugin_name,
                    method_id: id,
                    data: super::messages::PluginExternalRequest::Finish { fn_name },
                })
                .await;
        });
    }

    async fn call_fn<'a>(
        mut self,
        lua: &'a Lua,
        initial_args: impl IntoLuaMulti<'a>,
        entry: Entry,
    ) -> Result<(), String> {
        let plugin_table: Table = lua.globals().get("M").unwrap();

        if !matches!(entry, Entry::TestSuite(_))
            && plugin_table
                .get::<_, Function>(self.fn_name.as_str())
                .is_err()
        {
            return Ok(());
        }

        let chunk = match entry {
            Entry::Args => lua.load(format!(include_str!("thread.lua"), self.fn_name)),
            Entry::Unpack => lua.load(format!(include_str!("unpack.lua"), self.fn_name)),
            Entry::TestSuite(_) => lua.load(include_str!("suite.lua")).set_name(RUNNER_CHUNK),
        };
        let thread: Thread = chunk.eval_async().await.map_err(|err| err.to_string())?;

        let mut args = initial_args
            .into_lua_multi(lua)
            .map_err(|err| err.to_string())?;
        if let Entry::TestSuite(runner) = &entry {
            set_suite_hook(&thread, runner.clone(), HOOK_PERIOD);
            args = Self::with_stopping(lua, args, runner.interrupt.clone())?;
        }

        let Some(mut table) = self.call_fn_inner(lua, &thread, args).await? else {
            return Ok(());
        };

        'run_loop: loop {
            match self.call_fn_inner(lua, &thread, table).await {
                Ok(Some(t)) => table = t,
                Ok(None) => break 'run_loop Ok(()),
                Err(err) => break 'run_loop Err(err),
            }
        }
    }

    async fn call_fn_inner<'a>(
        &mut self,
        lua: &'a Lua,
        thread: &Thread<'a>,
        plugin_fn_args: impl IntoLuaMulti<'a>,
    ) -> Result<Option<Table<'a>>, String> {
        let plugin_req: Table = match thread.resume(plugin_fn_args) {
            Ok(plugin_req) => plugin_req,
            Err(mlua::Error::CoroutineInactive) => return Ok(None),
            Err(mlua::Error::FromLuaConversionError { .. }) => return Ok(None),
            Err(err) => return Err(err.to_string()),
        };

        let req_id: String = plugin_req.get(1).unwrap_or_default();
        let plugin_req = match PluginRequest::from_table(
            plugin_req,
            (*self.plugin_name).clone(),
            (*self.fn_name).clone(),
            self.id,
        ) {
            Ok(plugin_req) => plugin_req,
            Err(err) => return Self::rejected(lua, &req_id, err).map(Some),
        };

        let rsp = match plugin_req {
            PluginRequest::Internal(internal_req) => {
                self.handle_internal_plugin_request(internal_req).await
            }
            PluginRequest::External(external_req) => {
                self.gate
                    .sender
                    .send(PluginMethodMessage {
                        plugin_name: self.plugin_name.clone(),
                        method_id: self.id,
                        data: external_req,
                    })
                    .await
                    .map_err(|err| err.to_string())?;

                self.gate
                    .receiver
                    .recv()
                    .await
                    .ok_or_else(|| "Stopped: the plugin engine has exited".to_string())?
            }
        };

        let next_table = self.rsp_decode(lua, rsp)?;

        Ok(Some(next_table))
    }

    async fn handle_internal_plugin_request(&self, req: PluginInternalRequest) -> PluginResponse {
        match req {
            PluginInternalRequest::SysSleep { time } => {
                let Some(interrupt) = &self.interrupt else {
                    tokio::time::sleep(time).await;
                    return PluginResponse::SysSleep;
                };

                let wake_at = tokio::time::Instant::now() + time;
                loop {
                    if let Some(why) = interrupt() {
                        return PluginResponse::Raise(why.to_string());
                    }
                    let now = tokio::time::Instant::now();
                    if now >= wake_at {
                        return PluginResponse::SysSleep;
                    }
                    tokio::time::sleep((wake_at - now).min(SLEEP_SLICE)).await;
                }
            }
            PluginInternalRequest::ReLiteral { string } => {
                let special_chars = "/.*+?|[](){}\\";
                let literal = string
                    .chars()
                    .map(|c| {
                        if special_chars.contains(c) {
                            format!("\\{}", c)
                        } else {
                            c.to_string()
                        }
                    })
                    .collect();

                PluginResponse::ReLiteral { literal }
            }
            PluginInternalRequest::ReMatches {
                string,
                pattern_table,
            } => {
                let pos = pattern_table
                    .iter()
                    .filter_map(|pattern| Regex::new(pattern).ok())
                    .position(|re| re.is_match(&string));
                let pattern = pos
                    .and_then(|pos| pattern_table.get(pos))
                    .map(|pattern| pattern.to_string());

                PluginResponse::ReMatches { pattern }
            }
            PluginInternalRequest::ReMatch { string, pattern } => {
                let is_match = Regex::new(&pattern)
                    .ok()
                    .and_then(|regex| regex.is_match(&string).then_some(()))
                    .is_some();

                PluginResponse::ReMatch { is_match }
            }
            PluginInternalRequest::ShellRun { cmd } => {
                let (stdout, stderr) = match Shell::run(cmd).await {
                    Ok(r) => r,
                    Err(err) => ("".to_string(), err),
                };

                PluginResponse::ShellRun { stdout, stderr }
            }
            PluginInternalRequest::ShellExist { program } => {
                let exist = Shell::exist(program).await;

                PluginResponse::ShellExist { exist }
            }
        }
    }

    /// `args` followed by `stopping()`, which tells the runner whether
    /// `!test stop` is pending.
    fn with_stopping<'a>(
        lua: &'a Lua,
        args: MultiValue<'a>,
        interrupt: Interrupt,
    ) -> Result<MultiValue<'a>, String> {
        let stopping = lua
            .create_function(move |_, ()| Ok(interrupt() == Some(Interruption::Stopped)))
            .map_err(|err| err.to_string())?;
        let mut args = args.into_vec();
        args.push(Value::Function(stopping));

        Ok(MultiValue::from_vec(args))
    }

    /// The value to resume the coroutine with when its request is invalid:
    /// `scope.lua` raises it as a Lua error at the call, where `pcall` (a test
    /// suite's included) can catch it.
    fn rejected<'a>(lua: &'a Lua, req_id: &str, err: String) -> Result<Table<'a>, String> {
        Self::raise(lua, format!("{req_id}: {err}"))
    }

    /// The value that makes `request()` in `scope.lua` raise `message`.
    fn raise(lua: &Lua, message: String) -> Result<Table<'_>, String> {
        let table = lua.create_table().map_err(|err| err.to_string())?;
        table
            .set("__error", message)
            .map_err(|err| err.to_string())?;

        Ok(table)
    }

    fn rsp_decode<'a>(&self, lua: &'a Lua, rsp: PluginResponse) -> Result<Table<'a>, String> {
        let table = lua.create_table().map_err(|err| err.to_string())?;

        match rsp {
            PluginResponse::Unloaded => {
                return Err("Stopped: the plugin was unloaded".to_string());
            }
            PluginResponse::Raise(message) => return Self::raise(lua, message),
            PluginResponse::TestBegin { stopping } | PluginResponse::TestResult { stopping } => {
                table
                    .set("stopping", stopping)
                    .map_err(|err| err.to_string())?;
            }
            PluginResponse::Log
            | PluginResponse::SerialSend
            | PluginResponse::SimSend
            | PluginResponse::RttSend
            | PluginResponse::SysSleep => {}
            PluginResponse::ReMatches { pattern } => {
                table
                    .set(
                        "fn_name",
                        match pattern {
                            Some(pattern) => Value::String(
                                lua.create_string(pattern).map_err(|err| err.to_string())?,
                            ),
                            None => Value::Nil,
                        },
                    )
                    .map_err(|err| err.to_string())?;
            }
            PluginResponse::ReMatch { is_match } => table
                .set("is_match", is_match)
                .map_err(|err| err.to_string())?,
            PluginResponse::SerialInfo { port, baudrate } => {
                table.set("port", port).map_err(|err| err.to_string())?;
                table
                    .set("baud_rate", baudrate)
                    .map_err(|err| err.to_string())?;
            }
            PluginResponse::SerialRecv { err, message } => {
                if err.is_empty() {
                    table
                        .set("err", Value::Nil)
                        .map_err(|err| err.to_string())?;
                } else {
                    table.set("err", err).map_err(|err| err.to_string())?;
                }
                table.set("data", message).map_err(|err| err.to_string())?;
            }
            PluginResponse::ReLiteral { literal } => {
                table
                    .set("literal", literal)
                    .map_err(|err| err.to_string())?;
            }
            PluginResponse::ShellRun { stdout, stderr } => {
                table.set("stdout", stdout).map_err(|err| err.to_string())?;
                table.set("stderr", stderr).map_err(|err| err.to_string())?;
            }
            PluginResponse::ShellExist { exist } => {
                table.set("exist", exist).map_err(|err| err.to_string())?;
            }
            PluginResponse::RttInfo { target, channel } => {
                table.set("target", target).map_err(|err| err.to_string())?;
                table
                    .set("channel", channel)
                    .map_err(|err| err.to_string())?;
            }
            PluginResponse::RttRecv { err, message } => {
                if err.is_empty() {
                    table
                        .set("err", Value::Nil)
                        .map_err(|err| err.to_string())?;
                } else {
                    table.set("err", err).map_err(|err| err.to_string())?;
                }
                table.set("data", message).map_err(|err| err.to_string())?;
            }
            PluginResponse::SendAndWait(Ok((lines, matched))) => {
                let lines = lines
                    .iter()
                    .map(|line| lua.create_string(line))
                    .collect::<mlua::Result<Vec<_>>>()
                    .and_then(|lines| lua.create_sequence_from(lines))
                    .map_err(|err| err.to_string())?;
                let matched = lua.create_string(matched).map_err(|err| err.to_string())?;

                table.set("lines", lines).map_err(|err| err.to_string())?;
                table
                    .set("matched", matched)
                    .map_err(|err| err.to_string())?;
            }
            PluginResponse::SendAndWait(Err(WaitError::Rejected(reason))) => {
                return Self::rejected(lua, ":send_and_wait", reason);
            }
            PluginResponse::SendAndWait(Err(err)) => {
                table
                    .set("err", err.message())
                    .map_err(|err| err.to_string())?;
                table
                    .set("retryable", err.retryable())
                    .map_err(|err| err.to_string())?;
            }
            PluginResponse::RttRead { err, data } => {
                if err.is_empty() {
                    table
                        .set("err", Value::Nil)
                        .map_err(|err| err.to_string())?;
                } else {
                    table.set("err", err).map_err(|err| err.to_string())?;
                }
                table.set("data", data).map_err(|err| err.to_string())?;
            }
        }

        Ok(table)
    }
}
