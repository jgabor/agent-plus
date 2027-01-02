//! The `ap` command.

#![deny(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "write through `ap::output`, which escapes what a source, an agent, or a remote chose"
)]

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use ap::{boot, output};
use commands::run::OPTIONS;

mod commands {
    pub mod acp;
    pub mod api;
    pub mod apply;
    pub mod attach;
    pub mod build;
    pub mod check;
    pub mod diff;
    pub mod discard;
    pub mod exec;
    pub mod fmt;
    pub mod init;
    pub mod inspect;
    pub mod lint;
    pub mod logs;
    pub mod ls;
    pub mod mcp;
    pub mod ps;
    pub mod reset;
    pub mod rm;
    pub mod run;
    pub mod secret;
    pub mod stop;
    pub mod trace;
}

/// Says how to use `ap`, for arguments that it doesn't take.
fn print_usage() {
    output::eprintln(format_args!(
        "usage: ap --version
       ap init [dir]
       ap fmt [--check] [dir]
       ap lint [--strict] [--cost] [dir]
       ap check [--strict] [dir]
       ap build [--strict] [--replace] [--approve=file] [--exe[=path]] [-t name] [dir]
       ap update [--strict] [--replace] [--approve=file] [-t name] [dir]
       ap ls
       ap inspect [--grants | --network=destination] agent
       ap rm [--force] agent
       ap reset [--force] agent|digest
       ap run {OPTIONS} agent | [-t name] ./dir
       ap ps [-a]
       ap logs run
       ap trace [--json] run
       ap attach [--gui] run
       ap exec run command [arg...]
       ap stop run
       ap diff agent|run
       ap apply agent|run
       ap discard agent|run
       ap secret set name [--command command]
       ap secret show|rm name
       ap secret ls
       ap api
       ap acp agent
       ap mcp run
       ap boot [--timeout N] [-- COMMAND...]"
    ));
}

const DEFAULT_TIMEOUT_SECONDS: u64 = 30;

