//! Reads the arguments the commands share, describes the commands, and writes
//! what they print.

use std::fmt;
use std::io::{ErrorKind, Write};

/// One command as `--help` describes it.
struct CommandHelp {
    name: &'static str,
    usage: &'static [&'static str],
    /// Which of the shared options it takes.
    diagnostics: bool,
    links: bool,
}

const COMMANDS: &[CommandHelp] = &[
    CommandHelp {
        name: "check",
        usage: &[
            "check <source.doria> [diagnostic options]",
            "check --build-plan <plan.json> [diagnostic options]",
        ],
        diagnostics: true,
        links: false,
    },
    CommandHelp {
        name: "ast|hir|mir",
        usage: &[
            "ast|hir|mir <source.doria> [diagnostic options]",
            "ast|hir|mir --build-plan <plan.json> [diagnostic options]",
        ],
        diagnostics: true,
        links: false,
    },
    CommandHelp {
        name: "metadata",
        usage: &[
            "metadata <source.doria> [--schema-version 1|2|3|4] [diagnostic options]",
            "metadata --build-plan <plan.json> [--schema-version 1|2|3|4] [diagnostic options]",
        ],
        diagnostics: true,
        links: false,
    },
    CommandHelp {
        name: "compile",
        usage: &[
            "compile <source.doria> [--release] [--out <file>] [--performance-report <file>] [link options] [diagnostic options]",
            "compile <source.doria> --target php [--out <file>] [diagnostic options]",
            "compile --build-plan <plan.json> [--out <file>] [--performance-report <file>] [diagnostic options]",
        ],
        diagnostics: true,
        links: true,
    },
    CommandHelp {
        name: "run",
        usage: &[
            "run <source.doria> [--release] [link options] [diagnostic options] [-- <program args>...]",
            "run --build-plan <plan.json> [diagnostic options] [-- <program args>...]",
        ],
        diagnostics: true,
        links: true,
    },
    CommandHelp {
        name: "explain",
        usage: &[
            "explain <code> [--format human|json]",
            "explain --all [--format human|json]",
        ],
        diagnostics: false,
        links: false,
    },
];

const DIAGNOSTIC_OPTIONS: &str = "\
DIAGNOSTIC OPTIONS:
    --diagnostic-format human|concise|json    default: human
    --diagnostic-color auto|always|never      default: auto; NO_COLOR disables auto color

Human and concise diagnostics are written to stderr. Versioned JSON diagnostics are written to stdout.
";

const LINK_OPTIONS: &str = "\
LINK OPTIONS (repeatable; a build plan carries these in nativeLibraries):
    --link-library <library>=[static:]<name>    link a library by name
    --link-search <library>=<directory>         search a directory for libraries
    --link-framework <library>=<framework>      link a macOS framework
    --link-file <library>=<path>                link a library file by path
    --runtime-file <library>=<path>             place a file the program loads beside it
    --windows-subsystem console|gui             Windows subsystem; default: console
";

const PROFILES_AND_TARGETS: &str = "\
NATIVE PROFILES:
    fast       default Cranelift profile for rapid local feedback
    release    LLVM optimized profile selected with --release

TARGETS:
    native    default target for standalone executables
    php       compatibility and inspection backend
    debug     MIR interpreter debug artifact
    wasm      planned WebAssembly backend
";

impl CommandHelp {
    fn find(command: &str) -> Option<&'static Self> {
        COMMANDS
            .iter()
            .find(|help| help.name.split('|').any(|name| name == command))
    }

    fn usage_lines(&self) -> impl Iterator<Item = String> + '_ {
        self.usage
            .iter()
            .map(|usage| format!("    doriac {usage}\n"))
    }
}

/// What `doriac --help` prints.
pub fn help() -> String {
    let usage: String = COMMANDS.iter().flat_map(CommandHelp::usage_lines).collect();
    format!(
        "doriac {}\n\nUSAGE:\n{usage}\n{DIAGNOSTIC_OPTIONS}\n{LINK_OPTIONS}\n{PROFILES_AND_TARGETS}",
        doriac::TOOLCHAIN_VERSION
    )
}

/// What `doriac <command> --help` prints.
pub fn command_help(command: &str) -> Option<String> {
    let help = CommandHelp::find(command)?;
    let mut text = format!("USAGE:\n{}", help.usage_lines().collect::<String>());
    for (shown, options) in [
        (help.diagnostics, DIAGNOSTIC_OPTIONS),
        (help.links, LINK_OPTIONS),
        (help.links, PROFILES_AND_TARGETS),
    ] {
        if shown {
            text.push('\n');
            text.push_str(options);
        }
    }
    Some(text)
}

/// Whether an argument asks for the description of a command.
pub fn asks_for_help(argument: &str) -> bool {
    argument == "--help" || argument == "-h"
}

