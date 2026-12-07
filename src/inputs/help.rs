//! The text behind `!help` (issue #276): what each built-in command-bar command
//! does and how to call it.
//!
//! The table is the in-app twin of the README's *Command Reference*;
//! `every_readme_command_is_documented` fails when a command is added there
//! and not here.

/// One built-in command of the command bar.
pub struct CommandHelp {
    pub name: &'static str,
    /// Every accepted form, one per line.
    pub usage: &'static [&'static str],
    pub summary: &'static str,
}

pub const COMMANDS: &[CommandHelp] = &[
    CommandHelp {
        name: "help",
        usage: &["!help", "!help <command>", "!help <plugin>"],
        summary: "List the commands, or explain one command or a loaded plugin (also: !<command> -h)",
    },
    CommandHelp {
        name: "serial",
        usage: &[
            "!serial connect [<port>] [<baud>]",
            "!serial disconnect",
            "!serial flow <none|sw|hw>",
        ],
        summary: "Connect, disconnect or set the flow control of the serial port",
    },
    CommandHelp {
        name: "rtt",
        usage: &[
            "!rtt connect [<target>] [<channel>]",
            "!rtt disconnect",
            "!rtt read <address> [<size>]",
        ],
        summary: "Connect, disconnect or read the memory of an RTT target",
    },
    CommandHelp {
        name: "connect",
        usage: &["!connect"],
        summary: "Connect the active interface",
    },
    CommandHelp {
        name: "disconnect",
        usage: &["!disconnect"],
        summary: "Disconnect the active interface",
    },
    CommandHelp {
        name: "rename",
        usage: &["!rename <name>"],
        summary: "Rename the session record file (and its backup)",
    },
    CommandHelp {
        name: "filter",
        usage: &["!filter <pattern>", "!filter"],
        summary: "Show only received lines matching the regex; with no pattern, show all again",
    },
    CommandHelp {
        name: "mute",
        usage: &["!mute <pattern>", "!mute"],
        summary: "Hide received lines matching the regex; with no pattern, hide all",
    },
    CommandHelp {
        name: "flow",
        usage: &["!flow <none|sw|hw>"],
        summary: "Set the flow control of the serial port (same as !serial flow)",
    },
    CommandHelp {
        name: "send_file",
        usage: &["!send_file <path>"],
        summary: "Stream a file to the target over the active interface",
    },
    CommandHelp {
        name: "log",
        usage: &["!log <module> <level>"],
        summary: "Set a log level; <module> is system (sys) or a plugin name, <level> is debug, info, success, warning or error",
    },
    CommandHelp {
        name: "plugin",
        usage: &[
            "!plugin load <file>",
            "!plugin reload <file>",
            "!plugin install <file>",
            "!plugin uninstall <name>",
            "!plugin list",
            "!plugin unload <name>",
        ],
        summary: "Load, install, list or unload Lua plugins",
    },
    CommandHelp {
        name: "test",
        usage: &[
            "!test <plugin> [<test> ...]",
            "!test <test> [<test> ...]",
            "!test",
            "!test stop",
        ],
        summary: "Run the tests of a plugin; with no argument, list the plugins that have tests",
    },
];

pub fn find(name: &str) -> Option<&'static CommandHelp> {
    COMMANDS.iter().find(|command| command.name == name)
}

/// Whether `!<command> <args>` is a request for that command's help: `-h` or
/// `--help`, alone, after a built-in command. A bare `help` is not one, since
/// it is a legitimate value for `!filter`, `!rename`, `!send_file`…
pub fn is_help_request(command: &str, args: &[String]) -> bool {
    find(command).is_some() && matches!(args, [arg] if arg == "-h" || arg == "--help")
}

/// An error about a built-in command: what is wrong, then where to read how
/// to use it. Every command-bar error has this shape, so none has to carry a
/// usage line or a list of options of its own.
pub fn problem(command: &str, what: impl std::fmt::Display) -> String {
    format!("{what} (see !{command} --help)")
}

/// `!<plugin> ...` or `!help <name>` where `name` is no loaded plugin and no
/// built-in command: a typo, or a plugin that was never loaded.
pub fn unknown_name(name: &str) -> String {
    match suggest(name) {
        Some(command) => {
            format!("Unknown command or plugin \"{name}\", did you mean !{command}? (see !help)")
        }
        None => format!("Unknown command or plugin \"{name}\" (see !help, !plugin list)"),
    }
}

pub fn not_loaded(plugin: &str) -> String {
    format!("Plugin \"{plugin}\" is not loaded (see !plugin list)")
}

pub fn no_such_command(plugin: &str, command: &str) -> String {
    format!("Plugin \"{plugin}\" has no command \"{command}\" (see !help {plugin})")
}

/// The built-in command `name` is most likely a typo of, if any is close.
pub fn suggest(name: &str) -> Option<&'static str> {
    let (distance, command) = COMMANDS
        .iter()
        .map(|command| (edit_distance(name, command.name), command.name))
        .min()?;

    // Short names are one typo from many words, so they must be closer.
    (distance <= 2 && distance < name.chars().count()).then_some(command)
}

/// Levenshtein distance, counting a swap of two letters as two edits.
fn edit_distance(a: &str, b: &str) -> usize {
    let b = b.chars().collect::<Vec<_>>();
    let mut row = (0..=b.len()).collect::<Vec<_>>();

    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(above + 1);
            diagonal = above;
        }
    }

    row[b.len()]
}