fn main() -> ExitCode {
    let mut args = std::env::args_os();
    let program = args.next();
    if boot::is_init(std::process::id(), program.as_deref()) {
        // Reached only if the machine couldn't power off.
        let _ = boot::init();
        return ExitCode::FAILURE;
    }

    let args: Vec<_> = args.collect();
    // First, because you may give an export any name.
    match ap::export::started() {
        Ok(None) => {}
        Ok(Some(export)) => {
            let status = commands::run::run_export(export, program.as_deref(), &args);
            return ExitCode::from(status);
        }
        Err(error) => {
            output::eprintln(format_args!("ap: {error}"));
            return ExitCode::from(ap::runs::FAILED_STATUS);
        }
    }
    if program.as_deref() == Some(OsStr::new(guest::agent::AS_AGENT)) {
        // The guest's init started this to become `agent` and exec the harness.
        let error = guest::agent::exec_as_agent(&args);
        output::eprintln(format_args!("ap: can't start the harness: {error}"));
        // The harness never started, so this is `ap`'s failure, not its.
        return ExitCode::from(125);
    }
    let offline = program.as_deref() == Some(OsStr::new(guest::agent::EXEC_OFFLINE));
    if offline || program.as_deref() == Some(OsStr::new(guest::agent::EXEC_AS_AGENT)) {
        // The guest's init started this to become `agent` and exec a command
        // beside the harness, which fails as a shell's would.
        let error = match offline {
            true => guest::agent::exec_offline(&args),
            false => guest::agent::exec_as_agent(&args),
        };
        let name = args.first().map(|name| name.to_string_lossy());
        let name = name.unwrap_or_default();
        output::eprintln(format_args!("ap exec: {name}: {error}"));
        return ExitCode::from(guest::agent::status_of_failure(&error));
    }
    let name = program.as_deref().map(Path::new).and_then(Path::file_name);
    if name == Path::new(guest::agent::OPENER).file_name() {
        // A harness in the guest runs this, where the init bound it, to open
        // a URL.
        return ExitCode::from(guest::agent::ask_to_open(&args));
    }
    if program.as_deref() == Some(OsStr::new(ap::runs::RUN_PROCESS)) {
        ap::runs::leave_terminal_signals();
        return ExitCode::from(ap::runs::run_process(&args));
    }
    if program.as_deref() == Some(OsStr::new(share::PROGRAM)) {
        ap::runs::leave_terminal_signals();
        return ExitCode::from(share::main(&args));
    }
    if program.as_deref() == Some(OsStr::new(ap::network::PROGRAM)) {
        ap::runs::leave_terminal_signals();
        return ExitCode::from(ap::network::main(&args));
    }
    if program.as_deref() == Some(OsStr::new(ap::runs::CLEANUP)) {
        return ExitCode::from(ap::runs::cleanup(&args));
    }
    if program.as_deref() == Some(OsStr::new(ap::session::PROGRAM)) {
        return ExitCode::from(commands::run::session(&args));
    }
    if args.len() == 1 && args[0] == "--version" {
        if let Err(error) = output::write(format!("{}\n", ap::VERSION)) {
            output::eprintln(format_args!("ap: {error}"));
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }
    if args.first().is_some_and(|command| command == "init")
        && let Some(dir) = commands::init::parse(&args[1..])
    {
        return ExitCode::from(commands::init::run(dir.as_ref()));
    }
    if args.first().is_some_and(|command| command == "fmt")
        && let Some(fmt) = commands::fmt::parse(&args[1..])
    {
        return ExitCode::from(commands::fmt::run(&fmt));
    }
    if args.first().is_some_and(|command| command == "lint")
        && let Some(lint) = commands::lint::parse(&args[1..])
    {
        return ExitCode::from(commands::lint::run(&lint));
    }
    if args.first().is_some_and(|command| command == "check")
        && let Some(check) = commands::check::parse(&args[1..])
    {
        return ExitCode::from(commands::check::run(&check));
    }
    if args.first().is_some_and(|command| command == "build")
        && let Some(build) = commands::build::parse(&args[1..])
    {
        return ExitCode::from(commands::build::run(&build));
    }
    if args.first().is_some_and(|command| command == "update")
        && let Some(update) = commands::build::parse_update(&args[1..])
    {
        return ExitCode::from(commands::build::run(&update));
    }
    if args.first().is_some_and(|command| command == "ls")
        && commands::ls::parse(&args[1..]).is_some()
    {
        return ExitCode::from(commands::ls::run());
    }
    if args.first().is_some_and(|command| command == "inspect")
        && let Some(inspect) = commands::inspect::parse(&args[1..])
    {
        return ExitCode::from(commands::inspect::run(&inspect));
    }
    if args.first().is_some_and(|command| command == "rm")
        && let Some((name, force)) = commands::rm::parse(&args[1..])
    {
        return ExitCode::from(commands::rm::run(&name, force));
    }
    if args.first().is_some_and(|command| command == "reset")
        && let Some((name, force)) = commands::rm::parse(&args[1..])
    {
        return ExitCode::from(commands::reset::run(&name, force));
    }
    if args.first().is_some_and(|command| command == "run")
        && let Some(run) = commands::run::parse(&args[1..])
    {
        return ExitCode::from(commands::run::run(&run));
    }
    if args.first().is_some_and(|command| command == "ps")
        && let Some(all) = commands::ps::parse(&args[1..])
    {
        return ExitCode::from(commands::ps::run(all));
    }
    if args.first().is_some_and(|command| command == "logs")
        && let Some(name) = commands::logs::parse(&args[1..])
    {
        return ExitCode::from(commands::logs::run(&name));
    }
    if args.first().is_some_and(|command| command == "trace")
        && let Some(trace) = commands::trace::parse(&args[1..])
    {
        return ExitCode::from(commands::trace::run(&trace));
    }
    if args.first().is_some_and(|command| command == "attach")
        && let Some(attach) = commands::attach::parse(&args[1..])
    {
        return ExitCode::from(commands::attach::run(&attach));
    }
    if args.first().is_some_and(|command| command == "exec")
        && let Some(exec) = commands::exec::parse(&args[1..])
    {
        return ExitCode::from(commands::exec::run(&exec));
    }
    if args.first().is_some_and(|command| command == "stop")
        && let Some(name) = commands::stop::parse(&args[1..])
    {
        return ExitCode::from(commands::stop::run(&name));
    }
    if args.first().is_some_and(|command| command == "diff")
        && let Some(name) = commands::diff::parse(&args[1..])
    {
        return ExitCode::from(commands::diff::run(&name));
    }
    if args.first().is_some_and(|command| command == "apply")
        && let Some(name) = commands::diff::parse(&args[1..])
    {
        return ExitCode::from(commands::apply::run(&name));
    }
    if args.first().is_some_and(|command| command == "discard")
        && let Some(name) = commands::diff::parse(&args[1..])
    {
        return ExitCode::from(commands::discard::run(&name));
    }
    if args.first().is_some_and(|command| command == "secret")
        && let Some(secret) = commands::secret::parse(&args[1..])
    {
        return ExitCode::from(commands::secret::run(&secret));
    }
    if args.first().is_some_and(|command| command == "api")
        && commands::api::parse(&args[1..]).is_some()
    {
        return ExitCode::from(commands::api::run());
    }
    if args.first().is_some_and(|command| command == "acp")
        && let Some(agent) = commands::acp::parse(&args[1..])
    {
        return ExitCode::from(commands::acp::run(&agent));
    }
    if args.first().is_some_and(|command| command == "mcp")
        && let Some(run) = commands::mcp::parse(&args[1..])
    {
        return ExitCode::from(commands::mcp::run(&run));
    }
    if args.first().is_some_and(|command| command == "boot")
        && let Some((timeout, command)) = parse_boot(&args[1..])
    {
        return match boot::boot_bare(timeout, &command) {
            Ok(status) => ExitCode::from(status),
            Err(error) => {
                output::eprintln(format_args!("ap: {error}"));
                ExitCode::from(error.exit_code())
            }
        };
    }
    print_usage();
    ExitCode::from(2)
}

/// Splits `ap boot`'s arguments at the first `--`. What follows it is the
/// guest's, and there must be something.
fn parse_boot(args: &[OsString]) -> Option<(Duration, Vec<Vec<u8>>)> {
    let Some(separator) = args.iter().position(|arg| arg == "--") else {
        return Some((parse_timeout(args)?, Vec::new()));
    };
    let command = &args[separator + 1..];
    if command.is_empty() {
        return None;
    }
    let command = command.iter().cloned().map(OsString::into_vec).collect();
    Some((parse_timeout(&args[..separator])?, command))
}

fn parse_timeout(args: &[OsString]) -> Option<Duration> {
    match args {
        [] => Some(Duration::from_secs(DEFAULT_TIMEOUT_SECONDS)),
        [flag, seconds] if flag == "--timeout" => {
            seconds.to_str()?.parse().ok().map(Duration::from_secs)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec(ap boot): The machine has `N` seconds to finish, or 30 without `--timeout`.
    #[test]
    fn a_boot_has_the_seconds_it_is_given_or_30() {
        let seconds = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            parse_boot(&args).unwrap().0.as_secs_f64()
        };
        assert_eq!(seconds(&[]), 30.0);
        assert_eq!(seconds(&["--", "ap"]), 30.0);
        assert_eq!(seconds(&["--timeout", "90"]), 90.0);
        assert_eq!(seconds(&["--timeout", "90", "--", "ap"]), 90.0);
    }
}
