//! The harness program. HARNESS.md defines its commands and exit statuses.
//!
//! Its tests read the whole tree, because they run cargo and git on it.

#![forbid(unsafe_code)]

mod accepts;
mod base;
mod bench;
mod bisect;
mod dist;
mod floors;
mod forge;
mod fuzz;
mod gaps;
mod gate;
mod group;
mod guest;
mod journey;
mod json;
mod ledger;
mod limit;
mod lock;
mod mac;
mod merge;
mod mirror;
mod mutation;
mod nightly;
mod readme;
mod refresh;
mod remove;
mod report;
mod roadmap;
mod rust;
mod sandbox;
mod score;
mod spec;
mod testrun;
mod toml;
mod waits;
mod work;
mod workspace;

use gate::Programs;
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "\
usage: cargo xtask <command>

commands:
  gate [--sandbox | --without-t2 | --only-t2 [[--without] <harness>]]
                   run the checks a change must pass, here or in a sandbox,
                   or all but T2, or only T2, or only T2's tests of one
                   harness, or all of T2 but those
  spec             check the spec quotes and waivers, without the tests
  score [--json]   run the tests, and print the scores
  gaps [--json]    list the failing steps, missed budgets, and unproven promises
  run [--sandbox | --sandbox-only] <command>
                   run a command under a shared hold of the activity lock,
                   without root, or run `cargo xtask run <command>` in a
                   sandbox, or run a command only in one, where it can use root
  places [--since <hours>]
                   print what held the test places in the last day, or hours,
                   and what holds them now
  journey [<step>] run the journey against a release build, or one step
                   and the steps it needs
  bench            compare the budgets with the base build
  dist [<tag> [<sha256 file>]]
                   build the release archive, and check that it is the tag's.
                   The file is the other host's, for the installer
  notices [<directory> <package> [<cargo argument>...]]
                   print the license texts of what is in the compositor, or in
                   a package of the workspace in another directory
  report [--json]  print the nightly report
  nightly          run the slow checks on main, and post the report
  warm             build the warm sandbox, and the second machine's warm
                   disk, again at origin/main, as the nightly job does
  roadmap [--details]
                   print the roadmap, or the owner's view of it
  next [--exclude <issue>...]
                   print the issues that can be claimed, as JSON
  workers [<count> --until <time>]
                   print how many workers run on this machine, and until when,
                   or set it first, until a time such as 2026-11-09T14:00Z
  claim <issue> [--thread <link>]
                   claim an issue for the current branch
  status <issue> --thread <link>
                   replace the status comment with stdin, and renew the lease
  record --issue <n> --pr <n>
                   write the ledger record for the current head
  hand-over <pr> --thread <link>
                   check a PR as far as no proof is needed, and leave its
                   merge to the refresh
  merge <pr> [--thread <link> | --batch <pr>,...]
                   rebase, gate, record, and squash-merge a PR, or up to 4
                   in one proof
  prepare <pr> [--keep-budgets] [--thread <link>]
                   rebase, gate, and record a PR, for the owner to merge
  refresh          prove and merge the PRs that the owner armed, or that
                   workers handed over
  land <pr>        run prepare, then squash-merge the PR, for the owner
  prove <pr> <merge|prepare|land> [--keep <file>]
                   prove a PR with this xtask in its rebased tree, for a merge
  mirror <number> <label>
                   copy a parking label from an issue or PR to its other side
  remove           delete this worktree and its local branch, unless git
                   refuses because the worktree holds changes

exit status: 0 pass, 1 failure, 2 bad usage or environment error
";

/// The result of a command that was able to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
}

/// Why a command couldn't run, which is exit status 2.
#[derive(Debug)]
pub struct Problem(pub String);