/// `message`, followed by how to write `command`.
pub fn usage_error(command: &str, message: impl fmt::Display) -> String {
    let usage: String = CommandHelp::find(command)
        .into_iter()
        .flat_map(CommandHelp::usage_lines)
        .collect();
    format!("{message}\n\nUsage:\n{}", usage.trim_end())
}

pub fn unknown_option(command: &str, option: &str) -> String {
    usage_error(command, format_args!("unknown {command} option `{option}`"))
}

/// What a command works on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input<'a> {
    Source(&'a str),
    BuildPlan(&'a str),
}

/// Separates what `command` works on from its options, in whatever order they
/// come. An option in `with_value` takes the argument after it along.
pub fn input_and_options<'a>(
    command: &str,
    args: &'a [String],
    with_value: &[&str],
) -> Result<(Input<'a>, Vec<&'a str>), String> {
    let mut input = None;
    let mut options = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(argument) = args.next() {
        let found = if argument == "--build-plan" {
            let path = args
                .next()
                .ok_or_else(|| usage_error(command, "missing value for --build-plan"))?;
            Input::BuildPlan(path)
        } else if argument.starts_with('-') {
            options.push(argument);
            if with_value.contains(&argument) {
                options.extend(args.next());
            }
            continue;
        } else {
            Input::Source(argument)
        };
        match (input.replace(found), found) {
            (None, _) => {}
            (Some(Input::Source(_)), Input::Source(second)) => {
                let program = if command == "run" {
                    " Arguments for the program come after `--`."
                } else {
                    ""
                };
                return Err(usage_error(
                    command,
                    format_args!(
                        "`doriac {command}` takes one source file, and `{second}` is a second.{program}"
                    ),
                ));
            }
            _ => {
                return Err(usage_error(
                    command,
                    format_args!("`doriac {command}` takes a source file or one build plan"),
                ))
            }
        }
    }
    let input = input.ok_or_else(|| usage_error(command, "missing input file"))?;
    Ok((input, options))
}

/// Writes to standard output. A reader that has seen enough, such as `head`,
/// closes it early, which is no failure of the command.
pub fn write_output(text: fmt::Arguments<'_>) {
    if let Err(error) = std::io::stdout().lock().write_fmt(text) {
        if error.kind() != ErrorKind::BrokenPipe {
            write_error(format_args!("Error: failed to write the output: {error}\n"));
            std::process::exit(1);
        }
    }
}

/// Writes to standard error. There is nowhere left to report a failure to.
pub fn write_error(text: fmt::Arguments<'_>) {
    let _ = std::io::stderr().lock().write_fmt(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(command: &str, args: &[&str]) -> Result<(String, Vec<String>), String> {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let (input, options) = input_and_options(command, &args, &["--out"])?;
        let options = options.into_iter().map(str::to_string).collect();
        Ok((format!("{input:?}"), options))
    }

    #[test]
    fn options_may_come_before_and_after_the_input() {
        for args in [
            ["a.doria", "--release", "--out", "a"],
            ["--release", "a.doria", "--out", "a"],
            ["--release", "--out", "a", "a.doria"],
        ] {
            let (input, options) = read("compile", &args).unwrap();
            assert_eq!(input, "Source(\"a.doria\")", "{args:?}");
            assert_eq!(options, ["--release", "--out", "a"], "{args:?}");
        }
        let (input, options) = read("compile", &["--out", "a", "--build-plan", "p.json"]).unwrap();
        assert_eq!(input, "BuildPlan(\"p.json\")");
        assert_eq!(options, ["--out", "a"]);
    }

    #[test]
    fn a_command_has_one_input_and_an_error_shows_the_usage() {
        for (args, expected) in [
            (&[][..], "missing input file"),
            (&["--build-plan"][..], "missing value for --build-plan"),
            (&["a.doria", "b.doria"][..], "`b.doria` is a second"),
            (&["a.doria", "--build-plan", "p"][..], "or one build plan"),
            (
                &["--build-plan", "p", "--build-plan", "q"][..],
                "or one build plan",
            ),
        ] {
            let error = read("check", args).unwrap_err();
            assert!(error.contains(expected), "{args:?}: {error}");
            assert!(error.contains("doriac check <source.doria>"), "{error}");
        }
        let error = read("run", &["a.doria", "one"]).unwrap_err();
        assert!(error.contains("come after `--`"), "{error}");
    }

    #[test]
    fn every_command_describes_itself() {
        for command in [
            "check", "ast", "hir", "mir", "metadata", "compile", "run", "explain",
        ] {
            let text = command_help(command).expect("the command has a description");
            assert!(text.starts_with("USAGE:\n    doriac "), "{text}");
            assert!(text.contains(command), "{text}");
        }
        assert!(command_help("build").is_none());
    }
}