/// The lines `!help` prints: every command, one per line.
pub fn overview() -> Vec<String> {
    let width = COMMANDS
        .iter()
        .map(|command| command.name.len())
        .max()
        .unwrap_or(0);

    let mut lines = vec!["Commands (type them in the command bar after a \"!\"):".to_string()];
    lines.extend(COMMANDS.iter().map(|command| {
        format!(
            "  !{:<width$}  {}",
            command.name,
            command.summary,
            width = width
        )
    }));
    lines.push(
        "!help <command> shows its arguments; !help <plugin> shows a plugin's commands".to_string(),
    );
    lines
}

/// The lines `!help <command>` prints.
pub fn detail(command: &CommandHelp) -> Vec<String> {
    let mut lines = vec![format!("!{}: {}", command.name, command.summary)];
    lines.extend(command.usage.iter().map(|usage| format!("  {usage}")));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn every_readme_command_is_documented() {
        let readme = include_str!("../../README.md");
        let table = readme
            .split("## Command Reference")
            .nth(1)
            .and_then(|rest| rest.split("\n## ").next())
            .expect("the README has a Command Reference");

        let mut seen = 0;
        for row in table.lines().filter(|line| line.starts_with("| `!")) {
            // `!connect` / `!disconnect` share a cell, so read every `!word`.
            let cell = row.split('|').nth(1).unwrap();
            for word in cell.split('`').skip(1).step_by(2) {
                for part in word.split(" / ") {
                    let name = part
                        .trim_start_matches('!')
                        .split_whitespace()
                        .next()
                        .unwrap();
                    if name.starts_with('<') {
                        continue; // `!<plugin> <command>`, answered by !help <plugin>
                    }
                    assert!(find(name).is_some(), "`!{name}` is not in the !help table");
                    seen += 1;
                }
            }
        }
        assert!(seen >= 10, "the README table was not parsed ({seen} rows)");
    }

    #[test]
    fn every_command_has_a_usage_that_starts_with_its_name() {
        for command in COMMANDS {
            assert!(!command.usage.is_empty(), "{}", command.name);
            for usage in command.usage {
                assert!(
                    usage.starts_with(&format!("!{}", command.name)),
                    "{usage} does not start with !{}",
                    command.name
                );
            }
        }
    }

    #[test]
    fn overview_lists_every_command_on_its_own_line() {
        let lines = overview();

        for command in COMMANDS {
            assert_eq!(
                lines
                    .iter()
                    // Indented: the closing hint also starts with "!help ".
                    .filter(|line| line.starts_with(&format!("  !{} ", command.name)))
                    .count(),
                1,
                "{}",
                command.name
            );
        }
    }

    #[test]
    fn detail_shows_every_form() {
        let lines = detail(find("serial").unwrap());

        assert_eq!(lines.len(), 1 + 3);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("!serial flow <none|sw|hw>"))
        );
    }

    #[test]
    fn dash_h_and_double_dash_help_work_for_any_command() {
        assert!(is_help_request("filter", &args(&["--help"])));
        assert!(is_help_request("rename", &args(&["-h"])));
        assert!(is_help_request("plugin", &args(&["--help"])));
    }

    #[test]
    fn a_problem_says_what_is_wrong_and_where_to_read_more() {
        assert_eq!(
            problem("log", "Missing the level"),
            "Missing the level (see !log --help)"
        );
        assert_eq!(
            problem("rtt", format!("Invalid address \"{}\"", "zz")),
            "Invalid address \"zz\" (see !rtt --help)"
        );
    }

    #[test]
    fn a_typo_of_a_command_is_corrected() {
        assert_eq!(suggest("fliter"), Some("filter"));
        assert_eq!(suggest("serail"), Some("serial"));
        assert_eq!(suggest("plugn"), Some("plugin"));
        assert_eq!(suggest("filter"), Some("filter"));
    }

    #[test]
    fn a_name_that_resembles_no_command_is_not_corrected() {
        assert_eq!(suggest("modem"), None);
        assert_eq!(suggest("x"), None);
        assert_eq!(suggest("quectel"), None);
    }

    #[test]
    fn an_unknown_name_points_at_help_and_the_plugin_list() {
        assert_eq!(
            unknown_name("modem"),
            "Unknown command or plugin \"modem\" (see !help, !plugin list)"
        );
        assert_eq!(
            unknown_name("fliter"),
            "Unknown command or plugin \"fliter\", did you mean !filter? (see !help)"
        );
    }

    #[test]
    fn a_bare_help_is_never_a_request() {
        // It is a value: `!filter help` greps for "help".
        for command in ["filter", "rename", "send_file", "plugin", "serial", "rtt"] {
            assert!(!is_help_request(command, &args(&["help"])), "{command}");
        }
    }

    #[test]
    fn help_with_more_arguments_is_not_a_request() {
        assert!(!is_help_request("plugin", &args(&["load", "--help"])));
        assert!(!is_help_request("plugin", &[]));
    }

    #[test]
    fn a_plugin_command_is_never_a_built_in_help_request() {
        assert!(!is_help_request("modem", &args(&["help"])));
        assert!(!is_help_request("modem", &args(&["--help"])));
    }
}