fn run(args: &[&str]) -> Result<Verdict, Problem> {
    match args {
        ["gate"] => gate::run(),
        ["gate", "--sandbox"] => sandbox::gate(),
        ["gate", "--without-t2"] => gate::run_without_t2(),
        ["gate", "--only-t2"] => gate::run_only_t2(Programs::Every),
        ["gate", "--only-t2", "--without", harness] => {
            gate::run_only_t2(Programs::Without(harness))
        }
        ["gate", "--only-t2", harness] if !harness.starts_with('-') => {
            gate::run_only_t2(Programs::Of(harness))
        }
        ["gate", ..] => Err(Problem(format!(
            "`gate` takes `[--sandbox | --without-t2 | --only-t2 [[--without] <harness>]]`\n\n{USAGE}"
        ))),
        ["spec"] => score::run_spec(),
        ["score"] => score::run(false),
        ["score", "--json"] => score::run(true),
        ["gaps"] => gaps::run(false),
        ["gaps", "--json"] => gaps::run(true),
        ["gaps", ..] => Err(Problem(format!("`gaps` takes only `--json`\n\n{USAGE}"))),
        ["run", "--sandbox-only", command @ ..]
        | ["run", "--sandbox", "--sandbox-only", command @ ..] => sandbox::run_only_there(command),
        ["run", "--sandbox", command @ ..] => sandbox::run(command),
        ["run", command @ ..] => lock::run(command),
        ["places"] => lock::run_places(None),
        ["places", "--since", hours] => lock::run_places(Some(hours)),
        ["places", ..] => Err(Problem(format!(
            "`places` takes `[--since <hours>]`\n\n{USAGE}"
        ))),
        ["journey"] => journey::run(None),
        ["journey", step] => journey::run(Some(step)),
        ["journey", ..] => Err(Problem(format!("`journey` takes `[<step>]`\n\n{USAGE}"))),
        ["bench"] => bench::run(),
        ["dist"] => dist::run(None, None),
        ["dist", tag] => dist::run(Some(tag), None),
        ["dist", tag, sums] => dist::run(Some(tag), Some(Path::new(sums))),
        ["dist", ..] => Err(Problem(format!(
            "`dist` takes `[<tag> [<sha256 file>]]`\n\n{USAGE}"
        ))),
        ["notices"] => dist::run_notices(Path::new(""), "compositor", &[]),
        ["notices", source, package, features @ ..] => {
            dist::run_notices(Path::new(source), package, features)
        }
        ["notices", ..] => Err(Problem(format!(
            "`notices` takes `[<directory> <package> [<cargo argument>...]]`\n\n{USAGE}"
        ))),
        ["report"] => report::run(false),
        ["report", "--json"] => report::run(true),
        ["report", ..] => Err(Problem(format!("`report` takes only `--json`\n\n{USAGE}"))),
        ["nightly"] => nightly::run(),
        ["warm"] => sandbox::make_warm(),
        ["roadmap"] => roadmap::run(false),
        ["roadmap", "--details"] => roadmap::run(true),
        ["roadmap", ..] => Err(Problem(format!(
            "`roadmap` takes only `--details`\n\n{USAGE}"
        ))),
        ["next", rest @ ..] => {
            let usage = || Problem(format!("`next` takes `[--exclude <issue>...]`\n\n{USAGE}"));
            let mut excluded = Vec::new();
            let mut args = rest.iter();
            while let Some(&arg) = args.next() {
                if arg != "--exclude" {
                    return Err(usage());
                }
                excluded.push(*args.next().ok_or_else(usage)?);
            }
            work::run_next(&excluded)
        }
        ["workers"] => work::run_workers(None),
        ["workers", count, "--until", until] => work::run_workers(Some((count, until))),
        ["workers", ..] => Err(Problem(format!(
            "`workers` takes `[<count> --until <time>]`\n\n{USAGE}"
        ))),
        ["claim", issue] => work::run_claim(issue, None),
        ["claim", issue, "--thread", thread] => work::run_claim(issue, Some(thread)),
        ["claim", ..] => Err(Problem(format!(
            "`claim` takes `<issue> [--thread <link>]`\n\n{USAGE}"
        ))),
        ["status", issue, "--thread", thread] => work::run_status(issue, thread),
        ["status", ..] => Err(Problem(format!(
            "`status` takes `<issue> --thread <link>`\n\n{USAGE}"
        ))),
        ["record", "--issue", issue, "--pr", pr] => ledger::record(issue, pr),
        ["record", ..] => Err(Problem(format!(
            "`record` takes `--issue <n> --pr <n>`\n\n{USAGE}"
        ))),
        ["hand-over", pr, "--thread", thread] => merge::hand_over(pr, thread),
        ["hand-over", ..] => Err(Problem(format!(
            "`hand-over` takes `<pr> --thread <link>`\n\n{USAGE}"
        ))),
        ["merge", pr] => merge::run(pr, None, None),
        ["merge", pr, "--thread", thread] => merge::run(pr, Some(thread), None),
        ["merge", pr, "--batch", prs] => merge::run(pr, None, Some(prs)),
        ["merge", ..] => Err(Problem(format!(
            "`merge` takes `<pr> [--thread <link> | --batch <pr>,...]`\n\n{USAGE}"
        ))),
        ["prepare", pr] => merge::prepare(pr, false, None),
        ["prepare", pr, "--keep-budgets"] => merge::prepare(pr, true, None),
        ["prepare", pr, "--thread", thread] => merge::prepare(pr, false, Some(thread)),
        ["prepare", pr, "--keep-budgets", "--thread", thread]
        | ["prepare", pr, "--thread", thread, "--keep-budgets"] => {
            merge::prepare(pr, true, Some(thread))
        }
        ["prepare", ..] => Err(Problem(format!(
            "`prepare` takes `<pr> [--keep-budgets] [--thread <link>]`\n\n{USAGE}"
        ))),
        ["refresh"] => refresh::run(),
        ["prove", pr, mode] => merge::prove_here(pr, mode, None),
        ["prove", pr, mode, "--keep", kept] => merge::prove_here(pr, mode, Some(kept)),
        ["prove", ..] => Err(Problem(format!(
            "`prove` takes `<pr> <merge|prepare|land> [--keep <file>]`\n\n{USAGE}"
        ))),
        ["land", pr] => merge::land(pr),
        ["land", ..] => Err(Problem(format!("`land` takes `<pr>`\n\n{USAGE}"))),
        ["mirror", number, label] => mirror::run(number, label),
        ["mirror", ..] => Err(Problem(format!(
            "`mirror` takes `<number> <label>`\n\n{USAGE}"
        ))),
        ["remove"] => remove::run(),
        ["-h" | "--help" | "help"] => {
            print!("{USAGE}");
            Ok(Verdict::Pass)
        }
        [] => Err(Problem(format!("no command given\n\n{USAGE}"))),
        [
            command @ ("spec" | "score" | "bench" | "nightly" | "warm" | "refresh" | "remove"),
            extra,
            ..,
        ] => Err(Problem(format!(
            "`{command}` takes no arguments, but got `{extra}`\n\n{USAGE}"
        ))),
        [other, ..] => Err(Problem(format!("unknown command `{other}`\n\n{USAGE}"))),
    }
}

fn main() -> ExitCode {
    if let Some(code) = floors::stand_in_for_rustc() {
        return code;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&args) {
        Ok(Verdict::Pass) => ExitCode::SUCCESS,
        Ok(Verdict::Fail) => ExitCode::from(1),
        Err(Problem(message)) => {
            eprintln!("error: {message}");
            ExitCode::from(2)
        }
    }
}
